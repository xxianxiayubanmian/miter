//! Native Windows transport: in-process russh, local ConPTY-friendly spawns,
//! and literal local tool execution.
//!
//! SSH connections are owned by [`SshSession`].  Authentication happens inside
//! the process, and only after it succeeds is the live client handle published
//! for SFTP and monitor channels.  The handle is never replaced by a fresh
//! connection: if it is gone, tools fail instead of silently opening another
//! route.  Host keys use the user's `known_hosts` with strict verification.
//! An unknown key is offered to the GUI for explicit confirmation and, when
//! accepted, persisted; a changed key is always rejected.  The headless CLI
//! never prompts and therefore only accepts keys already present in
//! `known_hosts`.
//!
//! Windows has no OpenSSH control master, so there is no `ssh` child process
//! and no askpass helper.  Saved passwords, private keys, OpenSSH certificates
//! and ssh-agent identities are consumed in-process; credentials never reach
//! argv, environment variables or generated files.
//!
//! Local tools run as a literal executable resolved from absolute `PATH` (and
//! `%SystemRoot%\System32`) entries only.  The current directory is never
//! searched, and no command shell is involved.  POSIX collector scripts are
//! not interpreted locally; Windows callers pass literal argv instead.

use crate::{
    model::{Bookmark, WorkspaceData},
    proxy::{self, Proxy},
};
use anyhow::{Context, Result, anyhow, bail};
use russh::{
    ChannelMsg, Disconnect,
    client::{self, Handle, KeyboardInteractiveAuthResponse as KbdResponse, Msg as ClientMsg},
    keys::{
        self, Certificate, HashAlg, PrivateKey, PrivateKeyWithHashAlg, PublicKeyOrCertificate,
        agent::{
            AgentIdentity, AgentSessionBinding,
            client::{AgentClient, AgentStream},
        },
        known_hosts,
    },
};
use std::{
    ffi::OsString,
    fmt,
    future::Future,
    io::{self, IsTerminal, Read, Write},
    path::{Path, PathBuf},
    process::{Child, Command, ExitStatus, Stdio},
    sync::{
        Arc, LazyLock, Mutex as StdMutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    net::TcpStream,
    sync::{Mutex as TokioMutex, mpsc as tokio_mpsc, oneshot},
};
use windows_sys::Win32::{
    Foundation::{HANDLE, INVALID_HANDLE_VALUE},
    System::Console::{
        CONSOLE_SCREEN_BUFFER_INFO, ENABLE_ECHO_INPUT, ENABLE_LINE_INPUT, ENABLE_PROCESSED_INPUT,
        ENABLE_VIRTUAL_TERMINAL_INPUT, ENABLE_VIRTUAL_TERMINAL_PROCESSING, GetConsoleMode,
        GetConsoleScreenBufferInfo, GetStdHandle, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE,
        SetConsoleMode,
    },
};
use zeroize::{Zeroize, Zeroizing};

#[cfg(windows)]
use std::os::windows::process::CommandExt;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const AGENT_CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
const MONITOR_MIN_TIMEOUT: Duration = Duration::from_millis(100);
const MONITOR_MAX_TIMEOUT: Duration = Duration::from_secs(300);
const MONITOR_OUTPUT_LIMIT: usize = 256 * 1024;
const MONITOR_ERROR_DETAIL_LIMIT: usize = 8 * 1024;
const DEFAULT_AGENT_PIPE: &str = r"\\.\pipe\openssh-ssh-agent";
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;

/// A terminal process description.
///
/// For an SSH bookmark `ssh` is present and `argv` is empty: the terminal must
/// drive [`SshSession::start_terminal`] instead of spawning a local process.
#[derive(Clone, Debug, Default)]
pub struct Spawn {
    pub argv: Vec<OsString>,
    pub env: Vec<(OsString, OsString)>,
    pub cwd: PathBuf,
    pub ssh: Option<Arc<SshSession>>,
}

/// The endpoint a monitor or file operation should use.
#[derive(Clone)]
pub enum Endpoint {
    Local,
    Ssh(Arc<SshSession>),
    Ftp(Arc<FtpTarget>),
    Unavailable,
}

/// One FTP bookmark plus the proxy resolved for this session.
pub struct FtpTarget {
    pub bookmark: Bookmark,
    pub proxy: Option<Proxy>,
}

/// Input sent from the terminal widget to the SSH shell channel.
#[derive(Debug)]
pub enum TerminalInput {
    Bytes(Vec<u8>),
    Resize { rows: u16, cols: u16 },
}

/// Output and lifecycle notifications from the SSH shell channel.
pub enum TerminalEvent {
    Ready,
    Output(Vec<u8>),
    Error(String),
    Exit(i32),
    ConfirmHostKey {
        host: String,
        fingerprint: String,
        answer: oneshot::Sender<bool>,
    },
}

type OutputCallback = Arc<dyn Fn(TerminalEvent) -> bool + Send + Sync>;
type DynAgent = AgentClient<Box<dyn AgentStream + Send + Unpin + 'static>>;

/// One authenticated native SSH connection.
pub struct SshSession {
    config: Arc<SessionConfig>,
    handle: TokioMutex<Option<Handle<ClientHandler>>>,
    ready: AtomicBool,
    started: AtomicBool,
}

impl fmt::Debug for SshSession {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SshSession")
            .field("host", &self.config.host)
            .field("user", &self.config.user)
            .field("port", &self.config.port)
            .field("ready", &self.ready.load(Ordering::SeqCst))
            .finish_non_exhaustive()
    }
}

impl SshSession {
    /// True once authentication succeeded and the live handle is published.
    /// Callers must not fall back to a fresh connection when this is false.
    pub fn is_ready(&self) -> bool {
        if !self.ready.load(Ordering::SeqCst) {
            return false;
        }
        if let Ok(guard) = self.handle.try_lock() {
            let alive = guard.as_ref().is_some_and(|handle| !handle.is_closed());
            if !alive {
                self.ready.store(false, Ordering::SeqCst);
            }
            alive
        } else {
            true
        }
    }

    /// Start the SSH terminal owned by this session.
    ///
    /// The returned receiver is the lifetime owner: when it closes, the shell
    /// channel and the whole connection are closed.  For an SFTP-only bookmark
    /// no shell or PTY is requested; the connection is kept open until the
    /// receiver closes so the file dock can keep using the same handle.
    pub fn start_terminal<F>(
        self: &Arc<Self>,
        rows: u16,
        cols: u16,
        input: tokio_mpsc::Receiver<TerminalInput>,
        output: F,
    ) -> Result<()>
    where
        F: Fn(TerminalEvent) -> bool + Send + 'static,
    {
        if self.started.swap(true, Ordering::SeqCst) {
            bail!("SSH 会话已经启动");
        }
        let output = shared_output(output);
        let session = Arc::clone(self);
        ssh_handle().spawn(async move {
            if let Err(error) = session.run_terminal(rows, cols, input, &output).await {
                session.ready.store(false, Ordering::SeqCst);
                let _ = output(TerminalEvent::Error(format!("{error:#}")));
                let _ = output(TerminalEvent::Exit(1));
                session.close_connection().await;
            }
        });
        Ok(())
    }

