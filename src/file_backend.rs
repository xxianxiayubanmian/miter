//! File operations for the graphical file pane.
//!
//! The pane talks to this module for three kinds of endpoints:
//!
//! * the local machine (`FileBackend::local`),
//! * an SFTP subsystem spawned from an established SSH session,
//! * plain FTP / explicit FTPS through `suppaftp`.
//!
//! Every remote operation establishes its own short-lived child/connection. That keeps
//! failure handling simple (a broken SFTP child never poisons later navigations) and means
//! no background task or polling loop is left behind while the pane is hidden.
//!
//! Transfers are staged next to their destination and only moved into place after the
//! payload was written completely. A failed upload/download therefore leaves an existing
//! destination untouched.

use crate::proxy;
use crate::transport::{Endpoint, FtpTarget, SshSession};
#[cfg(windows)]
use std::os::windows::{ffi::OsStrExt, fs::MetadataExt};
#[cfg(unix)]
use std::{
    ffi::CString,
    os::unix::{ffi::OsStrExt, fs::PermissionsExt},
    process::Stdio,
    sync::Mutex,
};
use std::{
    fmt, io,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use suppaftp::{
    FtpError, FtpStream, ImplFtpStream, NativeTlsConnector, NativeTlsFtpStream, TlsStream,
    list::ListParser, types::FileType as FtpFileType,
};
#[cfg(unix)]
use tokio::process::{Child, Command};
use tokio::{
    fs,
    io::{AsyncRead, AsyncReadExt, AsyncWriteExt},
};

pub const TEXT_LIMIT: u64 = 1024 * 1024;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const SFTP_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(20);
const SFTP_CLOSE_TIMEOUT: Duration = Duration::from_secs(3);
#[cfg(unix)]
const SFTP_EXIT_TIMEOUT: Duration = Duration::from_secs(2);
#[cfg(unix)]
const STDERR_LIMIT: usize = 8 * 1024;

/// One row in a directory listing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub name: String,
    /// Full path. Local paths use the host separator; remote paths are POSIX paths.
    pub path: PathBuf,
    pub is_dir: bool,
    pub is_symlink: bool,
    pub size: u64,
    /// Unix seconds when the backend reported a modification time.
    pub modified: Option<u64>,
}

/// User-facing file operation failure. The variants exist so the pane can tell an
/// unavailable session apart from an empty directory.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FileError {
    Unavailable(String),
    NotFound(String),
    Conflict(String),
    Permission(String),
    InvalidName(String),
    Transfer(String),
    Protocol(String),
    Local(String),
}

impl fmt::Display for FileError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unavailable(message) => write!(f, "连接不可用：{message}"),
            Self::NotFound(message) => write!(f, "未找到：{message}"),
            Self::Conflict(message) => write!(f, "目标已存在：{message}"),
            Self::Permission(message) => write!(f, "没有权限：{message}"),
            Self::InvalidName(message) => write!(f, "名称无效：{message}"),
            Self::Transfer(message) => write!(f, "传输失败：{message}"),
            Self::Protocol(message) => write!(f, "远程操作失败：{message}"),
            Self::Local(message) => write!(f, "本机操作失败：{message}"),
        }
    }
}

impl std::error::Error for FileError {}

/// Reject names that would escape the directory a browser operation targets.
///
/// Only `/` is a separator on Linux; backslashes are legitimate file name characters and
/// are deliberately preserved. Control characters are preserved as well because remote
/// listings must stay faithful to the server.
pub fn validate_name(name: &str) -> Result<(), FileError> {
    if name.is_empty() {
        return Err(FileError::InvalidName("名称不能为空".into()));
    }
    if name == "." || name == ".." {
        return Err(FileError::InvalidName("不能使用 . 或 ..".into()));
    }
    if name.contains('/') || name.contains('\0') {
        return Err(FileError::InvalidName("名称不能包含路径分隔符".into()));
    }
    Ok(())
}

/// Join one validated name onto a directory.
pub fn child_path(dir: &Path, name: &str) -> Result<PathBuf, FileError> {
    validate_name(name)?;
    #[cfg(windows)]
    {
        let stem = name
            .split('.')
            .next()
            .unwrap_or_default()
            .trim_end()
            .to_ascii_uppercase();
        let reserved_device = matches!(
            stem.as_str(),
            "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
        ) || stem
            .strip_prefix("COM")
            .or_else(|| stem.strip_prefix("LPT"))
            .is_some_and(|n| {
                matches!(
                    n,
                    "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
                )
            });
        if reserved_device
            || name.ends_with(['.', ' '])
            || name.contains(['\\', ':', '*', '?', '"', '<', '>', '|'])
            || name.chars().any(char::is_control)
        {
            return Err(FileError::InvalidName(
                "名称不是有效的 Windows 文件名".into(),
            ));
        }
    }
    Ok(dir.join(name))
}

/// Join a POSIX remote path segment. Remote listings are always `/` separated.
pub fn posix_join(dir: &str, name: &str) -> Result<String, FileError> {
    validate_name(name)?;
    #[cfg(windows)]
    if name.contains(['\\', ':']) {
        return Err(FileError::InvalidName(
            "此远程名称不能安全地表示为 Windows 路径".into(),
        ));
    }
    if dir.is_empty() || dir == "." {
        Ok(name.to_string())
    } else if dir.ends_with('/') {
        Ok(format!("{dir}{name}"))
    } else {
        Ok(format!("{dir}/{name}"))
    }
}

fn ensure_direct_child(dir: &Path, path: &Path) -> Result<(), FileError> {
    fn relative_root(path: &Path) -> &Path {
        if path.as_os_str().is_empty() {
            Path::new(".")
        } else {
            path
        }
    }
    if path.file_name().is_some() && path.parent().map(relative_root) == Some(relative_root(dir)) {
        Ok(())
    } else {
        Err(FileError::InvalidName("只能操作当前目录中的项目".into()))
    }
}

fn remote_string(path: &Path) -> Result<String, FileError> {
    match path.to_str() {
        Some("") => Ok(".".to_string()),
        #[cfg(windows)]
        Some(text) if text.contains(['\\', ':']) => {
            Err(FileError::InvalidName("远程路径必须使用 POSIX 格式".into()))
        }
        Some(text) => Ok(text.to_string()),
        None => Err(FileError::InvalidName("远程路径无法用 UTF-8 表示".into())),
    }
}

fn system_seconds(time: SystemTime) -> Option<u64> {
    time.duration_since(UNIX_EPOCH)
        .ok()
        .map(|duration| duration.as_secs())
}

/// Build a unique sibling path used for staging or backups.
fn unique_sibling(target: &Path, tag: &str) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let parent = target.parent().unwrap_or_else(|| Path::new("."));
    let stem = target
        .file_name()
        .and_then(|name| name.to_str())
        .map(|name| name.chars().take(40).collect::<String>())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| "file".to_string());
    let serial = COUNTER.fetch_add(1, Ordering::Relaxed);
    parent.join(format!(
        ".{stem}.misaki-{}-{serial}-{}.{tag}",
        std::process::id(),
        UNIX_EPOCH.elapsed().map(|d| d.as_nanos()).unwrap_or(0)
    ))
}

fn unique_remote_sibling(target: &str, tag: &str) -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let (dir, name) = match target.rfind('/') {
        Some(index) => (&target[..index], &target[index + 1..]),
        None => ("", target),
    };
    let dir = if dir.is_empty() && target.starts_with('/') {
        "/"
    } else if dir.is_empty() {
        "."
    } else {
        dir
    };
    let stem = name.chars().take(40).collect::<String>();
    let serial = COUNTER.fetch_add(1, Ordering::Relaxed);
    let candidate = format!(
        ".{stem}.misaki-{}-{serial}-{}.{tag}",
        std::process::id(),
        UNIX_EPOCH.elapsed().map(|d| d.as_nanos()).unwrap_or(0)
    );
    posix_join(dir, &candidate).unwrap_or(candidate)
}

fn local_error(error: io::Error, path: &Path) -> FileError {
    match error.kind() {
        io::ErrorKind::NotFound => FileError::NotFound(path.display().to_string()),
        io::ErrorKind::PermissionDenied => FileError::Permission(path.display().to_string()),
        _ => FileError::Local(format!("{}: {error}", path.display())),
    }
}

async fn local_exists(path: &Path) -> Result<bool, FileError> {
    match fs::symlink_metadata(path).await {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(local_error(error, path)),
    }
}

/* ---------------------------------------------------------------------------------------
 * Backend
 * ------------------------------------------------------------------------------------- */

#[derive(Clone)]
enum Kind {
    Local,
    Ssh(Arc<SshSession>),
    Ftp(Arc<FtpTarget>),
    Unavailable(String),
}

#[derive(Clone)]
pub struct FileBackend {
    kind: Kind,
}

impl FileBackend {
    pub fn local() -> Self {
        Self { kind: Kind::Local }
    }

    pub fn unavailable(reason: impl Into<String>) -> Self {
        Self {
            kind: Kind::Unavailable(reason.into()),
        }
    }

    pub fn new(endpoint: &Endpoint) -> Self {
        let kind = match endpoint {
            Endpoint::Local => Kind::Local,
            Endpoint::Ssh(session) => Kind::Ssh(Arc::clone(session)),
            Endpoint::Ftp(target) => Kind::Ftp(Arc::clone(target)),
            Endpoint::Unavailable => return Self::unavailable("会话不可用，请先建立连接"),
        };
        Self { kind }
    }

    // File work already runs off the GTK thread. Check the live mux there.
    fn check(&self) -> Result<(), FileError> {
        match &self.kind {
            Kind::Local | Kind::Ftp(_) => Ok(()),
            Kind::Ssh(session) if session.is_ready() => Ok(()),
            Kind::Ssh(_) => Err(FileError::Unavailable(
                "SSH 会话尚未就绪，无法浏览远程文件".to_string(),
            )),
            Kind::Unavailable(reason) => Err(FileError::Unavailable(reason.clone())),
        }
    }

