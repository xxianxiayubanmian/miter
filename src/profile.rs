//! Local profile storage and legacy Misaki/electerm import.
//!
//! # Storage and threat model
//!
//! The whole [`WorkspaceData`] payload (settings, bookmarks, quick commands and
//! anything kept in `imported`) is serialised as JSON and sealed with
//! AES-256-GCM before it reaches disk. The random 256-bit key lives in a
//! separate `profile.key` file.
//!
//! On Unix both files are written with mode `0600` and the profile directory is
//! created with mode `0700`; on Windows the key is additionally sealed with
//! user-scoped DPAPI and files we create get a protected DACL containing only
//! the current user. In both cases the key and data are rejected if they
//! belong to another user, and Windows also rejects symbolic links and other
//! reparse points. A key copied from another platform is not trusted: the
//! encrypted `gcm:` backup export is the portable exchange format, so a Windows
//! install only accepts its own DPAPI-protected key file.
//!
//! The key sits next to the data so a whole directory copy or a stolen disk can
//! still be decrypted by anyone who obtains that directory. This is an
//! at-rest safeguard against a copied *data file* alone, casual inspection,
//! accidental disclosure in logs or sync clients, and it is the baseline for
//! future OS-keyring storage. It does **not** protect against a process running
//! as the same user, nor against a backup that captures the key. Losing the key
//! means losing the profile; there is intentionally no recovery path.
//!
//! Legacy import is read-only. OS-safe-storage encrypted legacy rows cannot be
//! decrypted outside the old application, so such imports fail with an
//! actionable error instead of silently dropping credentials. Runtime tokens
//! (the local WebSocket/JWT secrets and sync credentials) are never retained.
//! Unported legacy records are kept under [`WorkspaceData::imported`], which is
//! covered by the same whole-file encryption.

use anyhow::{Context, Result, anyhow, bail};
use openssl::pkcs5::scrypt;
use openssl::rand::rand_bytes;
use openssl::symm::{Cipher, Crypter, Mode};
use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
#[cfg(unix)]
use std::io::Read;
use std::io::Write;
#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use tempfile::{Builder, NamedTempFile};
use zeroize::Zeroizing;

use crate::model::{Appearance, Bookmark, QuickCommand, WorkspaceData};

const NATIVE_DIR: &str = "miter";
const LEGACY_NATIVE_DIR: &str = "misaki-native";
const PROFILE_FILE: &str = "profile.json";
const KEY_FILE: &str = "profile.key";
const ENVELOPE_FORMAT: &str = "misaki-native-profile";
const ENVELOPE_VERSION: u32 = 1;
const ENVELOPE_CIPHER: &str = "aes-256-gcm";
const AAD: &[u8] = b"misaki-native-profile:v1";
const KEY_LEN: usize = 32;
const NONCE_LEN: usize = 12;
const TAG_LEN: usize = 16;
const MAX_PROFILE_BYTES: u64 = 128 * 1024 * 1024;
const MAX_IMPORT_BYTES: u64 = 64 * 1024 * 1024;
const LEGACY_GCM_N: u64 = 16_384;
const LEGACY_GCM_R: u64 = 8;
const LEGACY_GCM_P: u64 = 1;
const LEGACY_GCM_MAXMEM: u64 = 64 * 1024 * 1024;

/// A profile directory: encrypted workspace data plus its owner-only key.
pub struct Profile {
    directory: PathBuf,
    data_path: PathBuf,
    key_path: PathBuf,
}

impl Profile {
    /// Resolve the profile location and return a handle.
    ///
    /// `MISAKI_NATIVE_PROFILE` wins. It may name a directory or a data file; a
    /// path ending in `.json` (or an existing regular file) is treated as the
    /// data file, with the key stored next to it. Otherwise the path is a
    /// directory containing `profile.json` and `profile.key`.
    pub fn open() -> Result<Self> {
        if let Some(raw) = std::env::var_os("MISAKI_NATIVE_PROFILE") {
            if !raw.is_empty() {
                let path = PathBuf::from(raw);
                if path.is_dir() || !looks_like_data_file(&path) {
                    return Ok(Self::in_directory(path));
                }
                return Ok(Self::at_data_file(path));
            }
        }

        let base = config_home().ok_or_else(|| {
            #[cfg(windows)]
            let guidance = "无法确定配置目录：请设置 MISAKI_NATIVE_PROFILE、XDG_CONFIG_HOME、APPDATA 或 USERPROFILE";
            #[cfg(not(windows))]
            let guidance = "无法确定配置目录：请设置 HOME、XDG_CONFIG_HOME 或 MISAKI_NATIVE_PROFILE";
            anyhow!(guidance)
        })?;
        let primary = base.join(NATIVE_DIR);
        let legacy = base.join(LEGACY_NATIVE_DIR);
        if !primary.join(PROFILE_FILE).exists() && legacy.join(PROFILE_FILE).exists() {
            // Rename-era migration: copy the encrypted profile once so Miter
            // owns a fresh data directory while the old launcher keeps its
            // files for rollback.
            if migrate_profile(&legacy, &primary).is_err() {
                return Ok(Self::in_directory(legacy));
            }
        }
        Ok(Self::in_directory(primary))
    }

    /// Load workspace data. A missing data file yields first-run defaults; a
    /// present but unreadable, empty, truncated or tampered file is an error.
    pub fn load(&self) -> Result<WorkspaceData> {
        let meta = match fs::metadata(&self.data_path) {
            Ok(meta) => meta,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return Ok(WorkspaceData::initial());
            }
            Err(err) => {
                return Err(err)
                    .with_context(|| format!("无法读取配置文件 {}", self.data_path.display()));
            }
        };
        if !meta.is_file() {
            bail!("配置文件不是普通文件：{}", self.data_path.display());
        }
        check_not_reparse(&self.data_path)?;
        check_owner(&meta, &self.data_path)?;
        if meta.len() > MAX_PROFILE_BYTES {
            bail!("配置文件过大（>{} MiB）", MAX_PROFILE_BYTES / 1024 / 1024);
        }

        let bytes = fs::read(&self.data_path)
            .with_context(|| format!("无法读取配置文件 {}", self.data_path.display()))?;
        if bytes.is_empty() {
            bail!("配置文件为空：{}", self.data_path.display());
        }

        let value: Value = serde_json::from_slice(&bytes)
            .context("配置文件不是有效 JSON；未回退到默认配置以避免覆盖数据")?;

        if value
            .get("format")
            .and_then(Value::as_str)
            .is_some_and(|format| format == ENVELOPE_FORMAT)
        {
            let key = self
                .read_key()?
                .ok_or_else(|| anyhow!("加密密钥丢失：{}", self.key_path.display()))?;
            let plain = decrypt_envelope(&value, &key[..])?;
            return serde_json::from_slice::<WorkspaceData>(&plain)
                .context("解密后的配置不是有效工作区数据");
        }

        if value.get("format").is_some() {
            bail!("不支持的配置文件格式；拒绝加载未知数据");
        }

        // Early plaintext builds stored WorkspaceData directly. Reading it is
        // safe, and the next save rewrites it encrypted.
        serde_json::from_value::<WorkspaceData>(value).context("配置文件内容不是 Miter 工作区数据")
    }

    /// Encrypt and atomically save the whole workspace payload.
    pub fn save(&self, data: &WorkspaceData) -> Result<()> {
        self.ensure_directory()?;
        match fs::metadata(&self.data_path) {
            Ok(meta) => {
                check_owner(&meta, &self.data_path)?;
                if !meta.is_file() {
                    bail!("配置文件路径不是普通文件：{}", self.data_path.display());
                }
                check_not_reparse(&self.data_path)?;
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => {
                return Err(err)
                    .with_context(|| format!("无法检查配置文件 {}", self.data_path.display()));
            }
        }

        let key = self.key_for_write()?;
        let plain = Zeroizing::new(serde_json::to_vec(data).context("无法序列化工作区数据")?);
        let envelope = encrypt_envelope(&plain[..], &key[..])?;
        atomic_write(&self.data_path, envelope.as_bytes())?;
        Ok(())
    }

    pub fn directory(&self) -> &Path {
        &self.directory
    }

    fn in_directory(directory: PathBuf) -> Self {
        Self {
            data_path: directory.join(PROFILE_FILE),
            key_path: directory.join(KEY_FILE),
            directory,
        }
    }

    fn at_data_file(data_path: PathBuf) -> Self {
        let directory = data_path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."));
        let mut key_name = data_path.as_os_str().to_os_string();
        key_name.push(".key");
        Self {
            directory,
            data_path,
            key_path: PathBuf::from(key_name),
        }
    }

    fn ensure_directory(&self) -> Result<()> {
        let existed = self.directory.exists();
        if !existed {
            fs::create_dir_all(&self.directory)
                .with_context(|| format!("无法创建配置目录 {}", self.directory.display()))?;
        }
        let meta = fs::symlink_metadata(&self.directory)
            .with_context(|| format!("无法检查配置目录 {}", self.directory.display()))?;
        if !meta.is_dir() {
            bail!("配置目录不是目录：{}", self.directory.display());
        }
        check_not_reparse(&self.directory)?;
        check_owner(&meta, &self.directory)?;
        // Only tighten a directory this module created. A user-provided
        // directory may intentionally be shared; the files themselves remain
        // 0600 either way.
        if !existed {
            set_mode(&self.directory, 0o700)?;
        }
        Ok(())
    }

    fn read_key(&self) -> Result<Option<Zeroizing<Vec<u8>>>> {
        let meta = match fs::symlink_metadata(&self.key_path) {
            Ok(meta) => meta,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(err) => {
                return Err(err)
                    .with_context(|| format!("无法读取密钥 {}", self.key_path.display()));
            }
        };
        if !meta.file_type().is_file() {
            bail!("密钥文件必须是普通文件：{}", self.key_path.display());
        }
        check_not_reparse(&self.key_path)?;
        check_owner(&meta, &self.key_path)?;
        if !valid_stored_key_length(meta.len()) {
            bail!("密钥文件长度无效：{}", self.key_path.display());
        }
        // Repair permissions on older copies before reading the key.
        #[cfg(unix)]
        if meta.mode() & 0o077 != 0 {
            set_mode(&self.key_path, 0o600)?;
        }

        #[cfg(unix)]
        {
            let mut key = Zeroizing::new(vec![0u8; KEY_LEN]);
            fs::File::open(&self.key_path)
                .with_context(|| format!("无法打开密钥 {}", self.key_path.display()))?
                .read_exact(&mut key[..])
                .context("无法读取完整密钥")?;
            Ok(Some(key))
        }

        #[cfg(windows)]
        {
            let bytes = Zeroizing::new(
                fs::read(&self.key_path)
                    .with_context(|| format!("无法读取密钥 {}", self.key_path.display()))?,
            );
            Ok(Some(decode_stored_key(&bytes, &self.key_path)?))
        }
    }

    fn key_for_write(&self) -> Result<Zeroizing<Vec<u8>>> {
        if let Some(key) = self.read_key()? {
            return Ok(key);
        }

        let mut key = Zeroizing::new(vec![0u8; KEY_LEN]);
        rand_bytes(&mut key[..]).context("无法生成随机加密密钥")?;
        let parent = parent_dir(&self.key_path);
        let mut tmp = private_tempfile(parent)?;
        #[cfg(unix)]
        tmp.write_all(&key[..]).context("无法写入临时密钥")?;
        #[cfg(windows)]
        {
            let stored = encode_stored_key(&key[..])?;
            tmp.write_all(&stored[..]).context("无法写入临时密钥")?;
        }
        tmp.as_file().sync_all().context("无法同步临时密钥")?;

        match tmp.persist_noclobber(&self.key_path) {
            Ok(_) => {
                sync_dir(parent);
                Ok(key)
            }
            Err(err) if err.error.kind() == std::io::ErrorKind::AlreadyExists => {
                // Another process won the first-run race. Use its key.
                drop(err.file);
                self.read_key()?
                    .ok_or_else(|| anyhow!("密钥文件刚出现又消失了：{}", self.key_path.display()))
            }
            Err(err) => Err(anyhow!(
                "无法保存密钥 {}：{}",
                self.key_path.display(),
                err.error
            )),
        }
    }
}

/// Result of reading a legacy source. `warnings` is UI-facing and includes
/// counts, skipped records and unsupported settings; `has_settings` says whether
/// the source carried a settings object.
pub struct Import {
    pub data: WorkspaceData,
    pub warnings: Vec<String>,
    pub has_settings: bool,
    native_backup: bool,
}

