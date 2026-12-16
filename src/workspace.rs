use crate::{
    dialogs::{self, CommandAction, ConnectionAction},
    file_backend,
    files::Files,
    model::{Bookmark, WorkspaceData, home_dir},
    monitors::{Monitor, Tool},
    profile::Profile,
    protocol::{self, Launch},
    settings_view,
    terminal::Terminal,
    transport::{self, Endpoint},
    ui,
    wallpaper::Wallpaper,
};
use anyhow::Result;
use gtk::{gdk, gio, glib, prelude::*};
use std::{
    cell::{Cell, RefCell},
    collections::{BTreeMap, HashMap, HashSet},
    path::PathBuf,
    rc::Rc,
    time::{Duration, Instant},
};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Dock {
    Files,
    Commands,
    Monitor(Tool),
}

impl Dock {
    fn label(self) -> &'static str {
        match self {
            Self::Files => "文件管理",
            Self::Commands => "命令片段",
            Self::Monitor(tool) => tool.label(),
        }
    }
    fn icon(self) -> &'static str {
        match self {
            Self::Files => "folder",
            Self::Commands => "code",
            Self::Monitor(tool) => tool.icon(),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Launching,
    Ready,
    Ended,
    Failed,
}
impl Phase {
    fn label(self) -> &'static str {
        match self {
            Self::Launching => "正在连接",
            Self::Ready => "已连接",
            Self::Ended => "已结束",
            Self::Failed => "连接失败",
        }
    }
}

const LATENCY_INTERVAL: Duration = Duration::from_secs(5);

struct Session {
    key: u64,
    bookmark: Bookmark,
    endpoint: Endpoint,
    local: PathBuf,
    terminal: Option<Terminal>,
    page: gtk::Box,
    tab: gtk::Box,
    phase: Cell<Phase>,
    badge: gtk::Label,
    latency: gtk::Label,
    latency_pending: Cell<bool>,
    latency_at: Cell<Option<Instant>>,
    search: gtk::Box,
    search_entry: gtk::SearchEntry,
    paned_files: RefCell<Option<Files>>,
    monitors: RefCell<HashMap<Tool, Monitor>>,
}

impl Session {
    fn name(&self) -> String {
        format!("session-{}", self.key)
    }
    /// SFTP-only sessions have a terminal process but no remote shell to follow.
    fn sftp_only(&self) -> bool {
        self.bookmark.protocol() == "sftp" || self.bookmark.enable_ssh == Some(false)
    }
    fn latency_measured(&self) -> bool {
        matches!(self.endpoint, Endpoint::Ssh(_))
    }
    fn latency_kind(&self) -> &'static str {
        if self.sftp_only() { "SFTP" } else { "SSH" }
    }
    fn latency_due(&self, now: Instant) -> bool {
        self.latency_measured()
            && self.phase.get() == Phase::Ready
            && !self.latency_pending.get()
            && self
                .latency_at
                .get()
                .is_none_or(|at| now.saturating_duration_since(at) >= LATENCY_INTERVAL)
    }
    fn set_phase(&self, phase: Phase) {
        self.phase.set(phase);
        self.badge.set_text(phase.label());
        if matches!(phase, Phase::Failed | Phase::Ended) {
            ui::class(&self.badge, "muted");
            if let Some(terminal) = &self.terminal {
                terminal.set_input(false);
            }
            if self.latency_measured() {
                self.latency.set_text(&format!("{} —", self.latency_kind()));
                self.latency
                    .set_tooltip_text(Some("会话已结束，延迟不再测量"));
            }
        }
    }
    fn window(&self) -> Option<gtk::Window> {
        self.page
            .toplevel()
            .and_then(|widget| widget.downcast::<gtk::Window>().ok())
    }
    fn focus(self: &Rc<Self>) {
        self.focus_now();
        self.focus_later();
    }
    fn focus_now(&self) {
        if self.search.is_visible() {
            self.search_entry.grab_focus();
        } else if let Some(terminal) = &self.terminal {
            terminal.focus();
        }
    }
    fn focus_later(self: &Rc<Self>) {
        let weak = Rc::downgrade(self);
        glib::idle_add_local_once(move || {
            if let Some(session) = weak.upgrade() {
                session.focus_if_safe();
            }
        });
    }
    /// Restore terminal input without overriding a field, list or modal the user opened.
    fn focus_if_safe(&self) {
        let Some(window) = self.window() else {
            return;
        };
        if !self.page.is_mapped() || !window.is_active() {
            return;
        }
        if window
            .focused_widget()
            .is_some_and(|focus| focus.is_mapped() && focus.is_sensitive())
        {
            return;
        }
        self.focus_now();
    }
    fn search(&self) {
        if self.terminal.is_some() {
            self.search.show();
            self.search_entry.grab_focus();
        }
    }

    fn close_search(&self) {
        let return_focus = self
            .window()
            .and_then(|window| window.focused_widget())
            .is_none_or(|focus| focus.is_ancestor(&self.search));
        self.search.hide();
        self.search_entry.set_text("");
        if let Some(terminal) = &self.terminal {
            terminal.set_search("");
        }
        if return_focus {
            self.focus_now();
        }
    }
}

pub struct Workspace {
    window: gtk::ApplicationWindow,
    profile: Profile,
    data: RefCell<WorkspaceData>,
    theme: gtk::CssProvider,
    wallpaper: Wallpaper,
    root_stack: gtk::Stack,
    settings_host: gtk::Box,
    window_rule: gtk::Separator,
    settings_back: RefCell<Option<Rc<dyn Fn()>>>,
    settings_section: RefCell<String>,
    sidebar: gtk::Box,
    tab_scroller: gtk::ScrolledWindow,
    strip_toggle: gtk::Button,
    search: gtk::SearchEntry,
    connections: gtk::ListBox,
    collapsed: RefCell<HashSet<String>>,
    row_ids: RefCell<Vec<String>>,
    panes: gtk::Paned,
    stack: gtk::Stack,
    tab_row: gtk::Box,
    tab_drag: gtk::GestureDrag,
    sessions: RefCell<Vec<Rc<Session>>>,
    active: Cell<Option<u64>>,
    next_key: Cell<u64>,
    dock: gtk::Box,
    dock_body: gtk::Viewport,
    rail_widget: gtk::Box,
    rail: Vec<(Dock, gtk::Button)>,
    add_tab: gtk::Button,
    selected_tool: Cell<Option<Dock>>,
    base_files: RefCell<Option<Files>>,
    command_pane: RefCell<Option<gtk::Box>>,
    dock_width: Cell<i32>,
}

