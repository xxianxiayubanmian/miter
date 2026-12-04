//! Per-session outbound proxy routing.
//!
//! A session proxy is selected the way the legacy client selected it: a
//! non-empty bookmark proxy wins; otherwise the global proxy is used only when
//! the global proxy switch is enabled.  Blank values mean "no proxy", which
//! leaves every existing direct path untouched.
//!
//! Supported endpoints are `http://` and `https://` (HTTP CONNECT),
//! `socks4://`, `socks4a://`, `socks5://` and `socks5h://`.  Destination host
//! names are kept as names for HTTP CONNECT, SOCKS4a and SOCKS5; SOCKS4 must
//! resolve locally because the protocol has no name form.  TLS to an HTTPS
//! proxy is verified with the platform trust store, and the FTP/SSH payload's
//! own TLS/host-key verification is never relaxed.
//!
//! Secrets never appear in argv: the OpenSSH master talks to a small generated
//! wrapper in the session's 0700 temporary directory, and the proxy URL (with
//! its credentials) lives in a 0600 file there.  The wrapper invokes the same
//! binary with `--proxy-connect <host> <port>`; that helper reads the private
//! file and relays stdin/stdout to the proxy tunnel.  Error text never includes
//! the proxy URL or credentials.

use crate::model::{Bookmark, WorkspaceData};
use anyhow::{Context, Result, anyhow, bail, ensure};
#[cfg(unix)]
use libc::{POLLIN, POLLNVAL, POLLOUT, pollfd as PollFd};
use openssl::ssl::{ErrorCode, SslConnector, SslMethod, SslOptions, SslStream};
#[cfg(windows)]
use std::os::windows::io::AsRawSocket;
#[cfg(unix)]
use std::{
    ffi::OsString,
    fs::{self, File, OpenOptions},
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::{
            ffi::OsStrExt,
            fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
            net::UnixStream,
        },
    },
    path::Path,
};
use std::{
    fmt,
    io::{self, Read, Write},
    net::{IpAddr, Ipv4Addr, Shutdown, SocketAddr, TcpListener, TcpStream, ToSocketAddrs},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};
use url::{Host, Url};
#[cfg(windows)]
use windows_sys::Win32::Networking::WinSock::{
    POLLIN, POLLNVAL, POLLOUT, WSAGetLastError, WSAPOLLFD as PollFd, WSAPoll,
};
use zeroize::{Zeroize, Zeroizing};

/// Environment variable read by the `--proxy-connect` helper.
#[cfg(unix)]
pub const CONFIG_ENV: &str = "MISAKI_PROXY_CONFIG";

const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const HANDSHAKE_LIMIT: usize = 16 * 1024;
const RELAY_CHUNK: usize = 64 * 1024;
const RELAY_PENDING_LIMIT: usize = 1024 * 1024;
const LOCAL_FORWARD_IDLE: Duration = Duration::from_secs(60);
const LOCAL_FORWARD_MAX_ACCEPTS: usize = 16;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Scheme {
    Http,
    Https,
    Socks4,
    Socks4a,
    Socks5,
    Socks5h,
}

impl Scheme {
    fn parse(raw: &str) -> Option<Self> {
        match raw.to_ascii_lowercase().as_str() {
            "http" => Some(Self::Http),
            "https" => Some(Self::Https),
            "socks4" => Some(Self::Socks4),
            "socks4a" => Some(Self::Socks4a),
            "socks5" | "socks" => Some(Self::Socks5),
            "socks5h" => Some(Self::Socks5h),
            _ => None,
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Http => "http",
            Self::Https => "https",
            Self::Socks4 => "socks4",
            Self::Socks4a => "socks4a",
            Self::Socks5 => "socks5",
            Self::Socks5h => "socks5h",
        }
    }

    fn default_port(self) -> u16 {
        match self {
            Self::Http => 80,
            Self::Https => 443,
            Self::Socks4 | Self::Socks4a | Self::Socks5 | Self::Socks5h => 1080,
        }
    }

    fn is_socks(self) -> bool {
        !matches!(self, Self::Http | Self::Https)
    }
}

#[derive(Clone)]
struct Auth {
    username: Zeroizing<String>,
    password: Zeroizing<String>,
}

/// One validated proxy endpoint.  `Debug` never prints credentials.
#[derive(Clone)]
pub struct Proxy {
    scheme: Scheme,
    host: String,
    port: u16,
    auth: Option<Auth>,
}

impl fmt::Debug for Proxy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Proxy")
            .field("scheme", &self.scheme)
            .field("port", &self.port)
            .field("auth", &self.auth.is_some())
            .finish()
    }
}

impl Proxy {
    /// Parse and validate a proxy URL.  Never echoes the raw value.
    pub fn parse(raw: &str) -> Result<Self> {
        let text = raw.trim();
        ensure!(!text.is_empty(), "代理地址为空");
        if text.chars().any(|ch| ch.is_control() || ch.is_whitespace()) {
            bail!("代理地址包含空白或控制字符");
        }
        let url = Url::parse(text)
            .map_err(|_| anyhow!("代理地址无效；请使用 协议://[用户:密码@]主机[:端口]"))?;
        let scheme = Scheme::parse(url.scheme())
            .ok_or_else(|| anyhow!("不支持的代理协议：{}", url.scheme()))?;
        if url.query().is_some() || url.fragment().is_some() || !matches!(url.path(), "" | "/") {
            bail!("代理地址不能包含路径、查询或片段");
        }
        let host = match url.host() {
            Some(Host::Domain(name)) => {
                if name.is_empty()
                    || name.len() > 253
                    || name.starts_with('-')
                    || name.chars().any(|ch| ch.is_control() || ch.is_whitespace())
                {
                    bail!("代理主机名无效");
                }
                name.to_owned()
            }
            Some(Host::Ipv4(ip)) => ip.to_string(),
            Some(Host::Ipv6(ip)) => ip.to_string(),
            None => bail!("代理地址缺少主机"),
        };
        let port = url.port().unwrap_or_else(|| scheme.default_port());
        if port == 0 {
            bail!("代理端口不能为 0");
        }

        let username =
            Zeroizing::new(decode_component(url.username()).context("代理用户名编码无效")?);
        let password = Zeroizing::new(
            decode_component(url.password().unwrap_or_default()).context("代理密码编码无效")?,
        );
        if username.is_empty() && password.is_empty() {
            return Ok(Self {
                scheme,
                host,
                port,
                auth: None,
            });
        }
        if username.is_empty() {
            bail!("代理凭据缺少用户名");
        }
        reject_invalid_secret("代理用户名", username.as_str())?;
        reject_invalid_secret("代理密码", password.as_str())?;
        if scheme.is_socks() && (username.len() > 255 || password.len() > 255) {
            bail!("代理凭据过长");
        }
        match scheme {
            Scheme::Socks4 | Scheme::Socks4a => {
                if !password.is_empty() {
                    bail!("SOCKS4 不支持密码认证；请改用 SOCKS5");
                }
            }
            Scheme::Socks5 | Scheme::Socks5h => {
                if password.is_empty() {
                    bail!("SOCKS5 用户名密码认证需要非空密码");
                }
            }
            Scheme::Http | Scheme::Https => {}
        }

        Ok(Self {
            scheme,
            host,
            port,
            auth: Some(Auth { username, password }),
        })
    }

    fn username(&self) -> &str {
        self.auth.as_ref().map_or("", |auth| auth.username.as_str())
    }

    fn password(&self) -> &str {
        self.auth.as_ref().map_or("", |auth| auth.password.as_str())
    }
}