    /// Open the SFTP subsystem over the exact authenticated handle.
    ///
    /// The returned stream may be driven from any Tokio runtime.  A missing or
    /// closed handle is a hard failure; there is no direct-connection fallback.
    pub async fn sftp_stream(
        &self,
    ) -> Result<impl AsyncRead + AsyncWrite + Unpin + Send + 'static> {
        ensure_ready(self)?;
        let channel = self.open_session_channel().await?;
        channel
            .request_subsystem(true, "sftp")
            .await
            .context("无法在 SSH 会话中启动 SFTP 子系统")?;
        Ok(channel.into_stream())
    }

    async fn run_terminal(
        &self,
        rows: u16,
        cols: u16,
        mut input: tokio_mpsc::Receiver<TerminalInput>,
        output: &OutputCallback,
    ) -> Result<()> {
        let mut handle =
            connect_transport(self.config.as_ref(), true, Some(Arc::clone(output))).await?;
        authenticate_saved(&mut handle, self.config.as_ref()).await?;

        *self.handle.lock().await = Some(handle);
        self.ready.store(true, Ordering::SeqCst);

        if !output(TerminalEvent::Ready) {
            self.close_connection().await;
            return Ok(());
        }

        if self.config.sftp_only {
            while input.recv().await.is_some() {}
            self.close_connection().await;
            return Ok(());
        }

        self.run_shell(rows, cols, &mut input, output).await
    }

    async fn run_shell(
        &self,
        rows: u16,
        cols: u16,
        input: &mut tokio_mpsc::Receiver<TerminalInput>,
        output: &OutputCallback,
    ) -> Result<()> {
        let mut channel = self.open_session_channel().await?;
        channel
            .request_pty(
                true,
                "xterm-256color",
                u32::from(cols.max(1)),
                u32::from(rows.max(1)),
                0,
                0,
                &[],
            )
            .await
            .context("无法为 SSH 终端申请伪终端")?;

        if let Some(command) = remote_login_command(&self.config.start_directory) {
            channel
                .exec(true, command)
                .await
                .context("无法在 SSH 会话中启动登录 Shell")?;
        } else {
            channel
                .request_shell(true)
                .await
                .context("无法在 SSH 会话中请求 Shell")?;
        }

        let mut exit_code: Option<i32> = None;
        let mut input_open = true;
        let mut failure: Option<String> = None;
        let mut stopped_by_callback = false;

        loop {
            tokio::select! {
                maybe = input.recv(), if input_open => {
                    match maybe {
                        Some(TerminalInput::Bytes(bytes)) => {
                            if channel.data_bytes(bytes).await.is_err() {
                                failure = Some("SSH 终端通道写入失败".to_string());
                                break;
                            }
                        }
                        Some(TerminalInput::Resize { rows, cols }) => {
                            let _ = channel
                                .window_change(
                                    u32::from(cols.max(1)),
                                    u32::from(rows.max(1)),
                                    0,
                                    0,
                                )
                                .await;
                        }
                        None => {
                            input_open = false;
                            break;
                        }
                    }
                }
                message = channel.wait() => {
                    match message {
                        Some(ChannelMsg::Data { data }) => {
                            if !output(TerminalEvent::Output(data.to_vec())) {
                                stopped_by_callback = true;
                                break;
                            }
                        }
                        Some(ChannelMsg::ExtendedData { data, .. }) => {
                            if !output(TerminalEvent::Output(data.to_vec())) {
                                stopped_by_callback = true;
                                break;
                            }
                        }
                        Some(ChannelMsg::ExitStatus { exit_status }) => {
                            exit_code = Some(i32::try_from(exit_status).unwrap_or(255));
                        }
                        Some(ChannelMsg::ExitSignal { .. }) => {
                            exit_code = Some(255);
                        }
                        Some(ChannelMsg::Failure) => {
                            failure = Some("服务器拒绝了终端请求或命令".to_string());
                            break;
                        }
                        Some(ChannelMsg::Close) | None => break,
                        _ => {}
                    }
                }
            }
        }

        let _ = tokio::time::timeout(Duration::from_secs(1), channel.close()).await;
        self.close_connection().await;

        if let Some(failure) = failure {
            bail!("{failure}");
        }
        if stopped_by_callback || !input_open {
            return Ok(());
        }
        let _ = output(TerminalEvent::Exit(exit_code.unwrap_or(255)));
        Ok(())
    }

    async fn open_session_channel(&self) -> Result<russh::Channel<ClientMsg>> {
        let guard = self.handle.lock().await;
        let handle = guard
            .as_ref()
            .filter(|handle| !handle.is_closed())
            .context("SSH 主连接未就绪，已拒绝新建通道")?;
        handle
            .channel_open_session()
            .await
            .context("无法在 SSH 会话中打开通道")
    }

    async fn close_connection(&self) {
        self.ready.store(false, Ordering::SeqCst);
        let mut guard = self.handle.lock().await;
        if let Some(handle) = guard.take() {
            let _ = handle.disconnect(Disconnect::ByApplication, "miter session closed", "");
        }
    }
}

impl Drop for SshSession {
    fn drop(&mut self) {
        self.ready.store(false, Ordering::SeqCst);
        if let Some(handle) = self.handle.get_mut().take() {
            let _ = handle.disconnect(Disconnect::ByApplication, "miter session closed", "");
        }
    }
}