impl Workspace {
    pub fn new(app: &gtk::Application) -> Result<Rc<Self>> {
        let profile = Profile::open()?;
        let data = profile.load()?;
        let theme = ui::install_theme(data.appearance.light);
        let window = gtk::ApplicationWindow::new(app);
        window.set_title("Miter");
        window.set_decorated(false);
        window.set_default_size(1280, 800);
        window.set_size_request(720, 500);
        window.set_position(gtk::WindowPosition::Center);
        ui::class(&window, "misaki");
        #[cfg(windows)]
        crate::windows_frame::install(window.upcast_ref());
        window.set_icon(ui::mark(64).pixbuf().as_ref());

        let body = gtk::Paned::new(gtk::Orientation::Horizontal);
        body.set_hexpand(true);
        body.set_vexpand(true);
        ui::class(&body, "sidebar-split");

        let sidebar = vbox(0);
        sidebar.set_width_request(176);
        sidebar.set_vexpand(true);
        ui::class(&sidebar, "sidebar");
        body.pack1(&sidebar, false, false);
        body.set_position(236);

        let side_strip = hbox(0);
        ui::class(&side_strip, "window-strip");
        let side_toggle = shell_button("panel-left", "显示或隐藏连接栏");
        let import = shell_button("cloud-upload", "导入旧版数据");
        side_strip.pack_start(&side_toggle, false, false, 0);
        side_strip.pack_end(&import, false, false, 0);
        let side_drag = window_drag_area(&window, &side_strip);
        sidebar.pack_start(&side_drag, false, false, 0);

        let actions = hbox(4);
        ui::class(&actions, "sidebar-actions");
        ui::bounds(&actions, 4, 8, 4);
        let local_btn = ui::lucide_action("本地", "square-terminal", ui::Ink::Current);
        local_btn.set_can_focus(false);
        local_btn.set_tooltip_text(Some("新建本地终端 · Ctrl+Shift+T"));
        ui::class(&local_btn, "sidebar-local");
        let new_host = shell_button("plus", "新建主机");
        let new_group = shell_button("folder-plus", "新建分组");
        actions.pack_start(&local_btn, false, false, 0);
        actions.pack_end(&new_group, false, false, 0);
        actions.pack_end(&new_host, false, false, 0);
        sidebar.pack_start(&actions, false, false, 0);

        let search = gtk::SearchEntry::new();
        search.set_width_chars(10);
        search.set_placeholder_text(Some("搜索主机或分组"));
        ui::bounds(&search, 0, 8, 8);
        sidebar.pack_start(&search, false, false, 0);
        let connections = gtk::ListBox::new();
        connections.set_activate_on_single_click(false);
        connections.set_selection_mode(gtk::SelectionMode::Single);
        let conn_scroll = ui::scrolled();
        ui::bounds(&conn_scroll, 0, 8, 4);
        conn_scroll.add(&connections);
        sidebar.pack_start(&conn_scroll, true, true, 0);
        let settings_button = ui::lucide_action("设置", "settings", ui::Ink::Current);
        settings_button.set_can_focus(false);
        ui::class(&settings_button, "sidebar-footer");
        ui::bounds(&settings_button, 4, 8, 8);
        let footer_rule = gtk::Separator::new(gtk::Orientation::Horizontal);
        ui::class(&footer_rule, "sidebar-rule");
        sidebar.pack_end(&settings_button, false, false, 0);
        sidebar.pack_end(&footer_rule, false, false, 0);

        let main = vbox(0);
        main.set_hexpand(true);
        main.set_vexpand(true);
        body.pack2(&main, true, false);
        let panes = gtk::Paned::new(gtk::Orientation::Horizontal);
        ui::class(&panes, "workspace-panes");
        panes.set_hexpand(true);
        panes.set_vexpand(true);
        let work = vbox(0);
        work.set_width_request(305);
        work.set_hexpand(true);
        ui::class(&work, "work-card");
        panes.pack1(&work, true, false);
        let strip = hbox(6);
        ui::class(&strip, "window-strip");
        let strip_toggle = shell_button("panel-left", "显示或隐藏连接栏");
        strip.pack_start(&strip_toggle, false, false, 0);
        let tab_scroller =
            gtk::ScrolledWindow::new(None::<&gtk::Adjustment>, None::<&gtk::Adjustment>);
        tab_scroller.set_policy(gtk::PolicyType::Automatic, gtk::PolicyType::Never);
        tab_scroller.set_overlay_scrolling(true);
        let tab_row = hbox(4);
        tab_scroller.add(&tab_row);
        // ScrolledWindow's internal viewport intercepts button presses; attach drag directly.
        ui::attach_window_drag(window.upcast_ref(), &tab_scroller, true);
        if let Some(viewport) = tab_scroller.child() {
            ui::attach_window_drag(window.upcast_ref(), &viewport, true);
        }
        strip.pack_start(&tab_scroller, true, true, 0);
        let controls = hbox(2);
        ui::class(&controls, "window-controls");
        let minimize = shell_button("minus", "最小化");
        let maximize = shell_button("copy", "最大化");
        let close = shell_button("x", "关闭窗口");
        for button in [&minimize, &maximize, &close] {
            ui::class(button, "window-control");
            controls.pack_start(button, false, false, 0);
        }
        ui::class(&close, "close");
        controls.set_valign(gtk::Align::Center);
        controls.set_margin_end(2);
        strip.pack_end(&controls, false, false, 0);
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

        let add_tab = shell_button("plus", "新建本地终端 · Ctrl+Shift+T");
        strip.pack_end(&add_tab, false, false, 0);

        let work_drag = window_drag_area(&window, &strip);
        let strips = gtk::SizeGroup::new(gtk::SizeGroupMode::Vertical);
        strips.add_widget(&side_drag);
        strips.add_widget(&work_drag);
        main.pack_start(&work_drag, false, false, 0);
        let content = hbox(0);
        content.set_hexpand(true);
        content.set_vexpand(true);
        main.pack_start(&content, true, true, 0);
        content.pack_start(&panes, true, true, 0);
        let stack = gtk::Stack::new();
        stack.set_hhomogeneous(false);
        stack.set_vhomogeneous(false);
        stack.set_hexpand(true);
        stack.set_vexpand(true);
        let (welcome, open_local) = welcome_view();
        stack.add_named(&welcome, "welcome");
        work.pack_start(&stack, true, true, 0);
        let dock = vbox(0);
        dock.set_width_request(260);
        dock.set_vexpand(true);
        ui::class(&dock, "dock-card");
        panes.pack2(&dock, false, false);
        // One scroller for every tool. It reports no child natural width, so a panel's
        // content minimum can never move the paned split or overwrite the saved width.
        let dock_scroll =
            gtk::ScrolledWindow::new(None::<&gtk::Adjustment>, None::<&gtk::Adjustment>);
        dock_scroll.set_policy(gtk::PolicyType::Automatic, gtk::PolicyType::Automatic);
        dock_scroll.set_overlay_scrolling(true);
        dock_scroll.set_propagate_natural_width(false);
        dock_scroll.set_min_content_width(0);
        dock_scroll.set_hexpand(true);
        dock_scroll.set_vexpand(true);
        ui::class(&dock_scroll, "dock-scroll");
        let dock_body = gtk::Viewport::new(gtk::Adjustment::NONE, gtk::Adjustment::NONE);
        dock_body.set_shadow_type(gtk::ShadowType::None);
        dock_body.set_hexpand(true);
        dock_body.set_vexpand(true);
        dock_scroll.add(&dock_body);
        dock.pack_start(&dock_scroll, true, true, 0);
        let rail_widget = vbox(6);
        ui::class(&rail_widget, "rail");
        rail_widget.set_width_request(42);
        rail_widget.set_vexpand(true);
        let rail_button = |icon: &str, label: &str| {
            let button = ui::lucide_button_sized(icon, label, 18);
            ui::class(&button, "rail-button");
            button.set_can_focus(false);
            button
        };
        let mut rail = Vec::new();
        let mut add_tool = |kind: Dock| {
            let button = rail_button(kind.icon(), kind.label());
            rail_widget.pack_start(&button, false, false, 0);
            rail.push((kind, button));
        };
        add_tool(Dock::Commands);
        add_tool(Dock::Monitor(Tool::History));
        add_tool(Dock::Files);
        let manage_commands = rail_button("sparkles", "管理命令片段");
        rail_widget.add(&manage_commands);
        let switch_session = rail_button("layers", "切换到下一个会话");
        switch_session.set_action_name(Some("win.next-tab"));
        rail_widget.add(&switch_session);
        add_tool(Dock::Monitor(Tool::Docker));
        let find = rail_button("scan", "查找终端内容");
        find.set_action_name(Some("win.find"));
        rail_widget.add(&find);
        add_tool(Dock::Monitor(Tool::Processes));
        add_tool(Dock::Monitor(Tool::Network));
        add_tool(Dock::Monitor(Tool::Metrics));
        let appearance = rail_button("palette", "外观设置");
        rail_widget.pack_end(&appearance, false, false, 0);
        content.pack_end(&rail_widget, false, false, 0);

        window.connect_button_press_event(|window, event| {
            if ui::resize_from_edge(window.upcast_ref(), event) {
                glib::Propagation::Stop
            } else {
                glib::Propagation::Proceed
            }
        });
        let root_stack = gtk::Stack::new();
        root_stack.set_transition_type(gtk::StackTransitionType::None);
        root_stack.set_hhomogeneous(false);
        root_stack.set_vhomogeneous(false);
        root_stack.set_hexpand(true);
        root_stack.set_vexpand(true);
        root_stack.add_named(&body, "workspace");
        let settings_host = vbox(0);
        settings_host.set_hexpand(true);
        settings_host.set_vexpand(true);
        root_stack.add_named(&settings_host, "settings");
        root_stack.set_visible_child_name("workspace");

        let wallpaper = Wallpaper::new(&root_stack);
        // Draw a single rule over both strips and the draggable pane handle.
        let window_rule = gtk::Separator::new(gtk::Orientation::Horizontal);
        ui::class(&window_rule, "window-rule");
        wallpaper.widget().add_overlay(&window_rule);
        wallpaper
            .widget()
            .set_overlay_pass_through(&window_rule, true);
        let rule = window_rule.downgrade();
        let strip = work_drag.downgrade();
        wallpaper
            .widget()
            .connect_get_child_position(move |surface, child| {
                if child != rule.upgrade()?.upcast_ref::<gtk::Widget>() {
                    return None;
                }
                Some(gdk::Rectangle::new(
                    0,
                    strip.upgrade()?.allocated_height() - 1,
                    surface.allocated_width(),
                    1,
                ))
            });
        window.add(wallpaper.widget());
        let workspace = Rc::new(Self {
            window,
            profile,
            theme,
            wallpaper,
            root_stack,
            settings_host,
            window_rule,
            settings_back: RefCell::new(None),
            settings_section: RefCell::new("appearance".into()),
            sidebar,
            tab_drag: gtk::GestureDrag::new(&tab_scroller),
            tab_scroller,
            strip_toggle: strip_toggle.clone(),
            search,
            connections,
            collapsed: RefCell::new(HashSet::new()),
            panes,
            stack,
            tab_row,
            dock,
            dock_body,
            rail_widget: rail_widget.clone(),
            rail,
            add_tab: add_tab.clone(),
            data: RefCell::new(data),
            row_ids: RefCell::new(Vec::new()),
            sessions: RefCell::new(Vec::new()),
            active: Cell::new(None),
            next_key: Cell::new(1),
            selected_tool: Cell::new(None),
            base_files: RefCell::new(None),
            command_pane: RefCell::new(None),
            dock_width: Cell::new(390),
        });

        let weak = Rc::downgrade(&workspace);
        workspace.window.connect_set_focus(move |_, focus| {
            // Recover when an action hides the focused widget. Compound GTK
            // controls can also take focus on click; keyboard focus is intentional.
            let focus = match focus {
                None => None,
                Some(widget)
                    if (widget.is::<gtk::Button>()
                        || widget.is::<gtk::Notebook>()
                        || widget.is::<gtk::ComboBox>())
                        && gtk::current_event().is_some_and(|event| {
                            matches!(
                                event.event_type(),
                                gdk::EventType::ButtonPress
                                    | gdk::EventType::ButtonRelease
                                    | gdk::EventType::TouchBegin
                                    | gdk::EventType::TouchEnd
                            )
                        }) =>
                {
                    Some(widget.downgrade())
                }
                Some(_) => return,
            };
            let weak = weak.clone();
            glib::idle_add_local_once(move || {
                let Some(w) = weak.upgrade() else {
                    return;
                };
                if w.window.is_active()
                    && gtk::grab_get_current().is_none()
                    && w.window.focused_widget().is_none_or(|widget| {
                        focus.and_then(|original| original.upgrade()).as_ref() == Some(&widget)
                    })
                    && let Some(session) = w.current()
                    && session.page.is_mapped()
                {
                    session.focus_now();
                }
            });
        });

        {
            let weak = Rc::downgrade(&workspace);
            glib::timeout_add_local(Duration::from_millis(900), move || {
                let Some(w) = weak.upgrade() else {
                    return glib::ControlFlow::Break;
                };
                if w.selected_tool.get() == Some(Dock::Files)
                    && let Some(session) = w.current()
                    && session.phase.get() == Phase::Ready
                    && let Some(terminal) = session.terminal.as_ref()
                    && let Some(files) = session.paned_files.borrow().as_ref()
                    && files.follow_remote_enabled()
                {
                    files.follow_remote(terminal.remote_directory(), &session.endpoint);
                }
                glib::ControlFlow::Continue
            });
        }
        {
            let weak = Rc::downgrade(&workspace);
            glib::timeout_add_local(Duration::from_secs(1), move || {
                let Some(w) = weak.upgrade() else {
                    return glib::ControlFlow::Break;
                };
                if let Some(session) = w.current()
                    && session.latency_due(Instant::now())
                {
                    w.sample_latency(&session);
                }
                glib::ControlFlow::Continue
            });
        }
        let weak = Rc::downgrade(&workspace);
        conn_scroll.connect_button_press_event(move |scroll, event| {
            if event.button() == 3
                && let Some(w) = weak.upgrade()
                && let Some((_, top)) = w.connections.translate_coordinates(scroll, 0, 0)
                && let Some(row) = w.connections.row_at_y(event.position().1 as i32 - top)
            {
                w.connection_menu(&row);
                return glib::Propagation::Stop;
            }
            glib::Propagation::Proceed
        });

        for button in [open_local, add_tab, local_btn] {
            workspace.clicked(&button, |w| w.open_local());
        }
        workspace.clicked(&settings_button, |w| w.open_settings(None));
        workspace.clicked(&appearance, |w| w.open_settings(Some("appearance")));
        workspace.clicked(&manage_commands, |w| w.commands());
        workspace.clicked(&new_group, |w| w.new_group());
        workspace.clicked(&new_host, |w| w.edit_connection(None));
        workspace.clicked(&side_toggle, |w| w.toggle_sidebar());
        workspace.clicked(&strip_toggle, |w| w.toggle_sidebar());
        workspace.clicked(&import, |w| w.import());
        workspace.bind_action(app, "close-dock", &[], |w| w.set_dock(None));
        for (kind, button) in &workspace.rail {
            let kind = *kind;
            workspace.clicked(button, move |w| {
                w.set_dock((w.selected_tool.get() != Some(kind)).then_some(kind));
            });
        }
        let weak = Rc::downgrade(&workspace);
        workspace.search.connect_search_changed(move |_| {
            if let Some(w) = weak.upgrade() {
                w.rebuild_connections();
            }
        });
        let weak = Rc::downgrade(&workspace);
        workspace.connections.connect_row_activated(move |_, row| {
            if let Some(w) = weak.upgrade()
                && let Some(bookmark) = w.bookmark_at(row)
            {
                let weak = Rc::downgrade(&w);
                glib::idle_add_local_once(move || {
                    if let Some(w) = weak.upgrade() {
                        w.open(bookmark);
                    }
                });
            }
        });
        let weak = Rc::downgrade(&workspace);
        workspace.panes.connect_position_notify(move |paned| {
            let Some(w) = weak.upgrade().filter(|w| w.dock.is_mapped()) else {
                return;
            };
            // Layout changes also notify. Only a handle drag or key changes
            // the preferred width, not a clamp caused by the window size.
            let Some(event) = gtk::current_event() else {
                return;
            };
            let dragging = event.event_type() == gdk::EventType::MotionNotify
                && paned
                    .handle_window()
                    .is_some_and(|handle| event.window() == Some(handle));
            let moving_with_key =
                event.event_type() == gdk::EventType::KeyPress && paned.has_focus();
            if dragging || moving_with_key {
                w.dock_width.set(paned.allocated_width() - paned.position());
            }
        });
        workspace.bind_action(app, "new-connection", &["<Primary>k"], |w| {
            w.edit_connection(None)
        });
        workspace.bind_action(app, "local-terminal", &["<Primary><Shift>t"], |w| {
            w.open_local()
        });
        workspace.bind_action(app, "close-session", &["<Primary><Shift>w"], |w| {
            if let Some(key) = w.active.get() {
                let weak = Rc::downgrade(w);
                glib::idle_add_local_once(move || {
                    if let Some(w) = weak.upgrade() {
                        w.close(key);
                    }
                });
            }
        });
        workspace.bind_action(app, "find", &["<Primary><Shift>f"], |w| {
            if let Some(s) = w.current() {
                s.search();
            }
        });
        workspace.bind_action(app, "file-dock", &["<Primary><Shift>e"], |w| {
            w.set_dock((w.selected_tool.get() != Some(Dock::Files)).then_some(Dock::Files))
        });
        workspace.bind_action(app, "next-tab", &["<Primary>Page_Down"], |w| {
            w.rotate(false)
        });
        workspace.bind_action(app, "previous-tab", &["<Primary>Page_Up"], |w| {
            w.rotate(true)
        });
        workspace.bind_action(app, "copy", &["<Primary><Shift>c"], |w| {
            if let Some(s) = w.current()
                && let Some(t) = &s.terminal
            {
                t.copy();
            }
        });
        workspace.bind_action(app, "paste", &["<Primary><Shift>v"], |w| {
            if let Some(s) = w.current()
                && let Some(t) = &s.terminal
            {
                t.paste();
            }
        });
        workspace.bind_action(app, "open-settings", &["<Primary>comma"], |w| {
            if w.is_settings_open() {
                w.trigger_settings_back();
            } else {
                w.open_settings(None);
            }
        });
        let weak = Rc::downgrade(&workspace);
        workspace.window.connect_key_press_event(move |_, event| {
            if event.keyval() == gdk::keys::constants::Escape
                && let Some(w) = weak.upgrade()
                && w.is_settings_open()
            {
                w.trigger_settings_back();
                return glib::Propagation::Stop;
            }
            glib::Propagation::Proceed
        });
        workspace.wire_tab_drag();
        workspace.rebuild_connections();
        workspace.dock.show_all();
        workspace.dock.hide();
        workspace.dock.set_no_show_all(true);
        workspace.window.show_all();
        workspace.apply_settings(false);
        let weak = Rc::downgrade(&workspace);
        workspace.window.connect_delete_event(move |_, _| {
            if let Some(w) = weak.upgrade() {
                w.save_open_tabs();
            }
            glib::Propagation::Proceed
        });
        workspace.open_startup_tabs();
        workspace.update_landing();
        Ok(workspace)
    }

