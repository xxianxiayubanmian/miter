use crate::{
    model::{Bookmark, WorkspaceData, home_dir, local_dir},
    proxy,
    transport::{self, Endpoint, FtpTarget, Spawn},
};
use anyhow::{Context, Result, bail, ensure};
use gtk::gio;
use std::{
    ffi::OsString,
    io::{self, Read, Write},
    os::fd::AsRawFd,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

pub enum Launch {
    Terminal(Spawn, Endpoint),
    Files(Endpoint),
    External,
}

pub fn local_spawn(bookmark: &Bookmark, settings: &WorkspaceData, cwd: PathBuf) -> Spawn {
    let shell = if !bookmark.exec_linux.is_empty() {
        OsString::from(&bookmark.exec_linux)
    } else if !settings.shell.is_empty() {
        OsString::from(&settings.shell)
    } else {
        std::env::var_os("SHELL")
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "/bin/bash".into())
    };
    let args = if !bookmark.exec_linux.is_empty() || !bookmark.exec_linux_args.is_empty() {
        &bookmark.exec_linux_args
    } else {
        &settings.shell_args
    };
    let mut argv = Vec::with_capacity(1 + args.len());
    argv.push(shell);
    argv.extend(args.iter().map(OsString::from));
    spawn(argv, cwd)
}

fn spawn(argv: Vec<OsString>, cwd: PathBuf) -> Spawn {
    Spawn {
        argv,
        cwd,
        env: Vec::new(),
    }
}

pub fn launch(bookmark: &Bookmark, data: &WorkspaceData, local: PathBuf) -> Result<Launch> {
    let terminal = |argv| {
        Ok(Launch::Terminal(
            spawn(argv, local.clone()),
            Endpoint::Unavailable,
        ))
    };
    match bookmark.protocol() {
        "local" => Ok(Launch::Terminal(
            local_spawn(bookmark, data, local),
            Endpoint::Local,
        )),
        "ssh" | "sftp" => {
            ensure!(
                bookmark.enable_ssh != Some(false) || bookmark.enable_sftp != Some(false),
                "至少启用终端或 SFTP"
            );
            let (command, session) = transport::ssh(bookmark, data, &local)?;
            Ok(Launch::Terminal(command, Endpoint::Ssh(session)))
        }
        "ftp" | "ftps" => {
            check_host(&bookmark.host)?;
            let session_proxy = proxy::resolve(bookmark, data)?;
            let mut connection = bookmark.clone();
            connection.secure |= connection.protocol() == "ftps";
            Ok(Launch::Files(Endpoint::Ftp(Arc::new(FtpTarget {
                bookmark: connection,
                proxy: session_proxy,
            }))))
        }
        "telnet" => {
            check_host(&bookmark.host)?;
            let session_proxy = proxy::resolve(bookmark, data)?;
            let (host, port) = match session_proxy {
                Some(session_proxy) => {
                    let address = proxy::local_forward(
                        &session_proxy,
                        &bookmark.host,
                        bookmark.effective_port(),
                    )?;
                    (address.ip().to_string(), address.port())
                }
                None => (bookmark.host.clone(), bookmark.effective_port()),
            };
            terminal(vec![
                executable(&["telnet"], "安装系统 Telnet 客户端")?,
                host.into(),
                port.to_string().into(),
            ])
        }
        "serial" => {
            ensure!(
                Path::new(&bookmark.path).is_absolute(),
                "串口需要绝对设备路径，如 /dev/ttyUSB0"
            );
            terminal(vec![
                std::env::current_exe()?.into_os_string(),
                "--serial".into(),
                bookmark.path.clone().into(),
                if bookmark.baud_rate == 0 {
                    "9600".into()
                } else {
                    bookmark.baud_rate.to_string().into()
                },
                if bookmark.data_bits == 0 {
                    "8".into()
                } else {
                    bookmark.data_bits.to_string().into()
                },
                if bookmark.stop_bits == 0 {
                    "1".into()
                } else {
                    bookmark.stop_bits.to_string().into()
                },
                bookmark.parity.clone().into(),
                if bookmark.rtscts {
                    "hardware"
                } else if bookmark.xon || bookmark.xoff {
                    "software"
                } else {
                    "none"
                }
                .into(),
                bookmark.tx_line_ending.clone().into(),
                bookmark.rx_line_ending.clone().into(),
            ])
        }
        "rdp" => {
            if proxy::resolve(bookmark, data)?.is_some() {
                bail!(
                    "RDP 经本地转发会破坏 TLS 证书名称校验，已拒绝在启用代理时直连；请关闭会话代理"
                );
            }
            let host = authority(&bookmark.host, bookmark.effective_port())?;
            let mut argv = vec![
                executable(&["xfreerdp3", "xfreerdp"], "安装 FreeRDP")?,
                format!("/v:{host}").into(),
                "+dynamic-resolution".into(),
                "+clipboard".into(),
            ];
            if !bookmark.username.is_empty() {
                argv.push(format!("/u:{}", bookmark.username).into());
            }
            if !bookmark.domain.is_empty() {
                argv.push(format!("/d:{}", bookmark.domain).into());
            }
            if !bookmark.password.is_empty() {
                return Err(anyhow::anyhow!(
                    "FreeRDP 密码必须在交互窗口中输入；请勿写入连接书签"
                ));
            }
            terminal(argv)
        }
        "vnc" | "spice" => {
            check_host(&bookmark.host)?;
            let scheme = bookmark.protocol();
            let address = match proxy::resolve(bookmark, data)? {
                Some(session_proxy) => {
                    if scheme == "spice" {
                        bail!(
                            "SPICE 经本地转发会破坏 TLS 证书名称校验，已拒绝在启用代理时直连；请关闭会话代理"
                        );
                    }
                    let address = proxy::local_forward(
                        &session_proxy,
                        &bookmark.host,
                        bookmark.effective_port(),
                    )?;
                    authority(&address.ip().to_string(), address.port())?
                }
                None => authority(&bookmark.host, bookmark.effective_port())?,
            };
            let uri = format!("{scheme}://{address}");
            let command = executable(
                &["remote-viewer"],
                "安装 virt-viewer（remote-viewer）以打开 VNC 或 SPICE",
            )?;
            let mut command = std::process::Command::new(command);
            if bookmark.view_only {
                command.arg("--view-only");
            }
            let mut child = command.arg(uri).spawn().context("无法启动远程桌面客户端")?;
            std::thread::spawn(move || {
                let _ = child.wait();
            });
            Ok(Launch::External)
        }
        "web" => {
            if proxy::resolve(bookmark, data)?.is_some() {
                bail!("网页会话由系统浏览器打开，无法应用会话代理；已拒绝在启用代理时直接打开");
            }
            let url = url::Url::parse(&bookmark.url).context("请输入完整的网页地址")?;
            ensure!(
                matches!(url.scheme(), "http" | "https")
                    && url.host().is_some()
                    && url.username().is_empty()
                    && url.password().is_none(),
                "仅支持不含凭据的 HTTP(S) 地址"
            );
            gio::AppInfo::launch_default_for_uri(url.as_str(), None::<&gio::AppLaunchContext>)
                .context("无法打开默认浏览器")?;
            Ok(Launch::External)
        }
        other => bail!("无法打开会话类型 {other}"),
    }
}