impl Import {
    /// Merge an import into an existing workspace without replacing anything
    /// already present.
    ///
    /// Bookmarks collide by id (or, for id-less legacy records, by connection
    /// identity); quick commands collide by name. Settings are applied only for
    /// keys present in the legacy source. The merge is idempotent: running it
    /// twice leaves the destination unchanged after the first run.
    pub fn merge(&self, destination: &mut WorkspaceData) {
        if self.has_settings {
            if self.native_backup {
                destination.appearance.clone_from(&self.data.appearance);
                destination.shell.clone_from(&self.data.shell);
                destination.shell_args.clone_from(&self.data.shell_args);
                destination
                    .local_directory
                    .clone_from(&self.data.local_directory);
                destination.show_hidden = self.data.show_hidden;
                destination.split_files = self.data.split_files;
                destination.auto_local = self.data.auto_local;
                destination.restore_tabs = self.data.restore_tabs;
                destination
                    .startup_bookmarks
                    .clone_from(&self.data.startup_bookmarks);
                destination.last_tabs.clone_from(&self.data.last_tabs);
                destination.sidebar_hidden = self.data.sidebar_hidden;
                destination.enable_global_proxy = self.data.enable_global_proxy;
                destination.proxy.clone_from(&self.data.proxy);
            } else if let Some(Value::Object(config)) = self.data.imported.get("config") {
                translate_settings(destination, config);
            } else {
                merge_non_default_settings(destination, &self.data);
            }
        }

        let mut bookmark_ids: HashSet<String> = destination
            .bookmarks
            .iter()
            .filter(|bookmark| !bookmark.id.is_empty())
            .map(|bookmark| bookmark.id.clone())
            .collect();
        let mut identities: HashSet<String> = destination
            .bookmarks
            .iter()
            .map(bookmark_identity)
            .collect();

        for bookmark in &self.data.bookmarks {
            if !bookmark.id.is_empty() {
                if !bookmark_ids.insert(bookmark.id.clone()) {
                    continue;
                }
                identities.insert(bookmark_identity(bookmark));
                destination.bookmarks.push(bookmark.clone());
                continue;
            }

            let identity = bookmark_identity(bookmark);
            if !identities.insert(identity.clone()) {
                continue;
            }
            let mut imported = bookmark.clone();
            imported.id = unique_legacy_id(&identity, &bookmark_ids);
            bookmark_ids.insert(imported.id.clone());
            destination.bookmarks.push(imported);
        }

        let mut quick_names: HashSet<String> = destination
            .quick_commands
            .iter()
            .filter(|command| !command.name.is_empty())
            .map(|command| command.name.clone())
            .collect();
        let mut quick_pairs: HashSet<(String, String)> = destination
            .quick_commands
            .iter()
            .map(|command| (command.name.clone(), command.command.clone()))
            .collect();
        for command in &self.data.quick_commands {
            if !command.name.is_empty() && quick_names.contains(&command.name) {
                continue;
            }
            if !quick_pairs.insert((command.name.clone(), command.command.clone())) {
                continue;
            }
            if !command.name.is_empty() {
                quick_names.insert(command.name.clone());
            }
            destination.quick_commands.push(command.clone());
        }

        let mut history: HashSet<String> = destination.history.iter().cloned().collect();
        for command in &self.data.history {
            if history.insert(command.clone()) {
                destination.history.push(command.clone());
            }
        }

        for (key, value) in &self.data.imported {
            if !destination.imported.contains_key(key) {
                destination.imported.insert(key.clone(), value.clone());
            }
        }
    }
}

/// Locate an uncompressed legacy profile directory, based only on file
/// existence. `read_import` also accepts a full-data JSON backup path.
pub fn legacy_source() -> Option<PathBuf> {
    let mut roots = Vec::new();
    if let Some(path) = std::env::var_os("DATA_PATH").filter(|path| !path.is_empty()) {
        let root = PathBuf::from(path);
        if [
            root.clone(),
            root.join("users/default_user"),
            root.join("default_user"),
        ]
        .iter()
        .any(|path| has_legacy_files(path))
        {
            return Some(root);
        }
    }
    if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME") {
        let path = PathBuf::from(xdg);
        if path.is_absolute() {
            roots.push(path);
        }
    }
    #[cfg(windows)]
    {
        if let Some(appdata) = std::env::var_os("APPDATA") {
            let path = PathBuf::from(appdata);
            if path.is_absolute() {
                roots.push(path);
            }
        }
        if let Some(home) = std::env::var_os("USERPROFILE") {
            let path = PathBuf::from(home);
            if path.is_absolute() {
                roots.push(path.join(".config"));
            }
        }
    }
    #[cfg(not(windows))]
    if let Some(home) = std::env::var_os("HOME") {
        let path = PathBuf::from(home);
        if !path.as_os_str().is_empty() {
            roots.push(path.join(".config"));
        }
    }

    let mut seen = BTreeSet::new();
    for root in roots {
        for brand in ["misaki", "electerm"] {
            let base = root.join(brand);
            for candidate in [base.clone(), base.join("users").join("default_user")] {
                if !seen.insert(candidate.clone()) {
                    continue;
                }
                if has_legacy_files(&candidate) {
                    return Some(candidate);
                }
            }
        }
        if has_legacy_files(&root) {
            return Some(root);
        }
    }
    None
}

/// Read a legacy source without modifying it.
///
/// `path` may be a full-data JSON backup, a bookmarks-only JSON file, or a
/// legacy profile directory containing the read-only SQLite databases. A
/// top-level `gcm:` payload (the old sync encryption format) is accepted with
/// `password`. OS-safe-storage encrypted credentials are rejected with an
/// actionable error rather than skipped.
pub fn read_import(path: &Path, password: Option<&str>) -> Result<Import> {
    let meta =
        fs::metadata(path).with_context(|| format!("无法访问旧版数据 {}", path.display()))?;
    if meta.is_dir() {
        return import_sqlite_directory(path);
    }
    if !meta.is_file() {
        bail!("旧版数据路径不是普通文件或目录：{}", path.display());
    }

    let bytes = read_limited(path, MAX_IMPORT_BYTES)?;
    let mut text = Zeroizing::new(
        String::from_utf8(bytes)
            .with_context(|| format!("旧版文件不是 UTF-8 文本：{}", path.display()))?,
    );
    if text.starts_with('\u{feff}') {
        text.drain(..'\u{feff}'.len_utf8());
    }
    let text = text.trim();
    if text.is_empty() {
        bail!("旧版文件为空：{}", path.display());
    }

    let mut warnings = Vec::new();
    let value = if text.starts_with("gcm:") {
        let plain = decrypt_legacy_gcm(text, password)?;
        warnings.push("已验证并解密备份。".to_string());
        serde_json::from_slice::<Value>(&plain).context("解密后的旧版 gcm 内容不是有效 JSON")?
    } else {
        serde_json::from_str::<Value>(text).with_context(|| {
            format!(
                "旧版文件不是有效 JSON：{}（若这是旧版加密同步数据，文件内容应以 gcm: 开头并需要密码）",
                path.display()
            )
        })?
    };

    if let Some(version) = value.get("misakiNativeBackup") {
        if !text.starts_with("gcm:") || version.as_u64() != Some(1) {
            bail!("无法识别 Misaki Native 备份格式");
        }
        let data = serde_json::from_value(value.get("data").context("备份缺少工作区数据")?.clone())
            .context("备份工作区数据无效")?;
        return Ok(Import {
            data,
            warnings: Vec::new(),
            has_settings: true,
            native_backup: true,
        });
    }
    import_value(value, warnings, "备份文件")
}

pub fn export_backup(path: &Path, data: &WorkspaceData, password: &str) -> Result<()> {
    #[derive(Serialize)]
    struct Backup<'a> {
        #[serde(rename = "misakiNativeBackup")]
        version: u32,
        data: &'a WorkspaceData,
    }
    anyhow::ensure!(password.chars().count() >= 10, "备份密码至少需要 10 个字符");
    let plain = Zeroizing::new(serde_json::to_vec(&Backup { version: 1, data })?);
    anyhow::ensure!(
        plain.len() < (MAX_IMPORT_BYTES / 2 - 128) as usize,
        "备份数据超过导入大小上限"
    );
    let mut salt = [0; 16];
    let mut nonce = [0; NONCE_LEN];
    let mut tag = [0; TAG_LEN];
    rand_bytes(&mut salt)?;
    rand_bytes(&mut nonce)?;
    let key = derive_backup_key(password, &salt)?;
    let ciphertext = openssl::symm::encrypt_aead(
        Cipher::aes_256_gcm(),
        &key[..],
        Some(&nonce),
        &[],
        &plain,
        &mut tag,
    )?;
    let envelope = format!(
        "gcm:{}:{}:{}:{}",
        hex_encode(&nonce),
        hex_encode(&salt),
        hex_encode(&tag),
        hex_encode(&ciphertext)
    );
    let mut file = private_tempfile(parent_dir(path))?;
    file.write_all(envelope.as_bytes())
        .context("无法写入加密备份")?;
    file.as_file().sync_all().context("无法同步加密备份")?;
    file.persist_noclobber(path)
        .map_err(|err| anyhow!("无法保存备份 {}：{}", path.display(), err.error))?;
    sync_dir(parent_dir(path));
    Ok(())
}

fn migrate_profile(legacy: &Path, primary: &Path) -> Result<()> {
    fs::create_dir_all(primary)
        .with_context(|| format!("无法创建配置目录 {}", primary.display()))?;
    set_mode(primary, 0o700).ok();
    for name in [PROFILE_FILE, KEY_FILE] {
        let source = legacy.join(name);
        if !source.exists() {
            bail!("旧配置缺少 {}", source.display());
        }
        let meta = fs::symlink_metadata(&source)
            .with_context(|| format!("无法检查 {}", source.display()))?;
        if !meta.is_file() {
            bail!("旧配置中的 {} 不是普通文件", source.display());
        }
        check_not_reparse(&source)?;
        check_owner(&meta, &source)?;
        let target = primary.join(name);
        fs::copy(&source, &target).with_context(|| format!("无法迁移 {}", source.display()))?;
        set_mode(&target, 0o600).ok();
    }
    Ok(())
}

#[cfg(windows)]
fn config_home() -> Option<PathBuf> {
    // An explicit XDG override is honoured on every platform.
    if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME") {
        let path = PathBuf::from(xdg);
        if path.is_absolute() {
            return Some(path);
        }
    }
    if let Some(appdata) = std::env::var_os("APPDATA") {
        let path = PathBuf::from(appdata);
        if path.is_absolute() {
            return Some(path);
        }
    }
    std::env::var_os("USERPROFILE")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .map(|home| home.join("AppData").join("Roaming"))
}

#[cfg(not(windows))]
fn config_home() -> Option<PathBuf> {
    if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME") {
        let path = PathBuf::from(xdg);
        if path.is_absolute() {
            return Some(path);
        }
    }
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|path| !path.as_os_str().is_empty())
        .map(|home| home.join(".config"))
}

fn looks_like_data_file(path: &Path) -> bool {
    path.is_file()
        || path
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("json"))
}

fn parent_dir(path: &Path) -> &Path {
    path.parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

fn has_legacy_files(directory: &Path) -> bool {
    [
        "misaki.db",
        "misaki_data.db",
        "electerm.db",
        "electerm_data.db",
        "misaki.bookmarks.nedb",
        "misaki.profiles.nedb",
        "misaki.data.nedb",
        "electerm.bookmarks.nedb",
        "electerm.profiles.nedb",
        "electerm.data.nedb",
    ]
    .iter()
    .any(|name| directory.join(name).is_file())
}

#[cfg(unix)]
fn check_owner(meta: &fs::Metadata, path: &Path) -> Result<()> {
    let euid = unsafe { libc::geteuid() };
    if meta.uid() != euid {
        bail!(
            "{} 不属于当前用户（uid {} != {}）；拒绝使用",
            path.display(),
            meta.uid(),
            euid
        );
    }
    Ok(())
}

#[cfg(unix)]
fn set_mode(path: &Path, mode: u32) -> Result<()> {
    fs::set_permissions(path, fs::Permissions::from_mode(mode))
        .with_context(|| format!("无法设置权限 {}", path.display()))
}

#[cfg(unix)]
fn sync_dir(directory: &Path) {
    if let Ok(dir) = fs::File::open(directory) {
        let _ = dir.sync_all();
    }
}

#[cfg(unix)]
fn check_not_reparse(_path: &Path) -> Result<()> {
    Ok(())
}

#[cfg(unix)]
fn valid_stored_key_length(length: u64) -> bool {
    length == KEY_LEN as u64
}

#[cfg(windows)]
const DPAPI_KEY_MAGIC: &[u8] = b"miter-dpapi-key-v1\0";
#[cfg(windows)]
const KEY_ENTROPY: &[u8] = b"misaki-native-profile-key:v1";
#[cfg(windows)]
const MAX_STORED_KEY_BYTES: u64 = 64 * 1024;
#[cfg(windows)]
const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;

#[cfg(windows)]
fn wide_path(path: &Path) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    path.as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

#[cfg(windows)]
fn check_not_reparse(path: &Path) -> Result<()> {
    use std::os::windows::fs::MetadataExt;
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => {
            return Err(err).with_context(|| format!("无法检查 {}", path.display()));
        }
    };
    if meta.file_type().is_symlink() || meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        bail!("{} 是符号链接或重解析点；拒绝使用", path.display());
    }
    Ok(())
}

#[cfg(windows)]
fn valid_stored_key_length(length: u64) -> bool {
    length > DPAPI_KEY_MAGIC.len() as u64 && length <= MAX_STORED_KEY_BYTES
}

