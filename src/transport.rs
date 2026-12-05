//! OpenSSH-backed transport shared by terminals, the file dock and monitors.
//!
//! The VTE terminal is the OpenSSH control master itself: it authenticates
//! interactively in its own PTY, so first-use host-key confirmation, password,
//! passphrase and keyboard-interactive prompts all stay in the terminal and
//! closing the tab cancels authentication.  SFTP and monitor clients attach to
//! that authenticated master through `ControlPath`.  A multiplex client is
//! always configured with `ProxyCommand=false`, so if the master is gone the
//! client fails instead of silently opening a second, unauthenticated
//! connection.
//!
//! Host keys are verified by OpenSSH with an explicit `ask` policy in the
//! terminal (never accept-new and never automatic approval), and with
//! `StrictHostKeyChecking=yes` for the non-interactive subsystem clients.  With
//! saved credentials the askpass helper relays a host-key confirmation to the
//! master's PTY for explicit user input; without a PTY it refuses, so host
//! verification can never be auto-approved.
//!
//! Saved passwords/passphrases are handed to OpenSSH through a generated
//! askpass wrapper reading a 0600 file inside the session's 0700 temporary
//! directory.  The helper can fall back to the master's PTY, so a wrong saved
//! password can still be replaced by a user-typed one.  Secret files are
//! removed as soon as the mux socket reports readiness, and clients never
//! receive the paths or values.

