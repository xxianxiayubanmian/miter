mod cli_settings;

use crate::{
    model::{Bookmark, HighlightRule, QuickCommand, WorkspaceData},
    profile::{self, Import},
    protocol, proxy, ui,
    wallpaper::Wallpaper,
};
use anyhow::{Result, ensure};
use gtk::{pango, prelude::*};
use std::{
    cell::RefCell,
    fs,
    path::{Path, PathBuf},
    rc::Rc,
};
use zeroize::Zeroizing;

const ACCEPT: gtk::ResponseType = gtk::ResponseType::Accept;
const CANCEL: gtk::ResponseType = gtk::ResponseType::Cancel;
const SAVE: gtk::ResponseType = gtk::ResponseType::Other(1);
const REMOVE: gtk::ResponseType = gtk::ResponseType::Other(2);
const IMPORT: gtk::ResponseType = gtk::ResponseType::Other(3);
const EXPORT: gtk::ResponseType = gtk::ResponseType::Other(4);

pub enum ConnectionAction {
    Connect(Bookmark),
    Save(Bookmark),
    Remove,
}

pub fn connection(
    parent: &gtk::ApplicationWindow,
    current: Option<&Bookmark>,
    groups: &[String],
    icon_dir: &Path,
) -> Option<ConnectionAction> {
    let initial = current.cloned().unwrap_or_default();
    let dialog = ui::dialogue(
        if current.is_some() {
            "编辑主机"
        } else {
            "新建主机"
        },
        parent,
        &[("取消", CANCEL), ("保存", SAVE), ("连接", ACCEPT)],
    );
    if current.is_some() {
        ui::class(&dialog.add_button("删除书签", REMOVE), "danger");
    }
    dialog.set_default_size(640, 760);
    dialog.set_default_response(ACCEPT);
    let content = dialog.content_area();
    let form = gtk::Box::new(gtk::Orientation::Vertical, 16);
    ui::bounds(&form, 22, 24, 22);
    form.pack_start(&ui::text("连接资料", "heading"), false, false, 0);
    form.pack_start(
        &wrapping(
            "立即连接，或把这组参数保存到左侧的连接列表。",
            "dialog-description",
        ),
        false,
        false,
        0,
    );
    let basics = grid();
    let kind = gtk::ComboBoxText::new();
    for (id, label) in [
        ("ssh", "SSH / SFTP"),
        ("sftp", "仅 SFTP"),
        ("ftps", "FTPS"),
        ("local", "本地终端"),
        ("serial", "串口"),
        ("telnet", "Telnet"),
        ("ftp", "FTP / FTPS"),
        ("rdp", "RDP"),
        ("vnc", "VNC"),
        ("spice", "SPICE"),
        ("web", "网页"),
    ] {
        kind.append(Some(id), label);
    }
    if !kind.set_active_id(Some(initial.protocol())) {
        kind.set_active_id(Some("ssh"));
    }
    let protocol_label = gtk::Label::with_mnemonic("协议");
    ui::class(&protocol_label, "field-label");
    protocol_label.set_xalign(0.0);
    basics.attach(&protocol_label, 0, 0, 1, 1);
    let protocol_row = gtk::Box::new(gtk::Orientation::Horizontal, 5);
    let protocol_buttons = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    for (id, label) in [
        ("ssh", "SSH"),
        ("sftp", "SFTP"),
        ("telnet", "Telnet"),
        ("serial", "串口"),
        ("local", "本地"),
    ] {
        let button = gtk::Button::with_label(label);
        ui::class(&button, "protocol-choice");
        let kind = kind.clone();
        let id = id.to_string();
        let clicked = id.clone();
        button.connect_clicked(move |_| {
            kind.set_active_id(Some(&clicked));
        });
        protocol_row.pack_start(&button, false, false, 0);
        protocol_buttons.borrow_mut().push((id, button));
    }
    let more = gtk::ComboBoxText::new();
    more.append(Some("none"), "其他协议");
    for (id, label) in [
        ("ftp", "FTP"),
        ("ftps", "FTPS"),
        ("rdp", "RDP"),
        ("vnc", "VNC"),
        ("spice", "SPICE"),
        ("web", "网页"),
    ] {
        more.append(Some(id), label);
    }
    more.set_tooltip_text(Some("其他协议"));
    let kind_for_more = kind.clone();
    more.connect_changed(move |combo| {
        if let Some(id) = combo.active_id()
            && id != "none"
        {
            kind_for_more.set_active_id(Some(&id));
        }
    });
    protocol_row.pack_end(&more, false, false, 0);
    basics.attach(&protocol_row, 1, 0, 1, 1);
    let buttons = protocol_buttons.clone();
    let more_for_kind = more.clone();
    kind.connect_changed(move |kind| {
        let active = kind.active_id().unwrap_or_default();
        for (id, button) in buttons.borrow().iter() {
            if id == &active {
                ui::class(button, "active");
            } else {
                button.style_context().remove_class("active");
            }
        }
        if ["ftp", "ftps", "rdp", "vnc", "spice", "web"].contains(&active.as_str()) {
            more_for_kind.set_active_id(Some(&active));
        } else {
            more_for_kind.set_active_id(Some("none"));
        }
    });
    // The hidden combo keeps the existing protocol-specific save and
    // visibility logic; the segmented buttons above drive it.
    kind.set_no_show_all(true);
    kind.hide();
    if more.active_id().is_none() {
        more.set_active_id(Some("none"));
    }
    let current_kind = kind.active_id().unwrap_or_else(|| "ssh".into());
    kind.set_active_id(None);
    kind.set_active_id(Some(&current_kind));
    let title = entry(&initial.title, "如 生产服务器");
    let icon_button = gtk::Button::new();
    ui::class(&icon_button, "host-icon-button");
    icon_button.set_tooltip_text(Some("选择主机图标"));
    if let Some(accessible) = icon_button.accessible() {
        accessible.set_name("选择主机图标");
    }
    let icon_id = Rc::new(RefCell::new(initial.icon.clone()));
    render_host_icon(&icon_button, &icon_id.borrow(), icon_dir);
    let parent_window: gtk::Window = parent.clone().upcast();
    let icon_id2 = icon_id.clone();
    let folder = icon_dir.to_path_buf();
    let chooser_parent = parent_window.clone();
    let button = icon_button.clone();
    icon_button.connect_clicked(move |_| {
        let parent = chooser_parent.clone();
        let current = icon_id2.borrow().clone();
        if let Some(id) = host_icon_picker(&parent, &current, &folder) {
            icon_id2.replace(id.clone());
            render_host_icon(&button, &id, &folder);
        }
    });
    let name_label = gtk::Label::with_mnemonic("名称");
    ui::class(&name_label, "field-label");
    name_label.set_mnemonic_widget(Some(&title));
    name_label.set_xalign(0.0);
    basics.attach(&name_label, 0, 1, 1, 1);
    let name_row = gtk::Box::new(gtk::Orientation::Horizontal, 9);
    name_row.pack_start(&icon_button, false, false, 0);
    name_row.pack_start(&title, true, true, 0);
    basics.attach(&name_row, 1, 1, 1, 1);
    let group = gtk::ComboBoxText::with_entry();
    for name in groups {
        group.append(Some(name), name);
    }
    if initial.group.is_empty() {
        if let Some(entry) = group.child().and_then(|w| w.downcast::<gtk::Entry>().ok()) {
            entry.set_placeholder_text(Some("未分组"));
        }
    } else if !group.set_active_id(Some(&initial.group))
        && let Some(entry) = group.child().and_then(|w| w.downcast::<gtk::Entry>().ok())
    {
        entry.set_text(&initial.group);
    }
    ui::field(&basics, 2, "分组", &group);
    let description = gtk::TextView::new();
    description.set_wrap_mode(gtk::WrapMode::WordChar);
    description.set_size_request(-1, 76);
    description
        .buffer()
        .expect("text buffer")
        .set_text(&initial.description);
    let notes = gtk::ScrolledWindow::new(gtk::Adjustment::NONE, gtk::Adjustment::NONE);
    notes.set_policy(gtk::PolicyType::Never, gtk::PolicyType::Automatic);
    notes.set_size_request(-1, 76);
    notes.add(&description);
    ui::class(&notes, "notes-field");
    ui::field(&basics, 3, "备注", &notes);
    form.pack_start(&basics, false, false, 0);

    let details = gtk::Stack::new();
    details.set_hhomogeneous(true);
    details.set_vhomogeneous(false);
    let network = grid();
    let host = entry(&initial.host, "如 server.example.com，或 SSH 配置中的别名");
    let port = entry(
        &if initial.port == 0 {
            String::new()
        } else {
            initial.port.to_string()
        },
        "默认端口",
    );
    port.set_input_purpose(gtk::InputPurpose::Digits);
    let user = entry(&initial.username, "可选，SSH 可沿用本地用户名");
    let password = secret(&initial.password, "留空则连接时输入（SSH / RDP）");
    let domain = entry(&initial.domain, "可选");
    let secure = gtk::CheckButton::with_label("显式 FTPS（校验服务端证书）");
    secure.set_active(initial.secure || initial.protocol() == "ftps");
    let view = gtk::CheckButton::with_label("仅查看");
    view.set_active(initial.view_only);
    ui::field(&network, 0, "主机", &host);
    ui::field(&network, 1, "端口", &port);
    ui::field(&network, 2, "用户名", &user);
    ui::field(&network, 3, "密码", &password);
    ui::field(&network, 4, "域", &domain);
    ui::field(&network, 5, "传输加密", &secure);
    ui::field(&network, 6, "远程显示", &view);
    let session_proxy = secret(&initial.proxy, "留空继承全局代理");
    session_proxy.set_input_purpose(gtk::InputPurpose::Url);
    ui::field(&network, 8, "连接代理", &session_proxy);
    let ssh = gtk::Expander::new(Some("SSH 高级选项"));
    let ssh_grid = grid();
    let key = entry(&initial.private_key_path, "OpenSSH 私钥路径");
    let key_password = secret(&initial.passphrase, "私钥口令（可选）");
    let jump = entry(&initial.proxy_jump, "user@jump.example.com:22");
    let remote = entry(&initial.start_directory, "默认使用远程主目录");
    let x11 = gtk::CheckButton::with_label("允许 X11 转发");
    x11.set_active(initial.x11);
    let forward = gtk::CheckButton::with_label("转发 SSH agent（仅用于可信主机）");
    forward.set_active(initial.agent_forward);
    let enable_ssh = gtk::CheckButton::with_label("打开 SSH 终端");
    let enable_sftp = gtk::CheckButton::with_label("启用图形 SFTP");
    enable_ssh.set_active(initial.enable_ssh != Some(false));
    enable_sftp.set_active(initial.enable_sftp != Some(false));
    ui::field(&ssh_grid, 0, "私钥", &key);
    ui::field(&ssh_grid, 1, "口令", &key_password);
    ui::field(&ssh_grid, 2, "跳板机", &jump);
    ui::field(&ssh_grid, 3, "远程目录", &remote);
    ui::field(&ssh_grid, 4, "会话", &enable_ssh);
    ui::field(&ssh_grid, 5, "文件", &enable_sftp);
    ui::field(&ssh_grid, 6, "X11", &x11);
    ui::field(&ssh_grid, 7, "Agent", &forward);
    ssh.add(&ssh_grid);
    network.attach(&ssh, 0, 7, 2, 1);
    details.add_named(&network, "network");

    let local_form = grid();
    let shell = entry(&initial.exec_linux, "留空使用全局 Shell");
    let args = gtk::TextView::new();
    args.set_monospace(true);
    args.set_size_request(-1, 70);
    args.buffer()
        .expect("text buffer")
        .set_text(&initial.exec_linux_args.join("\n"));
    ui::field(&local_form, 0, "Shell", &shell);
    ui::field(&local_form, 1, "参数（每行一个）", &args);
    details.add_named(&local_form, "local");
    let web = grid();
    let url = entry(&initial.url, "https://example.com");
    ui::field(&web, 0, "网页地址", &url);
    details.add_named(&web, "web");
    let serial = grid();
    let device = entry(
        &initial.path,
        if cfg!(windows) {
            "COM3"
        } else if cfg!(target_os = "macos") {
            "/dev/cu.usbserial"
        } else {
            "/dev/ttyUSB0"
        },
    );
    let baud = gtk::SpinButton::with_range(50.0, 4_000_000.0, 1.0);
    baud.set_value(f64::from(if initial.baud_rate == 0 {
        9600
    } else {
        initial.baud_rate
    }));
    let bits = combo(
        &[("5", "5"), ("6", "6"), ("7", "7"), ("8", "8")],
        &initial.data_bits.max(5).to_string(),
        "8",
    );
    if initial.data_bits == 0 {
        bits.set_active_id(Some("8"));
    }
    let stop = combo(
        &[("1", "1"), ("2", "2")],
        &initial.stop_bits.to_string(),
        "1",
    );
    let parity = combo(
        &[("none", "无"), ("even", "偶校验"), ("odd", "奇校验")],
        &initial.parity,
        "none",
    );
    let flow = combo(
        &[
            ("none", "无"),
            ("hardware", "RTS / CTS"),
            ("software", "XON / XOFF"),
        ],
        if initial.rtscts {
            "hardware"
        } else if initial.xon || initial.xoff {
            "software"
        } else {
            "none"
        },
        "none",
    );
    let tx = combo(
        &[("cr", "CR"), ("lf", "LF"), ("crlf", "CRLF")],
        match initial.tx_line_ending.as_str() {
            "\n" => "lf",
            "\r\n" => "crlf",
            s => s,
        },
        "cr",
    );
    let rx = combo(
        &[
            ("none", "原样"),
            ("lf_to_crlf", "LF → CRLF"),
            ("cr_to_crlf", "CR → CRLF"),
        ],
        &initial.rx_line_ending,
        "none",
    );
    ui::field(&serial, 0, "设备路径", &device);
    ui::field(&serial, 1, "波特率", &baud);
    ui::field(&serial, 2, "数据位", &bits);
    ui::field(&serial, 3, "停止位", &stop);
    ui::field(&serial, 4, "校验", &parity);
    ui::field(&serial, 5, "流控", &flow);
    ui::field(&serial, 6, "发送换行", &tx);
    ui::field(&serial, 7, "接收换行", &rx);
    details.add_named(&serial, "serial");
    form.pack_start(&details, false, false, 0);
    let folders = grid();
    let local = entry(&initial.start_directory_local, "默认使用主目录");
    ui::field(&folders, 0, "本地目录", &local);
    form.pack_start(&folders, false, false, 0);
    let validation = wrapping("", "danger");
    form.pack_start(&validation, false, false, 0);
    let scroll = ui::scrolled();
    scroll.add(&form);
    content.pack_start(&scroll, true, true, 0);
    let update = {
        let (details, network, folders, port, validation, password) = (
            details.clone(),
            network.clone(),
            folders.clone(),
            port.clone(),
            validation.clone(),
            password.clone(),
        );
        move |kind: &gtk::ComboBoxText| {
            let id = active(kind);
            details.set_visible_child_name(match id.as_str() {
                "local" | "serial" | "web" => &id,
                _ => "network",
            });
            for (row, visible) in [
                (
                    2,
                    matches!(id.as_str(), "ssh" | "sftp" | "ftp" | "ftps" | "rdp"),
                ),
                (3, matches!(id.as_str(), "ssh" | "sftp" | "ftp" | "ftps")),
                (4, id == "rdp"),
                (5, id == "ftp"),
                (6, matches!(id.as_str(), "vnc" | "spice")),
                (7, matches!(id.as_str(), "ssh" | "sftp")),
            ] {
                for column in 0..=1 {
                    if let Some(widget) = network.child_at(column, row) {
                        widget.set_visible(visible);
                    }
                }
            }
            password.set_placeholder_text(Some(if matches!(id.as_str(), "ftp" | "ftps") {
                "匿名连接可留空"
            } else {
                "留空则连接时输入"
            }));
            port.set_placeholder_text(Some(&format!(
                "默认 {}",
                Bookmark {
                    kind: id.clone(),
                    ..Bookmark::default()
                }
                .effective_port()
            )));
            folders.set_visible(matches!(
                id.as_str(),
                "ssh" | "sftp" | "local" | "ftp" | "ftps"
            ));
            validation.set_text("");
        }
    };
    kind.connect_changed(update.clone());
    dialog.show_all();
    update(&kind);
    if initial.protocol() == "ssh" && initial.host.is_empty() {
        host.grab_focus();
    }
    let result = loop {
        let response = dialog.run();
        if response == REMOVE {
            if ui::confirm(parent, "删除连接书签？", "不会影响服务端和已打开的会话。")
            {
                break Some(ConnectionAction::Remove);
            }
            continue;
        }
        if response != ACCEPT && response != SAVE {
            break None;
        }
        let mut bookmark = initial.clone();
        bookmark.kind = active(&kind);
        bookmark.title = trimmed(&title);
        bookmark.group = group_text(&group);
        bookmark.description = textview(&description).trim().to_string();
        bookmark.icon = icon_id.borrow().clone();
        bookmark.start_directory_local = trimmed(&local);
        let parsed: Result<()> = (|| {
            match bookmark.protocol() {
                "local" => {
                    bookmark.exec_linux = trimmed(&shell);
                    bookmark.exec_linux_args = textview(&args).lines().map(str::to_owned).collect();
                }
                "web" => {
                    let address = url::Url::parse(url.text().trim())?;
                    ensure!(
                        matches!(address.scheme(), "http" | "https")
                            && address.host().is_some()
                            && address.username().is_empty()
                            && address.password().is_none(),
                        "仅支持不含凭据的 HTTP(S) 地址"
                    );
                    bookmark.url = address.into();
                }
                "serial" => {
                    bookmark.path = trimmed(&device);
                    protocol::validate_serial_path(&bookmark.path)?;
                    bookmark.baud_rate = baud.value_as_int() as u32;
                    bookmark.data_bits = active(&bits).parse()?;
                    bookmark.stop_bits = active(&stop).parse()?;
                    bookmark.parity = active(&parity);
                    let fc = active(&flow);
                    bookmark.rtscts = fc == "hardware";
                    bookmark.xon = fc == "software";
                    bookmark.xoff = bookmark.xon;
                    bookmark.tx_line_ending = active(&tx);
                    bookmark.rx_line_ending = active(&rx);
                }
                _ => {
                    bookmark.host = trimmed(&host);
                    protocol::check_host(&bookmark.host)?;
                    bookmark.port = if port.text().trim().is_empty() {
                        0
                    } else {
                        let n = port
                            .text()
                            .trim()
                            .parse::<u16>()
                            .map_err(|_| anyhow::anyhow!("端口须为 1 到 65535"))?;
                        ensure!(n != 0, "端口须为 1 到 65535");
                        n
                    };
                    bookmark.username = trimmed(&user);
                    bookmark.proxy = trimmed(&session_proxy);
                    proxy::validate(&bookmark.proxy)?;
                    if matches!(bookmark.protocol(), "ssh" | "sftp" | "ftp" | "ftps") {
                        bookmark.password = password.text().to_string();
                    }
                    bookmark.domain = trimmed(&domain);
                    bookmark.secure = secure.is_active();
                    bookmark.view_only = view.is_active();
                    if matches!(bookmark.protocol(), "ssh" | "sftp") {
                        let path = trimmed(&key);
                        if path != initial.private_key_path {
                            bookmark.private_key.clear();
                        }
                        bookmark.private_key_path = path;
                        bookmark.passphrase = key_password.text().to_string();
                        bookmark.proxy_jump = trimmed(&jump);
                        bookmark.start_directory = trimmed(&remote);
                        bookmark.x11 = x11.is_active();
                        bookmark.agent_forward = forward.is_active();
                        let file_only = bookmark.protocol() == "sftp";
                        bookmark.enable_ssh = Some(!file_only && enable_ssh.is_active());
                        bookmark.enable_sftp = Some(file_only || enable_sftp.is_active());
                        ensure!(
                            bookmark.enable_ssh != Some(false)
                                || bookmark.enable_sftp != Some(false),
                            "至少启用终端或 SFTP"
                        );
                    }
                }
            }
            Ok(())
        })();
        match parsed {
            Ok(()) => {
                break Some(if response == SAVE {
                    ConnectionAction::Save(bookmark)
                } else {
                    ConnectionAction::Connect(bookmark)
                });
            }
            Err(error) => validation.set_text(&ui::error_chain(&error)),
        }
    };
    ui::dismiss(&dialog);
    result
}