    pub fn supports_folders(&self) -> bool {
        matches!(self.kind, Kind::Ssh(_))
    }

    pub fn supports_editor(&self) -> bool {
        matches!(self.kind, Kind::Local | Kind::Ssh(_))
    }

    pub(crate) fn target_path(&self, dir: &Path, name: &str) -> Result<PathBuf, FileError> {
        if matches!(self.kind, Kind::Local) {
            child_path(dir, name)
        } else {
            posix_join(&remote_string(dir)?, name).map(PathBuf::from)
        }
    }

    pub async fn list(&self, dir: &Path) -> Result<(PathBuf, Vec<Entry>), FileError> {
        self.check()?;
        match &self.kind {
            Kind::Local => {
                let path = fs::canonicalize(dir)
                    .await
                    .map_err(|error| local_error(error, dir))?;
                let entries = local_list(&path).await?;
                Ok((path, entries))
            }
            Kind::Ssh(session) => {
                let path = remote_string(dir)?;
                let sftp = connect_sftp(session).await?;
                let outcome = async {
                    let resolved = sftp
                        .session
                        .canonicalize(&path)
                        .await
                        .map(PathBuf::from)
                        .map_err(|error| sftp_error(error, &path))?;
                    Ok((resolved.clone(), sftp_list(&sftp.session, &resolved).await?))
                }
                .await;
                sftp.finish().await;
                outcome
            }
            Kind::Ftp(target) => {
                let ftp = Arc::clone(target);
                let dir = remote_string(dir)?;
                blocking_ftp(move || FtpConnection::connect(&ftp)?.run(|ftp| ftp.list(&dir))).await
            }
            Kind::Unavailable(reason) => Err(FileError::Unavailable(reason.clone())),
        }
    }

    pub async fn mkdir(&self, dir: &Path, name: &str) -> Result<(), FileError> {
        self.check()?;
        let target = self.target_path(dir, name)?;
        match &self.kind {
            Kind::Local => match fs::create_dir(&target).await {
                Ok(()) => Ok(()),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                    Err(FileError::Conflict(target.display().to_string()))
                }
                Err(error) => Err(local_error(error, &target)),
            },
            Kind::Ssh(session) => {
                let sftp = connect_sftp(session).await?;
                let outcome = sftp_mkdir(&sftp.session, dir, name).await;
                sftp.finish().await;
                outcome
            }
            Kind::Ftp(connection) => {
                let ftp = Arc::clone(connection);
                let target = remote_string(&target)?;
                blocking_ftp(move || FtpConnection::connect(&ftp)?.run(|ftp| ftp.mkdir(&target)))
                    .await
            }
            Kind::Unavailable(reason) => Err(FileError::Unavailable(reason.clone())),
        }
    }

    pub async fn rename(
        &self,
        dir: &Path,
        from: &Path,
        new_name: &str,
        overwrite: bool,
    ) -> Result<(), FileError> {
        self.check()?;
        ensure_direct_child(dir, from)?;
        let target = self.target_path(dir, new_name)?;
        if from == target {
            return Ok(());
        }
        match &self.kind {
            Kind::Local => {
                if !overwrite && local_exists(&target).await? {
                    return Err(FileError::Conflict(target.display().to_string()));
                }
                match fs::symlink_metadata(&target).await {
                    Ok(metadata) => {
                        if metadata.is_dir() {
                            return Err(FileError::Conflict(format!(
                                "{} 是文件夹",
                                target.display()
                            )));
                        }
                    }
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                    Err(error) => return Err(local_error(error, &target)),
                }
                replace_local(from, &target, overwrite).await
            }
            Kind::Ssh(session) => {
                let sftp = connect_sftp(session).await?;
                let outcome = sftp_rename(&sftp.session, dir, from, new_name, overwrite).await;
                sftp.finish().await;
                outcome
            }
            Kind::Ftp(connection) => {
                let ftp = Arc::clone(connection);
                let from = remote_string(from)?;
                let target = remote_string(&target)?;
                blocking_ftp(move || {
                    FtpConnection::connect(&ftp)?.run(|ftp| ftp.rename(&from, &target, overwrite))
                })
                .await
            }
            Kind::Unavailable(reason) => Err(FileError::Unavailable(reason.clone())),
        }
    }

    pub async fn remove(&self, dir: &Path, entry: &Entry) -> Result<(), FileError> {
        self.check()?;
        ensure_direct_child(dir, &entry.path)?;
        match &self.kind {
            Kind::Local => remove_local(&entry.path).await,
            Kind::Ssh(session) => {
                let sftp = connect_sftp(session).await?;
                let outcome = sftp_remove(&sftp.session, &entry.path).await;
                sftp.finish().await;
                outcome
            }
            Kind::Ftp(target) => {
                let ftp = Arc::clone(target);
                let target = remote_string(&entry.path)?;
                let is_dir = entry.is_dir;
                blocking_ftp(move || {
                    FtpConnection::connect(&ftp)?.run(|ftp| ftp.remove(&target, is_dir))
                })
                .await
            }
            Kind::Unavailable(reason) => Err(FileError::Unavailable(reason.clone())),
        }
    }

    pub async fn exists(&self, path: &Path) -> Result<bool, FileError> {
        self.check()?;
        match &self.kind {
            Kind::Local => local_exists(path).await,
            Kind::Ssh(session) => {
                let sftp = connect_sftp(session).await?;
                let outcome = sftp_exists(&sftp.session, path).await;
                sftp.finish().await;
                outcome
            }
            Kind::Ftp(target) => {
                let ftp = Arc::clone(target);
                let path = remote_string(path)?;
                blocking_ftp(move || FtpConnection::connect(&ftp)?.run(|ftp| ftp.exists(&path)))
                    .await
            }
            Kind::Unavailable(reason) => Err(FileError::Unavailable(reason.clone())),
        }
    }

    /// Copy one local file into `remote_dir`. With `overwrite == false` an existing
    /// destination is reported as `FileError::Conflict` without touching it.
    pub async fn upload(
        &self,
        local: &Path,
        remote_dir: &Path,
        overwrite: bool,
    ) -> Result<(), FileError> {
        self.check()?;
        let name = local
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| FileError::InvalidName("本机文件名无法用 UTF-8 表示".into()))?
            .to_string();
        let target = self.target_path(remote_dir, &name)?;
        match &self.kind {
            Kind::Local => {
                let mut source = fs::File::open(local)
                    .await
                    .map_err(|error| local_error(error, local))?;
                receive_stream(&mut source, &target, overwrite).await
            }
            Kind::Ssh(session) => {
                let sftp = connect_sftp(session).await?;
                let outcome = sftp_upload(&sftp.session, local, remote_dir, &name, overwrite).await;
                sftp.finish().await;
                outcome
            }
            Kind::Ftp(target) => {
                let ftp = Arc::clone(target);
                let local = local.to_path_buf();
                let dir = remote_string(remote_dir)?;
                blocking_ftp(move || {
                    FtpConnection::connect(&ftp)?.run(|ftp| ftp.upload(&local, &dir, overwrite))
                })
                .await
            }
            Kind::Unavailable(reason) => Err(FileError::Unavailable(reason.clone())),
        }
    }

    /// Copy one remote file into `local_dir`. Returns the final local destination.
    pub async fn download(
        &self,
        remote: &Path,
        local_dir: &Path,
        overwrite: bool,
    ) -> Result<PathBuf, FileError> {
        self.check()?;
        let name = remote
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| FileError::InvalidName("远程文件名无法用 UTF-8 表示".into()))?
            .to_string();
        validate_name(&name)?;
        let target = child_path(local_dir, &name)?;
        match &self.kind {
            Kind::Local => {
                let mut source = fs::File::open(remote)
                    .await
                    .map_err(|error| local_error(error, remote))?;
                receive_stream(&mut source, &target, overwrite).await?;
                Ok(target)
            }
            Kind::Ssh(session) => {
                let sftp = connect_sftp(session).await?;
                let outcome =
                    sftp_download(&sftp.session, remote, local_dir, &name, overwrite).await;
                sftp.finish().await;
                outcome
            }
            Kind::Ftp(target) => {
                let ftp = Arc::clone(target);
                let remote = remote_string(remote)?;
                let local_dir = local_dir.to_path_buf();
                blocking_ftp(move || {
                    FtpConnection::connect(&ftp)?
                        .run(|ftp| ftp.download(&remote, &local_dir, overwrite))
                })
                .await
            }
            Kind::Unavailable(reason) => Err(FileError::Unavailable(reason.clone())),
        }
    }

    pub async fn read_text(&self, path: &Path) -> Result<String, FileError> {
        self.check()?;
        match &self.kind {
            Kind::Local => local_text(path).await.map(|(text, _)| text),
            Kind::Ssh(session) => {
                let path = remote_string(path)?;
                let sftp = connect_sftp(session).await?;
                let result = sftp_text(&sftp.session, &path).await.map(|(text, _)| text);
                sftp.finish().await;
                result
            }
            _ => Err(FileError::Unavailable("文本编辑支持本机文件和 SFTP".into())),
        }
    }

    pub async fn save_text(
        &self,
        path: &Path,
        original: Option<&str>,
        text: &str,
    ) -> Result<(), FileError> {
        self.check()?;
        if text.len() as u64 > TEXT_LIMIT {
            return Err(FileError::Transfer("文本文件超过 1 MiB".into()));
        }
        match &self.kind {
            Kind::Local => {
                let permissions = if let Some(original) = original {
                    let (current, mode) = local_text(path).await?;
                    check_edit_version(path, original, &current)?;
                    #[cfg(windows)]
                    if mode.readonly() {
                        return Err(FileError::Permission(path.display().to_string()));
                    }
                    Some(mode)
                } else {
                    None
                };
                let parent = path
                    .parent()
                    .ok_or_else(|| FileError::InvalidName("文件缺少父目录".into()))?;
                let name = path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .ok_or_else(|| FileError::InvalidName("文件名无法用 UTF-8 表示".into()))?;
                let (staged, mut file) = create_local_temp(parent, name).await?;
                let written = async {
                    file.write_all(text.as_bytes()).await?;
                    if let Some(permissions) = permissions {
                        file.set_permissions(permissions).await?;
                    }
                    file.sync_all().await
                }
                .await;
                drop(file);
                let result = match written {
                    Ok(()) => replace_local(&staged, path, original.is_some()).await,
                    Err(error) => Err(local_error(error, path)),
                };
                if result.is_err() {
                    let _ = fs::remove_file(staged).await;
                }
                result
            }
            Kind::Ssh(session) => {
                let path = remote_string(path)?;
                let sftp = connect_sftp(session).await?;
                let result = sftp_save_text(&sftp.session, &path, original, text).await;
                sftp.finish().await;
                result
            }
            _ => Err(FileError::Unavailable("文本编辑支持本机文件和 SFTP".into())),
        }
    }
}