fn ensure_ready(session: &SshSession) -> Result<()> {
    if session.is_ready() {
        Ok(())
    } else {
        bail!("SSH 主连接尚未就绪，已拒绝新建连接")
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RouteMode {
    Gui,
    Cli,
}

struct SessionConfig {
    host: String,
    user: String,
    port: u16,
    password: Zeroizing<String>,
    passphrase: Zeroizing<String>,
    private_key: Zeroizing<String>,
    private_key_path: String,
    certificate: Zeroizing<String>,
    certificate_path: String,
    ssh_agent: String,
    use_agent: bool,
    start_directory: String,
    sftp_only: bool,
    proxy: Option<Proxy>,
    known_hosts: PathBuf,
}

impl SessionConfig {
    fn from_bookmark(
        bookmark: &Bookmark,
        settings: &WorkspaceData,
        mode: RouteMode,
    ) -> Result<Self> {
        let protocol = bookmark.protocol().to_ascii_lowercase();
        let sftp_only = match protocol.as_str() {
            "ssh" => bookmark.enable_ssh == Some(false),
            "sftp" => true,
            "ftp" | "ftps" => {
                bail!("FTP/FTPS 书签不能使用 SSH transport；请走 FTP 文件通道")
            }
            "local" | "" => bail!("本地书签不需要 SSH transport"),
            other => bail!("不支持的 transport 协议：{other}"),
        };
        if sftp_only && bookmark.enable_sftp == Some(false) {
            bail!("该 SSH 记录同时关闭了终端与 SFTP");
        }

        let mut host = validate_host(&bookmark.host)?;
        let mut user = validate_user(&bookmark.username)?;
        if host.matches('@').count() > 1 {
            bail!("SSH 主机只能包含一个用户名分隔符 '@'");
        }
        if let Some((embedded_user, embedded_host)) = host.rsplit_once('@') {
            let embedded_user = validate_user(embedded_user)?;
            let embedded_host = validate_host(embedded_host)?;
            if !user.is_empty() && user != embedded_user {
                bail!("SSH 主机中的用户名与书签用户名不一致");
            }
            user = embedded_user;
            host = embedded_host;
        }
        if user.is_empty() {
            user = default_user()?;
        }
        if host.is_empty() {
            bail!("SSH 主机为空");
        }
        let port = if bookmark.port == 0 {
            22
        } else {
            bookmark.port
        };

        if !bookmark.proxy_jump.trim().is_empty()
            || has_enabled_items(&bookmark.connection_hoppings)
        {
            bail!("Windows 原生 SSH 暂不支持 proxyJump/跳板机；请改用会话代理或直连");
        }
        if !bookmark.proxy_command.trim().is_empty() {
            bail!("Windows 原生 SSH 暂不支持自定义 proxyCommand；请改用会话代理或直连");
        }
        if mode == RouteMode::Gui {
            if bookmark.x11 {
                bail!("Windows 原生 SSH 暂不支持 X11 转发");
            }
            if bookmark.agent_forward {
                bail!("Windows 原生 SSH 暂不支持 agent forwarding");
            }
            if has_enabled_items(&bookmark.ssh_tunnels) {
                bail!("Windows 原生 SSH 暂不支持 SSH 隧道");
            }
        }

        let session_proxy = proxy::resolve(bookmark, settings)?;
        Ok(Self {
            host,
            user,
            port,
            password: Zeroizing::new(bookmark.password.clone()),
            passphrase: Zeroizing::new(bookmark.passphrase.clone()),
            private_key: Zeroizing::new(bookmark.private_key.clone()),
            private_key_path: expand_home(bookmark.private_key_path.trim())
                .to_string_lossy()
                .into_owned(),
            certificate: Zeroizing::new(bookmark.certificate.clone()),
            certificate_path: expand_home(bookmark.certificate_path.trim())
                .to_string_lossy()
                .into_owned(),
            ssh_agent: bookmark.ssh_agent.trim().to_owned(),
            use_agent: bookmark.use_ssh_agent != Some(false),
            start_directory: bookmark.start_directory.trim().to_owned(),
            sftp_only,
            proxy: session_proxy,
            known_hosts: user_home().join(".ssh").join("known_hosts"),
        })
    }

    fn key_needs_passphrase(&self) -> bool {
        if !self.passphrase.is_empty() {
            return false;
        }
        if !self.private_key.is_empty()
            && matches!(
                keys::decode_secret_key(self.private_key.as_str(), None),
                Err(keys::Error::KeyIsEncrypted)
            )
        {
            return true;
        }
        !self.private_key_path.is_empty()
            && matches!(
                keys::load_secret_key(&self.private_key_path, None),
                Err(keys::Error::KeyIsEncrypted)
            )
    }
}

fn shared_output<F>(output: F) -> OutputCallback
where
    F: Fn(TerminalEvent) -> bool + Send + 'static,
{
    let callback = Arc::new(StdMutex::new(output));
    Arc::new(move |event| {
        let callback = callback
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        (&*callback)(event)
    })
}

/// Build the session for an SSH bookmark.
///
/// No network operation happens here.  [`SshSession::start_terminal`] performs
/// host-key verification and authentication; `is_ready()` becomes true only
/// after the live handle is published.
pub fn ssh(
    bookmark: &Bookmark,
    settings: &WorkspaceData,
    cwd: &Path,
) -> Result<(Spawn, Arc<SshSession>)> {
    let config = SessionConfig::from_bookmark(bookmark, settings, RouteMode::Gui)?;
    let session = Arc::new(SshSession {
        config: Arc::new(config),
        handle: TokioMutex::new(None),
        ready: AtomicBool::new(false),
        started: AtomicBool::new(false),
    });
    let spawn = Spawn {
        argv: Vec::new(),
        env: Vec::new(),
        cwd: existing_dir_or_home_from(cwd),
        ssh: Some(Arc::clone(&session)),
    };
    Ok((spawn, session))
}

/// Native Windows SSH does not use an external askpass helper.
pub fn askpass() -> Result<()> {
    bail!("Windows 原生 SSH 在进程内完成认证，不使用 askpass")
}

/// Run a fixed collector script on the selected endpoint.
///
/// Remote SSH endpoints use a POSIX shell through the authenticated handle.
/// Local Windows endpoints have no POSIX shell; callers must use
/// [`exec_args`] with a literal executable instead.
pub fn exec(endpoint: &Endpoint, script: &str, timeout: Duration) -> Result<String> {
    if script.as_bytes().contains(&0) {
        bail!("监控脚本包含 NUL 字节");
    }
    let timeout = timeout.clamp(MONITOR_MIN_TIMEOUT, MONITOR_MAX_TIMEOUT);
    match endpoint {
        Endpoint::Local => bail!("Windows 本地监控脚本必须改用 exec_args 字面参数调用"),
        Endpoint::Ssh(session) => {
            ensure_ready(session)?;
            let command = remote_shell_command(script);
            let session = Arc::clone(session);
            block_on_ssh(async move { session.run_remote_command(command, timeout, false).await })?
        }
        Endpoint::Ftp(_) => bail!("FTP 端点不支持 SSH 监控；不会回退到 SSH 连接"),
        Endpoint::Unavailable => bail!("连接不可用，无法运行监控命令"),
    }
}

/// Inspect only the controlling PTY child of the current SSH session.
pub(crate) fn ssh_terminal_directory(endpoint: &Endpoint) -> Result<PathBuf> {
    if !matches!(endpoint, Endpoint::Ssh(_)) {
        bail!("目录跟随需要已连接的 SSH 会话");
    }
    let output = exec(
        endpoint,
        r#"pid=$(ps -o pid=,tty= --ppid "$PPID" | awk '$2 ~ /^pts\/[0-9]+$/ { pid=$1; n++ } END { if (n == 1) print pid; else exit 1 }') || exit 1
case "$pid" in ''|*[!0-9]*) exit 1;; esac
printf '\0'
readlink -z -- "/proc/$pid/cwd""#,
        Duration::from_secs(3),
    )?;
    let path = output
        .split_once('\0')
        .and_then(|(_, value)| value.strip_suffix('\0'))
        .filter(|path| path.starts_with('/') && !path.contains('\0'))
        .context("未收到当前 SSH 会话的绝对目录")?;
    Ok(PathBuf::from(path))
}

/// Run a tool with literal arguments over the live connection.
pub(crate) fn exec_args(
    endpoint: &Endpoint,
    program: &str,
    args: &[&str],
    timeout: Duration,
) -> Result<String> {
    validate_tool_args(program, args)?;
    let timeout = timeout.clamp(MONITOR_MIN_TIMEOUT, MONITOR_MAX_TIMEOUT);
    match endpoint {
        Endpoint::Local => run_local_tool(program, args, timeout, false),
        Endpoint::Ssh(session) => {
            ensure_ready(session)?;
            let command = remote_tool_command(program, args);
            let session = Arc::clone(session);
            block_on_ssh(async move { session.run_remote_command(command, timeout, false).await })?
        }
        Endpoint::Ftp(_) => bail!("FTP 端点不支持 SSH 监控；不会回退到 SSH 连接"),
        Endpoint::Unavailable => bail!("连接不可用，无法运行监控命令"),
    }
}

/// Run a tool with stdout and stderr merged into one ordered stream.
///
/// Local Windows execution uses one `os_pipe` pipe for both child streams.
/// Remote SSH execution redirects stderr to stdout inside the same exec
/// channel.  The executable is resolved exactly like [`exec_args`].
pub(crate) fn exec_args_merged(
    endpoint: &Endpoint,
    program: &str,
    args: &[&str],
    timeout: Duration,
) -> Result<String> {
    validate_tool_args(program, args)?;
    let timeout = timeout.clamp(MONITOR_MIN_TIMEOUT, MONITOR_MAX_TIMEOUT);
    match endpoint {
        Endpoint::Local => run_local_tool(program, args, timeout, true),
        Endpoint::Ssh(session) => {
            ensure_ready(session)?;
            let mut command = remote_tool_command(program, args);
            command.push_str(" 2>&1");
            let session = Arc::clone(session);
            block_on_ssh(async move { session.run_remote_command(command, timeout, true).await })?
        }
        Endpoint::Ftp(_) => bail!("FTP 端点不支持 SSH 监控；不会回退到 SSH 连接"),
        Endpoint::Unavailable => bail!("连接不可用，无法运行监控命令"),
    }
}

fn validate_tool_args(program: &str, args: &[&str]) -> Result<()> {
    if program.is_empty() || program.contains('\0') || args.iter().any(|arg| arg.contains('\0')) {
        bail!("工具参数无效");
    }
    Ok(())
}

fn remote_login_command(directory: &str) -> Option<String> {
    let directory = directory.trim();
    if directory.is_empty() {
        return None;
    }
    let path = if directory == "~" {
        "\"$HOME\"".into()
    } else if let Some(relative) = directory.strip_prefix("~/") {
        format!("\"$HOME\"/{}", shell_quote(relative))
    } else {
        shell_quote(directory)
    };
    Some(remote_shell_command(&format!(
        "cd -- {path} && exec \"${{SHELL:-/bin/sh}}\" -l"
    )))
}

fn remote_shell_command(script: &str) -> String {
    // sshd parses the command with the user's shell first, which may be fish.
    format!("exec sh -c {}", shell_quote(script))
}

fn remote_tool_command(program: &str, args: &[&str]) -> String {
    let mut command = String::from("exec ");
    command.push_str(&shell_quote(program));
    for arg in args {
        command.push(' ');
        command.push_str(&shell_quote(arg));
    }
    command
}

pub(crate) fn shell_quote(raw: &str) -> String {
    String::from_utf8(shell_quote_bytes(raw.as_bytes()))
        .expect("shell quoted UTF-8 must stay UTF-8")
}

pub(crate) fn shell_quote_bytes(raw: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(raw.len() + 2);
    out.push(b'\'');
    for &byte in raw {
        // Both POSIX shells and fish decode these escapes outside single quotes.
        match byte {
            b'\'' => out.extend_from_slice(b"'\\''"),
            b'\\' => out.extend_from_slice(b"'\\\\'"),
            _ => out.push(byte),
        }
    }
    out.push(b'\'');
    out
}

impl SshSession {
    async fn run_remote_command(
        &self,
        command: String,
        timeout: Duration,
        merged: bool,
    ) -> Result<String> {
        let mut channel = self.open_session_channel().await?;
        channel
            .exec(true, command)
            .await
            .context("无法在 SSH 会话中启动命令")?;

        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let mut stdout_truncated = false;
        let mut stderr_truncated = false;
        let mut status: Option<u32> = None;
        let mut failure: Option<String> = None;
        let deadline = tokio::time::sleep(timeout);
        tokio::pin!(deadline);

        loop {
            tokio::select! {
                _ = &mut deadline => {
                    let _ = tokio::time::timeout(Duration::from_secs(1), channel.close()).await;
                    let stdout_text = capture_text(&mut stdout, stdout_truncated);
                    let stderr_text = capture_text(&mut stderr, stderr_truncated);
                    let detail = if !stderr_text.trim().is_empty() {
                        stderr_text
                    } else {
                        stdout_text
                    };
                    let detail = error_detail(&detail);
                    if detail.is_empty() {
                        bail!("监控命令超时（{} 毫秒）", timeout.as_millis());
                    }
                    bail!("监控命令超时（{} 毫秒）：{detail}", timeout.as_millis());
                }
                message = channel.wait() => {
                    match message {
                        Some(ChannelMsg::Data { data }) => {
                            stdout_truncated |= append_capped(
                                &mut stdout,
                                &data,
                                MONITOR_OUTPUT_LIMIT,
                            );
                        }
                        Some(ChannelMsg::ExtendedData { data, .. }) => {
                            if merged {
                                stdout_truncated |= append_capped(
                                    &mut stdout,
                                    &data,
                                    MONITOR_OUTPUT_LIMIT,
                                );
                            } else {
                                stderr_truncated |= append_capped(
                                    &mut stderr,
                                    &data,
                                    MONITOR_OUTPUT_LIMIT,
                                );
                            }
                        }
                        Some(ChannelMsg::ExitStatus { exit_status }) => {
                            status = Some(exit_status);
                        }
                        Some(ChannelMsg::ExitSignal { .. }) => {
                            status = Some(255);
                        }
                        Some(ChannelMsg::Failure) => {
                            failure = Some("服务器拒绝了 SSH 命令".to_string());
                            break;
                        }
                        Some(ChannelMsg::Close) | None => break,
                        _ => {}
                    }
                }
            }
        }

        let _ = tokio::time::timeout(Duration::from_secs(1), channel.close()).await;
        if let Some(failure) = failure {
            bail!("{failure}");
        }

        let stdout_text = capture_text(&mut stdout, stdout_truncated);
        let stderr_text = capture_text(&mut stderr, stderr_truncated);
        let status = status.context("SSH 命令未返回退出状态")?;
        if status != 0 {
            let detail = if !stderr_text.trim().is_empty() {
                stderr_text
            } else {
                stdout_text
            };
            let detail = error_detail(&detail);
            if detail.is_empty() {
                bail!("监控命令失败（退出码 {status}）");
            }
            bail!("监控命令失败（退出码 {status}）：{detail}");
        }
        Ok(stdout_text)
    }
}

fn capture_text(bytes: &mut Vec<u8>, truncated: bool) -> String {
    if truncated {
        bytes.extend_from_slice("\n[输出已截断]".as_bytes());
    }
    String::from_utf8_lossy(bytes).into_owned()
}

fn append_capped(target: &mut Vec<u8>, data: &[u8], limit: usize) -> bool {
    if target.len() >= limit {
        return !data.is_empty();
    }
    let take = (limit - target.len()).min(data.len());
    target.extend_from_slice(&data[..take]);
    take < data.len()
}

struct SshRuntime {
    handle: tokio::runtime::Handle,
}

fn ssh_handle() -> &'static tokio::runtime::Handle {
    static RUNTIME: LazyLock<SshRuntime> = LazyLock::new(|| {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("无法创建 SSH 运行时");
        let handle = runtime.handle().clone();
        thread::Builder::new()
            .name("miter-ssh".into())
            .spawn(move || {
                runtime.block_on(std::future::pending::<()>());
            })
            .expect("无法启动 SSH 运行时线程");
        SshRuntime { handle }
    });
    &RUNTIME.handle
}