pub enum SettingsAction {
    Apply(Box<WorkspaceData>),
    Import,
    Export,
}

pub fn settings(
    parent: &gtk::ApplicationWindow,
    current: &WorkspaceData,
    directory: &std::path::Path,
    wallpaper: &Wallpaper,
) -> Option<SettingsAction> {
    let dialog = ui::dialogue(
        concat!("Miter 设置 · ", env!("CARGO_PKG_VERSION")),
        parent,
        &[
            ("取消", CANCEL),
            ("导入数据…", IMPORT),
            ("导出备份…", EXPORT),
            ("应用", ACCEPT),
        ],
    );
    dialog.set_default_size(720, 640);
    ui::class(&dialog, "settings-window");
    let page = gtk::Notebook::new();
    page.set_show_border(false);
    page.set_margin_start(12);
    page.set_margin_end(12);
    page.set_margin_top(12);
    page.set_margin_bottom(12);
    let visual = grid();
    ui::bounds(&visual, 22, 22, 22);
    let style = combo(
        &[("dark", "深色"), ("light", "浅色")],
        if current.appearance.light {
            "light"
        } else {
            "dark"
        },
        "dark",
    );
    let background = entry(&current.appearance.wallpaper, "本地图片路径或 https://…");
    let browse = ui::icon_button("document-open-symbolic", "选择背景图片");
    let background_box = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    background_box.pack_start(&background, true, true, 0);
    background_box.pack_start(&browse, false, false, 0);
    let clear = ui::icon_button("edit-clear-symbolic", "移除背景图片");
    background_box.pack_start(&clear, false, false, 0);
    let bg = background.clone();
    clear.connect_clicked(move |_| bg.set_text(""));
    let owner = dialog.downgrade();
    let bg = background.clone();
    browse.connect_clicked(move |_| {
        if let Some(owner) = owner.upgrade()
            && let Some(path) = choose_file(&owner, "选择背景图片", true)
        {
            bg.set_text(&path.to_string_lossy());
        }
    });
    let opacity = gtk::Scale::with_range(gtk::Orientation::Horizontal, 0., 100., 1.);
    ui::class(&opacity, "wallpaper-opacity");
    opacity.set_value(f64::from(current.appearance.wallpaper_opacity));
    opacity.set_digits(0);
    opacity.set_draw_value(true);
    opacity.set_tooltip_text(Some("0% 隐藏背景图片，不影响文字和按钮。"));
    ui::section(&visual, 0, "工作台");
    ui::field(&visual, 1, "主题", &style);
    ui::field(&visual, 2, "背景图片", &background_box);
    ui::field(&visual, 3, "图片不透明度 %", &opacity);
    // Keep the preview local to the appearance page, separate from its controls.
    let preview_content = gtk::Box::new(gtk::Orientation::Vertical, 0);
    preview_content.set_size_request(-1, 128);
    let preview = std::rc::Rc::new(wallpaper.preview(&preview_content));
    ui::class(preview.widget(), "settings-preview");
    visual.attach(preview.widget(), 0, 4, 2, 1);
    let global_proxy = gtk::CheckButton::with_label("启用全局代理");
    global_proxy.set_active(current.enable_global_proxy);
    let proxy_address = secret(&current.proxy, "socks5://127.0.0.1:1080");
    proxy_address.set_input_purpose(gtk::InputPurpose::Url);
    let preview_button = ui::action("预览图片", "view-refresh-symbolic");
    let preview_status = wrapping("未使用背景图片", "tool-secondary");
    let preview_row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    preview_row.pack_start(&preview_button, false, false, 0);
    preview_row.pack_start(&preview_status, true, true, 0);
    visual.attach(&preview_row, 0, 5, 2, 1);
    opacity.connect_value_changed({
        let wallpaper = std::rc::Rc::downgrade(&preview);
        move |slider| {
            if let Some(wallpaper) = wallpaper.upgrade() {
                wallpaper.set_opacity(slider.value().round() as u8);
            }
        }
    });
    let refresh_preview = std::rc::Rc::new({
        let wallpaper = std::rc::Rc::downgrade(&preview);
        let opacity = opacity.downgrade();
        let path = background.downgrade();
        let label = preview_status.downgrade();
        let enabled = global_proxy.downgrade();
        let proxy_address = proxy_address.downgrade();
        move || {
            let (Some(wallpaper), Some(path), Some(opacity), Some(label)) = (
                wallpaper.upgrade(),
                path.upgrade(),
                opacity.upgrade(),
                label.upgrade(),
            ) else {
                return;
            };
            let appearance = crate::model::Appearance {
                wallpaper: trimmed(&path),
                wallpaper_opacity: opacity.value().round() as u8,
                ..crate::model::Appearance::initial()
            };
            label.set_text(if appearance.wallpaper.is_empty() {
                "未使用背景图片"
            } else {
                "图片不透明度实时预览"
            });
            wallpaper
                .widget()
                .set_visible(!appearance.wallpaper.is_empty());
            let label = label.downgrade();
            let proxy = enabled
                .upgrade()
                .filter(|toggle| toggle.is_active())
                .and_then(|_| proxy_address.upgrade())
                .map(|entry| Zeroizing::new(trimmed(&entry)));
            wallpaper.apply(
                &appearance,
                proxy.as_ref().map(|address| address.as_str()),
                move |result| {
                    if let Some(label) = label.upgrade() {
                        match result {
                            Ok(()) => label.set_text("背景预览"),
                            Err(error) => label.set_text(&format!("无法预览图片：{error}")),
                        }
                    }
                },
            );
        }
    });
    preview_button.connect_clicked({
        let refresh = refresh_preview.clone();
        move |_| refresh()
    });
    background.connect_activate({
        let refresh = refresh_preview.clone();
        move |_| refresh()
    });
    background.connect_changed({
        let refresh = refresh_preview.clone();
        move |entry| {
            // Preview file selection/removal, but don't fetch arbitrary URLs as they are typed.
            let path = entry.text();
            if path.is_empty()
                || (std::path::Path::new(path.as_str()).is_absolute()
                    && std::path::Path::new(path.as_str()).is_file())
            {
                refresh();
            }
        }
    });
    // The preview starts empty so opening Settings shows the current image.
    preview.widget().connect_map({
        let refresh = refresh_preview.clone();
        move |_| refresh()
    });
    refresh_preview();

    let session = grid();
    ui::bounds(&session, 22, 22, 22);
    let font = entry(&current.appearance.font, "Monospace");
    let size = spin(8., 42., current.appearance.font_size as f64);
    let scrollback = spin(100., 200_000., current.appearance.scrollback as f64);
    let blink = gtk::CheckButton::with_label("闪烁光标");
    blink.set_active(current.appearance.cursor_blink);
    let cursor = combo(
        &[("block", "方块"), ("bar", "竖线"), ("underline", "下划线")],
        &current.appearance.cursor_shape,
        "block",
    );
    let shell = entry(&current.shell, "留空使用 $SHELL");
    let shell_args = gtk::TextView::new();
    shell_args.set_monospace(true);
    shell_args.set_size_request(-1, 65);
    shell_args
        .buffer()
        .expect("text buffer")
        .set_text(&current.shell_args.join("\n"));
    let directory_edit = entry(&current.local_directory, "默认使用主目录");
    let auto = gtk::CheckButton::with_label("启动时打开本地终端");
    auto.set_active(current.auto_local);
    ui::section(&session, 0, "终端字体与行为");
    ui::field(&session, 1, "字体", &font);
    ui::field(&session, 2, "字号", &size);
    ui::field(&session, 3, "保留行数", &scrollback);
    ui::field(&session, 4, "光标", &cursor);
    ui::field(&session, 5, "动画", &blink);
    ui::section(&session, 6, "本地会话");
    ui::field(&session, 7, "默认 Shell", &shell);
    ui::field(&session, 8, "参数（每行一个）", &shell_args);
    ui::field(&session, 9, "默认目录", &directory_edit);
    ui::field(&session, 10, "启动", &auto);

    let startup = vbox_for_settings();
    let restore = gtk::CheckButton::with_label("恢复上次关闭时的标签页");
    restore.set_active(current.restore_tabs);
    startup.pack_start(&restore, false, false, 0);
    startup.pack_start(
        &wrapping(
            "可以选择启动时打开的书签。恢复标签页开启时，优先恢复上次打开的本地终端和书签。",
            "dialog-description",
        ),
        false,
        false,
        0,
    );
    let shortcuts = vbox_for_settings();
    let mut picks = Vec::new();
    for bookmark in &current.bookmarks {
        if bookmark.id.is_empty() {
            continue;
        }
        let pick = gtk::CheckButton::with_label(bookmark.label());
        pick.set_active(current.startup_bookmarks.contains(&bookmark.id));
        shortcuts.pack_start(&pick, false, false, 0);
        picks.push((&bookmark.id, pick));
    }
    if picks.is_empty() {
        shortcuts.pack_start(&ui::text("暂无可选书签", "muted"), false, false, 0);
    }
    shortcuts.set_sensitive(!current.restore_tabs);
    restore.connect_toggled({
        let shortcuts = shortcuts.clone();
        move |restore| shortcuts.set_sensitive(!restore.is_active())
    });
    startup.pack_start(&shortcuts, false, false, 0);
    let startup_scroll = ui::scrolled();
    startup_scroll.add(&startup);

    let files = grid();
    ui::bounds(&files, 22, 22, 22);
    let hidden = gtk::CheckButton::with_label("显示点文件与隐藏目录");
    hidden.set_active(current.show_hidden);
    let split = gtk::CheckButton::with_label("SSH 会话打开后显示文件面板");
    split.set_active(current.split_files);
    let sidebar = gtk::CheckButton::with_label("隐藏左侧连接栏");
    sidebar.set_active(current.sidebar_hidden);
    ui::section(&files, 0, "文件与面板");
    ui::field(&files, 1, "文件列表", &hidden);
    ui::field(&files, 2, "分栏", &split);
    ui::field(&files, 3, "连接栏", &sidebar);
    ui::section(&files, 4, "数据位置");
    files.attach(
        &wrapping(&directory.display().to_string(), "muted"),
        0,
        5,
        2,
        1,
    );
    files.attach(&wrapping("可导入旧版 Misaki 或 electerm 的完整备份、书签导出，或可读取的 SQLite 配置。不会写入旧版配置。", "dialog-description"), 0, 6, 2, 1);
    let general = grid();
    ui::bounds(&general, 22, 22, 22);
    let reveal = gtk::CheckButton::with_label("显示代理地址");
    reveal.connect_toggled({
        let entry = proxy_address.downgrade();
        move |toggle| {
            if let Some(entry) = entry.upgrade() {
                entry.set_visibility(toggle.is_active());
            }
        }
    });
    let proxy_box = gtk::Box::new(gtk::Orientation::Vertical, 4);
    proxy_box.pack_start(&proxy_address, false, false, 0);
    proxy_box.pack_start(&reveal, false, false, 0);
    ui::section(&general, 0, "全局代理");
    ui::field(&general, 1, "连接路由", &global_proxy);
    ui::field(&general, 2, "代理地址", &proxy_box);
    let proxy_hint = wrapping(
        "适用于新建连接和网络背景。书签中的代理地址优先；不支持代理的连接不会改为直连。不会修改系统代理。",
        "dialog-description",
    );
    general.attach(&proxy_hint, 0, 3, 2, 1);
    let validation = wrapping("", "danger");
    validation.set_no_show_all(true);
    general.attach(&validation, 0, 4, 2, 1);
    let general_scroll = ui::scrolled();
    general_scroll.add(&general);

    struct RuleRow {
        keyword: gtk::Entry,
        color: gtk::ColorButton,
        row: gtk::Box,
    }

    let highlight_page = vbox_for_settings();
    highlight_page.pack_start(&ui::text("关键字高亮", "section-kicker"), false, false, 0);
    highlight_page.pack_start(
        &wrapping(
            "终端输出中出现的关键字会使用指定颜色标出。匹配不区分大小写，空关键字会被忽略。",
            "dialog-description",
        ),
        false,
        false,
        0,
    );
    let rules = std::rc::Rc::new(std::cell::RefCell::new(Vec::<RuleRow>::new()));
    let rule_list = gtk::Box::new(gtk::Orientation::Vertical, 6);
    let add_rule = std::rc::Rc::new({
        let rules = rules.clone();
        let rule_list = rule_list.clone();
        move |keyword: &str, color: &str| {
            let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
            let input = entry(keyword, "关键字，如 ERROR 或 timeout");
            input.set_hexpand(true);
            let rgba = gtk::gdk::RGBA::parse(if color.is_empty() { "#ffb340" } else { color })
                .unwrap_or_else(|_| gtk::gdk::RGBA::parse("#ffb340").expect("default color"));
            let picker = gtk::ColorButton::with_rgba(&rgba);
            picker.set_tooltip_text(Some("高亮颜色"));
            let remove = ui::lucide_button("trash-2", "移除关键字");
            row.pack_start(&input, true, true, 0);
            row.pack_start(&picker, false, false, 0);
            row.pack_start(&remove, false, false, 0);
            rule_list.pack_start(&row, false, false, 0);
            row.show_all();
            rules.borrow_mut().push(RuleRow {
                keyword: input,
                color: picker,
                row: row.clone(),
            });
            let rules = rules.clone();
            let rule_list = rule_list.clone();
            let target = row.clone();
            remove.connect_clicked(move |_| {
                let mut list = rules.borrow_mut();
                if let Some(index) = list.iter().position(|rule| rule.row == target) {
                    let removed = list.remove(index);
                    rule_list.remove(&removed.row);
                }
            });
        }
    });
    for rule in &current.appearance.highlight_rules {
        add_rule(&rule.keyword, &rule.color);
    }
    highlight_page.pack_start(&rule_list, false, false, 0);
    let add_rule_button = ui::lucide_action("添加关键字", "plus", ui::Ink::Text);
    let adder = add_rule.clone();
    add_rule_button.connect_clicked(move |_| adder("", "#ffb340"));
    add_rule_button.set_halign(gtk::Align::Start);
    highlight_page.pack_start(&add_rule_button, false, false, 0);

    let icons_page = vbox_for_settings();
    icons_page.pack_start(&ui::text("主机图标", "section-kicker"), false, false, 0);
    icons_page.pack_start(
        &wrapping(
            "主机图标会显示在左侧连接列表中，可在新建或编辑主机时选择。图标库支持上传 PNG、JPEG 或 WebP。",
            "dialog-description",
        ),
        false,
        false,
        0,
    );
    let icon_strip = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    for id in [
        "linux",
        "ubuntu",
        "debian",
        "alpine",
        "windows",
        "aws",
        "alibabacloud",
        "docker",
    ] {
        if let Some(icon) = ui::host_icon(id, 26, directory) {
            icon_strip.pack_start(&icon, false, false, 0);
        }
    }
    icons_page.pack_start(&icon_strip, false, false, 0);
    let browse_icons = ui::lucide_action("打开主机图标库…", "image", ui::Ink::Text);
    let icon_owner: gtk::Window = dialog.clone().upcast();
    let icon_folder = directory.to_path_buf();
    browse_icons.connect_clicked(move |_| {
        let _ = host_icon_picker(&icon_owner, "", &icon_folder);
    });
    browse_icons.set_halign(gtk::Align::Start);
    icons_page.pack_start(&browse_icons, false, false, 0);

    let mut pages: Vec<(&str, gtk::Widget)> = Vec::new();
    pages.push(("外观", visual.clone().upcast()));
    pages.push(("终端", session.clone().upcast()));
    pages.push(("高亮", highlight_page.clone().upcast()));
    pages.push(("文件与数据", files.clone().upcast()));
    pages.push(("图标", icons_page.clone().upcast()));
    for (label, widget) in pages {
        let scrolled = ui::scrolled();
        scrolled.add(&widget);
        page.append_page(&scrolled, Some(&gtk::Label::new(Some(label))));
    }
    page.append_page(&startup_scroll, Some(&gtk::Label::new(Some("启动"))));
    let general_page = page.append_page(&general_scroll, Some(&gtk::Label::new(Some("常规"))));
    let cli = cli_settings::page(current.external_cli_enabled);
    let cli_scroll = ui::scrolled();
    cli_scroll.add(&cli.widget);
    page.append_page(&cli_scroll, Some(&gtk::Label::new(Some("Miter CLI"))));
    dialog.content_area().pack_start(&page, true, true, 0);
    dialog.show_all();
    // show_all() re-shows the preview frame; re-apply the empty/loaded state.
    refresh_preview();
    let response = loop {
        let response = dialog.run();
        if response != ACCEPT {
            break response;
        }
        let address = trimmed(&proxy_address);
        let check = if global_proxy.is_active() && address.is_empty() {
            Err(anyhow::anyhow!("启用全局代理前，请填写代理地址。"))
        } else if global_proxy.is_active() || address != current.proxy {
            proxy::validate(&address)
        } else {
            Ok(())
        };
        match check {
            Ok(()) => break response,
            Err(error) => {
                validation.set_text(&error.to_string());
                validation.show();
                page.set_current_page(Some(general_page));
                proxy_address.grab_focus();
            }
        }
    };
    let result = match response {
        IMPORT => Some(SettingsAction::Import),
        EXPORT => Some(SettingsAction::Export),
        ACCEPT => {
            let mut data = current.clone();
            data.appearance.light = active(&style) == "light";
            data.appearance.wallpaper = trimmed(&background);
            data.appearance.wallpaper_opacity = opacity.value() as u8;
            data.appearance.font = trimmed(&font);
            if data.appearance.font.is_empty() {
                data.appearance.font = "Monospace".into();
            }
            data.appearance.font_size = size.value_as_int() as u16;
            data.appearance.scrollback = scrollback.value_as_int() as u32;
            data.appearance.cursor_blink = blink.is_active();
            data.appearance.cursor_shape = active(&cursor);
            data.shell = trimmed(&shell);
            data.shell_args = textview(&shell_args).lines().map(str::to_owned).collect();
            data.local_directory = trimmed(&directory_edit);
            data.show_hidden = hidden.is_active();
            data.split_files = split.is_active();
            data.auto_local = auto.is_active();
            data.restore_tabs = restore.is_active();
            data.startup_bookmarks = picks
                .iter()
                .filter(|(_, pick)| pick.is_active())
                .map(|(id, _)| (*id).clone())
                .take(32)
                .collect();
            data.sidebar_hidden = sidebar.is_active();
            data.enable_global_proxy = global_proxy.is_active();
            data.proxy = trimmed(&proxy_address);
            data.external_cli_enabled = cli.enabled.is_active();
            data.appearance.highlight_rules = rules
                .borrow()
                .iter()
                .filter_map(|rule| {
                    let keyword = rule.keyword.text().trim().to_string();
                    if keyword.is_empty() {
                        return None;
                    }
                    Some(HighlightRule {
                        keyword,
                        color: rgba_hex(rule.color.rgba()),
                    })
                })
                .collect();
            Some(SettingsAction::Apply(Box::new(data)))
        }
        _ => None,
    };
    ui::dismiss(&dialog);
    result
}

