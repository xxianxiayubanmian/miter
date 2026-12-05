use crate::{
    dialogs::{self, cli_settings},
    model::{Appearance, HighlightRule, WorkspaceData},
    proxy, ui,
    wallpaper::Wallpaper,
};
use gtk::{gdk, glib, pango, prelude::*};
use std::{
    cell::{Cell, RefCell},
    path::Path,
    rc::Rc,
};
use zeroize::Zeroizing;

pub struct Callbacks {
    pub on_apply: Rc<dyn Fn(WorkspaceData) -> bool>,
    pub on_import: Rc<dyn Fn()>,
    pub on_export: Rc<dyn Fn()>,
    pub on_close: Rc<dyn Fn()>,
    pub on_reset: Rc<dyn Fn(&str)>,
}

struct SectionMeta {
    id: &'static str,
    icon: &'static str,
    label: &'static str,
    subtitle: &'static str,
    group: &'static str,
}

const SECTIONS: &[SectionMeta] = &[
    SectionMeta {
        id: "appearance",
        icon: "image",
        label: "外观",
        subtitle: "主题风格、窗口背景图与不透明度",
        group: "偏好",
    },
    SectionMeta {
        id: "terminal",
        icon: "square-terminal",
        label: "终端",
        subtitle: "终端字体、光标样式与本地 Shell 启动参数",
        group: "偏好",
    },
    SectionMeta {
        id: "highlights",
        icon: "pencil",
        label: "关键字高亮",
        subtitle: "终端输出关键字自动着色规则",
        group: "偏好",
    },
    SectionMeta {
        id: "startup",
        icon: "play",
        label: "启动",
        subtitle: "标签页恢复与启动时默认打开的主机",
        group: "偏好",
    },
    SectionMeta {
        id: "files",
        icon: "folder",
        label: "文件与界面",
        subtitle: "文件面板行为与侧边栏显示选项",
        group: "偏好",
    },
    SectionMeta {
        id: "icons",
        icon: "layers",
        label: "主机图标",
        subtitle: "浏览内置图标或上传自定义 PNG / JPEG / WebP",
        group: "管理",
    },
    SectionMeta {
        id: "proxy",
        icon: "globe",
        label: "网络代理",
        subtitle: "为新建连接与网络背景配置统一代理",
        group: "管理",
    },
    SectionMeta {
        id: "cli",
        icon: "terminal",
        label: "外部 CLI",
        subtitle: "本机命令行调用与 Agent Skills 集成",
        group: "管理",
    },
    SectionMeta {
        id: "backup",
        icon: "cloud-upload",
        label: "导入与备份",
        subtitle: "迁移旧版配置或导出加密备份",
        group: "管理",
    },
    SectionMeta {
        id: "about",
        icon: "info",
        label: "版本信息",
        subtitle: "应用版本与本地配置文件位置",
        group: "管理",
    },
];

pub struct BuiltSettings {
    pub widget: gtk::Box,
    pub back: Rc<dyn Fn()>,
}