fn decode_component(raw: &str) -> Result<String> {
    let bytes = raw.as_bytes();
    let mut out = Zeroizing::new(Vec::with_capacity(bytes.len()));
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            if index + 2 >= bytes.len() {
                bail!("百分号编码不完整");
            }
            let high = hex_value(bytes[index + 1]).ok_or_else(|| anyhow!("百分号编码无效"))?;
            let low = hex_value(bytes[index + 2]).ok_or_else(|| anyhow!("百分号编码无效"))?;
            out.push((high << 4) | low);
            index += 3;
        } else {
            out.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(std::mem::take(&mut *out)).map_err(|error| {
        let mut bytes = error.into_bytes();
        bytes.zeroize();
        anyhow!("不是有效的 UTF-8")
    })
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn reject_invalid_secret(name: &str, value: &str) -> Result<()> {
    if value.chars().any(char::is_control) {
        bail!("{name}包含控制字符");
    }
    Ok(())
}

/// Validate a proxy value coming from the UI or an import.  Blank means unset.
pub fn validate(raw: &str) -> Result<()> {
    if raw.trim().is_empty() {
        return Ok(());
    }
    Proxy::parse(raw).map(|_| ())
}

/// Resolve only the enabled global proxy (for app-driven requests such as a
/// wallpaper download that has no bookmark).
pub fn resolve_global(settings: &WorkspaceData) -> Result<Option<Proxy>> {
    if !settings.enable_global_proxy {
        return Ok(None);
    }
    let global = settings.proxy.trim();
    ensure!(!global.is_empty(), "已启用全局代理，但未填写代理地址");
    Proxy::parse(global).map(Some)
}

/// Resolve the effective proxy: bookmark value first, then enabled global value.
pub fn resolve(bookmark: &Bookmark, settings: &WorkspaceData) -> Result<Option<Proxy>> {
    let own = bookmark.proxy.trim();
    if !own.is_empty() {
        return Proxy::parse(own).map(Some);
    }
    resolve_global(settings)
}

/// Write the private session description used by the helper.
#[cfg(unix)]
pub(crate) fn write_session_config(proxy: &Proxy, path: &Path) -> Result<()> {
    let mut data = Zeroizing::new(Vec::new());
    data.extend_from_slice(b"misaki-proxy-v1\n");
    push_config_line(&mut data, proxy.scheme.as_str())?;
    push_config_line(&mut data, &proxy.host)?;
    push_config_line(&mut data, &proxy.port.to_string())?;
    match &proxy.auth {
        Some(auth) => {
            push_config_line(&mut data, "1")?;
            push_config_line(&mut data, auth.username.as_str())?;
            push_config_line(&mut data, auth.password.as_str())?;
        }
        None => {
            push_config_line(&mut data, "0")?;
            push_config_line(&mut data, "")?;
            push_config_line(&mut data, "")?;
        }
    }

    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .with_context(|| format!("无法创建代理会话文件：{}", path.display()))?;
    file.write_all(&data)?;
    file.sync_all()?;
    let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
    Ok(())
}

#[cfg(unix)]
fn push_config_line(data: &mut Vec<u8>, value: &str) -> Result<()> {
    if value.as_bytes().iter().any(|byte| *byte == b'\n') {
        bail!("代理配置包含换行");
    }
    data.extend_from_slice(value.as_bytes());
    data.push(b'\n');
    Ok(())
}

/// Write a 0700 wrapper that points the helper at its private config file.
#[cfg(unix)]
pub(crate) fn write_command_wrapper(config: &Path, path: &Path) -> Result<()> {
    let exe = std::env::current_exe().context("无法定位当前程序以生成代理助手")?;
    let mut script = Vec::with_capacity(
        exe.as_os_str().as_bytes().len() + config.as_os_str().as_bytes().len() + 128,
    );
    script.extend_from_slice(b"#!/bin/sh\nMISAKI_PROXY_CONFIG=");
    script.extend_from_slice(&crate::transport::shell_quote_bytes(
        config.as_os_str().as_bytes(),
    ));
    script.extend_from_slice(b"\nexport MISAKI_PROXY_CONFIG\nexec ");
    script.extend_from_slice(&crate::transport::shell_quote_bytes(
        exe.as_os_str().as_bytes(),
    ));
    script.extend_from_slice(b" --proxy-connect \"$@\"\n");
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o700)
        .open(path)
        .with_context(|| format!("无法创建代理助手：{}", path.display()))?;
    file.write_all(&script)?;
    file.sync_all()?;
    let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o700));
    Ok(())
}

/// The OpenSSH `ProxyCommand` value for this wrapper.
#[cfg(unix)]
pub(crate) fn ssh_command(wrapper: &Path) -> String {
    let text = wrapper.to_string_lossy();
    format!("{} '%h' %p", crate::transport::shell_quote(&text))
}

/// Entry point for `--proxy-connect <host> <port>`.
///
/// The proxy specification is read from the private session file named by
/// [`CONFIG_ENV`]; it is never accepted from argv.
#[cfg(unix)]
pub fn helper(args: &[OsString]) -> Result<()> {
    ensure!(args.len() == 2, "代理助手参数无效");
    let host = args[0]
        .to_str()
        .context("代理目标主机必须是 UTF-8")?
        .to_owned();
    let port = args[1]
        .to_str()
        .context("代理目标端口必须是 UTF-8")?
        .parse::<u16>()
        .context("代理目标端口无效")?;
    let host = normalize_target(&host)?;
    ensure!(port != 0, "代理目标端口不能为 0");

    let path = std::env::var_os(CONFIG_ENV).context("代理助手缺少会话配置")?;
    let proxy = read_session_config(Path::new(&path))?;
    let tunnel = connect(&proxy, &host, port)?;
    // `Stdout` is line buffered; the tunnel carries binary SSH traffic, so use
    // the raw descriptors directly.  This process exits as soon as relay ends.
    // SAFETY: fd 0 and fd 1 belong to this helper process.
    let input = unsafe { File::from_raw_fd(0) };
    let output = unsafe { File::from_raw_fd(1) };
    relay(tunnel, input, output)
}

#[cfg(unix)]
fn read_session_config(path: &Path) -> Result<Proxy> {
    let metadata = fs::symlink_metadata(path).context("无法读取代理会话配置")?;
    ensure!(metadata.file_type().is_file(), "代理会话配置不是普通文件");
    ensure!(metadata.mode() & 0o077 == 0, "代理会话配置权限不安全");
    // SAFETY: geteuid has no failure mode.
    ensure!(
        metadata.uid() == unsafe { libc::geteuid() },
        "代理会话配置属于其他用户"
    );
    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)
        .context("无法打开代理会话配置")?;
    let mut text = Zeroizing::new(String::new());
    file.read_to_string(&mut text)
        .context("无法读取代理会话配置")?;
    parse_session_config(&text)
}

#[cfg(unix)]
fn parse_session_config(text: &str) -> Result<Proxy> {
    let mut parts = text.split('\n');
    ensure!(
        parts.next() == Some("misaki-proxy-v1"),
        "代理会话配置版本无效"
    );
    let scheme = parts
        .next()
        .and_then(Scheme::parse)
        .context("代理会话配置协议无效")?;
    let host = parts.next().context("代理会话配置缺少主机")?;
    if host.is_empty()
        || host.len() > 253
        || host.starts_with('-')
        || host.chars().any(|ch| ch.is_control() || ch.is_whitespace())
    {
        bail!("代理会话配置主机无效");
    }
    let port = parts
        .next()
        .context("代理会话配置缺少端口")?
        .parse::<u16>()
        .context("代理会话配置端口无效")?;
    ensure!(port != 0, "代理会话配置端口不能为 0");
    let auth_flag = parts.next().context("代理会话配置缺少认证标记")?;
    let username = parts.next().context("代理会话配置缺少用户名")?;
    let password = parts.next().context("代理会话配置缺少密码")?;
    ensure!(
        parts.next().is_none_or(|rest| rest.is_empty()),
        "代理会话配置包含多余内容"
    );
    reject_invalid_secret("代理用户名", username)?;
    reject_invalid_secret("代理密码", password)?;

    let auth = match auth_flag {
        "0" => {
            ensure!(
                username.is_empty() && password.is_empty(),
                "代理会话配置认证标记不一致"
            );
            None
        }
        "1" => {
            ensure!(!username.is_empty(), "代理会话配置缺少用户名");
            if scheme.is_socks() && (username.len() > 255 || password.len() > 255) {
                bail!("代理会话配置凭据过长");
            }
            match scheme {
                Scheme::Socks4 | Scheme::Socks4a if !password.is_empty() => {
                    bail!("SOCKS4 不支持密码认证")
                }
                Scheme::Socks5 | Scheme::Socks5h if password.is_empty() => {
                    bail!("SOCKS5 用户名密码认证需要非空密码")
                }
                _ => {}
            }
            Some(Auth {
                username: Zeroizing::new(username.to_owned()),
                password: Zeroizing::new(password.to_owned()),
            })
        }
        _ => bail!("代理会话配置认证标记无效"),
    };

    Ok(Proxy {
        scheme,
        host: host.to_owned(),
        port,
        auth,
    })
}

