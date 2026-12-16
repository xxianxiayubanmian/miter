//! Settings page for the external `miter` CLI and Agent Skills.
//!
//! Everything here is an explicit user action: the enable switch is only read
//! when Settings is applied, the PATH link is still managed by
//! `crate::path_command`, and skill files are written only after a button is
//! pressed. A skill is recognised as ours by its marker, so an unrelated
//! `SKILL.md` is never overwritten or removed.

use crate::{model, path_command, ui};
use anyhow::{Context, Result, bail};
use gtk::{pango, prelude::*};
use std::{fs, io::Write, path::PathBuf, rc::Rc};

const SKILL_MARKER: &str = "<!-- miter-managed-skill: 1 -->";

const SKILL_TEXT: &str = r#"---
name: miter
description: Use saved Miter connections for user-authorized SSH sessions and routine remote administration.
---
<!-- miter-managed-skill: 1 -->

# Miter CLI

Miter 的外部 CLI 使用本机已保存的 SSH 连接，不会输出已保存的凭据。首次连接的目标主机密钥确认由 Miter 图形界面完成。

## 1 适用场景

- **授权操作**：仅在用户明确要求时使用，执行用户指定的日常查看、排障或维护命令。
- **禁止行为**：不要扫描网络、猜测凭据、绕过主机密钥校验，或执行未经用户授权的攻击性操作。
- **保存连接**：只使用 `miter list` 中已有的主机，不自行拼接其他地址。

## 2 常用命令

```bash
miter list --json
miter connect 'VPS 的主机 ID'
miter exec 'VPS 的主机 ID' -- 'uptime && df -h'
```

将示例中的主机 ID 替换为 `miter list` 返回的 ID 或完全一致的名称。`miter connect` 在交互式终端打开 SSH；`miter exec` 执行命令后返回远端退出码。设置中的「启用外部 CLI」必须先打开并应用。

## 3 只读示例

先列出已保存的主机：

```bash
miter list --json
```

查看其中一台主机的运行时间和磁盘占用：

```bash
miter exec 'VPS 的主机 ID' -- 'uptime && df -h'
```

## 4 安全边界

- **主机校验**：CLI 不提供跳过主机密钥校验的选项；未知指纹必须先在图形界面完成确认。
- **凭据**：密码、私钥口令等只用于已保存连接，不会写入日志或命令输出。
- **范围**：只执行用户明确指定并授权的命令；需要交互式操作时使用 `miter connect`。
"#;

#[derive(Clone)]
struct Target {
    name: &'static str,
    detail: &'static str,
    dir: PathBuf,
    file: PathBuf,
}

struct SkillRow {
    target: Target,
    status: gtk::Label,
    install: gtk::Button,
    remove: gtk::Button,
}

pub(crate) struct CliPage {
    pub(crate) widget: gtk::Box,
    pub(crate) enabled: gtk::Switch,
}

