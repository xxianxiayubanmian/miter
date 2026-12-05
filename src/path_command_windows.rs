//! User-level `miter` command on the Windows user PATH.
//!
//! The Windows package ships a side-by-side console executable, `miter.exe`,
//! next to the GUI launcher. "Install command" adds that package directory to
//! the current user's persisted `PATH`; it never copies the executable (which
//! would separate it from its DLLs and resources) and never creates or replaces
//! a launcher. Existing entries are compared and removed exactly, the change is
//! recorded in a small state file so it can be undone, and install refuses to
//! shadow a different `miter` that already comes first on `PATH`.

use anyhow::{Context, bail};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
};
use tempfile::NamedTempFile;
use windows_sys::Win32::Foundation::{
    ERROR_FILE_NOT_FOUND, ERROR_MORE_DATA, ERROR_SUCCESS, WIN32_ERROR,
};
use windows_sys::Win32::System::Environment::ExpandEnvironmentStringsW;
use windows_sys::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_QUERY_VALUE, KEY_SET_VALUE, REG_EXPAND_SZ,
    REG_OPTION_NON_VOLATILE, REG_SZ, REG_VALUE_TYPE, RegCloseKey, RegCreateKeyExW, RegDeleteValueW,
    RegOpenKeyExW, RegQueryValueExW, RegSetValueExW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    HWND_BROADCAST, SMTO_ABORTIFHUNG, SendMessageTimeoutW, WM_SETTINGCHANGE,
};

const COMMAND_VALUE: &str = "miter.exe";
const MARKER_VERSION: u32 = 1;
const MAX_MARKER_BYTES: u64 = 8 * 1024;

/// Current command installation state for the settings row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Status {
    /// The package directory is present in the persisted user `PATH`.
    pub(crate) installed: bool,
    /// A previously installed directory is still recorded and no longer matches.
    pub(crate) stale: bool,
    /// A different `miter` would win before the package directory.
    pub(crate) conflict: bool,
    /// The package directory is present in the effective `PATH`.
    pub(crate) in_path: bool,
    /// Directory containing the side-by-side `miter.exe`.
    pub(crate) bin_dir: PathBuf,
    /// `<bin_dir>\miter.exe`, the console entry point.
    pub(crate) command_path: PathBuf,
    /// Same executable as `command_path`.
    pub(crate) binary_path: PathBuf,
    /// There is no link on Windows; kept for API parity.
    pub(crate) link_target: Option<PathBuf>,
    /// `command_path` exists as a regular file.
    pub(crate) binary_installed: bool,
}