#[cfg(windows)]
fn current_user_sid() -> Result<Vec<usize>> {
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::Security::{GetTokenInformation, TOKEN_QUERY, TokenUser};
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    unsafe {
        let mut token: HANDLE = std::ptr::null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
            bail!(
                "无法打开当前 Windows 用户令牌：{}",
                std::io::Error::last_os_error()
            );
        }
        let mut needed = 0u32;
        let _ = GetTokenInformation(token, TokenUser, std::ptr::null_mut(), 0, &mut needed);
        if needed == 0 {
            let error = std::io::Error::last_os_error();
            CloseHandle(token);
            bail!("无法确定当前 Windows 用户 SID：{error}");
        }
        let words = (needed as usize).div_ceil(std::mem::size_of::<usize>());
        let mut buffer = vec![0usize; words];
        if GetTokenInformation(
            token,
            TokenUser,
            buffer.as_mut_ptr().cast(),
            needed,
            &mut needed,
        ) == 0
        {
            let error = std::io::Error::last_os_error();
            CloseHandle(token);
            bail!("无法读取当前 Windows 用户 SID：{error}");
        }
        CloseHandle(token);
        Ok(buffer)
    }
}

#[cfg(windows)]
fn token_user_sid(buffer: &[usize]) -> windows_sys::Win32::Security::PSID {
    use windows_sys::Win32::Security::TOKEN_USER;
    unsafe { (*(buffer.as_ptr() as *const TOKEN_USER)).User.Sid }
}

#[cfg(windows)]
fn check_owner(_meta: &fs::Metadata, path: &Path) -> Result<()> {
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Authorization::GetNamedSecurityInfoW;
    use windows_sys::Win32::Security::{
        EqualSid, OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID,
    };

    check_not_reparse(path)?;
    let user = current_user_sid()?;
    let user_sid = token_user_sid(&user);
    let mut owner: PSID = std::ptr::null_mut();
    let mut descriptor: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
    let status = unsafe {
        GetNamedSecurityInfoW(
            wide_path(path).as_ptr(),
            1, // SE_FILE_OBJECT
            OWNER_SECURITY_INFORMATION,
            &mut owner,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut descriptor,
        )
    };
    if status != 0 {
        bail!(
            "无法读取 {} 的所有者：{}",
            path.display(),
            std::io::Error::from_raw_os_error(status as i32)
        );
    }
    let owned_by_user = unsafe { EqualSid(owner, user_sid) } != 0;
    unsafe {
        LocalFree(descriptor as *mut std::ffi::c_void);
    }
    if !owned_by_user {
        bail!("{} 不属于当前 Windows 用户；拒绝使用", path.display());
    }
    Ok(())
}

#[cfg(windows)]
fn set_mode(path: &Path, _mode: u32) -> Result<()> {
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Authorization::{
        EXPLICIT_ACCESS_W, GRANT_ACCESS, NO_MULTIPLE_TRUSTEE, SetEntriesInAclW,
        SetNamedSecurityInfoW, TRUSTEE_IS_SID, TRUSTEE_IS_USER, TRUSTEE_W,
    };
    use windows_sys::Win32::Security::{
        ACL, DACL_SECURITY_INFORMATION, NO_INHERITANCE, PROTECTED_DACL_SECURITY_INFORMATION,
        SUB_CONTAINERS_AND_OBJECTS_INHERIT,
    };
    use windows_sys::Win32::Storage::FileSystem::FILE_ALL_ACCESS;

    let is_directory = fs::symlink_metadata(path)
        .map(|meta| meta.is_dir())
        .unwrap_or(false);
    let user = current_user_sid()?;
    let sid = token_user_sid(&user);
    let entry = EXPLICIT_ACCESS_W {
        grfAccessPermissions: FILE_ALL_ACCESS,
        grfAccessMode: GRANT_ACCESS,
        grfInheritance: if is_directory {
            SUB_CONTAINERS_AND_OBJECTS_INHERIT
        } else {
            NO_INHERITANCE
        },
        Trustee: TRUSTEE_W {
            pMultipleTrustee: std::ptr::null_mut(),
            MultipleTrusteeOperation: NO_MULTIPLE_TRUSTEE,
            TrusteeForm: TRUSTEE_IS_SID,
            TrusteeType: TRUSTEE_IS_USER,
            ptstrName: sid.cast(),
        },
    };
    let mut acl: *mut ACL = std::ptr::null_mut();
    let status = unsafe { SetEntriesInAclW(1, &entry, std::ptr::null(), &mut acl) };
    if status != 0 {
        bail!(
            "无法为 {} 构造访问控制列表：{}",
            path.display(),
            std::io::Error::from_raw_os_error(status as i32)
        );
    }
    let status = unsafe {
        SetNamedSecurityInfoW(
            wide_path(path).as_ptr(),
            1, // SE_FILE_OBJECT
            DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            acl,
            std::ptr::null_mut(),
        )
    };
    unsafe {
        LocalFree(acl as *mut std::ffi::c_void);
    }
    if status != 0 {
        bail!(
            "无法设置 {} 的访问权限：{}",
            path.display(),
            std::io::Error::from_raw_os_error(status as i32)
        );
    }
    Ok(())
}

#[cfg(windows)]
fn sync_dir(_directory: &Path) {}

#[cfg(windows)]
fn encode_stored_key(key: &[u8]) -> Result<Zeroizing<Vec<u8>>> {
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Cryptography::{
        CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData,
    };

    if key.len() != KEY_LEN {
        bail!("加密密钥长度无效");
    }
    let input = CRYPT_INTEGER_BLOB {
        cbData: key.len() as u32,
        pbData: key.as_ptr() as *mut u8,
    };
    let entropy = CRYPT_INTEGER_BLOB {
        cbData: KEY_ENTROPY.len() as u32,
        pbData: KEY_ENTROPY.as_ptr() as *mut u8,
    };
    let mut output = CRYPT_INTEGER_BLOB {
        cbData: 0,
        pbData: std::ptr::null_mut(),
    };
    let ok = unsafe {
        CryptProtectData(
            &input,
            std::ptr::null(),
            &entropy,
            std::ptr::null(),
            std::ptr::null(),
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut output,
        )
    };
    if ok == 0 {
        bail!(
            "无法使用 Windows DPAPI 保护配置密钥：{}",
            std::io::Error::last_os_error()
        );
    }
    if output.pbData.is_null() {
        bail!("Windows DPAPI 未返回受保护的密钥");
    }
    let mut stored = Zeroizing::new(Vec::with_capacity(
        DPAPI_KEY_MAGIC.len() + output.cbData as usize,
    ));
    stored.extend_from_slice(DPAPI_KEY_MAGIC);
    stored.extend_from_slice(unsafe {
        std::slice::from_raw_parts(output.pbData, output.cbData as usize)
    });
    unsafe {
        LocalFree(output.pbData as *mut std::ffi::c_void);
    }
    Ok(stored)
}

#[cfg(windows)]
fn decode_stored_key(bytes: &[u8], path: &Path) -> Result<Zeroizing<Vec<u8>>> {
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Cryptography::{
        CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptUnprotectData,
    };

    let Some(blob) = bytes.strip_prefix(DPAPI_KEY_MAGIC) else {
        bail!(
            "密钥文件不是 Windows 本机保护的格式：{}；请使用加密导出/导入迁移配置",
            path.display()
        );
    };
    let input = CRYPT_INTEGER_BLOB {
        cbData: blob.len() as u32,
        pbData: blob.as_ptr() as *mut u8,
    };
    let entropy = CRYPT_INTEGER_BLOB {
        cbData: KEY_ENTROPY.len() as u32,
        pbData: KEY_ENTROPY.as_ptr() as *mut u8,
    };
    let mut output = CRYPT_INTEGER_BLOB {
        cbData: 0,
        pbData: std::ptr::null_mut(),
    };
    let mut description = std::ptr::null_mut();
    let ok = unsafe {
        CryptUnprotectData(
            &input,
            &mut description,
            &entropy,
            std::ptr::null(),
            std::ptr::null(),
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut output,
        )
    };
    if !description.is_null() {
        unsafe {
            LocalFree(description as *mut std::ffi::c_void);
        }
    }
    if ok == 0 {
        bail!(
            "无法用当前 Windows 用户解密密钥 {}：{}",
            path.display(),
            std::io::Error::last_os_error()
        );
    }
    if output.pbData.is_null() {
        bail!("Windows DPAPI 未返回解密的密钥");
    }
    let key = Zeroizing::new(unsafe {
        std::slice::from_raw_parts(output.pbData, output.cbData as usize).to_vec()
    });
    unsafe {
        LocalFree(output.pbData as *mut std::ffi::c_void);
    }
    if key.len() != KEY_LEN {
        bail!("密钥文件长度无效：{}", path.display());
    }
    Ok(key)
}

fn private_tempfile(directory: &Path) -> Result<NamedTempFile> {
    let tmp = Builder::new()
        .prefix(".misaki-profile-")
        .tempfile_in(directory)
        .with_context(|| format!("无法在 {} 创建临时文件", directory.display()))?;
    set_mode(tmp.path(), 0o600)?;
    Ok(tmp)
}

fn atomic_write(path: &Path, bytes: &[u8]) -> Result<()> {
    let directory = parent_dir(path);
    let mut tmp = private_tempfile(directory)?;
    tmp.write_all(bytes).context("无法写入临时配置文件")?;
    tmp.as_file().sync_all().context("无法同步临时配置文件")?;
    tmp.persist(path)
        .map_err(|err| anyhow!("无法原子替换配置文件 {}：{}", path.display(), err.error))?;
    sync_dir(directory);
    Ok(())
}

fn read_limited(path: &Path, limit: u64) -> Result<Vec<u8>> {
    let meta =
        fs::metadata(path).with_context(|| format!("无法读取文件信息 {}", path.display()))?;
    if meta.len() > limit {
        bail!(
            "文件过大（上限 {} MiB）：{}",
            limit / 1024 / 1024,
            path.display()
        );
    }
    let bytes = fs::read(path).with_context(|| format!("无法读取 {}", path.display()))?;
    if bytes.len() as u64 > limit {
        bail!("文件在读取期间变大，已拒绝：{}", path.display());
    }
    Ok(bytes)
}

#[derive(Serialize, Deserialize)]
struct Envelope {
    format: String,
    version: u32,
    cipher: String,
    nonce: String,
    tag: String,
    ciphertext: String,
}

fn encrypt_envelope(plain: &[u8], key: &[u8]) -> Result<String> {
    if key.len() != KEY_LEN {
        bail!("加密密钥长度无效");
    }
    let mut nonce = [0u8; NONCE_LEN];
    rand_bytes(&mut nonce).context("无法生成随机 IV")?;

    let cipher = Cipher::aes_256_gcm();
    let mut crypter =
        Crypter::new(cipher, Mode::Encrypt, key, Some(&nonce)).context("无法初始化加密")?;
    crypter.aad_update(AAD).context("无法设置加密附加数据")?;
    let mut ciphertext = vec![0u8; plain.len() + cipher.block_size()];
    let mut written = crypter.update(plain, &mut ciphertext)?;
    written += crypter.finalize(&mut ciphertext[written..])?;
    ciphertext.truncate(written);
    let mut tag = [0u8; TAG_LEN];
    crypter.get_tag(&mut tag).context("无法获取认证标签")?;

    let envelope = Envelope {
        format: ENVELOPE_FORMAT.to_string(),
        version: ENVELOPE_VERSION,
        cipher: ENVELOPE_CIPHER.to_string(),
        nonce: hex_encode(&nonce),
        tag: hex_encode(&tag),
        ciphertext: hex_encode(&ciphertext),
    };
    serde_json::to_string(&envelope).context("无法序列化加密配置")
}

fn decrypt_envelope(value: &Value, key: &[u8]) -> Result<Zeroizing<Vec<u8>>> {
    let envelope: Envelope =
        serde_json::from_value(value.clone()).context("加密配置的头部字段不完整")?;
    if envelope.format != ENVELOPE_FORMAT {
        bail!("不支持的配置格式：{}", envelope.format);
    }
    if envelope.version != ENVELOPE_VERSION {
        bail!("不支持的配置版本：{}", envelope.version);
    }
    if envelope.cipher != ENVELOPE_CIPHER {
        bail!("不支持的配置加密算法：{}", envelope.cipher);
    }
    if key.len() != KEY_LEN {
        bail!("加密密钥长度无效");
    }

    let nonce = hex_decode(&envelope.nonce, "nonce")?;
    let tag = hex_decode(&envelope.tag, "认证标签")?;
    let ciphertext = hex_decode(&envelope.ciphertext, "密文")?;
    if nonce.len() != NONCE_LEN {
        bail!("配置 IV 长度无效");
    }
    if tag.len() != TAG_LEN {
        bail!("配置认证标签长度无效");
    }

    let cipher = Cipher::aes_256_gcm();
    let mut crypter =
        Crypter::new(cipher, Mode::Decrypt, key, Some(&nonce)).context("无法初始化解密")?;
    crypter.set_tag(&tag).context("配置认证标签无效")?;
    crypter.aad_update(AAD).context("无法设置解密附加数据")?;
    let mut plain = Zeroizing::new(vec![0u8; ciphertext.len() + cipher.block_size()]);
    let mut written = crypter.update(&ciphertext, &mut plain)?;
    written += match crypter.finalize(&mut plain[written..]) {
        Ok(written) => written,
        Err(_) => bail!("配置数据校验失败：文件被篡改或密钥不匹配"),
    };
    plain.truncate(written);
    Ok(plain)
}