/// Launch a local path with the desktop handler. The child is reaped on a helper thread
/// so a slow viewer never blocks the GTK main loop.
#[cfg(unix)]
pub fn open_local(path: &Path) -> Result<(), FileError> {
    let opener = if cfg!(target_os = "macos") {
        "/usr/bin/open"
    } else {
        "xdg-open"
    };
    let mut command = std::process::Command::new(opener);
    command
        .arg(path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    match command.spawn() {
        Ok(mut child) => std::thread::Builder::new()
            .name("misaki-open".into())
            .spawn(move || {
                let _ = child.wait();
            })
            .map(|_| ())
            .map_err(|error| FileError::Local(format!("无法启动打开进程: {error}"))),
        Err(error) => Err(FileError::Local(format!("无法打开文件: {error}"))),
    }
}

#[cfg(windows)]
pub fn open_local(path: &Path) -> Result<(), FileError> {
    use gtk::{gio, prelude::*};
    let uri = gio::File::for_path(path).uri();
    gio::AppInfo::launch_default_for_uri(&uri, None::<&gio::AppLaunchContext>)
        .map_err(|error| FileError::Local(format!("无法打开文件：{error}")))
}

/* ---------------------------------------------------------------------------------------
 * Local filesystem
 * ------------------------------------------------------------------------------------- */

async fn local_list(dir: &Path) -> Result<Vec<Entry>, FileError> {
    let mut reader = fs::read_dir(dir)
        .await
        .map_err(|error| local_error(error, dir))?;
    let mut entries = Vec::new();
    loop {
        let next = reader
            .next_entry()
            .await
            .map_err(|error| local_error(error, dir))?;
        let Some(item) = next else { break };
        let name = item.file_name().to_string_lossy().into_owned();
        if name == "." || name == ".." {
            continue;
        }
        let path = item.path();
        let metadata = match fs::symlink_metadata(&path).await {
            Ok(metadata) => metadata,
            Err(_) => continue,
        };
        let is_symlink = metadata.file_type().is_symlink();
        let mut is_dir = metadata.is_dir();
        if is_symlink {
            is_dir = fs::metadata(&path)
                .await
                .map(|target| target.is_dir())
                .unwrap_or(false);
        }
        entries.push(Entry {
            name,
            path,
            is_dir,
            is_symlink,
            size: if metadata.is_file() {
                metadata.len()
            } else {
                0
            },
            modified: metadata.modified().ok().and_then(system_seconds),
        });
    }
    Ok(entries)
}

async fn remove_local(path: &Path) -> Result<(), FileError> {
    let metadata = fs::symlink_metadata(path)
        .await
        .map_err(|error| local_error(error, path))?;
    #[cfg(windows)]
    if metadata.file_attributes()
        & windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT
        != 0
        && (metadata.is_dir()
            || std::os::windows::fs::FileTypeExt::is_symlink_dir(&metadata.file_type()))
    {
        return fs::remove_dir(path)
            .await
            .map_err(|error| local_error(error, path));
    }
    if metadata.is_dir() && !metadata.file_type().is_symlink() {
        fs::remove_dir_all(path)
            .await
            .map_err(|error| local_error(error, path))
    } else {
        fs::remove_file(path)
            .await
            .map_err(|error| local_error(error, path))
    }
}

/// Create a mode-0600 staging file next to its destination.
async fn create_local_temp(dir: &Path, name: &str) -> Result<(PathBuf, fs::File), FileError> {
    for _ in 0..8 {
        let candidate = unique_sibling(&dir.join(name), "part");
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        options.mode(0o600);
        match options.open(&candidate).await {
            Ok(file) => return Ok((candidate, file)),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(local_error(error, &candidate)),
        }
    }
    Err(FileError::Local("无法创建临时文件".into()))
}

/// Write a stream into `target` through a sibling temp file. The destination is only
/// replaced after the whole stream was written; on failure an existing target survives.
pub async fn receive_stream<R>(
    reader: &mut R,
    target: &Path,
    overwrite: bool,
) -> Result<(), FileError>
where
    R: AsyncRead + Unpin,
{
    match fs::symlink_metadata(target).await {
        Ok(metadata) => {
            if metadata.is_dir() {
                return Err(FileError::Conflict(format!(
                    "{} 是文件夹",
                    target.display()
                )));
            }
            if !overwrite {
                return Err(FileError::Conflict(target.display().to_string()));
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(local_error(error, target)),
    }
    let parent = target.parent().unwrap_or_else(|| Path::new("."));
    let name = target
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| FileError::InvalidName("目标文件名无效".into()))?;
    let (temp, mut output) = create_local_temp(parent, name).await?;
    let outcome = async {
        tokio::io::copy(reader, &mut output)
            .await
            .map_err(|error| FileError::Transfer(format!("写入临时文件失败: {error}")))?;
        output
            .flush()
            .await
            .map_err(|error| FileError::Transfer(format!("刷新临时文件失败: {error}")))?;
        Ok::<(), FileError>(())
    }
    .await;
    if let Err(error) = outcome {
        drop(output);
        let _ = fs::remove_file(&temp).await;
        return Err(error);
    }
    drop(output);
    if let Err(error) = replace_local(&temp, target, overwrite).await {
        let _ = fs::remove_file(&temp).await;
        return Err(error);
    }
    Ok(())
}

async fn replace_local(from: &Path, target: &Path, overwrite: bool) -> Result<(), FileError> {
    if overwrite {
        return fs::rename(from, target)
            .await
            .map_err(|error| local_error(error, target));
    }
    let from = from.to_path_buf();
    let target = target.to_path_buf();
    tokio::task::spawn_blocking(move || replace_local_sync(&from, &target, false))
        .await
        .map_err(|error| FileError::Local(error.to_string()))?
}

async fn read_editor_text(reader: impl AsyncRead + Unpin) -> Result<String, FileError> {
    let mut data = Vec::new();
    reader
        .take(TEXT_LIMIT + 1)
        .read_to_end(&mut data)
        .await
        .map_err(|error| FileError::Transfer(format!("无法读取文件：{error}")))?;
    if data.len() as u64 > TEXT_LIMIT {
        return Err(FileError::Transfer("文本文件超过 1 MiB".into()));
    }
    let text =
        String::from_utf8(data).map_err(|_| FileError::Transfer("仅支持 UTF-8 文本".into()))?;
    if text.contains('\0') {
        return Err(FileError::Transfer("文件包含二进制数据".into()));
    }
    Ok(text)
}

async fn local_text(path: &Path) -> Result<(String, std::fs::Permissions), FileError> {
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    #[cfg(windows)]
    options.custom_flags(windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT);
    let file = options
        .open(path)
        .await
        .map_err(|error| local_error(error, path))?;
    let meta = file
        .metadata()
        .await
        .map_err(|error| local_error(error, path))?;
    #[cfg(windows)]
    if meta.file_attributes()
        & windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT
        != 0
    {
        return Err(FileError::Transfer("不能编辑指向其他位置的文件".into()));
    }
    if !meta.is_file() {
        return Err(FileError::Transfer("只能编辑普通文件".into()));
    }
    #[cfg(unix)]
    let permissions = std::fs::Permissions::from_mode(meta.permissions().mode() & 0o777);
    #[cfg(windows)]
    let permissions = meta.permissions();
    Ok((read_editor_text(file).await?, permissions))
}

fn check_edit_version(path: &Path, original: &str, current: &str) -> Result<(), FileError> {
    if original != current {
        return Err(FileError::Transfer(format!(
            "{} 在编辑期间已被修改，请重新打开",
            path.display()
        )));
    }
    Ok(())
}

/* ---------------------------------------------------------------------------------------
 * SFTP
 * ------------------------------------------------------------------------------------- */

/// Time an SFTP handshake through an existing authenticated SSH master.
/// Call from a worker thread; it never launches a remote shell.
pub fn probe_sftp_latency(session: &Arc<SshSession>) -> anyhow::Result<Duration> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime.block_on(async {
        let start = std::time::Instant::now();
        let connection = connect_sftp_with_timeout(session, Duration::from_secs(3)).await?;
        let elapsed = start.elapsed();
        connection.finish().await;
        Ok(elapsed)
    })
}

struct SftpConnection {
    session: russh_sftp::client::SftpSession,
    #[cfg(unix)]
    child: Child,
}

impl SftpConnection {
    async fn finish(self) {
        let Self {
            session,
            #[cfg(unix)]
            mut child,
        } = self;
        let _ = tokio::time::timeout(SFTP_CLOSE_TIMEOUT, session.close()).await;
        drop(session);
        #[cfg(unix)]
        match tokio::time::timeout(SFTP_EXIT_TIMEOUT, child.wait()).await {
            Ok(_) => {}
            Err(_) => {
                let _ = child.kill().await;
                let _ = child.wait().await;
            }
        }
    }
}

#[cfg(unix)]
async fn stop_child(child: &mut Child) {
    let _ = child.kill().await;
    let _ = child.wait().await;
}

#[cfg(unix)]
fn stderr_text(buffer: &Arc<Mutex<Vec<u8>>>) -> String {
    let guard = buffer
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let text = String::from_utf8_lossy(&guard);
    let text = text.trim();
    if text.is_empty() {
        String::new()
    } else {
        format!("\nSSH: {text}")
    }
}

async fn connect_sftp(session: &Arc<SshSession>) -> Result<SftpConnection, FileError> {
    connect_sftp_with_timeout(session, SFTP_HANDSHAKE_TIMEOUT).await
}

#[cfg(unix)]
async fn connect_sftp_with_timeout(
    session: &Arc<SshSession>,
    handshake_timeout: Duration,
) -> Result<SftpConnection, FileError> {
    if !session.is_ready() {
        return Err(FileError::Unavailable(
            "SSH 会话尚未就绪，无法浏览远程文件".to_string(),
        ));
    }
    let mut command: Command = session.sftp_command().into();
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let mut child = command
        .spawn()
        .map_err(|error| FileError::Unavailable(format!("无法启动 SFTP 子系统: {error}")))?;
    let (Some(stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
        stop_child(&mut child).await;
        return Err(FileError::Unavailable(
            "SFTP 子进程缺少标准输入或输出".to_string(),
        ));
    };
    let stderr = Arc::new(Mutex::new(Vec::new()));
    if let Some(mut pipe) = child.stderr.take() {
        let buffer = Arc::clone(&stderr);
        tokio::spawn(async move {
            let mut chunk = [0u8; 1024];
            loop {
                match pipe.read(&mut chunk).await {
                    Ok(0) | Err(_) => break,
                    Ok(read) => {
                        let mut guard = buffer
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner());
                        if guard.len() < STDERR_LIMIT {
                            let room = STDERR_LIMIT - guard.len();
                            guard.extend_from_slice(&chunk[..read.min(room)]);
                        }
                    }
                }
            }
        });
    }
    let stream = tokio::io::join(stdout, stdin);
    match tokio::time::timeout(
        handshake_timeout,
        russh_sftp::client::SftpSession::new(stream),
    )
    .await
    {
        Ok(Ok(session)) => Ok(SftpConnection { session, child }),
        Ok(Err(error)) => {
            let hint = stderr_text(&stderr);
            stop_child(&mut child).await;
            Err(FileError::Unavailable(format!(
                "SFTP 握手失败: {error}{hint}"
            )))
        }
        Err(_) => {
            stop_child(&mut child).await;
            Err(FileError::Unavailable(
                "SFTP 握手超时，服务器没有响应".to_string(),
            ))
        }
    }
}

#[cfg(windows)]
async fn connect_sftp_with_timeout(
    session: &Arc<SshSession>,
    handshake_timeout: Duration,
) -> Result<SftpConnection, FileError> {
    let connection = tokio::time::timeout(handshake_timeout, async {
        let stream = session.sftp_stream().await?;
        let session = russh_sftp::client::SftpSession::new(stream).await?;
        Ok::<_, anyhow::Error>(SftpConnection { session })
    })
    .await;
    match connection {
        Ok(Ok(connection)) => Ok(connection),
        Ok(Err(error)) => Err(FileError::Unavailable(format!("SFTP 握手失败：{error:#}"))),
        Err(_) => Err(FileError::Unavailable(
            "SFTP 握手超时，服务器没有响应".into(),
        )),
    }
}

fn sftp_error(error: russh_sftp::client::error::Error, path: &str) -> FileError {
    use russh_sftp::client::error::Error as SftpError;
    use russh_sftp::protocol::StatusCode;
    match error {
        SftpError::Status(status) => match status.status_code {
            StatusCode::NoSuchFile => FileError::NotFound(path.to_string()),
            StatusCode::PermissionDenied => FileError::Permission(path.to_string()),
            StatusCode::NoConnection | StatusCode::ConnectionLost => {
                FileError::Unavailable("SFTP 连接已断开".to_string())
            }
            _ if status.error_message.is_empty() => {
                FileError::Protocol(format!("{path}: {}", status.status_code))
            }
            _ => FileError::Protocol(format!("{path}: {}", status.error_message)),
        },
        SftpError::Timeout => FileError::Unavailable("SFTP 服务器响应超时".to_string()),
        SftpError::IO(message) => FileError::Unavailable(format!("SFTP 连接错误: {message}")),
        other => FileError::Protocol(format!("{path}: {other}")),
    }
}

async fn sftp_list(
    session: &russh_sftp::client::SftpSession,
    dir: &Path,
) -> Result<Vec<Entry>, FileError> {
    let dir = remote_string(dir)?;
    let reader = session
        .read_dir(&dir)
        .await
        .map_err(|error| sftp_error(error, &dir))?;
    let mut entries = Vec::new();
    for item in reader {
        let name = item.file_name();
        if name == "." || name == ".." {
            continue;
        }
        let Ok(path) = posix_join(&dir, &name) else {
            continue;
        };
        let metadata = item.metadata();
        let is_symlink = metadata.is_symlink();
        let mut is_dir = metadata.is_dir();
        if is_symlink {
            is_dir = session
                .metadata(&path)
                .await
                .map(|target| target.is_dir())
                .unwrap_or(false);
        }
        entries.push(Entry {
            name,
            path: PathBuf::from(path),
            is_dir,
            is_symlink,
            size: if is_dir {
                0
            } else {
                metadata.size.unwrap_or(0)
            },
            modified: metadata.mtime.map(u64::from),
        });
    }
    Ok(entries)
}

async fn sftp_mkdir(
    session: &russh_sftp::client::SftpSession,
    dir: &Path,
    name: &str,
) -> Result<(), FileError> {
    let dir = remote_string(dir)?;
    let target = posix_join(&dir, name)?;
    if session
        .try_exists(&target)
        .await
        .map_err(|error| sftp_error(error, &target))?
    {
        return Err(FileError::Conflict(target));
    }
    session
        .create_dir(&target)
        .await
        .map_err(|error| sftp_error(error, &target))
}

async fn sftp_rename(
    session: &russh_sftp::client::SftpSession,
    dir: &Path,
    from: &Path,
    new_name: &str,
    overwrite: bool,
) -> Result<(), FileError> {
    let dir = remote_string(dir)?;
    let from = remote_string(from)?;
    let target = posix_join(&dir, new_name)?;
    if session
        .try_exists(&target)
        .await
        .map_err(|error| sftp_error(error, &target))?
    {
        let metadata = session
            .metadata(&target)
            .await
            .map_err(|error| sftp_error(error, &target))?;
        if metadata.is_dir() {
            return Err(FileError::Conflict(format!("{target} 是文件夹")));
        }
        if !overwrite {
            return Err(FileError::Conflict(target));
        }
    }
    match session.rename(&from, &target).await {
        Ok(()) => Ok(()),
        Err(error) => {
            if !overwrite
                || !session
                    .try_exists(&target)
                    .await
                    .map_err(|inner| sftp_error(inner, &target))?
            {
                return Err(sftp_error(error, &target));
            }
            let backup = unique_remote_sibling(&target, "bak");
            session
                .rename(&target, &backup)
                .await
                .map_err(|inner| sftp_error(inner, &target))?;
            match session.rename(&from, &target).await {
                Ok(()) => {
                    let _ = session.remove_file(&backup).await;
                    Ok(())
                }
                Err(inner) => {
                    let _ = session.rename(&backup, &target).await;
                    Err(sftp_error(inner, &target))
                }
            }
        }
    }
}

async fn sftp_exists(
    session: &russh_sftp::client::SftpSession,
    path: &Path,
) -> Result<bool, FileError> {
    let path = remote_string(path)?;
    session
        .try_exists(&path)
        .await
        .map_err(|error| sftp_error(error, &path))
}

async fn sftp_remove(
    session: &russh_sftp::client::SftpSession,
    path: &Path,
) -> Result<(), FileError> {
    let root = remote_string(path)?;
    let mut stack = vec![(root, false)];
    while let Some((path, expanded)) = stack.pop() {
        if expanded {
            session
                .remove_dir(&path)
                .await
                .map_err(|error| sftp_error(error, &path))?;
            continue;
        }
        let metadata = session
            .symlink_metadata(&path)
            .await
            .map_err(|error| sftp_error(error, &path))?;
        if metadata.is_dir() && !metadata.is_symlink() {
            stack.push((path.clone(), true));
            let reader = session
                .read_dir(&path)
                .await
                .map_err(|error| sftp_error(error, &path))?;
            for item in reader {
                let name = item.file_name();
                if name == "." || name == ".." {
                    continue;
                }
                let Ok(child) = posix_join(&path, &name) else {
                    continue;
                };
                let meta = item.metadata();
                if meta.is_dir() && !meta.is_symlink() {
                    stack.push((child, false));
                } else {
                    session
                        .remove_file(&child)
                        .await
                        .map_err(|error| sftp_error(error, &child))?;
                }
            }
        } else {
            session
                .remove_file(&path)
                .await
                .map_err(|error| sftp_error(error, &path))?;
        }
    }
    Ok(())
}

async fn sftp_upload(
    session: &russh_sftp::client::SftpSession,
    local: &Path,
    remote_dir: &Path,
    name: &str,
    overwrite: bool,
) -> Result<(), FileError> {
    let metadata = fs::symlink_metadata(local)
        .await
        .map_err(|error| local_error(error, local))?;
    let dir = remote_string(remote_dir)?;
    let target = posix_join(&dir, name)?;
    if metadata.is_dir() {
        return sftp_upload_tree(session, local, &target).await;
    }
    if !metadata.is_file() {
        return Err(FileError::Transfer(format!(
            "只传输普通文件或目录：{}",
            local.display()
        )));
    }
    if session
        .try_exists(&target)
        .await
        .map_err(|error| sftp_error(error, &target))?
    {
        let metadata = session
            .metadata(&target)
            .await
            .map_err(|error| sftp_error(error, &target))?;
        if metadata.is_dir() {
            return Err(FileError::Conflict(format!("{target} 是文件夹")));
        }
        if !overwrite {
            return Err(FileError::Conflict(target));
        }
    }
    let temp = unique_remote_sibling(&target, "part");
    let mut source = fs::File::open(local)
        .await
        .map_err(|error| local_error(error, local))?;
    use russh_sftp::protocol::OpenFlags;
    let mut output = session
        .open_with_flags(
            &temp,
            OpenFlags::CREATE | OpenFlags::EXCLUDE | OpenFlags::WRITE,
        )
        .await
        .map_err(|error| sftp_error(error, &temp))?;
    if let Err(error) = tokio::io::copy(&mut source, &mut output).await {
        drop(output);
        let _ = session.remove_file(&temp).await;
        return Err(FileError::Transfer(format!("上传 {name} 失败: {error}")));
    }
    if let Err(error) = output.close().await {
        let _ = session.remove_file(&temp).await;
        return Err(FileError::Transfer(format!("关闭远程文件失败: {error}")));
    }
    if let Err(error) = sftp_replace(session, &temp, &target, overwrite).await {
        let _ = session.remove_file(&temp).await;
        return Err(error);
    }
    Ok(())
}

async fn sftp_upload_tree(
    session: &russh_sftp::client::SftpSession,
    local: &Path,
    target: &str,
) -> Result<(), FileError> {
    if sftp_exists(session, Path::new(target)).await? {
        return Err(FileError::Conflict(target.into()));
    }
    let temp = unique_remote_sibling(target, "tree");
    session
        .create_dir(&temp)
        .await
        .map_err(|error| sftp_error(error, &temp))?;
    let result = async {
        let mut pending = vec![(local.to_path_buf(), temp.clone(), 0)];
        while let Some((source, destination, depth)) = pending.pop() {
            if depth == 64 {
                return Err(FileError::Transfer("目录超过 64 层".into()));
            }
            let mut reader = fs::read_dir(&source)
                .await
                .map_err(|error| local_error(error, &source))?;
            while let Some(child) = reader
                .next_entry()
                .await
                .map_err(|error| local_error(error, &source))?
            {
                let name = child.file_name();
                let name = name
                    .to_str()
                    .ok_or_else(|| FileError::InvalidName("文件名称不是 UTF-8".into()))?;
                let kind = child
                    .file_type()
                    .await
                    .map_err(|error| local_error(error, &child.path()))?;
                if kind.is_dir() {
                    let directory = posix_join(&destination, name)?;
                    session
                        .create_dir(&directory)
                        .await
                        .map_err(|error| sftp_error(error, &directory))?;
                    pending.push((child.path(), directory, depth + 1));
                } else if kind.is_file() {
                    Box::pin(sftp_upload(
                        session,
                        &child.path(),
                        Path::new(&destination),
                        name,
                        false,
                    ))
                    .await?;
                } else {
                    return Err(FileError::Transfer(format!(
                        "目录中含链接或特殊文件：{}",
                        child.path().display()
                    )));
                }
            }
        }
        session
            .rename(&temp, target)
            .await
            .map_err(|error| sftp_error(error, target))
    }
    .await;
    if result.is_err() {
        let _ = sftp_remove(session, Path::new(&temp)).await;
    }
    result
}

async fn sftp_replace(
    session: &russh_sftp::client::SftpSession,
    temp: &str,
    target: &str,
    overwrite: bool,
) -> Result<(), FileError> {
    match session.rename(temp, target).await {
        Ok(()) => Ok(()),
        Err(error) => {
            if !overwrite {
                return Err(sftp_error(error, target));
            }
            let metadata = match session.symlink_metadata(target).await {
                Ok(metadata) => metadata,
                Err(_) => return Err(sftp_error(error, target)),
            };
            if metadata.is_dir() {
                return Err(FileError::Conflict(format!("{target} 是文件夹")));
            }
            let backup = unique_remote_sibling(target, "bak");
            session
                .rename(target, &backup)
                .await
                .map_err(|inner| sftp_error(inner, target))?;
            match session.rename(temp, target).await {
                Ok(()) => {
                    // The new file is already in place; failing to drop the backup is not fatal.
                    let _ = session.remove_file(&backup).await;
                    Ok(())
                }
                Err(inner) => {
                    let _ = session.rename(&backup, target).await;
                    Err(sftp_error(inner, target))
                }
            }
        }
    }
}

async fn sftp_text(
    session: &russh_sftp::client::SftpSession,
    path: &str,
) -> Result<(String, u32), FileError> {
    let metadata = session
        .symlink_metadata(path)
        .await
        .map_err(|error| sftp_error(error, path))?;
    if metadata.is_symlink() || !metadata.is_regular() {
        return Err(FileError::Transfer("只能编辑普通文件".into()));
    }
    let file = session
        .open(path)
        .await
        .map_err(|error| sftp_error(error, path))?;
    Ok((
        read_editor_text(file).await?,
        metadata.permissions.unwrap_or(0o600) & 0o777,
    ))
}

async fn sftp_save_text(
    session: &russh_sftp::client::SftpSession,
    path: &str,
    original: Option<&str>,
    text: &str,
) -> Result<(), FileError> {
    use russh_sftp::protocol::{FileAttributes, OpenFlags};
    let mode = if let Some(original) = original {
        let (current, mode) = sftp_text(session, path).await?;
        check_edit_version(Path::new(path), original, &current)?;
        mode
    } else {
        0o600
    };
    let staged = unique_remote_sibling(path, "part");
    let mut file = session
        .open_with_flags_and_attributes(
            &staged,
            OpenFlags::WRITE | OpenFlags::CREATE | OpenFlags::EXCLUDE,
            FileAttributes {
                permissions: Some(mode),
                ..FileAttributes::default()
            },
        )
        .await
        .map_err(|error| sftp_error(error, &staged))?;
    let result = async {
        file.write_all(text.as_bytes())
            .await
            .map_err(|error| FileError::Transfer(error.to_string()))?;
        file.close()
            .await
            .map_err(|error| FileError::Transfer(error.to_string()))?;
        sftp_replace(session, &staged, path, original.is_some()).await
    }
    .await;
    if result.is_err() {
        let _ = session.remove_file(&staged).await;
    }
    result
}

async fn sftp_download(
    session: &russh_sftp::client::SftpSession,
    remote: &Path,
    local_dir: &Path,
    name: &str,
    overwrite: bool,
) -> Result<PathBuf, FileError> {
    let source = remote_string(remote)?;
    let metadata = session
        .symlink_metadata(&source)
        .await
        .map_err(|error| sftp_error(error, &source))?;
    let target = child_path(local_dir, name)?;
    if metadata.is_dir() && !metadata.is_symlink() {
        if local_exists(&target).await? {
            return Err(FileError::Conflict(target.display().to_string()));
        }
        let stage = tempfile::Builder::new()
            .prefix(".misaki-transfer-")
            .tempdir_in(local_dir)
            .map_err(|error| local_error(error, local_dir))?;
        let tree = stage.path().join("contents");
        fs::create_dir(&tree)
            .await
            .map_err(|error| local_error(error, &tree))?;
        let mut pending = vec![(source, tree.clone(), 0)];
        while let Some((source, destination, depth)) = pending.pop() {
            if depth == 64 {
                return Err(FileError::Transfer("目录超过 64 层".into()));
            }
            let children = session
                .read_dir(&source)
                .await
                .map_err(|error| sftp_error(error, &source))?;
            for child in children {
                let name = child.file_name();
                if name == "." || name == ".." {
                    continue;
                }
                let path = posix_join(&source, &name)?;
                let target = child_path(&destination, &name)?;
                let attrs = child.metadata();
                if attrs.is_dir() && !attrs.is_symlink() {
                    fs::create_dir(&target)
                        .await
                        .map_err(|error| local_error(error, &target))?;
                    pending.push((path, target, depth + 1));
                } else if attrs.is_regular() && !attrs.is_symlink() {
                    sftp_receive(session, &path, &target, false).await?;
                } else {
                    return Err(FileError::Transfer(format!(
                        "目录中含链接或特殊文件：{path}"
                    )));
                }
            }
        }
        replace_local(&tree, &target, false).await?;
    } else if metadata.is_regular() && !metadata.is_symlink() {
        sftp_receive(session, &source, &target, overwrite).await?;
    } else {
        return Err(FileError::Transfer(format!(
            "只传输普通文件或目录：{source}"
        )));
    }
    Ok(target)
}

async fn sftp_receive(
    session: &russh_sftp::client::SftpSession,
    source: &str,
    target: &Path,
    overwrite: bool,
) -> Result<(), FileError> {
    let mut input = session
        .open(source)
        .await
        .map_err(|error| sftp_error(error, source))?;
    receive_stream(&mut input, target, overwrite).await
}

/* ---------------------------------------------------------------------------------------
 * FTP / FTPS
 * ------------------------------------------------------------------------------------- */

async fn blocking_ftp<T, F>(work: F) -> Result<T, FileError>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T, FileError> + Send + 'static,
{
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|error| FileError::Transfer(format!("FTP 任务失败: {error}")))?
}