#[derive(Clone, Debug)]
struct Layout {
    package_dir: PathBuf,
    binary_path: PathBuf,
    marker: Option<PathBuf>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Marker {
    version: u32,
    dir: String,
    added: bool,
}

/// Inspect the command without changing anything.
pub(crate) fn status() -> anyhow::Result<Status> {
    status_with(&Layout::current()?)
}

/// Add the package directory to the user `PATH` after an explicit UI choice.
pub(crate) fn install() -> anyhow::Result<()> {
    install_with(&Layout::current()?)?;
    Ok(())
}

/// Undo only the `PATH` entry Miter recorded. Foreign entries stay untouched.
pub(crate) fn uninstall() -> anyhow::Result<()> {
    uninstall_with(&Layout::current()?)
}

impl Layout {
    fn current() -> anyhow::Result<Self> {
        let exe = std::env::current_exe().context("cannot locate the running Miter executable")?;
        let exe = fs::canonicalize(&exe).unwrap_or(exe);
        let exe = strip_verbatim(&exe);
        let package_dir = exe
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .map(Path::to_path_buf)
            .context("the running Miter executable has no parent directory")?;
        if !package_dir.is_absolute() {
            bail!("the running Miter directory is not absolute");
        }
        let binary_path = package_dir.join(COMMAND_VALUE);
        Ok(Self {
            package_dir,
            binary_path,
            marker: marker_path(),
        })
    }
}

fn status_with(layout: &Layout) -> anyhow::Result<Status> {
    let entries = persisted_path_entries();
    let package = normalize_entry(&path_text(&layout.package_dir));
    let in_path = entries.iter().any(|entry| entry.normalized == package);
    let conflict = conflict_with(&entries, &layout.package_dir).is_some();
    let marker = match &layout.marker {
        Some(path) => read_marker(path)?,
        None => None,
    };
    let stale = marker.as_ref().is_some_and(|marker| {
        marker.added
            && normalize_entry(&marker.dir) != normalize_entry(&path_text(&layout.package_dir))
    });
    let binary_installed = layout.binary_path.is_file();
    Ok(Status {
        installed: in_path && !conflict,
        stale,
        conflict,
        in_path,
        bin_dir: layout.package_dir.clone(),
        command_path: layout.binary_path.clone(),
        binary_path: layout.binary_path.clone(),
        link_target: None,
        binary_installed,
    })
}

fn install_with(layout: &Layout) -> anyhow::Result<Status> {
    if !layout.binary_path.is_file() {
        bail!(
            "找不到 {}；请确认 miter.exe 与桌面程序位于同一目录",
            layout.binary_path.display()
        );
    }
    let marker_path = layout
        .marker
        .as_ref()
        .context("无法确定用于记录 PATH 更改的目录")?;
    if path_text(&layout.package_dir).contains('%') || path_text(&layout.package_dir).contains(';')
    {
        bail!(
            "程序目录包含 PATH 无法安全表示的字符：{}",
            layout.package_dir.display()
        );
    }

    let mut key = UserEnvironment::open(KEY_QUERY_VALUE | KEY_SET_VALUE)?;
    let current = read_path_value(&key)?;
    let entries = persisted_path_entries();
    if let Some(other) = conflict_with(&entries, &layout.package_dir) {
        bail!(
            "PATH 中已存在其他 miter 命令（{}），不会覆盖或遮蔽它",
            other.display()
        );
    }

    let package = normalize_entry(&path_text(&layout.package_dir));
    let mut parts = path_parts(current.as_ref());
    let machine_has = read_machine_path()
        .ok()
        .flatten()
        .is_some_and(|(value, _)| {
            path_entries(&value)
                .iter()
                .any(|entry| entry.normalized == package)
        });
    let already_persisted =
        machine_has || parts.iter().any(|part| normalize_entry(part) == package);
    let old_marker = read_marker(marker_path)?;
    let old_bytes = fs::read(marker_path).ok();
    let mut changed = false;

    if let Some(old) = &old_marker {
        if old.added
            && normalize_entry(&old.dir) != package
            && parts
                .iter()
                .any(|part| normalize_entry(part) == normalize_entry(&old.dir))
        {
            let old = normalize_entry(&old.dir);
            let before = parts.len();
            parts.retain(|part| normalize_entry(part) != old);
            changed |= parts.len() != before;
        }
    }

    let mut added = old_marker
        .as_ref()
        .filter(|marker| normalize_entry(&marker.dir) == package)
        .is_some_and(|marker| marker.added);
    if !already_persisted && !parts.iter().any(|part| normalize_entry(part) == package) {
        parts.push(path_text(&layout.package_dir));
        changed = true;
        added = true;
    }

    let new_marker = added.then(|| Marker {
        version: MARKER_VERSION,
        dir: path_text(&layout.package_dir),
        added: true,
    });
    let marker_changed = new_marker.as_ref().is_some_and(|marker| {
        old_marker
            .as_ref()
            .is_none_or(|old| old.added != marker.added || normalize_entry(&old.dir) != package)
    }) || (new_marker.is_none() && old_marker.is_some());

    if marker_changed {
        match &new_marker {
            Some(marker) => write_marker(marker_path, marker)?,
            None => remove_marker(marker_path)?,
        }
    }

    if changed {
        let kind = current
            .as_ref()
            .map(|(_, kind)| *kind)
            .unwrap_or(REG_EXPAND_SZ);
        if let Err(error) = write_path_value(&key, &parts.join(";"), kind) {
            restore_marker(marker_path, old_bytes.as_deref())?;
            return Err(error);
        }
        broadcast_environment_change();
    }
    drop(key);
    status_with(layout)
}

fn uninstall_with(layout: &Layout) -> anyhow::Result<()> {
    let Some(marker_path) = layout.marker.as_ref() else {
        return Ok(());
    };
    let Some(marker) = read_marker(marker_path)? else {
        return Ok(());
    };
    if marker.added {
        let mut key = UserEnvironment::open(KEY_QUERY_VALUE | KEY_SET_VALUE)?;
        let current = read_path_value(&key)?;
        let mut parts = path_parts(current.as_ref());
        let target = normalize_entry(&marker.dir);
        let before = parts.len();
        parts.retain(|part| normalize_entry(part) != target);
        if parts.len() != before {
            let kind = current
                .as_ref()
                .map(|(_, kind)| *kind)
                .unwrap_or(REG_EXPAND_SZ);
            write_path_value(&key, &parts.join(";"), kind)?;
            broadcast_environment_change();
        }
    }
    remove_marker(marker_path)
}

fn conflict_with(entries: &[PathEntry], package_dir: &Path) -> Option<PathBuf> {
    let package = normalize_entry(&path_text(package_dir));
    if package_dir.join("miter.com").is_file() {
        return Some(package_dir.join("miter.com"));
    }
    for entry in entries {
        if entry.normalized == package {
            return None;
        }
        let directory = PathBuf::from(entry.expanded.trim());
        for name in ["miter.com", "miter.exe", "miter.bat", "miter.cmd"] {
            let candidate = directory.join(name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

#[derive(Clone, Debug)]
struct PathEntry {
    normalized: String,
    expanded: String,
}

fn persisted_path_entries() -> Vec<PathEntry> {
    let mut entries = Vec::new();
    let mut readable = false;
    if let Ok(Some((value, _))) = read_machine_path() {
        entries.extend(path_entries(&value));
        readable = true;
    }
    if let Ok(Some((value, _))) = read_user_path() {
        entries.extend(path_entries(&value));
        readable = true;
    }
    if !readable {
        if let Some(path) = std::env::var_os("PATH") {
            entries.extend(path_entries(&path.to_string_lossy()));
        }
    }
    entries
}

fn path_entries(text: &str) -> Vec<PathEntry> {
    if text.trim().is_empty() {
        return Vec::new();
    }
    text.split(';')
        .map(|entry| {
            let expanded = expand_environment(entry);
            PathEntry {
                normalized: normalize_entry(&expanded),
                expanded: expanded.trim().trim_matches('"').trim().to_string(),
            }
        })
        .filter(|entry| !entry.normalized.is_empty())
        .collect()
}

fn path_parts(value: Option<&(String, REG_VALUE_TYPE)>) -> Vec<String> {
    match value {
        Some((text, _)) if !text.trim().is_empty() => text.split(';').map(str::to_owned).collect(),
        _ => Vec::new(),
    }
}

fn normalize_entry(entry: &str) -> String {
    let expanded = expand_environment(entry);
    let trimmed = expanded.trim().trim_matches('"').trim();
    let mut text = trimmed.replace('/', "\\");
    if let Some(rest) = text.strip_prefix("\\\\?\\UNC\\") {
        text = format!("\\\\{rest}");
    } else if let Some(rest) = text.strip_prefix("\\\\?\\") {
        text = rest.to_string();
    }
    while text.len() > 1 && text.ends_with('\\') && !text.ends_with(":\\") {
        text.pop();
    }
    text.to_lowercase()
}

fn expand_environment(value: &str) -> String {
    if !value.contains('%') {
        return value.to_string();
    }
    let source = wide(value);
    let needed = unsafe { ExpandEnvironmentStringsW(source.as_ptr(), std::ptr::null_mut(), 0) };
    if needed == 0 {
        return value.to_string();
    }
    let mut buffer = vec![0u16; needed as usize];
    let written = unsafe {
        ExpandEnvironmentStringsW(source.as_ptr(), buffer.as_mut_ptr(), buffer.len() as u32)
    };
    if written == 0 || written > buffer.len() as u32 {
        return value.to_string();
    }
    String::from_utf16_lossy(&buffer[..written.saturating_sub(1) as usize])
}

fn path_text(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

fn strip_verbatim(path: &Path) -> PathBuf {
    let text = path.to_string_lossy();
    if let Some(rest) = text.strip_prefix("\\\\?\\UNC\\") {
        return PathBuf::from(format!("\\\\{rest}"));
    }
    if let Some(rest) = text.strip_prefix("\\\\?\\") {
        return PathBuf::from(rest);
    }
    path.to_path_buf()
}

fn wide(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(std::iter::once(0)).collect()
}

fn marker_path() -> Option<PathBuf> {
    let base = absolute_env("LOCALAPPDATA")
        .or_else(|| absolute_env("APPDATA"))
        .or_else(|| absolute_env("USERPROFILE").map(|home| home.join("AppData").join("Local")))?;
    Some(base.join("Miter").join("path-command.json"))
}

fn absolute_env(name: &str) -> Option<PathBuf> {
    let value = std::env::var_os(name)?;
    if value.is_empty() {
        return None;
    }
    let path = PathBuf::from(value);
    path.is_absolute().then_some(path)
}

fn read_marker(path: &Path) -> anyhow::Result<Option<Marker>> {
    use std::os::windows::fs::MetadataExt;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(error).with_context(|| format!("无法读取 {}", path.display()));
        }
    };
    if !meta.file_type().is_file()
        || meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
        || meta.len() > MAX_MARKER_BYTES
    {
        bail!("PATH 状态文件无效：{}", path.display());
    }
    let bytes = fs::read(path).with_context(|| format!("无法读取 {}", path.display()))?;
    let marker: Marker = serde_json::from_slice(&bytes)
        .with_context(|| format!("PATH 状态文件不是有效 JSON：{}", path.display()))?;
    if marker.version != MARKER_VERSION || marker.dir.is_empty() {
        bail!("不支持的状态文件版本：{}", path.display());
    }
    if !Path::new(&marker.dir).is_absolute() {
        bail!("PATH 状态文件记录了非绝对路径：{}", path.display());
    }
    Ok(Some(marker))
}

fn write_marker(path: &Path, marker: &Marker) -> anyhow::Result<()> {
    let directory = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .context("PATH 状态文件没有父目录")?;
    fs::create_dir_all(directory).with_context(|| format!("无法创建 {}", directory.display()))?;
    let bytes = serde_json::to_vec(marker).context("无法序列化 PATH 状态")?;
    let mut temporary = NamedTempFile::new_in(directory)
        .with_context(|| format!("无法在 {} 创建临时文件", directory.display()))?;
    temporary.write_all(&bytes).context("无法写入 PATH 状态")?;
    temporary
        .as_file()
        .sync_all()
        .context("无法同步 PATH 状态")?;
    temporary
        .persist(path)
        .map_err(|error| anyhow::anyhow!("无法保存 {}：{}", path.display(), error.error))?;
    Ok(())
}

fn restore_marker(path: &Path, bytes: Option<&[u8]>) -> anyhow::Result<()> {
    match bytes {
        Some(bytes) => {
            let directory = path
                .parent()
                .filter(|parent| !parent.as_os_str().is_empty())
                .context("PATH 状态文件没有父目录")?;
            let mut temporary = NamedTempFile::new_in(directory)
                .with_context(|| format!("无法在 {} 创建临时文件", directory.display()))?;
            temporary.write_all(bytes).context("无法恢复 PATH 状态")?;
            temporary
                .as_file()
                .sync_all()
                .context("无法同步 PATH 状态")?;
            temporary
                .persist(path)
                .map_err(|error| anyhow::anyhow!("无法恢复 {}：{}", path.display(), error.error))?;
            Ok(())
        }
        None => remove_marker(path),
    }
}

fn remove_marker(path: &Path) -> anyhow::Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error).with_context(|| format!("无法删除 {}", path.display())),
    }
}

struct UserEnvironment(HKEY);

impl Drop for UserEnvironment {
    fn drop(&mut self) {
        unsafe {
            RegCloseKey(self.0);
        }
    }
}

impl UserEnvironment {
    fn open(access: u32) -> anyhow::Result<Self> {
        let mut key: HKEY = std::ptr::null_mut();
        let mut disposition = 0u32;
        let status = unsafe {
            RegCreateKeyExW(
                HKEY_CURRENT_USER,
                wide("Environment").as_ptr(),
                0,
                std::ptr::null(),
                REG_OPTION_NON_VOLATILE,
                access,
                std::ptr::null(),
                &mut key,
                &mut disposition,
            )
        };
        if status != ERROR_SUCCESS {
            bail!("无法打开当前用户的 PATH 设置：{}", os_error(status));
        }
        Ok(Self(key))
    }
}

fn read_user_path() -> anyhow::Result<Option<(String, REG_VALUE_TYPE)>> {
    let mut key: HKEY = std::ptr::null_mut();
    let status = unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            wide("Environment").as_ptr(),
            0,
            KEY_QUERY_VALUE,
            &mut key,
        )
    };
    if status != ERROR_SUCCESS {
        bail!("无法读取当前用户的 PATH 设置：{}", os_error(status));
    }
    let key = UserEnvironment(key);
    read_path_value(&key)
}