fn decrypt_legacy_gcm(text: &str, password: Option<&str>) -> Result<Zeroizing<Vec<u8>>> {
    let password = password
        .filter(|value| !value.is_empty())
        .ok_or_else(|| anyhow!("旧版 gcm 备份需要密码；请提供旧版同步密码后重试"))?;
    let rest = text
        .strip_prefix("gcm:")
        .ok_or_else(|| anyhow!("不是旧版 gcm 格式"))?;
    let parts: Vec<&str> = rest.split(':').collect();
    if parts.len() != 4 {
        bail!("旧版 gcm 数据格式无效：应为 gcm:iv:salt:tag:ciphertext");
    }
    let iv = hex_decode(parts[0], "gcm iv")?;
    let salt = hex_decode(parts[1], "gcm salt")?;
    let tag = hex_decode(parts[2], "gcm 认证标签")?;
    let ciphertext = hex_decode(parts[3], "gcm 密文")?;
    if iv.len() != NONCE_LEN || salt.len() != 16 || tag.len() != TAG_LEN {
        bail!("旧版 gcm 数据长度无效");
    }

    let key = derive_backup_key(password, &salt)?;

    let cipher = Cipher::aes_256_gcm();
    let mut crypter = Crypter::new(cipher, Mode::Decrypt, &key[..], Some(&iv))
        .context("无法初始化旧版 gcm 解密")?;
    crypter.set_tag(&tag).context("旧版 gcm 认证标签无效")?;
    let mut plain = Zeroizing::new(vec![0u8; ciphertext.len() + cipher.block_size()]);
    let mut written = crypter.update(&ciphertext, &mut plain)?;
    written += match crypter.finalize(&mut plain[written..]) {
        Ok(written) => written,
        Err(_) => bail!("旧版 gcm 备份密码错误，或数据已被篡改"),
    };
    plain.truncate(written);
    Ok(plain)
}

fn derive_backup_key(password: &str, salt: &[u8]) -> Result<Zeroizing<[u8; KEY_LEN]>> {
    let mut key = Zeroizing::new([0u8; KEY_LEN]);
    scrypt(
        password.as_bytes(),
        salt,
        LEGACY_GCM_N,
        LEGACY_GCM_R,
        LEGACY_GCM_P,
        LEGACY_GCM_MAXMEM,
        &mut key[..],
    )
    .context("无法派生备份加密密钥")?;
    Ok(key)
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}

fn hex_decode(text: &str, label: &str) -> Result<Vec<u8>> {
    if text.len() % 2 != 0 {
        bail!("{label} 十六进制长度无效");
    }
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len() / 2);
    for pair in bytes.chunks_exact(2) {
        let hi = hex_value(pair[0]).ok_or_else(|| anyhow!("{label} 含非十六进制字符"))?;
        let lo = hex_value(pair[1]).ok_or_else(|| anyhow!("{label} 含非十六进制字符"))?;
        out.push((hi << 4) | lo);
    }
    Ok(out)
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn import_value(value: Value, mut warnings: Vec<String>, source: &str) -> Result<Import> {
    match value {
        Value::Array(items) => {
            warnings.push("该文件仅包含书签，未包含设置。".to_string());
            let mut docs = BTreeMap::new();
            docs.insert("bookmarks".to_string(), Value::Array(items));
            import_documents(docs, warnings, source)
        }
        Value::Object(mut object) => {
            let config_object = object.get("config").map(Value::is_object).unwrap_or(false);
            if !config_object && looks_like_bookmark(&object) {
                let mut docs = BTreeMap::new();
                docs.insert(
                    "bookmarks".to_string(),
                    Value::Array(vec![Value::Object(object)]),
                );
                warnings.push("该文件只包含一个书签，未包含设置。".to_string());
                return import_documents(docs, warnings, source);
            }

            let recognized = config_object
                || object.contains_key("bookmarks")
                || object.contains_key("bookmarkGroups")
                || [
                    "profiles",
                    "quickCommands",
                    "terminalThemes",
                    "addressBookmarks",
                    "workspaces",
                    "triggers",
                    "aiConfigs",
                    "history",
                ]
                .iter()
                .any(|key| object.contains_key(*key));
            if !recognized {
                bail!("不支持的文件结构：需要完整备份对象、书签数组或单个书签对象");
            }
            if !object.contains_key("bookmarks") {
                warnings.push("该文件没有书签数组。".to_string());
            }
            import_documents(
                std::mem::take(&mut object).into_iter().collect(),
                warnings,
                source,
            )
        }
        _ => bail!("不支持的文件结构：顶层必须是对象或数组"),
    }
}

fn looks_like_bookmark(object: &Map<String, Value>) -> bool {
    object.contains_key("host")
        || object.contains_key("path")
        || object.contains_key("url")
        || (object.get("type").and_then(Value::as_str).is_some()
            && (object.contains_key("id") || object.contains_key("title")))
}

fn import_documents(
    mut docs: BTreeMap<String, Value>,
    mut warnings: Vec<String>,
    source: &str,
) -> Result<Import> {
    let mut data = WorkspaceData::initial();
    let mut has_settings = false;

    let raw_bookmarks = docs.remove("bookmarks");
    let raw_groups = docs.remove("bookmarkGroups");
    let raw_profiles = docs.remove("profiles");
    let raw_quick_commands = docs.remove("quickCommands");
    let raw_history = docs.remove("history");
    let raw_terminal_history = docs.remove("terminalCommandHistory");
    let raw_config = docs.remove("config");

    let bookmark_values = match raw_bookmarks {
        Some(Value::Array(items)) => items,
        Some(Value::Null) | None => Vec::new(),
        Some(other) => {
            warnings.push("bookmarks 字段不是数组，已原样保留到未迁移数据。".to_string());
            data.imported.insert("bookmarks".to_string(), other);
            Vec::new()
        }
    };
    let group_values = array_or_warn(raw_groups.clone(), "bookmarkGroups", &mut warnings);
    let profile_values = array_or_warn(raw_profiles.clone(), "profiles", &mut warnings);
    let quick_values = array_or_warn(raw_quick_commands.clone(), "quickCommands", &mut warnings);
    let history_values = array_or_warn(raw_history.clone(), "history", &mut warnings);
    let terminal_values = array_or_warn(
        raw_terminal_history.clone(),
        "terminalCommandHistory",
        &mut warnings,
    );

    if let Some(config) = raw_config {
        if let Value::Object(config) = &config {
            has_settings = true;
            translate_settings(&mut data, config);
            report_unported_settings(config, &mut warnings);
            let (mut clean, stripped) = sanitize_config(config);
            // Migrate the URL before removing discarded legacy secret keys, so
            // importing into a workspace cannot lose authentication fields.
            if config.contains_key("proxy") || config.contains_key("proxyIp") {
                clean["proxy"] = Value::String(data.proxy.clone());
            }
            if !stripped.is_empty() {
                warnings.push(format!(
                    "为保护凭据，未保留旧版运行时/同步密钥字段：{}。",
                    stripped.join("、")
                ));
            }
            data.imported.insert("config".to_string(), clean);
        } else if config.is_null() {
            // Nothing to import.
        } else {
            warnings.push("config 不是对象，已保留到未迁移数据。".to_string());
            data.imported.insert("config".to_string(), config);
        }
    }

    if let Some(raw) = raw_groups {
        data.imported.insert("bookmarkGroups".to_string(), raw);
    }
    if let Some(raw) = raw_quick_commands {
        data.imported.insert("quickCommands".to_string(), raw);
    }
    if let Some(raw) = raw_profiles {
        data.imported.insert("profiles".to_string(), raw);
    }
    if let Some(raw) = raw_history {
        data.imported.insert("history".to_string(), raw);
    }
    if let Some(raw) = raw_terminal_history {
        data.imported
            .insert("terminalCommandHistory".to_string(), raw);
    }

    for (key, value) in docs {
        if !value.is_null() {
            data.imported.insert(key, value);
        }
    }

    if let Some((found, count)) = scan_encrypted_credentials(&bookmark_values, &profile_values) {
        bail!(
            "旧版备份中的凭据字段（{}，共 {} 处）仍是系统安全存储加密值，无法解密。请打开旧版应用并导出完整 JSON 备份；不会静默跳过或清空凭据。",
            found.join("、"),
            count
        );
    }

    let groups = parse_groups(&group_values, &mut warnings);
    let profiles = parse_profiles(&profile_values, &mut warnings);
    let memberships = build_memberships(&groups, &bookmark_values, &mut warnings);

    let mut bookmarks = Vec::new();
    let mut unparsed_bookmarks = Vec::new();
    for value in bookmark_values {
        match bookmark_from_value(value) {
            Ok(mut bookmark) => {
                apply_group(&mut bookmark, &groups, &memberships, &mut warnings);
                apply_profile(&mut bookmark, &profiles, &mut warnings);
                bookmarks.push(bookmark);
            }
            Err((raw, message)) => {
                warnings.push(format!("跳过一个无效书签：{message}"));
                unparsed_bookmarks.push(raw);
            }
        }
    }
    if !unparsed_bookmarks.is_empty() {
        data.imported.insert(
            "unparsedBookmarks".to_string(),
            Value::Array(unparsed_bookmarks),
        );
    }

    let mut quick_commands: Vec<QuickCommand> = Vec::new();
    for value in &quick_values {
        match quick_command_from_value(value) {
            Ok(command) => {
                if !quick_commands.iter().any(|existing| {
                    existing.name == command.name && existing.command == command.command
                }) {
                    quick_commands.push(command);
                }
            }
            Err(message) => warnings.push(format!("跳过一个无效快捷命令：{message}")),
        }
    }

    data.history = extract_history(&history_values, &terminal_values);
    data.bookmarks = bookmarks;
    data.quick_commands = quick_commands;

    report_unsupported_kinds(&data.bookmarks, &mut warnings);
    warnings.push(format!(
        "{}：导入 {} 个书签、{} 个分组、{} 个认证配置、{} 条快捷命令、{} 条历史命令。",
        source,
        data.bookmarks.len(),
        groups.len(),
        profiles.len(),
        data.quick_commands.len(),
        data.history.len()
    ));

    Ok(Import {
        data,
        warnings,
        has_settings,
        native_backup: false,
    })
}

fn array_or_warn(value: Option<Value>, key: &str, warnings: &mut Vec<String>) -> Vec<Value> {
    match value {
        Some(Value::Array(items)) => items,
        Some(Value::Null) | None => Vec::new(),
        Some(_) => {
            warnings.push(format!("{key} 字段不是数组，已原样保留到未迁移数据。"));
            Vec::new()
        }
    }
}