fn ftp_error(context: &str, error: FtpError) -> FileError {
    match error {
        FtpError::ConnectionError(inner) => FileError::Unavailable(format!("{context}: {inner}")),
        FtpError::SecureError(message) => {
            FileError::Unavailable(format!("{context}（TLS）: {message}"))
        }
        other => FileError::Protocol(format!("{context}: {other}")),
    }
}

fn resolve_host(host: &str, port: u16) -> Result<std::net::SocketAddr, FileError> {
    use std::net::ToSocketAddrs;
    let mut addresses = (host, port)
        .to_socket_addrs()
        .map_err(|error| FileError::Unavailable(format!("无法解析 {host}: {error}")))?;
    addresses
        .next()
        .ok_or_else(|| FileError::Unavailable(format!("无法解析 {host}: 没有可用地址")))
}

fn validate_ftp_arg(text: &str) -> Result<(), FileError> {
    if text.contains(['\r', '\n', '\0']) {
        return Err(FileError::InvalidName("FTP 参数不能包含换行或 NUL".into()));
    }
    Ok(())
}

fn ftp_connect_socket(address: std::net::SocketAddr) -> Result<std::net::TcpStream, FtpError> {
    let stream = std::net::TcpStream::connect_timeout(&address, CONNECT_TIMEOUT)
        .map_err(FtpError::ConnectionError)?;
    stream
        .set_read_timeout(Some(CONNECT_TIMEOUT))
        .map_err(FtpError::ConnectionError)?;
    stream
        .set_write_timeout(Some(CONNECT_TIMEOUT))
        .map_err(FtpError::ConnectionError)?;
    Ok(stream)
}