use crate::{
    model::{Bookmark, WorkspaceData, home_dir},
    proxy::{self, Proxy},
};
use anyhow::{Context, Result, bail};
use std::{
    env,
    ffi::{OsStr, OsString},
    fs::{self, OpenOptions},
    io::{self, Read, Write},
    os::{
        fd::AsRawFd,
        unix::{
            ffi::OsStrExt,
            fs::{OpenOptionsExt, PermissionsExt},
            net::UnixStream,
            process::{CommandExt, ExitStatusExt},
        },
    },
    path::{Path, PathBuf},
    process::{Child, Command, ExitStatus, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};
use tempfile::TempDir;
use zeroize::{Zeroize, Zeroizing};

/// A terminal process description.  VTE is responsible for spawning it.
#[derive(Clone, Debug, Default)]
pub struct Spawn {
    pub argv: Vec<OsString>,
    pub env: Vec<(OsString, OsString)>,
    pub cwd: PathBuf,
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

const ASKPASS_ARG: &str = "--ssh-askpass";
const ASKPASS_PASSWORD_ENV: &str = "MISAKI_ASKPASS_PASSWORD_FILE";
const ASKPASS_PASSPHRASE_ENV: &str = "MISAKI_ASKPASS_PASSPHRASE_FILE";
const ASKPASS_TTY_ENV: &str = "MISAKI_ASKPASS_TTY";
const ASKPASS_STATE_ENV: &str = "MISAKI_ASKPASS_STATE_DIR";
/// Set by the headless CLI: host-key prompts are refused even on a TTY.
const ASKPASS_DENY_HOSTKEY_ENV: &str = "MISAKI_ASKPASS_DENY_HOSTKEY";
/// The CLI's own SSH process may read saved credentials; a jump SSH process may not.
const ASKPASS_OWNER_ENV: &str = "MISAKI_ASKPASS_OWNER_FILE";

const MUX_CLOSE_GRACE: Duration = Duration::from_millis(300);
const MONITOR_MIN_TIMEOUT: Duration = Duration::from_millis(100);
const MONITOR_MAX_TIMEOUT: Duration = Duration::from_secs(300);
const MONITOR_OUTPUT_LIMIT: usize = 256 * 1024;
const MONITOR_ERROR_DETAIL_LIMIT: usize = 8 * 1024;
const UNIX_SOCKET_PATH_LIMIT: usize = 100;

/// One OpenSSH control master and its private session files.
///
/// Readiness is determined by the private control socket, not by an owned
/// child: the master is the VTE terminal process, and its lifetime is the
/// tab's PTY lifetime.
pub struct SshSession {
    files: SessionFiles,
    _tempdir: TempDir,
    host: String,
    user: String,
    /// `None` leaves the port to OpenSSH's `~/.ssh/config`; a bookmark port is
    /// only passed explicitly when it was actually configured.
    port: Option<u16>,
    secrets_scrubbed: AtomicBool,
}

impl SshSession {
    /// True once OpenSSH has created the private mux listener and it accepts
    /// connections.  Callers must not fall back to a fresh connection.
    pub fn is_ready(&self) -> bool {
        if !self.files.control.exists() {
            return false;
        }
        let ready = UnixStream::connect(&self.files.control).is_ok();
        if ready {
            self.scrub_secrets_once();
        }
        ready
    }

    fn scrub_secrets_once(&self) {
        if !self.secrets_scrubbed.swap(true, Ordering::SeqCst) {
            self.files.scrub_secrets();
        }
    }

    /// Build the raw SFTP subsystem client for this session.
    ///
    /// The caller (russh-sftp) speaks the protocol over the child's stdin and
    /// stdout; this is `ssh -T -s <host> sftp`, not the OpenSSH `sftp` CLI.
    /// A missing master is a hard failure: `ProxyCommand=false` combined with
    /// `ControlMaster=no` means there is no direct-connection fallback.
    pub fn sftp_command(&self) -> Command {
        if !self.is_ready() {
            return not_ready_command("SSH 主连接尚未就绪，已拒绝建立新的 SFTP 连接");
        }

        let mut command = Command::new("ssh");
        append_ssh_mux_args(&mut command, self);
        command
            .arg("-T")
            .arg("-s")
            .arg("-o")
            .arg("StrictHostKeyChecking=yes");
        append_destination(&mut command, self);
        command.arg("sftp");
        remove_askpass_env(&mut command);
        command
    }

    fn best_effort_mux_exit(&self) {
        if !self.is_ready() {
            return;
        }
        let mut command = Command::new("ssh");
        command
            .arg("-S")
            .arg(&self.files.control)
            .arg("-o")
            .arg("ControlMaster=no")
            .arg("-o")
            .arg("ProxyJump=none")
            .arg("-o")
            .arg("ProxyCommand=false")
            .arg("-o")
            .arg("BatchMode=yes")
            .arg("-o")
            .arg("ConnectTimeout=1")
            .arg("-O")
            .arg("exit");
        if !self.user.is_empty() {
            command.arg("-l").arg(&self.user);
        }
        if let Some(port) = self.port {
            command.arg("-p").arg(port.to_string());
        }
        command
            .arg(&self.host)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        remove_askpass_env(&mut command);

        if let Ok(mut child) = command.spawn() {
            let deadline = Instant::now() + MUX_CLOSE_GRACE;
            loop {
                match child.try_wait() {
                    Ok(Some(_)) => break,
                    Ok(None) if Instant::now() < deadline => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    _ => {
                        let _ = child.kill();
                        let _ = child.wait();
                        break;
                    }
                }
            }
        }
    }
}

impl Drop for SshSession {
    fn drop(&mut self) {
        // The terminal (or hidden SFTP-only master) owns the actual process.
        // Ask the master to exit if it is still authenticated; then remove the
        // private socket and session files.  Never wait longer than the mux
        // close grace period on the UI thread.
        self.best_effort_mux_exit();
        self.files.scrub_all();
    }
}

struct SessionFiles {
    dir: PathBuf,
    askpass: PathBuf,
    password: PathBuf,
    passphrase: PathBuf,
    identity: PathBuf,
    certificate: PathBuf,
    proxy_config: PathBuf,
    proxy_command: PathBuf,
    control: PathBuf,
}

impl SessionFiles {
    fn new(dir: &Path) -> Self {
        Self {
            dir: dir.to_path_buf(),
            askpass: dir.join("askpass.sh"),
            password: dir.join("password"),
            passphrase: dir.join("passphrase"),
            identity: dir.join("identity"),
            certificate: dir.join("certificate"),
            proxy_config: dir.join("proxy.conf"),
            proxy_command: dir.join("proxy-command.sh"),
            control: dir.join("control.sock"),
        }
    }

    fn scrub_secrets(&self) {
        secure_remove(&self.password);
        secure_remove(&self.passphrase);
        // The ProxyCommand helper has finished once the mux socket exists.
        secure_remove(&self.proxy_config);
    }

    fn scrub_all(&self) {
        self.scrub_secrets();
        secure_remove(&self.identity);
        secure_remove(&self.certificate);
        secure_remove(&self.askpass);
        secure_remove(&self.proxy_config);
        secure_remove(&self.proxy_command);
        let _ = fs::remove_file(&self.control);
        let _ = fs::remove_dir(&self.dir);
    }
}

/// Build the master command for this session and the shared handle.
///
/// For an SSH bookmark the returned `Spawn` is the control master and the
/// terminal shell; VTE owns its PTY and authentication prompts.  For an
/// SFTP-only bookmark the same spawn uses `-N` and performs no remote shell.
/// Nothing waits for authentication here: `is_ready()` polls the private mux
/// socket, so no UI thread blocks.
pub fn ssh(
    bookmark: &Bookmark,
    settings: &WorkspaceData,
    cwd: &Path,
) -> Result<(Spawn, Arc<SshSession>)> {
    let host = validate_host(&bookmark.host)?;
    let user = validate_user(&bookmark.username)?;
    // Port 0 means "not configured": let OpenSSH resolve Host/Port from the
    // user's config.  Never inject a synthetic -p 22 into the mux identity.
    let port = (bookmark.port != 0).then_some(bookmark.port);

    let protocol = bookmark.protocol().to_ascii_lowercase();
    let sftp_only = match protocol.as_str() {
        "ssh" => bookmark.enable_ssh == Some(false),
        "sftp" => true,
        "ftp" | "ftps" => {
            bail!("FTP/FTPS 书签不能使用 OpenSSH transport；请走 FTP 文件通道")
        }
        "local" | "" => bail!("本地书签不需要 SSH transport"),
        other => bail!("不支持的 transport 协议：{other}"),
    };

    let tempdir = make_tempdir()?;
    let files = SessionFiles::new(tempdir.path());
    let proxy = proxy::resolve(bookmark, settings)?;
    let spawn = match build_master_spawn(
        bookmark,
        &host,
        &user,
        port,
        &files,
        sftp_only,
        cwd,
        proxy.as_ref(),
    ) {
        Ok(spawn) => spawn,
        Err(error) => {
            files.scrub_all();
            return Err(error);
        }
    };

    let session = Arc::new(SshSession {
        files,
        _tempdir: tempdir,
        host,
        user,
        port,
        secrets_scrubbed: AtomicBool::new(false),
    });
    Ok((spawn, session))
}

/// Handler for the internal askpass process (`--ssh-askpass <prompt>`).
///
/// Saved credentials are tried first for the first password/passphrase prompt.
/// If the corresponding file is absent, or if OpenSSH asks again after a failed
/// attempt, the prompt is handed to the master's controlling terminal so the
/// user can type a replacement.  Because `SSH_ASKPASS_REQUIRE=force` also sends
/// host-key confirmation here, that prompt is relayed to the PTY for explicit
/// user input; with no PTY it is refused, never auto-approved.
pub fn askpass() -> Result<()> {
    let mut args = env::args_os().skip(1);
    if args.next().as_deref() != Some(OsStr::new(ASKPASS_ARG)) {
        bail!("askpass 只能由内部 --ssh-askpass 入口调用");
    }
    let prompt = args
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join(" ");

    let tty_allowed = env::var_os(ASKPASS_TTY_ENV).as_deref() == Some(OsStr::new("1"));
    let deny_hostkey = env::var_os(ASKPASS_DENY_HOSTKEY_ENV).as_deref() == Some(OsStr::new("1"));
    if is_host_key_prompt(&prompt) {
        if tty_allowed && !deny_hostkey {
            return emit_secret(&prompt_tty_visible(&prompt)?);
        }
        if deny_hostkey {
            bail!("外部 CLI 严格校验主机密钥，拒绝新的或已变更的主机密钥");
        }
        bail!("askpass 没有交互式终端，拒绝自动确认主机密钥");
    }

    let state_dir = env::var_os(ASKPASS_STATE_ENV).map(PathBuf::from);
    let kind = askpass_kind(&prompt);

    if let Some(kind) = kind
        && askpass_owner_matches(env::var_os(ASKPASS_OWNER_ENV).as_deref(), unsafe {
            libc::getppid()
        })
    {
        let path = match kind {
            AskpassKind::Passphrase => env::var_os(ASKPASS_PASSPHRASE_ENV),
            AskpassKind::Password => env::var_os(ASKPASS_PASSWORD_ENV),
        };
        if let Some(path) = path {
            if let Ok(text) = fs::read_to_string(path) {
                let mut secret = Zeroizing::new(text);
                while secret.ends_with('\n') || secret.ends_with('\r') {
                    secret.pop();
                }
                if !secret.is_empty() {
                    if tty_allowed
                        && state_dir
                            .as_deref()
                            .is_some_and(|dir| attempt_was_made(dir, kind))
                    {
                        return emit_secret(&prompt_tty(&prompt)?);
                    }
                    if tty_allowed {
                        if let Some(dir) = state_dir.as_deref() {
                            record_attempt(dir, kind);
                        }
                    }
                    return emit_secret(&secret);
                }
            }
        }
    }

    if tty_allowed {
        return emit_secret(&prompt_tty(&prompt)?);
    }
    bail!("askpass 没有可用的临时凭据或交互式终端")
}

fn emit_secret(secret: &str) -> Result<()> {
    let mut stdout = io::stdout().lock();
    stdout.write_all(secret.as_bytes())?;
    stdout.write_all(b"\n")?;
    stdout.flush()?;
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AskpassKind {
    Password,
    Passphrase,
}

impl AskpassKind {
    fn attempt_file(self) -> &'static str {
        match self {
            Self::Password => "password.used",
            Self::Passphrase => "passphrase.used",
        }
    }
}

fn askpass_kind(prompt: &str) -> Option<AskpassKind> {
    let lower = prompt.to_ascii_lowercase();
    if lower.contains("passphrase") || prompt.contains("密码短语") || prompt.contains("口令短语")
    {
        return Some(AskpassKind::Passphrase);
    }
    if lower.contains("password") || prompt.contains("密码") || prompt.contains("口令") {
        return Some(AskpassKind::Password);
    }
    None
}

fn is_host_key_prompt(prompt: &str) -> bool {
    let lower = prompt.to_ascii_lowercase();
    lower.contains("yes/no")
        || lower.contains("continue connecting")
        || lower.contains("fingerprint")
        || lower.contains("authenticity")
        || lower.contains("host key")
        || prompt.contains("主机密钥")
        || prompt.contains("指纹")
        || prompt.contains("继续连接")
}

fn askpass_owner_matches(owner: Option<&OsStr>, parent_pid: libc::pid_t) -> bool {
    owner.is_none_or(|path| {
        fs::read_to_string(path)
            .ok()
            .and_then(|text| text.trim().parse::<libc::pid_t>().ok())
            == Some(parent_pid)
    })
}

fn attempt_was_made(dir: &Path, kind: AskpassKind) -> bool {
    dir.join(kind.attempt_file()).is_file()
}

fn record_attempt(dir: &Path, kind: AskpassKind) {
    let path = dir.join(kind.attempt_file());
    if let Ok(mut file) = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)
    {
        let _ = file.write_all(b"1");
    }
}

/// Prompt for a secret on the master's controlling terminal.  Prompt text is
/// safe (it comes from OpenSSH); the typed secret is never echoed and is
/// zeroized on drop.
fn prompt_tty(prompt: &str) -> Result<Zeroizing<String>> {
    prompt_tty_mode(prompt, true)
}

/// Host-key confirmation is explicit user input, so it is echoed.
fn prompt_tty_visible(prompt: &str) -> Result<Zeroizing<String>> {
    prompt_tty_mode(prompt, false)
}

fn prompt_tty_mode(prompt: &str, hide_input: bool) -> Result<Zeroizing<String>> {
    let mut tty = OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/tty")
        .context("无法打开 SSH 终端以输入凭据")?;
    let fd = tty.as_raw_fd();

    let mut original: libc::termios = unsafe { std::mem::zeroed() };
    let have_termios = unsafe { libc::tcgetattr(fd, &mut original) } == 0;
    if have_termios {
        let mut changed = original;
        if hide_input {
            changed.c_lflag &= !(libc::ECHO);
        } else {
            changed.c_lflag |= libc::ECHO;
        }
        unsafe {
            libc::tcsetattr(fd, libc::TCSANOW, &changed);
        }
        let _restore = TtyRestore {
            fd,
            original: Some(original),
        };
        read_tty_line(&mut tty, prompt)
    } else {
        read_tty_line(&mut tty, prompt)
    }
}

struct TtyRestore {
    fd: i32,
    original: Option<libc::termios>,
}

impl Drop for TtyRestore {
    fn drop(&mut self) {
        if let Some(original) = self.original.take() {
            unsafe {
                libc::tcsetattr(self.fd, libc::TCSANOW, &original);
            }
        }
    }
}

fn read_tty_line(tty: &mut fs::File, prompt: &str) -> Result<Zeroizing<String>> {
    tty.write_all(prompt.as_bytes())?;
    tty.write_all(b" ")?;
    tty.flush()?;

    let mut bytes = Zeroizing::new(Vec::new());
    let mut byte = [0u8; 1];
    loop {
        match tty.read(&mut byte) {
            Ok(0) => break,
            Ok(_) => match byte[0] {
                b'\n' | b'\r' => break,
                3 => bail!("终端输入已取消"),
                8 | 127 => {
                    bytes.pop();
                }
                value if value == b'\t' || value >= 32 => bytes.push(value),
                _ => {}
            },
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error).context("读取终端凭据失败"),
        }
    }
    let _ = tty.write_all(b"\n");
    let bytes = std::mem::take(&mut *bytes);
    match String::from_utf8(bytes) {
        Ok(secret) => Ok(Zeroizing::new(secret)),
        Err(error) => {
            let mut bytes = error.into_bytes();
            bytes.zeroize();
            bail!("终端输入不是有效的 UTF-8")
        }
    }
}