    pub fn present(&self) {
        self.window.present();
    }

    fn open_startup_tabs(self: &Rc<Self>) {
        let data = self.data.borrow();
        let ids = if data.restore_tabs {
            &data.last_tabs
        } else {
            &data.startup_bookmarks
        };
        let bookmarks: Vec<_> = ids
            .iter()
            .take(32)
            .filter_map(|id| {
                if id.is_empty() {
                    return Some(Bookmark {
                        kind: "local".into(),
                        title: "本地终端".into(),
                        ..Bookmark::default()
                    });
                }
                data.bookmarks.iter().find(|b| &b.id == id).cloned()
            })
            .collect();
        let local = bookmarks.is_empty() && data.auto_local;
        drop(data);
        if local {
            self.open_local();
        }
        for bookmark in bookmarks {
            self.open(bookmark);
        }
    }

    fn save_open_tabs(&self) {
        let data = self.data.borrow();
        if !data.restore_tabs {
            return;
        }
        let tabs: Vec<_> = self
            .sessions
            .borrow()
            .iter()
            .filter_map(|s| {
                let id = &s.bookmark.id;
                if !id.is_empty() && data.bookmarks.iter().any(|b| &b.id == id) {
                    Some(id.clone())
                } else if id.is_empty() && s.bookmark.protocol() == "local" {
                    Some(String::new())
                } else {
                    None
                }
            })
            .take(32)
            .collect();
        if tabs == data.last_tabs {
            return;
        }
        let mut next = data.clone();
        drop(data);
        next.last_tabs = tabs;
        if let Err(error) = self.profile.save(&next) {
            eprintln!("保存标签页失败：{error:#}");
        }
    }

    fn clicked(self: &Rc<Self>, button: &gtk::Button, action: impl Fn(&Rc<Self>) + 'static) {
        let weak = Rc::downgrade(self);
        button.connect_clicked(move |_| {
            if let Some(w) = weak.upgrade() {
                action(&w);
            }
        });
    }

    fn bind_action(
        self: &Rc<Self>,
        app: &gtk::Application,
        name: &str,
        keys: &[&str],
        f: impl Fn(&Rc<Self>) + 'static,
    ) {
        let action = gio::SimpleAction::new(name, None);
        let weak = Rc::downgrade(self);
        action.connect_activate(move |_, _| {
            if let Some(w) = weak.upgrade() {
                f(&w);
            }
        });
        self.window.add_action(&action);
        app.set_accels_for_action(&format!("win.{name}"), keys);
    }

    fn apply_settings(self: &Rc<Self>, report_wallpaper_error: bool) {
        let settings = self.data.borrow();
        let appearance = &settings.appearance;
        ui::set_theme(&self.theme, appearance.light);
        #[cfg(windows)]
        crate::windows_frame::update_border(self.window.upcast_ref());
        self.sidebar.set_visible(!settings.sidebar_hidden);
        self.sync_strip_toggle();
        let proxy = settings
            .enable_global_proxy
            .then_some(settings.proxy.as_str());
        let weak = Rc::downgrade(self);
        self.wallpaper.apply(appearance, proxy, move |result| {
            let Some(w) = weak.upgrade() else {
                return;
            };
            match result {
                Ok(()) => w.update_terminal_appearance(),
                Err(error) if report_wallpaper_error => ui::message(
                    &w.window,
                    "无法加载背景图片",
                    &ui::error_chain(&error),
                    gtk::MessageType::Error,
                ),
                Err(error) => eprintln!("Miter: 无法加载背景图片：{error:#}"),
            }
        });
        drop(settings);
        self.update_terminal_appearance();
    }

    fn sync_strip_toggle(&self) {
        self.strip_toggle.set_visible(!self.sidebar.is_visible());
    }

    fn update_landing(&self) {
        let landing = self.sessions.borrow().is_empty();
        self.rail_widget.set_visible(!landing);
        self.tab_scroller.set_visible(!landing);
        self.add_tab.set_visible(!landing);
        if landing {
            self.stack.set_visible_child_name("welcome");
            self.dock.hide();
        }
    }

    fn update_terminal_appearance(&self) {
        let data = self.data.borrow();
        #[cfg(not(windows))]
        let wallpaper = self.wallpaper.is_visible();
        for session in self.sessions.borrow().iter() {
            if let Some(term) = &session.terminal {
                #[cfg(not(windows))]
                term.apply(&data.appearance, wallpaper);
                #[cfg(windows)]
                term.apply(&data.appearance);
            }
        }
    }

    fn update_profile(&self, draft: WorkspaceData) -> bool {
        match self.profile.save(&draft) {
            Ok(()) => {
                self.data.replace(draft);
                true
            }
            Err(error) => {
                ui::message(
                    &self.window,
                    "无法保存配置",
                    &ui::error_chain(&error),
                    gtk::MessageType::Error,
                );
                false
            }
        }
    }

    fn toggle_sidebar(self: &Rc<Self>) {
        let mut draft = self.data.borrow().clone();
        draft.sidebar_hidden = !draft.sidebar_hidden;
        if self.update_profile(draft) {
            self.sidebar.set_visible(!self.data.borrow().sidebar_hidden);
            self.sync_strip_toggle();
        }
    }