pub fn prompt_text(
    parent: &gtk::ApplicationWindow,
    title: &str,
    label: &str,
    initial: &str,
) -> Option<String> {
    let dialog = ui::dialogue(title, parent, &[("取消", CANCEL), ("确定", ACCEPT)]);
    dialog.set_default_size(380, 150);
    let form = gtk::Box::new(gtk::Orientation::Vertical, 10);
    ui::bounds(&form, 20, 20, 20);
    form.pack_start(&ui::text(label, "field-label"), false, false, 0);
    let input = entry(initial, "输入名称");
    if let Some(accessible) = input.accessible() {
        accessible.set_name(label);
    }
    form.pack_start(&input, false, false, 0);
    dialog.content_area().add(&form);
    dialog.set_default_response(ACCEPT);
    dialog.show_all();
    input.grab_focus();
    input.select_region(0, -1);
    let value = if dialog.run() == ACCEPT {
        Some(trimmed(&input))
    } else {
        None
    };
    ui::dismiss(&dialog);
    value.filter(|text| !text.is_empty())
}

/// Pick a built-in or uploaded host icon. Returns the icon id, empty for none.
pub fn host_icon_picker(parent: &gtk::Window, current: &str, directory: &Path) -> Option<String> {
    let dialog = ui::dialogue("选择主机图标", parent, &[("取消", CANCEL)]);
    dialog.set_default_size(600, 620);
    let selected = Rc::new(RefCell::new(current.to_string()));
    let content = dialog.content_area();
    content.set_spacing(12);
    ui::bounds(&content, 16, 18, 16);
    content.pack_start(
        &ui::text(
            "为主机选择一个图标，也可以在连接列表中保持图标留空。",
            "dialog-description",
        ),
        false,
        false,
        0,
    );
    let grid = gtk::Grid::new();
    grid.set_column_spacing(8);
    grid.set_row_spacing(8);
    grid.set_column_homogeneous(true);
    fill_icon_grid(&grid, directory, &selected, &dialog);
    let scroll = ui::scrolled();
    scroll.add(&grid);
    content.pack_start(&scroll, true, true, 0);
    let upload = ui::lucide_action("上传自定义图标…", "upload", ui::Ink::Text);
    ui::class(&upload, "host-icon-upload");
    let owner = dialog.downgrade();
    let selected2 = selected.clone();
    let folder = directory.to_path_buf();
    upload.connect_clicked(move |_| {
        let Some(owner) = owner.upgrade() else {
            return;
        };
        if let Some(path) = choose_file(&owner, "选择图标文件", true)
            && let Some(name) = copy_icon(&path, &folder)
        {
            selected2.replace(format!("custom:{name}"));
            owner.response(ACCEPT);
        }
    });
    content.pack_start(&upload, false, false, 0);
    dialog.show_all();
    let accepted = dialog.run() == ACCEPT;
    let value = selected.borrow().clone();
    ui::dismiss(&dialog);
    accepted.then_some(value)
}