fn read_machine_path() -> anyhow::Result<Option<(String, REG_VALUE_TYPE)>> {
    let mut key: HKEY = std::ptr::null_mut();
    let status = unsafe {
        RegOpenKeyExW(
            HKEY_LOCAL_MACHINE,
            wide("SYSTEM\\CurrentControlSet\\Control\\Session Manager\\Environment").as_ptr(),
            0,
            KEY_QUERY_VALUE,
            &mut key,
        )
    };
    if status != ERROR_SUCCESS {
        bail!("无法读取系统 PATH 设置：{}", os_error(status));
    }
    let key = UserEnvironment(key);
    read_path_value(&key)
}

fn read_path_value(key: &UserEnvironment) -> anyhow::Result<Option<(String, REG_VALUE_TYPE)>> {
    let mut kind = 0u32;
    let mut size = 0u32;
    let mut status = unsafe {
        RegQueryValueExW(
            key.0,
            wide("Path").as_ptr(),
            std::ptr::null(),
            &mut kind,
            std::ptr::null_mut(),
            &mut size,
        )
    };
    if status == ERROR_FILE_NOT_FOUND {
        return Ok(None);
    }
    if status != ERROR_SUCCESS && status != ERROR_MORE_DATA {
        bail!("无法读取用户 PATH：{}", os_error(status));
    }
    if kind != REG_SZ && kind != REG_EXPAND_SZ {
        bail!("用户 PATH 不是字符串值");
    }
    if size == 0 {
        return Ok(Some((String::new(), kind)));
    }
    let mut buffer = vec![0u8; size as usize];
    status = unsafe {
        RegQueryValueExW(
            key.0,
            wide("Path").as_ptr(),
            std::ptr::null(),
            &mut kind,
            buffer.as_mut_ptr(),
            &mut size,
        )
    };
    if status != ERROR_SUCCESS {
        bail!("无法读取用户 PATH：{}", os_error(status));
    }
    if size as usize > buffer.len() || size % 2 != 0 {
        bail!("用户 PATH 数据无效");
    }
    let units = buffer[..size as usize]
        .chunks_exact(2)
        .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
        .take_while(|unit| *unit != 0)
        .collect::<Vec<_>>();
    Ok(Some((String::from_utf16_lossy(&units), kind)))
}