pub(crate) fn page(enabled: bool) -> CliPage {
    let body = gtk::Box::new(gtk::Orientation::Vertical, 14);
    let access = grid();
    access.attach(&ui::text("外部访问", "settings-card-title"), 0, 0, 2, 1);
    let toggle = gtk::Switch::new();
    toggle.set_active(enabled);
    toggle.set_halign(gtk::Align::End);
    toggle.set_valign(gtk::Align::Center);
    if let Some(accessible) = toggle.accessible() {
        accessible.set_name("启用外部 CLI");
    }
    ui::field(&access, 1, "启用外部 CLI", &toggle);
    access.attach(
        &wrapping(
            "应用后，以当前系统用户运行的 CLI 可使用已保存的 SSH 连接。仅将此命令交给受信任的 Agent；目标主机仍须通过密钥校验。",
            "dialog-description",
        ),
        0,
        2,
        2,
        1,
    );
    body.pack_start(&access, false, false, 0);

    let skills = grid();
    let skill_actions = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    let refresh = gtk::Button::with_label("检查状态");
    let copy = gtk::Button::with_label("复制技能内容");
    refresh.set_can_focus(false);
    copy.set_can_focus(false);
    ui::class(&refresh, "settings-action-btn");
    ui::class(&copy, "settings-action-btn");
    skill_actions.pack_start(
        &ui::text("Agent Skills", "settings-card-title"),
        true,
        true,
        0,
    );
    skill_actions.pack_start(&refresh, false, false, 0);
    skill_actions.pack_start(&copy, false, false, 0);
    skills.attach(&skill_actions, 0, 0, 2, 1);
    let skill_notice = wrapping("安装技能不会开启 CLI 或修改 Shell 配置。", "tool-secondary");
    skills.attach(&skill_notice, 0, 1, 2, 1);
    let target_rows = gtk::Box::new(gtk::Orientation::Vertical, 8);
    target_rows.set_hexpand(true);
    let mut rows = Vec::new();
    let targets = targets();
    for target in targets {
        let row = gtk::Box::new(gtk::Orientation::Horizontal, 12);
        ui::class(&row, "settings-list-row");
        let info = gtk::Box::new(gtk::Orientation::Vertical, 3);
        let heading = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        let name = ui::narrow(target.name, "settings-item-name");
        name.set_tooltip_text(Some(target.name));
        heading.pack_start(&name, false, false, 0);
        let detail = ui::narrow(target.detail, "tool-secondary");
        detail.set_tooltip_text(Some(target.detail));
        heading.pack_start(&detail, true, true, 0);
        info.pack_start(&heading, false, false, 0);
        let path = ui::text(&display_path(&target.file), "settings-path");
        path.set_selectable(true);
        path.set_ellipsize(pango::EllipsizeMode::Middle);
        path.set_tooltip_text(Some(&target.file.to_string_lossy()));
        info.pack_start(&path, false, false, 0);
        let status = wrapping("", "tool-secondary");
        info.pack_start(&status, false, false, 0);
        let actions = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        actions.set_valign(gtk::Align::Center);
        let install = gtk::Button::new();
        let remove = gtk::Button::with_label("移除");
        install.set_can_focus(false);
        remove.set_can_focus(false);
        ui::class(&install, "settings-action-btn");
        ui::class(&remove, "settings-action-btn");
        if let Some(accessible) = install.accessible() {
            accessible.set_name(&format!("安装 {} 技能", target.name));
        }
        if let Some(accessible) = remove.accessible() {
            accessible.set_name(&format!("移除 {} 技能", target.name));
        }
        actions.pack_start(&install, false, false, 0);
        actions.pack_start(&remove, false, false, 0);
        row.pack_start(&info, true, true, 0);
        row.pack_start(&actions, false, false, 0);
        target_rows.pack_start(&row, false, false, 0);
        rows.push(SkillRow {
            target,
            status,
            install,
            remove,
        });
    }
    skills.attach(&target_rows, 0, 2, 2, 1);
    body.pack_start(&skills, false, false, 0);

    let usage = grid();
    usage.attach(&ui::text("命令行用法", "settings-card-title"), 0, 0, 2, 1);
    usage.attach(
        &wrapping(
            "先列出连接，再按主机 ID 或完全一致的名称连接或执行命令。",
            "dialog-description",
        ),
        0,
        1,
        2,
        1,
    );
    let commands = wrapping(
        "miter list --json\nmiter connect '主机 ID'\nmiter exec '主机 ID' -- 'uptime'",
        "settings-example",
    );
    commands.set_selectable(true);
    commands.set_hexpand(true);
    usage.attach(&commands, 0, 2, 2, 1);
    body.pack_start(&usage, false, false, 0);

    let binary = grid();
    binary.attach(&ui::text("命令行工具", "settings-card-title"), 0, 0, 2, 1);
    binary.attach(&path_command_controls(), 0, 1, 2, 1);
    body.pack_start(&binary, false, false, 0);

    let rows = Rc::new(rows);
    refresh_skills(&rows);
    for row in rows.iter() {
        wire_skill_action(
            &row.install,
            &row.target,
            &rows,
            &skill_notice,
            &refresh,
            "正在安装技能…",
            "技能已安装。",
            install_skill,
        );
        wire_skill_action(
            &row.remove,
            &row.target,
            &rows,
            &skill_notice,
            &refresh,
            "正在移除技能…",
            "已移除 Miter 技能。",
            remove_skill,
        );
    }
    refresh.connect_clicked(move |_| refresh_skills(&rows));

    copy.connect_clicked({
        let notice = skill_notice.downgrade();
        move |_| {
            let clipboard = gtk::Clipboard::get(&gtk::gdk::SELECTION_CLIPBOARD);
            clipboard.set_text(SKILL_TEXT);
            clipboard.store();
            if let Some(notice) = notice.upgrade() {
                set_notice(&notice, "已复制 SKILL.md 内容。", false);
            }
        }
    });

    CliPage {
        widget: body,
        enabled: toggle,
    }
}