fn icon_choice(
    id: &str,
    name: &str,
    image: gtk::Widget,
    selected: &Rc<RefCell<String>>,
    dialog: &gtk::Dialog,
) -> gtk::Button {
    let button = gtk::Button::new();
    ui::class(&button, "host-icon-choice");
    if *selected.borrow() == id {
        ui::class(&button, "selected");
    }
    let content = gtk::Box::new(gtk::Orientation::Vertical, 5);
    content.set_halign(gtk::Align::Center);
    image.set_halign(gtk::Align::Center);
    content.pack_start(&image, false, false, 0);
    let label = ui::narrow(name, "host-icon-label");
    label.set_xalign(0.5);
    label.set_max_width_chars(11);
    content.pack_start(&label, false, false, 0);
    button.add(&content);
    if let Some(accessible) = button.accessible() {
        accessible.set_name(name);
    }
    let selected = selected.clone();
    let id = id.to_string();
    let owner = dialog.clone();
    button.connect_clicked(move |_| {
        selected.replace(id.clone());
        owner.response(ACCEPT);
    });
    button
}

fn fill_icon_grid(
    grid: &gtk::Grid,
    directory: &Path,
    selected: &Rc<RefCell<String>>,
    dialog: &gtk::Dialog,
) {
    for child in grid.children() {
        grid.remove(&child);
    }
    let mut items: Vec<gtk::Button> = Vec::new();
    let none = ui::lucide("x", 26, ui::Ink::Muted);
    items.push(icon_choice("", "无图标", none.upcast(), selected, dialog));
    for (id, label) in ui::HOST_ICONS {
        if let Some(icon) = ui::host_icon(id, 30, directory) {
            items.push(icon_choice(id, label, icon.upcast(), selected, dialog));
        }
    }
    for name in custom_icons(directory) {
        let id = format!("custom:{name}");
        if let Some(icon) = ui::host_icon(&id, 30, directory) {
            let label = Path::new(&name)
                .file_stem()
                .map(|stem| stem.to_string_lossy().into_owned())
                .unwrap_or_else(|| name.clone());
            items.push(icon_choice(&id, &label, icon.upcast(), selected, dialog));
        }
    }
    for (index, button) in items.iter().enumerate() {
        grid.attach(button, (index % 6) as i32, (index / 6) as i32, 1, 1);
    }
    grid.show_all();
}