fn executable(names: &[&str], help: &str) -> Result<OsString> {
    names
        .iter()
        .find_map(|name| gtk::glib::find_program_in_path(name).map(PathBuf::into_os_string))
        .with_context(|| help.to_owned())
}

pub fn check_host(host: &str) -> Result<()> {
    ensure!(
        !host.is_empty()
            && !host.starts_with('-')
            && host.len() <= 253
            && host
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b".-:_[]%".contains(&b)),
        "主机名或地址无效"
    );
    Ok(())
}

fn authority(host: &str, port: u16) -> Result<String> {
    check_host(host)?;
    let host = host.trim_matches(['[', ']']);
    Ok(if host.contains(':') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    })
}

pub fn start_local_path(bookmark: &Bookmark, settings: &WorkspaceData) -> PathBuf {
    if !bookmark.start_directory_local.is_empty() {
        local_dir(&bookmark.start_directory_local)
    } else if !settings.local_directory.is_empty() {
        local_dir(&settings.local_directory)
    } else {
        home_dir()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn proxied_settings() -> WorkspaceData {
        WorkspaceData {
            proxy: "socks5://127.0.0.1:1080".into(),
            enable_global_proxy: true,
            ..WorkspaceData::default()
        }
    }

    #[test]
    fn enabled_proxy_refuses_protocols_that_would_bypass_it() {
        let directory = tempfile::tempdir().unwrap();
        for (kind, expected) in [("rdp", "RDP"), ("spice", "SPICE"), ("web", "网页")] {
            let bookmark = Bookmark {
                kind: kind.into(),
                host: "example.com".into(),
                url: "https://example.com".into(),
                ..Bookmark::default()
            };
            let error = launch(
                &bookmark,
                &proxied_settings(),
                directory.path().to_path_buf(),
            )
            .err()
            .unwrap();
            let text = format!("{error:#}");
            assert!(text.contains(expected), "{kind}: {text}");
            assert!(text.contains("代理"), "{kind}: {text}");
        }
    }

    #[test]
    fn ftp_launch_carries_the_resolved_global_proxy() {
        let directory = tempfile::tempdir().unwrap();
        let bookmark = Bookmark {
            kind: "ftp".into(),
            host: "ftp.example".into(),
            ..Bookmark::default()
        };
        let first = launch(
            &bookmark,
            &proxied_settings(),
            directory.path().to_path_buf(),
        )
        .unwrap();
        let Launch::Files(Endpoint::Ftp(target)) = first else {
            panic!("FTP launch must produce a file endpoint");
        };
        assert!(target.proxy.is_some());

        let disabled = WorkspaceData {
            enable_global_proxy: false,
            ..proxied_settings()
        };
        let second = launch(&bookmark, &disabled, directory.path().to_path_buf()).unwrap();
        let Launch::Files(Endpoint::Ftp(target)) = second else {
            panic!("FTP launch must produce a file endpoint");
        };
        assert!(target.proxy.is_none());
    }

    #[test]
    fn proxy_does_not_affect_local_terminals() {
        let directory = tempfile::tempdir().unwrap();
        let bookmark = Bookmark {
            kind: "local".into(),
            ..Bookmark::default()
        };
        let launch = launch(
            &bookmark,
            &proxied_settings(),
            directory.path().to_path_buf(),
        )
        .unwrap();
        assert!(matches!(launch, Launch::Terminal(_, Endpoint::Local)));
    }
}

pub fn serial(args: &[OsString]) -> Result<()> {
    use serialport::{DataBits, FlowControl, Parity, StopBits};
    let [path, baud, data, stop, parity, flow, tx, rx] = args else {
        bail!("invalid serial launch options");
    };
    let path = path.to_str().context("串口路径必须是 UTF-8")?;
    let baud = baud.to_str().context("无效波特率")?.parse()?;
    let port = serialport::new(path, baud)
        .data_bits(match data.to_str() {
            Some("5") => DataBits::Five,
            Some("6") => DataBits::Six,
            Some("7") => DataBits::Seven,
            Some("8") => DataBits::Eight,
            _ => bail!("不支持的数据位"),
        })
        .stop_bits(match stop.to_str() {
            Some("1") => StopBits::One,
            Some("2") => StopBits::Two,
            _ => bail!("不支持的停止位"),
        })
        .parity(match parity.to_str() {
            Some("even") => Parity::Even,
            Some("odd") => Parity::Odd,
            Some("" | "none") => Parity::None,
            _ => bail!("不支持的校验位"),
        })
        .flow_control(match flow.to_str() {
            Some("hardware") => FlowControl::Hardware,
            Some("software") => FlowControl::Software,
            _ => FlowControl::None,
        })
        .timeout(Duration::from_millis(250));
    let mut port = port
        .open_native()
        .with_context(|| format!("无法打开串口 {path}"))?;
    let _raw = RawTty::new(libc::STDIN_FILENO)?;
    let mut stdin = io::stdin().lock();
    let mut stdout = io::stdout().lock();
    writeln!(stdout, "串口 {path} · {baud} baud · Ctrl+] 断开\r")?;
    stdout.flush()?;
    let mut entries = [
        libc::pollfd {
            fd: libc::STDIN_FILENO,
            events: libc::POLLIN,
            revents: 0,
        },
        libc::pollfd {
            fd: port.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        },
    ];
    let mut buf = [0; 8192];
    let mut converted = Vec::with_capacity(2 * buf.len());
    let tx = match tx.to_str().unwrap_or_default() {
        "\n" | "lf" => b"\n".as_slice(),
        "\r\n" | "crlf" => b"\r\n".as_slice(),
        _ => b"\r".as_slice(),
    };
    let mut previous_cr = false;
    loop {
        let ready = unsafe { libc::poll(entries.as_mut_ptr(), entries.len() as _, -1) };
        if ready < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(error.into());
        }
        if entries
            .iter()
            .any(|entry| entry.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0)
        {
            return Ok(());
        }
        if entries[0].revents & libc::POLLIN != 0 {
            let n = stdin.read(&mut buf)?;
            if n == 0 {
                return Ok(());
            }
            converted.clear();
            let exit = buf[..n].iter().position(|&b| b == 0x1d);
            for &b in &buf[..exit.unwrap_or(n)] {
                if b == b'\r' {
                    converted.extend_from_slice(tx);
                } else {
                    converted.push(b);
                }
            }
            port.write_all(&converted)?;
            if exit.is_some() {
                return Ok(());
            }
        }
        if entries[1].revents & libc::POLLIN != 0 {
            let n = match port.read(&mut buf) {
                Err(e) if e.kind() == io::ErrorKind::TimedOut => continue,
                r => r?,
            };
            converted.clear();
            for &b in &buf[..n] {
                match rx.to_str() {
                    Some("lf_to_crlf") if b == b'\n' && !previous_cr => {
                        converted.extend_from_slice(b"\r\n")
                    }
                    Some("cr_to_crlf") if b == b'\r' => converted.extend_from_slice(b"\r\n"),
                    Some("cr_to_crlf") if b == b'\n' && previous_cr => (),
                    _ => converted.push(b),
                }
                previous_cr = b == b'\r';
            }
            stdout.write_all(&converted)?;
            stdout.flush()?;
        }
    }
}

struct RawTty {
    fd: i32,
    before: libc::termios,
}
impl RawTty {
    fn new(fd: i32) -> io::Result<Self> {
        let mut state = std::mem::MaybeUninit::uninit();
        if unsafe { libc::tcgetattr(fd, state.as_mut_ptr()) } != 0 {
            return Err(io::Error::last_os_error());
        }
        let before = unsafe { state.assume_init() };
        let mut now = before;
        unsafe { libc::cfmakeraw(&mut now) };
        if unsafe { libc::tcsetattr(fd, libc::TCSANOW, &now) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self { fd, before })
    }
}
impl Drop for RawTty {
    fn drop(&mut self) {
        unsafe {
            libc::tcsetattr(self.fd, libc::TCSANOW, &self.before);
        }
    }
}
