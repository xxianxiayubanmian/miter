pub(crate) mod cli_settings;

use crate::{
    model::{Bookmark, QuickCommand},
    profile::{self, Import},
    protocol, proxy, ui,
};
use anyhow::{Result, ensure};
use gtk::{pango, prelude::*};
use std::{
    cell::{Cell, RefCell},
    fs,
    path::{Path, PathBuf},
    rc::Rc,
};
use zeroize::Zeroizing;

const ACCEPT: gtk::ResponseType = gtk::ResponseType::Accept;
const CANCEL: gtk::ResponseType = gtk::ResponseType::Cancel;
const SAVE: gtk::ResponseType = gtk::ResponseType::Other(1);
const REMOVE: gtk::ResponseType = gtk::ResponseType::Other(2);

pub enum ConnectionAction {
    Connect(Bookmark),
    Save(Bookmark),
    Remove,
}

const OTHER_PROTOCOLS: &[(&str, &str)] = &[
    ("ftp", "FTP"),
    ("ftps", "FTPS"),
    ("rdp", "RDP"),
    ("vnc", "VNC"),
    ("spice", "SPICE"),
    ("web", "网页"),
];

pub fn connection(
    parent: &gtk::ApplicationWindow,
    current: Option<&Bookmark>,
    groups: &[String],
    icon_dir: &Path,
) -> Option<ConnectionAction> {
    let initial = current.cloned().unwrap_or_default();
    let connect_label = if current.is_some() {
        "连接"
    } else {
        "保存并连接"
    };
    let dialog = ui::dialogue(
        if current.is_some() {
            "编辑主机"
        } else {
            "创建主机"
        },
        parent,
        &[("取消", CANCEL), ("保存", SAVE), (connect_label, ACCEPT)],
    );
    if current.is_some() {
        let remove = dialog.add_button("删除书签", REMOVE);
        ui::class(&remove, "danger-action");
        if let Some(button_box) = remove
            .parent()
            .and_then(|parent| parent.downcast::<gtk::ButtonBox>().ok())
        {
            button_box.set_child_secondary(&remove, true);
        }
    }
    dialog.set_default_size(560, 798);
    dialog.set_default_response(ACCEPT);

    let content = dialog.content_area();
    let form = vbox(11);
    ui::bounds(&form, 14, 22, 12);

    // 1. Name + Icon picker ---------------------------------------------------
    let title = entry(&initial.title, "例如: Production Web 01");
    let icon_button = gtk::Button::new();
    icon_button.set_can_focus(false);
    icon_button.set_focus_on_click(false);
    ui::class(&icon_button, "host-icon-button");
    icon_button.set_tooltip_text(Some("选择主机图标"));
    if let Some(accessible) = icon_button.accessible() {
        accessible.set_name("选择主机图标");
    }
    let icon_id = Rc::new(RefCell::new(initial.icon.clone()));
    render_host_icon(&icon_button, &icon_id.borrow(), icon_dir);
    let parent_window: gtk::Window = parent.clone().upcast();
    {
        let icon_id = icon_id.clone();
        let folder = icon_dir.to_path_buf();
        let chooser_parent = parent_window.clone();
        let button = icon_button.clone();
        icon_button.connect_clicked(move |_| {
            let current = icon_id.borrow().clone();
            if let Some(id) = host_icon_picker(&chooser_parent, &current, &folder) {
                icon_id.replace(id.clone());
                render_host_icon(&button, &id, &folder);
            }
        });
    }
    let name_row = hbox(10);
    name_row.pack_start(&icon_button, false, false, 0);
    name_row.pack_start(&title, true, true, 0);
    form.pack_start(&modal_field("名称", true, &name_row), false, false, 0);

    // 2. Protocol segmented bar (+ secondary bar for extra protocols) ---------
    let kind = gtk::ComboBoxText::new();
    for (id, label) in [
        ("ssh", "SSH"),
        ("sftp", "SFTP"),
        ("telnet", "Telnet"),
        ("serial", "串口"),
        ("local", "本地"),
        ("ftp", "FTP"),
        ("ftps", "FTPS"),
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
    kind.set_no_show_all(true);
    kind.hide();

    let primary_track = segmented_track();
    let primary_buttons: Rc<RefCell<Vec<(String, gtk::Button)>>> = Rc::new(RefCell::new(Vec::new()));
    let other_track = segmented_track();
    ui::class(&other_track, "sub-track");
    other_track.set_no_show_all(true);
    let other_buttons: Rc<RefCell<Vec<(String, gtk::Button)>>> = Rc::new(RefCell::new(Vec::new()));

    for (id, label) in [
        ("ssh", "SSH"),
        ("sftp", "SFTP"),
        ("telnet", "Telnet"),
        ("serial", "串口"),
        ("local", "本地"),
        ("other", "其他"),
    ] {
        let button = segmented_button(label);
        let kind_ref = kind.clone();
        let id_str = id.to_string();
        let clicked = id_str.clone();
        button.connect_clicked(move |_| {
            if clicked == "other" {
                let current = active(&kind_ref);
                if !is_other_protocol(&current) {
                    kind_ref.set_active_id(Some("ftp"));
                }
            } else {
                kind_ref.set_active_id(Some(&clicked));
            }
        });
        primary_track.pack_start(&button, true, true, 0);
        primary_buttons.borrow_mut().push((id_str, button));
    }

    for (id, label) in OTHER_PROTOCOLS {
        let button = segmented_button(label);
        let kind_ref = kind.clone();
        let id_str = (*id).to_string();
        let clicked = id_str.clone();
        button.connect_clicked(move |_| {
            kind_ref.set_active_id(Some(&clicked));
        });
        other_track.pack_start(&button, true, true, 0);
        other_buttons.borrow_mut().push((id_str, button));
    }

    let protocol_box = vbox(6);
    protocol_box.pack_start(&primary_track, false, false, 0);
    protocol_box.pack_start(&other_track, false, false, 0);
    form.pack_start(&modal_field("协议", false, &protocol_box), false, false, 0);

    // 3. Protocol-specific details stack --------------------------------------
    let details = gtk::Stack::new();
    details.set_hhomogeneous(true);
    details.set_vhomogeneous(false);

    // 3a. Network page --------------------------------------------------------
    let network = vbox(11);
    let host = entry(&initial.host, "例如: 192.168.1.10 或 server.com");
    let port = entry(
        &if initial.port == 0 {
            String::new()
        } else {
            initial.port.to_string()
        },
        "22",
    );
    port.set_width_chars(6);
    port.set_input_purpose(gtk::InputPurpose::Digits);
    let addr_row = hbox(12);
    let host_field = modal_field("IP 地址", true, &host);
    host_field.set_hexpand(true);
    let port_field = modal_field("端口", false, &port);
    port.set_hexpand(false);
    port_field.set_hexpand(false);
    port_field.set_width_request(118);
    addr_row.pack_start(&host_field, true, true, 0);
    addr_row.pack_start(&port_field, false, false, 0);
    network.pack_start(&addr_row, false, false, 0);

    // Auth mode segmented control (SSH / SFTP)
    let initial_auth = if !initial.private_key_path.trim().is_empty() {
        1u8
    } else {
        0u8
    };
    let auth_mode = Rc::new(Cell::new(initial_auth)); // 0=manual, 1=key, 2=none
    let auth_track = segmented_track();
    let auth_btn_manual = segmented_button("手动输入");
    let auth_btn_key = segmented_button("私钥认证");
    let auth_btn_none = segmented_button("无密码");
    for btn in [&auth_btn_manual, &auth_btn_key, &auth_btn_none] {
        auth_track.pack_start(btn, true, true, 0);
    }
    let auth_section = modal_field("认证方式", false, &auth_track);
    network.pack_start(&auth_section, false, false, 0);

    let user = entry(&initial.username, "例如: root");
    let (password_box, password) = secret_with_toggle(&initial.password, "留空则连接时输入");
    let cred_row = hbox(12);
    cred_row.set_homogeneous(true);
    let user_field = modal_field("用户名（可选）", false, &user);
    let pass_field = modal_field("密码（可选）", false, &password_box);
    cred_row.pack_start(&user_field, true, true, 0);
    cred_row.pack_start(&pass_field, true, true, 0);
    network.pack_start(&cred_row, false, false, 0);

    let key = entry(&initial.private_key_path, "例如: ~/.ssh/id_ed25519");
    let key_browse = ui::lucide_button_sized("folder-open", "选择私钥文件", 15);
    key_browse.set_can_focus(false);
    ui::class(&key_browse, "modal-icon-btn");
    {
        let key_ref = key.clone();
        let owner = dialog.downgrade();
        key_browse.connect_clicked(move |_| {
            if let Some(owner) = owner.upgrade()
                && let Some(path) = choose_file(&owner, "选择 OpenSSH 私钥文件", false)
            {
                key_ref.set_text(&path.to_string_lossy());
            }
        });
    }
    let key_input_row = hbox(6);
    key_input_row.pack_start(&key, true, true, 0);
    key_input_row.pack_start(&key_browse, false, false, 0);
    let (key_pass_box, key_password) = secret_with_toggle(&initial.passphrase, "私钥口令（可选）");
    let key_section = vbox(12);
    key_section.pack_start(&modal_field("私钥路径", false, &key_input_row), false, false, 0);
    key_section.pack_start(&modal_field("私钥口令（可选）", false, &key_pass_box), false, false, 0);
    network.pack_start(&key_section, false, false, 0);

    let domain = entry(&initial.domain, "可选");
    let domain_field = modal_field("域（可选）", false, &domain);
    network.pack_start(&domain_field, false, false, 0);

    let secure = gtk::CheckButton::with_label("显式 FTPS（校验服务端证书）");
    secure.set_active(initial.secure || initial.protocol() == "ftps");
    network.pack_start(&secure, false, false, 0);

    let view = gtk::CheckButton::with_label("仅查看（只读模式）");
    view.set_active(initial.view_only);
    network.pack_start(&view, false, false, 0);
    details.add_named(&network, "network");

    // 3b. Local page ----------------------------------------------------------
    let local_form = vbox(14);
    let shell = entry(&initial.exec_linux, "留空使用全局默认 Shell");
    let args = gtk::TextView::new();
    args.set_monospace(true);
    args.set_size_request(-1, 72);
    args.buffer()
        .expect("text buffer")
        .set_text(&initial.exec_linux_args.join("\n"));
    let args_wrap = gtk::ScrolledWindow::new(gtk::Adjustment::NONE, gtk::Adjustment::NONE);
    args_wrap.set_policy(gtk::PolicyType::Never, gtk::PolicyType::Automatic);
    args_wrap.set_size_request(-1, 72);
    args_wrap.add(&args);
    ui::class(&args_wrap, "notes-field");
    local_form.pack_start(&modal_field("默认 Shell", false, &shell), false, false, 0);
    local_form.pack_start(
        &modal_field("启动参数（每行一个）", false, &args_wrap),
        false,
        false,
        0,
    );
    details.add_named(&local_form, "local");

    // 3c. Web page ------------------------------------------------------------
    let web = vbox(14);
    let url = entry(&initial.url, "https://example.com");
    web.pack_start(&modal_field("网页地址", true, &url), false, false, 0);
    details.add_named(&web, "web");

    // 3d. Serial page ---------------------------------------------------------
    let serial = vbox(14);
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
    let serial_top = hbox(12);
    serial_top.set_homogeneous(true);
    serial_top.pack_start(&modal_field("串口设备", true, &device), true, true, 0);
    serial_top.pack_start(&modal_field("波特率", false, &baud), true, true, 0);
    serial.pack_start(&serial_top, false, false, 0);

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
    let serial_r2 = hbox(12);
    serial_r2.set_homogeneous(true);
    serial_r2.pack_start(&modal_field("数据位", false, &bits), true, true, 0);
    serial_r2.pack_start(&modal_field("停止位", false, &stop), true, true, 0);
    serial.pack_start(&serial_r2, false, false, 0);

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
    let serial_r3 = hbox(12);
    serial_r3.set_homogeneous(true);
    serial_r3.pack_start(&modal_field("校验位", false, &parity), true, true, 0);
    serial_r3.pack_start(&modal_field("流控", false, &flow), true, true, 0);
    serial.pack_start(&serial_r3, false, false, 0);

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
            ("crlf", "LF → CRLF"),
            ("cr", "CR → CRLF"),
            ("auto", "自动"),
        ],
        &initial.rx_line_ending,
        "none",
    );
    let serial_r4 = hbox(12);
    serial_r4.set_homogeneous(true);
    serial_r4.pack_start(&modal_field("发送换行", false, &tx), true, true, 0);
    serial_r4.pack_start(&modal_field("接收换行", false, &rx), true, true, 0);
    serial.pack_start(&serial_r4, false, false, 0);
    details.add_named(&serial, "serial");

    form.pack_start(&details, false, false, 0);

    // 4. Group selector -------------------------------------------------------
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
    form.pack_start(&modal_field("分组", false, &group), false, false, 0);

    // 5. Connection mode (Direct / SSH Jump / Proxy) --------------------------
    let initial_conn = if !initial.proxy_jump.trim().is_empty() {
        1u8
    } else if !initial.proxy.trim().is_empty() {
        2u8
    } else {
        0u8
    };
    let conn_mode = Rc::new(Cell::new(initial_conn)); // 0=direct, 1=jump, 2=proxy
    let conn_track = segmented_track();
    let conn_btn_direct = segmented_button("直接连接");
    let conn_btn_jump = segmented_button("SSH 跳板");
    let conn_btn_proxy = segmented_button("代理访问");
    for btn in [&conn_btn_direct, &conn_btn_jump, &conn_btn_proxy] {
        conn_track.pack_start(btn, true, true, 0);
    }
    let jump = entry(&initial.proxy_jump, "例如: user@jump.example.com:22");
    let jump_field = modal_field("SSH 跳板机", false, &jump);
    let (session_proxy_box, session_proxy) =
        secret_with_toggle(&initial.proxy, "留空继承全局代理，如 socks5://127.0.0.1:1080");
    session_proxy.set_input_purpose(gtk::InputPurpose::Url);
    let proxy_field = modal_field("连接代理", false, &session_proxy_box);

    let conn_section = vbox(10);
    conn_section.pack_start(&modal_field("连接方式", false, &conn_track), false, false, 0);
    conn_section.pack_start(&jump_field, false, false, 0);
    conn_section.pack_start(&proxy_field, false, false, 0);
    form.pack_start(&conn_section, false, false, 0);

    // 6. Notes with placeholder overlay ---------------------------------------
    let (notes_widget, description) =
        notes_area(&initial.description, "可填写用途、环境、负责人等信息", 64);
    form.pack_start(&modal_field("备注", false, &notes_widget), false, false, 0);

    // 7. Advanced settings expander -------------------------------------------
    let advanced = gtk::Expander::new(Some("高级设置"));
    ui::class(&advanced, "modal-advanced");
    let adv_box = vbox(12);
    adv_box.set_margin_top(10);
    let remote = entry(&initial.start_directory, "默认使用远程主目录");
    let local = entry(&initial.start_directory_local, "默认使用主目录");
    let dir_row = hbox(12);
    dir_row.set_homogeneous(true);
    let remote_field = modal_field("远程目录", false, &remote);
    let local_field = modal_field("本地目录", false, &local);
    dir_row.pack_start(&remote_field, true, true, 0);
    dir_row.pack_start(&local_field, true, true, 0);
    adv_box.pack_start(&dir_row, false, false, 0);

    let ssh_toggles = vbox(8);
    let enable_ssh = gtk::CheckButton::with_label("打开 SSH 终端");
    let enable_sftp = gtk::CheckButton::with_label("启用图形 SFTP");
    enable_ssh.set_active(initial.enable_ssh != Some(false));
    enable_sftp.set_active(initial.enable_sftp != Some(false));
    let x11 = gtk::CheckButton::with_label("允许 X11 转发");
    x11.set_active(initial.x11);
    let forward = gtk::CheckButton::with_label("转发 SSH agent（仅用于可信主机）");
    forward.set_active(initial.agent_forward);
    let toggle_r1 = hbox(16);
    toggle_r1.pack_start(&enable_ssh, false, false, 0);
    toggle_r1.pack_start(&enable_sftp, false, false, 0);
    let toggle_r2 = hbox(16);
    toggle_r2.pack_start(&x11, false, false, 0);
    toggle_r2.pack_start(&forward, false, false, 0);
    ssh_toggles.pack_start(&toggle_r1, false, false, 0);
    ssh_toggles.pack_start(&toggle_r2, false, false, 0);
    adv_box.pack_start(&ssh_toggles, false, false, 0);
    advanced.add(&adv_box);
    form.pack_start(&advanced, false, false, 0);

    let validation = wrapping("", "danger");
    validation.set_no_show_all(true);
    form.pack_start(&validation, false, false, 0);

    let scroll = ui::scrolled();
    scroll.add(&form);
    content.pack_start(&scroll, true, true, 0);

    // Reactive visibility sync ------------------------------------------------
    let sync_ui: Rc<dyn Fn()> = Rc::new({
        let kind = kind.clone();
        let primary_buttons = primary_buttons.clone();
        let other_buttons = other_buttons.clone();
        let other_track = other_track.clone();
        let details = details.clone();
        let auth_mode = auth_mode.clone();
        let auth_section = auth_section.clone();
        let auth_btn_manual = auth_btn_manual.clone();
        let auth_btn_key = auth_btn_key.clone();
        let auth_btn_none = auth_btn_none.clone();
        let cred_row = cred_row.clone();
        let user_field = user_field.clone();
        let pass_field = pass_field.clone();
        let key_section = key_section.clone();
        let domain_field = domain_field.clone();
        let secure = secure.clone();
        let view = view.clone();
        let conn_mode = conn_mode.clone();
        let conn_section = conn_section.clone();
        let conn_btn_direct = conn_btn_direct.clone();
        let conn_btn_jump = conn_btn_jump.clone();
        let conn_btn_proxy = conn_btn_proxy.clone();
        let jump_field = jump_field.clone();
        let proxy_field = proxy_field.clone();
        let remote_field = remote_field.clone();
        let local_field = local_field.clone();
        let ssh_toggles = ssh_toggles.clone();
        let advanced = advanced.clone();
        let port = port.clone();
        let password = password.clone();
        let validation = validation.clone();
        move || {
            let id = active(&kind);
            let is_other = is_other_protocol(&id);
            for (btn_id, btn) in primary_buttons.borrow().iter() {
                set_active_class(btn, (btn_id == "other" && is_other) || btn_id == &id);
            }
            other_track.set_visible(is_other);
            if is_other {
                other_track.show_all();
                for (btn_id, btn) in other_buttons.borrow().iter() {
                    set_active_class(btn, btn_id == &id);
                }
            }

            let is_ssh = matches!(id.as_str(), "ssh" | "sftp");
            let is_network = !matches!(id.as_str(), "local" | "serial" | "web");
            details.set_visible_child_name(match id.as_str() {
                "local" | "serial" | "web" => &id,
                _ => "network",
            });

            // Auth & credentials
            let am = auth_mode.get();
            auth_section.set_visible(is_ssh);
            set_active_class(&auth_btn_manual, am == 0);
            set_active_class(&auth_btn_key, am == 1);
            set_active_class(&auth_btn_none, am == 2);

            let show_user = matches!(id.as_str(), "ssh" | "sftp" | "ftp" | "ftps" | "rdp");
            let show_pass = (is_ssh && am == 0) || matches!(id.as_str(), "ftp" | "ftps");
            let show_key = is_ssh && am == 1;
            cred_row.set_visible(show_user || show_pass);
            cred_row.set_homogeneous(show_user && show_pass);
            user_field.set_visible(show_user);
            pass_field.set_visible(show_pass);
            key_section.set_visible(show_key);
            domain_field.set_visible(id == "rdp");
            secure.set_visible(id == "ftp");
            view.set_visible(matches!(id.as_str(), "vnc" | "spice"));

            // Connection mode
            conn_section.set_visible(is_network);
            conn_btn_jump.set_visible(is_ssh);
            let mut cm = conn_mode.get();
            if cm == 1 && !is_ssh {
                cm = 0;
                conn_mode.set(0);
            }
            set_active_class(&conn_btn_direct, cm == 0);
            set_active_class(&conn_btn_jump, cm == 1);
            set_active_class(&conn_btn_proxy, cm == 2);
            jump_field.set_visible(is_network && is_ssh && cm == 1);
            proxy_field.set_visible(is_network && cm == 2);

            // Advanced settings
            let show_local = matches!(id.as_str(), "ssh" | "sftp" | "local" | "ftp" | "ftps");
            remote_field.set_visible(is_ssh);
            local_field.set_visible(show_local);
            ssh_toggles.set_visible(is_ssh);
            advanced.set_visible(is_ssh || show_local);

            password.set_placeholder_text(Some(if matches!(id.as_str(), "ftp" | "ftps") {
                "匿名连接可留空"
            } else {
                "留空则连接时输入"
            }));
            port.set_placeholder_text(Some(&format!(
                "{}",
                Bookmark {
                    kind: id.clone(),
                    ..Bookmark::default()
                }
                .effective_port()
            )));
            validation.hide();
        }
    });

    for (mode, btn) in [
        (0u8, &auth_btn_manual),
        (1u8, &auth_btn_key),
        (2u8, &auth_btn_none),
    ] {
        let auth_mode = auth_mode.clone();
        let sync = sync_ui.clone();
        btn.connect_clicked(move |_| {
            auth_mode.set(mode);
            sync();
        });
    }
    for (mode, btn) in [
        (0u8, &conn_btn_direct),
        (1u8, &conn_btn_jump),
        (2u8, &conn_btn_proxy),
    ] {
        let conn_mode = conn_mode.clone();
        let sync = sync_ui.clone();
        btn.connect_clicked(move |_| {
            conn_mode.set(mode);
            sync();
        });
    }
    {
        let sync = sync_ui.clone();
        kind.connect_changed(move |_| sync());
    }

    dialog.show_all();
    sync_ui();
    if initial.protocol() == "ssh" && initial.host.is_empty() {
        host.grab_focus();
    }

    let result = loop {
        let response = dialog.run();
        if response == REMOVE {
            if ui::confirm_action(
                Some(parent.upcast_ref::<gtk::Window>()),
                "删除连接书签？",
                "不会影响服务端和已打开的会话。",
                "取消",
                "删除",
                true,
            ) {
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
                    let cm = conn_mode.get();
                    bookmark.proxy = if cm == 2 {
                        trimmed(&session_proxy)
                    } else {
                        String::new()
                    };
                    proxy::validate(&bookmark.proxy)?;
                    bookmark.domain = trimmed(&domain);
                    bookmark.secure = secure.is_active();
                    bookmark.view_only = view.is_active();
                    if matches!(bookmark.protocol(), "ssh" | "sftp") {
                        let am = auth_mode.get();
                        match am {
                            0 => {
                                bookmark.password = password.text().to_string();
                                bookmark.private_key_path.clear();
                                bookmark.private_key.clear();
                                bookmark.passphrase.clear();
                            }
                            1 => {
                                bookmark.password.clear();
                                let path = trimmed(&key);
                                if path != initial.private_key_path {
                                    bookmark.private_key.clear();
                                }
                                bookmark.private_key_path = path;
                                bookmark.passphrase = key_password.text().to_string();
                            }
                            _ => {
                                bookmark.password.clear();
                                bookmark.private_key_path.clear();
                                bookmark.private_key.clear();
                                bookmark.passphrase.clear();
                            }
                        }
                        bookmark.proxy_jump = if cm == 1 {
                            trimmed(&jump)
                        } else {
                            String::new()
                        };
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
                    } else if matches!(bookmark.protocol(), "ftp" | "ftps") {
                        bookmark.password = password.text().to_string();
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
            Err(error) => {
                validation.set_text(&ui::error_chain(&error));
                validation.show();
            }
        }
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
    dialog.set_default_size(420, -1);
    dialog.set_resizable(false);
    let form = vbox(12);
    ui::bounds(&form, 18, 22, 18);
    let input = entry(initial, "输入名称");
    if let Some(accessible) = input.accessible() {
        accessible.set_name(label);
    }
    form.pack_start(&modal_field(label, true, &input), false, false, 0);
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
    dialog.set_default_size(580, 600);
    let selected = Rc::new(RefCell::new(current.to_string()));
    let content = dialog.content_area();
    content.set_spacing(12);
    ui::bounds(&content, 16, 20, 16);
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
    let upload = ui::lucide_action("上传自定义图标…", "upload", ui::Ink::Current);
    upload.set_can_focus(false);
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
    button.set_can_focus(false);
    ui::class(&button, "host-icon-choice");
    if *selected.borrow() == id {
        ui::class(&button, "selected");
    }
    let content = vbox(5);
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
    let none = ui::lucide("x", 24, ui::Ink::Muted);
    items.push(icon_choice("", "无图标", none.upcast(), selected, dialog));
    for (id, label) in ui::HOST_ICONS {
        if let Some(icon) = ui::host_icon(id, 28, directory) {
            items.push(icon_choice(id, label, icon.upcast(), selected, dialog));
        }
    }
    for name in custom_icons(directory) {
        let id = format!("custom:{name}");
        if let Some(icon) = ui::host_icon(&id, 28, directory) {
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

pub(crate) fn custom_icons(directory: &Path) -> Vec<String> {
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

pub(crate) fn copy_icon(path: &Path, directory: &Path) -> Option<String> {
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
    dialog.set_default_size(480, -1);
    dialog.set_resizable(false);
    let form = vbox(14);
    ui::bounds(&form, 18, 22, 18);
    let msg = wrapping(
        "选择原生版加密备份，或从旧版「设置 → 同步 → 导出」保存的数据。系统密钥环保护的旧数据请先在旧版解锁后导出。",
        "dialog-description",
    );
    form.pack_start(&msg, false, false, 0);
    if let Some(path) = detected.as_ref() {
        let location = wrapping(&path.display().to_string(), "tool-mono");
        form.pack_start(&location, false, false, 0);
    }
    let (phrase_box, phrase) = secret_with_toggle("", "仅在备份已加密时输入密码");
    form.pack_start(
        &modal_field("备份密码（如已加密）", false, &phrase_box),
        false,
        false,
        0,
    );
    dialog.content_area().add(&form);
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
    dialog.set_default_size(460, -1);
    dialog.set_resizable(false);
    let form = vbox(14);
    ui::bounds(&form, 18, 22, 18);
    let (first_box, first) = secret_with_toggle("", "至少 10 个字符");
    let (second_box, second) = secret_with_toggle("", "再次输入备份密码");
    let status = wrapping(
        "导入备份时需要此密码。请使用新的文件名保存。",
        "dialog-description",
    );
    form.pack_start(&modal_field("备份密码", true, &first_box), false, false, 0);
    form.pack_start(&modal_field("确认密码", true, &second_box), false, false, 0);
    form.pack_start(&status, false, false, 0);
    dialog.content_area().add(&form);
    dialog.set_default_response(ACCEPT);
    dialog.show_all();
    let password = loop {
        if dialog.run() != ACCEPT {
            break None;
        }
        if first.text().chars().count() < 10 || first.text() != second.text() {
            ui::class(&status, "danger");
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
    dialog.set_default_size(520, 460);
    let content = dialog.content_area();
    content.set_spacing(14);
    ui::bounds(&content, 18, 22, 16);
    let picker = gtk::ComboBoxText::new();
    let title = entry("", "例如: 重启 Nginx");
    let (cmd_widget, command) = notes_area("", "输入要发送到终端的命令…", 112);
    command.set_monospace(true);
    command.set_wrap_mode(gtk::WrapMode::Char);

    let items = Rc::new(RefCell::new(source.to_vec()));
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
    content.pack_start(&modal_field("选择命令", false, &picker), false, false, 0);
    content.pack_start(&modal_field("命令名称", true, &title), false, false, 0);
    content.pack_start(&modal_field("命令内容", true, &cmd_widget), true, true, 0);

    let remove = ui::lucide_action("从列表移除", "trash-2", ui::Ink::Current);
    remove.set_can_focus(false);
    remove.set_halign(gtk::Align::Start);
    ui::class(&remove, "danger-action");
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

// Form helpers ----------------------------------------------------------------

fn is_other_protocol(id: &str) -> bool {
    OTHER_PROTOCOLS.iter().any(|(other, _)| *other == id)
}

fn hbox(spacing: i32) -> gtk::Box {
    gtk::Box::new(gtk::Orientation::Horizontal, spacing)
}

fn vbox(spacing: i32) -> gtk::Box {
    gtk::Box::new(gtk::Orientation::Vertical, spacing)
}

fn modal_field<W: IsA<gtk::Widget>>(title: &str, required: bool, control: &W) -> gtk::Box {
    let container = vbox(6);
    let label_row = hbox(4);
    let label = ui::text(title, "modal-label");
    label.set_xalign(0.0);
    label_row.pack_start(&label, false, false, 0);
    if required {
        let star = ui::text("*", "required-mark");
        label_row.pack_start(&star, false, false, 0);
    }
    container.pack_start(&label_row, false, false, 0);
    control.set_hexpand(true);
    container.pack_start(control, false, false, 0);
    container
}

fn segmented_track() -> gtk::Box {
    let track = hbox(3);
    track.set_homogeneous(true);
    ui::class(&track, "segmented-track");
    track
}

fn segmented_button(label: &str) -> gtk::Button {
    let btn = gtk::Button::with_label(label);
    btn.set_can_focus(false);
    btn.set_focus_on_click(false);
    ui::class(&btn, "segmented-btn");
    btn
}

fn set_active_class(widget: &impl IsA<gtk::Widget>, active: bool) {
    if active {
        ui::class(widget, "active");
    } else {
        widget.style_context().remove_class("active");
    }
}

fn secret_with_toggle(text: &str, placeholder: &str) -> (gtk::Box, gtk::Entry) {
    let container = hbox(0);
    ui::class(&container, "password-box");
    let input = entry(text, placeholder);
    input.set_visibility(false);
    input.set_input_purpose(gtk::InputPurpose::Password);
    ui::class(&input, "password-entry");
    let toggle = ui::lucide_button_sized("eye", "显示或隐藏密码", 15);
    toggle.set_can_focus(false);
    ui::class(&toggle, "password-toggle");
    let visible = Rc::new(Cell::new(false));
    {
        let input = input.clone();
        let visible = visible.clone();
        toggle.connect_clicked(move |btn| {
            let next = !visible.get();
            visible.set(next);
            input.set_visibility(next);
            for child in btn.children() {
                btn.remove(&child);
            }
            btn.add(&ui::lucide(
                if next { "eye-off" } else { "eye" },
                15,
                ui::Ink::Current,
            ));
            btn.show_all();
        });
    }
    container.pack_start(&input, true, true, 0);
    container.pack_end(&toggle, false, false, 0);
    (container, input)
}

fn notes_area(initial: &str, placeholder: &str, height: i32) -> (gtk::Overlay, gtk::TextView) {
    let view = gtk::TextView::new();
    view.set_wrap_mode(gtk::WrapMode::WordChar);
    view.set_size_request(-1, height);
    let buffer = view.buffer().expect("text buffer");
    buffer.set_text(initial);
    let scroll = gtk::ScrolledWindow::new(gtk::Adjustment::NONE, gtk::Adjustment::NONE);
    scroll.set_policy(gtk::PolicyType::Never, gtk::PolicyType::Automatic);
    scroll.set_size_request(-1, height);
    scroll.add(&view);
    ui::class(&scroll, "notes-field");

    let overlay = gtk::Overlay::new();
    overlay.add(&scroll);
    let hint = ui::text(placeholder, "notes-placeholder");
    hint.set_halign(gtk::Align::Start);
    hint.set_valign(gtk::Align::Start);
    hint.set_margin_start(11);
    hint.set_margin_top(9);
    hint.set_no_show_all(true);
    hint.set_visible(initial.is_empty());
    overlay.add_overlay(&hint);
    overlay.set_overlay_pass_through(&hint, true);
    {
        let hint = hint.downgrade();
        buffer.connect_changed(move |buf| {
            if let Some(hint) = hint.upgrade() {
                hint.set_visible(buf.char_count() == 0);
            }
        });
    }
    (overlay, view)
}

fn entry(text: &str, placeholder: &str) -> gtk::Entry {
    let input = gtk::Entry::new();
    input.set_text(text);
    input.set_placeholder_text(Some(placeholder));
    input.set_activates_default(true);
    input
}

fn render_host_icon(button: &gtk::Button, id: &str, directory: &Path) {
    for child in button.children() {
        button.remove(&child);
    }
    let image: gtk::Widget = ui::host_icon(id, 22, directory)
        .map(|icon| icon.upcast())
        .unwrap_or_else(|| ui::lucide("image", 18, ui::Ink::Muted).upcast());
    button.add(&image);
    button.show_all();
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
fn wrapping(text: &str, style: &str) -> gtk::Label {
    let label = ui::text(text, style);
    label.set_line_wrap(true);
    label.set_line_wrap_mode(pango::WrapMode::WordChar);
    label.set_max_width_chars(64);
    label
}
pub(crate) fn choose_file(
    parent: &impl IsA<gtk::Window>,
    title: &str,
    images: bool,
) -> Option<PathBuf> {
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