pub fn build(
    window: &gtk::ApplicationWindow,
    current: &WorkspaceData,
    directory: &Path,
    wallpaper: &Wallpaper,
    initial_section: Option<&str>,
    callbacks: Callbacks,
) -> BuiltSettings {
    let root = hbox(0);
    root.set_hexpand(true);
    root.set_vexpand(true);
    ui::class(&root, "settings-view");

    let active_section = Rc::new(RefCell::new(
        initial_section
            .filter(|id| SECTIONS.iter().any(|item| item.id == *id))
            .unwrap_or("appearance")
            .to_string(),
    ));
    let dirty = Rc::new(Cell::new(false));
    let initializing = Rc::new(Cell::new(true));

    // Left navigation rail (Termark-inspired) ---------------------------------
    let nav = vbox(0);
    nav.set_width_request(220);
    nav.set_hexpand(false);
    nav.set_vexpand(true);
    ui::class(&nav, "settings-nav");

    let nav_top = hbox(0);
    ui::bounds(&nav_top, 10, 12, 8);
    let back_button = ui::lucide_action("返回应用", "arrow-left", ui::Ink::Current);
    back_button.set_can_focus(false);
    ui::class(&back_button, "settings-back");
    if let Some(child) = back_button.child() {
        child.set_halign(gtk::Align::Start);
    }
    nav_top.pack_start(&back_button, true, true, 0);
    nav.pack_start(&nav_top, false, false, 0);

    let nav_list = vbox(2);
    ui::bounds(&nav_list, 4, 10, 12);
    let nav_scroll = ui::scrolled();
    nav_scroll.add(&nav_list);
    nav.pack_start(&nav_scroll, true, true, 0);

    let nav_footer = hbox(8);
    ui::class(&nav_footer, "settings-nav-footer");
    ui::bounds(&nav_footer, 8, 16, 12);
    nav_footer.pack_start(
        &ui::text(
            concat!("Miter · v", env!("CARGO_PKG_VERSION")),
            "compact-muted",
        ),
        false,
        false,
        0,
    );
    nav.pack_end(&nav_footer, false, false, 0);

    root.pack_start(&nav, false, false, 0);

    // Right main area ---------------------------------------------------------
    let main = vbox(0);
    main.set_hexpand(true);
    main.set_vexpand(true);
    ui::class(&main, "settings-main");

    let top_strip = hbox(4);
    ui::class(&top_strip, "window-strip");
    ui::class(&top_strip, "settings-top-strip");
    let controls = window_controls(window);
    top_strip.pack_end(&controls, false, false, 0);
    let top_drag = drag_area(window, &top_strip);
    main.pack_start(&top_drag, false, false, 0);

    let header_bar = hbox(12);
    ui::class(&header_bar, "settings-page-header");
    let title_box = vbox(2);
    let page_title = ui::text("外观", "settings-page-title");
    let page_subtitle = ui::text("", "settings-page-subtitle");
    title_box.pack_start(&page_title, false, false, 0);
    title_box.pack_start(&page_subtitle, false, false, 0);
    header_bar.pack_start(&title_box, true, true, 0);

    let actions_box = hbox(8);
    actions_box.set_valign(gtk::Align::Center);
    let status_pill = ui::text("已保存", "settings-status-pill");
    status_pill.set_valign(gtk::Align::Center);
    status_pill.set_no_show_all(true);
    let reset_button = gtk::Button::with_label("重置");
    reset_button.set_can_focus(false);
    reset_button.set_no_show_all(true);
    ui::class(&reset_button, "settings-action-btn");
    let save_button = gtk::Button::with_label("保存应用");
    save_button.set_can_focus(false);
    ui::class(&save_button, "primary-action");
    ui::class(&save_button, "settings-save-btn");
    actions_box.pack_start(&status_pill, false, false, 0);
    actions_box.pack_start(&reset_button, false, false, 0);
    actions_box.pack_start(&save_button, false, false, 0);
    header_bar.pack_end(&actions_box, false, false, 0);
    let header_drag = drag_area(window, &header_bar);
    main.pack_start(&header_drag, false, false, 0);

    let stack = gtk::Stack::new();
    stack.set_transition_type(gtk::StackTransitionType::None);
    stack.set_hhomogeneous(false);
    stack.set_vhomogeneous(false);
    stack.set_hexpand(true);
    stack.set_vexpand(true);
    main.pack_start(&stack, true, true, 0);

    root.pack_start(&main, true, true, 0);

    let mark_dirty: Rc<dyn Fn()> = Rc::new({
        let dirty = dirty.clone();
        let initializing = initializing.clone();
        let status_pill = status_pill.clone();
        let reset_button = reset_button.clone();
        move || {
            if initializing.get() {
                return;
            }
            dirty.set(true);
            status_pill.set_text("有未保存更改");
            ui::class(&status_pill, "dirty");
            status_pill.show();
            reset_button.show();
        }
    });

    // Shared proxy controls (needed by wallpaper preview too) -----------------
    let global_proxy = gtk::CheckButton::with_label("启用全局代理");
    global_proxy.set_active(current.enable_global_proxy);
    let proxy_address = secret(&current.proxy, "socks5://127.0.0.1:1080");
    proxy_address.set_input_purpose(gtk::InputPurpose::Url);

    // 1. Appearance page ------------------------------------------------------
    let appearance_page = page_column();
    let light_choice = Rc::new(Cell::new(current.appearance.light));

    let theme_card = settings_card("主题模式", "切换深色或浅色界面配色");
    let theme_row = hbox(4);
    theme_row.set_homogeneous(true);
    theme_row.set_halign(gtk::Align::Start);
    theme_row.set_size_request(210, -1);
    ui::class(&theme_row, "segmented-track");
    let dark_btn = gtk::Button::with_label("深色");
    let light_btn = gtk::Button::with_label("浅色");
    for btn in [&dark_btn, &light_btn] {
        btn.set_can_focus(false);
        ui::class(btn, "segmented-btn");
        theme_row.pack_start(btn, true, true, 0);
    }
    let sync_theme_buttons = {
        let dark_btn = dark_btn.clone();
        let light_btn = light_btn.clone();
        move |is_light: bool| {
            if is_light {
                dark_btn.style_context().remove_class("active");
                ui::class(&light_btn, "active");
            } else {
                light_btn.style_context().remove_class("active");
                ui::class(&dark_btn, "active");
            }
        }
    };
    sync_theme_buttons(current.appearance.light);
    dark_btn.connect_clicked({
        let light_choice = light_choice.clone();
        let sync = sync_theme_buttons.clone();
        let mark_dirty = mark_dirty.clone();
        move |_| {
            if light_choice.replace(false) {
                sync(false);
                mark_dirty();
            }
        }
    });
    light_btn.connect_clicked({
        let light_choice = light_choice.clone();
        let sync = sync_theme_buttons.clone();
        let mark_dirty = mark_dirty.clone();
        move |_| {
            if !light_choice.replace(true) {
                sync(true);
                mark_dirty();
            }
        }
    });
    theme_card.pack_start(&theme_row, false, false, 0);
    appearance_page.pack_start(&theme_card, false, false, 0);

    let bg_card = settings_card("窗口背景", "背景图连续透出于侧边栏、终端与工具箱之后");
    let bg_grid = grid();
    let background = entry(&current.appearance.wallpaper, "本地图片路径或 https://…");
    let browse = ui::lucide_button_sized("folder-open", "选择背景图片", 15);
    browse.set_can_focus(false);
    let clear = ui::lucide_button_sized("x", "移除背景图片", 15);
    clear.set_can_focus(false);
    let bg_box = hbox(6);
    bg_box.pack_start(&background, true, true, 0);
    bg_box.pack_start(&browse, false, false, 0);
    bg_box.pack_start(&clear, false, false, 0);

    let owner = window.downgrade();
    browse.connect_clicked({
        let bg = background.clone();
        move |_| {
            if let Some(owner) = owner.upgrade()
                && let Some(path) = dialogs::choose_file(&owner, "选择背景图片", true)
            {
                bg.set_text(&path.to_string_lossy());
            }
        }
    });
    clear.connect_clicked({
        let bg = background.clone();
        move |_| bg.set_text("")
    });

    let opacity = gtk::Scale::with_range(gtk::Orientation::Horizontal, 0., 100., 1.);
    ui::class(&opacity, "wallpaper-opacity");
    opacity.set_value(f64::from(current.appearance.wallpaper_opacity));
    opacity.set_digits(0);
    opacity.set_draw_value(true);
    opacity.set_tooltip_text(Some(
        "仅调节背景图的可见程度。0% 使用主题底色，不影响终端文字和按钮。",
    ));

    ui::field(&bg_grid, 0, "背景图片", &bg_box);
    ui::field(&bg_grid, 1, "图片不透明度 %", &opacity);

    let preview_content = vbox(0);
    preview_content.set_size_request(-1, 140);
    let preview = Rc::new(wallpaper.preview(&preview_content));
    ui::class(preview.widget(), "settings-preview");
    bg_grid.attach(preview.widget(), 0, 2, 2, 1);

    let preview_button = ui::lucide_action("预览图片", "refresh-cw", ui::Ink::Current);
    preview_button.set_can_focus(false);
    ui::class(&preview_button, "settings-action-btn");
    let preview_status = wrapping("未使用背景图片", "tool-secondary");
    let preview_row = hbox(10);
    preview_row.pack_start(&preview_button, false, false, 0);
    preview_row.pack_start(&preview_status, true, true, 0);
    bg_grid.attach(&preview_row, 0, 3, 2, 1);

    opacity.connect_value_changed({
        let preview = Rc::downgrade(&preview);
        let mark_dirty = mark_dirty.clone();
        move |slider| {
            if let Some(preview) = preview.upgrade() {
                preview.set_opacity(slider.value().round() as u8);
            }
            mark_dirty();
        }
    });

    let refresh_preview = Rc::new({
        let preview = Rc::downgrade(&preview);
        let opacity = opacity.downgrade();
        let path = background.downgrade();
        let label = preview_status.downgrade();
        let enabled = global_proxy.downgrade();
        let proxy_address = proxy_address.downgrade();
        move || {
            let (Some(preview), Some(path), Some(opacity), Some(label)) = (
                preview.upgrade(),
                path.upgrade(),
                opacity.upgrade(),
                label.upgrade(),
            ) else {
                return;
            };
            let appearance = Appearance {
                wallpaper: trimmed(&path),
                wallpaper_opacity: opacity.value().round() as u8,
                ..Appearance::initial()
            };
            label.set_text(if appearance.wallpaper.is_empty() {
                "未使用背景图片"
            } else {
                "图片不透明度实时预览"
            });
            preview
                .widget()
                .set_visible(!appearance.wallpaper.is_empty());
            let label = label.downgrade();
            let proxy = enabled
                .upgrade()
                .filter(|toggle| toggle.is_active())
                .and_then(|_| proxy_address.upgrade())
                .map(|entry| Zeroizing::new(trimmed(&entry)));
            preview.apply(
                &appearance,
                proxy.as_ref().map(|address| address.as_str()),
                move |result| {
                    if let Some(label) = label.upgrade() {
                        match result {
                            Ok(()) => label.set_text("背景预览"),
                            Err(error) => label.set_text(&format!("无法预览图片：{error:#}")),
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
        let mark_dirty = mark_dirty.clone();
        move |entry| {
            mark_dirty();
            let path = entry.text();
            if path.is_empty()
                || (Path::new(path.as_str()).is_absolute() && Path::new(path.as_str()).is_file())
            {
                refresh();
            }
        }
    });
    bg_card.pack_start(&bg_grid, false, false, 0);
    appearance_page.pack_start(&bg_card, false, false, 0);
    add_page(&stack, "appearance", &appearance_page);

    // 2. Terminal page --------------------------------------------------------
    let terminal_page = page_column();
    let term_card = settings_card("终端字体与行为", "调整终端显示字体、字号与光标样式");
    let term_grid = grid();
    let mut font_value = current.appearance.font.as_str();
    if cfg!(windows) && font_value.eq_ignore_ascii_case("monospace") {
        font_value = "";
    }
    let font = entry(
        font_value,
        if cfg!(windows) {
            "Cascadia Code（默认）"
        } else {
            "Monospace"
        },
    );
    #[cfg(windows)]
    font.set_tooltip_text(Some(
        "留空使用 Cascadia Code。建议选用等宽字体；比例字体只用于补齐字符。",
    ));
    let size = spin(8., 42., current.appearance.font_size as f64);
    let scrollback = spin(100., 200_000., current.appearance.scrollback as f64);
    let blink = gtk::CheckButton::with_label("闪烁光标");
    blink.set_active(current.appearance.cursor_blink);
    let cursor = combo(
        &[("block", "方块"), ("bar", "竖线"), ("underline", "下划线")],
        &current.appearance.cursor_shape,
        "block",
    );
    ui::field(&term_grid, 0, "字体", &font);
    ui::field(&term_grid, 1, "字号", &size);
    ui::field(&term_grid, 2, "保留行数", &scrollback);
    ui::field(&term_grid, 3, "光标", &cursor);
    ui::field(&term_grid, 4, "动画", &blink);
    term_card.pack_start(&term_grid, false, false, 0);
    terminal_page.pack_start(&term_card, false, false, 0);

    let local_card = settings_card("本地会话", "自定义本地终端启动时的 Shell 与工作目录");
    let local_grid = grid();
    let shell = entry(&current.shell, "留空使用默认 Shell");
    let shell_args = gtk::TextView::new();
    shell_args.set_monospace(true);
    shell_args.set_size_request(-1, 68);
    shell_args
        .buffer()
        .expect("text buffer")
        .set_text(&current.shell_args.join("\n"));
    let args_wrap = gtk::ScrolledWindow::new(gtk::Adjustment::NONE, gtk::Adjustment::NONE);
    args_wrap.set_policy(gtk::PolicyType::Never, gtk::PolicyType::Automatic);
    args_wrap.set_size_request(-1, 68);
    args_wrap.add(&shell_args);
    ui::class(&args_wrap, "notes-field");
    let directory_edit = entry(&current.local_directory, "默认使用主目录");
    let auto = gtk::CheckButton::with_label("启动时打开本地终端");
    auto.set_active(current.auto_local);
    ui::field(&local_grid, 0, "默认 Shell", &shell);
    ui::field(&local_grid, 1, "参数（每行一个）", &args_wrap);
    ui::field(&local_grid, 2, "默认目录", &directory_edit);
    ui::field(&local_grid, 3, "启动", &auto);
    local_card.pack_start(&local_grid, false, false, 0);
    terminal_page.pack_start(&local_card, false, false, 0);
    add_page(&stack, "terminal", &terminal_page);

    wire_dirty_entry(&font, &mark_dirty);
    wire_dirty_spin(&size, &mark_dirty);
    wire_dirty_spin(&scrollback, &mark_dirty);
    wire_dirty_toggle(&blink, &mark_dirty);
    wire_dirty_combo(&cursor, &mark_dirty);
    wire_dirty_entry(&shell, &mark_dirty);
    wire_dirty_textview(&shell_args, &mark_dirty);
    wire_dirty_entry(&directory_edit, &mark_dirty);
    wire_dirty_toggle(&auto, &mark_dirty);

    // 3. Keyword Highlights page ----------------------------------------------
    struct RuleRow {
        keyword: gtk::Entry,
        color: gtk::ColorButton,
        row: gtk::Box,
    }

    let highlight_page = page_column();
    let highlight_card = settings_card(
        "关键字规则",
        "终端输出中出现的关键字会使用指定颜色标出。匹配不区分大小写，空关键字会被忽略。",
    );
    let rules = Rc::new(RefCell::new(Vec::<RuleRow>::new()));
    let rule_list = vbox(8);
    let add_rule = Rc::new({
        let rules = rules.clone();
        let rule_list = rule_list.clone();
        let mark_dirty = mark_dirty.clone();
        move |keyword: &str, color: &str| {
            let row = hbox(8);
            ui::class(&row, "settings-list-row");
            let input = entry(keyword, "关键字，如 ERROR 或 timeout");
            input.set_hexpand(true);
            let rgba = gdk::RGBA::parse(if color.is_empty() { "#ffb340" } else { color })
                .unwrap_or_else(|_| gdk::RGBA::parse("#ffb340").expect("default color"));
            let picker = gtk::ColorButton::with_rgba(&rgba);
            picker.set_tooltip_text(Some("高亮颜色"));
            let remove = ui::lucide_button_sized("trash-2", "移除关键字", 15);
            remove.set_can_focus(false);
            row.pack_start(&input, true, true, 0);
            row.pack_start(&picker, false, false, 0);
            row.pack_start(&remove, false, false, 0);
            rule_list.pack_start(&row, false, false, 0);
            row.show_all();
            wire_dirty_entry(&input, &mark_dirty);
            picker.connect_color_set({
                let mark_dirty = mark_dirty.clone();
                move |_| mark_dirty()
            });
            rules.borrow_mut().push(RuleRow {
                keyword: input,
                color: picker,
                row: row.clone(),
            });
            let rules = rules.clone();
            let rule_list = rule_list.clone();
            let target = row.clone();
            let mark_dirty = mark_dirty.clone();
            remove.connect_clicked(move |_| {
                let mut list = rules.borrow_mut();
                if let Some(index) = list.iter().position(|rule| rule.row == target) {
                    let removed = list.remove(index);
                    rule_list.remove(&removed.row);
                    mark_dirty();
                }
            });
        }
    });
    for rule in &current.appearance.highlight_rules {
        add_rule(&rule.keyword, &rule.color);
    }
    let add_rule_button = ui::lucide_action("添加关键字", "plus", ui::Ink::Current);
    add_rule_button.set_can_focus(false);
    add_rule_button.set_halign(gtk::Align::Start);
    ui::class(&add_rule_button, "settings-action-btn");
    add_rule_button.connect_clicked({
        let add_rule = add_rule.clone();
        let mark_dirty = mark_dirty.clone();
        move |_| {
            add_rule("", "#ffb340");
            mark_dirty();
        }
    });
    highlight_card.pack_start(&rule_list, false, false, 0);
    highlight_card.pack_start(&add_rule_button, false, false, 0);
    highlight_page.pack_start(&highlight_card, false, false, 0);
    add_page(&stack, "highlights", &highlight_page);

    // 4. Startup page ---------------------------------------------------------
    let startup_page = page_column();
    let startup_card = settings_card(
        "会话恢复",
        "开启后，重启时优先恢复上次关闭前的本地终端与书签标签页。",
    );
    let restore = gtk::CheckButton::with_label("恢复上次关闭时的标签页");
    restore.set_active(current.restore_tabs);
    startup_card.pack_start(&restore, false, false, 0);
    startup_page.pack_start(&startup_card, false, false, 0);

    let startup_list_card = settings_card("启动时打开的书签", "未开启标签页恢复时生效");
    let shortcuts = vbox(6);
    let mut picks = Vec::new();
    for bookmark in &current.bookmarks {
        if bookmark.id.is_empty() {
            continue;
        }
        let pick = gtk::CheckButton::with_label(bookmark.label());
        pick.set_active(current.startup_bookmarks.contains(&bookmark.id));
        wire_dirty_toggle(&pick, &mark_dirty);
        shortcuts.pack_start(&pick, false, false, 0);
        picks.push((bookmark.id.clone(), pick));
    }
    if picks.is_empty() {
        shortcuts.pack_start(&ui::text("暂无可选书签", "muted"), false, false, 0);
    }
    shortcuts.set_sensitive(!current.restore_tabs);
    restore.connect_toggled({
        let shortcuts = shortcuts.clone();
        let mark_dirty = mark_dirty.clone();
        move |restore| {
            shortcuts.set_sensitive(!restore.is_active());
            mark_dirty();
        }
    });
    startup_list_card.pack_start(&shortcuts, false, false, 0);
    startup_page.pack_start(&startup_list_card, false, false, 0);
    add_page(&stack, "startup", &startup_page);

    // 5. Files & Interface page -----------------------------------------------
    let files_page = page_column();
    let files_card = settings_card("文件管理与侧边栏", "配置文件列表与工作区默认展开状态");
    let files_grid = grid();
    let hidden = gtk::CheckButton::with_label("显示点文件与隐藏目录");
    hidden.set_active(current.show_hidden);
    let split = gtk::CheckButton::with_label("SSH 会话打开后显示文件面板");
    split.set_active(current.split_files);
    let sidebar = gtk::CheckButton::with_label("隐藏左侧连接栏");
    sidebar.set_active(current.sidebar_hidden);
    ui::field(&files_grid, 0, "文件列表", &hidden);
    ui::field(&files_grid, 1, "分栏", &split);
    ui::field(&files_grid, 2, "连接栏", &sidebar);
    files_card.pack_start(&files_grid, false, false, 0);
    files_page.pack_start(&files_card, false, false, 0);
    add_page(&stack, "files", &files_page);

    wire_dirty_toggle(&hidden, &mark_dirty);
    wire_dirty_toggle(&split, &mark_dirty);
    wire_dirty_toggle(&sidebar, &mark_dirty);

    // 6. Host Icons page (inline icon library!) -------------------------------
    let icons_page = page_column();
    let icons_card = settings_card(
        "主机图标库",
        "主机图标会显示在左侧连接列表中，可在新建或编辑主机时选择。",
    );
    let icon_actions = hbox(8);
    let upload_icon = ui::lucide_action("上传自定义图标…", "upload", ui::Ink::Current);
    upload_icon.set_can_focus(false);
    ui::class(&upload_icon, "settings-action-btn");
    let icon_notice = wrapping("", "tool-secondary");
    icon_actions.pack_start(&upload_icon, false, false, 0);
    icon_actions.pack_start(&icon_notice, true, true, 0);
    icons_card.pack_start(&icon_actions, false, false, 0);

    let icon_grid = gtk::Grid::new();
    icon_grid.set_column_spacing(8);
    icon_grid.set_row_spacing(8);
    icon_grid.set_column_homogeneous(true);
    let populate_icons = Rc::new({
        let icon_grid = icon_grid.clone();
        let dir = directory.to_path_buf();
        move || {
            for child in icon_grid.children() {
                icon_grid.remove(&child);
            }
            let mut tiles: Vec<gtk::Box> = Vec::new();
            for (id, label) in ui::HOST_ICONS {
                if let Some(icon) = ui::host_icon(id, 28, &dir) {
                    tiles.push(icon_preview_tile(label, icon.upcast()));
                }
            }
            for name in dialogs::custom_icons(&dir) {
                let id = format!("custom:{name}");
                if let Some(icon) = ui::host_icon(&id, 28, &dir) {
                    let label = Path::new(&name)
                        .file_stem()
                        .map(|stem| stem.to_string_lossy().into_owned())
                        .unwrap_or(name);
                    tiles.push(icon_preview_tile(&label, icon.upcast()));
                }
            }
            for (index, tile) in tiles.iter().enumerate() {
                icon_grid.attach(tile, (index % 6) as i32, (index / 6) as i32, 1, 1);
            }
            icon_grid.show_all();
        }
    });
    populate_icons();
    upload_icon.connect_clicked({
        let owner = window.downgrade();
        let dir = directory.to_path_buf();
        let populate = populate_icons.clone();
        let notice = icon_notice.downgrade();
        move |_| {
            let Some(owner) = owner.upgrade() else {
                return;
            };
            if let Some(path) = dialogs::choose_file(&owner, "选择图标文件", true) {
                if dialogs::copy_icon(&path, &dir).is_some() {
                    populate();
                    if let Some(notice) = notice.upgrade() {
                        notice.set_text("已添加到自定义图标库");
                    }
                } else if let Some(notice) = notice.upgrade() {
                    notice.set_text("无法读取该图片文件");
                }
            }
        }
    });
    icons_card.pack_start(&icon_grid, false, false, 0);
    icons_page.pack_start(&icons_card, false, false, 0);
    add_page(&stack, "icons", &icons_page);

    // 7. Proxy page -----------------------------------------------------------
    let proxy_page = page_column();
    let proxy_card = settings_card(
        "全局代理",
        "适用于新建连接和网络背景。书签中的代理地址优先；不支持代理的连接不会改为直连，也不会修改系统代理。",
    );
    let proxy_grid = grid();
    let reveal = gtk::CheckButton::with_label("显示代理地址");
    reveal.connect_toggled({
        let entry = proxy_address.downgrade();
        move |toggle| {
            if let Some(entry) = entry.upgrade() {
                entry.set_visibility(toggle.is_active());
            }
        }
    });
    let proxy_box = vbox(6);
    proxy_box.pack_start(&proxy_address, false, false, 0);
    proxy_box.pack_start(&reveal, false, false, 0);
    ui::field(&proxy_grid, 0, "连接路由", &global_proxy);
    ui::field(&proxy_grid, 1, "代理地址", &proxy_box);
    let validation = wrapping("", "danger");
    validation.set_no_show_all(true);
    proxy_grid.attach(&validation, 0, 2, 2, 1);
    proxy_card.pack_start(&proxy_grid, false, false, 0);
    proxy_page.pack_start(&proxy_card, false, false, 0);
    add_page(&stack, "proxy", &proxy_page);

    wire_dirty_toggle(&global_proxy, &mark_dirty);
    wire_dirty_entry(&proxy_address, &mark_dirty);

    // 8. External CLI page ----------------------------------------------------
    let cli_page_col = page_column();
    let cli = cli_settings::page(current.external_cli_enabled);
    ui::class(&cli.widget, "settings-card");
    cli.enabled.connect_state_set({
        let mark_dirty = mark_dirty.clone();
        move |_, _| {
            mark_dirty();
            glib::Propagation::Proceed
        }
    });
    cli_page_col.pack_start(&cli.widget, false, false, 0);
    add_page(&stack, "cli", &cli_page_col);

    // 9. Backup & Import page -------------------------------------------------
    let backup_page = page_column();
    let backup_card = settings_card(
        "数据迁移与加密备份",
        "可导入原生加密备份，或旧版 Misaki / electerm 的书签与 SQLite 配置；导出使用独立密码加密。",
    );
    let import_row = hbox(12);
    ui::class(&import_row, "settings-list-row");
    let import_copy = vbox(2);
    import_copy.pack_start(&ui::text("导入配置与书签", "field-label"), false, false, 0);
    import_copy.pack_start(
        &wrapping("按 ID 合并连接并保留原备份不变。", "tool-secondary"),
        false,
        false,
        0,
    );
    let import_btn = ui::lucide_action("导入数据…", "download", ui::Ink::Current);
    import_btn.set_can_focus(false);
    import_btn.set_valign(gtk::Align::Center);
    ui::class(&import_btn, "settings-action-btn");
    import_btn.connect_clicked({
        let on_import = callbacks.on_import.clone();
        move |_| on_import()
    });
    import_row.pack_start(&import_copy, true, true, 0);
    import_row.pack_start(&import_btn, false, false, 0);
    backup_card.pack_start(&import_row, false, false, 0);

    let export_row = hbox(12);
    ui::class(&export_row, "settings-list-row");
    let export_copy = vbox(2);
    export_copy.pack_start(&ui::text("导出加密备份", "field-label"), false, false, 0);
    export_copy.pack_start(
        &wrapping(
            "使用至少 10 位密码加密保存全部书签与设置。",
            "tool-secondary",
        ),
        false,
        false,
        0,
    );
    let export_btn = ui::lucide_action("导出备份…", "upload", ui::Ink::Current);
    export_btn.set_can_focus(false);
    export_btn.set_valign(gtk::Align::Center);
    ui::class(&export_btn, "settings-action-btn");
    export_btn.connect_clicked({
        let on_export = callbacks.on_export.clone();
        move |_| on_export()
    });
    export_row.pack_start(&export_copy, true, true, 0);
    export_row.pack_start(&export_btn, false, false, 0);
    backup_card.pack_start(&export_row, false, false, 0);
    backup_page.pack_start(&backup_card, false, false, 0);
    add_page(&stack, "backup", &backup_page);

    // 10. About page ----------------------------------------------------------
    let about_page = page_column();
    let about_card = settings_card("关于 Miter", "原生跨平台 SSH / SFTP 客户端");
    let brand_row = hbox(14);
    brand_row.set_valign(gtk::Align::Center);
    brand_row.pack_start(&ui::mark(44), false, false, 0);
    let brand_copy = vbox(3);
    brand_copy.pack_start(&ui::text("Miter", "heading"), false, false, 0);
    brand_copy.pack_start(
        &ui::text(
            concat!("版本 v", env!("CARGO_PKG_VERSION")),
            "tool-secondary",
        ),
        false,
        false,
        0,
    );
    brand_row.pack_start(&brand_copy, true, true, 0);
    about_card.pack_start(&brand_row, false, false, 0);

    let dir_display = display_local_path(directory);
    let path_row = hbox(10);
    ui::class(&path_row, "settings-list-row");
    let path_copy = vbox(2);
    path_copy.pack_start(&ui::text("本地配置目录", "field-label"), false, false, 0);
    let path_label = ui::text(&dir_display, "tool-mono");
    path_label.set_selectable(true);
    path_label.set_line_wrap(true);
    path_label.set_line_wrap_mode(pango::WrapMode::WordChar);
    path_copy.pack_start(&path_label, false, false, 0);
    let copy_path_btn = ui::lucide_action("复制路径", "copy", ui::Ink::Current);
    copy_path_btn.set_can_focus(false);
    copy_path_btn.set_valign(gtk::Align::Center);
    ui::class(&copy_path_btn, "settings-action-btn");
    copy_path_btn.connect_clicked({
        let text = dir_display.clone();
        move |btn| {
            let clipboard = gtk::Clipboard::get(&gdk::SELECTION_CLIPBOARD);
            clipboard.set_text(&text);
            clipboard.store();
            btn.set_tooltip_text(Some("已复制配置目录路径"));
        }
    });
    path_row.pack_start(&path_copy, true, true, 0);
    path_row.pack_start(&copy_path_btn, false, false, 0);
    about_card.pack_start(&path_row, false, false, 0);
    about_page.pack_start(&about_card, false, false, 0);
    add_page(&stack, "about", &about_page);

    // Wire left navigation items ----------------------------------------------
    let nav_buttons: Rc<RefCell<Vec<(&'static str, gtk::Button)>>> =
        Rc::new(RefCell::new(Vec::new()));
    let switch_section: Rc<dyn Fn(&str)> = Rc::new({
        let stack = stack.clone();
        let page_title = page_title.clone();
        let page_subtitle = page_subtitle.clone();
        let nav_buttons = nav_buttons.clone();
        let active_section = active_section.clone();
        move |id: &str| {
            stack.set_visible_child_name(id);
            active_section.replace(id.to_string());
            if let Some(meta) = SECTIONS.iter().find(|s| s.id == id) {
                page_title.set_text(meta.label);
                page_subtitle.set_text(meta.subtitle);
            }
            for (item_id, button) in nav_buttons.borrow().iter() {
                if *item_id == id {
                    ui::class(button, "active");
                } else {
                    button.style_context().remove_class("active");
                }
            }
        }
    });

    let mut last_group = "";
    for meta in SECTIONS {
        if meta.group != last_group {
            let heading = ui::text(meta.group, "settings-nav-group");
            if !last_group.is_empty() {
                heading.set_margin_top(12);
            }
            nav_list.pack_start(&heading, false, false, 0);
            last_group = meta.group;
        }
        let button = gtk::Button::new();
        button.set_can_focus(false);
        button.set_focus_on_click(false);
        ui::class(&button, "settings-nav-item");
        let row = hbox(10);
        row.pack_start(
            &ui::lucide(meta.icon, 15, ui::Ink::Current),
            false,
            false,
            0,
        );
        row.pack_start(&ui::text(meta.label, "settings-nav-label"), false, false, 0);
        button.add(&row);
        if let Some(accessible) = button.accessible() {
            accessible.set_name(meta.label);
        }
        let switch = switch_section.clone();
        let id = meta.id;
        button.connect_clicked(move |_| switch(id));
        nav_list.pack_start(&button, false, false, 0);
        nav_buttons.borrow_mut().push((meta.id, button));
    }

    // Collect & Save logic ----------------------------------------------------
    let base_data = Rc::new(RefCell::new(current.clone()));
    let save_changes: Rc<dyn Fn() -> bool> = Rc::new({
        let base_data = base_data.clone();
        let light_choice = light_choice.clone();
        let background = background.clone();
        let opacity = opacity.clone();
        let font = font.clone();
        let size = size.clone();
        let scrollback = scrollback.clone();
        let blink = blink.clone();
        let cursor = cursor.clone();
        let shell = shell.clone();
        let shell_args = shell_args.clone();
        let directory_edit = directory_edit.clone();
        let hidden = hidden.clone();
        let split = split.clone();
        let restore = restore.clone();
        let auto = auto.clone();
        let sidebar = sidebar.clone();
        let global_proxy = global_proxy.clone();
        let proxy_address = proxy_address.clone();
        let cli_enabled = cli.enabled.clone();
        let validation = validation.clone();
        let switch_section = switch_section.clone();
        let rules = rules.clone();
        let on_apply = callbacks.on_apply.clone();
        let dirty = dirty.clone();
        let status_pill = status_pill.clone();
        let reset_button = reset_button.clone();
        move || {
            let previous = base_data.borrow().clone();
            let address = trimmed(&proxy_address);
            let check = if global_proxy.is_active() && address.is_empty() {
                Err(anyhow::anyhow!("启用全局代理前，请填写代理地址。"))
            } else if global_proxy.is_active() || address != previous.proxy {
                proxy::validate(&address)
            } else {
                Ok(())
            };
            if let Err(error) = check {
                validation.set_text(&error.to_string());
                validation.show();
                switch_section("proxy");
                proxy_address.grab_focus();
                return false;
            }
            validation.hide();

            let mut data = previous;
            data.appearance.light = light_choice.get();
            data.appearance.wallpaper = trimmed(&background);
            data.appearance.wallpaper_opacity = opacity.value().round() as u8;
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
                .map(|(id, _)| id.clone())
                .take(32)
                .collect();
            data.sidebar_hidden = sidebar.is_active();
            data.enable_global_proxy = global_proxy.is_active();
            data.proxy = address;
            data.external_cli_enabled = cli_enabled.is_active();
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

            if !on_apply(data.clone()) {
                return false;
            }
            base_data.replace(data);
            dirty.set(false);
            status_pill.style_context().remove_class("dirty");
            status_pill.set_text("已保存");
            status_pill.show();
            reset_button.hide();
            true
        }
    });

    save_button.connect_clicked({
        let save = save_changes.clone();
        move |_| {
            save();
        }
    });

    reset_button.connect_clicked({
        let on_reset = callbacks.on_reset.clone();
        let active_section = active_section.clone();
        move |_| {
            let current_tab = active_section.borrow().clone();
            on_reset(&current_tab);
        }
    });

    let back: Rc<dyn Fn()> = Rc::new({
        let dirty = dirty.clone();
        let save = save_changes.clone();
        let on_close = callbacks.on_close.clone();
        move || {
            if !dirty.get() || save() {
                on_close();
            }
        }
    });
    back_button.connect_clicked({
        let back = back.clone();
        move |_| back()
    });

    root.show_all();
    let initial = active_section.borrow().clone();
    switch_section(&initial);
    refresh_preview();
    initializing.set(false);

    BuiltSettings { widget: root, back }
}

fn add_page(stack: &gtk::Stack, id: &str, content: &gtk::Box) {
    let scroller = ui::scrolled();
    ui::class(&scroller, "settings-scroll");
    scroller.add(content);
    stack.add_named(&scroller, id);
}

fn page_column() -> gtk::Box {
    let col = vbox(14);
    ui::class(&col, "settings-column");
    col.set_halign(gtk::Align::Fill);
    col.set_hexpand(true);
    col
}

fn settings_card(title: &str, description: &str) -> gtk::Box {
    let card = vbox(12);
    ui::class(&card, "settings-card");
    let head = vbox(2);
    head.pack_start(&ui::text(title, "settings-card-title"), false, false, 0);
    if !description.is_empty() {
        head.pack_start(
            &wrapping(description, "dialog-description"),
            false,
            false,
            0,
        );
    }
    card.pack_start(&head, false, false, 0);
    card
}

fn icon_preview_tile(name: &str, image: gtk::Widget) -> gtk::Box {
    let tile = vbox(5);
    ui::class(&tile, "host-icon-choice");
    tile.set_halign(gtk::Align::Fill);
    image.set_halign(gtk::Align::Center);
    let label = ui::text(name, "host-icon-label");
    label.set_halign(gtk::Align::Center);
    label.set_ellipsize(pango::EllipsizeMode::End);
    label.set_max_width_chars(10);
    tile.pack_start(&image, false, false, 0);
    tile.pack_start(&label, false, false, 0);
    tile
}

fn window_controls(window: &gtk::ApplicationWindow) -> gtk::Box {
    let controls = hbox(2);
    ui::class(&controls, "window-controls");
    let minimize = shell_btn("minus", "最小化");
    let maximize = shell_btn("copy", "最大化");
    let close = shell_btn("x", "关闭窗口");
    for button in [&minimize, &maximize, &close] {
        ui::class(button, "window-control");
        controls.pack_start(button, false, false, 0);
    }
    ui::class(&close, "close");
    controls.set_valign(gtk::Align::Center);
    controls.set_margin_end(2);
    {
        let window = window.clone();
        minimize.connect_clicked(move |_| window.iconify());
    }
    {
        let window = window.clone();
        let button = maximize.clone();
        maximize.connect_clicked(move |_| {
            if window.is_maximized() {
                window.unmaximize();
                button.set_tooltip_text(Some("最大化"));
            } else {
                window.maximize();
                button.set_tooltip_text(Some("还原"));
            }
        });
    }
    {
        let window = window.clone();
        close.connect_clicked(move |_| window.close());
    }
    controls
}

fn shell_btn(icon: &str, label: &str) -> gtk::Button {
    let button = ui::lucide_button_sized(icon, label, 16);
    ui::class(&button, "shell-icon");
    button.set_valign(gtk::Align::Center);
    button.set_focus_on_click(false);
    button.set_can_focus(false);
    button
}

fn drag_area(window: &gtk::ApplicationWindow, child: &gtk::Box) -> gtk::EventBox {
    let area = gtk::EventBox::new();
    area.set_visible_window(false);
    area.add(child);
    ui::attach_window_drag(window.upcast_ref(), &area, true);
    area
}

fn display_local_path(path: &Path) -> String {
    let raw = path.to_string_lossy();
    #[cfg(windows)]
    {
        if let Some(unc) = raw.strip_prefix(r"\\?\UNC\") {
            return format!(r"\\{unc}");
        }
        if let Some(stripped) = raw.strip_prefix(r"\\?\") {
            return stripped.to_owned();
        }
    }
    raw.into_owned()
}

fn hbox(spacing: i32) -> gtk::Box {
    gtk::Box::new(gtk::Orientation::Horizontal, spacing)
}

fn vbox(spacing: i32) -> gtk::Box {
    gtk::Box::new(gtk::Orientation::Vertical, spacing)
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
    input
}

fn secret(text: &str, placeholder: &str) -> gtk::Entry {
    let input = entry(text, placeholder);
    input.set_visibility(false);
    input.set_input_purpose(gtk::InputPurpose::Password);
    input
}

fn spin(min: f64, max: f64, value: f64) -> gtk::SpinButton {
    let input = gtk::SpinButton::with_range(min, max, 1.);
    input.set_value(value);
    input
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

fn wrapping(text: &str, style: &str) -> gtk::Label {
    let label = ui::text(text, style);
    label.set_line_wrap(true);
    label.set_line_wrap_mode(pango::WrapMode::WordChar);
    label.set_max_width_chars(72);
    label
}

fn trimmed(input: &gtk::Entry) -> String {
    input.text().trim().to_owned()
}

fn active(combo: &gtk::ComboBoxText) -> String {
    combo.active_id().unwrap_or_default().into()
}

fn textview(view: &gtk::TextView) -> String {
    let buf = view.buffer().expect("text buffer");
    buf.text(&buf.start_iter(), &buf.end_iter(), true)
        .unwrap_or_default()
        .into()
}

fn rgba_hex(color: gdk::RGBA) -> String {
    format!(
        "#{:02x}{:02x}{:02x}",
        (color.red() * 255.0).round() as u8,
        (color.green() * 255.0).round() as u8,
        (color.blue() * 255.0).round() as u8
    )
}

fn wire_dirty_entry(entry: &gtk::Entry, mark: &Rc<dyn Fn()>) {
    let mark = mark.clone();
    entry.connect_changed(move |_| mark());
}

fn wire_dirty_spin(spin: &gtk::SpinButton, mark: &Rc<dyn Fn()>) {
    let mark = mark.clone();
    spin.connect_value_changed(move |_| mark());
}

fn wire_dirty_toggle(toggle: &impl IsA<gtk::ToggleButton>, mark: &Rc<dyn Fn()>) {
    let mark = mark.clone();
    toggle.connect_toggled(move |_| mark());
}

fn wire_dirty_combo(combo: &gtk::ComboBoxText, mark: &Rc<dyn Fn()>) {
    let mark = mark.clone();
    combo.connect_changed(move |_| mark());
}

fn wire_dirty_textview(view: &gtk::TextView, mark: &Rc<dyn Fn()>) {
    if let Some(buf) = view.buffer() {
        let mark = mark.clone();
        buf.connect_changed(move |_| mark());
    }
}