enum FtpConnection {
    Plain(FtpStream),
    Secure(NativeTlsFtpStream),
}

impl FtpConnection {
    fn connect(target: &FtpTarget) -> Result<Self, FileError> {
        let bookmark = &target.bookmark;
        let host = bookmark.host.trim();
        if host.is_empty() {
            return Err(FileError::Unavailable("FTP 主机名称为空".to_string()));
        }
        let port = bookmark.effective_port();
        let user = if bookmark.username.is_empty() {
            "anonymous"
        } else {
            bookmark.username.as_str()
        };
        let password = bookmark.password.as_str();
        validate_ftp_arg(user)?;
        validate_ftp_arg(password)?;

        type Passive = Box<
            dyn Fn(std::net::SocketAddr) -> Result<std::net::TcpStream, FtpError> + Send + Sync,
        >;
        // Both directions of an FTP session must use the proxy.  A direct
        // control connection with proxied data (or vice versa) would leak the
        // remote address, so each branch either proxies both or neither.
        let (control, passive): (std::net::TcpStream, Passive) =
            if let Some(session_proxy) = &target.proxy {
                let control = proxy::tunneled_tcp(session_proxy, host, port).map_err(|error| {
                    FileError::Unavailable(format!("无法通过代理连接 FTP 服务：{error}"))
                })?;
                let session_proxy = session_proxy.clone();
                let data_host = host.to_owned();
                let passive = move |data: std::net::SocketAddr| {
                    // Keep the bookmark name so DNS resolution stays at the
                    // proxy; the server's advertised port is authoritative.
                    proxy::tunneled_tcp(&session_proxy, &data_host, data.port()).map_err(|error| {
                        FtpError::ConnectionError(io::Error::other(format!(
                            "无法通过代理建立 FTP 数据连接：{error}"
                        )))
                    })
                };
                (control, Box::new(passive))
            } else {
                let address = resolve_host(host, port)?;
                let control = ftp_connect_socket(address)
                    .map_err(|error| ftp_error(&format!("无法连接 {host}:{port}"), error))?;
                let passive = move |mut data: std::net::SocketAddr| {
                    data.set_ip(address.ip());
                    ftp_connect_socket(data)
                };
                (control, Box::new(passive))
            };

        let secure = bookmark.secure || bookmark.protocol() == "ftps";
        if secure {
            let mut ftp = NativeTlsFtpStream::connect_with_stream(control)
                .map_err(|error| ftp_error("FTP 握手失败", error))?
                .passive_stream_builder(passive);
            let connector = suppaftp::native_tls::TlsConnector::new()
                .map_err(|error| FileError::Unavailable(format!("TLS 初始化失败: {error}")))?;
            ftp = ftp
                .into_secure(NativeTlsConnector::from(connector), host)
                .map_err(|error| ftp_error("FTPS 握手失败", error))?;
            ftp.login(user, password)
                .map_err(|error| ftp_error("FTP 登录失败", error))?;
            ftp.transfer_type(FtpFileType::Binary)
                .map_err(|error| ftp_error("切换二进制传输失败", error))?;
            Ok(Self::Secure(ftp))
        } else {
            let mut ftp = FtpStream::connect_with_stream(control)
                .map_err(|error| ftp_error("FTP 握手失败", error))?
                .passive_stream_builder(passive);
            ftp.login(user, password)
                .map_err(|error| ftp_error("FTP 登录失败", error))?;
            ftp.transfer_type(FtpFileType::Binary)
                .map_err(|error| ftp_error("切换二进制传输失败", error))?;
            Ok(Self::Plain(ftp))
        }
    }