fn custom_icons(directory: &Path) -> Vec<String> {
    let folder = directory.join("icons");
    let Ok(entries) = fs::read_dir(&folder) else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            let lower = name.to_lowercase();
            (entry.path().is_file()
                && (lower.ends_with(".png")
                    || lower.ends_with(".jpg")
                    || lower.ends_with(".jpeg")
                    || lower.ends_with(".webp")))
            .then_some(name)
        })
        .collect();
    names.sort();
    names
}

fn copy_icon(path: &Path, directory: &Path) -> Option<String> {
    let pixbuf = gtk::gdk_pixbuf::Pixbuf::from_file(path).ok()?;
    if pixbuf.width() == 0 || pixbuf.height() == 0 {
        return None;
    }
    let folder = directory.join("icons");
    if fs::create_dir_all(&folder).is_err() {
        return None;
    }
    let extension = path
        .extension()
        .and_then(|value| value.to_str())
        .unwrap_or("png")
        .to_ascii_lowercase();
    let name = format!("icon-{}.{}", gtk::glib::uuid_string_random(), extension);
    fs::copy(path, folder.join(&name)).ok()?;
    Some(name)
}

fn vbox_for_settings() -> gtk::Box {
    let content = gtk::Box::new(gtk::Orientation::Vertical, 10);
    ui::bounds(&content, 22, 22, 22);
    content
}