fn block_on_ssh<F, T>(future: F) -> Result<T>
where
    F: Future<Output = T> + Send + 'static,
    T: Send + 'static,
{
    let (sender, receiver) = mpsc::channel();
    ssh_handle().spawn(async move {
        let _ = sender.send(future.await);
    });
    receiver.recv().map_err(|_| anyhow!("SSH 运行时已停止"))
}

struct ClientHandler {
    host: String,
    port: u16,
    known_hosts: PathBuf,
    allow_prompt: bool,
    output: Option<OutputCallback>,
    reject_reason: Arc<StdMutex<Option<String>>>,
}

impl ClientHandler {
    fn reject(&self, reason: impl Into<String>) {
        if let Ok(mut slot) = self.reject_reason.lock() {
            *slot = Some(reason.into());
        }
    }
}

impl client::Handler for ClientHandler {
    type Error = russh::Error;

    async fn check_server_key(
        &mut self,
        server_public_key: &PublicKeyOrCertificate,
    ) -> Result<bool, Self::Error> {
        let public_key = server_public_key.public_key();
        let fingerprint = public_key.fingerprint(HashAlg::Sha256).to_string();
        match known_hosts::check_known_hosts_path(
            &self.host,
            self.port,
            &public_key,
            &self.known_hosts,
        ) {
            Ok(true) => Ok(true),
            Ok(false) => {
                if !self.allow_prompt {
                    self.reject(format!(
                        "未知 SSH 主机密钥（{fingerprint}）；严格模式不会自动信任，请先将主机加入 known_hosts"
                    ));
                    return Ok(false);
                }
                let Some(output) = self.output.as_ref() else {
                    self.reject("没有可用的主机密钥确认界面");
                    return Ok(false);
                };
                let display_host = if self.port == 22 {
                    self.host.clone()
                } else {
                    format!("{}:{}", self.host, self.port)
                };
                let (answer, reply) = oneshot::channel();
                if !output(TerminalEvent::ConfirmHostKey {
                    host: display_host,
                    fingerprint,
                    answer,
                }) {
                    self.reject("已取消主机密钥确认");
                    return Ok(false);
                }
                match reply.await {
                    Ok(true) => match known_hosts::learn_known_hosts_path(
                        &self.host,
                        self.port,
                        &public_key,
                        &self.known_hosts,
                    ) {
                        Ok(()) => Ok(true),
                        Err(error) => {
                            self.reject(format!("无法保存主机密钥：{error}"));
                            Ok(false)
                        }
                    },
                    Ok(false) => {
                        self.reject("用户拒绝了主机密钥");
                        Ok(false)
                    }
                    Err(_) => {
                        self.reject("主机密钥确认被取消");
                        Ok(false)
                    }
                }
            }
            Err(keys::Error::KeyChanged { line }) => {
                self.reject(format!(
                    "SSH 主机密钥已变更（known_hosts 第 {line} 行），已拒绝连接"
                ));
                Ok(false)
            }
            Err(error) => {
                self.reject(format!("无法校验 SSH 主机密钥：{error}"));
                Ok(false)
            }
        }
    }
}

async fn connect_transport(
    config: &SessionConfig,
    allow_prompt: bool,
    output: Option<OutputCallback>,
) -> Result<Handle<ClientHandler>> {
    let reason = Arc::new(StdMutex::new(None));
    let handler = ClientHandler {
        host: config.host.clone(),
        port: config.port,
        known_hosts: config.known_hosts.clone(),
        allow_prompt,
        output,
        reject_reason: Arc::clone(&reason),
    };
    let stream = open_tcp(config).await?;
    let _ = stream.set_nodelay(true);
    let client_config = Arc::new(client::Config {
        keepalive_interval: Some(Duration::from_secs(30)),
        keepalive_max: 3,
        inactivity_timeout: None,
        nodelay: true,
        ..client::Config::default()
    });
    match client::connect_stream(client_config, stream, handler).await {
        Ok(handle) => Ok(handle),
        Err(error) => {
            let reason = reason.lock().ok().and_then(|mut slot| slot.take());
            match reason {
                Some(reason) => Err(anyhow!("{reason}")),
                None => Err(anyhow!("SSH 连接失败：{error}")),
            }
        }
    }
}

async fn open_tcp(config: &SessionConfig) -> Result<TcpStream> {
    let host = config.host.clone();
    let port = config.port;
    if let Some(proxy) = config.proxy.clone() {
        let stream = tokio::time::timeout(
            Duration::from_secs(20),
            tokio::task::spawn_blocking(move || proxy::tunneled_tcp(&proxy, &host, port)),
        )
        .await
        .context("连接会话代理超时")?
        .context("代理连接任务异常")??;
        stream
            .set_nonblocking(true)
            .context("无法将会话代理连接切换为非阻塞")?;
        TcpStream::from_std(stream).context("无法接管会话代理连接")
    } else {
        tokio::time::timeout(
            CONNECT_TIMEOUT,
            TcpStream::connect((config.host.as_str(), config.port)),
        )
        .await
        .context("连接 SSH 主机超时")?
        .context("无法连接 SSH 主机")
    }
}