    fn run<T>(
        mut self,
        work: impl FnOnce(&mut Self) -> Result<T, FileError>,
    ) -> Result<T, FileError> {
        let outcome = work(&mut self);
        match &mut self {
            Self::Plain(ftp) => {
                let _ = ftp.quit();
            }
            Self::Secure(ftp) => {
                let _ = ftp.quit();
            }
        }
        outcome
    }

    fn list(&mut self, dir: &str) -> Result<(PathBuf, Vec<Entry>), FileError> {
        validate_ftp_arg(dir)?;
        fn resolved<T: TlsStream>(
            ftp: &mut ImplFtpStream<T>,
            dir: &str,
        ) -> Result<(PathBuf, Vec<Entry>), FileError> {
            ftp.cwd(dir)
                .map_err(|error| ftp_error("打开目录失败", error))?;
            let path = ftp
                .pwd()
                .map_err(|error| ftp_error("读取路径失败", error))?;
            validate_ftp_arg(&path)?;
            let entries = ftp_list_on(ftp, &path)?;
            Ok((PathBuf::from(path), entries))
        }
        match self {
            Self::Plain(ftp) => resolved(ftp, dir),
            Self::Secure(ftp) => resolved(ftp, dir),
        }
    }

    fn mkdir(&mut self, target: &str) -> Result<(), FileError> {
        validate_ftp_arg(target)?;
        match self {
            Self::Plain(ftp) => ftp_mkdir_on(ftp, target),
            Self::Secure(ftp) => ftp_mkdir_on(ftp, target),
        }
    }

    fn rename(&mut self, from: &str, target: &str, overwrite: bool) -> Result<(), FileError> {
        validate_ftp_arg(from)?;
        validate_ftp_arg(target)?;
        match self {
            Self::Plain(ftp) => ftp_rename_on(ftp, from, target, overwrite),
            Self::Secure(ftp) => ftp_rename_on(ftp, from, target, overwrite),
        }
    }

    fn remove(&mut self, target: &str, is_dir: bool) -> Result<(), FileError> {
        validate_ftp_arg(target)?;
        match self {
            Self::Plain(ftp) => ftp_remove_on(ftp, target, is_dir),
            Self::Secure(ftp) => ftp_remove_on(ftp, target, is_dir),
        }
    }

    fn exists(&mut self, target: &str) -> Result<bool, FileError> {
        validate_ftp_arg(target)?;
        Ok(match self {
            Self::Plain(ftp) => ftp_exists_on(ftp, target),
            Self::Secure(ftp) => ftp_exists_on(ftp, target),
        })
    }

    fn upload(&mut self, local: &Path, dir: &str, overwrite: bool) -> Result<(), FileError> {
        validate_ftp_arg(dir)?;
        match self {
            Self::Plain(ftp) => ftp_upload_on(ftp, local, dir, overwrite),
            Self::Secure(ftp) => ftp_upload_on(ftp, local, dir, overwrite),
        }
    }

    fn download(
        &mut self,
        remote: &str,
        local_dir: &Path,
        overwrite: bool,
    ) -> Result<PathBuf, FileError> {
        validate_ftp_arg(remote)?;
        match self {
            Self::Plain(ftp) => ftp_download_on(ftp, remote, local_dir, overwrite),
            Self::Secure(ftp) => ftp_download_on(ftp, remote, local_dir, overwrite),
        }
    }
}

fn ftp_entries_from_lines<I>(dir: &str, lines: I, mlsd: bool) -> Vec<Entry>
where
    I: Iterator<Item = String>,
{
    let mut entries = Vec::new();
    for line in lines {
        let parsed = if mlsd {
            ListParser::parse_mlsd(&line)
        } else {
            ListParser::parse_posix(&line).or_else(|_| ListParser::parse_dos(&line))
        };
        let Ok(file) = parsed else { continue };
        let name = file.name().to_string();
        if name == "." || name == ".." || validate_ftp_arg(&name).is_err() {
            continue;
        }
        let Ok(path) = posix_join(dir, &name) else {
            continue;
        };
        entries.push(Entry {
            name,
            path: PathBuf::from(path),
            is_dir: file.is_directory(),
            is_symlink: file.is_symlink(),
            size: if file.is_directory() {
                0
            } else {
                file.size() as u64
            },
            modified: system_seconds(file.modified()),
        });
    }
    entries
}

fn ftp_list_on<T: TlsStream>(
    ftp: &mut ImplFtpStream<T>,
    dir: &str,
) -> Result<Vec<Entry>, FileError> {
    if let Ok(lines) = ftp.mlsd(Some(dir)) {
        return Ok(ftp_entries_from_lines(dir, lines.into_iter(), true));
    }
    let lines = ftp
        .list(Some(dir))
        .map_err(|error| ftp_error(&format!("读取目录 {dir}"), error))?;
    Ok(ftp_entries_from_lines(dir, lines.into_iter(), false))
}

fn ftp_exists_on<T: TlsStream>(ftp: &mut ImplFtpStream<T>, path: &str) -> bool {
    if ftp.mlst(Some(path)).is_ok() {
        return true;
    }
    ftp.size(path).is_ok()
}

fn ftp_is_dir_on<T: TlsStream>(ftp: &mut ImplFtpStream<T>, path: &str) -> bool {
    ftp.mlst(Some(path))
        .ok()
        .and_then(|line| ListParser::parse_mlst(&line).ok())
        .map(|file| file.is_directory())
        .unwrap_or(false)
}

fn ftp_mkdir_on<T: TlsStream>(ftp: &mut ImplFtpStream<T>, target: &str) -> Result<(), FileError> {
    if ftp_exists_on(ftp, target) {
        return Err(FileError::Conflict(target.to_string()));
    }
    ftp.mkdir(target)
        .map_err(|error| ftp_error(&format!("创建目录 {target}"), error))
}