fn normalize_target(raw: &str) -> Result<String> {
    let host = raw.trim();
    ensure!(!host.is_empty(), "代理目标主机为空");
    ensure!(host.len() <= 255, "代理目标主机过长");
    ensure!(!host.starts_with('-'), "代理目标主机不能以 '-' 开头");
    ensure!(
        !host.chars().any(|ch| ch.is_control() || ch.is_whitespace()),
        "代理目标主机包含空白或控制字符"
    );
    ensure!(
        !host.contains('/') && !host.contains('\\') && !host.contains('@'),
        "代理目标主机格式无效"
    );
    Ok(host.to_owned())
}

fn strip_brackets(host: &str) -> &str {
    host.strip_prefix('[')
        .and_then(|rest| rest.strip_suffix(']'))
        .unwrap_or(host)
}

fn authority(host: &str, port: u16) -> String {
    let host = strip_brackets(host);
    if host.contains(':') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    }
}

struct Tunnel {
    inner: TunnelInner,
    read_wants_write: bool,
    write_wants_read: bool,
}

enum TunnelInner {
    Plain(TcpStream),
    Tls(SslStream<TcpStream>),
}

impl Tunnel {
    fn plain(stream: TcpStream) -> Self {
        Self {
            inner: TunnelInner::Plain(stream),
            read_wants_write: false,
            write_wants_read: false,
        }
    }

    fn tls(stream: SslStream<TcpStream>) -> Self {
        Self {
            inner: TunnelInner::Tls(stream),
            read_wants_write: false,
            write_wants_read: false,
        }
    }

    fn tcp(&self) -> &TcpStream {
        match &self.inner {
            TunnelInner::Plain(stream) => stream,
            TunnelInner::Tls(stream) => stream.get_ref(),
        }
    }

    fn set_nonblocking(&self) -> io::Result<()> {
        self.tcp().set_nonblocking(true)
    }

    fn shutdown_write(&mut self) {
        match &mut self.inner {
            TunnelInner::Plain(stream) => {
                let _ = stream.shutdown(Shutdown::Write);
            }
            TunnelInner::Tls(stream) => {
                let _ = stream.shutdown();
            }
        }
    }

    /// True when OpenSSL already holds decrypted bytes that no socket poll
    /// would wake for.
    fn has_buffered_data(&self) -> bool {
        match &self.inner {
            TunnelInner::Plain(_) => false,
            TunnelInner::Tls(stream) => stream.ssl().pending() > 0,
        }
    }

    fn read_wants_write(&self) -> bool {
        self.read_wants_write
    }

    fn write_wants_read(&self) -> bool {
        self.write_wants_read
    }
}

impl Read for Tunnel {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let Tunnel {
            inner,
            read_wants_write,
            ..
        } = self;
        match inner {
            TunnelInner::Plain(stream) => stream.read(buf),
            TunnelInner::Tls(stream) => match stream.ssl_read(buf) {
                Ok(count) => {
                    *read_wants_write = false;
                    Ok(count)
                }
                Err(error) => match error.code() {
                    ErrorCode::WANT_READ => {
                        *read_wants_write = false;
                        Err(io::ErrorKind::WouldBlock.into())
                    }
                    ErrorCode::WANT_WRITE => {
                        *read_wants_write = true;
                        Err(io::ErrorKind::WouldBlock.into())
                    }
                    ErrorCode::ZERO_RETURN => Ok(0),
                    ErrorCode::SYSCALL if error.io_error().is_none() => Ok(0),
                    _ => Err(error
                        .into_io_error()
                        .unwrap_or_else(|_| io::Error::other("TLS 读取失败"))),
                },
            },
        }
    }
}

impl Write for Tunnel {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let Tunnel {
            inner,
            write_wants_read,
            ..
        } = self;
        match inner {
            TunnelInner::Plain(stream) => stream.write(buf),
            TunnelInner::Tls(stream) => match stream.ssl_write(buf) {
                Ok(count) => {
                    *write_wants_read = false;
                    Ok(count)
                }
                Err(error) => match error.code() {
                    ErrorCode::WANT_READ => {
                        *write_wants_read = true;
                        Err(io::ErrorKind::WouldBlock.into())
                    }
                    ErrorCode::WANT_WRITE => {
                        *write_wants_read = false;
                        Err(io::ErrorKind::WouldBlock.into())
                    }
                    ErrorCode::ZERO_RETURN => Err(io::ErrorKind::BrokenPipe.into()),
                    ErrorCode::SYSCALL if error.io_error().is_none() => {
                        Err(io::ErrorKind::BrokenPipe.into())
                    }
                    _ => Err(error
                        .into_io_error()
                        .unwrap_or_else(|_| io::Error::other("TLS 写入失败"))),
                },
            },
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match &mut self.inner {
            TunnelInner::Plain(stream) => stream.flush(),
            TunnelInner::Tls(stream) => stream.flush(),
        }
    }
}

fn tls_connector() -> Result<SslConnector> {
    let mut builder = SslConnector::builder(SslMethod::tls()).context("无法初始化代理 TLS")?;
    // A CONNECT tunnel may end by closing TCP without TLS close_notify.  This
    // only treats that as EOF; certificate and hostname verification are
    // unchanged.
    builder.set_options(SslOptions::IGNORE_UNEXPECTED_EOF);
    Ok(builder.build())
}

fn connect(proxy: &Proxy, target_host: &str, target_port: u16) -> Result<Tunnel> {
    let tcp = connect_proxy(&proxy.host, proxy.port)?;
    match proxy.scheme {
        Scheme::Http => {
            let tcp = http_connect(tcp, proxy, target_host, target_port)?;
            Ok(Tunnel::plain(tcp))
        }
        Scheme::Https => {
            let connector = tls_connector()?;
            let tls = tls_handshake(tcp, &proxy.host, &connector)?;
            let tls = http_connect(tls, proxy, target_host, target_port)?;
            Ok(Tunnel::tls(tls))
        }
        Scheme::Socks4 => socks4(tcp, proxy, target_host, target_port, false).map(Tunnel::plain),
        Scheme::Socks4a => socks4(tcp, proxy, target_host, target_port, true).map(Tunnel::plain),
        Scheme::Socks5 | Scheme::Socks5h => {
            socks5(tcp, proxy, target_host, target_port).map(Tunnel::plain)
        }
    }
}

fn connect_proxy(host: &str, port: u16) -> Result<TcpStream> {
    let addresses: Vec<SocketAddr> = (host, port)
        .to_socket_addrs()
        .map_err(|_| anyhow!("无法解析代理服务器地址"))?
        .collect();
    ensure!(!addresses.is_empty(), "无法解析代理服务器地址");
    let deadline = Instant::now() + CONNECT_TIMEOUT;
    let mut last = None;
    for address in addresses {
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        let remaining = deadline
            .saturating_duration_since(now)
            .max(Duration::from_millis(1));
        match TcpStream::connect_timeout(&address, remaining) {
            Ok(stream) => {
                stream
                    .set_read_timeout(Some(CONNECT_TIMEOUT))
                    .context("无法设置代理连接超时")?;
                stream
                    .set_write_timeout(Some(CONNECT_TIMEOUT))
                    .context("无法设置代理连接超时")?;
                return Ok(stream);
            }
            Err(error) => last = Some(error),
        }
    }
    match last {
        Some(error) => Err(anyhow!("无法连接代理服务器：{error}")),
        None => Err(anyhow!("连接代理服务器超时")),
    }
}

fn tls_handshake(
    tcp: TcpStream,
    proxy_host: &str,
    connector: &SslConnector,
) -> Result<SslStream<TcpStream>> {
    connector
        .connect(strip_brackets(proxy_host), tcp)
        .map_err(|_| anyhow!("代理服务器 TLS 握手失败"))
}