fn write_path_value(
    key: &UserEnvironment,
    value: &str,
    kind: REG_VALUE_TYPE,
) -> anyhow::Result<()> {
    if value.is_empty() {
        let status = unsafe { RegDeleteValueW(key.0, wide("Path").as_ptr()) };
        if status == ERROR_SUCCESS || status == ERROR_FILE_NOT_FOUND {
            return Ok(());
        }
        return Err(anyhow::anyhow!("无法清空用户 PATH：{}", os_error(status)));
    }
    let mut units = value.encode_utf16().collect::<Vec<_>>();
    units.push(0);
    let status = unsafe {
        RegSetValueExW(
            key.0,
            wide("Path").as_ptr(),
            0,
            kind,
            units.as_ptr().cast(),
            (units.len() * 2) as u32,
        )
    };
    if status != ERROR_SUCCESS {
        bail!("无法保存用户 PATH：{}", os_error(status));
    }
    Ok(())
}

fn broadcast_environment_change() {
    let environment = wide("Environment");
    let mut result = 0usize;
    unsafe {
        SendMessageTimeoutW(
            HWND_BROADCAST,
            WM_SETTINGCHANGE,
            0,
            environment.as_ptr() as isize,
            SMTO_ABORTIFHUNG,
            2_000,
            &mut result,
        );
    }
}