/// Run a fixed collector script on exactly the selected endpoint.
pub fn exec(endpoint: &Endpoint, script: &str, timeout: Duration) -> Result<String> {
    if script.as_bytes().contains(&0) {
        bail!("监控脚本包含 NUL 字节");
    }
    run_tool(endpoint, "sh", &["-c", script], timeout)
}

/// Inspect only the controlling PTY child of the current SSH master on Linux.
/// A mux exec channel has no TTY; its parent sshd also owns the login shell.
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
        .filter(|path| !path.contains('\0') && Path::new(path).is_absolute())
        .context("未收到当前 SSH 会话的绝对目录")?;
    Ok(PathBuf::from(path))
}

/// Run a tool with literal arguments, over the same authenticated mux as the terminal.
pub(super) fn exec_args(
    endpoint: &Endpoint,
    program: &str,
    args: &[&str],
    timeout: Duration,
) -> Result<String> {
    if program.is_empty() || program.contains('\0') || args.iter().any(|arg| arg.contains('\0')) {
        bail!("工具参数无效");
    }
    run_tool(endpoint, program, args, timeout)
}

fn run_tool(
    endpoint: &Endpoint,
    program: &str,
    args: &[&str],
    timeout: Duration,
) -> Result<String> {
    let timeout = timeout.clamp(MONITOR_MIN_TIMEOUT, MONITOR_MAX_TIMEOUT);

    let (mut command, label) = match endpoint {
        Endpoint::Local => {
            let mut command = Command::new(program);
            command.args(args);
            (command, "本地工具命令")
        }
        Endpoint::Ssh(session) => {
            if !session.is_ready() {
                bail!("SSH 主连接未就绪，拒绝新建监控连接");
            }
            let mut command = Command::new("ssh");
            append_ssh_mux_args(&mut command, session);
            command
                .arg("-T")
                .arg("-o")
                .arg("LogLevel=ERROR")
                .arg("-o")
                .arg("ClearAllForwardings=yes");
            append_destination(&mut command, session);
            command.arg(remote_tool_command(program, args));
            (command, "SSH 工具命令")
        }
        Endpoint::Ftp(_) => {
            bail!("FTP 端点不支持 SSH 监控；不会回退到 SSH 连接")
        }
        Endpoint::Unavailable => bail!("连接不可用，无法运行监控命令"),
    };
    command.current_dir(existing_dir_or_home());
    remove_askpass_env(&mut command);

    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    isolate_child(&mut command);
    let mut child = command
        .spawn()
        .with_context(|| format!("无法启动{label}"))?;

    let stdout = child.stdout.take().context("监控命令缺少 stdout 管道")?;
    let stderr = child.stderr.take().context("监控命令缺少 stderr 管道")?;
    let mut out = CaptureReader::spawn(stdout);
    let mut err = CaptureReader::spawn(stderr);

    let deadline = Instant::now() + timeout;
    let mut status: Option<ExitStatus> = None;
    let mut timed_out = false;
    loop {
        if status.is_none() {
            status = child.try_wait().context("等待监控命令结束失败")?;
        }
        if status.is_some() && out.is_done() && err.is_done() {
            break;
        }
        if Instant::now() >= deadline {
            timed_out = true;
            if status.is_none() {
                kill_process_group(&mut child);
                let _ = child.wait();
            }
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }

    if timed_out {
        let grace = Instant::now() + Duration::from_millis(500);
        while (!out.is_done() || !err.is_done()) && Instant::now() < grace {
            thread::sleep(Duration::from_millis(5));
        }
        let stdout_text = out.take().map(|capture| capture.text).unwrap_or_default();
        let stderr_text = err.take().map(|capture| capture.text).unwrap_or_default();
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
    let stderr_text = err.take().map(|capture| capture.text).unwrap_or_default();
    let status = status.context("监控命令结束状态丢失")?;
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

fn build_master_spawn(
    bookmark: &Bookmark,
    host: &str,
    user: &str,
    port: Option<u16>,
    files: &SessionFiles,
    sftp_only: bool,
    cwd: &Path,
    proxy: Option<&Proxy>,
) -> Result<Spawn> {
    let mut argv: Vec<OsString> = vec![OsString::from("ssh")];
    argv.extend(build_master_args(
        bookmark, host, user, port, files, sftp_only, proxy,
    )?);

    if !sftp_only && let Some(command) = remote_login_command(bookmark) {
        argv.push(command.into());
    }

    Ok(Spawn {
        argv,
        env: spawn_environment(bookmark, files),
        cwd: existing_dir_or_home_from(cwd),
    })
}

fn remote_login_command(bookmark: &Bookmark) -> Option<String> {
    let directory = bookmark.start_directory.trim();
    if directory.is_empty() {
        return None;
    }
    // Only the home prefix is expanded. The rest is a literal path.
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

fn spawn_environment(bookmark: &Bookmark, files: &SessionFiles) -> Vec<(OsString, OsString)> {
    let mut environment = Vec::new();
    if !bookmark.password.is_empty() || !bookmark.passphrase.is_empty() {
        environment.push((
            OsString::from("SSH_ASKPASS"),
            files.askpass.as_os_str().to_os_string(),
        ));
        environment.push((
            OsString::from("SSH_ASKPASS_REQUIRE"),
            OsString::from("force"),
        ));
        environment.push((
            OsString::from(ASKPASS_PASSWORD_ENV),
            files.password.as_os_str().to_os_string(),
        ));
        environment.push((
            OsString::from(ASKPASS_PASSPHRASE_ENV),
            files.passphrase.as_os_str().to_os_string(),
        ));
        environment.push((OsString::from(ASKPASS_TTY_ENV), OsString::from("1")));
        environment.push((
            OsString::from(ASKPASS_STATE_ENV),
            files.dir.as_os_str().to_os_string(),
        ));
    }
    if bookmark.use_ssh_agent != Some(false) {
        let agent = bookmark.ssh_agent.trim();
        if !agent.is_empty() {
            environment.push((OsString::from("SSH_AUTH_SOCK"), OsString::from(agent)));
        }
    }
    environment
}

fn build_master_args(
    bookmark: &Bookmark,
    host: &str,
    user: &str,
    port: Option<u16>,
    files: &SessionFiles,
    sftp_only: bool,
    proxy: Option<&Proxy>,
) -> Result<Vec<OsString>> {
    let mut args: Vec<OsString> = Vec::new();
    args.push("-M".into());
    if sftp_only {
        // No remote shell for file-only bookmarks; authentication still runs
        // in the spawned PTY so host verification stays interactive.
        args.push("-N".into());
    } else {
        args.push("-t".into());
    }
    args.push("-S".into());
    args.push(files.control.as_os_str().to_os_string());

    push_o(&mut args, "ControlMaster", "yes");
    push_o(&mut args, "ControlPersist", "no");
    // First use is confirmed by the user in the master's PTY.  Never
    // accept-new, never auto-approve; non-interactive clients use `yes`.
    push_o(&mut args, "StrictHostKeyChecking", "ask");
    push_o(&mut args, "BatchMode", "no");
    push_o(&mut args, "ConnectTimeout", "15");
    push_o(&mut args, "ServerAliveInterval", "30");
    push_o(&mut args, "ServerAliveCountMax", "3");
    push_o(&mut args, "TCPKeepAlive", "yes");

    let has_password = write_saved_credentials(bookmark, files)?;
    if has_password {
        // An explicitly stored password must remain usable even if the user's
        // config disables interactive auth for other hosts.
        push_o(&mut args, "PasswordAuthentication", "yes");
        push_o(&mut args, "KbdInteractiveAuthentication", "yes");
    }

    let identities = write_identity_files(bookmark, files)?;
    let agent_path = bookmark_agent_path(bookmark);
    if bookmark.agent_forward && bookmark.use_ssh_agent == Some(false) {
        bail!("已禁用 SSH agent，但书签同时请求 agent forwarding");
    }
    push_identity_args(
        &mut args,
        bookmark,
        files,
        identities,
        agent_path.as_deref(),
    );
    if bookmark.agent_forward {
        push_o(&mut args, "ForwardAgent", "yes");
    }
    if bookmark.x11 {
        args.push("-X".into());
    }

    let tunnel_args = parse_tunnels(&bookmark.ssh_tunnels)?;
    if !tunnel_args.is_empty() {
        push_o(&mut args, "ExitOnForwardFailure", "yes");
        args.extend(tunnel_args.into_iter().map(OsString::from));
    }

    let route = resolve_route(bookmark, proxy)?;
    push_route_args(&mut args, files, &route, proxy)?;
    push_destination(&mut args, host, user, port);
    Ok(args)
}

struct Route {
    jump: Option<String>,
    proxy_command: Option<String>,
}

fn resolve_route(bookmark: &Bookmark, proxy: Option<&Proxy>) -> Result<Route> {
    let hop_targets = parse_hoppings(&bookmark.connection_hoppings)?;
    let explicit_jump = bookmark.proxy_jump.trim();
    let proxy_command = bookmark.proxy_command.trim();
    let jump = if !explicit_jump.is_empty() {
        if !hop_targets.is_empty() {
            bail!("proxyJump 与 connectionHoppings 同时存在，无法可靠合并");
        }
        Some(validate_proxy_jump(explicit_jump)?)
    } else if !hop_targets.is_empty() {
        Some(hop_targets.join(","))
    } else {
        None
    };
    if !proxy_command.is_empty() {
        if jump.is_some() {
            bail!("proxyJump 与 proxyCommand 互斥，OpenSSH 无法同时使用");
        }
        if proxy.is_some() {
            bail!("会话代理与自定义 proxyCommand 互斥；请只选择一种连接方式");
        }
        validate_proxy_command(proxy_command)?;
    }
    if proxy.is_some() && jump.is_some() {
        bail!("会话代理与 proxyJump/connectionHoppings 互斥；请只选择一种连接方式");
    }
    Ok(Route {
        jump,
        proxy_command: (!proxy_command.is_empty()).then(|| proxy_command.to_owned()),
    })
}

fn push_route_args(
    args: &mut Vec<OsString>,
    files: &SessionFiles,
    route: &Route,
    proxy: Option<&Proxy>,
) -> Result<()> {
    if let Some(proxy_command) = route.proxy_command.as_deref() {
        push_o(args, "ProxyCommand", proxy_command);
    }
    if let Some(jump) = route.jump.as_deref() {
        args.push("-J".into());
        args.push(OsString::from(jump));
    }
    if let Some(session_proxy) = proxy {
        // A jump host from ~/.ssh/config would bypass the selected proxy.
        push_o(args, "ProxyJump", "none");
        proxy::write_session_config(session_proxy, &files.proxy_config)?;
        proxy::write_command_wrapper(&files.proxy_config, &files.proxy_command)?;
        push_o(
            args,
            "ProxyCommand",
            &proxy::ssh_command(&files.proxy_command),
        );
    }
    Ok(())
}

fn write_saved_credentials(bookmark: &Bookmark, files: &SessionFiles) -> Result<bool> {
    if !bookmark.password.is_empty() {
        reject_line_breaks("password", &bookmark.password)?;
        write_private_file(&files.password, bookmark.password.as_bytes(), 0o600)?;
    }
    if !bookmark.passphrase.is_empty() {
        reject_line_breaks("passphrase", &bookmark.passphrase)?;
        write_private_file(&files.passphrase, bookmark.passphrase.as_bytes(), 0o600)?;
    }
    write_askpass_wrapper(files)?;
    Ok(!bookmark.password.is_empty())
}

fn write_identity_files(bookmark: &Bookmark, files: &SessionFiles) -> Result<usize> {
    let mut identities = 0usize;
    if !bookmark.private_key.is_empty() {
        write_private_file(&files.identity, bookmark.private_key.as_bytes(), 0o600)?;
        identities += 1;
    }
    if !bookmark.private_key_path.trim().is_empty() {
        identities += 1;
    }
    if !bookmark.certificate.is_empty() {
        write_private_file(&files.certificate, bookmark.certificate.as_bytes(), 0o600)?;
    }
    Ok(identities)
}

fn bookmark_agent_path(bookmark: &Bookmark) -> Option<String> {
    if bookmark.use_ssh_agent == Some(false) {
        return None;
    }
    let path = bookmark.ssh_agent.trim();
    (!path.is_empty()).then(|| path.to_owned())
}

fn push_identity_args(
    args: &mut Vec<OsString>,
    bookmark: &Bookmark,
    files: &SessionFiles,
    identities: usize,
    agent_path: Option<&str>,
) {
    if !bookmark.private_key.is_empty() {
        args.push("-i".into());
        args.push(files.identity.as_os_str().to_os_string());
    }
    if !bookmark.private_key_path.trim().is_empty() {
        args.push("-i".into());
        args.push(OsString::from(bookmark.private_key_path.trim()));
    }
    if !bookmark.certificate.is_empty() {
        push_assignment(args, "CertificateFile", files.certificate.as_os_str());
    }
    if !bookmark.certificate_path.trim().is_empty() {
        push_assignment(
            args,
            "CertificateFile",
            OsStr::new(bookmark.certificate_path.trim()),
        );
    }
    if let Some(path) = agent_path {
        push_assignment(args, "IdentityAgent", OsStr::new(path));
    } else if bookmark.use_ssh_agent == Some(false) {
        push_o(args, "IdentityAgent", "none");
    }
    if identities > 0 && agent_path.is_none() && !bookmark.agent_forward {
        push_o(args, "IdentitiesOnly", "yes");
    }
}

fn push_destination(args: &mut Vec<OsString>, host: &str, user: &str, port: Option<u16>) {
    if !user.is_empty() {
        args.push("-l".into());
        args.push(OsString::from(user));
    }
    if let Some(port) = port {
        args.push("-p".into());
        args.push(OsString::from(port.to_string()));
    }
    args.push("--".into());
    args.push(OsString::from(host));
}

/// A CLI SSH process plus the private session directory its credentials live
/// in.  The directory must stay alive until the process exits.
struct CliSsh {
    command: Command,
    files: SessionFiles,
    _tempdir: TempDir,
}

impl CliSsh {
    fn run(mut self) -> Result<i32> {
        let status = self
            .command
            .status()
            .context("无法启动 ssh，请确认已安装 OpenSSH")?;
        Ok(status
            .code()
            .unwrap_or_else(|| 128 + status.signal().unwrap_or(1)))
    }
}

impl Drop for CliSsh {
    fn drop(&mut self) {
        self.files.scrub_all();
    }
}

/// Run a saved SSH bookmark as a headless command or an interactive shell.
///
/// Route selection, saved credentials and identity files come from the same
/// helpers as the GUI transport.  The CLI deliberately adds no agent, X11 or
/// tunnel forwarding, always verifies host keys, and never prompts for input
/// unless `interactive` was requested on a real terminal.
pub(crate) fn run_cli_ssh(
    bookmark: &Bookmark,
    settings: &WorkspaceData,
    remote_command: Option<&[String]>,
    interactive: bool,
) -> Result<i32> {
    prepare_cli_ssh(bookmark, settings, remote_command, interactive)?.run()
}

fn prepare_cli_ssh(
    bookmark: &Bookmark,
    settings: &WorkspaceData,
    remote_command: Option<&[String]>,
    interactive: bool,
) -> Result<CliSsh> {
    let host = validate_host(&bookmark.host)?;
    let user = validate_user(&bookmark.username)?;
    let port = (bookmark.port != 0).then_some(bookmark.port);
    let tempdir = make_tempdir()?;
    let files = SessionFiles::new(tempdir.path());
    let proxy = proxy::resolve(bookmark, settings)?;
    let route = resolve_route(bookmark, proxy.as_ref())?;

    let has_password = write_saved_credentials(bookmark, &files)?;
    let has_passphrase = !bookmark.passphrase.is_empty();
    let has_secret = has_password || has_passphrase;
    let identities = write_identity_files(bookmark, &files)?;
    let agent_path = bookmark_agent_path(bookmark);

    let mut args: Vec<OsString> = Vec::new();
    push_o(&mut args, "StrictHostKeyChecking", "yes");
    push_o(&mut args, "VerifyHostKeyDNS", "no");
    push_o(&mut args, "ControlPath", "none");
    push_o(&mut args, "PermitLocalCommand", "no");
    push_o(&mut args, "RemoteCommand", "none");
    push_o(&mut args, "ClearAllForwardings", "yes");
    push_o(&mut args, "ForwardAgent", "no");
    push_o(&mut args, "ForwardX11", "no");
    push_o(&mut args, "ConnectTimeout", "15");
    push_o(&mut args, "TCPKeepAlive", "yes");
    if has_password {
        push_o(&mut args, "PasswordAuthentication", "yes");
        push_o(&mut args, "KbdInteractiveAuthentication", "yes");
    }
    if interactive {
        args.push("-t".into());
        push_o(&mut args, "BatchMode", "no");
    } else {
        args.push("-T".into());
        if has_secret {
            push_o(&mut args, "BatchMode", "no");
            // A wrong saved secret must not be retried forever.
            push_o(&mut args, "NumberOfPasswordPrompts", "1");
        } else {
            // No saved secret: never leave a headless command waiting on a
            // password, passphrase or host-key prompt.
            push_o(&mut args, "BatchMode", "yes");
        }
    }
    push_identity_args(
        &mut args,
        bookmark,
        &files,
        identities,
        agent_path.as_deref(),
    );
    // Keep the user's OpenSSH route when the bookmark has no explicit override.
    push_route_args(&mut args, &files, &route, proxy.as_ref())?;
    // Options including -l and -p precede the end-of-options marker.
    push_destination(&mut args, &host, &user, port);

    let owner = files.dir.join("cli-ssh.pid");
    // Record the PID before exec. Askpass is inherited by jump clients, but only
    // the target client, whose PID is unchanged by exec, may use saved secrets.
    let mut command = Command::new("/bin/sh");
    command
        .args([
            "-c",
            "printf '%s\\n' \"$$\" > \"$1\" || exit 1; shift; exec \"$@\"",
            "miter-ssh",
        ])
        .arg(&owner)
        .arg("ssh")
        .args(&args);
    remove_askpass_env(&mut command);
    command
        .env("SSH_ASKPASS", &files.askpass)
        .env("SSH_ASKPASS_REQUIRE", "force")
        .env(ASKPASS_OWNER_ENV, &owner)
        .env(ASKPASS_DENY_HOSTKEY_ENV, "1");
    if has_secret {
        command
            .env(ASKPASS_PASSWORD_ENV, &files.password)
            .env(ASKPASS_PASSPHRASE_ENV, &files.passphrase)
            .env(ASKPASS_STATE_ENV, &files.dir);
    }
    if interactive {
        command.env(ASKPASS_TTY_ENV, "1");
    }

    if interactive {
        command
            .stdin(Stdio::inherit())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit());
    } else {
        command
            .stdin(Stdio::null())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit());
    }
    if let Some(parts) = remote_command {
        let remote = if let [script] = parts {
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
        };
        command.arg(remote);
    } else if interactive && let Some(login) = remote_login_command(bookmark) {
        command.arg(login);
    }

    Ok(CliSsh {
        command,
        files,
        _tempdir: tempdir,
    })
}

fn append_ssh_mux_args(command: &mut Command, session: &SshSession) {
    command
        .arg("-S")
        .arg(&session.files.control)
        .arg("-o")
        .arg("ControlMaster=no")
        .arg("-o")
        .arg("ProxyJump=none")
        .arg("-o")
        .arg("ProxyCommand=false")
        .arg("-o")
        .arg("BatchMode=yes")
        .arg("-o")
        .arg("ConnectTimeout=10");
}

fn append_destination(command: &mut Command, session: &SshSession) {
    if !session.user.is_empty() {
        command.arg("-l").arg(&session.user);
    }
    if let Some(port) = session.port {
        command.arg("-p").arg(port.to_string());
    }
    command.arg(&session.host);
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

fn write_askpass_wrapper(files: &SessionFiles) -> Result<()> {
    let exe = env::current_exe().context("无法定位当前程序以生成 askpass 助手")?;
    let mut script = Vec::with_capacity(exe.as_os_str().as_bytes().len() + 48);
    script.extend_from_slice(b"#!/bin/sh\nexec ");
    script.extend_from_slice(&shell_quote_bytes(exe.as_os_str().as_bytes()));
    script.extend_from_slice(b" ");
    script.extend_from_slice(ASKPASS_ARG.as_bytes());
    script.extend_from_slice(b" \"$@\"\n");

    let mut file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o700)
        .open(&files.askpass)
        .with_context(|| format!("无法创建 askpass 助手：{}", files.askpass.display()))?;
    file.write_all(&script)?;
    file.sync_all()?;
    let _ = fs::set_permissions(&files.askpass, fs::Permissions::from_mode(0o700));
    Ok(())
}

fn make_tempdir() -> Result<TempDir> {
    let candidate = tempfile::Builder::new()
        .prefix("misaki-ssh-")
        .tempdir()
        .context("无法创建 SSH 会话临时目录")?;
    if tempdir_is_usable(&candidate) {
        return Ok(candidate);
    }
    drop(candidate);

    let fallback = tempfile::Builder::new()
        .prefix("misaki-s-")
        .tempdir_in("/tmp")
        .context("无法创建短路径 SSH 会话临时目录")?;
    if !tempdir_is_usable(&fallback) {
        bail!("临时目录路径过长或包含控制字符，无法建立 ControlPath");
    }
    Ok(fallback)
}

fn tempdir_is_usable(dir: &TempDir) -> bool {
    let path = dir.path();
    let Some(text) = path.to_str() else {
        return false;
    };
    if text.chars().any(char::is_control) {
        return false;
    }
    let control = path.join("control.sock");
    control.as_os_str().as_bytes().len() <= UNIX_SOCKET_PATH_LIMIT
}

fn write_private_file(path: &Path, bytes: &[u8], mode: u32) -> Result<()> {
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(mode)
        .open(path)
        .with_context(|| format!("无法创建 SSH 会话文件：{}", path.display()))?;
    file.write_all(bytes)?;
    file.sync_all()?;
    // The process umask can only make it stricter, but set the mode
    // explicitly so keys are never readable by group/other.
    let _ = fs::set_permissions(path, fs::Permissions::from_mode(mode));
    Ok(())
}

fn secure_remove(path: &Path) {
    if let Ok(metadata) = fs::metadata(path) {
        if metadata.is_file() {
            if let Ok(mut file) = OpenOptions::new().write(true).open(path) {
                let zeros = [0u8; 512];
                let mut left = metadata.len();
                while left > 0 {
                    let chunk = (left as usize).min(zeros.len());
                    if file.write_all(&zeros[..chunk]).is_err() {
                        break;
                    }
                    left -= chunk as u64;
                }
                let _ = file.sync_all();
            }
        }
    }
    let _ = fs::remove_file(path);
}

fn kill_process_group(child: &mut Child) {
    let pid = child.id() as i32;
    if pid > 0 {
        unsafe {
            libc::kill(-pid, libc::SIGKILL);
        }
    }
    let _ = child.kill();
}

fn isolate_child(command: &mut Command) {
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(io::Error::last_os_error());
            }
            #[cfg(target_os = "linux")]
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM) != 0 {
                return Err(io::Error::last_os_error());
            }
            #[cfg(target_os = "linux")]
            if libc::getppid() == 1 {
                return Err(io::Error::from_raw_os_error(libc::ESRCH));
            }
            Ok(())
        });
    }
}