    fn is_settings_open(&self) -> bool {
        self.root_stack.visible_child_name().as_deref() == Some("settings")
    }

    fn trigger_settings_back(&self) {
        let back = self.settings_back.borrow().clone();
        if let Some(back) = back {
            back();
        }
    }

    fn open_settings(self: &Rc<Self>, section: Option<&str>) {
        if let Some(id) = section {
            self.settings_section.replace(id.to_string());
        }
        for child in self.settings_host.children() {
            self.settings_host.remove(&child);
        }
        let current = self.data.borrow().clone();
        let active_tab = self.settings_section.borrow().clone();
        let weak_apply = Rc::downgrade(self);
        let weak_import = Rc::downgrade(self);
        let weak_export = Rc::downgrade(self);
        let weak_close = Rc::downgrade(self);
        let weak_reset = Rc::downgrade(self);
        let built = settings_view::build(
            &self.window,
            &current,
            self.profile.directory(),
            &self.wallpaper,
            Some(&active_tab),
            settings_view::Callbacks {
                on_apply: Rc::new(move |draft| {
                    let Some(w) = weak_apply.upgrade() else {
                        return false;
                    };
                    let refresh_files = w.data.borrow().show_hidden != draft.show_hidden;
                    if w.update_profile(draft) {
                        if refresh_files {
                            w.reset_file_panes();
                        }
                        w.apply_settings(true);
                        true
                    } else {
                        false
                    }
                }),
                on_import: Rc::new(move || {
                    if let Some(w) = weak_import.upgrade() {
                        w.import();
                    }
                }),
                on_export: Rc::new(move || {
                    if let Some(w) = weak_export.upgrade() {
                        w.export_backup();
                    }
                }),
                on_close: Rc::new(move || {
                    if let Some(w) = weak_close.upgrade() {
                        w.close_settings();
                    }
                }),
                on_reset: Rc::new(move |tab| {
                    if let Some(w) = weak_reset.upgrade() {
                        w.open_settings(Some(tab));
                    }
                }),
            },
        );
        self.settings_back.replace(Some(built.back));
        self.settings_host.pack_start(&built.widget, true, true, 0);
        self.settings_host.show_all();
        self.window_rule.hide();
        self.root_stack.set_visible_child_name("settings");
    }

    fn close_settings(self: &Rc<Self>) {
        self.root_stack.set_visible_child_name("workspace");
        self.window_rule.show();
        self.settings_back.take();
        for child in self.settings_host.children() {
            self.settings_host.remove(&child);
        }
        if let Some(session) = self.current()
            && session.page.is_mapped()
        {
            session.focus();
        }
    }

    fn export_backup(self: &Rc<Self>) {
        if let Some((path, password)) = dialogs::export_credentials(&self.window) {
            let data = self.data.borrow().clone();
            let weak = Rc::downgrade(self);
            ui::background_work(
                move || crate::profile::export_backup(&path, &data, &password),
                move |result| {
                    let Some(workspace) = weak.upgrade() else {
                        return;
                    };
                    match result {
                        Ok(()) => ui::message(
                            &workspace.window,
                            "备份已导出",
                            "加密备份已成功保存。",
                            gtk::MessageType::Info,
                        ),
                        Err(error) => ui::message(
                            &workspace.window,
                            "导出失败",
                            &ui::error_chain(&error),
                            gtk::MessageType::Error,
                        ),
                    }
                },
            );
        }
    }

    fn import(self: &Rc<Self>) {
        let weak = Rc::downgrade(self);
        dialogs::import(&self.window, move |result| {
            let Some(w) = weak.upgrade() else {
                return;
            };
            match result {
                Ok(import) => {
                    let count = import.data.bookmarks.len();
                    let settings = if import.has_settings {
                        "包含可迁移的设置"
                    } else {
                        "不包含可迁移的设置"
                    };
                    let warnings = import
                        .warnings
                        .iter()
                        .take(8)
                        .map(|s| format!("\n• {s}"))
                        .collect::<String>();
                    let prompt = format!(
                        "发现 {count} 个连接，{settings}。书签按 ID 合并，原备份保持不变。{warnings}"
                    );
                    if !ui::confirm(&w.window, "应用导入内容？", &prompt) {
                        return;
                    }
                    let mut draft = w.data.borrow().clone();
                    import.merge(&mut draft);
                    let commands_changed = draft.quick_commands != w.data.borrow().quick_commands;
                    if w.update_profile(draft) {
                        w.rebuild_connections();
                        w.reset_file_panes();
                        if commands_changed {
                            w.reset_commands_pane();
                        }
                        w.apply_settings(true);
                        if w.is_settings_open() {
                            w.open_settings(None);
                        }
                    }
                }
                Err(error) => ui::message(
                    &w.window,
                    "导入失败",
                    &ui::error_chain(&error),
                    gtk::MessageType::Error,
                ),
            }
        });
    }

    fn commands(self: &Rc<Self>) {
        let session = self.current().filter(|s| {
            s.phase.get() == Phase::Ready
                && s.terminal.is_some()
                && s.bookmark.enable_ssh != Some(false)
                && s.bookmark.protocol() != "sftp"
        });
        let items = self.data.borrow().quick_commands.clone();
        match dialogs::commands(&self.window, &items, session.is_some()) {
            Some(CommandAction::Run(cmd)) => {
                if let Some(term) = session
                    .as_ref()
                    .filter(|s| s.phase.get() == Phase::Ready)
                    .and_then(|s| s.terminal.as_ref())
                {
                    term.send(&cmd.replace("\r\n", "\n").replace('\n', "\r"));
                    term.send("\r");
                    term.focus();
                }
            }
            Some(CommandAction::Replace(items)) => {
                let mut draft = self.data.borrow().clone();
                draft.quick_commands = items;
                if self.update_profile(draft) {
                    self.reset_commands_pane();
                }
            }
            None => (),
        }
    }

    fn rebuild_connections(self: &Rc<Self>) {
        for child in self.connections.children() {
            self.connections.remove(&child);
        }
        let mut ids = self.row_ids.borrow_mut();
        ids.clear();
        let data = self.data.borrow();
        let query = self.search.text().trim().to_lowercase();
        let mut groups = BTreeMap::<&str, Vec<&Bookmark>>::new();
        for name in &data.groups {
            groups.entry(name.as_str()).or_default();
        }
        for b in &data.bookmarks {
            let haystack = [b.label(), &b.host, &b.group, b.protocol(), &b.description];
            if !query.is_empty()
                && !haystack
                    .iter()
                    .any(|value| value.to_lowercase().contains(&query))
            {
                continue;
            }
            groups.entry(&b.group).or_default().push(b);
        }
        groups.retain(|name, items| !name.is_empty() || !items.is_empty());
        if !query.is_empty() {
            groups.retain(|name, items| !name.is_empty() || !items.is_empty());
        }
        if groups.values().all(Vec::is_empty) && groups.keys().all(|name| name.is_empty()) {
            groups.clear();
        }
        if groups.is_empty() {
            let msg = if data.bookmarks.is_empty() {
                "还没有保存的连接。\n新建连接或导入旧版数据。"
            } else {
                "没有匹配的连接"
            };
            let label = ui::text(msg, "empty-copy");
            label.set_line_wrap(true);
            let card = vbox(8);
            ui::class(&card, "sidebar-empty");
            card.pack_start(&ui::lucide("bookmark", 20, ui::Ink::Muted), false, false, 0);
            card.pack_start(&label, false, false, 0);
            let row = gtk::ListBoxRow::new();
            row.set_selectable(false);
            row.set_activatable(false);
            row.add(&card);
            self.connections.add(&row);
        } else {
            for (group, items) in groups {
                if !group.is_empty() {
                    let row = gtk::ListBoxRow::new();
                    row.set_selectable(false);
                    row.set_activatable(false);
                    ui::class(&row, "host-group");
                    let collapsed = self.collapsed.borrow().contains(group);
                    let toggle = gtk::Button::new();
                    toggle.set_focus_on_click(false);
                    ui::class(&toggle, "group-toggle");
                    let header = hbox(7);
                    header.pack_start(
                        &ui::lucide(
                            if collapsed {
                                "chevron-right"
                            } else {
                                "chevron-down"
                            },
                            13,
                            ui::Ink::Muted,
                        ),
                        false,
                        false,
                        0,
                    );
                    header.pack_start(&ui::lucide("folder", 14, ui::Ink::Muted), false, false, 0);
                    let label = ui::narrow(group, "group-title");
                    header.pack_start(&label, true, true, 0);
                    header.pack_end(
                        &ui::text(&items.len().to_string(), "group-count"),
                        false,
                        false,
                        0,
                    );
                    toggle.add(&header);
                    let weak = Rc::downgrade(self);
                    let name = group.to_string();
                    toggle.connect_clicked(move |_| {
                        if let Some(w) = weak.upgrade() {
                            w.toggle_group(&name);
                        }
                    });
                    let weak = Rc::downgrade(self);
                    let name = group.to_string();
                    toggle.connect_button_press_event(move |button, event| {
                        if event.button() != 3 {
                            return glib::Propagation::Proceed;
                        }
                        if let Some(w) = weak.upgrade() {
                            w.group_menu(button, &name);
                            return glib::Propagation::Stop;
                        }
                        glib::Propagation::Proceed
                    });
                    row.add(&toggle);
                    self.connections.add(&row);
                    ids.push(String::new());
                    if collapsed {
                        continue;
                    }
                }
                for bookmark in items {
                    let row = gtk::ListBoxRow::new();
                    ui::class(&row, "connection-row");
                    let content = hbox(9);
                    content.pack_start(
                        &bookmark_icon(bookmark, self.profile.directory()),
                        false,
                        false,
                        0,
                    );
                    content.pack_start(
                        &ui::narrow(bookmark.label(), "connection-label"),
                        true,
                        true,
                        0,
                    );
                    row.add(&content);
                    row.set_tooltip_text(Some(&bookmark.detail()));
                    self.connections.add(&row);
                    ids.push(bookmark.id.clone());
                }
            }
        }
        self.connections.show_all();
    }

    fn toggle_group(self: &Rc<Self>, group: &str) {
        {
            let mut collapsed = self.collapsed.borrow_mut();
            if !collapsed.insert(group.to_string()) {
                collapsed.remove(group);
            }
        }
        self.rebuild_connections();
    }