async fn authenticate_saved(
    handle: &mut Handle<ClientHandler>,
    config: &SessionConfig,
) -> Result<()> {
    let user = config.user.clone();
    let mut details = Vec::new();

    let rsa_hash = match handle.best_supported_rsa_hash().await {
        Ok(value) => value.flatten(),
        Err(error) => {
            details.push(format!("无法协商 RSA 签名算法：{error}"));
            None
        }
    };

    let (keys, certificates) = load_credentials(config, &mut details);
    let mut matched_certificate = false;
    for certificate in &certificates {
        for key in &keys {
            if !certificate_matches_key(certificate, key.as_ref()) {
                continue;
            }
            matched_certificate = true;
            let result = handle
                .authenticate_openssh_cert(user.clone(), Arc::clone(key), certificate.clone())
                .await
                .context("证书认证失败")?;
            if result.success() {
                return Ok(());
            }
            details.push("证书认证被服务器拒绝".to_string());
        }
    }
    if !certificates.is_empty() && !matched_certificate {
        details.push("OpenSSH 证书没有匹配的私钥".to_string());
    }

    for key in keys {
        let hash = rsa_hash_for(key.as_ref(), rsa_hash);
        let result = handle
            .authenticate_publickey(user.clone(), PrivateKeyWithHashAlg::new(key, hash))
            .await
            .context("公钥认证失败")?;
        if result.success() {
            return Ok(());
        }
        details.push("公钥认证被服务器拒绝".to_string());
    }

    if authenticate_agent(handle, config, &user, rsa_hash, &mut details).await? {
        return Ok(());
    }

    if !config.password.is_empty() {
        if try_password(handle, &user, config.password.as_str()).await? {
            return Ok(());
        }
        details.push("密码认证被服务器拒绝".to_string());
    }

    let details = unique_details(details);
    if details.is_empty() {
        bail!("SSH 认证失败：未配置可用的密码、私钥、证书或 ssh-agent");
    }
    bail!("SSH 认证失败：{details}")
}

fn load_credentials(
    config: &SessionConfig,
    details: &mut Vec<String>,
) -> (Vec<Arc<PrivateKey>>, Vec<Certificate>) {
    let passphrase = (!config.passphrase.is_empty()).then(|| config.passphrase.as_str());
    let mut keys = Vec::new();
    let mut certificates = Vec::new();

    if !config.private_key.is_empty() {
        match decode_key(config.private_key.as_str(), passphrase) {
            Ok(key) => keys.push(Arc::new(key)),
            Err(error) => details.push(describe_key_error("内联私钥", &error)),
        }
    }
    if !config.private_key_path.is_empty() {
        match load_key(Path::new(&config.private_key_path), passphrase) {
            Ok(key) => keys.push(Arc::new(key)),
            Err(error) => details.push(describe_key_error("私钥文件", &error)),
        }
    }
    if !config.certificate.is_empty() {
        match keys::ssh_key::Certificate::from_openssh(config.certificate.as_str()) {
            Ok(certificate) => certificates.push(certificate),
            Err(error) => details.push(format!("内联 OpenSSH 证书无效：{error}")),
        }
    }
    if !config.certificate_path.is_empty() {
        match keys::load_openssh_certificate(Path::new(&config.certificate_path)) {
            Ok(certificate) => certificates.push(certificate),
            Err(error) => details.push(format!("OpenSSH 证书文件无效：{error}")),
        }
    }
    (keys, certificates)
}

fn decode_key(
    text: &str,
    passphrase: Option<&str>,
) -> std::result::Result<PrivateKey, keys::Error> {
    match keys::decode_secret_key(text, passphrase) {
        Err(error) if passphrase.is_some() => {
            keys::decode_secret_key(text, None).map_err(|_| error)
        }
        result => result,
    }
}

fn load_key(path: &Path, passphrase: Option<&str>) -> std::result::Result<PrivateKey, keys::Error> {
    match keys::load_secret_key(path, passphrase) {
        Err(error) if passphrase.is_some() => keys::load_secret_key(path, None).map_err(|_| error),
        result => result,
    }
}

fn describe_key_error(label: &str, error: &keys::Error) -> String {
    match error {
        keys::Error::KeyIsEncrypted => format!("{label}需要口令，但书签未保存口令"),
        other => format!("{label}无法读取：{other}"),
    }
}

fn certificate_matches_key(certificate: &Certificate, key: &PrivateKey) -> bool {
    certificate.public_key() == key.public_key().key_data()
}

fn rsa_hash_for(key: &PrivateKey, rsa_hash: Option<HashAlg>) -> Option<HashAlg> {
    if key.algorithm().is_rsa() {
        rsa_hash
    } else {
        None
    }
}

async fn try_password(
    handle: &mut Handle<ClientHandler>,
    user: &str,
    password: &str,
) -> Result<bool> {
    let result = handle
        .authenticate_password(user.to_string(), password.to_string())
        .await
        .context("密码认证失败")?;
    if result.success() {
        return Ok(true);
    }
    keyboard_interactive_password(handle, user, password).await
}

async fn keyboard_interactive_password(
    handle: &mut Handle<ClientHandler>,
    user: &str,
    password: &str,
) -> Result<bool> {
    let mut response = handle
        .authenticate_keyboard_interactive_start(user.to_string(), None::<String>)
        .await
        .context("键盘交互认证失败")?;
    for _ in 0..3 {
        match response {
            KbdResponse::Success => return Ok(true),
            KbdResponse::Failure { .. } => return Ok(false),
            KbdResponse::InfoRequest { prompts, .. } => {
                if !prompts.is_empty()
                    && !prompts
                        .iter()
                        .all(|prompt| is_secret_prompt(&prompt.prompt))
                {
                    return Ok(false);
                }
                let responses = prompts.iter().map(|_| password.to_string()).collect();
                response = handle
                    .authenticate_keyboard_interactive_respond(responses)
                    .await
                    .context("键盘交互认证失败")?;
            }
        }
    }
    Ok(false)
}

fn is_secret_prompt(prompt: &str) -> bool {
    let lower = prompt.to_ascii_lowercase();
    lower.contains("password")
        || lower.contains("passphrase")
        || prompt.contains("密码")
        || prompt.contains("口令")
}