fn http_connect<S: Read + Write>(
    mut stream: S,
    proxy: &Proxy,
    target_host: &str,
    target_port: u16,
) -> Result<S> {
    let authority = authority(target_host, target_port);
    let mut request = Zeroizing::new(Vec::with_capacity(256));
    request.extend_from_slice(b"CONNECT ");
    request.extend_from_slice(authority.as_bytes());
    request.extend_from_slice(b" HTTP/1.1\r\nHost: ");
    request.extend_from_slice(authority.as_bytes());
    request.extend_from_slice(b"\r\nProxy-Connection: keep-alive\r\n");
    if proxy.auth.is_some() {
        let mut credentials = Zeroizing::new(Vec::with_capacity(
            proxy.username().len() + proxy.password().len() + 1,
        ));
        credentials.extend_from_slice(proxy.username().as_bytes());
        credentials.push(b':');
        credentials.extend_from_slice(proxy.password().as_bytes());
        let encoded = Zeroizing::new(base64_encode(&credentials));
        request.extend_from_slice(b"Proxy-Authorization: Basic ");
        request.extend_from_slice(encoded.as_bytes());
        request.extend_from_slice(b"\r\n");
    }
    request.extend_from_slice(b"\r\n");
    stream
        .write_all(&request)
        .context("无法发送代理 CONNECT 请求")?;
    stream.flush().context("无法发送代理 CONNECT 请求")?;

    let head = read_headers(&mut stream)?;
    let status_line = head.split(|byte| *byte == b'\n').next().unwrap_or_default();
    let status_line = String::from_utf8_lossy(status_line);
    let status = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|code| code.parse::<u16>().ok());
    match status {
        Some(code) if (200..300).contains(&code) => Ok(stream),
        Some(code) => bail!("HTTP 代理拒绝 CONNECT（状态码 {code}）"),
        None => bail!("HTTP 代理返回了无效响应"),
    }
}

fn read_headers<S: Read>(stream: &mut S) -> Result<Vec<u8>> {
    let mut header = Vec::with_capacity(512);
    let mut byte = [0u8; 1];
    while header.len() < HANDSHAKE_LIMIT {
        match stream.read(&mut byte) {
            Ok(0) => bail!("HTTP 代理在握手完成前关闭连接"),
            Ok(_) => header.push(byte[0]),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                bail!("HTTP 代理握手超时")
            }
            Err(error) => return Err(error).context("读取 HTTP 代理响应失败"),
        }
        if header.ends_with(b"\r\n\r\n") {
            return Ok(header);
        }
    }
    bail!("HTTP 代理响应头过长")
}

fn base64_encode(data: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let first = chunk[0];
        let second = chunk.get(1).copied().unwrap_or(0);
        let third = chunk.get(2).copied().unwrap_or(0);
        out.push(TABLE[(first >> 2) as usize] as char);
        out.push(TABLE[(((first & 0x03) << 4) | (second >> 4)) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[(((second & 0x0f) << 2) | (third >> 6)) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(third & 0x3f) as usize] as char
        } else {
            '='
        });
    }
    out
}

fn destination(host: &str) -> Result<Option<IpAddr>> {
    let host = strip_brackets(host);
    match host.parse::<IpAddr>() {
        Ok(ip) => Ok(Some(ip)),
        Err(_) if host.contains(':') => bail!("代理目标 IPv6 地址不能带接口作用域"),
        Err(_) => Ok(None),
    }
}

fn write_all_timeout(stream: &mut TcpStream, bytes: &[u8], context: &str) -> Result<()> {
    stream.write_all(bytes).context(context.to_owned())
}

fn read_exact_timeout(stream: &mut TcpStream, bytes: &mut [u8], context: &str) -> Result<()> {
    stream.read_exact(bytes).context(context.to_owned())
}

fn socks5(
    mut stream: TcpStream,
    proxy: &Proxy,
    target_host: &str,
    target_port: u16,
) -> Result<TcpStream> {
    let has_auth = proxy.auth.is_some();
    let methods: &[u8] = if has_auth { &[0x00, 0x02] } else { &[0x00] };
    let mut greeting = vec![5u8, methods.len() as u8];
    greeting.extend_from_slice(methods);
    write_all_timeout(&mut stream, &greeting, "无法向 SOCKS5 代理发送认证方式")?;

    let mut reply = [0u8; 2];
    read_exact_timeout(&mut stream, &mut reply, "SOCKS5 代理认证响应不完整")?;
    ensure!(reply[0] == 5, "SOCKS5 代理版本不受支持");
    match reply[1] {
        0x00 => {}
        0x02 => {
            let Some(auth) = &proxy.auth else {
                bail!("SOCKS5 代理要求用户名密码，但未配置凭据");
            };
            let username = auth.username.as_bytes();
            let password = auth.password.as_bytes();
            ensure!(
                !username.is_empty() && username.len() <= 255,
                "SOCKS5 用户名长度无效"
            );
            ensure!(
                !password.is_empty() && password.len() <= 255,
                "SOCKS5 密码长度无效"
            );
            let mut request =
                Zeroizing::new(Vec::with_capacity(3 + username.len() + password.len()));
            request.extend_from_slice(&[1, username.len() as u8]);
            request.extend_from_slice(username);
            request.push(password.len() as u8);
            request.extend_from_slice(password);
            write_all_timeout(&mut stream, &request, "无法向 SOCKS5 代理发送凭据")?;
            let mut status = [0u8; 2];
            read_exact_timeout(&mut stream, &mut status, "SOCKS5 代理认证响应不完整")?;
            ensure!(status[0] == 1, "SOCKS5 代理认证版本不受支持");
            if status[1] != 0 {
                bail!("SOCKS5 代理用户名或密码错误");
            }
        }
        0xff => bail!("SOCKS5 代理不接受可用的认证方式"),
        other => bail!("SOCKS5 代理选择了不支持的认证方式 {other}"),
    }

    let mut request = Vec::with_capacity(300);
    request.extend_from_slice(&[5, 1, 0]);
    match destination(target_host)? {
        Some(IpAddr::V4(ip)) => {
            request.push(1);
            request.extend_from_slice(&ip.octets());
        }
        Some(IpAddr::V6(ip)) => {
            request.push(4);
            request.extend_from_slice(&ip.octets());
        }
        None => {
            let host = strip_brackets(target_host);
            let bytes = host.as_bytes();
            ensure!(
                !bytes.is_empty() && bytes.len() <= 255,
                "SOCKS5 目标主机名过长"
            );
            request.push(3);
            request.push(bytes.len() as u8);
            request.extend_from_slice(bytes);
        }
    }
    request.extend_from_slice(&target_port.to_be_bytes());
    write_all_timeout(&mut stream, &request, "无法向 SOCKS5 代理发送连接请求")?;

    let mut head = [0u8; 4];
    read_exact_timeout(&mut stream, &mut head, "SOCKS5 代理连接响应不完整")?;
    ensure!(head[0] == 5, "SOCKS5 代理版本不受支持");
    if head[1] != 0 {
        bail!("SOCKS5 代理拒绝连接（代码 {}）", head[1]);
    }
    skip_socks5_address(&mut stream, head[3])?;
    let mut port = [0u8; 2];
    read_exact_timeout(&mut stream, &mut port, "SOCKS5 代理连接响应不完整")?;
    Ok(stream)
}

fn skip_socks5_address(stream: &mut TcpStream, kind: u8) -> Result<()> {
    match kind {
        1 => {
            let mut address = [0u8; 4];
            read_exact_timeout(stream, &mut address, "SOCKS5 代理连接响应不完整")?;
        }
        4 => {
            let mut address = [0u8; 16];
            read_exact_timeout(stream, &mut address, "SOCKS5 代理连接响应不完整")?;
        }
        3 => {
            let mut length = [0u8; 1];
            read_exact_timeout(stream, &mut length, "SOCKS5 代理连接响应不完整")?;
            let mut address = vec![0u8; length[0] as usize];
            read_exact_timeout(stream, &mut address, "SOCKS5 代理连接响应不完整")?;
        }
        other => bail!("SOCKS5 代理返回了不支持的地址类型 {other}"),
    }
    Ok(())
}