    fn group_menu(self: &Rc<Self>, button: &gtk::Button, group: &str) {
        let menu = gtk::Menu::new();
        menu.append(&menu_entry("重命名分组", "document-edit-symbolic", false));
        menu.append(&menu_entry("删除分组", "user-trash-symbolic", true));
        menu.show_all();
        let items: Vec<gtk::MenuItem> = menu
            .children()
            .into_iter()
            .filter_map(|child| child.downcast::<gtk::MenuItem>().ok())
            .collect();
        let weak = Rc::downgrade(self);
        let name = group.to_string();
        if let Some(item) = items.first() {
            item.connect_activate(move |_| {
                if let Some(w) = weak.upgrade() {
                    w.rename_group(&name);
                }
            });
        }
        let weak = Rc::downgrade(self);
        let name = group.to_string();
        if let Some(item) = items.get(1) {
            item.connect_activate(move |_| {
                if let Some(w) = weak.upgrade() {
                    w.delete_group(&name);
                }
            });
        }
        menu.set_attach_widget(Some(button));
        menu.connect_deactivate(|menu| menu.detach());
        menu.popup_at_widget(
            button,
            gdk::Gravity::SouthWest,
            gdk::Gravity::NorthWest,
            None::<&gdk::Event>,
        );
    }

    fn new_group(self: &Rc<Self>) {
        let Some(name) = dialogs::prompt_text(&self.window, "新建分组", "分组名称", "")
        else {
            return;
        };
        let mut draft = self.data.borrow().clone();
        if draft.groups.iter().any(|group| group == &name) {
            return;
        }
        draft.groups.push(name.clone());
        if self.update_profile(draft) {
            self.rebuild_connections();
        }
    }

    fn rename_group(self: &Rc<Self>, group: &str) {
        let Some(name) = dialogs::prompt_text(&self.window, "重命名分组", "分组名称", group)
        else {
            return;
        };
        if name == group {
            return;
        }
        let mut draft = self.data.borrow().clone();
        if draft.groups.iter().any(|existing| existing == &name) {
            return;
        }
        if let Some(existing) = draft.groups.iter_mut().find(|existing| *existing == group) {
            *existing = name.clone();
        } else {
            draft.groups.push(name.clone());
        }
        for bookmark in draft.bookmarks.iter_mut() {
            if bookmark.group == group {
                bookmark.group = name.clone();
            }
        }
        if self.update_profile(draft) {
            self.rebuild_connections();
        }
    }

    fn delete_group(self: &Rc<Self>, group: &str) {
        let count = self
            .data
            .borrow()
            .bookmarks
            .iter()
            .filter(|bookmark| bookmark.group == group)
            .count();
        let body = if count == 0 {
            format!("将删除空分组“{group}”。")
        } else {
            format!("将删除分组“{group}”，其中的 {count} 台主机移入未分组。")
        };
        if !ui::confirm(&self.window, "删除分组？", &body) {
            return;
        }
        let mut draft = self.data.borrow().clone();
        draft.groups.retain(|existing| existing != group);
        for bookmark in draft.bookmarks.iter_mut() {
            if bookmark.group == group {
                bookmark.group.clear();
            }
        }
        if self.update_profile(draft) {
            self.rebuild_connections();
        }
    }

    fn bookmark_at(&self, row: &gtk::ListBoxRow) -> Option<Bookmark> {
        let ids = self.row_ids.try_borrow().ok()?;
        let id = ids.get(usize::try_from(row.index()).ok()?)?;
        if id.is_empty() {
            return None;
        }
        self.data
            .borrow()
            .bookmarks
            .iter()
            .find(|b| &b.id == id)
            .cloned()
    }
    fn connection_menu(self: &Rc<Self>, row: &gtk::ListBoxRow) {
        let Some(bookmark) = self.bookmark_at(row) else {
            return;
        };
        self.connections.select_row(Some(row));
        let menu = gtk::Menu::new();
        menu.append(&menu_entry("连接", "media-playback-start-symbolic", false));
        menu.append(&menu_entry(
            "端口转发",
            "network-transmit-receive-symbolic",
            false,
        ));
        menu.append(&menu_entry("SFTP", "folder-remote-symbolic", false));
        menu.append(&gtk::SeparatorMenuItem::new());
        menu.append(&menu_entry("复制 IP", "edit-copy-symbolic", false));
        menu.append(&menu_entry("复制 ID", "edit-copy-symbolic", false));
        menu.append(&gtk::SeparatorMenuItem::new());
        menu.append(&menu_entry("编辑", "document-edit-symbolic", false));
        menu.append(&menu_entry("复制", "edit-copy-symbolic", false));
        menu.append(&menu_entry("删除", "user-trash-symbolic", true));
        menu.show_all();

        let items: Vec<gtk::MenuItem> = menu
            .children()
            .into_iter()
            .filter_map(|child| child.downcast::<gtk::MenuItem>().ok())
            .collect();
        let mut usable = Vec::new();
        for item in items {
            if item.is::<gtk::SeparatorMenuItem>() {
                continue;
            }
            usable.push(item);
        }
        let actions: [&dyn Fn(&Rc<Self>, &Bookmark); 9] = [
            &|w, b| w.open(b.clone()),
            &|w, b| w.report_tunnels(b),
            &|w, b| {
                let mut copy = b.clone();
                copy.kind = "sftp".into();
                copy.enable_ssh = Some(false);
                copy.enable_sftp = Some(true);
                w.open(copy);
            },
            &|_, b| copy_text(&b.host),
            &|_, b| copy_text(&b.id),
            &|w, b| w.edit_connection(Some(b.clone())),
            &|w, b| w.duplicate_host(b),
            &|w, b| w.delete_host(b),
            &|_, _| {},
        ];
        for (item, action) in usable.iter().zip(actions.iter()) {
            let weak = Rc::downgrade(self);
            let bookmark = bookmark.clone();
            let action = *action;
            item.connect_activate(move |_| {
                if let Some(w) = weak.upgrade() {
                    action(&w, &bookmark);
                }
            });
        }
        menu.set_attach_widget(Some(&self.connections));
        menu.connect_deactivate(|menu| menu.detach());
        menu.popup_at_pointer(None::<&gdk::Event>);
    }

    fn report_tunnels(&self, bookmark: &Bookmark) {
        let mut lines = Vec::new();
        for value in &bookmark.ssh_tunnels {
            let text = value
                .get("sshTunnel")
                .and_then(|v| v.as_str())
                .unwrap_or("forward");
            let local = value
                .get("sshTunnelLocalPort")
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
            let remote_host = value
                .get("sshTunnelRemoteHost")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let remote = value
                .get("sshTunnelRemotePort")
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
            lines.push(format!("{text} · {local} → {remote_host}:{remote}"));
        }
        let body = if lines.is_empty() {
            "该主机尚未配置 SSH 端口转发。\n导入的 sshTunnels 会在连接时自动启用。".to_string()
        } else {
            format!("连接时自动启用：\n\n{}", lines.join("\n"))
        };
        ui::message(&self.window, "端口转发", &body, gtk::MessageType::Info);
    }

    fn duplicate_host(self: &Rc<Self>, bookmark: &Bookmark) {
        let mut copy = bookmark.clone();
        copy.id = glib::uuid_string_random().into();
        copy.title = format!("{} 副本", bookmark.title);
        let mut draft = self.data.borrow().clone();
        draft.bookmarks.push(copy);
        if self.update_profile(draft) {
            self.rebuild_connections();
        }
    }

    fn delete_host(self: &Rc<Self>, bookmark: &Bookmark) {
        if !ui::confirm(
            &self.window,
            "删除主机？",
            &format!("将删除“{}”。已打开的会话不受影响。", bookmark.title),
        ) {
            return;
        }
        let mut draft = self.data.borrow().clone();
        draft.bookmarks.retain(|b| b.id != bookmark.id);
        if self.update_profile(draft) {
            self.rebuild_connections();
        }
    }
    fn edit_connection(self: &Rc<Self>, current: Option<Bookmark>) {
        let groups = self.data.borrow().groups.clone();
        let (mut bookmark, connect) = match dialogs::connection(
            &self.window,
            current.as_ref(),
            &groups,
            self.profile.directory(),
        ) {
            Some(ConnectionAction::Connect(b)) if current.is_some() => return self.open(b),
            Some(ConnectionAction::Connect(b)) => (b, true),
            Some(ConnectionAction::Save(b)) => (b, false),
            Some(ConnectionAction::Remove) => {
                if let Some(bookmark) = current {
                    let mut draft = self.data.borrow().clone();
                    draft.bookmarks.retain(|b| b.id != bookmark.id);
                    if self.update_profile(draft) {
                        self.rebuild_connections();
                    }
                }
                return;
            }
            None => return,
        };
        let mut draft = self.data.borrow().clone();
        if bookmark.id.is_empty() {
            bookmark.id = glib::uuid_string_random().into();
        }
        let group = bookmark.group.trim();
        if !group.is_empty() && !draft.groups.iter().any(|g| g == group) {
            draft.groups.push(group.to_owned());
        }
        let launch = connect.then(|| bookmark.clone());
        if let Some(b) = draft.bookmarks.iter_mut().find(|b| b.id == bookmark.id) {
            *b = bookmark;
        } else {
            draft.bookmarks.push(bookmark);
        }
        if !self.update_profile(draft) {
            return;
        }
        if let Some(bookmark) = &launch {
            self.collapsed.borrow_mut().remove(&bookmark.group);
            self.search.set_text("");
        }
        self.rebuild_connections();
        if let Some(bookmark) = launch {
            self.open(bookmark);
        }
    }

    fn current(&self) -> Option<Rc<Session>> {
        let key = self.active.get()?;
        self.sessions
            .borrow()
            .iter()
            .find(|s| s.key == key)
            .cloned()
    }