async fn authenticate_agent(
    handle: &mut Handle<ClientHandler>,
    config: &SessionConfig,
    user: &str,
    rsa_hash: Option<HashAlg>,
    details: &mut Vec<String>,
) -> Result<bool> {
    if !config.use_agent {
        return Ok(false);
    }
    let binding = handle.agent_session_binding().cloned();

    let explicit = config.ssh_agent.trim();
    if !explicit.is_empty() {
        let agent = if explicit.eq_ignore_ascii_case("pageant") {
            pageant_agent().await
        } else {
            named_agent(explicit).await
        };
        match agent {
            Ok(mut agent) => {
                return match try_agent(
                    &mut agent,
                    handle,
                    user,
                    rsa_hash,
                    binding.as_ref(),
                    details,
                )
                .await
                {
                    Ok(AgentOutcome::Authenticated) => Ok(true),
                    Ok(outcome) => {
                        if matches!(outcome, AgentOutcome::Empty) {
                            details.push("ssh-agent 中没有身份".to_string());
                        }
                        Ok(false)
                    }
                    Err(error) => {
                        details.push(format!("ssh-agent 认证失败：{error}"));
                        Ok(false)
                    }
                };
            }
            Err(error) => {
                details.push(format!("无法连接 ssh-agent：{error}"));
                return Ok(false);
            }
        }
    }

    let mut agent_errors = Vec::new();
    if let Some(socket) = std::env::var_os("SSH_AUTH_SOCK") {
        let socket = socket.to_string_lossy();
        if !socket.is_empty() {
            match named_agent(&socket).await {
                Ok(mut agent) => {
                    match try_agent(
                        &mut agent,
                        handle,
                        user,
                        rsa_hash,
                        binding.as_ref(),
                        details,
                    )
                    .await
                    {
                        Ok(AgentOutcome::Authenticated) => return Ok(true),
                        Ok(AgentOutcome::Empty) => {
                            agent_errors.push("SSH_AUTH_SOCK 中没有身份".to_string());
                        }
                        Ok(AgentOutcome::Rejected) => {}
                        Err(error) => agent_errors.push(format!("SSH_AUTH_SOCK：{error}")),
                    }
                }
                Err(error) => agent_errors.push(format!("SSH_AUTH_SOCK：{error}")),
            }
        }
    }

    match named_agent(DEFAULT_AGENT_PIPE).await {
        Ok(mut agent) => match try_agent(
            &mut agent,
            handle,
            user,
            rsa_hash,
            binding.as_ref(),
            details,
        )
        .await
        {
            Ok(AgentOutcome::Authenticated) => return Ok(true),
            Ok(AgentOutcome::Empty) => {
                agent_errors.push("OpenSSH agent 中没有身份".to_string());
            }
            Ok(AgentOutcome::Rejected) => {}
            Err(error) => agent_errors.push(format!("OpenSSH agent：{error}")),
        },
        Err(error) => agent_errors.push(format!("OpenSSH agent：{error}")),
    }

    match pageant_agent().await {
        Ok(mut agent) => match try_agent(
            &mut agent,
            handle,
            user,
            rsa_hash,
            binding.as_ref(),
            details,
        )
        .await
        {
            Ok(AgentOutcome::Authenticated) => return Ok(true),
            Ok(AgentOutcome::Empty) => {
                agent_errors.push("Pageant 中没有身份".to_string());
            }
            Ok(AgentOutcome::Rejected) => {}
            Err(error) => agent_errors.push(format!("Pageant：{error}")),
        },
        Err(error) => agent_errors.push(format!("Pageant：{error}")),
    }

    if !agent_errors.is_empty() {
        details.push(format!("ssh-agent 不可用：{}", agent_errors.join("；")));
    }
    Ok(false)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum AgentOutcome {
    Authenticated,
    Rejected,
    Empty,
}

async fn try_agent(
    agent: &mut DynAgent,
    handle: &mut Handle<ClientHandler>,
    user: &str,
    rsa_hash: Option<HashAlg>,
    binding: Option<&AgentSessionBinding>,
    details: &mut Vec<String>,
) -> Result<AgentOutcome> {
    if let Some(binding) = binding {
        // Not every agent implements session-bind; keys that need it will
        // still be constrained by the agent itself.
        let _ =
            tokio::time::timeout(Duration::from_secs(2), agent.bind_session(binding, false)).await;
    }
    let identities = agent
        .request_identities()
        .await
        .context("无法读取 ssh-agent 身份")?;
    if identities.is_empty() {
        return Ok(AgentOutcome::Empty);
    }

    for identity in identities {
        let result = match identity {
            AgentIdentity::PublicKey { key, .. } => {
                let hash = if key.algorithm().is_rsa() {
                    rsa_hash
                } else {
                    None
                };
                handle
                    .authenticate_publickey_with(user.to_string(), key, hash, agent)
                    .await
                    .map_err(|error| anyhow!("ssh-agent 公钥签名失败：{error}"))
            }
            AgentIdentity::Certificate { certificate, .. } => {
                let hash = if certificate.public_key().algorithm().is_rsa() {
                    rsa_hash
                } else {
                    None
                };
                handle
                    .authenticate_certificate_with(user.to_string(), certificate, hash, agent)
                    .await
                    .map_err(|error| anyhow!("ssh-agent 证书签名失败：{error}"))
            }
        };
        match result {
            Ok(result) if result.success() => return Ok(AgentOutcome::Authenticated),
            Ok(_) => details.push("ssh-agent 身份被服务器拒绝".to_string()),
            Err(error) => details.push(error.to_string()),
        }
    }
    Ok(AgentOutcome::Rejected)
}

async fn named_agent(path: &str) -> Result<DynAgent> {
    let client = tokio::time::timeout(AGENT_CONNECT_TIMEOUT, AgentClient::connect_named_pipe(path))
        .await
        .context("连接 ssh-agent 超时")??;
    Ok(client.dynamic())
}

async fn pageant_agent() -> Result<DynAgent> {
    let client = tokio::time::timeout(AGENT_CONNECT_TIMEOUT, AgentClient::connect_pageant())
        .await
        .context("连接 Pageant 超时")??;
    Ok(client.dynamic())
}

fn unique_details(details: Vec<String>) -> String {
    let mut unique = Vec::new();
    for detail in details {
        if !detail.trim().is_empty() && !unique.contains(&detail) {
            unique.push(detail);
        }
    }
    unique.join("；")
}

fn default_user() -> Result<String> {
    for key in ["USERNAME", "USER"] {
        if let Ok(value) = std::env::var(key)
            && !value.trim().is_empty()
        {
            return validate_user(&value);
        }
    }
    bail!("SSH 用户名为空，且无法确定当前 Windows 用户")
}

fn validate_host(raw: &str) -> Result<String> {
    let host = raw.trim();
    if host.is_empty() {
        bail!("SSH 主机为空");
    }
    if host.starts_with('-') {
        bail!("SSH 主机不能以 '-' 开头");
    }
    if host.chars().any(|ch| ch.is_control() || ch.is_whitespace()) {
        bail!("SSH 主机包含空白或控制字符");
    }
    Ok(host.to_owned())
}

fn validate_user(raw: &str) -> Result<String> {
    let user = raw.trim();
    if user.starts_with('-') || user.chars().any(|ch| ch.is_control() || ch.is_whitespace()) {
        bail!("SSH 用户名包含非法字符");
    }
    Ok(user.to_owned())
}

fn has_enabled_items(values: &[serde_json::Value]) -> bool {
    values.iter().any(|value| {
        value.get("enabled").and_then(serde_json::Value::as_bool) != Some(false)
            && value.get("disabled").and_then(serde_json::Value::as_bool) != Some(true)
    })
}

fn expand_home(raw: &str) -> PathBuf {
    let raw = raw.trim();
    if raw.is_empty() {
        return PathBuf::new();
    }
    if raw == "~" {
        return user_home();
    }
    for prefix in ["~/", "~\\"] {
        if let Some(relative) = raw.strip_prefix(prefix) {
            return user_home().join(relative);
        }
    }
    PathBuf::from(raw)
}

fn user_home() -> PathBuf {
    for key in ["USERPROFILE", "HOME"] {
        if let Some(value) = std::env::var_os(key)
            && !value.is_empty()
        {
            return PathBuf::from(value);
        }
    }
    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("C:\\"))
}

fn existing_dir_or_home_from(path: &Path) -> PathBuf {
    if path.is_dir() {
        return path.to_path_buf();
    }
    let home = user_home();
    if home.is_dir() {
        home
    } else {
        std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
    }
}

// ---------------------------------------------------------------------------
// Local literal execution
// ---------------------------------------------------------------------------

fn run_local_tool(program: &str, args: &[&str], timeout: Duration, merged: bool) -> Result<String> {
    let executable = resolve_local_program(program)?;
    if merged {
        run_local_merged(&executable, args, timeout)
    } else {
        run_local_separate(&executable, args, timeout)
    }
}

fn local_command(executable: &Path, args: &[&str]) -> Command {
    let mut command = Command::new(executable);
    command
        .args(args)
        .current_dir(existing_dir_or_home_from(Path::new(".")))
        .stdin(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP);
    command
}

fn run_local_separate(executable: &Path, args: &[&str], timeout: Duration) -> Result<String> {
    let mut command = local_command(executable, args);
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = command
        .spawn()
        .with_context(|| format!("无法启动本地工具：{}", executable.display()))?;
    drop(command);
    let stdout = child.stdout.take().context("本地工具缺少 stdout 管道")?;
    let stderr = child.stderr.take().context("本地工具缺少 stderr 管道")?;
    let out = CaptureReader::spawn(stdout);
    let err = CaptureReader::spawn(stderr);
    wait_local(child, out, Some(err), timeout)
}

fn run_local_merged(executable: &Path, args: &[&str], timeout: Duration) -> Result<String> {
    let (reader, writer) = os_pipe::pipe().context("无法创建本地工具输出管道")?;
    let stderr = writer.try_clone().context("无法复制本地工具输出管道")?;
    let mut command = local_command(executable, args);
    command
        .stdout(Stdio::from(writer))
        .stderr(Stdio::from(stderr));
    let child = command
        .spawn()
        .with_context(|| format!("无法启动本地工具：{}", executable.display()))?;
    drop(command);
    let out = CaptureReader::spawn(reader);
    wait_local(child, out, None, timeout)
}

