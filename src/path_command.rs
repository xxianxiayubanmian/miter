//! User-level `miter` command on PATH.
//!
//! This mirrors the legacy electerm "命令 to PATH" behaviour on Linux: a
//! symlink in `~/.local/bin` pointing at the stable installed binary in
//! `~/.local/opt/miter`. Nothing here edits shell profiles, picks
//! `/usr/local`, or touches a launcher it did not create. One exception to the
//! old behaviour is deliberate: the link always targets the stable installed
//! binary, never the executable a dev build happens to be running from.

use anyhow::{Context, bail};
use std::{
    ffi::{OsStr, OsString},
    fs, io,
    os::unix::{
        ffi::OsStrExt,
        fs::{PermissionsExt, symlink},
    },
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

const COMMAND_NAME: &str = "miter";

/// Current command installation state for the settings row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Status {
    /// `command_path` is a symlink pointing at `binary_path`.
    pub(crate) installed: bool,
    /// A link we own points somewhere else under `install_dir`; install repairs it.
    pub(crate) stale: bool,
    /// `command_path` is occupied by something we did not create.
    pub(crate) conflict: bool,
    /// `bin_dir` is present in the current `PATH`.
    pub(crate) in_path: bool,
    /// `~/.local/bin`
    pub(crate) bin_dir: PathBuf,
    /// `~/.local/bin/miter`
    pub(crate) command_path: PathBuf,
    /// `~/.local/opt/misaki-native/misaki-native`
    pub(crate) binary_path: PathBuf,
    /// Existing symlink target, ours or foreign.
    pub(crate) link_target: Option<PathBuf>,
    /// The stable binary exists as a regular file.
    pub(crate) binary_installed: bool,
}

#[derive(Clone, Debug)]
struct Layout {
    home: PathBuf,
    path: OsString,
    #[cfg(target_os = "macos")]
    app_launcher: Option<PathBuf>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Entry {
    Absent,
    Ours(PathBuf),
    Foreign(PathBuf),
    File,
}

/// Inspect the command without changing anything.
pub(crate) fn status() -> anyhow::Result<Status> {
    status_with(&layout()?)
}

/// Put the stable binary in place and point the user command at it.
pub(crate) fn install() -> anyhow::Result<()> {
    let layout = layout()?;
    let executable = std::env::current_exe().context("cannot locate the running Miter binary")?;
    install_with(&layout, &executable)?;
    Ok(())
}

/// Remove the user command. A launcher we did not create is left alone.
pub(crate) fn uninstall() -> anyhow::Result<()> {
    uninstall_with(&layout()?)?;
    Ok(())
}

fn layout() -> anyhow::Result<Layout> {
    let home = crate::model::home_dir();
    if !home.is_absolute() || home.parent().is_none() {
        bail!("HOME is not set to a usable directory");
    }
    Ok(Layout {
        home,
        path: std::env::var_os("PATH").unwrap_or_default(),
        #[cfg(target_os = "macos")]
        app_launcher: app_launcher(),
    })
}

#[cfg(target_os = "macos")]
fn app_launcher() -> Option<PathBuf> {
    let executable = std::env::current_exe().ok()?;
    let macos = executable.parent()?;
    let contents = macos.parent()?;
    if executable.file_name()? != "miter-bin"
        || macos.file_name()? != "MacOS"
        || contents.file_name()? != "Contents"
        || contents.parent()?.extension()? != "app"
    {
        return None;
    }
    Some(macos.join("Miter"))
}

impl Layout {
    fn bin_dir(&self) -> PathBuf {
        self.home.join(".local").join("bin")
    }

    fn install_dir(&self) -> PathBuf {
        self.home.join(".local").join("opt").join(COMMAND_NAME)
    }

    fn binary_path(&self) -> PathBuf {
        #[cfg(target_os = "macos")]
        if let Some(launcher) = &self.app_launcher {
            return launcher.clone();
        }
        self.install_dir().join(COMMAND_NAME)
    }