fn targets() -> Vec<Target> {
    let home = model::home_dir();
    [
        ("Pi", "默认用户级技能目录", ".pi/agent/skills/miter"),
        ("omp", "默认用户级技能目录", ".omp/agent/skills/miter"),
        (
            "通用 Agent Skills",
            "标准用户级技能目录",
            ".agents/skills/miter",
        ),
        ("Claude Code", "用户级技能目录", ".claude/skills/miter"),
        ("Codex", "专用技能目录", ".codex/skills/miter"),
        ("Cursor", "用户级技能目录", ".cursor/skills/miter"),
        ("DeepSeek Harness", "专用技能目录", ".dsh/skills/miter"),
        ("Gemini CLI", "用户级技能目录", ".gemini/skills/miter"),
    ]
    .into_iter()
    .map(|(name, detail, relative)| {
        let dir = home.join(relative);
        Target {
            name,
            detail,
            file: dir.join("SKILL.md"),
            dir,
        }
    })
    .collect()
}

fn path_command_controls() -> gtk::Box {
    let body = gtk::Box::new(gtk::Orientation::Vertical, 6);
    body.set_hexpand(true);
    let status = wrapping("", "tool-secondary");
    let location = wrapping("", "settings-path");
    location.set_selectable(true);
    let binary = wrapping("", "settings-path");
    binary.set_selectable(true);
    let buttons = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    let install = gtk::Button::with_label("安装命令");
    let remove = gtk::Button::with_label("移除命令");
    ui::class(&install, "settings-action-btn");
    ui::class(&remove, "settings-action-btn");
    buttons.pack_start(&install, false, false, 0);
    buttons.pack_start(&remove, false, false, 0);
    for label in [&status, &location, &binary] {
        body.pack_start(label, false, false, 0);
    }
    body.pack_start(&buttons, false, false, 0);
    update_path_command(&status, &location, &binary, &install, &remove);
    for (button, operation) in [
        (&install, path_command::install as fn() -> _),
        (&remove, path_command::uninstall as fn() -> _),
    ] {
        let status = status.downgrade();
        let location = location.downgrade();
        let binary = binary.downgrade();
        let install = install.downgrade();
        let remove = remove.downgrade();
        button.connect_clicked(move |_| {
            let (Some(status), Some(location), Some(binary), Some(install), Some(remove)) = (
                status.upgrade(),
                location.upgrade(),
                binary.upgrade(),
                install.upgrade(),
                remove.upgrade(),
            ) else {
                return;
            };
            install.set_sensitive(false);
            remove.set_sensitive(false);
            status.set_text("正在更新命令…");
            let (status, location, binary, install, remove) = (
                status.downgrade(),
                location.downgrade(),
                binary.downgrade(),
                install.downgrade(),
                remove.downgrade(),
            );
            ui::background_work(operation, move |result| {
                if let (Some(status), Some(location), Some(binary), Some(install), Some(remove)) = (
                    status.upgrade(),
                    location.upgrade(),
                    binary.upgrade(),
                    install.upgrade(),
                    remove.upgrade(),
                ) {
                    update_path_command(&status, &location, &binary, &install, &remove);
                    if let Err(error) = result {
                        let existing = status.text();
                        status.set_text(&format!("未能更新命令：{error}\n{existing}"));
                    }
                }
            });
        });
    }
    body
}