    fn sample_latency(self: &Rc<Self>, session: &Rc<Session>) {
        if !session.latency_measured()
            || session.phase.get() != Phase::Ready
            || session.latency_pending.get()
        {
            return;
        }
        session.latency_pending.set(true);
        session.latency_at.set(Some(Instant::now()));
        let kind = session.latency_kind();
        let endpoint = session.endpoint.clone();
        let sftp_only = session.sftp_only();
        let weak = Rc::downgrade(session);
        ui::background_work(
            move || -> ui::TaskResult<Duration> {
                if sftp_only {
                    let Endpoint::Ssh(ssh) = &endpoint else {
                        return Err(anyhow::anyhow!("SSH 会话不可用"));
                    };
                    file_backend::probe_sftp_latency(ssh)
                } else {
                    let start = Instant::now();
                    transport::exec(&endpoint, ":", Duration::from_secs(3))?;
                    Ok(start.elapsed())
                }
            },
            move |result| {
                let Some(session) = weak.upgrade() else {
                    return;
                };
                session.latency_pending.set(false);
                if session.phase.get() != Phase::Ready {
                    return;
                }
                match result {
                    Ok(elapsed) => {
                        let millis = elapsed.as_millis();
                        let value = if millis == 0 {
                            "<1 ms".to_string()
                        } else {
                            format!("{millis} ms")
                        };
                        session.latency.set_text(&format!("{kind} {value}"));
                        session.latency.set_tooltip_text(Some(&format!(
                            "{kind} 响应时间；通过已建立的 SSH 复用连接测量，不是 ICMP ping。每 5 秒刷新。"
                        )));
                    }
                    Err(error) => {
                        let detail = error.to_string();
                        let timed_out =
                            detail.contains("超时") || detail.to_lowercase().contains("timeout");
                        let state = if timed_out { "超时" } else { "不可用" };
                        session.latency.set_text(&format!("{kind} {state}"));
                        session.latency.set_tooltip_text(Some(&format!(
                            "{kind} 响应{state}：{detail}\n这是已建立连接的响应测量，不是 ICMP ping。"
                        )));
                    }
                }
            },
        );
    }

    fn open_local(self: &Rc<Self>) {
        self.open(Bookmark {
            kind: "local".into(),
            title: "本地终端".into(),
            ..Bookmark::default()
        });
    }

    fn open(self: &Rc<Self>, bookmark: Bookmark) {
        let data = self.data.borrow();
        let local = protocol::start_local_path(&bookmark, &data);
        let launch = protocol::launch(&bookmark, &data, local.clone());
        let appearance = data.appearance.clone();
        let split = data.split_files;
        drop(data);
        let (spawn, endpoint) = match launch {
            Ok(Launch::Terminal(spawn, endpoint)) => (Some(spawn), endpoint),
            Ok(Launch::Files(endpoint)) => (None, endpoint),
            Ok(Launch::External) => {
                return;
            }
            Err(error) => {
                ui::message(
                    &self.window,
                    "无法打开连接",
                    &ui::error_chain(&error),
                    gtk::MessageType::Error,
                );
                return;
            }
        };
        let key = self.next_key.get();
        self.next_key.set(key + 1);
        let page = vbox(0);
        let bar = hbox(8);
        bar.set_valign(gtk::Align::Center);
        let protocol = bookmark.protocol().to_uppercase();
        let tag = ui::text(&protocol, "session-tag");
        tag.set_valign(gtk::Align::Center);
        bar.pack_start(&tag, false, false, 0);
        let identity = hbox(8);
        identity.set_valign(gtk::Align::Center);
        identity.pack_start(&ui::narrow(bookmark.label(), "term-title"), false, false, 0);
        let detail = bookmark.detail();
        if detail != bookmark.label() {
            let subtitle = ui::narrow(&detail, "term-detail");
            identity.pack_start(&subtitle, true, true, 0);
        }
        bar.pack_start(&identity, true, true, 0);
        let badge = ui::text(
            if spawn.is_some() {
                Phase::Launching.label()
            } else {
                "文件会话"
            },
            "session-status",
        );
        badge.set_valign(gtk::Align::Center);
        bar.pack_start(&badge, false, false, 0);
        let measured = matches!(&endpoint, Endpoint::Ssh(_));
        let latency_kind = if bookmark.protocol() == "sftp" || bookmark.enable_ssh == Some(false) {
            "SFTP"
        } else {
            "SSH"
        };
        let latency = ui::text("", "session-latency");
        latency.set_valign(gtk::Align::Center);
        latency.set_no_show_all(true);
        if measured {
            latency.set_text(&format!("{latency_kind} —"));
            latency.set_tooltip_text(Some(&format!(
                "{latency_kind} 响应时间；就绪后每 5 秒通过已建立的 SSH 复用连接测量，不是 ICMP ping"
            )));
            latency.set_visible(true);
        } else {
            latency.hide();
        }
        bar.pack_start(&latency, false, false, 0);
        let find = ui::lucide_button_sized("search", "查找终端文本 · Ctrl+Shift+F", 15);
        find.set_focus_on_click(false);
        find.set_can_focus(false);
        find.set_valign(gtk::Align::Center);
        if spawn.is_some() {
            bar.pack_end(&find, false, false, 0);
        }
        let header = vbox(0);
        ui::class(&header, "term-header");
        header.pack_start(&bar, false, false, 0);
        page.pack_start(&header, false, false, 0);

        // Map the entry before focusing it. GtkSearchBar's animated reveal
        // can leave the next keystroke targeting an unrealized entry.
        let search = hbox(5);
        ui::class(&search, "terminal-search");
        ui::bounds(&search, 6, 12, 0);
        let search_entry = gtk::SearchEntry::new();
        search_entry.set_placeholder_text(Some("搜索终端输出"));
        let previous = ui::icon_button("go-up-symbolic", "上一处");
        let next = ui::icon_button("go-down-symbolic", "下一处");
        let close_search = ui::lucide_button("x", "关闭终端搜索");
        search.pack_start(&search_entry, true, true, 0);
        for button in [&previous, &next, &close_search] {
            search.pack_start(button, false, false, 0);
        }
        search.show_all();
        search.hide();
        search.set_no_show_all(true);

        let terminal = spawn.as_ref().map(|_| {
            #[cfg(windows)]
            {
                Terminal::new(
                    &appearance,
                    self.wallpaper.for_terminal(),
                    self.profile.directory().join("terminal-webview"),
                )
            }
            #[cfg(not(windows))]
            Terminal::new(&appearance, self.wallpaper.is_visible())
        });
        let body = vbox(0);
        ui::class(&body, "term-body");
        ui::bounds(&body, 0, 0, 0);
        if let Some(t) = &terminal {
            body.set_vexpand(true);
            page.pack_start(&search, false, false, 0);
            body.pack_start(t.widget(), true, true, 0);
        } else {
            let intro = vbox(12);
            ui::class(&intro, "transfer-intro");
            intro.set_halign(gtk::Align::Center);
            intro.set_valign(gtk::Align::Center);
            intro.pack_start(&ui::icon("folder-remote-symbolic", 38), false, false, 0);
            intro.pack_start(&ui::text("文件传输会话", "heading"), false, false, 0);
            let hint = ui::text("浏览、上传和下载请使用右侧的文件管理。", "muted");
            hint.set_line_wrap(true);
            hint.set_max_width_chars(26);
            intro.pack_start(&hint, false, false, 0);
            let show_files = ui::lucide_action("打开文件管理", "folder", ui::Ink::Text);
            self.clicked(&show_files, |w| w.set_dock(Some(Dock::Files)));
            intro.pack_start(&show_files, false, false, 0);
            body.pack_start(&intro, true, true, 0);
        }
        page.pack_start(&body, true, true, 0);
        let tab = hbox(1);
        tab.set_valign(gtk::Align::Center);
        let choose = gtk::Button::new();
        choose.set_focus_on_click(false);
        choose.set_can_focus(false);
        let choose_row = hbox(6);
        choose_row.pack_start(
            &ui::lucide(
                ui::protocol_lucide(bookmark.protocol()),
                14,
                ui::Ink::Current,
            ),
            false,
            false,
            0,
        );
        let tab_label = ui::narrow(bookmark.label(), "tab-label");
        tab_label.set_max_width_chars(18);
        choose_row.pack_start(&tab_label, false, false, 0);
        choose.add(&choose_row);
        choose.set_tooltip_text(Some(bookmark.label()));
        let close = ui::lucide_button_sized("x", "关闭此标签", 12);
        close.set_focus_on_click(false);
        close.set_can_focus(false);
        close.set_valign(gtk::Align::Center);
        ui::class(&close, "tab-close");
        ui::class(&tab, "tab-chip");
        tab.pack_start(&choose, false, false, 0);
        tab.pack_start(&close, false, false, 0);
        let session = Rc::new(Session {
            key,
            bookmark,
            endpoint,
            local,
            terminal,
            page,
            tab,
            phase: Cell::new(if spawn.is_some() {
                Phase::Launching
            } else {
                Phase::Ready
            }),
            badge,
            latency,
            latency_pending: Cell::new(false),
            latency_at: Cell::new(None),
            search,
            search_entry,
            paned_files: RefCell::new(None),
            monitors: RefCell::new(HashMap::new()),
        });
        self.clicked(&choose, move |w| w.switch(Some(key)));
        self.clicked(&close, move |w| w.close(key));
        self.stack.add_named(&session.page, &session.name());
        session.page.show_all();
        self.tab_row.pack_start(&session.tab, false, false, 0);
        session.tab.show_all();
        self.sessions.borrow_mut().push(session.clone());
        self.update_landing();
        let show_files = matches!(&session.endpoint, Endpoint::Ftp(_))
            || matches!(&session.endpoint, Endpoint::Ssh(_))
                && session.bookmark.enable_sftp != Some(false)
                && (split
                    || session.bookmark.enable_ssh == Some(false)
                    || session.bookmark.protocol() == "sftp");
        if show_files {
            self.selected_tool.set(Some(Dock::Files));
        }
        self.switch(Some(key));
        if let (Some(terminal), Some(spawn)) = (&session.terminal, spawn) {
            let weak = Rc::downgrade(&session);
            find.connect_clicked(move |_| {
                if let Some(s) = weak.upgrade() {
                    s.search();
                }
            });
            let weak = Rc::downgrade(&session);
            session.search_entry.connect_search_changed(move |entry| {
                if let Some(s) = weak.upgrade()
                    && let Some(t) = &s.terminal
                {
                    t.set_search(&entry.text());
                    if !entry.text().is_empty() {
                        t.find(true);
                    }
                }
            });
            for (button, backward) in [(previous, true), (next, false)] {
                let weak = Rc::downgrade(&session);
                button.connect_clicked(move |_| {
                    if let Some(s) = weak.upgrade()
                        && let Some(t) = &s.terminal
                    {
                        t.find(backward);
                    }
                });
            }
            let weak = Rc::downgrade(&session);
            session.search_entry.connect_activate(move |_| {
                if let Some(s) = weak.upgrade()
                    && let Some(t) = &s.terminal
                {
                    t.find(false);
                }
            });
            let weak = Rc::downgrade(&session);
            session.search_entry.connect_stop_search(move |_| {
                if let Some(s) = weak.upgrade() {
                    s.close_search();
                }
            });
            let weak = Rc::downgrade(&session);
            close_search.connect_clicked(move |_| {
                if let Some(s) = weak.upgrade() {
                    s.close_search();
                }
            });
            #[cfg(not(windows))]
            {
                let weak = Rc::downgrade(&session);
                terminal
                    .widget()
                    .connect_button_press_event(move |_, event| {
                        if event.button() != 3 {
                            return glib::Propagation::Proceed;
                        }
                        if let Some(s) = weak.upgrade() {
                            terminal_menu(&s, event);
                        }
                        glib::Propagation::Stop
                    });
            }
            let weak = Rc::downgrade(&session);
            terminal.on_exit(move |status| {
                if let Some(s) = weak.upgrade() {
                    s.set_phase(if status == 0 {
                        Phase::Ended
                    } else {
                        Phase::Failed
                    });
                    if let Some(t) = &s.terminal {
                        t.notice("\r\n会话已结束。\r\n");
                    }
                }
            });
            let weak = Rc::downgrade(&session);
            if let Err(error) = terminal.spawn(spawn, move |result| {
                if let Some(s) = weak.upgrade() {
                    match result {
                        Ok(()) => {
                            if !matches!(s.endpoint, Endpoint::Ssh(_))
                                && s.phase.get() == Phase::Launching
                            {
                                s.set_phase(Phase::Ready);
                            }
                            s.focus_if_safe();
                        }
                        Err(error) => {
                            s.set_phase(Phase::Failed);
                            if let Some(t) = &s.terminal {
                                t.notice(&format!("\r\n无法启动会话：{error}\r\n"));
                            }
                        }
                    }
                }
            }) {
                session.set_phase(Phase::Failed);
                terminal.notice(&format!("\r\n无法启动会话：{error:#}\r\n"));
            }
            if let Endpoint::Ssh(ssh) = &session.endpoint {
                let weak = Rc::downgrade(&session);
                let owner = Rc::downgrade(self);
                let ssh = std::sync::Arc::downgrade(ssh);
                glib::timeout_add_local(Duration::from_millis(320), move || {
                    let (Some(s), Some(ssh), Some(w)) =
                        (weak.upgrade(), ssh.upgrade(), owner.upgrade())
                    else {
                        return glib::ControlFlow::Break;
                    };
                    if s.phase.get() != Phase::Launching {
                        return glib::ControlFlow::Break;
                    }
                    if !ssh.is_ready() {
                        return glib::ControlFlow::Continue;
                    }
                    s.set_phase(Phase::Ready);
                    if s.sftp_only()
                        && let Some(terminal) = &s.terminal
                    {
                        terminal.notice("\r\nSFTP 已连接。请使用右侧文件管理。\r\n");
                        terminal.set_input(false);
                    }
                    if let Some(files) = s.paned_files.borrow().as_ref() {
                        files.refresh();
                    }
                    if w.active.get() == Some(s.key) {
                        if let Some(Dock::Monitor(tool)) = w.selected_tool.get()
                            && let Some(monitor) = s.monitors.borrow().get(&tool)
                        {
                            monitor.refresh();
                        }
                        if s.latency_due(Instant::now()) {
                            w.sample_latency(&s);
                        }
                        s.focus_if_safe();
                    }
                    glib::ControlFlow::Break
                });
            }
        }
    }