    fn command_path(&self) -> PathBuf {
        self.bin_dir().join(COMMAND_NAME)
    }
}

fn status_with(layout: &Layout) -> anyhow::Result<Status> {
    let binary_path = layout.binary_path();
    let command_path = layout.command_path();
    let entry = entry(&command_path, layout)?;
    let link_target = match &entry {
        Entry::Ours(target) | Entry::Foreign(target) => Some(target.clone()),
        Entry::Absent | Entry::File => None,
    };
    let installed = matches!(&entry, Entry::Ours(target) if *target == binary_path);
    let binary_installed = fs::metadata(&binary_path)
        .map(|metadata| metadata.is_file())
        .unwrap_or(false);
    Ok(Status {
        installed,
        stale: matches!(&entry, Entry::Ours(target) if *target != binary_path),
        conflict: matches!(entry, Entry::Foreign(_) | Entry::File),
        in_path: path_contains(&layout.bin_dir(), &layout.path),
        bin_dir: layout.bin_dir(),
        command_path,
        binary_path,
        link_target,
        binary_installed,
    })
}

fn install_with(layout: &Layout, executable: &Path) -> anyhow::Result<Status> {
    let binary_path = layout.binary_path();
    let command_path = layout.command_path();
    reject_conflict(&command_path, &entry(&command_path, layout)?)?;

    if binary_path.parent() == Some(layout.install_dir().as_path()) {
        install_binary(layout, executable)?;
    } else if !binary_path.is_file() {
        bail!("无法找到应用包的启动程序：{}", binary_path.display());
    }
    fs::create_dir_all(layout.bin_dir())
        .with_context(|| format!("cannot create {}", layout.bin_dir().display()))?;
    // The binary copy can take a moment; look again so a launcher created by
    // somebody else in the meantime is still never replaced.
    let entry = entry(&command_path, layout)?;
    reject_conflict(&command_path, &entry)?;
    if entry != Entry::Ours(binary_path.clone()) {
        replace_link(&binary_path, &command_path)?;
    }
    status_with(layout)
}

fn reject_conflict(command_path: &Path, entry: &Entry) -> anyhow::Result<()> {
    match entry {
        Entry::Foreign(target) => bail!(
            "{} is a link to {} and was not created by Miter",
            command_path.display(),
            target.display()
        ),
        Entry::File => bail!(
            "{} already exists and was not created by Miter",
            command_path.display()
        ),
        Entry::Absent | Entry::Ours(_) => Ok(()),
    }
}

fn uninstall_with(layout: &Layout) -> anyhow::Result<bool> {
    let command_path = layout.command_path();
    let entry = entry(&command_path, layout)?;
    let Entry::Ours(_) = entry else {
        return Ok(false);
    };
    fs::remove_file(&command_path)
        .with_context(|| format!("cannot remove {}", command_path.display()))?;
    Ok(true)
}

/// Make sure the stable binary exists. An existing installed binary is never
/// replaced: this settings action manages the PATH command, while the installer
/// is what updates `~/.local/opt/miter`. When the app is running from a
/// build tree and no stable binary has been installed yet, seed it from the
/// running executable so the new command is immediately usable.
fn install_binary(layout: &Layout, executable: &Path) -> anyhow::Result<()> {
    let binary_path = layout.binary_path();
    if fs::metadata(&binary_path)
        .map(|metadata| metadata.is_file())
        .unwrap_or(false)
    {
        return Ok(());
    }
    let metadata = fs::metadata(executable)
        .with_context(|| format!("cannot read {}", executable.display()))?;
    if !metadata.is_file() {
        bail!("{} is not a regular file", executable.display());
    }

    let install_dir = layout.install_dir();
    fs::create_dir_all(&install_dir)
        .with_context(|| format!("cannot create {}", install_dir.display()))?;
    let mut source = fs::File::open(executable)
        .with_context(|| format!("cannot open {}", executable.display()))?;
    let mut temporary = tempfile::NamedTempFile::new_in(&install_dir)
        .with_context(|| format!("cannot create a file in {}", install_dir.display()))?;
    io::copy(&mut source, temporary.as_file_mut())
        .with_context(|| format!("cannot copy {}", executable.display()))?;
    temporary
        .as_file()
        .sync_all()
        .context("cannot flush the installed binary")?;
    fs::set_permissions(temporary.path(), fs::Permissions::from_mode(0o755))
        .context("cannot make the installed binary executable")?;
    temporary
        .persist(&binary_path)
        .with_context(|| format!("cannot install {}", binary_path.display()))?;
    Ok(())
}

/// Atomically replace `link` with a symlink to `target`. The temporary name is
/// only ever created with `symlink`, so an existing file is never overwritten
/// while winning a name collision.
fn replace_link(target: &Path, link: &Path) -> anyhow::Result<()> {
    let directory = link
        .parent()
        .with_context(|| format!("{} has no parent directory", link.display()))?;
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or_default();
    for attempt in 0..100 {
        let temporary = directory.join(format!(
            ".{COMMAND_NAME}-link-{}-{stamp}-{attempt}",
            std::process::id()
        ));
        match symlink(target, &temporary) {
            Ok(()) => {
                if let Err(error) = fs::rename(&temporary, link) {
                    let _ = fs::remove_file(&temporary);
                    return Err(error).with_context(|| format!("cannot update {}", link.display()));
                }
                return Ok(());
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("cannot create a link in {}", directory.display()));
            }
        }
    }
    bail!("cannot create a temporary link in {}", directory.display());
}