fn os_error(status: WIN32_ERROR) -> std::io::Error {
    std::io::Error::from_raw_os_error(status as i32)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn marker_directory() -> tempfile::TempDir {
        tempfile::tempdir().unwrap()
    }

    #[test]
    fn path_entries_ignore_case_and_separator_style() {
        let root = Path::new("C:\\Users\\Tester\\Miter");
        let wanted = normalize_entry(&path_text(root));
        assert_eq!(wanted, normalize_entry("c:/users/tester/miter/"));
        assert_eq!(wanted, normalize_entry("\"C:\\Users\\Tester\\Miter\""));
        assert_ne!(wanted, normalize_entry("C:\\Users\\Tester\\Miter\\bin"));
    }

    #[test]
    fn marker_roundtrip_and_invalid_version_is_rejected() {
        let directory = marker_directory();
        let path = directory.path().join("path-command.json");
        let marker = Marker {
            version: MARKER_VERSION,
            dir: "C:\\Tools\\Miter".to_string(),
            added: true,
        };
        write_marker(&path, &marker).unwrap();
        let loaded = read_marker(&path).unwrap().unwrap();
        assert!(loaded.added);
        assert_eq!(loaded.dir, marker.dir);

        let mut bad = marker;
        bad.version = 99;
        fs::write(&path, serde_json::to_vec(&bad).unwrap()).unwrap();
        assert!(read_marker(&path).is_err());
    }

    #[test]
    fn path_parts_preserve_other_entries_and_empty_components() {
        let value = Some((
            "C:\\Windows;C:\\Tools;;C:\\Other".to_string(),
            REG_EXPAND_SZ,
        ));
        let parts = path_parts(value.as_ref());
        assert_eq!(parts.len(), 4);
        assert_eq!(parts[2], "");
        assert_eq!(parts[3], "C:\\Other");
    }

    #[test]
    fn conflicting_foreign_command_is_detected() {
        let directory = marker_directory();
        fs::write(directory.path().join("miter.exe"), b"other").unwrap();
        let entries = vec![PathEntry {
            normalized: normalize_entry(&path_text(directory.path())),
            expanded: path_text(directory.path()),
        }];
        let ours = marker_directory();
        let conflict = conflict_with(&entries, ours.path());
        assert_eq!(
            conflict.as_deref(),
            Some(directory.path().join("miter.exe").as_path())
        );
    }

    #[test]
    fn package_directory_on_path_is_not_a_conflict() {
        let directory = marker_directory();
        fs::write(directory.path().join("miter.exe"), b"ours").unwrap();
        let entries = vec![PathEntry {
            normalized: normalize_entry(&path_text(directory.path())),
            expanded: path_text(directory.path()),
        }];
        assert!(conflict_with(&entries, directory.path()).is_none());
    }
}