fn socks4(
    mut stream: TcpStream,
    proxy: &Proxy,
    target_host: &str,
    target_port: u16,
    remote_dns: bool,
) -> Result<TcpStream> {
    let user = proxy
        .auth
        .as_ref()
        .map_or("", |auth| auth.username.as_str());
    ensure!(!user.contains('\0'), "SOCKS4 用户名包含 NUL");
    let user = user.as_bytes();
    ensure!(user.len() <= 255, "SOCKS4 用户名过长");

    let ip = match destination(target_host)? {
        Some(IpAddr::V4(ip)) => ip,
        Some(IpAddr::V6(_)) => bail!("SOCKS4 不支持 IPv6 目标；请改用 SOCKS5"),
        None if remote_dns => Ipv4Addr::new(0, 0, 0, 1),
        None => resolve_ipv4(target_host, target_port)?,
    };

    let mut request = Vec::with_capacity(16 + user.len() + target_host.len());
    request.extend_from_slice(&[4, 1]);
    request.extend_from_slice(&target_port.to_be_bytes());
    request.extend_from_slice(&ip.octets());
    request.extend_from_slice(user);
    request.push(0);
    if remote_dns && destination(target_host)?.is_none() {
        let host = strip_brackets(target_host).as_bytes();
        ensure!(
            !host.is_empty() && host.len() <= 255,
            "SOCKS4a 目标主机名过长"
        );
        request.extend_from_slice(host);
        request.push(0);
    }
    write_all_timeout(&mut stream, &request, "无法向 SOCKS4 代理发送连接请求")?;

    let mut reply = [0u8; 8];
    read_exact_timeout(&mut stream, &mut reply, "SOCKS4 代理连接响应不完整")?;
    ensure!(reply[0] == 0 || reply[0] == 4, "SOCKS4 代理版本不受支持");
    if reply[1] != 90 {
        bail!("SOCKS4 代理拒绝连接（代码 {}）", reply[1]);
    }
    Ok(stream)
}

fn resolve_ipv4(host: &str, port: u16) -> Result<Ipv4Addr> {
    let deadline = Instant::now() + CONNECT_TIMEOUT;
    for address in (strip_brackets(host), port)
        .to_socket_addrs()
        .map_err(|_| anyhow!("SOCKS4 需要本地解析目标主机；请改用 socks4a"))?
    {
        if Instant::now() >= deadline {
            break;
        }
        if let SocketAddr::V4(address) = address {
            return Ok(*address.ip());
        }
    }
    bail!("SOCKS4 仅支持 IPv4 目标；请改用 socks4a 或 socks5")
}

/// A one-connection loopback listener that feeds a proxied tunnel to a caller
/// that only knows how to open a plain TCP stream (FTP and external viewers).
pub(crate) fn local_forward(
    proxy: &Proxy,
    target_host: &str,
    target_port: u16,
) -> Result<SocketAddr> {
    let target_host = normalize_target(target_host)?;
    ensure!(target_port != 0, "代理目标端口不能为 0");
    let proxy = proxy.clone();
    let listener =
        TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).context("无法创建本地代理转发监听")?;
    let address = listener.local_addr()?;
    listener
        .set_nonblocking(true)
        .context("无法配置本地代理转发监听")?;
    thread::spawn(move || {
        let deadline = Instant::now() + LOCAL_FORWARD_IDLE;
        loop {
            match listener.accept() {
                Ok((stream, _)) => {
                    let _ = stream.set_nonblocking(false);
                    let Ok(tunnel) = connect(&proxy, &target_host, target_port) else {
                        let _ = stream.shutdown(Shutdown::Both);
                        return;
                    };
                    let _ = relay_tcp(tunnel, stream);
                    return;
                }
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                    ) =>
                {
                    if Instant::now() >= deadline {
                        return;
                    }
                    thread::sleep(Duration::from_millis(20));
                }
                Err(_) => return,
            }
        }
    });
    Ok(address)
}

/// Return a connected TCP stream, with a local adapter only for HTTPS proxies.
/// The tunnel is established before returning; there is no direct fallback.
pub(crate) fn tunneled_tcp(
    proxy: &Proxy,
    target_host: &str,
    target_port: u16,
) -> Result<TcpStream> {
    let target_host = normalize_target(target_host)?;
    ensure!(target_port != 0, "代理目标端口不能为 0");
    let tunnel = connect(proxy, &target_host, target_port)?;
    if let TunnelInner::Plain(stream) = tunnel.inner {
        return Ok(stream);
    }
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).context("无法创建本地代理转发")?;
    let address = listener.local_addr()?;
    let local = TcpStream::connect(address).context("无法连接本地代理转发")?;
    let local_peer = local.local_addr().ok();
    let mut accepted = None;
    for _ in 0..LOCAL_FORWARD_MAX_ACCEPTS {
        let (stream, peer) = listener.accept().context("本地代理转发握手失败")?;
        if Some(peer) == local_peer {
            accepted = Some(stream);
            break;
        }
    }
    drop(listener);
    let accepted = accepted.context("本地代理转发握手失败")?;
    local
        .set_read_timeout(Some(CONNECT_TIMEOUT))
        .context("无法设置代理超时")?;
    local
        .set_write_timeout(Some(CONNECT_TIMEOUT))
        .context("无法设置代理超时")?;
    thread::spawn(move || {
        let _ = relay_tcp(tunnel, accepted);
    });
    Ok(local)
}

fn relay_tcp(tunnel: Tunnel, mut local: TcpStream) -> Result<()> {
    local.set_write_timeout(Some(CONNECT_TIMEOUT))?;
    let input = local.try_clone().context("无法建立代理数据通道")?;
    let result = relay(tunnel, input, &mut local);
    // The reader owns a separate descriptor. Dropping only the writer does not
    // send EOF to an FTP client waiting for its data socket to close.
    let _ = local.shutdown(Shutdown::Both);
    result
}

enum Inbound {
    Data(Vec<u8>),
    Eof,
    Error(io::Error),
}

fn relay(
    mut tunnel: Tunnel,
    input: impl Read + Send + 'static,
    mut output: impl Write,
) -> Result<()> {
    tunnel.set_nonblocking().context("无法配置代理隧道")?;
    let (mut notify_read, notify_write) = notify_pair()?;
    let (sender, receiver) = mpsc::sync_channel(32);

    thread::spawn(move || {
        let mut input = input;
        let mut buffer = vec![0u8; RELAY_CHUNK];
        loop {
            match input.read(&mut buffer) {
                Ok(0) => {
                    let _ = sender.send(Inbound::Eof);
                    let _ = (&notify_write).write(&[1]);
                    break;
                }
                Ok(count) => {
                    if sender
                        .send(Inbound::Data(buffer[..count].to_vec()))
                        .is_err()
                    {
                        break;
                    }
                    let _ = (&notify_write).write(&[1]);
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => {
                    let _ = sender.send(Inbound::Error(error));
                    let _ = (&notify_write).write(&[1]);
                    break;
                }
            }
        }
    });

    let mut pending: Vec<u8> = Vec::new();
    let mut stdin_done = false;
    let mut remote_eof = false;
    let mut drain_deadline = None;

    loop {
        if !remote_eof {
            let mut chunk = [0u8; 16 * 1024];
            loop {
                match tunnel.read(&mut chunk) {
                    Ok(0) => {
                        remote_eof = true;
                        break;
                    }
                    Ok(count) => {
                        if output.write_all(&chunk[..count]).is_err() {
                            return Ok(());
                        }
                    }
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                    Err(error)
                        if matches!(
                            error.kind(),
                            io::ErrorKind::ConnectionReset
                                | io::ErrorKind::ConnectionAborted
                                | io::ErrorKind::UnexpectedEof
                        ) =>
                    {
                        remote_eof = true;
                        break;
                    }
                    Err(error) => return Err(error).context("代理隧道读取失败"),
                }
            }
        }

        loop {
            if pending.len() >= RELAY_PENDING_LIMIT {
                break;
            }
            match receiver.try_recv() {
                Ok(Inbound::Data(data)) => pending.extend_from_slice(&data),
                Ok(Inbound::Eof) => stdin_done = true,
                Ok(Inbound::Error(error)) => {
                    if error.kind() != io::ErrorKind::BrokenPipe {
                        return Err(error).context("本地代理输入端读取失败");
                    }
                    stdin_done = true;
                }
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => {
                    stdin_done = true;
                    break;
                }
            }
        }

        while !pending.is_empty() {
            match tunnel.write(&pending) {
                Ok(0) => return Ok(()),
                Ok(count) => {
                    pending.drain(..count);
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) if error.kind() == io::ErrorKind::BrokenPipe => return Ok(()),
                Err(error) => return Err(error).context("代理隧道写入失败"),
            }
        }

        if remote_eof {
            return Ok(());
        }
        if stdin_done && pending.is_empty() && drain_deadline.is_none() {
            tunnel.shutdown_write();
            drain_deadline = Some(Instant::now() + CONNECT_TIMEOUT);
        }
        if drain_deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            return Ok(());
        }
        if tunnel.has_buffered_data() {
            continue;
        }

        let mut tunnel_events = POLLIN;
        if (!pending.is_empty() && !tunnel.write_wants_read()) || tunnel.read_wants_write() {
            tunnel_events |= POLLOUT;
        }
        let mut descriptors = [
            PollFd {
                fd: socket_handle(&notify_read),
                events: POLLIN,
                revents: 0,
            },
            PollFd {
                fd: socket_handle(tunnel.tcp()),
                events: tunnel_events,
                revents: 0,
            },
        ];
        // Syscalls on Windows cannot ignore an invalid socket like poll(-1).
        let first = usize::from(stdin_done || pending.len() >= RELAY_PENDING_LIMIT);
        let timeout = drain_deadline.map_or(-1, |deadline| {
            deadline
                .saturating_duration_since(Instant::now())
                .as_millis() as i32
        });
        if let Err(error) = poll_sockets(&mut descriptors[first..], timeout) {
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(error).context("等待代理隧道失败");
        }
        if descriptors[0].revents != 0 {
            let mut drain = [0u8; 64];
            loop {
                match notify_read.read(&mut drain) {
                    Ok(0) => break,
                    Ok(_) => {}
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                    Err(_) => break,
                }
            }
        }
        if descriptors[1].revents & POLLNVAL != 0 {
            return Err(anyhow!("代理隧道已失效"));
        }
    }
}