    fn wire_tab_drag(self: &Rc<Self>) {
        // Viewport coordinates stay stable when a tab changes position underneath the pointer.
        let drag = &self.tab_drag;
        drag.set_button(1);
        drag.set_propagation_phase(gtk::PropagationPhase::Capture);
        let source = Rc::new(Cell::new(None));
        let weak = Rc::downgrade(self);
        let dragging = source.clone();
        drag.connect_drag_update(move |gesture, dx, _| {
            let Some(w) = weak.upgrade() else { return };
            let Some((x, y)) = gesture.start_point() else {
                return;
            };
            let key = if let Some(key) = dragging.get() {
                key
            } else {
                if !w.tab_scroller.drag_check_threshold(0, 0, dx as i32, 0) {
                    return;
                }
                let sessions = w.sessions.borrow();
                let Some(tab) = sessions.iter().find(|session| {
                    w.tab_scroller
                        .translate_coordinates(&session.tab, x as i32, y as i32)
                        .is_some_and(|(tx, ty)| {
                            (0..session.tab.allocated_width()).contains(&tx)
                                && (0..session.tab.allocated_height()).contains(&ty)
                        })
                }) else {
                    gesture.set_state(gtk::EventSequenceState::Denied);
                    return;
                };
                if !gesture.set_state(gtk::EventSequenceState::Claimed) {
                    return;
                }
                dragging.set(Some(tab.key));
                ui::class(&tab.tab, "dragging");
                tab.key
            };
            w.move_tab(key, (x + dx).round() as i32);
        });
        let weak = Rc::downgrade(self);
        let finish = move || {
            if let Some(key) = source.take()
                && let Some(w) = weak.upgrade()
                && let Some(tab) = w.sessions.borrow().iter().find(|s| s.key == key)
            {
                tab.tab.style_context().remove_class("dragging");
            }
        };
        let cancel = finish.clone();
        drag.connect_cancel(move |_, _| cancel());
        drag.connect_drag_end(move |_, _, _| finish());
    }

    fn move_tab(&self, key: u64, x: i32) {
        let mut sessions = self.sessions.borrow_mut();
        let Some(from) = sessions.iter().position(|s| s.key == key) else {
            return;
        };
        let mut to = from;
        for (index, session) in sessions.iter().enumerate() {
            let tab = &session.tab;
            let Some((middle, _)) =
                tab.translate_coordinates(&self.tab_scroller, tab.allocated_width() / 2, 0)
            else {
                continue;
            };
            if index < from && x <= middle {
                to = index;
                break;
            }
            if index > from && x >= middle {
                to = index;
            }
        }
        if from != to {
            let session = sessions.remove(from);
            self.tab_row.reorder_child(&session.tab, to as i32);
            sessions.insert(to, session);
        }
    }

    fn switch(self: &Rc<Self>, key: Option<u64>) {
        if self.active.get() == key {
            if let Some(session) = self.current() {
                session.focus();
            }
            return;
        }
        if let Some(session) = self.current()
            && let Some(files) = session.paned_files.borrow().as_ref()
        {
            files.reset_follow();
        }
        self.active.set(key);
        for s in self.sessions.borrow().iter() {
            if Some(s.key) == key {
                ui::class(&s.tab, "active");
            } else {
                s.tab.style_context().remove_class("active");
            }
        }
        if let Some(session) = self.current() {
            self.stack.set_visible_child_name(&session.name());
            if session.latency_due(Instant::now()) {
                self.sample_latency(&session);
            }
            self.refresh_dock();
            session.focus_now();
        } else {
            self.stack.set_visible_child_name("welcome");
            self.dock.hide();
            self.clear_dock();
        }
    }

    fn close(self: &Rc<Self>, key: u64) {
        let mut entries = self.sessions.borrow_mut();
        let Some(index) = entries.iter().position(|s| s.key == key) else {
            return;
        };
        let removed = entries.remove(index);
        let next = entries.get(index).or_else(|| entries.last()).map(|s| s.key);
        drop(entries);
        self.stack.remove(&removed.page);
        self.tab_row.remove(&removed.tab);
        self.update_landing();
        if self.active.get() == Some(key) {
            self.switch(next);
        }
    }

    fn rotate(self: &Rc<Self>, back: bool) {
        let list = self.sessions.borrow();
        if list.len() < 2 {
            return;
        }
        let current = list
            .iter()
            .position(|s| Some(s.key) == self.active.get())
            .unwrap_or(0);
        let key = list[if back {
            (current + list.len() - 1) % list.len()
        } else {
            (current + 1) % list.len()
        }]
        .key;
        drop(list);
        self.switch(Some(key));
    }

    fn reset_file_panes(self: &Rc<Self>) {
        self.base_files.take();
        for session in self.sessions.borrow().iter() {
            session.paned_files.take();
        }
        if self.selected_tool.get() == Some(Dock::Files) {
            self.refresh_dock();
        }
    }

    fn reset_commands_pane(self: &Rc<Self>) {
        self.command_pane.take();
        if self.selected_tool.get() == Some(Dock::Commands) {
            self.refresh_dock();
        }
    }

    fn set_dock(self: &Rc<Self>, dock: Option<Dock>) {
        let previous = self.selected_tool.replace(dock);
        if previous == dock {
            return;
        }
        if previous == Some(Dock::Files)
            && dock != Some(Dock::Files)
            && let Some(session) = self.current()
            && let Some(files) = session.paned_files.borrow().as_ref()
        {
            files.reset_follow();
        }
        self.refresh_dock();
    }