fn ftp_rename_on<T: TlsStream>(
    ftp: &mut ImplFtpStream<T>,
    from: &str,
    target: &str,
    overwrite: bool,
) -> Result<(), FileError> {
    if !overwrite && ftp_exists_on(ftp, target) {
        return Err(FileError::Conflict(target.to_string()));
    }
    if ftp_is_dir_on(ftp, target) {
        return Err(FileError::Conflict(format!("{target} 是文件夹")));
    }
    match ftp.rename(from, target) {
        Ok(()) => Ok(()),
        Err(error) => {
            if !overwrite || !ftp_exists_on(ftp, target) {
                return Err(ftp_error(&format!("重命名 {from}"), error));
            }
            let backup = unique_remote_sibling(target, "bak");
            if ftp.rename(target, backup.as_str()).is_err() {
                return Err(ftp_error(&format!("重命名 {from}"), error));
            }
            match ftp.rename(from, target) {
                Ok(()) => {
                    let _ = ftp.rm(&backup).or_else(|_| ftp.rmdir(&backup));
                    Ok(())
                }
                Err(inner) => {
                    let _ = ftp.rename(backup.as_str(), target);
                    Err(ftp_error(&format!("重命名 {from}"), inner))
                }
            }
        }
    }
}

fn ftp_remove_on<T: TlsStream>(
    ftp: &mut ImplFtpStream<T>,
    target: &str,
    is_dir: bool,
) -> Result<(), FileError> {
    if !is_dir {
        return ftp
            .rm(target)
            .map_err(|error| ftp_error(&format!("删除 {target}"), error));
    }
    let mut stack = vec![(target.to_string(), false)];
    while let Some((path, expanded)) = stack.pop() {
        if expanded {
            ftp.rmdir(&path)
                .map_err(|error| ftp_error(&format!("删除目录 {path}"), error))?;
            continue;
        }
        stack.push((path.clone(), true));
        let children = ftp_list_on(ftp, &path)?;
        for child in children {
            let child_path = remote_string(&child.path)?;
            if child_path == path {
                continue;
            }
            if child.is_dir && !child.is_symlink {
                stack.push((child_path, false));
            } else {
                ftp.rm(&child_path)
                    .map_err(|error| ftp_error(&format!("删除 {child_path}"), error))?;
            }
        }
    }
    Ok(())
}

fn ftp_upload_on<T: TlsStream>(
    ftp: &mut ImplFtpStream<T>,
    local: &Path,
    dir: &str,
    overwrite: bool,
) -> Result<(), FileError> {
    let name = local
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| FileError::InvalidName("本机文件名无法用 UTF-8 表示".into()))?;
    validate_name(name)?;
    validate_ftp_arg(name)?;
    if !std::fs::symlink_metadata(local)
        .map_err(|error| local_error(error, local))?
        .is_file()
    {
        return Err(FileError::Transfer("FTP 传输仅支持普通文件".into()));
    }
    let target = posix_join(dir, name)?;
    let exists = ftp_exists_on(ftp, &target);
    if exists {
        if ftp_is_dir_on(ftp, &target) {
            return Err(FileError::Conflict(format!("{target} 是文件夹")));
        }
        if !overwrite {
            return Err(FileError::Conflict(target));
        }
    }
    let temp = unique_remote_sibling(&target, "part");
    let mut source = std::fs::File::open(local).map_err(|error| local_error(error, local))?;
    if let Err(error) = ftp.put_file(&temp, &mut source) {
        let _ = ftp.rm(&temp);
        return Err(ftp_error(&format!("上传 {name}"), error));
    }
    let outcome = ftp_rename_on(ftp, &temp, &target, overwrite);
    if outcome.is_err() {
        let _ = ftp.rm(&temp);
    }
    outcome
}

fn create_local_temp_sync(dir: &Path, name: &str) -> Result<(PathBuf, std::fs::File), FileError> {
    #[cfg(unix)]
    use std::os::unix::fs::OpenOptionsExt;
    for _ in 0..8 {
        let candidate = unique_sibling(&dir.join(name), "part");
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        options.mode(0o600);
        match options.open(&candidate) {
            Ok(file) => return Ok((candidate, file)),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(local_error(error, &candidate)),
        }
    }
    Err(FileError::Local("无法创建临时文件".into()))
}

fn replace_local_sync(from: &Path, target: &Path, overwrite: bool) -> Result<(), FileError> {
    if overwrite {
        return std::fs::rename(from, target).map_err(|error| local_error(error, target));
    }
    // Publish without replacing a destination created after the user confirmed.
    let Err(error) = rename_exclusive(from, target) else {
        return Ok(());
    };
    if error.kind() == io::ErrorKind::AlreadyExists {
        Err(FileError::Conflict(target.display().to_string()))
    } else {
        Err(local_error(error, target))
    }
}

#[cfg(unix)]
fn rename_exclusive(from: &Path, target: &Path) -> io::Result<()> {
    let input = CString::new(from.as_os_str().as_bytes())?;
    let output = CString::new(target.as_os_str().as_bytes())?;
    #[cfg(target_os = "linux")]
    let result = unsafe {
        libc::renameat2(
            libc::AT_FDCWD,
            input.as_ptr(),
            libc::AT_FDCWD,
            output.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    #[cfg(target_os = "macos")]
    let result = unsafe { libc::renamex_np(input.as_ptr(), output.as_ptr(), libc::RENAME_EXCL) };
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(windows)]
fn rename_exclusive(from: &Path, target: &Path) -> io::Result<()> {
    use windows_sys::Win32::Storage::FileSystem::MoveFileExW;
    let input: Vec<_> = from.as_os_str().encode_wide().chain([0]).collect();
    let output: Vec<_> = target.as_os_str().encode_wide().chain([0]).collect();
    if input[..input.len() - 1].contains(&0) || output[..output.len() - 1].contains(&0) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "path contains NUL",
        ));
    }
    if unsafe { MoveFileExW(input.as_ptr(), output.as_ptr(), 0) } != 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