fn update_path_command(
    status: &gtk::Label,
    location: &gtk::Label,
    binary: &gtk::Label,
    install: &gtk::Button,
    remove: &gtk::Button,
) {
    match path_command::status() {
        Ok(info) => {
            location.set_text(&format!("命令：{}", info.command_path.display()));
            binary.set_text(&format!("程序：{}", info.binary_path.display()));
            let message = if info.conflict {
                if cfg!(windows) {
                    "PATH 中已有其他 miter 命令，不会覆盖。".into()
                } else {
                    "目标路径已被其他文件或链接占用，不会覆盖。".into()
                }
            } else if info.stale || (info.installed && !info.binary_installed) {
                "命令状态需要修复。".into()
            } else if info.installed && !info.in_path && cfg!(windows) {
                "已加入当前用户 PATH。请打开新的终端运行 miter。".into()
            } else if info.installed && !info.in_path {
                format!(
                    "已安装。当前 PATH 未包含 {}；请在 Shell 配置中加入该目录。",
                    info.bin_dir.display()
                )
            } else if info.installed {
                "已安装，可运行 miter。".into()
            } else {
                if cfg!(windows) {
                    "未安装。点击后将程序目录加入当前用户 PATH，不移动程序文件。".into()
                } else {
                    "未安装。只修改用户目录下的 miter 链接，不修改 Shell 配置。".into()
                }
            };
            status.set_text(&message);
            install.set_label(
                if info.stale || (info.installed && !info.binary_installed) {
                    "修复命令"
                } else {
                    "安装命令"
                },
            );
            install.set_sensitive(!info.conflict && (!info.installed || !info.binary_installed));
            remove.set_sensitive(info.installed || info.stale);
        }
        Err(error) => {
            status.set_text(&format!("无法读取命令状态：{error}"));
            location.set_text("");
            binary.set_text("");
            install.set_sensitive(false);
            remove.set_sensitive(false);
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SkillState {
    Missing,
    Current,
    Stale,
    Foreign,
}

fn refresh_skills(rows: &[SkillRow]) {
    for row in rows {
        let state = inspect_skill(&row.target);
        let (status, install_label, install_enabled, remove_enabled) = match &state {
            Ok(SkillState::Missing) => ("未安装。", "一键安装", true, false),
            Ok(SkillState::Current) => ("已安装当前版本。", "已安装", false, true),
            Ok(SkillState::Stale) => ("已安装旧版本，可更新。", "更新", true, true),
            Ok(SkillState::Foreign) => (
                "已有其他内容，未覆盖。只会移除 Miter 创建的文件。",
                "一键安装",
                false,
                false,
            ),
            Err(_) => ("无法检查：见下方错误。", "一键安装", false, false),
        };
        row.status.set_text(status);
        row.install.set_label(install_label);
        row.install.set_sensitive(install_enabled);
        row.remove.set_sensitive(remove_enabled);
        row.install
            .set_tooltip_text(Some(if matches!(&state, Ok(SkillState::Foreign)) {
                "该路径已有其他内容，不会覆盖。"
            } else {
                "将 Miter 技能写入此 Agent 的用户级技能目录。"
            }));
        row.remove
            .set_tooltip_text(Some("只移除带 Miter 标记的技能文件，不删除其他内容。"));
        if let Err(error) = &state {
            row.status.set_text(&format!("无法检查：{error}"));
        }
    }
}

fn inspect_skill(target: &Target) -> Result<SkillState> {
    match fs::symlink_metadata(&target.dir) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(SkillState::Missing);
        }
        Err(error) => {
            return Err(error).with_context(|| format!("无法读取 {}", target.dir.display()));
        }
        Ok(meta) if meta.file_type().is_symlink() || !meta.is_dir() => {
            return Ok(SkillState::Foreign);
        }
        Ok(_) => {}
    }
    match fs::symlink_metadata(&target.file) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(SkillState::Missing),
        Err(error) => Err(error).with_context(|| format!("无法读取 {}", target.file.display())),
        Ok(meta) if meta.file_type().is_symlink() || !meta.is_file() => Ok(SkillState::Foreign),
        Ok(meta) if meta.len() > 64 * 1024 => Ok(SkillState::Foreign),
        Ok(_) => {
            let text = fs::read_to_string(&target.file)
                .with_context(|| format!("无法读取 {}", target.file.display()))?;
            if text.lines().nth(4) != Some(SKILL_MARKER) {
                Ok(SkillState::Foreign)
            } else if text == SKILL_TEXT {
                Ok(SkillState::Current)
            } else {
                Ok(SkillState::Stale)
            }
        }
    }
}