    fn commands_pane(self: &Rc<Self>) -> gtk::Box {
        let commands = self.data.borrow().quick_commands.clone();
        let root = vbox(10);
        ui::class(&root, "tool-panel");
        ui::bounds(&root, 10, 12, 10);
        let (header, _subtitle) = ui::panel_header(
            "terminal",
            "命令片段",
            &format!("{} 条命令", commands.len()),
        );
        let close = ui::lucide_button("x", "关闭工具面板");
        close.set_action_name(Some("win.close-dock"));
        let reload = ui::lucide_button("refresh-cw", "重新载入");
        let add = ui::lucide_button("plus", "管理命令片段");
        header.pack_end(&close, false, false, 0);
        header.pack_end(&add, false, false, 0);
        header.pack_end(&reload, false, false, 0);
        root.pack_start(&header, false, false, 0);
        let search = gtk::SearchEntry::new();
        search.set_placeholder_text(Some("搜索命令片段…"));
        root.pack_start(&search, false, false, 0);
        let list = gtk::ListBox::new();
        list.set_selection_mode(gtk::SelectionMode::None);
        list.set_activate_on_single_click(true);
        ui::class(&list, "snippet-list");
        if commands.is_empty() {
            let empty = ui::text("还没有命令片段，点击右上角 + 添加。", "tool-empty");
            empty.set_line_wrap(true);
            root.pack_start(&empty, false, false, 0);
        } else {
            for item in &commands {
                let row = gtk::ListBoxRow::new();
                ui::class(&row, "snippet-row");
                let content = hbox(10);
                ui::bounds(&content, 8, 10, 8);
                let badge = vbox(0);
                ui::class(&badge, "snippet-badge");
                badge.set_valign(gtk::Align::Center);
                badge.add(&ui::lucide("terminal", 13, ui::Ink::Muted));
                content.pack_start(&badge, false, false, 0);
                let copy = vbox(3);
                copy.pack_start(&ui::narrow(&item.name, "snippet-title"), false, false, 0);
                let command = ui::narrow(&item.command, "snippet-command");
                command.set_max_width_chars(42);
                copy.pack_start(&command, false, false, 0);
                content.pack_start(&copy, true, true, 0);
                let run_cue = ui::lucide("play", 12, ui::Ink::Muted);
                run_cue.set_valign(gtk::Align::Center);
                content.pack_end(&run_cue, false, false, 0);
                row.add(&content);
                row.set_tooltip_text(Some(&format!(
                    "点击发送到当前终端\n{}: {}",
                    item.name, item.command
                )));
                list.add(&row);
            }
            let scrolled = ui::scrolled();
            scrolled.add(&list);
            root.pack_start(&scrolled, true, true, 0);
        }
        let weak = Rc::downgrade(self);
        reload.connect_clicked(move |_| {
            if let Some(w) = weak.upgrade() {
                w.reset_commands_pane();
            }
        });
        let weak = Rc::downgrade(self);
        add.connect_clicked(move |_| {
            if let Some(w) = weak.upgrade() {
                w.commands();
            }
        });
        let filter_keys: Vec<_> = commands
            .iter()
            .map(|item| format!("{} {}", item.name, item.command).to_lowercase())
            .collect();
        let list_for_filter = list.clone();
        search.connect_search_changed(move |entry| {
            let keyword = entry.text().to_lowercase();
            for (row, key) in list_for_filter.children().iter().zip(&filter_keys) {
                row.set_visible(keyword.is_empty() || key.contains(&keyword));
            }
        });
        if !commands.is_empty() {
            let weak = Rc::downgrade(self);
            list.connect_row_activated(move |_, row| {
                let Some(w) = weak.upgrade() else {
                    return;
                };
                let Some(command) = commands.get(row.index() as usize) else {
                    return;
                };
                let Some(session) = w.current() else {
                    return;
                };
                let Some(term) = session.terminal.as_ref() else {
                    return;
                };
                term.send(&command.command.replace('\n', "\r"));
                term.send("\r");
                term.focus();
            });
        }
        root.show_all();
        root
    }

    fn clear_dock(&self) {
        if let Some(child) = self.dock_body.child() {
            self.dock_body.remove(&child);
        }
    }

    fn refresh_dock(self: &Rc<Self>) {
        let selected = self.selected_tool.get();
        for (kind, button) in &self.rail {
            if Some(*kind) == selected {
                ui::class(button, "active");
            } else {
                button.style_context().remove_class("active");
            }
        }
        let session = self.current();
        let next = match selected {
            Some(Dock::Files) => Some(self.files_widget(session.as_deref())),
            Some(Dock::Commands) => Some(
                self.command_pane
                    .borrow_mut()
                    .get_or_insert_with(|| self.commands_pane())
                    .clone(),
            ),
            Some(Dock::Monitor(tool)) => session.as_ref().map(|s| {
                let mut monitors = s.monitors.borrow_mut();
                monitors
                    .entry(tool)
                    .or_insert_with(|| Monitor::new(s.endpoint.clone(), tool))
                    .widget()
                    .clone()
            }),
            None => None,
        };
        let next = next.map(|widget| widget.upcast::<gtk::Widget>());
        let previous = self.dock_body.child();
        let focus_removed = previous != next
            && previous.as_ref().is_some_and(|old| {
                self.window
                    .focused_widget()
                    .is_some_and(|focus| focus == *old || focus.is_ancestor(old))
            });
        if previous != next {
            if next.is_none() {
                self.dock.hide();
            }
            if let Some(child) = previous {
                self.dock_body.remove(&child);
            }
            if let Some(child) = &next {
                self.dock_body.add(child);
            }
        }
        if let Some(session) = session {
            if focus_removed {
                session.focus_now();
            }
            session.focus_later();
        }
        if next.is_none() {
            return;
        }
        if !self.dock.is_visible() {
            // Show both children before applying the saved split; GTK will
            // clamp it to the space currently available.
            let weak = Rc::downgrade(self);
            glib::idle_add_local_once(move || {
                if let Some(w) = weak.upgrade()
                    && w.dock.is_mapped()
                {
                    let position = w.panes.allocated_width() - w.dock_width.get();
                    w.panes.set_position(position.max(0));
                }
            });
        }
        self.dock.show();
    }

    fn files_widget(&self, session: Option<&Session>) -> gtk::Box {
        let hidden = self.data.borrow().show_hidden;
        let Some(session) = session else {
            return self
                .base_files
                .borrow_mut()
                .get_or_insert_with(|| {
                    Files::new(
                        &self.window,
                        Endpoint::Local,
                        home_dir(),
                        String::new(),
                        hidden,
                        false,
                    )
                })
                .widget()
                .clone();
        };
        let mut files = session.paned_files.borrow_mut();
        files
            .get_or_insert_with(|| {
                let local = if matches!(session.endpoint, Endpoint::Local) {
                    session
                        .terminal
                        .as_ref()
                        .and_then(Terminal::local_cwd)
                        .unwrap_or_else(|| session.local.clone())
                } else {
                    session.local.clone()
                };
                let endpoint = if session.bookmark.enable_sftp == Some(false)
                    || matches!(session.endpoint, Endpoint::Unavailable)
                {
                    Endpoint::Local
                } else {
                    session.endpoint.clone()
                };
                let follow = matches!(endpoint, Endpoint::Ssh(_))
                    && session.terminal.is_some()
                    && !session.sftp_only();
                Files::new(
                    &self.window,
                    endpoint,
                    local,
                    session.bookmark.start_directory.clone(),
                    hidden,
                    follow,
                )
            })
            .widget()
            .clone()
    }
}

fn bookmark_icon(bookmark: &Bookmark, directory: &std::path::Path) -> gtk::Widget {
    if !bookmark.icon.is_empty()
        && let Some(icon) = ui::host_icon(&bookmark.icon, 18, directory)
    {
        return ui::icon_tile(&icon).upcast();
    }
    let icon = ui::lucide(
        ui::protocol_lucide(bookmark.protocol()),
        14,
        ui::Ink::Current,
    );
    let tile = ui::icon_tile(&icon);
    ui::class(&tile, "connection-avatar");
    tile.upcast()
}

fn menu_entry(label: &str, icon: &str, danger: bool) -> gtk::MenuItem {
    let item = gtk::MenuItem::new();
    let row = hbox(8);
    let image = ui::icon(icon, 14);
    ui::class(&image, if danger { "menu-danger" } else { "menu-icon" });
    row.pack_start(&image, false, false, 0);
    let text = ui::text(label, if danger { "menu-danger" } else { "menu-label" });
    row.pack_start(&text, true, true, 0);
    item.add(&row);
    item
}

fn copy_text(value: &str) {
    gtk::Clipboard::get(&gdk::SELECTION_CLIPBOARD).set_text(value);
}

#[cfg(not(windows))]
fn terminal_menu(session: &Rc<Session>, event: &gdk::EventButton) {
    let menu = gtk::Menu::new();
    for (label, action) in [("复制", 0), ("粘贴", 1), ("全选", 2), ("查找", 3)] {
        let item = gtk::MenuItem::with_label(label);
        let weak = Rc::downgrade(session);
        item.connect_activate(move |_| {
            if let Some(s) = weak.upgrade()
                && let Some(t) = &s.terminal
            {
                match action {
                    0 => t.copy(),
                    1 => t.paste(),
                    2 => t.select_all(),
                    _ => s.search(),
                }
            }
        });
        menu.append(&item);
    }
    menu.set_attach_widget(Some(&session.page));
    let weak = Rc::downgrade(session);
    menu.connect_deactivate(move |menu| {
        menu.detach();
        if let Some(session) = weak.upgrade() {
            session.focus_later();
        }
    });
    menu.show_all();
    menu.popup_at_pointer(Some(event));
}

fn hbox(spacing: i32) -> gtk::Box {
    gtk::Box::new(gtk::Orientation::Horizontal, spacing)
}
fn vbox(spacing: i32) -> gtk::Box {
    gtk::Box::new(gtk::Orientation::Vertical, spacing)
}

fn shell_button(icon: &str, label: &str) -> gtk::Button {
    let button = ui::lucide_button_sized(icon, label, 16);
    ui::class(&button, "shell-icon");
    button.set_valign(gtk::Align::Center);
    button.set_focus_on_click(false);
    button.set_can_focus(false);
    button
}

fn window_drag_area(window: &gtk::ApplicationWindow, strip: &gtk::Box) -> gtk::EventBox {
    let area = gtk::EventBox::new();
    area.set_visible_window(false);
    area.add(strip);
    ui::attach_window_drag(window.upcast_ref(), &area, true);
    area
}

fn welcome_view() -> (gtk::Overlay, gtk::Button) {
    let view = gtk::Overlay::new();
    let content = vbox(0);
    let logo = ui::mark(44);
    logo.set_halign(gtk::Align::Center);
    logo.set_margin_bottom(12);
    let title = ui::text("Miter", "welcome-title");
    let subtitle = ui::text("SSH 客户端", "welcome-subtitle");
    title.set_xalign(0.5);
    subtitle.set_xalign(0.5);
    content.pack_start(&logo, false, false, 0);
    content.pack_start(&title, false, false, 0);
    content.pack_start(&subtitle, false, false, 0);
    let local = ui::lucide_action("本地终端", "square-terminal", ui::Ink::Current);
    ui::class(&local, "welcome-local");
    local.set_halign(gtk::Align::Center);
    local.set_margin_top(22);
    local.set_tooltip_text(Some("新建本地终端 · Ctrl+Shift+T"));
    content.pack_start(&local, false, false, 0);
    view.add_overlay(&content);
    view.connect_get_child_position(|view, child| {
        let width = view.allocated_width();
        let height = view.allocated_height();
        let w = child.preferred_width().1.min(width);
        let h = child.preferred_height().1.min(height);
        let x = (width * 48 / 100 - w / 2).clamp(0, width - w);
        let y = (height * 45 / 100 - h / 2).clamp(0, height - h);
        Some(gdk::Rectangle::new(x, y, w, h))
    });
    (view, local)
}