pub fn import(parent: &gtk::ApplicationWindow, ready: impl FnOnce(Result<Import>) + 'static) {
    let dialog = ui::dialogue(
        "导入旧版数据",
        parent,
        &[
            ("取消", CANCEL),
            ("选择备份…", SAVE),
            ("读取旧配置", ACCEPT),
        ],
    );
    let detected = profile::legacy_source();
    if detected.is_none() {
        dialog.set_response_sensitive(ACCEPT, false);
    }
    let msg = wrapping(
        "选择原生版加密备份，或从旧版「设置 → 同步 → 导出」保存的数据。系统密钥环保护的旧数据请先在旧版解锁后导出。",
        "dialog-description",
    );
    ui::bounds(&msg, 16, 18, 12);
    dialog.content_area().add(&msg);
    if let Some(path) = detected.as_ref() {
        let location = wrapping(&path.display().to_string(), "muted");
        ui::bounds(&location, 0, 18, 10);
        dialog.content_area().add(&location);
    }
    let phrase = secret("", "仅在备份已加密时输入密码");
    ui::bounds(&phrase, 0, 18, 16);
    dialog.content_area().add(&phrase);
    dialog.show_all();
    let response = dialog.run();
    let password = Zeroizing::new(phrase.text().to_string());
    phrase.set_text("");
    ui::dismiss(&dialog);
    let file = match response {
        ACCEPT => detected,
        SAVE => choose_file(parent, "选择 Misaki 或 electerm 备份", false),
        _ => None,
    };
    if let Some(file) = file {
        ui::background_work(
            move || {
                profile::read_import(&file, (!password.is_empty()).then_some(password.as_str()))
            },
            ready,
        );
    }
}