fn wait_local(
    mut child: Child,
    mut out: CaptureReader,
    mut err: Option<CaptureReader>,
    timeout: Duration,
) -> Result<String> {
    let deadline = Instant::now() + timeout;
    let mut status: Option<ExitStatus> = None;
    let mut timed_out = false;
    loop {
        if status.is_none() {
            status = child.try_wait().context("等待本地工具结束失败")?;
        }
        let out_done = out.is_done();
        let err_done = err.as_ref().is_none_or(CaptureReader::is_done);
        if status.is_some() && out_done && err_done {
            break;
        }
        if Instant::now() >= deadline {
            timed_out = true;
            if status.is_none() {
                let _ = child.kill();
                let _ = child.wait();
            }
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }

    if timed_out {
        let grace = Instant::now() + Duration::from_millis(500);
        while (!out.is_done() || err.as_ref().is_some_and(|err| !err.is_done()))
            && Instant::now() < grace
        {
            thread::sleep(Duration::from_millis(5));
        }
        let stdout_text = out.take().map(|capture| capture.text).unwrap_or_default();
        let stderr_text = err
            .as_mut()
            .and_then(CaptureReader::take)
            .map(|capture| capture.text)
            .unwrap_or_default();
        let detail = if !stderr_text.trim().is_empty() {
            stderr_text
        } else {
            stdout_text
        };
        let detail = error_detail(&detail);
        if detail.is_empty() {
            bail!("监控命令超时（{} 毫秒）", timeout.as_millis());
        }
        bail!("监控命令超时（{} 毫秒）：{detail}", timeout.as_millis());
    }

    let stdout_text = out.take().map(|capture| capture.text).unwrap_or_default();
    let stderr_text = err
        .as_mut()
        .and_then(CaptureReader::take)
        .map(|capture| capture.text)
        .unwrap_or_default();
    let status = status.context("本地工具结束状态丢失")?;
    if !status.success() {
        let detail = if !stderr_text.trim().is_empty() {
            stderr_text
        } else {
            stdout_text
        };
        let detail = error_detail(&detail);
        if detail.is_empty() {
            bail!("监控命令失败（{}）", describe_status(status));
        }
        bail!("监控命令失败（{}）：{detail}", describe_status(status));
    }
    Ok(stdout_text)
}

/// Resolve a Windows executable without searching the current directory.
fn resolve_local_program(program: &str) -> Result<PathBuf> {
    let raw = Path::new(program);
    if raw.is_absolute() {
        reject_script_extension(raw)?;
        if raw.is_file() {
            return Ok(raw.to_path_buf());
        }
        bail!("找不到可执行文件：{}", raw.display());
    }
    if program.contains(['\\', '/']) || program.contains(':') {
        bail!("Windows 本地工具必须使用 PATH 中的名称或绝对路径，不能使用当前目录相对路径");
    }
    reject_script_extension(raw)?;

    let mut names = vec![program.to_string()];
    if raw.extension().is_none() {
        for extension in executable_extensions() {
            names.push(format!("{program}{extension}"));
        }
    }

    let mut directories = Vec::new();
    if let Some(path) = std::env::var_os("PATH") {
        for directory in std::env::split_paths(&path) {
            let text = directory.as_os_str().to_string_lossy();
            let trimmed = text.trim().trim_matches('"');
            if trimmed.is_empty() {
                continue;
            }
            let directory = PathBuf::from(trimmed);
            if directory.is_absolute() {
                directories.push(directory);
            }
        }
    }
    if let Some(system_root) = std::env::var_os("SystemRoot") {
        let system32 = PathBuf::from(system_root).join("System32");
        if system32.is_absolute() {
            directories.push(system32);
        }
    }

    for directory in &directories {
        for name in &names {
            let candidate = directory.join(name);
            if candidate.is_file() {
                return Ok(candidate);
            }
        }
    }
    bail!("在 PATH 中找不到可执行文件：{program}")
}

fn reject_script_extension(path: &Path) -> Result<()> {
    if let Some(extension) = path.extension().and_then(|value| value.to_str())
        && !is_executable_extension(extension)
    {
        bail!("Windows 本地工具不能通过 shell 执行 .{extension} 文件");
    }
    Ok(())
}

fn is_executable_extension(extension: &str) -> bool {
    extension.eq_ignore_ascii_case("exe") || extension.eq_ignore_ascii_case("com")
}

fn executable_extensions() -> Vec<String> {
    let mut extensions = Vec::new();
    if let Some(path_ext) = std::env::var_os("PATHEXT") {
        for extension in path_ext.to_string_lossy().split(';') {
            let extension = extension.trim();
            if let Some(extension) = extension.strip_prefix('.')
                && is_executable_extension(extension)
            {
                let value = format!(".{}", extension.to_ascii_lowercase());
                if !extensions.contains(&value) {
                    extensions.push(value);
                }
            }
        }
    }
    for fallback in [".exe", ".com"] {
        if !extensions.iter().any(|value| value == fallback) {
            extensions.push(fallback.to_string());
        }
    }
    extensions
}

fn describe_status(status: ExitStatus) -> String {
    status
        .code()
        .map(|code| format!("退出码 {code}"))
        .unwrap_or_else(|| status.to_string())
}

// ---------------------------------------------------------------------------
// Headless CLI
// ---------------------------------------------------------------------------

/// Run a saved SSH bookmark as a headless command or an interactive shell.
///
/// Host keys are strictly verified against `known_hosts`; the CLI never
/// prompts for host-key trust.  Saved credentials, keys, certificates and
/// ssh-agent identities are used in-process.  Agent/X11/tunnel forwarding is
/// never enabled, matching the previous headless behavior.
pub(crate) fn run_cli_ssh(
    bookmark: &Bookmark,
    settings: &WorkspaceData,
    remote_command: Option<&[String]>,
    interactive: bool,
) -> Result<i32> {
    let mut config = SessionConfig::from_bookmark(bookmark, settings, RouteMode::Cli)?;
    if config.sftp_only {
        bail!("该 SSH 记录仅用于 SFTP，不提供交互式终端");
    }
    if interactive {
        maybe_prompt_passphrase(&mut config)?;
    }
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("无法创建 SSH 运行时")?;
    runtime.block_on(cli_session(Arc::new(config), remote_command, interactive))
}

async fn cli_session(
    config: Arc<SessionConfig>,
    remote_command: Option<&[String]>,
    interactive: bool,
) -> Result<i32> {
    let mut handle = match connect_transport(config.as_ref(), false, None).await {
        Ok(handle) => handle,
        Err(error) => {
            eprintln!("{error:#}");
            return Ok(255);
        }
    };

    if let Err(error) = cli_authenticate(&mut handle, config.as_ref(), interactive).await {
        eprintln!("{error:#}");
        let _ = handle.disconnect(Disconnect::ByApplication, "miter cli closed", "");
        return Ok(255);
    }

    let code =
        match run_cli_channel(&mut handle, config.as_ref(), remote_command, interactive).await {
            Ok(code) => code,
            Err(error) => {
                eprintln!("{error:#}");
                255
            }
        };
    let _ = handle.disconnect(Disconnect::ByApplication, "miter cli closed", "");
    Ok(code)
}

async fn cli_authenticate(
    handle: &mut Handle<ClientHandler>,
    config: &SessionConfig,
    interactive: bool,
) -> Result<()> {
    match authenticate_saved(handle, config).await {
        Ok(()) => Ok(()),
        Err(saved_error) => {
            if interactive
                && let Some(password) =
                    prompt_secret(&format!("{}@{} 的密码：", config.user, config.host))?
            {
                if try_password(handle, &config.user, password.as_str()).await? {
                    return Ok(());
                }
            }
            Err(saved_error)
        }
    }
}

async fn run_cli_channel(
    handle: &mut Handle<ClientHandler>,
    config: &SessionConfig,
    remote_command: Option<&[String]>,
    interactive: bool,
) -> Result<i32> {
    if remote_command.is_none() && !interactive {
        bail!("非交互模式需要远程命令");
    }

    let mut channel = handle
        .channel_open_session()
        .await
        .context("无法在 SSH 会话中打开通道")?;

    let (rows, cols) = console_size().unwrap_or((24, 80));
    if interactive {
        channel
            .request_pty(
                true,
                "xterm-256color",
                u32::from(cols.max(1)),
                u32::from(rows.max(1)),
                0,
                0,
                &[],
            )
            .await
            .context("无法为 SSH 终端申请伪终端")?;
    }

    if let Some(parts) = remote_command {
        channel
            .exec(true, cli_remote_command(parts))
            .await
            .context("无法在 SSH 会话中启动远程命令")?;
    } else if let Some(command) = remote_login_command(&config.start_directory) {
        channel
            .exec(true, command)
            .await
            .context("无法在 SSH 会话中启动登录 Shell")?;
    } else {
        channel
            .request_shell(true)
            .await
            .context("无法在 SSH 会话中请求 Shell")?;
    }

    let _console = interactive.then(ConsoleState::raw);
    let (stdin_tx, mut stdin_rx) = tokio_mpsc::channel::<Vec<u8>>(64);
    let mut stdin_open = interactive;
    if interactive {
        thread::Builder::new()
            .name("miter-cli-stdin".into())
            .spawn(move || {
                let mut stdin = io::stdin().lock();
                let mut buffer = [0u8; 4096];
                loop {
                    match stdin.read(&mut buffer) {
                        Ok(0) => break,
                        Ok(read) => {
                            if stdin_tx.blocking_send(buffer[..read].to_vec()).is_err() {
                                break;
                            }
                        }
                        Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                        Err(_) => break,
                    }
                }
            })
            .context("无法启动标准输入线程")?;
    } else {
        drop(stdin_tx);
    }

    let mut resize_tick = tokio::time::interval(Duration::from_millis(250));
    resize_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut last_size = console_size();
    let mut exit_status: Option<u32> = None;
    let mut failure: Option<String> = None;
    let mut output_broken = false;

    loop {
        tokio::select! {
            input = stdin_rx.recv(), if stdin_open => {
                match input {
                    Some(bytes) => {
                        if channel.data_bytes(bytes).await.is_err() {
                            failure = Some("SSH 通道写入失败".to_string());
                            break;
                        }
                    }
                    None => {
                        stdin_open = false;
                        let _ = channel.eof().await;
                    }
                }
            }
            _ = resize_tick.tick(), if interactive => {
                if let Some(size) = console_size()
                    && Some(size) != last_size
                {
                    last_size = Some(size);
                    let _ = channel
                        .window_change(u32::from(size.1.max(1)), u32::from(size.0.max(1)), 0, 0)
                        .await;
                }
            }
            message = channel.wait() => {
                match message {
                    Some(ChannelMsg::Data { data }) => {
                        if write_stdout(&data).is_err() {
                            output_broken = true;
                            break;
                        }
                    }
                    Some(ChannelMsg::ExtendedData { data, .. }) => {
                        let _ = write_stderr(&data);
                    }
                    Some(ChannelMsg::ExitStatus { exit_status: code }) => {
                        exit_status = Some(code);
                    }
                    Some(ChannelMsg::ExitSignal { .. }) => {
                        exit_status = Some(255);
                    }
                    Some(ChannelMsg::Failure) => {
                        failure = Some("服务器拒绝了远程命令或终端请求".to_string());
                        break;
                    }
                    Some(ChannelMsg::Close) | None => break,
                    _ => {}
                }
            }
        }
    }

    let _ = tokio::time::timeout(Duration::from_secs(1), channel.close()).await;
    if let Some(failure) = failure {
        eprintln!("{failure}");
        return Ok(255);
    }
    let code = match exit_status {
        Some(code) => i32::try_from(code).unwrap_or(255),
        None if output_broken => 0,
        None => 255,
    };
    Ok(code)
}

fn cli_remote_command(parts: &[String]) -> String {
    if let [script] = parts {
        remote_shell_command(script)
    } else {
        let mut command = String::new();
        for part in parts {
            if !command.is_empty() {
                command.push(' ');
            }
            command.push_str(&shell_quote(part));
        }
        remote_shell_command(&command)
    }
}

fn write_stdout(bytes: &[u8]) -> io::Result<()> {
    let mut stdout = io::stdout().lock();
    stdout.write_all(bytes)?;
    stdout.flush()
}

fn write_stderr(bytes: &[u8]) -> io::Result<()> {
    let mut stderr = io::stderr().lock();
    stderr.write_all(bytes)?;
    stderr.flush()
}

fn maybe_prompt_passphrase(config: &mut SessionConfig) -> Result<()> {
    if !config.key_needs_passphrase() {
        return Ok(());
    }
    if let Some(passphrase) = prompt_secret("私钥口令：")? {
        config.passphrase = passphrase;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Console helpers
// ---------------------------------------------------------------------------

struct ConsoleState {
    input: Option<(HANDLE, u32)>,
    output: Option<(HANDLE, u32)>,
}

impl ConsoleState {
    fn raw() -> Self {
        let mut state = Self {
            input: None,
            output: None,
        };
        unsafe {
            let input = GetStdHandle(STD_INPUT_HANDLE);
            if valid_handle(input) {
                let mut mode = 0u32;
                if GetConsoleMode(input, &mut mode) != 0 {
                    let changed = (mode
                        & !(ENABLE_LINE_INPUT | ENABLE_ECHO_INPUT | ENABLE_PROCESSED_INPUT))
                        | ENABLE_VIRTUAL_TERMINAL_INPUT;
                    if SetConsoleMode(input, changed) != 0 {
                        state.input = Some((input, mode));
                    }
                }
            }
            let output = GetStdHandle(STD_OUTPUT_HANDLE);
            if valid_handle(output) {
                let mut mode = 0u32;
                if GetConsoleMode(output, &mut mode) != 0 {
                    let changed = mode | ENABLE_VIRTUAL_TERMINAL_PROCESSING;
                    if changed != mode && SetConsoleMode(output, changed) != 0 {
                        state.output = Some((output, mode));
                    }
                }
            }
        }
        state
    }

    fn hidden_echo() -> Self {
        let mut state = Self {
            input: None,
            output: None,
        };
        unsafe {
            let input = GetStdHandle(STD_INPUT_HANDLE);
            if valid_handle(input) {
                let mut mode = 0u32;
                if GetConsoleMode(input, &mut mode) != 0 {
                    let changed = mode & !ENABLE_ECHO_INPUT;
                    if SetConsoleMode(input, changed) != 0 {
                        state.input = Some((input, mode));
                    }
                }
            }
        }
        state
    }
}

impl Drop for ConsoleState {
    fn drop(&mut self) {
        unsafe {
            if let Some((handle, mode)) = self.input.take() {
                let _ = SetConsoleMode(handle, mode);
            }
            if let Some((handle, mode)) = self.output.take() {
                let _ = SetConsoleMode(handle, mode);
            }
        }
    }
}

fn valid_handle(handle: HANDLE) -> bool {
    !handle.is_null() && handle != INVALID_HANDLE_VALUE
}

fn console_size() -> Option<(u16, u16)> {
    unsafe {
        let output = GetStdHandle(STD_OUTPUT_HANDLE);
        if !valid_handle(output) {
            return None;
        }
        let mut info = CONSOLE_SCREEN_BUFFER_INFO::default();
        if GetConsoleScreenBufferInfo(output, &mut info) == 0 {
            return None;
        }
        let rows = (info.srWindow.Bottom - info.srWindow.Top + 1).max(1) as u16;
        let cols = (info.srWindow.Right - info.srWindow.Left + 1).max(1) as u16;
        Some((rows, cols))
    }
}

fn prompt_secret(prompt: &str) -> Result<Option<Zeroizing<String>>> {
    if !io::stdin().is_terminal() || !io::stderr().is_terminal() {
        return Ok(None);
    }
    eprint!("{prompt}");
    io::stderr().flush()?;
    let _state = ConsoleState::hidden_echo();
    let mut line = String::new();
    let read = io::stdin().read_line(&mut line)?;
    let _ = writeln!(io::stderr());
    if read == 0 {
        return Ok(None);
    }
    let trimmed = line
        .trim_end_matches(|character| character == '\r' || character == '\n')
        .to_owned();
    line.zeroize();
    if trimmed.is_empty() {
        Ok(None)
    } else {
        Ok(Some(Zeroizing::new(trimmed)))
    }
}

// ---------------------------------------------------------------------------
// Capture helpers
// ---------------------------------------------------------------------------

struct Capture {
    text: String,
}

struct CaptureReader {
    rx: mpsc::Receiver<Capture>,
    done: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl CaptureReader {
    fn spawn<R: Read + Send + 'static>(mut pipe: R) -> Self {
        let (tx, rx) = mpsc::channel();
        let done = Arc::new(AtomicBool::new(false));
        let done_for_thread = Arc::clone(&done);
        let handle = thread::spawn(move || {
            let capture = read_capped(&mut pipe, MONITOR_OUTPUT_LIMIT);
            let _ = tx.send(capture);
            done_for_thread.store(true, Ordering::SeqCst);
        });
        Self {
            rx,
            done,
            handle: Some(handle),
        }
    }

    fn is_done(&self) -> bool {
        self.done.load(Ordering::SeqCst)
    }

    fn take(&mut self) -> Option<Capture> {
        match self.rx.try_recv() {
            Ok(capture) => {
                if let Some(handle) = self.handle.take() {
                    let _ = handle.join();
                }
                Some(capture)
            }
            Err(_) => None,
        }
    }
}

impl Drop for CaptureReader {
    fn drop(&mut self) {
        // Detach a reader blocked on a pipe held by a hostile descendant.
        let _ = self.handle.take();
    }
}

fn read_capped<R: Read>(reader: &mut R, limit: usize) -> Capture {
    let mut bytes = Vec::with_capacity(limit.min(8192));
    let mut chunk = [0u8; 8192];
    let mut truncated = false;
    loop {
        match reader.read(&mut chunk) {
            Ok(0) => break,
            Ok(read) => {
                if bytes.len() < limit {
                    let take = (limit - bytes.len()).min(read);
                    bytes.extend_from_slice(&chunk[..take]);
                    if take < read {
                        truncated = true;
                    }
                } else {
                    truncated = true;
                }
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    let mut text = String::from_utf8_lossy(&bytes).into_owned();
    if truncated {
        text.push_str("\n[输出已截断]");
    }
    Capture { text }
}

fn error_detail(text: &str) -> String {
    let text = text.trim();
    if text.len() <= MONITOR_ERROR_DETAIL_LIMIT {
        return text.to_owned();
    }
    let mut end = MONITOR_ERROR_DETAIL_LIMIT;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &text[..end])
}