fn ftp_download_on<T: TlsStream>(
    ftp: &mut ImplFtpStream<T>,
    remote: &str,
    local_dir: &Path,
    overwrite: bool,
) -> Result<PathBuf, FileError> {
    let name = Path::new(remote)
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| FileError::InvalidName("远程文件名无效".into()))?;
    validate_name(name)?;
    let target = child_path(local_dir, name)?;
    if let Ok(metadata) = std::fs::symlink_metadata(&target) {
        if metadata.is_dir() {
            return Err(FileError::Conflict(format!(
                "{} 是文件夹",
                target.display()
            )));
        }
        if !overwrite {
            return Err(FileError::Conflict(target.display().to_string()));
        }
    }
    let (temp, mut output) = create_local_temp_sync(local_dir, name)?;
    let outcome = (|| -> Result<(), FileError> {
        let mut stream = ftp
            .retr_as_stream(remote)
            .map_err(|error| ftp_error(&format!("下载 {name}"), error))?;
        std::io::copy(&mut stream, &mut output)
            .map_err(|error| FileError::Transfer(format!("下载 {name} 失败: {error}")))?;
        stream
            .finish()
            .map_err(|error| ftp_error(&format!("下载 {name}"), error))?;
        output
            .sync_all()
            .map_err(|error| FileError::Transfer(format!("写入本机文件失败: {error}")))?;
        Ok(())
    })();
    if let Err(error) = outcome {
        drop(output);
        let _ = std::fs::remove_file(&temp);
        return Err(error);
    }
    drop(output);
    if let Err(error) = replace_local_sync(&temp, &target, overwrite) {
        let _ = std::fs::remove_file(&temp);
        return Err(error);
    }
    Ok(target)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::pin::Pin;
    use std::task::{Context, Poll};

    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("test runtime")
    }

    struct FailingReader {
        sent: bool,
    }

    impl AsyncRead for FailingReader {
        fn poll_read(
            mut self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            buffer: &mut tokio::io::ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            if !self.sent {
                self.sent = true;
                buffer.put_slice(b"partial payload");
                Poll::Ready(Ok(()))
            } else {
                Poll::Ready(Err(io::Error::other("source failed")))
            }
        }
    }

    #[test]
    fn traversal_names_are_rejected() {
        for name in ["", ".", "..", "a/b", "a\0b"] {
            assert!(validate_name(name).is_err(), "{name:?} must be rejected");
        }
        for name in ["name with spaces", "配置 文件", "backslash\\ok", ".hidden"] {
            assert!(validate_name(name).is_ok(), "{name:?} must be accepted");
        }
    }

    #[test]
    fn child_and_posix_joining_stay_inside() {
        let dir = Path::new("/tmp/fixture");
        assert_eq!(
            child_path(dir, "文件 1.txt").unwrap(),
            PathBuf::from("/tmp/fixture/文件 1.txt")
        );
        assert_eq!(posix_join("/", "a").unwrap(), "/a");
        assert_eq!(posix_join("/srv", "a").unwrap(), "/srv/a");
        assert_eq!(posix_join("/srv/", "a").unwrap(), "/srv/a");
        assert_eq!(posix_join(".", "a").unwrap(), "a");
        assert!(posix_join("/srv", "../x").is_err());
        #[cfg(windows)]
        for name in [
            "..\\outside",
            "C:outside",
            "foo:stream",
            "NUL.txt",
            "backup.",
        ] {
            assert!(
                child_path(dir, name).is_err(),
                "{name:?} is not a safe Windows child"
            );
        }
    }

    #[test]
    fn unavailable_is_an_error_not_an_empty_listing() {
        let backend = FileBackend::unavailable("测试离线");
        assert!(matches!(backend.check(), Err(FileError::Unavailable(_))));
        let listed = runtime().block_on(backend.list(Path::new("/")));
        assert!(matches!(listed, Err(FileError::Unavailable(_))));
    }

    #[test]
    fn local_round_trip_and_mutations() {
        let runtime = runtime();
        runtime.block_on(async {
            let source_dir = tempfile::tempdir().unwrap();
            let remote_dir = tempfile::tempdir().unwrap();
            let download_dir = tempfile::tempdir().unwrap();
            let upload = source_dir.path().join("配置 文件.txt");
            tokio::fs::write(&upload, b"misaki native file payload")
                .await
                .unwrap();

            let backend = FileBackend::local();
            let (_, listed) = backend.list(source_dir.path()).await.unwrap();
            assert_eq!(listed.len(), 1);
            assert_eq!(listed[0].name, "配置 文件.txt");
            assert!(!listed[0].is_dir);

            backend
                .upload(&upload, remote_dir.path(), false)
                .await
                .unwrap();
            let copied = remote_dir.path().join("配置 文件.txt");
            assert_eq!(
                tokio::fs::read(&copied).await.unwrap(),
                b"misaki native file payload"
            );

            let conflict = backend.upload(&upload, remote_dir.path(), false).await;
            assert!(matches!(conflict, Err(FileError::Conflict(_))));

            let entry = Entry {
                name: "配置 文件.txt".into(),
                path: copied.clone(),
                is_dir: false,
                is_symlink: false,
                size: 0,
                modified: None,
            };
            backend
                .rename(remote_dir.path(), &entry.path, "改名 文件.txt", false)
                .await
                .unwrap();
            let renamed = remote_dir.path().join("改名 文件.txt");
            assert!(renamed.exists());
            let renamed_entry = Entry {
                name: "改名 文件.txt".into(),
                path: renamed.clone(),
                ..entry.clone()
            };
            backend
                .download(&renamed, download_dir.path(), false)
                .await
                .unwrap();
            assert_eq!(
                tokio::fs::read(download_dir.path().join("改名 文件.txt"))
                    .await
                    .unwrap(),
                b"misaki native file payload"
            );
            backend
                .remove(remote_dir.path(), &renamed_entry)
                .await
                .unwrap();
            assert!(!renamed.exists());
        });
    }

    #[test]
    fn ftp_proxy_routes_control_and_passive_data_without_direct_fallback() {
        use std::io::{Read as _, Write as _};
        use std::net::{Ipv4Addr, TcpListener, TcpStream};
        use std::sync::{Arc, Mutex};

        fn read_line(stream: &mut TcpStream) -> io::Result<String> {
            let mut line = Vec::new();
            let mut byte = [0u8; 1];
            loop {
                stream.read_exact(&mut byte)?;
                match byte[0] {
                    b'\n' => break,
                    b'\r' => {}
                    value => line.push(value),
                }
            }
            Ok(String::from_utf8_lossy(&line).into_owned())
        }

        // Minimal FTP server. `ftp.invalid` cannot be resolved by the test
        // host, so any direct connection attempt fails instead of reaching it.
        let control = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let control_port = control.local_addr().unwrap().port();
        std::thread::spawn(move || {
            let Ok((mut client, _)) = control.accept() else {
                return;
            };
            let _ = client.write_all(b"220 test ftp ready\r\n");
            let mut data_listener: Option<TcpListener> = None;
            loop {
                let Ok(command) = read_line(&mut client) else {
                    return;
                };
                let (verb, argument) = command
                    .split_once(' ')
                    .map_or((command.as_str(), ""), |(verb, argument)| (verb, argument));
                let response = match verb.to_ascii_uppercase().as_str() {
                    "USER" => "331 password required".to_string(),
                    "PASS" => "230 logged in".to_string(),
                    "TYPE" => "200 binary".to_string(),
                    "PWD" => "257 \"/\"".to_string(),
                    "CWD" => "250 ok".to_string(),
                    "PASV" => {
                        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
                        let port = listener.local_addr().unwrap().port();
                        data_listener = Some(listener);
                        format!(
                            "227 Entering Passive Mode (127,0,0,1,{},{}).",
                            port / 256,
                            port % 256
                        )
                    }
                    "MLSD" => {
                        let _ = client.write_all(b"150 opening data\r\n");
                        if let Some(listener) = data_listener.take() {
                            if let Ok((mut data, _)) = listener.accept() {
                                let _ = data.write_all(
                                    b"type=file;size=5;modify=20200101000000; hello.txt\r\n",
                                );
                            }
                        }
                        "226 transfer complete".to_string()
                    }
                    "QUIT" => {
                        let _ = client.write_all(b"221 bye\r\n");
                        return;
                    }
                    _ => format!("500 unsupported {}", argument.len()),
                };
                if client
                    .write_all(format!("{response}\r\n").as_bytes())
                    .is_err()
                {
                    return;
                }
            }
        });

        // HTTP CONNECT proxy that records every destination and maps all names
        // to the loopback FTP fixture.
        let proxy_listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let proxy_address = proxy_listener.local_addr().unwrap();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let seen_thread = Arc::clone(&seen);
        std::thread::spawn(move || {
            for incoming in proxy_listener.incoming() {
                let Ok(mut client) = incoming else { break };
                let seen = Arc::clone(&seen_thread);
                std::thread::spawn(move || {
                    let mut header = Vec::new();
                    let mut byte = [0u8; 1];
                    while header.len() < 8 * 1024 {
                        if client.read_exact(&mut byte).is_err() {
                            return;
                        }
                        header.push(byte[0]);
                        if header.ends_with(b"\r\n\r\n") {
                            break;
                        }
                    }
                    let request = String::from_utf8_lossy(&header).into_owned();
                    let Some(target) = request
                        .lines()
                        .next()
                        .and_then(|line| line.strip_prefix("CONNECT "))
                        .and_then(|rest| rest.split_whitespace().next())
                    else {
                        let _ = client.write_all(b"HTTP/1.1 400 Bad Request\r\n\r\n");
                        return;
                    };
                    seen.lock().unwrap().push(target.to_owned());
                    let Some((_, port)) = target.rsplit_once(':') else {
                        let _ = client.write_all(b"HTTP/1.1 400 Bad Request\r\n\r\n");
                        return;
                    };
                    let Ok(mut upstream) =
                        TcpStream::connect((Ipv4Addr::LOCALHOST, port.parse::<u16>().unwrap_or(0)))
                    else {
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
                    let outbound = std::thread::spawn(move || {
                        let _ = io::copy(&mut client_read, &mut upstream_write);
                        let _ = upstream_write.shutdown(std::net::Shutdown::Write);
                    });
                    let _ = io::copy(&mut upstream, &mut client);
                    let _ = client.shutdown(std::net::Shutdown::Write);
                    let _ = outbound.join();
                });
            }
        });

        let proxy =
            crate::proxy::Proxy::parse(&format!("http://user:pass@{proxy_address}")).unwrap();
        let target = crate::transport::FtpTarget {
            bookmark: crate::model::Bookmark {
                kind: "ftp".into(),
                host: "ftp.invalid".into(),
                port: control_port,
                username: "user".into(),
                password: "pass".into(),
                ..crate::model::Bookmark::default()
            },
            proxy: Some(proxy),
        };
        let connection = FtpConnection::connect(&target).unwrap();
        let (path, entries) = connection
            .run(|ftp| ftp.list("/"))
            .expect("proxied FTP listing");
        assert_eq!(path, std::path::PathBuf::from("/"));
        assert_eq!(entries.len(), 1, "{entries:?}");
        assert_eq!(entries[0].name, "hello.txt");

        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 2, "{seen:?}");
        assert!(seen.iter().all(|target| target.starts_with("ftp.invalid:")));
        let ports = seen
            .iter()
            .filter_map(|target| {
                target
                    .rsplit_once(':')
                    .and_then(|(_, port)| port.parse::<u16>().ok())
            })
            .collect::<std::collections::BTreeSet<_>>();
        assert_eq!(ports.len(), 2, "{seen:?}");
    }

    #[test]
    fn unapproved_commit_keeps_late_destination() {
        let dir = tempfile::tempdir().unwrap();
        let staged = dir.path().join(".stage");
        let target = dir.path().join("report.txt");
        std::fs::write(&staged, b"transfer").unwrap();
        std::fs::write(&target, b"late destination").unwrap();
        assert!(matches!(
            replace_local_sync(&staged, &target, false),
            Err(FileError::Conflict(_))
        ));
        assert_eq!(std::fs::read(&target).unwrap(), b"late destination");
        assert_eq!(std::fs::read(&staged).unwrap(), b"transfer");
    }

    #[test]
    fn failed_transfer_preserves_existing_destination() {
        let runtime = runtime();
        runtime.block_on(async {
            let directory = tempfile::tempdir().unwrap();
            let target = directory.path().join("目标.txt");
            tokio::fs::write(&target, b"keep me").await.unwrap();
            let mut reader = FailingReader { sent: false };
            let result = receive_stream(&mut reader, &target, true).await;
            assert!(matches!(result, Err(FileError::Transfer(_))));
            assert_eq!(tokio::fs::read(&target).await.unwrap(), b"keep me");
            let leftovers = std::fs::read_dir(directory.path())
                .unwrap()
                .filter_map(Result::ok)
                .filter(|entry| entry.file_name().to_string_lossy().contains(".misaki-"))
                .count();
            assert_eq!(leftovers, 0, "staging files must be cleaned up");
        });
    }

    #[test]
    fn failed_download_keeps_existing_local_file() {
        let runtime = runtime();
        runtime.block_on(async {
            let destination = tempfile::tempdir().unwrap();
            let keep = destination.path().join("missing.txt");
            tokio::fs::write(&keep, b"old content").await.unwrap();
            let backend = FileBackend::local();
            let result = backend
                .download(
                    &destination.path().join("does-not-exist.txt"),
                    destination.path(),
                    true,
                )
                .await;
            assert!(matches!(
                result,
                Err(FileError::NotFound(_)) | Err(FileError::Local(_))
            ));
            assert_eq!(tokio::fs::read(&keep).await.unwrap(), b"old content");
        });
    }
}