pub fn export_credentials(parent: &gtk::ApplicationWindow) -> Option<(PathBuf, Zeroizing<String>)> {
    let dialog = ui::dialogue(
        "导出加密备份",
        parent,
        &[("取消", CANCEL), ("选择保存位置…", ACCEPT)],
    );
    let grid = grid();
    ui::bounds(&grid, 14, 18, 12);
    let first = secret("", "至少 10 个字符");
    let second = secret("", "再次输入备份密码");
    let status = wrapping("导入备份时需要此密码。请使用新的文件名保存。", "muted");
    ui::field(&grid, 0, "备份密码", &first);
    ui::field(&grid, 1, "确认密码", &second);
    grid.attach(&status, 0, 2, 2, 1);
    dialog.content_area().add(&grid);
    dialog.set_default_response(ACCEPT);
    dialog.show_all();
    let password = loop {
        if dialog.run() != ACCEPT {
            break None;
        }
        if first.text().chars().count() < 10 || first.text() != second.text() {
            status.set_text("请输入至少 10 个字符，两次密码须一致。");
            continue;
        }
        break Some(Zeroizing::new(first.text().to_string()));
    };
    first.set_text("");
    second.set_text("");
    ui::dismiss(&dialog);
    let password = password?;
    let chooser = gtk::FileChooserNative::new(
        Some("保存 Miter 备份"),
        Some(parent),
        gtk::FileChooserAction::Save,
        Some("保存"),
        Some("取消"),
    );
    chooser.set_current_name("miter-backup.miter");
    let path = (chooser.run() == ACCEPT)
        .then(|| chooser.filename())
        .flatten();
    chooser.destroy();
    path.map(|path| (path, password))
}