fn entry(link: &Path, layout: &Layout) -> anyhow::Result<Entry> {
    let metadata = match fs::symlink_metadata(link) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Entry::Absent),
        Err(error) => {
            return Err(error).with_context(|| format!("cannot inspect {}", link.display()));
        }
    };
    if !metadata.file_type().is_symlink() {
        return Ok(Entry::File);
    }
    let target =
        fs::read_link(link).with_context(|| format!("cannot read link {}", link.display()))?;
    if target == layout.binary_path()
        || (target.is_absolute() && target.parent() == Some(layout.install_dir().as_path()))
    {
        Ok(Entry::Ours(target))
    } else {
        Ok(Entry::Foreign(target))
    }
}

fn path_contains(directory: &Path, path: &OsStr) -> bool {
    let wanted = normalize_path_entry(directory.as_os_str().as_bytes());
    if wanted.is_empty() {
        return false;
    }
    path.as_bytes()
        .split(|byte| *byte == b':')
        .filter(|entry| !entry.is_empty())
        .any(|entry| normalize_path_entry(entry) == wanted)
}

fn normalize_path_entry(entry: &[u8]) -> Vec<u8> {
    let mut value = entry;
    while let [first, rest @ ..] = value {
        if matches!(first, b' ' | b'\t' | b'\n' | b'\r') {
            value = rest;
        } else {
            break;
        }
    }
    while let [rest @ .., last] = value {
        if matches!(last, b' ' | b'\t' | b'\n' | b'\r') {
            value = rest;
        } else {
            break;
        }
    }
    if value.len() >= 2 && value[0] == b'"' && value[value.len() - 1] == b'"' {
        value = &value[1..value.len() - 1];
    }
    while value.len() > 1 && value.ends_with(b"/") {
        value = &value[..value.len() - 1];
    }
    value.to_vec()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{MetadataExt, symlink};

    fn layout_in(home: &Path, path: &str) -> Layout {
        Layout {
            home: home.to_path_buf(),
            path: OsString::from(path),
            #[cfg(target_os = "macos")]
            app_launcher: None,
        }
    }

    fn source_binary(home: &Path) -> PathBuf {
        let source = home.join("target").join("release").join(COMMAND_NAME);
        fs::create_dir_all(source.parent().unwrap()).unwrap();
        fs::write(&source, b"native binary").unwrap();
        source
    }

    fn command_path(home: &Path) -> PathBuf {
        home.join(".local").join("bin").join(COMMAND_NAME)
    }

    fn binary_path(home: &Path) -> PathBuf {
        home.join(".local")
            .join("opt")
            .join(COMMAND_NAME)
            .join(COMMAND_NAME)
    }

    fn install_dir(home: &Path) -> PathBuf {
        home.join(".local").join("opt").join(COMMAND_NAME)
    }

    #[test]
    fn path_membership_is_exact_and_tolerates_noise() {
        let bin = Path::new("/home/tester/.local/bin");
        assert!(path_contains(
            bin,
            OsStr::new("/usr/bin:/home/tester/.local/bin")
        ));
        assert!(path_contains(
            bin,
            OsStr::new("/usr/bin:/home/tester/.local/bin/")
        ));
        assert!(path_contains(
            bin,
            OsStr::new("/usr/bin:\"/home/tester/.local/bin\"")
        ));
        assert!(!path_contains(bin, OsStr::new("/usr/bin:/home/tester/bin")));
        assert!(!path_contains(bin, OsStr::new("")));
    }

    #[test]
    fn status_before_install_reports_the_planned_paths() {
        let home = tempfile::tempdir().unwrap();
        let layout = layout_in(home.path(), "/usr/bin");
        let status = status_with(&layout).unwrap();
        assert!(!status.installed);
        assert!(!status.stale);
        assert!(!status.conflict);
        assert!(!status.in_path);
        assert_eq!(status.bin_dir, home.path().join(".local/bin"));
        assert_eq!(status.command_path, command_path(home.path()));
        assert_eq!(status.binary_path, binary_path(home.path()));
        assert_eq!(status.link_target, None);
        assert!(!status.binary_installed);

        let on_path = layout_in(
            home.path(),
            &format!("{}:/usr/bin", status.bin_dir.display()),
        );
        assert!(status_with(&on_path).unwrap().in_path);
    }

    #[test]
    fn install_creates_the_stable_binary_and_a_link_to_it() {
        let home = tempfile::tempdir().unwrap();
        let source = source_binary(home.path());
        let bin_dir = home.path().join(".local/bin");
        let layout = layout_in(home.path(), &format!("{}:/usr/bin", bin_dir.display()));
        let profile = home.path().join(".bashrc");
        fs::write(&profile, "export PATH=\"$HOME/.local/bin:$PATH\"\n").unwrap();

        let status = install_with(&layout, &source).unwrap();

        assert!(status.installed);
        assert!(!status.stale);
        assert!(!status.conflict);
        assert!(status.in_path);
        assert!(status.binary_installed);
        assert_eq!(status.link_target, Some(binary_path(home.path())));
        assert_eq!(
            fs::read_link(&status.command_path).unwrap(),
            binary_path(home.path())
        );
        assert_ne!(
            fs::read_link(&status.command_path).unwrap(),
            source,
            "the command must point at the stable binary, not the build artifact"
        );
        assert_eq!(
            fs::read(&status.binary_path).unwrap(),
            b"native binary",
            "the binary contents are copied, not the target path only"
        );
        assert_eq!(
            fs::metadata(&status.binary_path).unwrap().mode() & 0o777,
            0o755
        );
        assert_eq!(
            fs::read_to_string(&profile).unwrap(),
            "export PATH=\"$HOME/.local/bin:$PATH\"\n",
            "shell profiles are never edited"
        );

        let again = install_with(&layout, &source).unwrap();
        assert!(again.installed);
        let names = fs::read_dir(&bin_dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect::<Vec<_>>();
        assert_eq!(names, vec![OsString::from(COMMAND_NAME)]);
    }

    #[test]
    fn install_twice_from_the_installed_binary_leaves_it_alone() {
        let home = tempfile::tempdir().unwrap();
        let stable = binary_path(home.path());
        fs::create_dir_all(stable.parent().unwrap()).unwrap();
        fs::write(&stable, b"stable binary").unwrap();
        let layout = layout_in(home.path(), "/usr/bin");

        let status = install_with(&layout, &stable).unwrap();
        assert!(status.installed);
        assert_eq!(fs::read(&stable).unwrap(), b"stable binary");
    }

    #[test]
    fn an_existing_installed_binary_is_never_replaced_by_the_running_build() {
        let home = tempfile::tempdir().unwrap();
        let source = source_binary(home.path());
        let stable = binary_path(home.path());
        fs::create_dir_all(stable.parent().unwrap()).unwrap();
        fs::write(&stable, b"installed binary").unwrap();
        let layout = layout_in(home.path(), "/usr/bin");

        let status = install_with(&layout, &source).unwrap();
        assert!(status.installed);
        assert_eq!(fs::read(&stable).unwrap(), b"installed binary");
        assert_eq!(fs::read(&source).unwrap(), b"native binary");
        assert_eq!(
            fs::read_link(&status.command_path).unwrap(),
            binary_path(home.path())
        );
    }

    #[test]
    fn uninstall_removes_only_our_link() {
        let home = tempfile::tempdir().unwrap();
        let source = source_binary(home.path());
        let layout = layout_in(home.path(), "/usr/bin");
        let status = install_with(&layout, &source).unwrap();

        assert!(uninstall_with(&layout).unwrap());
        assert!(fs::symlink_metadata(&status.command_path).is_err());
        assert!(status.binary_path.is_file(), "the installed app stays");
        assert!(!uninstall_with(&layout).unwrap());
    }

    #[test]
    fn foreign_file_is_a_conflict_and_is_never_overwritten() {
        let home = tempfile::tempdir().unwrap();
        let source = source_binary(home.path());
        let command = command_path(home.path());
        fs::create_dir_all(command.parent().unwrap()).unwrap();
        fs::write(&command, b"#!/bin/sh\necho somebody else\n").unwrap();
        let layout = layout_in(home.path(), "/usr/bin");

        let status = status_with(&layout).unwrap();
        assert!(!status.installed);
        assert!(!status.stale);
        assert!(status.conflict);
        assert_eq!(status.link_target, None);

        let error = install_with(&layout, &source).unwrap_err();
        assert!(format!("{error:#}").contains("not created by Miter"));
        assert_eq!(
            fs::read(&command).unwrap(),
            b"#!/bin/sh\necho somebody else\n"
        );
        assert!(
            !binary_path(home.path()).exists(),
            "a conflict must be detected before the app binary is written"
        );
        assert!(!uninstall_with(&layout).unwrap());
        assert!(command.is_file());
    }

    #[test]
    fn dangling_foreign_link_is_a_conflict_and_is_never_overwritten() {
        let home = tempfile::tempdir().unwrap();
        let source = source_binary(home.path());
        let command = command_path(home.path());
        let elsewhere = home.path().join("elsewhere").join(COMMAND_NAME);
        fs::create_dir_all(command.parent().unwrap()).unwrap();
        symlink(&elsewhere, &command).unwrap();
        let layout = layout_in(home.path(), "/usr/bin");

        let status = status_with(&layout).unwrap();
        assert!(!status.installed);
        assert!(!status.stale);
        assert!(status.conflict);
        assert_eq!(status.link_target, Some(elsewhere.clone()));

        assert!(install_with(&layout, &source).is_err());
        assert_eq!(fs::read_link(&command).unwrap(), elsewhere);
        assert!(fs::symlink_metadata(&command).unwrap().is_symlink());
        assert!(!uninstall_with(&layout).unwrap());
        assert!(fs::symlink_metadata(&command).unwrap().is_symlink());
    }

    #[test]
    fn our_stale_link_is_repaired() {
        let home = tempfile::tempdir().unwrap();
        let source = source_binary(home.path());
        let command = command_path(home.path());
        let old = install_dir(home.path()).join("old-misaki-native");
        fs::create_dir_all(command.parent().unwrap()).unwrap();
        fs::create_dir_all(old.parent().unwrap()).unwrap();
        symlink(&old, &command).unwrap();
        let layout = layout_in(home.path(), "/usr/bin");

        let stale = status_with(&layout).unwrap();
        assert!(!stale.installed);
        assert!(stale.stale);
        assert!(!stale.conflict);
        assert_eq!(stale.link_target, Some(old));

        let status = install_with(&layout, &source).unwrap();
        assert!(status.installed);
        assert!(!status.stale);
        assert_eq!(
            fs::read_link(&status.command_path).unwrap(),
            binary_path(home.path())
        );
    }

    #[test]
    fn installed_link_with_missing_binary_is_reported_separately() {
        let home = tempfile::tempdir().unwrap();
        let command = command_path(home.path());
        fs::create_dir_all(command.parent().unwrap()).unwrap();
        symlink(binary_path(home.path()), &command).unwrap();
        let layout = layout_in(home.path(), "/usr/bin");

        let status = status_with(&layout).unwrap();
        assert!(status.installed);
        assert!(!status.binary_installed);
        assert!(!status.conflict);
    }

    #[test]
    fn missing_source_writes_nothing() {
        let home = tempfile::tempdir().unwrap();
        let missing = home.path().join("gone").join(COMMAND_NAME);
        let layout = layout_in(home.path(), "/usr/bin");

        assert!(install_with(&layout, &missing).is_err());
        assert!(!home.path().join(".local").exists());
    }
}