fn install_skill(target: &Target) -> Result<()> {
    match inspect_skill(target)? {
        SkillState::Current => return Ok(()),
        SkillState::Missing | SkillState::Stale => (),
        SkillState::Foreign => bail!("{} 已有其他内容，未覆盖", target.file.display()),
    }
    fs::create_dir_all(&target.dir)
        .with_context(|| format!("无法创建 {}", target.dir.display()))?;
    let mut temporary = tempfile::NamedTempFile::new_in(&target.dir)
        .with_context(|| format!("无法在 {} 创建临时文件", target.dir.display()))?;
    temporary
        .write_all(SKILL_TEXT.as_bytes())
        .context("无法写入技能文件")?;
    temporary.as_file().sync_all().context("无法刷新技能文件")?;
    match inspect_skill(target)? {
        SkillState::Missing => temporary.persist_noclobber(&target.file),
        SkillState::Stale => temporary.persist(&target.file),
        SkillState::Current => return Ok(()),
        SkillState::Foreign => bail!("{} 已有其他内容，未覆盖", target.file.display()),
    }
    .with_context(|| format!("无法写入 {}", target.file.display()))?;
    Ok(())
}

fn remove_skill(target: &Target) -> Result<()> {
    match inspect_skill(target)? {
        SkillState::Missing => (),
        SkillState::Current | SkillState::Stale => fs::remove_file(&target.file)
            .with_context(|| format!("无法移除 {}", target.file.display()))?,
        SkillState::Foreign => bail!("{} 不是 Miter 创建的技能，未移除", target.file.display()),
    }
    Ok(())
}

fn wire_skill_action(
    button: &gtk::Button,
    target: &Target,
    rows: &Rc<Vec<SkillRow>>,
    notice: &gtk::Label,
    refresh: &gtk::Button,
    progress: &'static str,
    success: &'static str,
    operation: fn(&Target) -> Result<()>,
) {
    let target = target.clone();
    let rows = Rc::downgrade(rows);
    let notice = notice.clone();
    let refresh = refresh.downgrade();
    button.connect_clicked(move |_| {
        let Some(rows_ready) = rows.upgrade() else {
            return;
        };
        if let Some(refresh) = refresh.upgrade() {
            refresh.set_sensitive(false);
        }
        for row in rows_ready.iter() {
            row.install.set_sensitive(false);
            row.remove.set_sensitive(false);
        }
        if let Some(row) = rows_ready.iter().find(|row| row.target.file == target.file) {
            row.status.set_text(progress);
        }
        set_notice(&notice, progress, false);
        let target = target.clone();
        let notice = notice.clone();
        let refresh = refresh.clone();
        ui::background_work(
            move || operation(&target),
            move |result| {
                match result {
                    Ok(()) => set_notice(&notice, success, false),
                    Err(error) => set_notice(&notice, &format!("操作失败：{error:#}"), true),
                }
                refresh_skills(&rows_ready);
                if let Some(refresh) = refresh.upgrade() {
                    refresh.set_sensitive(true);
                }
            },
        );
    });
}