pub enum CommandAction {
    Run(String),
    Replace(Vec<QuickCommand>),
}

pub fn commands(
    parent: &gtk::ApplicationWindow,
    source: &[QuickCommand],
    available: bool,
) -> Option<CommandAction> {
    let dialog = ui::dialogue(
        "快捷命令",
        parent,
        &[
            ("取消", CANCEL),
            ("保存列表", SAVE),
            ("在当前终端运行", ACCEPT),
        ],
    );
    let content = dialog.content_area();
    content.set_spacing(8);
    ui::bounds(&content, 14, 16, 10);
    let picker = gtk::ComboBoxText::new();
    let title = entry("", "命令名称");
    let command = gtk::TextView::new();
    command.set_monospace(true);
    command.set_wrap_mode(gtk::WrapMode::Char);
    command.set_size_request(-1, 85);
    let items = std::rc::Rc::new(std::cell::RefCell::new(source.to_vec()));
    let update = |picker: &gtk::ComboBoxText, list: &[QuickCommand]| {
        picker.remove_all();
        picker.append_text("新建命令");
        for item in list {
            picker.append_text(&item.name);
        }
    };
    update(&picker, source);
    content.pack_start(
        &wrapping(
            "选择一个命令编辑或运行。运行操作会向当前终端发送文本并回车。",
            "dialog-description",
        ),
        false,
        false,
        0,
    );
    content.pack_start(&picker, false, false, 0);
    content.pack_start(&title, false, false, 0);
    let scroll = ui::scrolled();
    scroll.add(&command);
    content.pack_start(&scroll, true, true, 0);
    let remove = gtk::Button::with_label("从列表移除");
    content.pack_start(&remove, false, false, 0);
    let (name, out, list, remove_button) = (
        title.clone(),
        command.clone(),
        items.clone(),
        remove.clone(),
    );
    picker.connect_changed(move |picker| {
        let list = list.borrow();
        let item = picker
            .active()
            .and_then(|i| i.checked_sub(1))
            .and_then(|i| list.get(i as usize));
        name.set_text(item.map_or("", |it| &it.name));
        out.buffer()
            .expect("text buffer")
            .set_text(item.map_or("", |it| &it.command));
        remove_button.set_sensitive(item.is_some());
    });
    let (list, select) = (items.clone(), picker.clone());
    remove.connect_clicked(move |_| {
        if let Some(i) = select.active().and_then(|i| i.checked_sub(1)) {
            list.borrow_mut().remove(i as usize);
            let copy = list.borrow().clone();
            update(&select, &copy);
            select.set_active(Some(0));
        }
    });
    picker.set_active(Some(u32::from(!source.is_empty())));
    dialog.set_response_sensitive(ACCEPT, available);
    dialog.show_all();
    let result = loop {
        let response = dialog.run();
        if response != ACCEPT && response != SAVE {
            break None;
        }
        let snippet = textview(&command).trim_end().to_owned();
        if response == ACCEPT {
            if snippet.is_empty() {
                continue;
            }
            if ui::confirm(parent, "运行快捷命令？", &snippet) {
                break Some(CommandAction::Run(snippet));
            }
            continue;
        }
        let mut list = items.borrow_mut();
        if !snippet.is_empty() {
            let name = trimmed(&title);
            if name.is_empty() {
                title.grab_focus();
                continue;
            }
            let item = QuickCommand {
                name,
                command: snippet,
            };
            if let Some(i) = picker.active().and_then(|i| i.checked_sub(1)) {
                list[i as usize] = item;
            } else {
                list.push(item);
            }
        }
        break Some(CommandAction::Replace(std::mem::take(&mut *list)));
    };
    ui::dismiss(&dialog);
    result
}

fn grid() -> gtk::Grid {
    let grid = gtk::Grid::new();
    grid.set_column_spacing(18);
    grid.set_row_spacing(11);
    grid
}
fn entry(text: &str, placeholder: &str) -> gtk::Entry {
    let input = gtk::Entry::new();
    input.set_text(text);
    input.set_placeholder_text(Some(placeholder));
    input.set_activates_default(true);
    input
}
fn secret(text: &str, placeholder: &str) -> gtk::Entry {
    let input = entry(text, placeholder);
    input.set_visibility(false);
    input.set_input_purpose(gtk::InputPurpose::Password);
    input
}
fn render_host_icon(button: &gtk::Button, id: &str, directory: &Path) {
    for child in button.children() {
        button.remove(&child);
    }
    let image: gtk::Widget = ui::host_icon(id, 26, directory)
        .map(|icon| icon.upcast())
        .unwrap_or_else(|| ui::lucide("server", 24, ui::Ink::Muted).upcast());
    button.add(&image);
    button.show_all();
}

fn rgba_hex(color: gtk::gdk::RGBA) -> String {
    format!(
        "#{:02x}{:02x}{:02x}",
        (color.red() * 255.0).round() as u8,
        (color.green() * 255.0).round() as u8,
        (color.blue() * 255.0).round() as u8
    )
}

fn group_text(combo: &gtk::ComboBoxText) -> String {
    combo
        .child()
        .and_then(|w| w.downcast::<gtk::Entry>().ok())
        .map(|entry| entry.text().to_string())
        .or_else(|| combo.active_id().map(|id| id.to_string()))
        .unwrap_or_default()
        .trim()
        .to_string()
}

fn trimmed(input: &gtk::Entry) -> String {
    input.text().trim().to_owned()
}
fn active(combo: &gtk::ComboBoxText) -> String {
    combo.active_id().unwrap_or_default().into()
}
fn combo(items: &[(&str, &str)], choice: &str, fallback: &str) -> gtk::ComboBoxText {
    let combo = gtk::ComboBoxText::new();
    for (id, title) in items {
        combo.append(Some(id), title);
    }
    if !combo.set_active_id(Some(choice)) {
        combo.set_active_id(Some(fallback));
    }
    combo
}
fn textview(view: &gtk::TextView) -> String {
    let buf = view.buffer().expect("text buffer");
    buf.text(&buf.start_iter(), &buf.end_iter(), true)
        .unwrap_or_default()
        .into()
}
fn spin(min: f64, max: f64, value: f64) -> gtk::SpinButton {
    let input = gtk::SpinButton::with_range(min, max, 1.);
    input.set_value(value);
    input
}
fn wrapping(text: &str, style: &str) -> gtk::Label {
    let label = ui::text(text, style);
    label.set_line_wrap(true);
    label.set_line_wrap_mode(pango::WrapMode::WordChar);
    label.set_max_width_chars(64);
    label
}
fn choose_file(parent: &impl IsA<gtk::Window>, title: &str, images: bool) -> Option<PathBuf> {
    let chooser = gtk::FileChooserNative::new(
        Some(title),
        Some(parent),
        gtk::FileChooserAction::Open,
        Some("选择"),
        Some("取消"),
    );
    if images {
        let filter = gtk::FileFilter::new();
        filter.set_name(Some("图片"));
        filter.add_pixbuf_formats();
        chooser.add_filter(filter);
    }
    let response = chooser.run();
    let filename = (response == ACCEPT).then(|| chooser.filename()).flatten();
    chooser.destroy();
    filename
}