#[cfg(unix)]
fn notify_pair() -> io::Result<(UnixStream, UnixStream)> {
    let (read, write) = UnixStream::pair()?;
    read.set_nonblocking(true)?;
    write.set_nonblocking(true)?;
    Ok((read, write))
}

#[cfg(windows)]
fn notify_pair() -> io::Result<(TcpStream, TcpStream)> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    let write = TcpStream::connect(listener.local_addr()?)?;
    let own_address = write.local_addr()?;
    for _ in 0..LOCAL_FORWARD_MAX_ACCEPTS {
        let (read, address) = listener.accept()?;
        if address == own_address {
            read.set_nonblocking(true)?;
            write.set_nonblocking(true)?;
            write.set_nodelay(true)?;
            return Ok((read, write));
        }
    }
    Err(io::Error::new(
        io::ErrorKind::ConnectionAborted,
        "proxy wakeup connection rejected",
    ))
}

#[cfg(unix)]
fn socket_handle(socket: &impl AsRawFd) -> std::os::fd::RawFd {
    socket.as_raw_fd()
}

#[cfg(windows)]
fn socket_handle(socket: &impl AsRawSocket) -> windows_sys::Win32::Networking::WinSock::SOCKET {
    socket.as_raw_socket() as _
}

fn poll_sockets(descriptors: &mut [PollFd], timeout: i32) -> io::Result<()> {
    // SAFETY: the descriptor array remains live and borrowed for the syscall.
    #[cfg(unix)]
    let result = unsafe { libc::poll(descriptors.as_mut_ptr(), descriptors.len() as _, timeout) };
    #[cfg(windows)]
    let result = unsafe { WSAPoll(descriptors.as_mut_ptr(), descriptors.len() as _, timeout) };
    if result >= 0 {
        return Ok(());
    }
    #[cfg(unix)]
    return Err(io::Error::last_os_error());
    #[cfg(windows)]
    return Err(io::Error::from_raw_os_error(unsafe { WSAGetLastError() }));
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    fn echo_server(listener: TcpListener) {
        thread::spawn(move || {
            for incoming in listener.incoming() {
                let Ok(mut stream) = incoming else { break };
                thread::spawn(move || {
                    let mut buffer = [0u8; 4096];
                    loop {
                        match stream.read(&mut buffer) {
                            Ok(0) | Err(_) => break,
                            Ok(count) => {
                                if stream.write_all(&buffer[..count]).is_err() {
                                    break;
                                }
                            }
                        }
                    }
                });
            }
        });
    }

    fn read_until_headers<S: Read>(stream: &mut S) -> String {
        let mut data = Vec::new();
        let mut byte = [0u8; 1];
        while data.len() < 16 * 1024 {
            if stream.read_exact(&mut byte).is_err() {
                break;
            }
            data.push(byte[0]);
            if data.ends_with(b"\r\n\r\n") {
                break;
            }
        }
        String::from_utf8_lossy(&data).to_string()
    }

    #[test]
    fn validation_accepts_supported_forms_and_refuses_unsafe_text() {
        for value in [
            "http://127.0.0.1:3128",
            "https://user:pass@proxy.example:8443",
            "socks4://proxy.example",
            "socks4a://proxy.example:1080",
            "socks5://user:pass@[::1]:1080",
            "socks5h://user:pass@proxy.example",
            " SOCKS5://PROXY.EXAMPLE ",
        ] {
            validate(value).unwrap_or_else(|error| panic!("{value}: {error:#}"));
        }
        assert!(validate("").is_ok());
        assert!(validate("   ").is_ok());
        for value in [
            "ftp://proxy.example",
            "http://",
            "http://user:supersecret@",
            "socks5://user@host:1080",
            "socks4://user:pass@host:1080",
            "http://user:sec%0dret@host:3128",
            "http://host:3128/path",
        ] {
            let error = validate(value).unwrap_err();
            let text = format!("{error:#}");
            assert!(!text.contains("supersecret"), "{text}");
            assert!(!text.contains("sec"), "{text}");
        }
    }

    #[test]
    fn defaults_and_precedence_follow_the_legacy_client() {
        let http = Proxy::parse("http://proxy.example").unwrap();
        assert_eq!((http.scheme, http.port), (Scheme::Http, 80));
        let socks = Proxy::parse("socks5://proxy.example").unwrap();
        assert_eq!(socks.port, 1080);

        let settings = WorkspaceData {
            proxy: "socks5://global.example:1080".into(),
            enable_global_proxy: true,
            ..WorkspaceData::default()
        };
        let mut bookmark = Bookmark {
            proxy: String::new(),
            ..Bookmark::default()
        };
        assert_eq!(
            resolve(&bookmark, &settings).unwrap().unwrap().host,
            "global.example"
        );
        bookmark.proxy = "http://bookmark.example:3128".into();
        assert_eq!(
            resolve(&bookmark, &settings).unwrap().unwrap().host,
            "bookmark.example"
        );
        bookmark.proxy = "  ".into();
        assert_eq!(
            resolve(&bookmark, &settings).unwrap().unwrap().host,
            "global.example"
        );

        let disabled = WorkspaceData {
            enable_global_proxy: false,
            ..settings.clone()
        };
        assert!(resolve(&bookmark, &disabled).unwrap().is_none());
        let empty_global = WorkspaceData {
            proxy: String::new(),
            ..settings
        };
        assert!(resolve(&bookmark, &empty_global).is_err());
    }

    fn http_proxy_fixture() -> (SocketAddr, Arc<std::sync::Mutex<Vec<String>>>) {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let address = listener.local_addr().unwrap();
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen_thread = Arc::clone(&seen);
        thread::spawn(move || {
            for incoming in listener.incoming() {
                let Ok(mut client) = incoming else { break };
                let seen = Arc::clone(&seen_thread);
                thread::spawn(move || {
                    let request = read_until_headers(&mut client);
                    let first = request.lines().next().unwrap_or_default().to_owned();
                    seen.lock().unwrap().push(request.clone());
                    let Some(target) = first
                        .strip_prefix("CONNECT ")
                        .and_then(|rest| rest.split_whitespace().next())
                    else {
                        let _ = client.write_all(b"HTTP/1.1 400 Bad Request\r\n\r\n");
                        return;
                    };
                    let Some((host, port)) = target.rsplit_once(':') else {
                        let _ = client.write_all(b"HTTP/1.1 400 Bad Request\r\n\r\n");
                        return;
                    };
                    let port: u16 = port.parse().unwrap_or(0);
                    // The fixture stands in for the proxy's own DNS resolver.
                    let _ = host;
                    let Ok(mut upstream) = TcpStream::connect((Ipv4Addr::LOCALHOST, port)) else {
                        let _ = client.write_all(b"HTTP/1.1 502 Bad Gateway\r\n\r\n");
                        return;
                    };
                    if client
                        .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                        .is_err()
                    {
                        return;
                    }
                    let mut client_read = client.try_clone().unwrap();
                    let mut upstream_write = upstream.try_clone().unwrap();
                    let pump_out = thread::spawn(move || {
                        let _ = io::copy(&mut client_read, &mut upstream_write);
                        let _ = upstream_write.shutdown(Shutdown::Write);
                    });
                    let _ = io::copy(&mut upstream, &mut client);
                    let _ = client.shutdown(Shutdown::Write);
                    let _ = pump_out.join();
                });
            }
        });
        (address, seen)
    }

    #[test]
    fn http_connect_preserves_dns_name_and_rejects_without_fallback() {
        let echo = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let target_port = echo.local_addr().unwrap().port();
        echo_server(echo);
        let (proxy_address, seen) = http_proxy_fixture();
        let proxy = Proxy::parse(&format!("http://user:pass@{proxy_address}")).unwrap();
        let mut tunnel = connect(&proxy, "destination.invalid", target_port).unwrap();
        tunnel.write_all(b"hello").unwrap();
        let mut reply = [0u8; 5];
        tunnel.read_exact(&mut reply).unwrap();
        assert_eq!(&reply, b"hello");
        let requests = seen.lock().unwrap();
        assert!(requests[0].starts_with("CONNECT destination.invalid:"));
        assert!(requests[0].contains("Proxy-Authorization: Basic dXNlcjpwYXNz"));

        // The same target port exists locally, but a proxy that refuses the
        // CONNECT must make the session fail rather than open a direct socket.
        let refusing = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let refusing_address = refusing.local_addr().unwrap();
        thread::spawn(move || {
            if let Ok((mut stream, _)) = refusing.accept() {
                let _ = read_until_headers(&mut stream);
                let _ = stream.write_all(b"HTTP/1.1 403 Forbidden\r\n\r\n");
            }
        });
        let refused = Proxy::parse(&format!("http://{refusing_address}")).unwrap();
        let error = connect(&refused, "127.0.0.1", target_port).err().unwrap();
        assert!(error.to_string().contains("403"), "{error:#}");
    }

    fn socks5_fixture(require_auth: bool) -> (SocketAddr, Arc<std::sync::Mutex<Vec<u8>>>) {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let address = listener.local_addr().unwrap();
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen_thread = Arc::clone(&seen);
        thread::spawn(move || {
            let Ok((mut client, _)) = listener.accept() else {
                return;
            };
            let mut greeting = [0u8; 2];
            if client.read_exact(&mut greeting).is_err() {
                return;
            }
            let mut methods = vec![0u8; greeting[1] as usize];
            if client.read_exact(&mut methods).is_err() {
                return;
            }
            let method = if require_auth { 2 } else { 0 };
            if !methods.contains(&method) {
                let _ = client.write_all(&[5, 0xff]);
                return;
            }
            if client.write_all(&[5, method]).is_err() {
                return;
            }
            if require_auth {
                let mut version = [0u8; 1];
                let mut ulen = [0u8; 1];
                if client.read_exact(&mut version).is_err() || client.read_exact(&mut ulen).is_err()
                {
                    return;
                }
                let mut user = vec![0u8; ulen[0] as usize];
                let mut plen = [0u8; 1];
                if client.read_exact(&mut user).is_err() || client.read_exact(&mut plen).is_err() {
                    return;
                }
                let mut pass = vec![0u8; plen[0] as usize];
                if client.read_exact(&mut pass).is_err() {
                    return;
                }
                seen_thread
                    .lock()
                    .unwrap()
                    .extend_from_slice(&[ulen[0], plen[0]]);
                seen_thread.lock().unwrap().extend_from_slice(&user);
                seen_thread.lock().unwrap().extend_from_slice(&pass);
                if user != b"user" || pass != b"pass" {
                    let _ = client.write_all(&[1, 1]);
                    return;
                }
                if client.write_all(&[1, 0]).is_err() {
                    return;
                }
            }
            let mut request = [0u8; 4];
            if client.read_exact(&mut request).is_err() {
                return;
            }
            let mut host = if request[3] == 3 {
                let mut len = [0u8; 1];
                if client.read_exact(&mut len).is_err() {
                    return;
                }
                let mut name = vec![0u8; len[0] as usize];
                if client.read_exact(&mut name).is_err() {
                    return;
                }
                name
            } else if request[3] == 1 {
                let mut ip = [0u8; 4];
                if client.read_exact(&mut ip).is_err() {
                    return;
                }
                ip.to_vec()
            } else {
                return;
            };
            let mut port = [0u8; 2];
            if client.read_exact(&mut port).is_err() {
                return;
            }
            seen_thread.lock().unwrap().extend_from_slice(&host);
            let target = String::from_utf8_lossy(&host).into_owned();
            host.clear();
            let Ok(mut upstream) = TcpStream::connect((target.as_str(), u16::from_be_bytes(port)))
            else {
                let _ = client.write_all(&[5, 5, 0, 1, 0, 0, 0, 0, 0, 0]);
                return;
            };
            if client.write_all(&[5, 0, 0, 1, 127, 0, 0, 1, 0, 0]).is_err() {
                return;
            }
            let mut client_read = client.try_clone().unwrap();
            let mut upstream_write = upstream.try_clone().unwrap();
            let pump_out = thread::spawn(move || {
                let _ = io::copy(&mut client_read, &mut upstream_write);
                let _ = upstream_write.shutdown(Shutdown::Write);
            });
            let _ = io::copy(&mut upstream, &mut client);
            let _ = client.shutdown(Shutdown::Write);
            let _ = pump_out.join();
        });
        (address, seen)
    }

    #[test]
    fn socks5_authenticates_and_keeps_the_destination_name() {
        let echo = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let target_port = echo.local_addr().unwrap().port();
        echo_server(echo);
        let (proxy_address, seen) = socks5_fixture(true);
        let proxy = Proxy::parse(&format!("socks5://user:pass@{proxy_address}")).unwrap();
        let mut tunnel = connect(&proxy, "localhost", target_port).unwrap();
        tunnel.write_all(b"ping").unwrap();
        let mut reply = [0u8; 4];
        tunnel.read_exact(&mut reply).unwrap();
        assert_eq!(&reply, b"ping");
        let seen = seen.lock().unwrap();
        assert!(
            seen.windows(4).any(|window| window == b"user"),
            "username was not forwarded"
        );
        assert!(
            seen.windows(4).any(|window| window == b"pass"),
            "password was not forwarded"
        );
    }

    #[test]
    fn socks5_domain_target_is_sent_to_the_proxy() {
        let (proxy_address, seen) = socks5_fixture(false);
        let proxy = Proxy::parse(&format!("socks5h://{proxy_address}")).unwrap();
        // The fixture can resolve localhost; the important assertion is that a
        // name (not a locally resolved address) reached the proxy.
        let _ = connect(&proxy, "localhost", 1).err().unwrap();
        let seen = seen.lock().unwrap();
        assert!(seen.windows(9).any(|window| window == b"localhost"));
    }

    fn socks4a_fixture() -> (SocketAddr, Arc<std::sync::Mutex<Vec<u8>>>) {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let address = listener.local_addr().unwrap();
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen_thread = Arc::clone(&seen);
        thread::spawn(move || {
            let Ok((mut client, _)) = listener.accept() else {
                return;
            };
            let mut head = [0u8; 8];
            if client.read_exact(&mut head).is_err() {
                return;
            }
            let mut user = Vec::new();
            let mut byte = [0u8; 1];
            while client.read_exact(&mut byte).is_ok() && byte[0] != 0 {
                user.push(byte[0]);
            }
            let mut name = Vec::new();
            while client.read_exact(&mut byte).is_ok() && byte[0] != 0 {
                name.push(byte[0]);
            }
            seen_thread.lock().unwrap().extend_from_slice(&name);
            let target = String::from_utf8_lossy(&name).into_owned();
            let port = u16::from_be_bytes([head[2], head[3]]);
            let Ok(mut upstream) = TcpStream::connect((target.as_str(), port)) else {
                let _ = client.write_all(&[0, 91, 0, 0, 0, 0, 0, 0]);
                return;
            };
            if client.write_all(&[0, 90, 0, 0, 0, 0, 0, 0]).is_err() {
                return;
            }
            let mut client_read = client.try_clone().unwrap();
            let mut upstream_write = upstream.try_clone().unwrap();
            let pump_out = thread::spawn(move || {
                let _ = io::copy(&mut client_read, &mut upstream_write);
                let _ = upstream_write.shutdown(Shutdown::Write);
            });
            let _ = io::copy(&mut upstream, &mut client);
            let _ = client.shutdown(Shutdown::Write);
            let _ = pump_out.join();
        });
        (address, seen)
    }

    #[test]
    fn socks4a_sends_the_destination_name() {
        let echo = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let target_port = echo.local_addr().unwrap().port();
        echo_server(echo);
        let (proxy_address, seen) = socks4a_fixture();
        let proxy = Proxy::parse(&format!("socks4a://{proxy_address}")).unwrap();
        let mut tunnel = connect(&proxy, "localhost", target_port).unwrap();
        tunnel.write_all(b"v4a").unwrap();
        let mut reply = [0u8; 3];
        tunnel.read_exact(&mut reply).unwrap();
        assert_eq!(&reply, b"v4a");
        assert!(
            seen.lock()
                .unwrap()
                .windows(9)
                .any(|window| window == b"localhost")
        );
    }

    #[test]
    fn https_connect_uses_verified_tls() {
        use openssl::{
            asn1::Asn1Time,
            bn::{BigNum, MsbOption},
            hash::MessageDigest,
            pkey::PKey,
            rsa::Rsa,
            x509::{
                X509, X509NameBuilder,
                extension::{BasicConstraints, ExtendedKeyUsage, KeyUsage, SubjectAlternativeName},
            },
        };

        fn serial() -> openssl::asn1::Asn1Integer {
            let mut serial = BigNum::new().unwrap();
            serial.rand(159, MsbOption::ONE, false).unwrap();
            serial.to_asn1_integer().unwrap()
        }
        fn dated(builder: &mut openssl::x509::X509Builder) {
            builder
                .set_not_before(&Asn1Time::days_from_now(0).unwrap())
                .unwrap();
            builder
                .set_not_after(&Asn1Time::days_from_now(30).unwrap())
                .unwrap();
        }
        fn named(common_name: &str) -> openssl::x509::X509Name {
            let mut name = X509NameBuilder::new().unwrap();
            name.append_entry_by_text("CN", common_name).unwrap();
            name.build()
        }

        let ca_key = PKey::from_rsa(Rsa::generate(2048).unwrap()).unwrap();
        let ca_name = named("Misaki Proxy Test CA");
        let mut ca_builder = X509::builder().unwrap();
        ca_builder.set_version(2).unwrap();
        ca_builder.set_serial_number(&serial()).unwrap();
        ca_builder.set_subject_name(&ca_name).unwrap();
        ca_builder.set_issuer_name(&ca_name).unwrap();
        ca_builder.set_pubkey(&ca_key).unwrap();
        dated(&mut ca_builder);
        ca_builder
            .append_extension(BasicConstraints::new().critical().ca().build().unwrap())
            .unwrap();
        ca_builder
            .append_extension(
                KeyUsage::new()
                    .critical()
                    .key_cert_sign()
                    .crl_sign()
                    .build()
                    .unwrap(),
            )
            .unwrap();
        ca_builder.sign(&ca_key, MessageDigest::sha256()).unwrap();
        let ca_certificate = ca_builder.build();

        let key = PKey::from_rsa(Rsa::generate(2048).unwrap()).unwrap();
        let name = named("localhost");
        let mut builder = X509::builder().unwrap();
        builder.set_version(2).unwrap();
        builder.set_serial_number(&serial()).unwrap();
        builder.set_subject_name(&name).unwrap();
        builder
            .set_issuer_name(ca_certificate.subject_name())
            .unwrap();
        builder.set_pubkey(&key).unwrap();
        dated(&mut builder);
        builder
            .append_extension(BasicConstraints::new().critical().build().unwrap())
            .unwrap();
        builder
            .append_extension(ExtendedKeyUsage::new().server_auth().build().unwrap())
            .unwrap();
        let context = builder.x509v3_context(Some(&ca_certificate), None);
        let san = SubjectAlternativeName::new()
            .dns("localhost")
            .ip("127.0.0.1")
            .build(&context)
            .unwrap();
        builder.append_extension(san).unwrap();
        builder.sign(&ca_key, MessageDigest::sha256()).unwrap();
        let certificate = builder.build();

        let identity = native_tls::Identity::from_pkcs8(
            &certificate.to_pem().unwrap(),
            &key.private_key_to_pem_pkcs8().unwrap(),
        )
        .unwrap();
        let acceptor = native_tls::TlsAcceptor::new(identity).unwrap();
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let proxy_address = listener.local_addr().unwrap();
        thread::spawn(move || {
            if let Ok((stream, _)) = listener.accept() {
                let Ok(mut tls) = acceptor.accept(stream) else {
                    return;
                };
                let request = read_until_headers(&mut tls);
                if !request.starts_with("CONNECT ") {
                    return;
                }
                if tls
                    .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                    .is_err()
                {
                    return;
                }
                let mut buffer = [0u8; 1024];
                if let Ok(count) = tls.read(&mut buffer) {
                    let _ = tls.write_all(&buffer[..count]);
                }
            }
        });

        let echo = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let target_port = echo.local_addr().unwrap().port();
        echo_server(echo);

        let mut connector_builder = SslConnector::builder(SslMethod::tls()).unwrap();
        connector_builder
            .cert_store_mut()
            .add_cert(ca_certificate.clone())
            .unwrap();
        let connector = connector_builder.build();
        let proxy = Proxy::parse(&format!("https://localhost:{}", proxy_address.port())).unwrap();
        let tcp = connect_proxy(&proxy.host, proxy.port).unwrap();
        let tls = tls_handshake(tcp, &proxy.host, &connector).unwrap();
        let mut tunnel = http_connect(tls, &proxy, "localhost", target_port).unwrap();
        tunnel.write_all(b"tls").unwrap();
        let mut reply = [0u8; 3];
        tunnel.read_exact(&mut reply).unwrap();
        assert_eq!(&reply, b"tls");
    }

    #[cfg(unix)]
    #[test]
    fn session_config_round_trips_without_echoing_credentials() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("proxy.conf");
        let proxy = Proxy::parse("socks5://user:supersecret@proxy.example:1080").unwrap();
        write_session_config(&proxy, &path).unwrap();
        let metadata = fs::metadata(&path).unwrap();
        assert_eq!(metadata.mode() & 0o077, 0);
        let parsed = read_session_config(&path).unwrap();
        assert_eq!(parsed.host, "proxy.example");
        assert_eq!(parsed.username(), "user");
        assert_eq!(parsed.password(), "supersecret");
        let debug = format!("{parsed:?}");
        assert!(!debug.contains("supersecret"));
        assert!(!debug.contains("user"));

        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(read_session_config(&path).is_err());
    }

    #[test]
    fn unsupported_schemes_fail_closed() {
        for value in ["ftp://host", "ssh://host:22", "http+unix://host"] {
            assert!(validate(value).is_err(), "{value}");
        }
        assert!(connect_proxy("127.0.0.1", 1).is_err());
    }
}