fn set_notice(label: &gtk::Label, text: &str, error: bool) {
    label.set_text(text);
    if error {
        ui::class(label, "danger");
    } else {
        label.style_context().remove_class("danger");
    }
}

fn display_path(path: &std::path::Path) -> String {
    let home = model::home_dir();
    match path.strip_prefix(&home) {
        Ok(rest) => std::path::Path::new("~").join(rest).display().to_string(),
        Err(_) => path.display().to_string(),
    }
}

fn grid() -> gtk::Grid {
    let grid = gtk::Grid::new();
    ui::class(&grid, "settings-card");
    grid.set_hexpand(true);
    grid.set_column_spacing(18);
    grid.set_row_spacing(11);
    grid
}

fn wrapping(text: &str, style: &str) -> gtk::Label {
    let label = ui::text(text, style);
    label.set_line_wrap(true);
    label.set_line_wrap_mode(pango::WrapMode::WordChar);
    label.set_max_width_chars(64);
    label
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target(dir: PathBuf) -> Target {
        Target {
            name: "test",
            detail: "",
            file: dir.join("SKILL.md"),
            dir,
        }
    }

    #[test]
    fn installs_updates_and_removes_owned_skill() {
        let home = tempfile::tempdir().expect("temp home");
        let target = target(home.path().join(".agents/skills/miter"));
        assert!(matches!(inspect_skill(&target), Ok(SkillState::Missing)));
        install_skill(&target).expect("install");
        assert!(matches!(inspect_skill(&target), Ok(SkillState::Current)));
        fs::write(
            &target.file,
            SKILL_TEXT.replace("## 4 安全边界", "## 4 安全边界（旧）"),
        )
        .expect("write stale");
        assert!(matches!(inspect_skill(&target), Ok(SkillState::Stale)));
        install_skill(&target).expect("update");
        assert!(matches!(inspect_skill(&target), Ok(SkillState::Current)));
        remove_skill(&target).expect("remove");
        assert!(matches!(inspect_skill(&target), Ok(SkillState::Missing)));
    }

    #[test]
    fn never_overwrites_or_removes_a_foreign_skill() {
        let home = tempfile::tempdir().expect("temp home");
        let dir = home.path().join(".claude/skills/miter");
        fs::create_dir_all(&dir).expect("skill dir");
        let foreign = "---\nname: other\ndescription: Not Miter.\n---\n";
        fs::write(dir.join("SKILL.md"), foreign).expect("foreign skill");
        let target = target(dir);
        assert!(matches!(inspect_skill(&target), Ok(SkillState::Foreign)));
        assert!(install_skill(&target).is_err());
        assert_eq!(fs::read_to_string(&target.file).expect("read"), foreign);
        assert!(remove_skill(&target).is_err());
        assert_eq!(fs::read_to_string(&target.file).expect("read"), foreign);
    }

    #[test]
    fn removal_leaves_unrelated_files_and_directories() {
        let home = tempfile::tempdir().expect("temp home");
        let target = target(home.path().join(".gemini/skills/miter"));
        install_skill(&target).expect("install");
        let notes = target.dir.join("notes.txt");
        fs::write(&notes, "keep me").expect("notes");
        remove_skill(&target).expect("remove");
        assert!(!target.file.exists());
        assert_eq!(fs::read_to_string(&notes).expect("notes"), "keep me");
    }
}