fn remove_askpass_env(command: &mut Command) {
    command
        .env_remove("SSH_ASKPASS")
        .env_remove("SSH_ASKPASS_REQUIRE")
        .env_remove(ASKPASS_PASSWORD_ENV)
        .env_remove(ASKPASS_PASSPHRASE_ENV)
        .env_remove(ASKPASS_TTY_ENV)
        .env_remove(ASKPASS_STATE_ENV)
        .env_remove(ASKPASS_DENY_HOSTKEY_ENV)
        .env_remove(ASKPASS_OWNER_ENV);
}

fn not_ready_command(message: &str) -> Command {
    let mut command = Command::new("sh");
    command
        .arg("-c")
        .arg("printf '%s\\n' \"$1\" >&2; exit 1")
        .arg("misaki-ssh")
        .arg(message);
    command
}

fn existing_dir_or_home() -> PathBuf {
    existing_dir_or_home_from(&home_dir())
}

fn existing_dir_or_home_from(path: &Path) -> PathBuf {
    if path.is_dir() {
        path.to_path_buf()
    } else {
        let home = home_dir();
        if home.is_dir() {
            home
        } else {
            PathBuf::from("/")
        }
    }
}

fn describe_status(status: ExitStatus) -> String {
    if let Some(code) = status.code() {
        format!("退出码 {code}")
    } else if let Some(signal) = status.signal() {
        format!("信号 {signal}")
    } else {
        status.to_string()
    }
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

fn validate_proxy_jump(raw: &str) -> Result<String> {
    let jump = raw.trim();
    if jump.is_empty() {
        bail!("proxyJump 为空");
    }
    if jump.starts_with('-') || jump.chars().any(|ch| ch.is_control() || ch.is_whitespace()) {
        bail!("proxyJump 包含非法字符");
    }
    Ok(jump.to_owned())
}

fn validate_proxy_command(raw: &str) -> Result<()> {
    if raw.chars().any(char::is_control) {
        bail!("proxyCommand 包含控制字符");
    }
    Ok(())
}

fn reject_line_breaks(name: &str, value: &str) -> Result<()> {
    if value.contains('\n') || value.contains('\r') {
        bail!("{name} 包含换行，无法通过 askpass 安全传递");
    }
    Ok(())
}

fn parse_hoppings(values: &[serde_json::Value]) -> Result<Vec<String>> {
    let mut targets = Vec::new();
    for (index, value) in values.iter().enumerate() {
        if value.get("enabled").and_then(|v| v.as_bool()) == Some(false) {
            continue;
        }
        match value {
            serde_json::Value::String(target) => {
                let target = target.trim();
                if target.is_empty() {
                    bail!("第 {} 个跳板机为空", index + 1);
                }
                validate_hop_target(target)?;
                targets.push(target.to_owned());
            }
            serde_json::Value::Object(map) => {
                for key in ["password", "passphrase", "privateKey", "private_key"] {
                    if map
                        .get(key)
                        .and_then(|v| v.as_str())
                        .is_some_and(|v| !v.is_empty())
                    {
                        bail!(
                            "第 {} 个跳板机带有独立凭据；请改用 SSH config/agent，transport 不会把密码写入参数",
                            index + 1
                        );
                    }
                }
                let host = json_text(value, &["host", "hostname"])
                    .with_context(|| format!("第 {} 个跳板机缺少 host", index + 1))?;
                let host = validate_host(&host)?;
                let user = json_text(value, &["username", "user"]).unwrap_or_default();
                let user = validate_user(&user)?;
                if !user.is_empty() && host.contains('@') {
                    bail!("第 {} 个跳板机同时包含用户名和 user@host", index + 1);
                }
                let port = json_port(value).unwrap_or(0);
                let mut target = String::new();
                if !user.is_empty() {
                    target.push_str(&user);
                    target.push('@');
                }
                target.push_str(&hop_host(&host));
                if port != 0 && port != 22 {
                    target.push(':');
                    target.push_str(&port.to_string());
                }
                validate_hop_target(&target)?;
                targets.push(target);
            }
            _ => bail!("第 {} 个跳板机格式无法识别", index + 1),
        }
    }
    Ok(targets)
}

fn validate_hop_target(target: &str) -> Result<()> {
    if target.starts_with('-')
        || target
            .chars()
            .any(|ch| ch.is_control() || ch.is_whitespace())
    {
        bail!("跳板机目标包含非法字符");
    }
    Ok(())
}

fn hop_host(host: &str) -> String {
    if host.contains(':') && !(host.starts_with('[') && host.ends_with(']')) {
        format!("[{host}]")
    } else {
        host.to_owned()
    }
}

fn parse_tunnels(values: &[serde_json::Value]) -> Result<Vec<String>> {
    let mut args = Vec::new();
    for (index, value) in values.iter().enumerate() {
        if value.get("enabled").and_then(|v| v.as_bool()) == Some(false)
            || value.get("disabled").and_then(|v| v.as_bool()) == Some(true)
        {
            continue;
        }
        if !value.is_object() {
            bail!("第 {} 个 SSH 隧道格式无法识别", index + 1);
        }
        let kind = json_text(value, &["type", "kind", "tunnelType"])
            .unwrap_or_else(|| "local".to_owned())
            .to_ascii_lowercase();
        let bind = json_text(value, &["bindAddress", "bind_address", "bind"]);
        let bind = match bind.as_deref() {
            Some(value) if !value.trim().is_empty() => Some(format_forward_host(value.trim())?),
            _ => None,
        };
        let local_port = json_port(value)
            .or_else(|| json_port_named(value, &["localPort", "local_port", "localport"]))
            .with_context(|| format!("第 {} 个 SSH 隧道缺少本地端口", index + 1))?;
        if local_port == 0 {
            bail!("第 {} 个 SSH 隧道本地端口为 0", index + 1);
        }

        let arg = match kind.as_str() {
            "local" | "l" => {
                let remote = json_text(
                    value,
                    &[
                        "remoteAddress",
                        "remote_address",
                        "remoteHost",
                        "remote_host",
                        "host",
                    ],
                )
                .unwrap_or_else(|| "127.0.0.1".to_owned());
                let remote = format_forward_host(remote.trim())?;
                let remote_port =
                    json_port_named(value, &["remotePort", "remote_port", "remoteport"])
                        .with_context(|| format!("第 {} 个 SSH 隧道缺少远端端口", index + 1))?;
                if remote_port == 0 {
                    bail!("第 {} 个 SSH 隧道远端端口为 0", index + 1);
                }
                match bind {
                    Some(bind) => {
                        format!("-L{bind}:{local_port}:{remote}:{remote_port}")
                    }
                    None => format!("-L{local_port}:{remote}:{remote_port}"),
                }
            }
            "remote" | "r" | "reverse" => {
                let local = json_text(
                    value,
                    &["localAddress", "local_address", "remoteHost", "host"],
                )
                .unwrap_or_else(|| "127.0.0.1".to_owned());
                let local = format_forward_host(local.trim())?;
                let remote_port =
                    json_port_named(value, &["remotePort", "remote_port", "remoteport"])
                        .with_context(|| format!("第 {} 个 SSH 隧道缺少远端监听端口", index + 1))?;
                if remote_port == 0 {
                    bail!("第 {} 个 SSH 隧道远端监听端口为 0", index + 1);
                }
                match bind {
                    Some(bind) => {
                        format!("-R{bind}:{remote_port}:{local}:{local_port}")
                    }
                    None => format!("-R{remote_port}:{local}:{local_port}"),
                }
            }
            "dynamic" | "d" | "socks" | "socks5" => {
                let port =
                    json_port_named(value, &["localPort", "local_port", "localport", "port"])
                        .unwrap_or(local_port);
                match bind {
                    Some(bind) => format!("-D{bind}:{port}"),
                    None => format!("-D{port}"),
                }
            }
            other => bail!("第 {} 个 SSH 隧道类型不受支持：{other}", index + 1),
        };
        args.push(arg);
    }
    Ok(args)
}

fn json_text(value: &serde_json::Value, keys: &[&str]) -> Option<String> {
    for key in keys {
        if let Some(text) = value.get(*key).and_then(|v| v.as_str()) {
            if !text.trim().is_empty() {
                return Some(text.trim().to_owned());
            }
        }
    }
    None
}

fn json_port(value: &serde_json::Value) -> Option<u16> {
    json_port_named(value, &["port"])
}

fn json_port_named(value: &serde_json::Value, keys: &[&str]) -> Option<u16> {
    for key in keys {
        let Some(raw) = value.get(*key) else {
            continue;
        };
        if let Some(number) = raw.as_u64() {
            if let Ok(port) = u16::try_from(number) {
                return Some(port);
            }
        }
        if let Some(text) = raw.as_str() {
            if let Ok(port) = text.trim().parse::<u16>() {
                return Some(port);
            }
        }
    }
    None
}

fn format_forward_host(raw: &str) -> Result<String> {
    if raw.is_empty() {
        bail!("转发地址为空");
    }
    if raw.starts_with('-') || raw.chars().any(|ch| ch.is_control() || ch.is_whitespace()) {
        bail!("转发地址包含非法字符");
    }
    if raw.contains(':') && !(raw.starts_with('[') && raw.ends_with(']')) {
        Ok(format!("[{raw}]"))
    } else {
        Ok(raw.to_owned())
    }
}

fn push_o(args: &mut Vec<OsString>, name: &str, value: &str) {
    let mut assignment = OsString::from(name);
    assignment.push("=");
    assignment.push(value);
    args.push("-o".into());
    args.push(assignment);
}

fn push_assignment(args: &mut Vec<OsString>, name: &str, value: &OsStr) {
    let mut assignment = OsString::from(name);
    assignment.push("=");
    assignment.push(value);
    args.push("-o".into());
    args.push(assignment);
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
        // In single quotes fish decodes backslashes that POSIX shells leave literal.
        match byte {
            b'\'' => out.extend_from_slice(b"'\\''"),
            b'\\' => out.extend_from_slice(b"'\\\\'"),
            _ => out.push(byte),
        }
    }
    out.push(b'\'');
    out
}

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
        // Dropping the handle detaches a reader that is still blocked on a pipe
        // held by a daemonised descendant.  The monitor timeout has already
        // killed the process group; we do not block the UI waiting for a
        // hostile script's leaked descriptor.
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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn local(script: &str, timeout_ms: u64) -> Result<String> {
        exec(&Endpoint::Local, script, Duration::from_millis(timeout_ms))
    }

    #[test]
    fn shell_quoting_blocks_command_substitution() {
        assert_eq!(shell_quote("plain"), "'plain'");
        assert_eq!(shell_quote("a b"), "'a b'");
        assert_eq!(shell_quote("a'b"), "'a'\\''b'");
        assert_eq!(shell_quote("$(touch /tmp/pwned)"), "'$(touch /tmp/pwned)'");
        assert_eq!(shell_quote("`id`; rm -rf /"), "'`id`; rm -rf /'");
    }

    #[test]
    fn host_key_prompts_are_recognized_and_never_answered() {
        assert!(is_host_key_prompt(
            "Are you sure you want to continue connecting (yes/no/[fingerprint])?"
        ));
        assert!(is_host_key_prompt(
            "The authenticity of host 'example.com' can't be established."
        ));
        assert!(!is_host_key_prompt("user@example.com's password:"));
    }

    #[test]
    fn host_validation_rejects_option_injection() {
        assert!(validate_host("-oProxyCommand=touch /tmp/pwned").is_err());
        assert!(validate_host("host name").is_err());
        assert!(validate_host("host\nname").is_err());
        assert!(validate_host("").is_err());
        assert_eq!(
            validate_host("user@example.com").unwrap(),
            "user@example.com"
        );
        assert_eq!(validate_host("::1").unwrap(), "::1");
    }

    #[test]
    fn askpass_never_answers_host_key_prompts() {
        assert_eq!(
            askpass_kind("user@host's password: "),
            Some(AskpassKind::Password)
        );
        assert_eq!(
            askpass_kind("Enter passphrase for key '/home/u/.ssh/id_ed25519':"),
            Some(AskpassKind::Passphrase)
        );
        assert_eq!(askpass_kind("请输入密码："), Some(AskpassKind::Password));
        assert!(is_host_key_prompt(
            "Are you sure you want to continue connecting (yes/no/[fingerprint])?"
        ));
        assert_eq!(askpass_kind("Verification code:"), None);
    }

    #[test]
    fn terminal_spawn_is_the_master_and_sftp_only_uses_n() {
        let directory = tempfile::tempdir().unwrap();
        let files = SessionFiles::new(directory.path());
        let bookmark = Bookmark {
            host: "example.com".into(),
            username: "u".into(),
            ..Bookmark::default()
        };

        let terminal = build_master_spawn(
            &bookmark,
            "example.com",
            "u",
            None,
            &files,
            false,
            Path::new("/"),
            None,
        )
        .unwrap();
        let argv: Vec<String> = terminal
            .argv
            .iter()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert!(argv.iter().any(|arg| arg == "-M"));
        assert!(argv.iter().any(|arg| arg == "-t"));
        assert!(!argv.iter().any(|arg| arg == "-N"));
        assert!(argv.iter().any(|arg| arg == "ControlMaster=yes"));
        assert!(argv.iter().any(|arg| arg == "StrictHostKeyChecking=ask"));
        assert!(!argv.iter().any(|arg| arg == "-p"));

        let file_only = build_master_spawn(
            &bookmark,
            "example.com",
            "u",
            None,
            &files,
            true,
            Path::new("/"),
            None,
        )
        .unwrap();
        let argv: Vec<String> = file_only
            .argv
            .iter()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert!(argv.iter().any(|arg| arg == "-N"));
        assert!(!argv.iter().any(|arg| arg == "-t"));
    }

    #[test]
    fn ssh_start_directory_survives_posix_and_fish_login_shells() {
        let directory = tempfile::tempdir().unwrap();
        let files = SessionFiles::new(directory.path());
        let relative = r"project 'sample' \\ notes";
        let target = directory.path().join(relative);
        fs::create_dir(&target).unwrap();
        let probe = directory.path().join("login-shell");
        write_private_file(&probe, b"#!/bin/sh\npwd -P\n", 0o700).unwrap();
        let bookmark = Bookmark {
            host: "example.com".into(),
            start_directory: format!("~/{relative}"),
            ..Bookmark::default()
        };
        let spawn = build_master_spawn(
            &bookmark,
            "example.com",
            "",
            None,
            &files,
            false,
            Path::new("/"),
            None,
        )
        .unwrap();
        let expected = target.canonicalize().unwrap();
        for (shell, flags) in [("sh", &["-c"][..]), ("fish", &["--no-config", "-c"][..])] {
            let result = Command::new(shell)
                .args(flags)
                .arg(spawn.argv.last().unwrap())
                .env("HOME", directory.path())
                .env("SHELL", &probe)
                .output();
            if shell == "fish" && matches!(&result, Err(e) if e.kind() == io::ErrorKind::NotFound) {
                continue;
            }
            let output = result.unwrap();
            assert!(
                output.status.success(),
                "{shell}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            assert_eq!(
                Path::new(String::from_utf8_lossy(&output.stdout).trim_end()),
                expected,
                "{shell}"
            );
        }
    }

    #[test]
    fn sftp_command_is_raw_ssh_subsystem_over_mux() {
        use std::os::unix::net::UnixListener;

        let directory = tempfile::tempdir().unwrap();
        let files = SessionFiles::new(directory.path());
        let _listener = UnixListener::bind(&files.control).unwrap();
        let session = SshSession {
            files,
            _tempdir: directory,
            host: "example.com".into(),
            user: "u".into(),
            port: Some(2222),
            secrets_scrubbed: AtomicBool::new(false),
        };
        let command = session.sftp_command();
        let argv: Vec<String> = command
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert_eq!(argv.last().map(String::as_str), Some("sftp"));
        assert!(argv.iter().any(|arg| arg == "-T"));
        assert!(argv.iter().any(|arg| arg == "-s"));
        assert!(argv.iter().any(|arg| arg == "ControlMaster=no"));
        assert!(argv.iter().any(|arg| arg == "ProxyCommand=false"));
        assert!(argv.iter().any(|arg| arg == "-p"));
        assert!(argv.iter().any(|arg| arg == "2222"));
    }

    #[test]
    fn hopping_credentials_are_refused_instead_of_ignored() {
        let basic = json!([{ "host": "jump.example", "port": 2222, "username": "ops" }]);
        assert_eq!(
            parse_hoppings(basic.as_array().unwrap()).unwrap(),
            vec!["ops@jump.example:2222"]
        );
        let with_password = json!([{ "host": "jump.example", "password": "secret" }]);
        let error = parse_hoppings(with_password.as_array().unwrap()).unwrap_err();
        assert!(error.to_string().contains("独立凭据"));
    }

    #[test]
    fn tunnels_are_built_as_single_argv_words() {
        let values = json!([
            { "type": "local", "localPort": 8080, "remoteAddress": "127.0.0.1", "remotePort": 80 },
            { "type": "remote", "remotePort": 9000, "localAddress": "::1", "localPort": 3000 },
            { "type": "dynamic", "localPort": 1080, "bindAddress": "127.0.0.1" }
        ]);
        assert_eq!(
            parse_tunnels(values.as_array().unwrap()).unwrap(),
            vec![
                "-L8080:127.0.0.1:80",
                "-R9000:[::1]:3000",
                "-D127.0.0.1:1080"
            ]
        );
        let bad = json!([{ "type": "local", "localPort": 1 }]);
        assert!(parse_tunnels(bad.as_array().unwrap()).is_err());
    }

    #[test]
    fn session_proxy_uses_private_wrapper_and_keeps_secrets_out_of_argv() {
        let directory = tempfile::tempdir().unwrap();
        let files = SessionFiles::new(directory.path());
        let proxy = Proxy::parse("http://user:supersecret@127.0.0.1:3128").unwrap();
        let args = build_master_args(
            &Bookmark::default(),
            "example.com",
            "",
            None,
            &files,
            true,
            Some(&proxy),
        )
        .unwrap();
        let argv = args
            .iter()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        let text = argv.join("\n");
        assert!(text.contains("ProxyCommand="), "{text}");
        assert!(text.contains("'%h' %p"), "{text}");
        assert!(!text.contains("supersecret"), "{text}");
        assert!(!text.contains("3128"), "{text}");
        assert!(files.proxy_config.is_file());
        assert!(files.proxy_command.is_file());
        let config = fs::read_to_string(&files.proxy_config).unwrap();
        assert!(
            config.contains("supersecret"),
            "private config must carry it"
        );
        let wrapper = fs::read_to_string(&files.proxy_command).unwrap();
        assert!(wrapper.contains("--proxy-connect"), "{wrapper}");
        assert!(!wrapper.contains("supersecret"), "{wrapper}");

        files.scrub_all();
        assert!(!files.proxy_config.exists());
        assert!(!files.proxy_command.exists());
    }

    #[test]
    fn session_proxy_conflicts_with_explicit_routes() {
        let directory = tempfile::tempdir().unwrap();
        let files = SessionFiles::new(directory.path());
        let proxy = Proxy::parse("socks5://127.0.0.1:1080").unwrap();
        let mut jump = Bookmark::default();
        jump.proxy_jump = "jump.example".into();
        let error = build_master_args(&jump, "example.com", "", None, &files, true, Some(&proxy))
            .unwrap_err();
        assert!(error.to_string().contains("互斥"), "{error}");

        let mut custom = Bookmark::default();
        custom.proxy_command = "nc %h %p".into();
        let error = build_master_args(&custom, "example.com", "", None, &files, true, Some(&proxy))
            .unwrap_err();
        assert!(error.to_string().contains("互斥"), "{error}");

        let direct = build_master_args(
            &Bookmark::default(),
            "example.com",
            "",
            None,
            &files,
            true,
            None,
        )
        .unwrap();
        assert!(
            !direct
                .iter()
                .any(|arg| arg.to_string_lossy().contains("ProxyCommand=")),
            "no proxy must leave the direct path unchanged"
        );
    }

    #[test]
    fn cli_ssh_is_strict_and_does_not_forward() {
        let settings = WorkspaceData::initial();
        let bookmark = Bookmark {
            host: "example.com".into(),
            username: "u".into(),
            password: "secret".into(),
            private_key: "PRIVATE".into(),
            ssh_tunnels: vec![json!({
                "type": "local",
                "localPort": 8080,
                "remoteAddress": "127.0.0.1",
                "remotePort": 80
            })],
            agent_forward: true,
            x11: true,
            ..Bookmark::default()
        };
        let prepared =
            prepare_cli_ssh(&bookmark, &settings, Some(&["echo hi".to_string()]), false).unwrap();
        let args = command_args(&prepared.command);
        assert!(option_present(&args, "StrictHostKeyChecking=yes"));
        assert!(option_present(&args, "VerifyHostKeyDNS=no"));
        assert!(option_present(&args, "ClearAllForwardings=yes"));
        assert!(option_present(&args, "ForwardAgent=no"));
        assert!(option_present(&args, "ForwardX11=no"));
        assert!(option_present(&args, "ControlPath=none"));
        assert!(option_present(&args, "BatchMode=no"));
        assert!(option_present(&args, "NumberOfPasswordPrompts=1"));
        assert!(args.iter().any(|arg| arg == "-T"));
        assert!(!args.iter().any(|arg| arg == "-X"));
        assert!(!args.iter().any(|arg| arg == "-L8080:127.0.0.1:80"));
        let separator = args.iter().position(|arg| arg == "--").unwrap();
        let host = args.iter().position(|arg| arg == "example.com").unwrap();
        assert!(separator < host);
        assert!(args.iter().position(|arg| arg == "-l").unwrap() < separator);
        assert_eq!(args.iter().filter(|arg| *arg == "--").count(), 1);
        assert_eq!(
            args.iter().rev().take(2).cloned().collect::<Vec<_>>(),
            vec![remote_shell_command("echo hi"), "example.com".to_string()]
        );

        let askpass = env_value(&prepared.command, "SSH_ASKPASS").unwrap();
        let wrapper = fs::read_to_string(askpass).unwrap();
        assert!(wrapper.contains("--ssh-askpass"), "{wrapper}");
        assert_eq!(
            env_value(&prepared.command, ASKPASS_DENY_HOSTKEY_ENV).as_deref(),
            Some("1")
        );
        assert!(env_value(&prepared.command, ASKPASS_TTY_ENV).is_none());
        assert!(env_value(&prepared.command, ASKPASS_OWNER_ENV).is_some());
    }

    #[test]
    fn cli_ssh_without_secrets_never_prompts() {
        let settings = WorkspaceData::initial();
        let bookmark = Bookmark {
            host: "example.com".into(),
            ..Bookmark::default()
        };
        let prepared = prepare_cli_ssh(&bookmark, &settings, None, false).unwrap();
        let args = command_args(&prepared.command);
        assert!(option_present(&args, "BatchMode=yes"));
        assert!(env_value(&prepared.command, ASKPASS_PASSWORD_ENV).is_none());
        assert!(args.iter().any(|arg| arg == "-T"));
    }

    #[test]
    fn cli_ssh_jump_guards_saved_target_credentials() {
        let settings = WorkspaceData::initial();
        let bookmark = Bookmark {
            host: "example.com".into(),
            username: "u".into(),
            password: "secret".into(),
            proxy_jump: "jump.example".into(),
            ..Bookmark::default()
        };
        let prepared = prepare_cli_ssh(&bookmark, &settings, None, true).unwrap();
        let args = command_args(&prepared.command);
        assert!(
            args.windows(2)
                .any(|pair| pair[0] == "-J" && pair[1] == "jump.example")
        );
        assert!(args.iter().any(|arg| arg == "-t"));
        assert_eq!(
            env_value(&prepared.command, ASKPASS_OWNER_ENV).as_deref(),
            prepared.files.dir.join("cli-ssh.pid").to_str()
        );
        assert_eq!(
            env_value(&prepared.command, ASKPASS_TTY_ENV).as_deref(),
            Some("1")
        );
    }

    #[test]
    fn saved_credentials_are_bound_to_the_target_process() {
        let dir = tempfile::tempdir().unwrap();
        let owner = dir.path().join("owner");
        assert!(!askpass_owner_matches(Some(owner.as_os_str()), 123));
        fs::write(&owner, "123\n").unwrap();
        assert!(askpass_owner_matches(Some(owner.as_os_str()), 123));
        assert!(!askpass_owner_matches(Some(owner.as_os_str()), 456));
    }

    fn command_args(command: &Command) -> Vec<String> {
        command
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect()
    }

    fn option_present(args: &[String], option: &str) -> bool {
        args.windows(2)
            .any(|pair| pair[0] == "-o" && pair[1] == option)
    }

    fn env_value(command: &Command, key: &str) -> Option<String> {
        command
            .get_envs()
            .find(|(name, _)| *name == OsStr::new(key))
            .and_then(|(_, value)| value)
            .map(|value| value.to_string_lossy().into_owned())
    }

    #[test]
    fn local_monitor_success_and_exit_status() {
        assert_eq!(local("printf ok", 1_000).unwrap(), "ok");
        let error = local("printf boom >&2; exit 7", 1_000).unwrap_err();
        let text = error.to_string();
        assert!(text.contains("退出码 7"), "{text}");
        assert!(text.contains("boom"), "{text}");
    }

    #[test]
    fn tool_arguments_reach_the_program_as_distinct_words() {
        let values = ["space ' quote \\ slash", "", "%h %p $HOME", "line\nbreak"];
        let args = ["%s\x1f", values[0], values[1], values[2], values[3]];
        let expected = values.join("\x1f") + "\x1f";
        assert_eq!(
            exec_args(&Endpoint::Local, "printf", &args, Duration::from_secs(1)).unwrap(),
            expected
        );
        let remote = remote_tool_command("printf", &args);
        for (shell, flags) in [("sh", &["-c"][..]), ("fish", &["--no-config", "-c"][..])] {
            match Command::new(shell).args(flags).arg(&remote).output() {
                Err(error) if shell == "fish" && error.kind() == io::ErrorKind::NotFound => (),
                output => {
                    let output = output.unwrap();
                    assert!(
                        output.status.success(),
                        "{}",
                        String::from_utf8_lossy(&output.stderr)
                    );
                    assert_eq!(output.stdout, expected.as_bytes());
                }
            }
        }
    }

    #[test]
    fn local_monitor_timeout_kills_process_group() {
        let started = Instant::now();
        let error = local("sleep 5; printf late", 150).unwrap_err();
        assert!(error.to_string().contains("超时"), "{error}");
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "timeout took {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn local_monitor_output_is_bounded() {
        let output = local(
            "i=0; while [ $i -lt 7000 ]; do echo 0123456789012345678901234567890123456789; i=$((i+1)); done",
            2_000,
        )
        .unwrap();
        assert!(output.contains("[输出已截断]"), "output was not truncated");
        assert!(
            output.len() <= MONITOR_OUTPUT_LIMIT + 32,
            "len={}",
            output.len()
        );
    }

    #[test]
    fn unavailable_endpoint_fails_without_spawning_remote() {
        assert!(exec(&Endpoint::Unavailable, "true", Duration::from_secs(1)).is_err());
        let ftp = Endpoint::Ftp(Arc::new(FtpTarget {
            bookmark: Bookmark::default(),
            proxy: None,
        }));
        let error = exec(&ftp, "true", Duration::from_secs(1)).unwrap_err();
        assert!(error.to_string().contains("FTP"));
    }
}