fn parse_groups(values: &[Value], warnings: &mut Vec<String>) -> Vec<GroupInfo> {
    let mut groups = Vec::new();
    let mut seen = HashSet::new();
    for value in values {
        let Some(object) = value.as_object() else {
            warnings.push("跳过一个无效分组：不是对象。".to_string());
            continue;
        };
        let id = string_field(object, "id")
            .or_else(|| string_field(object, "_id"))
            .unwrap_or_default();
        if id.is_empty() {
            warnings.push("跳过一个没有 id 的分组。".to_string());
            continue;
        }
        if !seen.insert(id.clone()) {
            warnings.push(format!("分组 id 重复，已保留第一个：{id}"));
            continue;
        }
        let title = string_field(object, "title")
            .or_else(|| string_field(object, "name"))
            .filter(|title| !title.is_empty())
            .unwrap_or_else(|| id.clone());
        let parent = object
            .get("bookmarkGroupIds")
            .and_then(Value::as_array)
            .and_then(|parents| {
                parents
                    .iter()
                    .filter_map(Value::as_str)
                    .find(|parent| !parent.is_empty())
                    .map(str::to_owned)
            });
        let bookmark_ids = object
            .get("bookmarkIds")
            .and_then(Value::as_array)
            .map(|ids| {
                ids.iter()
                    .filter_map(Value::as_str)
                    .filter(|id| !id.is_empty())
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        groups.push(GroupInfo {
            id,
            title,
            parent,
            bookmark_ids,
        });
    }
    groups
}

fn parse_profiles(values: &[Value], warnings: &mut Vec<String>) -> HashMap<String, Value> {
    let mut profiles = HashMap::new();
    for value in values {
        let Some(object) = value.as_object() else {
            warnings.push("跳过一个无效认证配置：不是对象。".to_string());
            continue;
        };
        let id = string_field(object, "id")
            .or_else(|| string_field(object, "_id"))
            .unwrap_or_default();
        if id.is_empty() {
            warnings.push("跳过一个没有 id 的认证配置。".to_string());
            continue;
        }
        if profiles.insert(id.clone(), value.clone()).is_some() {
            warnings.push(format!("认证配置 id 重复，已保留后一个：{id}"));
        }
    }
    profiles
}

struct GroupInfo {
    id: String,
    title: String,
    parent: Option<String>,
    bookmark_ids: Vec<String>,
}

struct Memberships {
    by_bookmark: HashMap<String, Vec<String>>,
}

fn build_memberships(
    groups: &[GroupInfo],
    bookmarks: &[Value],
    warnings: &mut Vec<String>,
) -> Memberships {
    let ids: HashSet<String> = bookmarks
        .iter()
        .filter_map(|value| value.as_object())
        .filter_map(|object| string_field(object, "id").or_else(|| string_field(object, "_id")))
        .collect();
    let mut by_bookmark: HashMap<String, Vec<String>> = HashMap::new();
    let mut missing = 0usize;
    for group in groups {
        let mut local = HashSet::new();
        for bookmark_id in &group.bookmark_ids {
            if !local.insert(bookmark_id.clone()) {
                continue;
            }
            if !ids.contains(bookmark_id) {
                missing += 1;
            }
            by_bookmark
                .entry(bookmark_id.clone())
                .or_default()
                .push(group.id.clone());
        }
    }
    if missing > 0 {
        warnings.push(format!(
            "分组引用了 {missing} 个不存在的书签（可能来自不完整的备份）。"
        ));
    }
    Memberships { by_bookmark }
}

fn apply_group(
    bookmark: &mut Bookmark,
    groups: &[GroupInfo],
    memberships: &Memberships,
    warnings: &mut Vec<String>,
) {
    if bookmark.id.is_empty() {
        return;
    }
    let Some(group_ids) = memberships.by_bookmark.get(&bookmark.id) else {
        return;
    };
    if group_ids.len() > 1 {
        warnings.push(format!(
            "书签 {} 属于多个分组，仅保留第一个分组。",
            bookmark.label()
        ));
    }
    let group = group_index(groups, &group_ids[0]);
    if let Some(index) = group {
        let mut cycles = 0usize;
        let mut seen = HashSet::new();
        let path = group_path(groups, index, &mut seen, &mut cycles);
        if cycles > 0 {
            warnings.push(format!(
                "分组 {} 的父级存在循环引用，路径已被截断。",
                bookmark.label()
            ));
        }
        bookmark.group = path;
    }
}

fn group_index(groups: &[GroupInfo], id: &str) -> Option<usize> {
    groups.iter().position(|group| group.id == id)
}

fn group_path(
    groups: &[GroupInfo],
    index: usize,
    seen: &mut HashSet<String>,
    cycles: &mut usize,
) -> String {
    let group = &groups[index];
    if !seen.insert(group.id.clone()) {
        *cycles += 1;
        return "…".to_string();
    }
    let mut parts = Vec::new();
    if let Some(parent) = group.parent.as_deref() {
        if let Some(parent_index) = group_index(groups, parent) {
            parts.push(group_path(groups, parent_index, seen, cycles));
        }
    }
    parts.push(if group.title.is_empty() {
        group.id.clone()
    } else {
        group.title.clone()
    });
    parts.join(" / ")
}

fn apply_profile(
    bookmark: &mut Bookmark,
    profiles: &HashMap<String, Value>,
    warnings: &mut Vec<String>,
) {
    let profile_id = bookmark.profile.trim();
    if profile_id.is_empty() {
        return;
    }
    let Some(profile) = profiles.get(profile_id).and_then(Value::as_object) else {
        warnings.push(format!(
            "书签 {} 引用了不存在的认证配置 {profile_id}，已保留原有凭据。",
            bookmark.label()
        ));
        return;
    };

    let kind = bookmark.protocol().to_string();
    if matches!(kind.as_str(), "local" | "serial" | "web") {
        warnings.push(format!(
            "书签 {} 的 {kind} 类型不支持认证配置，未应用 {profile_id}。",
            bookmark.label()
        ));
        return;
    }

    if kind == "ssh" {
        let auth_type = bookmark
            .extra
            .get("authType")
            .and_then(Value::as_str)
            .unwrap_or("");
        if !auth_type.eq_ignore_ascii_case("profiles") {
            warnings.push(format!(
                "书签 {} 选择了认证配置 {profile_id}，但 authType 不是 profiles，未应用该配置。",
                bookmark.label()
            ));
            return;
        }
    }

    let nested_key = match kind.as_str() {
        "rdp" | "vnc" | "telnet" | "ftp" | "ftps" => Some(kind.as_str()),
        _ => None,
    };
    let source = if let Some(nested_key) = nested_key {
        match profile.get(nested_key).and_then(Value::as_object) {
            Some(nested) => nested,
            None => {
                warnings.push(format!(
                    "认证配置 {profile_id} 没有 {nested_key} 段，未应用。"
                ));
                return;
            }
        }
    } else {
        profile
    };

    let mut applied = 0usize;
    for (key, value) in source {
        if is_empty_json(value) {
            continue;
        }
        if matches!(
            key.as_str(),
            "id" | "_id"
                | "name"
                | "isDefault"
                | "type"
                | "authType"
                | "rdp"
                | "vnc"
                | "telnet"
                | "ftp"
                | "ssh"
                | "nativeRdp"
                | "title"
                | "host"
                | "port"
                | "description"
                | "path"
                | "url"
                | "group"
        ) {
            continue;
        }
        let changed = match key.as_str() {
            "username" => set_string(value, &mut bookmark.username),
            "user" => set_string(value, &mut bookmark.username),
            "password" => set_string(value, &mut bookmark.password),
            "privateKey" => set_string(value, &mut bookmark.private_key),
            "privateKeyPath" => set_string(value, &mut bookmark.private_key_path),
            "passphrase" => set_string(value, &mut bookmark.passphrase),
            "certificate" => set_string(value, &mut bookmark.certificate),
            "certificatePath" => set_string(value, &mut bookmark.certificate_path),
            "sshAgent" => set_string(value, &mut bookmark.ssh_agent),
            "useSshAgent" => set_option_bool(value, &mut bookmark.use_ssh_agent),
            "agentForward" => set_bool(value, &mut bookmark.agent_forward),
            "x11" => set_bool(value, &mut bookmark.x11),
            "domain" => set_string(value, &mut bookmark.domain),
            "viewOnly" => set_bool(value, &mut bookmark.view_only),
            _ => {
                bookmark.extra.insert(key.clone(), value.clone());
                true
            }
        };
        if changed {
            applied += 1;
        }
    }
    if applied == 0 {
        warnings.push(format!(
            "认证配置 {profile_id} 没有适用于 {kind} 的凭据，书签 {} 保持原样。",
            bookmark.label()
        ));
    }
}

fn is_empty_json(value: &Value) -> bool {
    match value {
        Value::Null => true,
        Value::String(text) => text.is_empty(),
        Value::Array(items) => items.is_empty(),
        Value::Object(map) => map.is_empty(),
        _ => false,
    }
}

fn set_string(value: &Value, target: &mut String) -> bool {
    let Some(text) = value.as_str() else {
        return false;
    };
    if text.is_empty() {
        return false;
    }
    *target = text.to_string();
    true
}

fn set_bool(value: &Value, target: &mut bool) -> bool {
    let Some(flag) = bool_value(value) else {
        return false;
    };
    *target = flag;
    true
}

fn set_option_bool(value: &Value, target: &mut Option<bool>) -> bool {
    let Some(flag) = bool_value(value) else {
        return false;
    };
    *target = Some(flag);
    true
}

fn bool_value(value: &Value) -> Option<bool> {
    match value {
        Value::Bool(flag) => Some(*flag),
        Value::Number(number) => match number.as_i64() {
            Some(0) => Some(false),
            Some(1) => Some(true),
            _ => None,
        },
        Value::String(text) => match text.trim().to_ascii_lowercase().as_str() {
            "true" | "1" | "yes" | "on" => Some(true),
            "false" | "0" | "no" | "off" => Some(false),
            _ => None,
        },
        _ => None,
    }
}

fn number_value(value: &Value) -> Option<f64> {
    match value {
        Value::Number(number) => number.as_f64(),
        Value::String(text) => text.trim().parse().ok(),
        _ => None,
    }
}

fn quick_command_from_value(value: &Value) -> std::result::Result<QuickCommand, String> {
    let object = value.as_object().ok_or_else(|| "不是对象".to_string())?;
    let name = string_field(object, "name").unwrap_or_default();
    let command = string_field(object, "command").unwrap_or_default();
    if command.trim().is_empty() {
        return Err("command 为空".to_string());
    }
    Ok(QuickCommand { name, command })
}

fn extract_history(history: &[Value], terminal_history: &[Value]) -> Vec<String> {
    let mut commands = Vec::new();
    let mut push = |command: &str| {
        let command = command.trim();
        if !command.is_empty() && !commands.iter().any(|existing| existing == command) {
            commands.push(command.to_string());
        }
    };

    for value in history {
        match value {
            Value::String(command) => push(command),
            Value::Object(object) => {
                if let Some(command) =
                    string_field(object, "cmd").or_else(|| string_field(object, "command"))
                {
                    push(&command);
                }
            }
            _ => {}
        }
    }

    let mut terminal: Vec<&Value> = terminal_history.iter().collect();
    terminal.sort_by_key(|value| {
        value
            .as_object()
            .and_then(|object| string_field(object, "lastUseTime"))
            .unwrap_or_default()
    });
    for value in terminal {
        if let Some(object) = value.as_object() {
            if let Some(command) =
                string_field(object, "cmd").or_else(|| string_field(object, "command"))
            {
                push(&command);
            }
        }
    }
    commands
}

fn bookmark_from_value(value: Value) -> std::result::Result<Bookmark, (Value, String)> {
    let Value::Object(mut map) = value else {
        return Err((value, "书签不是对象".to_string()));
    };
    map.retain(|_, value| !value.is_null());

    if map.contains_key("id") {
        map.remove("_id");
    } else if let Some(value) = map.remove("_id") {
        map.insert("id".to_string(), value);
    }
    if map.contains_key("type") {
        map.remove("kind");
    } else if let Some(value) = map.remove("kind") {
        map.insert("type".to_string(), value);
    }
    if map.contains_key("username") {
        map.remove("user");
    } else if let Some(value) = map.remove("user") {
        map.insert("username".to_string(), value);
    }

    for field in [
        "id",
        "type",
        "title",
        "description",
        "host",
        "username",
        "password",
        "privateKey",
        "privateKeyPath",
        "passphrase",
        "certificate",
        "certificatePath",
        "profile",
        "startDirectory",
        "startDirectoryLocal",
        "execLinux",
        "proxyJump",
        "proxyCommand",
        "sshAgent",
        "url",
        "path",
        "parity",
        "txLineEnding",
        "rxLineEnding",
        "domain",
        "group",
    ] {
        coerce_string(&mut map, field);
    }
    for (field, max) in [
        ("port", u16::MAX as u64),
        ("baudRate", u32::MAX as u64),
        ("dataBits", u8::MAX as u64),
        ("stopBits", u8::MAX as u64),
    ] {
        coerce_uint(&mut map, field, max);
    }
    for field in [
        "agentForward",
        "x11",
        "secure",
        "rtscts",
        "xon",
        "xoff",
        "viewOnly",
    ] {
        coerce_bool(&mut map, field);
    }
    for field in ["useSshAgent", "enableSsh", "enableSftp"] {
        coerce_optional_bool(&mut map, field);
    }
    coerce_string_array(&mut map, "execLinuxArgs");
    for field in ["sshTunnels", "connectionHoppings"] {
        coerce_value_array(&mut map, field);
    }

    let normalized = Value::Object(map);
    match serde_json::from_value::<Bookmark>(normalized.clone()) {
        Ok(mut bookmark) => {
            if bookmark.kind.is_empty() {
                bookmark.kind = "ssh".to_string();
            }
            Ok(bookmark)
        }
        Err(err) => Err((normalized, format!("书签字段无效：{err}"))),
    }
}

fn coerce_string(map: &mut Map<String, Value>, field: &str) {
    if let Some(value) = map.get(field) {
        match value {
            Value::String(_) => {}
            Value::Number(_) | Value::Bool(_) => {
                let text = match value {
                    Value::Number(number) => number.to_string(),
                    Value::Bool(flag) => flag.to_string(),
                    _ => unreachable!(),
                };
                map.insert(field.to_string(), Value::String(text));
            }
            _ => {
                map.remove(field);
            }
        }
    }
}

fn coerce_uint(map: &mut Map<String, Value>, field: &str, max: u64) {
    if let Some(value) = map.get(field) {
        let parsed = match value {
            Value::Number(number) => number.as_u64(),
            Value::String(text) => text.trim().parse::<u64>().ok(),
            _ => None,
        };
        match parsed.filter(|number| *number <= max) {
            Some(number) => {
                map.insert(field.to_string(), Value::Number(number.into()));
            }
            None => {
                map.remove(field);
            }
        }
    }
}

fn coerce_bool(map: &mut Map<String, Value>, field: &str) {
    if let Some(value) = map.get(field) {
        match bool_value(value) {
            Some(flag) => {
                map.insert(field.to_string(), Value::Bool(flag));
            }
            None => {
                map.remove(field);
            }
        }
    }
}

fn coerce_optional_bool(map: &mut Map<String, Value>, field: &str) {
    if let Some(value) = map.get(field) {
        match bool_value(value) {
            Some(flag) => {
                map.insert(field.to_string(), Value::Bool(flag));
            }
            None => {
                map.remove(field);
            }
        }
    }
}

fn coerce_string_array(map: &mut Map<String, Value>, field: &str) {
    if let Some(value) = map.get(field) {
        let Some(items) = value.as_array() else {
            map.remove(field);
            return;
        };
        let strings: Vec<Value> = items
            .iter()
            .filter_map(|item| match item {
                Value::String(text) => Some(Value::String(text.clone())),
                Value::Number(number) => Some(Value::String(number.to_string())),
                _ => None,
            })
            .collect();
        map.insert(field.to_string(), Value::Array(strings));
    }
}

fn coerce_value_array(map: &mut Map<String, Value>, field: &str) {
    if let Some(value) = map.get(field) {
        if !value.is_array() {
            map.remove(field);
        }
    }
}

fn string_field(object: &Map<String, Value>, field: &str) -> Option<String> {
    object.get(field).and_then(|value| match value {
        Value::String(text) => Some(text.clone()),
        Value::Number(number) => Some(number.to_string()),
        Value::Bool(flag) => Some(flag.to_string()),
        _ => None,
    })
}

fn bookmark_identity(bookmark: &Bookmark) -> String {
    format!(
        "{}|{}|{}|{}|{}|{}|{}|{}",
        bookmark.protocol(),
        bookmark.host.to_ascii_lowercase(),
        bookmark.effective_port(),
        bookmark.username,
        bookmark.path,
        bookmark.url,
        bookmark.start_directory_local,
        bookmark.title
    )
}

fn unique_legacy_id(identity: &str, used: &HashSet<String>) -> String {
    let mut hash = 0xcbf29ce484222325u64;
    for byte in identity.as_bytes() {
        hash ^= *byte as u64;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    let base = format!("legacy-{hash:016x}");
    if !used.contains(&base) {
        return base;
    }
    for suffix in 2u32.. {
        let candidate = format!("{base}-{suffix}");
        if !used.contains(&candidate) {
            return candidate;
        }
    }
    unreachable!("unbounded suffix search")
}

fn translate_settings(data: &mut WorkspaceData, config: &Map<String, Value>) {
    let appearance = &mut data.appearance;
    if let Some(value) = config.get("appBackgroundImagePath").and_then(Value::as_str) {
        appearance.wallpaper = value.to_string();
    }
    if let Some(value) = config.get("appBackgroundOpacity").and_then(number_value) {
        appearance.wallpaper_opacity = if value <= 1.0 {
            (value.clamp(0.0, 1.0) * 100.0).round() as u8
        } else {
            value.clamp(0.0, 100.0).round() as u8
        };
    }
    if let Some(value) = config.get("fontFamily").and_then(Value::as_str) {
        appearance.font = value.to_string();
    }
    if let Some(value) = config.get("fontSize").and_then(number_value) {
        appearance.font_size = value.round().clamp(1.0, 200.0) as u16;
    }
    if let Some(value) = config.get("scrollback").and_then(number_value) {
        appearance.scrollback = value.max(0.0).min(u32::MAX as f64) as u32;
    }
    if let Some(value) = config.get("cursorBlink").and_then(bool_value) {
        appearance.cursor_blink = value;
    }
    if let Some(value) = config.get("cursorStyle").and_then(Value::as_str) {
        appearance.cursor_shape = value.to_string();
    }
    if let Some(value) = config.get("theme").and_then(Value::as_str) {
        appearance.light = value.eq_ignore_ascii_case("defaultLight")
            || value.to_ascii_lowercase().contains("light");
    }
    if let Some(value) = config.get("execLinux").and_then(Value::as_str) {
        data.shell = value.to_string();
    }
    if let Some(items) = config.get("execLinuxArgs").and_then(Value::as_array) {
        data.shell_args = items
            .iter()
            .filter_map(|item| item.as_str().map(str::to_owned))
            .collect();
    }
    if let Some(value) = config.get("startDirectoryLocal").and_then(Value::as_str) {
        data.local_directory = value.to_string();
    }
    if let Some(value) = config
        .get("showHiddenFilesOnSftpStart")
        .and_then(bool_value)
    {
        data.show_hidden = value;
    }
    if let Some(value) = config.get("sshSftpSplitView").and_then(bool_value) {
        data.split_files = value;
    }
    if let Some(value) = config.get("initDefaultTabOnStart").and_then(bool_value) {
        data.auto_local = value;
    }
    if let Some(value) = config.get("restoreSessionOnStart").and_then(bool_value) {
        data.restore_tabs = value;
    }
    if let Some(items) = config.get("onStartSessions").and_then(Value::as_array) {
        data.startup_bookmarks = items
            .iter()
            .filter_map(Value::as_str)
            .filter(|id| !id.is_empty())
            .take(32)
            .map(str::to_owned)
            .collect();
    }
    if let Some(value) = config.get("enableGlobalProxy").and_then(bool_value) {
        data.enable_global_proxy = value;
    }
    if let Some(value) = config.get("proxy") {
        data.proxy = crate::model::legacy_proxy_text(value);
    } else if config.contains_key("proxyIp") {
        data.proxy = crate::model::legacy_proxy_fields(config);
    }
}

fn merge_non_default_settings(destination: &mut WorkspaceData, imported: &WorkspaceData) {
    let default = Appearance::initial();
    let source = &imported.appearance;
    if !source.wallpaper.is_empty() {
        destination.appearance.wallpaper = source.wallpaper.clone();
    }
    if source.wallpaper_opacity != default.wallpaper_opacity {
        destination.appearance.wallpaper_opacity = source.wallpaper_opacity;
    }
    if source.font != default.font {
        destination.appearance.font = source.font.clone();
    }
    if source.font_size != default.font_size {
        destination.appearance.font_size = source.font_size;
    }
    if source.scrollback != default.scrollback {
        destination.appearance.scrollback = source.scrollback;
    }
    if source.cursor_blink {
        destination.appearance.cursor_blink = true;
    }
    if !source.cursor_shape.is_empty() {
        destination.appearance.cursor_shape = source.cursor_shape.clone();
    }
    if source.light {
        destination.appearance.light = true;
    }
    if !imported.shell.is_empty() {
        destination.shell = imported.shell.clone();
    }
    if !imported.shell_args.is_empty() {
        destination.shell_args = imported.shell_args.clone();
    }
    if !imported.local_directory.is_empty() {
        destination.local_directory = imported.local_directory.clone();
    }
    if !imported.show_hidden {
        destination.show_hidden = false;
    }
    if !imported.split_files {
        destination.split_files = false;
    }
    if !imported.proxy.is_empty() {
        destination.proxy.clone_from(&imported.proxy);
        destination.enable_global_proxy = imported.enable_global_proxy;
    }
}

const LOCAL_CONFIG_KEYS: &[&str] = &[
    "tokenElecterm",
    "host",
    "port",
    "server",
    "wsHost",
    "wsPort",
    "useSystemTitleBar",
    "sessionLogPath",
];

fn sanitize_config(config: &Map<String, Value>) -> (Value, Vec<String>) {
    let mut clean = Value::Object(config.clone());
    let mut stripped = Vec::new();
    if let Some(object) = clean.as_object_mut() {
        for key in LOCAL_CONFIG_KEYS {
            if object.remove(*key).is_some() {
                stripped.push((*key).to_string());
            }
        }
    }
    sanitize_secrets(&mut clean, &mut stripped);
    stripped.sort();
    stripped.dedup();
    (clean, stripped)
}

fn sanitize_secrets(value: &mut Value, stripped: &mut Vec<String>) {
    match value {
        Value::Object(object) => {
            let keys: Vec<String> = object.keys().cloned().collect();
            for key in keys {
                if is_secret_key(&key) {
                    object.remove(&key);
                    stripped.push(key);
                    continue;
                }
                if let Some(child) = object.get_mut(&key) {
                    sanitize_secrets(child, stripped);
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                sanitize_secrets(item, stripped);
            }
        }
        _ => {}
    }
}

fn is_secret_key(key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "token"
            | "authtoken"
            | "accesstoken"
            | "refreshtoken"
            | "sessiontoken"
            | "jwt"
            | "jwtsecret"
            | "wssecret"
            | "password"
            | "passwd"
            | "syncpassword"
            | "webdavpassword"
            | "apikey"
            | "secret"
    ) || lower.ends_with("accesstoken")
        || lower.ends_with("syncpassword")
        || lower.ends_with("apikey")
        || lower.ends_with("secret")
        || lower.ends_with("password")
}

fn report_unported_settings(config: &Map<String, Value>, warnings: &mut Vec<String>) {
    const KEYS: &[&str] = &[
        "terminalType",
        "rendererType",
        "syncSetting",
        "language",
        "hotkey",
        "terminalBackgroundImagePath",
        "defaultEditor",
        "terminalWordSeparator",
    ];
    let present: Vec<&str> = KEYS
        .iter()
        .copied()
        .filter(|key| config.contains_key(*key))
        .collect();
    if !present.is_empty() {
        warnings.push(format!(
            "以下旧版设置项尚不能在原生界面使用，已保留在未迁移数据中：{}。",
            present.join("、")
        ));
    }
    let active_proxy = config
        .get("proxy")
        .map(crate::model::legacy_proxy_text)
        .or_else(|| {
            config
                .contains_key("proxyIp")
                .then(|| crate::model::legacy_proxy_fields(config))
        });
    if active_proxy
        .as_deref()
        .is_some_and(|address| crate::proxy::validate(address).is_err())
    {
        warnings.push("旧版全局代理地址无效。已保留该设置，请在常规设置中修正后再连接。".into());
    }
    if config
        .get("onStartSessions")
        .and_then(Value::as_str)
        .is_some_and(|id| !id.is_empty())
    {
        warnings.push("旧版启动工作区已保留，可在原生设置中选择启动书签。".into());
    }
    if let Some(theme) = config.get("theme").and_then(Value::as_str) {
        if !theme.eq_ignore_ascii_case("default") && !theme.eq_ignore_ascii_case("defaultLight") {
            warnings.push(format!(
                "自定义终端主题“{theme}”未迁移；仅按主题名推断浅色模式。"
            ));
        }
    }
}

fn report_unsupported_kinds(bookmarks: &[Bookmark], warnings: &mut Vec<String>) {
    let supported = [
        "ssh", "sftp", "local", "ftp", "ftps", "serial", "telnet", "rdp", "vnc", "spice", "web",
    ];
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    for bookmark in bookmarks {
        let kind = bookmark.protocol();
        if !supported.contains(&kind) {
            *counts.entry(kind.to_string()).or_default() += 1;
        }
    }
    if !counts.is_empty() {
        let summary = counts
            .iter()
            .map(|(kind, count)| format!("{kind}×{count}"))
            .collect::<Vec<_>>()
            .join("、");
        warnings.push(format!(
            "以下类型的书签已保留，但原生端暂不能直接打开：{summary}。"
        ));
    }
}

fn scan_encrypted_credentials(
    bookmarks: &[Value],
    profiles: &[Value],
) -> Option<(Vec<String>, usize)> {
    let mut found = Vec::new();
    let mut count = 0usize;
    for value in bookmarks.iter().chain(profiles.iter()) {
        scan_value_for_encrypted_credentials(value, &mut found, &mut count);
    }
    if count == 0 {
        None
    } else {
        found.sort();
        found.dedup();
        Some((found, count))
    }
}

fn scan_value_for_encrypted_credentials(value: &Value, found: &mut Vec<String>, count: &mut usize) {
    match value {
        Value::Object(object) => {
            for (key, child) in object {
                if is_credential_key(key) {
                    if let Some(text) = child.as_str() {
                        if text.starts_with("v2:safe:")
                            || text.starts_with("enc:v2:safe:")
                            || text.starts_with("gcm:")
                        {
                            *count += 1;
                            found.push(key.clone());
                        }
                    }
                }
                scan_value_for_encrypted_credentials(child, found, count);
            }
        }
        Value::Array(items) => {
            for item in items {
                scan_value_for_encrypted_credentials(item, found, count);
            }
        }
        _ => {}
    }
}

fn is_credential_key(key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    lower.contains("password")
        || lower.contains("passphrase")
        || lower.contains("privatekey")
        || lower.contains("certificate")
        || lower.contains("apikey")
        || lower.contains("token")
        || lower.contains("secret")
}

fn import_sqlite_directory(directory: &Path) -> Result<Import> {
    let (main_path, data_path) = locate_legacy_databases(directory)?;
    let mut warnings = Vec::new();
    let mut docs: BTreeMap<String, Value> = BTreeMap::new();
    let mut unparsed_rows = Vec::new();
    let mut orders: HashMap<String, Vec<String>> = HashMap::new();
    let mut data_rows: Map<String, Value> = Map::new();

    if let Some(data_path) = &data_path {
        let connection = open_read_only(data_path)?;
        let rows = read_table_rows(&connection, "data", &mut warnings, &mut unparsed_rows)?;
        for (id, value) in &rows {
            if id == "userConfig" {
                docs.insert("config".to_string(), value.clone());
            } else if let Some(table) = id.strip_suffix(":order") {
                let ordered = order_ids(value);
                if !ordered.is_empty() {
                    orders.insert(table.to_string(), ordered);
                }
            } else {
                data_rows.insert(id.clone(), value.clone());
            }
        }
    }
    if !data_rows.is_empty() {
        docs.insert(
            "dataRows".to_string(),
            Value::Object(std::mem::take(&mut data_rows)),
        );
    }

    let tables = [
        "bookmarks",
        "bookmarkGroups",
        "profiles",
        "quickCommands",
        "addressBookmarks",
        "terminalThemes",
        "workspaces",
        "triggers",
        "aiConfigs",
        "autoRunWidgets",
        "history",
        "terminalCommandHistory",
    ];
    if let Some(main_path) = &main_path {
        let connection = open_read_only(main_path)?;
        for table in tables {
            let mut rows = read_table_rows(&connection, table, &mut warnings, &mut unparsed_rows)?;
            if rows.is_empty() {
                continue;
            }
            if let Some(order) = orders.get(table) {
                let positions: HashMap<&str, usize> = order
                    .iter()
                    .enumerate()
                    .map(|(index, id)| (id.as_str(), index))
                    .collect();
                rows.sort_by_key(|(id, _)| {
                    positions.get(id.as_str()).copied().unwrap_or(usize::MAX)
                });
            }
            docs.insert(
                table.to_string(),
                Value::Array(rows.into_iter().map(|(_, value)| value).collect()),
            );
        }
    }

    if !unparsed_rows.is_empty() {
        docs.insert("unparsedRows".to_string(), Value::Array(unparsed_rows));
    }
    if docs.is_empty() {
        warnings.push("旧版数据库中没有可读取的数据。".to_string());
    }
    import_documents(docs, warnings, "旧版 SQLite 数据库")
}

fn locate_legacy_databases(directory: &Path) -> Result<(Option<PathBuf>, Option<PathBuf>)> {
    let mut candidates = vec![directory.to_path_buf()];
    candidates.push(directory.join("users").join("default_user"));
    candidates.push(directory.join("default_user"));
    for candidate in &candidates {
        for brand in ["misaki", "electerm"] {
            let main_path = candidate.join(format!("{brand}.db"));
            let data_path = candidate.join(format!("{brand}_data.db"));
            if main_path.is_file() || data_path.is_file() {
                return Ok((
                    main_path.is_file().then_some(main_path),
                    data_path.is_file().then_some(data_path),
                ));
            }
        }
    }

    for candidate in &candidates {
        if has_legacy_files(candidate) {
            bail!(
                "旧版数据 {} 使用的是 NeDB 存储，当前仅支持只读 SQLite 或旧版导出的 JSON。请打开旧版应用并导出完整 JSON 备份后导入。",
                candidate.display()
            );
        }
    }
    bail!(
        "未找到旧版 Misaki/electerm SQLite 数据库：{}",
        directory.display()
    )
}

fn open_read_only(path: &Path) -> Result<Connection> {
    Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .with_context(|| format!("无法以只读方式打开旧版数据库 {}", path.display()))
}

fn read_table_rows(
    connection: &Connection,
    table: &str,
    warnings: &mut Vec<String>,
    unparsed: &mut Vec<Value>,
) -> Result<Vec<(String, Value)>> {
    if !table_exists(connection, table)? {
        return Ok(Vec::new());
    }
    let sql = format!("SELECT _id, data FROM \"{table}\" ORDER BY rowid");
    let mut statement = connection
        .prepare(&sql)
        .with_context(|| format!("无法读取旧版数据表 {table}"))?;
    let mut rows = statement.query([])?;
    let mut output = Vec::new();
    let mut encrypted = 0usize;
    while let Some(row) = rows.next()? {
        let id: String = row.get(0)?;
        let stored: String = row.get(1)?;
        // The old wrapper writes `enc:` even when safeStorage was unavailable
        // and returned its input unchanged. A v2:safe payload still requires
        // export from the unlocked old app.
        let raw = stored.strip_prefix("enc:");
        let stored = raw.unwrap_or(&stored);
        if stored.starts_with("v2:safe:")
            || raw.is_some_and(|text| !text.trim_start().starts_with('{'))
        {
            encrypted += 1;
            continue;
        }
        match serde_json::from_str::<Value>(stored) {
            Ok(Value::Object(mut object)) => {
                if table == "data" {
                    if id != "userConfig" {
                        object.insert("_id".to_string(), Value::String(id.clone()));
                    }
                } else {
                    object
                        .entry("id".to_string())
                        .or_insert_with(|| Value::String(id.clone()));
                    object
                        .entry("_id".to_string())
                        .or_insert_with(|| Value::String(id.clone()));
                }
                output.push((id, Value::Object(object)));
            }
            Ok(other) => {
                unparsed.push(serde_json::json!({
                    "table": table,
                    "id": id,
                    "value": other
                }));
                warnings.push(format!("{table} 中记录 {id} 不是对象，已保留原始值。"));
            }
            Err(err) => {
                unparsed.push(serde_json::json!({
                    "table": table,
                    "id": id,
                    "raw": stored
                }));
                warnings.push(format!(
                    "{table} 中记录 {id} 不是有效 JSON，已保留原始值：{err}"
                ));
            }
        }
    }
    if encrypted > 0 {
        bail!(
            "旧版数据表 {table} 中有 {encrypted} 条记录使用系统安全存储（safeStorage）加密，无法在旧版应用之外解密。请先打开旧版应用，使用“设置 → 数据同步/备份 → 导出全部数据”生成 JSON 备份，再导入该文件；不会静默跳过凭据。"
        );
    }
    Ok(output)
}

fn table_exists(connection: &Connection, table: &str) -> Result<bool> {
    let count: i64 = connection.query_row(
        "SELECT count(*) FROM sqlite_master WHERE type = 'table' AND name = ?1",
        [table],
        |row| row.get(0),
    )?;
    Ok(count > 0)
}

fn order_ids(value: &Value) -> Vec<String> {
    let array = match value {
        Value::Array(items) => Some(items),
        Value::Object(object) => object.get("value").and_then(Value::as_array),
        _ => None,
    };
    array
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .filter(|id| !id.is_empty())
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use std::os::unix::fs::MetadataExt;

    const FULL_BACKUP: &str = r#"{
        "config": {
            "fontSize": 14,
            "scrollback": 5000,
            "fontFamily": "Fira Code",
            "appBackgroundImagePath": "/tmp/bg.png",
            "appBackgroundOpacity": 0.55,
            "cursorBlink": true,
            "cursorStyle": "bar",
            "theme": "defaultLight",
            "execLinux": "/bin/zsh",
            "execLinuxArgs": ["-l"],
            "startDirectoryLocal": "/work",
            "showHiddenFilesOnSftpStart": false,
            "sshSftpSplitView": false,
            "onStartSessions": ["b1"],
            "tokenElecterm": "runtime-token",
            "syncSetting": {
                "autoSync": true,
                "githubAccessToken": "ghp_secret",
                "githubSyncPassword": "sync-secret"
            },
            "customUnported": {"kept": true}
        },
        "bookmarks": [
            {
                "id": "b1",
                "type": "ssh",
                "title": "生产机",
                "host": "10.0.0.1",
                "port": 22,
                "username": "bookmark-user",
                "password": "bookmark-pass",
                "profile": "P1",
                "authType": "profiles"
            },
            {
                "id": "b2",
                "type": "ssh",
                "title": "缺失配置",
                "host": "10.0.0.2",
                "username": "fallback",
                "password": "fallback-pass",
                "profile": "missing",
                "authType": "profiles"
            }
        ],
        "bookmarkGroups": [
            {"id": "g1", "title": "生产", "bookmarkIds": [], "bookmarkGroupIds": []},
            {"id": "g2", "title": "数据库", "bookmarkIds": ["b1"], "bookmarkGroupIds": ["g1"]}
        ],
        "profiles": [
            {"id": "P1", "name": "生产凭据", "username": "deploy", "password": "profile-pass", "isDefault": true}
        ],
        "quickCommands": [
            {"id": "q1", "name": "重启 nginx", "command": "sudo systemctl restart nginx", "labels": ["ops"]}
        ],
        "addressBookmarks": [{"id": "a1", "title": "文档", "url": "https://example.com"}]
    }"#;

    // Generated with the old app's src/app/lib/enc.js:
    // encrypt(JSON.stringify([{...}]), 'fixture-pass')
    const LEGACY_GCM: &str = "gcm:b417326d0d4f8b598cda95b0:b29489621a52252b4e2f5d2055b94398:677a0241b6ff0a0466d43b70a9fc54c0:ba73765ebfdf78fcca2a3c33ea119a8923104f02d0c625ec29be672edd06fb349655d1d8e705b187c8fb3e06588356812e1dd379f0add0d43c30825d5c0ce10fc941c3c1b981a75e2617c92e91f80347649d73835d65e87080f71ded096673f043a650497700be782580b0d84bc10cb4ae25036482804b0b5a";

    fn profile_at(directory: &Path) -> Profile {
        Profile::in_directory(directory.to_path_buf())
    }

    fn load_error(profile: &Profile) -> String {
        match profile.load() {
            Ok(_) => panic!("expected load to fail"),
            Err(err) => err.to_string(),
        }
    }

    fn import_error(path: &Path, password: Option<&str>) -> String {
        match read_import(path, password) {
            Ok(_) => panic!("expected import to fail"),
            Err(err) => err.to_string(),
        }
    }

    fn read_fixture(text: &str) -> (tempfile::TempDir, PathBuf) {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("legacy.json");
        fs::write(&path, text).unwrap();
        (directory, path)
    }

    fn bookmark(id: &str, title: &str) -> Bookmark {
        Bookmark {
            id: id.to_string(),
            kind: "ssh".to_string(),
            title: title.to_string(),
            host: "example.com".to_string(),
            ..Bookmark::default()
        }
    }

    #[test]
    fn encrypted_roundtrip_and_owner_only_files() {
        let directory = tempfile::tempdir().unwrap();
        let profile = profile_at(directory.path());
        assert!(profile.load().unwrap() == WorkspaceData::initial());

        let mut data = WorkspaceData::initial();
        data.appearance.wallpaper = "/tmp/wallpaper.png".to_string();
        data.appearance.font_size = 18;
        data.bookmarks.push(Bookmark {
            id: "b1".to_string(),
            password: "super-secret-password".to_string(),
            ..bookmark("b1", "生产")
        });
        data.quick_commands.push(QuickCommand {
            name: "危险".to_string(),
            command: "rm -rf /tmp/nothing".to_string(),
        });
        data.imported.insert(
            "profiles".to_string(),
            serde_json::json!([{"id": "P1", "password": "imported-secret"}]),
        );

        profile.save(&data).unwrap();
        assert!(profile.load().unwrap() == data);

        for path in [&profile.data_path, &profile.key_path] {
            #[cfg(unix)]
            {
                let mode = fs::metadata(path).unwrap().mode() & 0o777;
                assert_eq!(mode, 0o600, "{} should be 0600", path.display());
            }
            #[cfg(windows)]
            {
                let _ = path;
            }
        }
        #[cfg(windows)]
        {
            let key = fs::read(&profile.key_path).unwrap();
            assert!(
                key.starts_with(DPAPI_KEY_MAGIC),
                "the profile key must be DPAPI-protected"
            );
        }
        let on_disk = fs::read_to_string(&profile.data_path).unwrap();
        assert!(!on_disk.contains("super-secret-password"));
        assert!(!on_disk.contains("imported-secret"));
        assert!(!on_disk.contains("rm -rf"));
    }

    #[cfg(windows)]
    #[test]
    fn windows_rejects_unprotected_key_files() {
        let directory = tempfile::tempdir().unwrap();
        let profile = profile_at(directory.path());
        fs::write(&profile.key_path, [7u8; KEY_LEN]).unwrap();
        let error = profile.read_key().unwrap_err().to_string();
        assert!(
            error.contains("本机保护") || error.contains("DPAPI"),
            "{error}"
        );
    }

    #[test]
    fn tampering_and_missing_key_fail_without_defaults() {
        let directory = tempfile::tempdir().unwrap();
        let profile = profile_at(directory.path());
        let data = WorkspaceData::initial();
        profile.save(&data).unwrap();

        let mut envelope: Value =
            serde_json::from_slice(&fs::read(&profile.data_path).unwrap()).unwrap();
        let ciphertext = envelope["ciphertext"].as_str().unwrap();
        let mut changed = ciphertext.to_string();
        let first = changed.remove(0);
        changed.insert(0, if first == '0' { '1' } else { '0' });
        envelope["ciphertext"] = Value::String(changed);
        fs::write(&profile.data_path, serde_json::to_vec(&envelope).unwrap()).unwrap();
        let error = load_error(&profile);
        assert!(
            error.contains("篡改") || error.contains("校验失败"),
            "{error}"
        );

        profile.save(&data).unwrap();
        fs::remove_file(&profile.key_path).unwrap();
        let error = load_error(&profile);
        assert!(error.contains("密钥"), "{error}");
    }

    #[test]
    fn full_backup_migrates_settings_groups_credentials_and_commands() {
        let (directory, path) = read_fixture(FULL_BACKUP);
        let original = fs::read(&path).unwrap();
        let import = read_import(&path, None).unwrap();
        assert_eq!(
            fs::read(&path).unwrap(),
            original,
            "legacy file must not change"
        );
        assert!(directory.path().exists());

        assert!(import.has_settings);
        assert_eq!(import.data.appearance.wallpaper, "/tmp/bg.png");
        assert_eq!(import.data.appearance.wallpaper_opacity, 55);
        assert_eq!(import.data.appearance.font, "Fira Code");
        assert_eq!(import.data.appearance.font_size, 14);
        assert_eq!(import.data.appearance.scrollback, 5000);
        assert!(import.data.appearance.cursor_blink);
        assert_eq!(import.data.appearance.cursor_shape, "bar");
        assert!(import.data.appearance.light);
        assert_eq!(import.data.shell, "/bin/zsh");
        assert_eq!(import.data.shell_args, vec!["-l"]);
        assert_eq!(import.data.local_directory, "/work");
        assert!(!import.data.show_hidden);
        assert!(!import.data.split_files);

        assert_eq!(import.data.bookmarks.len(), 2);
        let production = import
            .data
            .bookmarks
            .iter()
            .find(|bookmark| bookmark.id == "b1")
            .unwrap();
        assert_eq!(production.group, "生产 / 数据库");
        assert_eq!(production.username, "deploy");
        assert_eq!(production.password, "profile-pass");
        assert_eq!(production.profile, "P1");

        let missing = import
            .data
            .bookmarks
            .iter()
            .find(|bookmark| bookmark.id == "b2")
            .unwrap();
        assert_eq!(missing.password, "fallback-pass");
        assert!(
            import
                .warnings
                .iter()
                .any(|warning| warning.contains("不存在的认证配置"))
        );

        assert_eq!(import.data.quick_commands.len(), 1);
        assert_eq!(import.data.quick_commands[0].name, "重启 nginx");

        let config = import.data.imported.get("config").unwrap();
        assert!(config.get("tokenElecterm").is_none());
        assert!(config["syncSetting"].get("githubAccessToken").is_none());
        assert!(config["syncSetting"].get("githubSyncPassword").is_none());
        assert_eq!(config["customUnported"]["kept"], Value::Bool(true));
        assert!(import.data.imported.contains_key("bookmarkGroups"));
        assert!(import.data.imported.contains_key("profiles"));
        assert!(import.data.imported.contains_key("addressBookmarks"));
        assert_eq!(import.data.startup_bookmarks, ["b1"]);
        assert!(
            import
                .warnings
                .iter()
                .any(|warning| warning.contains("导入 2 个书签"))
        );
    }

    #[test]
    fn merge_preserves_current_entries_and_is_idempotent() {
        let (_directory, path) = read_fixture(FULL_BACKUP);
        let import = read_import(&path, None).unwrap();

        let mut destination = WorkspaceData::initial();
        destination.appearance.font_size = 20;
        destination.bookmarks.push(Bookmark {
            id: "b1".to_string(),
            title: "当前书签".to_string(),
            password: "current-pass".to_string(),
            ..bookmark("b1", "当前书签")
        });
        destination.quick_commands.push(QuickCommand {
            name: "重启 nginx".to_string(),
            command: "current command".to_string(),
        });
        destination
            .imported
            .insert("config".to_string(), serde_json::json!({"current": true}));

        import.merge(&mut destination);
        let after_first = destination.clone();
        assert_eq!(destination.appearance.font_size, 14);
        assert_eq!(destination.bookmarks.len(), 2);
        assert_eq!(
            destination
                .bookmarks
                .iter()
                .find(|bookmark| bookmark.id == "b1")
                .unwrap()
                .title,
            "当前书签"
        );
        assert_eq!(
            destination
                .bookmarks
                .iter()
                .find(|bookmark| bookmark.id == "b1")
                .unwrap()
                .password,
            "current-pass"
        );
        assert_eq!(destination.quick_commands.len(), 1);
        assert_eq!(destination.quick_commands[0].command, "current command");
        assert_eq!(
            destination.imported.get("config").unwrap()["current"],
            Value::Bool(true)
        );

        import.merge(&mut destination);
        assert!(destination == after_first, "second merge must be a no-op");
    }

    #[test]
    fn id_less_bookmarks_merge_once() {
        let mut imported = WorkspaceData::initial();
        imported.bookmarks.push(Bookmark {
            title: "无 id".to_string(),
            host: "idless.example".to_string(),
            ..Bookmark::default()
        });
        let import = Import {
            data: imported,
            warnings: Vec::new(),
            has_settings: false,
            native_backup: false,
        };
        let mut destination = WorkspaceData::initial();
        import.merge(&mut destination);
        import.merge(&mut destination);
        assert_eq!(destination.bookmarks.len(), 1);
        assert!(destination.bookmarks[0].id.starts_with("legacy-"));
    }

    #[test]
    fn legacy_proxy_import_keeps_global_and_bookmark_credentials() {
        let input = serde_json::json!({
            "config": {
                "enableGlobalProxy": true, "proxyIp": "::1", "proxyType": 5,
                "proxyPort": "1089", "proxyUsername": "operator", "proxyPassword": "dummy@pass"
            },
            "bookmarks": [{"id": "test", "host": "host.example", "proxy": "http://127.0.0.1:8080"}]
        });
        let import = import_value(input, Vec::new(), "测试").unwrap();
        let mut restored = WorkspaceData::initial();
        import.merge(&mut restored);
        assert!(restored.enable_global_proxy);
        assert_eq!(restored.proxy, "socks5://operator:dummy%40pass@[::1]:1089");
        assert_eq!(restored.bookmarks[0].proxy, "http://127.0.0.1:8080");
        assert!(crate::proxy::validate(&restored.proxy).is_ok());
    }

    #[test]
    fn portable_backup_recovers_native_preferences_and_credentials() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("transfer.misaki");
        let mut data = WorkspaceData::initial();
        data.restore_tabs = true;
        data.show_hidden = false;
        data.last_tabs = vec!["b1".into()];
        data.enable_global_proxy = true;
        data.proxy = "http://test:fixture-proxy-secret@127.0.0.1:8888".into();
        data.bookmarks.push(Bookmark {
            password: "fixture-ssh-secret".into(),
            ..bookmark("b1", "测试")
        });
        export_backup(&path, &data, "fixture backup password").unwrap();
        assert!(read_import(&path, Some("incorrect password")).is_err());
        let disk = fs::read_to_string(&path).unwrap();
        assert!(!disk.contains("fixture-ssh-secret"));
        assert!(!disk.contains("fixture-proxy-secret"));
        let import = read_import(&path, Some("fixture backup password")).unwrap();
        let mut restored = WorkspaceData::initial();
        import.merge(&mut restored);
        assert_eq!(restored.bookmarks[0].password, "fixture-ssh-secret");
        assert!(restored == data);
    }

    #[test]
    fn legacy_gcm_requires_password_and_authenticates() {
        let (_directory, path) = read_fixture(LEGACY_GCM);
        let error = import_error(&path, None);
        assert!(error.contains("需要密码"), "{error}");
        let error = import_error(&path, Some("wrong"));
        assert!(
            error.contains("密码错误") || error.contains("篡改"),
            "{error}"
        );

        let import = read_import(&path, Some("fixture-pass")).unwrap();
        assert_eq!(import.data.bookmarks.len(), 1);
        assert_eq!(import.data.bookmarks[0].title, "gcm 测试");
        assert_eq!(import.data.bookmarks[0].password, "gcm-pass");
        assert!(!import.has_settings);
    }

    #[test]
    fn unsafe_inputs_are_rejected_or_reported() {
        let missing = Path::new("/definitely/not/a/misaki/backup.json");
        assert!(read_import(missing, None).is_err());

        let (_dir, path) = read_fixture(r#"{"hello": 1}"#);
        assert!(read_import(&path, None).is_err());

        let (_dir, path) = read_fixture("gcm:aa:bb");
        assert!(read_import(&path, Some("x")).is_err());

        let (_dir, path) =
            read_fixture(r#"[1, {"id":"ok","type":"ssh","host":"ok.example","password":"p"}]"#);
        let import = read_import(&path, None).unwrap();
        assert_eq!(import.data.bookmarks.len(), 1);
        assert!(
            import
                .warnings
                .iter()
                .any(|warning| warning.contains("无效书签"))
        );

        let (_dir, path) = read_fixture(
            r#"{"id":"solo","type":"local","title":"本地","startDirectoryLocal":"/tmp"}"#,
        );
        let import = read_import(&path, None).unwrap();
        assert_eq!(import.data.bookmarks.len(), 1);
        assert!(!import.has_settings);

        let (_dir, path) = read_fixture(
            r#"{"bookmarks":[{"id":"x","type":"ssh","host":"x","password":"v2:safe:QUJD"}]}"#,
        );
        let error = import_error(&path, None);
        assert!(error.contains("系统安全存储") || error.contains("凭据"));
    }

    #[test]
    fn sqlite_import_is_read_only_and_orders_rows() {
        let directory = tempfile::tempdir().unwrap();
        let main_path = directory.path().join("electerm.db");
        let data_path = directory.path().join("electerm_data.db");
        make_sqlite_fixture(&main_path, &data_path, false);
        let before = fs::read(&main_path).unwrap();

        let import = read_import(directory.path(), None).unwrap();
        assert_eq!(fs::read(&main_path).unwrap(), before);
        assert!(import.has_settings);
        assert_eq!(import.data.bookmarks.len(), 2);
        assert_eq!(import.data.bookmarks[0].id, "b1", "order row must win");
        assert_eq!(import.data.bookmarks[0].password, "sqlite-profile-pass");
        assert_eq!(import.data.bookmarks[0].group, "SQLite 分组");
        assert_eq!(import.data.quick_commands.len(), 1);
        assert_eq!(import.data.appearance.font_size, 13);
        let config = import.data.imported.get("config").unwrap();
        assert!(config.get("tokenElecterm").is_none());
    }

    #[test]
    fn sqlite_encrypted_rows_fail_clearly() {
        let directory = tempfile::tempdir().unwrap();
        let main_path = directory.path().join("misaki.db");
        let data_path = directory.path().join("misaki_data.db");
        make_sqlite_fixture(&main_path, &data_path, true);
        let error = import_error(directory.path(), None);
        assert!(error.contains("safeStorage"), "{error}");
        assert!(error.contains("导出"), "{error}");
    }

    fn make_sqlite_fixture(main: &Path, data: &Path, encrypted: bool) {
        {
            let main_db = Connection::open(main).unwrap();
            main_db
                .execute_batch(
                    r#"
                    CREATE TABLE bookmarks (_id TEXT PRIMARY KEY, data TEXT);
                    CREATE TABLE bookmarkGroups (_id TEXT PRIMARY KEY, data TEXT);
                    CREATE TABLE profiles (_id TEXT PRIMARY KEY, data TEXT);
                    CREATE TABLE quickCommands (_id TEXT PRIMARY KEY, data TEXT);
                    "#,
                )
                .unwrap();
            let bookmark_data = serde_json::json!({
                "type": "ssh",
                "title": "SQLite 书签",
                "host": "db.example",
                "username": "before",
                "password": "plain-pass",
                "profile": "PSQL",
                "authType": "profiles"
            });
            let bookmark_row = if encrypted {
                "enc:v2:safe:QUJD".to_string()
            } else {
                format!("enc:{bookmark_data}")
            };
            main_db
                .execute(
                    "INSERT INTO bookmarks (_id, data) VALUES (?1, ?2)",
                    rusqlite::params![
                        "b0",
                        serde_json::json!({"type":"local","title":"先出现"}).to_string()
                    ],
                )
                .unwrap();
            main_db
                .execute(
                    "INSERT INTO bookmarks (_id, data) VALUES (?1, ?2)",
                    rusqlite::params!["b1", bookmark_row],
                )
                .unwrap();
            main_db
                .execute(
                    "INSERT INTO bookmarkGroups (_id, data) VALUES (?1, ?2)",
                    rusqlite::params![
                        "g1",
                        serde_json::json!({
                            "title": "SQLite 分组",
                            "bookmarkIds": ["b1"],
                            "bookmarkGroupIds": []
                        })
                        .to_string()
                    ],
                )
                .unwrap();
            main_db
                .execute(
                    "INSERT INTO profiles (_id, data) VALUES (?1, ?2)",
                    rusqlite::params![
                        "PSQL",
                        serde_json::json!({
                            "name": "SQLite 认证",
                            "username": "sqlite-user",
                            "password": "sqlite-profile-pass"
                        })
                        .to_string()
                    ],
                )
                .unwrap();
            main_db
                .execute(
                    "INSERT INTO quickCommands (_id, data) VALUES (?1, ?2)",
                    rusqlite::params![
                        "q1",
                        serde_json::json!({"name":"查看日志","command":"tail -f app.log"})
                            .to_string()
                    ],
                )
                .unwrap();
        }
        {
            let data_db = Connection::open(data).unwrap();
            data_db
                .execute_batch("CREATE TABLE data (_id TEXT PRIMARY KEY, data TEXT);")
                .unwrap();
            data_db
                .execute(
                    "INSERT INTO data (_id, data) VALUES (?1, ?2)",
                    rusqlite::params![
                        "userConfig",
                        serde_json::json!({
                            "fontSize": 13,
                            "tokenElecterm": "runtime-secret",
                            "syncSetting": {"githubAccessToken": "token"}
                        })
                        .to_string()
                    ],
                )
                .unwrap();
            data_db
                .execute(
                    "INSERT INTO data (_id, data) VALUES (?1, ?2)",
                    rusqlite::params![
                        "bookmarks:order",
                        serde_json::json!({"value": ["b1", "b0"]}).to_string()
                    ],
                )
                .unwrap();
        }
    }

    #[test]
    fn legacy_file_detection_uses_only_files() {
        let directory = tempfile::tempdir().unwrap();
        assert!(!has_legacy_files(directory.path()));
        fs::write(directory.path().join("misaki.db"), b"x").unwrap();
        assert!(has_legacy_files(directory.path()));
    }
}
