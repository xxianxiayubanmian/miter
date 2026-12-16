//! Docker inventory and container controls for the session dock.
//!
//! The panel reads one daemon-authoritative snapshot at a time and never
//! mutates that snapshot optimistically: every lifecycle command is followed
//! by a fresh inventory read. Lifecycle commands are sent as a literal argv
//! (`exec_args`) and only full container IDs returned by `docker ps --no-trunc`
//! are accepted. Compose project names and working directories are display
//! data only; they are never passed to a shell or a Docker command.
//! Image removal uses one full image ID and does not force removal or prune parents.

use gtk::prelude::*;
use gtk::{glib::Cast, pango};
use serde_json::Value;
use std::{
    cell::{Cell, RefCell},
    collections::{BTreeMap, HashMap, HashSet},
    rc::Rc,
    time::Duration,
};

#[cfg(windows)]
use crate::transport::exec_args_merged;
use crate::transport::{Endpoint, exec, exec_args};
use crate::ui;

use super::{Tool, apply_when_mapped, heading, wire_refresh};

const REFRESH_SECONDS: u32 = 10;
const INVENTORY_TIMEOUT: Duration = Duration::from_secs(20);
const ACTION_TIMEOUT: Duration = Duration::from_secs(60);
const LOG_TIMEOUT: Duration = Duration::from_secs(20);
const STATS_TIMEOUT: Duration = Duration::from_secs(15);

/// Windows resolves the CLI through PATH without a shell; other platforms
/// keep the Unix name so lifecycle argv stays identical to the old path.
fn docker_program(endpoint: &Endpoint) -> &'static str {
    if cfg!(windows) && matches!(endpoint, Endpoint::Local) {
        "docker.exe"
    } else {
        "docker"
    }
}
/// Docker writes container stdout and stderr on two separate streams. The
/// `sh` wrapper only merges those streams; the container ID is passed as a
/// positional argument and is never interpolated into this script.
const LOG_SCRIPT: &str = "exec docker logs --tail 200 -- \"$1\" 2>&1";

const MARKER_DOCKER: &str = "__MISAKI_DOCKER_VERSION__";
const MARKER_COMPOSE: &str = "__MISAKI_COMPOSE_VERSION__";
const MARKER_CONTAINERS: &str = "__MISAKI_CONTAINERS__";
const MARKER_VOLUMES: &str = "__MISAKI_VOLUMES__";
const MARKER_UNUSED: &str = "__MISAKI_UNUSED_VOLUMES__";
const MARKER_IMAGES: &str = "__MISAKI_IMAGES__";
const MARKER_NETWORKS: &str = "__MISAKI_NETWORKS__";

const MARKERS: [&str; 7] = [
    MARKER_DOCKER,
    MARKER_COMPOSE,
    MARKER_CONTAINERS,
    MARKER_VOLUMES,
    MARKER_UNUSED,
    MARKER_IMAGES,
    MARKER_NETWORKS,
];

/// Older daemons may not support the usage filter. Only emit its marker on
/// success: an empty result means every volume is referenced, not unknown.
const INVENTORY_SCRIPT: &str = r#"set -e
printf '__MISAKI_DOCKER_VERSION__\n'
docker version --format '{{.Server.Version}}'
printf '__MISAKI_COMPOSE_VERSION__\n'
docker compose version --short 2>/dev/null || docker-compose version --short 2>/dev/null || true
printf '__MISAKI_CONTAINERS__\n'
docker ps -a --no-trunc --format '{{json .}}'
printf '__MISAKI_VOLUMES__\n'
docker volume ls --format '{{json .}}'
if unused=$(docker volume ls --filter dangling=true --quiet 2>/dev/null); then
    printf '__MISAKI_UNUSED_VOLUMES__\n%s\n' "$unused"
fi
printf '__MISAKI_IMAGES__\n'
docker images --no-trunc --format '{{json .}}'
printf '__MISAKI_NETWORKS__\n'
docker network ls --format '{{json .}}'
"#;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tab {
    Containers,
    Volumes,
    Images,
    Networks,
}

impl Tab {
    const ALL: [Self; 4] = [
        Self::Containers,
        Self::Volumes,
        Self::Images,
        Self::Networks,
    ];

    fn title(self) -> &'static str {
        match self {
            Self::Containers => "容器",
            Self::Volumes => "卷",
            Self::Images => "镜像",
            Self::Networks => "网络",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Action {
    Start,
    Stop,
    Restart,
    Pause,
    Resume,
}

impl Action {
    fn label(self) -> &'static str {
        match self {
            Self::Start => "启动",
            Self::Stop => "停止",
            Self::Restart => "重启",
            Self::Pause => "暂停",
            Self::Resume => "继续",
        }
    }

    fn progress(self) -> &'static str {
        match self {
            Self::Start => "正在启动",
            Self::Stop => "正在停止",
            Self::Restart => "正在重启",
            Self::Pause => "正在暂停",
            Self::Resume => "正在继续",
        }
    }

    fn command(self) -> &'static str {
        match self {
            Self::Start => "start",
            Self::Stop => "stop",
            Self::Restart => "restart",
            Self::Pause => "pause",
            Self::Resume => "unpause",
        }
    }

    fn requires_confirmation(self) -> bool {
        matches!(self, Self::Stop | Self::Restart | Self::Pause)
    }

    fn allows(self, container: &ContainerInfo) -> bool {
        let state = container.state.trim().to_ascii_lowercase();
        match self {
            Self::Start => matches!(state.as_str(), "created" | "exited"),
            Self::Stop | Self::Restart => {
                matches!(state.as_str(), "running" | "paused" | "restarting")
            }
            Self::Pause => state == "running",
            Self::Resume => state == "paused",
        }
    }

    /// Docker's own multi-container commands use exactly these literal
    /// arguments after the validated full IDs.
    fn args(self, ids: &[String]) -> Vec<String> {
        let mut args = Vec::with_capacity(ids.len() + 1);
        args.push(self.command().to_string());
        args.extend(ids.iter().cloned());
        args
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ContainerInfo {
    id: String,
    valid_id: bool,
    name: String,
    image: String,
    state: String,
    status: String,
    ports: String,
    project: Option<String>,
    working_dir: String,
}

impl ContainerInfo {
    fn is_running(&self) -> bool {
        self.state.eq_ignore_ascii_case("running")
    }

    fn is_paused(&self) -> bool {
        self.state.eq_ignore_ascii_case("paused")
    }

    fn tooltip(&self) -> String {
        let mut lines = vec![format!("{} ({})", self.name, self.id)];
        if !self.image.is_empty() {
            lines.push(format!("镜像 {}", self.image));
        }
        if !self.status.is_empty() {
            lines.push(format!("状态 {}", self.status));
        } else if !self.state.is_empty() {
            lines.push(format!("状态 {}", self.state));
        }
        if !self.ports.is_empty() {
            lines.push(format!("端口 {}", self.ports));
        }
        if let Some(project) = &self.project {
            lines.push(format!("Compose 项目 {}", project));
        }
        if !self.working_dir.is_empty() {
            lines.push(format!("项目目录 {}", self.working_dir));
        }
        lines.join("\n")
    }
}

#[derive(Clone, Debug, Default)]
struct StatReply {
    cpu: String,
    memory: String,
    network: String,
    block: String,
    pids: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct VolumeRow {
    name: String,
    driver: String,
    scope: String,
    mountpoint: String,
    unused: Option<bool>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ImageRow {
    repository: String,
    tag: String,
    id: String,
    size: String,
    created: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct NetworkRow {
    id: String,
    name: String,
    driver: String,
    scope: String,
}

#[derive(Debug, PartialEq, Eq)]
struct Snapshot {
    docker_version: String,
    compose_version: Option<String>,
    containers: Vec<ContainerInfo>,
    volumes: Vec<VolumeRow>,
    images: Vec<ImageRow>,
    networks: Vec<NetworkRow>,
}

#[derive(Debug)]
struct GroupView {
    project: String,
    working_dir: String,
    containers: Vec<ContainerInfo>,
}

impl GroupView {
    fn running(&self) -> usize {
        self.containers
            .iter()
            .filter(|container| container.is_running())
            .count()
    }

    fn action_enabled(&self, action: Action) -> bool {
        let mut selected = 0usize;
        for container in &self.containers {
            if action.allows(container) {
                if !container.valid_id {
                    return false;
                }
                selected += 1;
            }
        }
        selected > 0
    }
}

/// The Docker tool pane. Construction is cheap; data is collected on demand
/// while the widget is mapped.
pub(super) struct DockerPane {
    endpoint: Endpoint,
    root: gtk::Box,
    subtitle: gtk::Label,
    refresh_button: gtk::Button,
    tab_buttons: RefCell<Vec<(Tab, gtk::Button, gtk::Label)>>,
    scrolled: gtk::ScrolledWindow,
    body: gtk::Box,
    status: gtk::Label,
    tab: Cell<Tab>,
    snapshot: RefCell<Option<Snapshot>>,
    last_error: RefCell<Option<String>>,
    loading: Cell<bool>,
    op_busy: Cell<bool>,
    dialog_open: Cell<bool>,
    epoch: Cell<u64>,
    expanded: RefCell<HashSet<String>>,
    controls: RefCell<Vec<(gtk::Button, bool)>>,
    scroll_source: RefCell<Option<gtk::glib::SourceId>>,
}

impl DockerPane {
    pub(super) fn new(endpoint: Endpoint) -> Rc<Self> {
        let root = gtk::Box::new(gtk::Orientation::Vertical, 8);
        ui::class(&root, "tool-panel");
        ui::class(&root, "docker-panel");
        ui::bounds(&root, 14, 14, 6);
        let (header, subtitle, refresh_button) = heading(Tool::Docker, "读取中…");
        root.pack_start(&header, false, false, 0);

        let tabs = gtk::Box::new(gtk::Orientation::Horizontal, 4);
        ui::class(&tabs, "tool-tabs");
        let tabs_scroll =
            gtk::ScrolledWindow::new(None::<&gtk::Adjustment>, None::<&gtk::Adjustment>);
        tabs_scroll.set_policy(gtk::PolicyType::Automatic, gtk::PolicyType::Never);
        tabs_scroll.set_overlay_scrolling(true);
        tabs_scroll.set_propagate_natural_width(false);
        tabs_scroll.set_min_content_width(0);
        tabs_scroll.add(&tabs);
        let mut tab_buttons = Vec::new();
        for tab in Tab::ALL {
            let button = gtk::Button::new();
            button.set_focus_on_click(false);
            ui::class(&button, "tool-chip");
            button.set_tooltip_text(Some(&format!("显示{}", tab.title())));
            if let Some(accessible) = button.accessible() {
                accessible.set_name(&format!("{}标签页", tab.title()));
            }
            let content = gtk::Box::new(gtk::Orientation::Horizontal, 5);
            content.set_halign(gtk::Align::Center);
            let name = gtk::Label::new(Some(tab.title()));
            name.set_xalign(0.0);
            let count = gtk::Label::new(Some("—"));
            ui::class(&count, "docker-count");
            content.pack_start(&name, false, false, 0);
            content.pack_start(&count, false, false, 0);
            button.add(&content);
            tabs.pack_start(&button, true, true, 0);
            tab_buttons.push((tab, button, count));
        }
        root.pack_start(&tabs_scroll, false, false, 0);

        let body = gtk::Box::new(gtk::Orientation::Vertical, 6);
        ui::bounds(&body, 6, 0, 8);
        let scrolled = ui::scrolled();
        scrolled.add(&body);
        root.pack_start(&scrolled, true, true, 0);

        let status = ui::text("尚未读取 Docker 数据。", "tool-secondary");
        status.set_no_show_all(true);
        status.set_line_wrap(true);
        status.set_max_width_chars(58);
        ui::bounds(&status, 2, 2, 0);
        root.pack_start(&status, false, false, 0);

        let pane = Rc::new(Self {
            endpoint,
            root,
            subtitle,
            refresh_button,
            tab_buttons: RefCell::new(tab_buttons),
            scrolled,
            body,
            status,
            tab: Cell::new(Tab::Containers),
            snapshot: RefCell::new(None),
            last_error: RefCell::new(None),
            loading: Cell::new(false),
            op_busy: Cell::new(false),
            dialog_open: Cell::new(false),
            epoch: Cell::new(0),
            expanded: RefCell::new(HashSet::new()),
            controls: RefCell::new(Vec::new()),
            scroll_source: RefCell::new(None),
        });

        pane.wire_tabs();
        pane.render();
        wire_refresh(
            &pane,
            &pane.root,
            &pane.refresh_button,
            REFRESH_SECONDS,
            Self::refresh,
        );
        // The dock mounts the pane with `show`, not `show_all`.
        pane.root.show_all();
        pane
    }

    pub(super) fn widget(&self) -> &gtk::Box {
        &self.root
    }

    /// Refresh entry point used by the shared header button and the mapped
    /// timer. A refresh never overlaps a lifecycle command.
    pub(super) fn refresh(self: &Rc<Self>) {
        if self.root.is_mapped() {
            self.request_refresh();
        }
    }

    fn wire_tabs(self: &Rc<Self>) {
        let buttons = self.tab_buttons.borrow().clone();
        for (tab, button, _) in buttons {
            let weak = Rc::downgrade(self);
            button.connect_clicked(move |_| {
                if let Some(pane) = weak.upgrade() {
                    if pane.tab.get() == tab {
                        return;
                    }
                    pane.tab.set(tab);
                    pane.scrolled.vadjustment().set_value(0.0);
                    pane.render_tab_styles();
                    pane.render_body();
                }
            });
        }
    }

    fn request_refresh(self: &Rc<Self>) {
        if self.loading.get() || self.op_busy.get() || self.dialog_open.get() {
            return;
        }

        self.loading.set(true);
        self.refresh_button.set_sensitive(false);
        self.update_controls();
        if self.snapshot.borrow().is_none() {
            self.subtitle.set_text("正在读取 Docker 数据…");
        }

        let endpoint = self.endpoint.clone();
        let weak = Rc::downgrade(self);
        ui::background_work(
            move || collect_snapshot(&endpoint),
            move |result| {
                if let Some(pane) = weak.upgrade() {
                    apply_when_mapped(&pane, &pane.root, result, Self::apply_snapshot);
                }
            },
        );
    }

    fn apply_snapshot(self: &Rc<Self>, result: ui::TaskResult<Snapshot>) {
        self.loading.set(false);
        self.refresh_button.set_sensitive(true);
        match result {
            Ok(snapshot) => {
                let changed = self.snapshot.borrow().as_ref() != Some(&snapshot);
                if changed {
                    self.snapshot.replace(Some(snapshot));
                    self.last_error.take();
                    self.epoch.set(self.epoch.get() + 1);
                    self.render();
                } else {
                    self.render_subtitle();
                    self.update_controls();
                }
                self.subtitle.set_tooltip_text(Some(&self.summary_text()));
                self.status.hide();
            }
            Err(error) => {
                let detail = clean_error(&error);
                let changed = self.snapshot.take().is_some()
                    || self.last_error.borrow().as_deref() != Some(&detail);
                if changed {
                    self.last_error.replace(Some(detail.clone()));
                    self.epoch.set(self.epoch.get() + 1);
                    self.render();
                } else {
                    self.render_subtitle();
                }
                self.subtitle.set_tooltip_text(None);
                self.set_status(format!("读取失败：{detail}"), true);
            }
        }
    }

    fn summary_text(&self) -> String {
        let snapshot = self.snapshot.borrow();
        let Some(snapshot) = snapshot.as_ref() else {
            return "没有可用的 Docker 数据。".to_string();
        };
        format!(
            "已更新 {} 个容器 · {} 个卷 · {} 个镜像 · {} 个网络 · {}",
            snapshot.containers.len(),
            snapshot.volumes.len(),
            snapshot.images.len(),
            snapshot.networks.len(),
            source_label(&self.endpoint)
        )
    }

    fn endpoint_problem(&self) -> Option<String> {
        match &self.endpoint {
            Endpoint::Unavailable => Some("当前会话不可用，无法读取 Docker 数据。".to_string()),
            Endpoint::Ftp(_) => Some("FTP 会话不支持 Docker 监控。".to_string()),
            _ => None,
        }
    }

    fn render(self: &Rc<Self>) {
        self.render_subtitle();
        self.render_tab_styles();
        self.render_body();
    }

    fn render_subtitle(&self) {
        let text = {
            let snapshot = self.snapshot.borrow();
            match snapshot.as_ref() {
                Some(snapshot) => Some(subtitle_text(snapshot)),
                None if self.last_error.borrow().is_some() => Some("Docker 不可用".to_string()),
                None => None,
            }
        };
        if let Some(text) = text {
            self.subtitle.set_text(&text);
        }
    }

    fn render_tab_styles(&self) {
        let counts = {
            let snapshot = self.snapshot.borrow();
            snapshot.as_ref().map(|snapshot| {
                [
                    Some(snapshot.containers.len()),
                    Some(snapshot.volumes.len()),
                    Some(snapshot.images.len()),
                    Some(snapshot.networks.len()),
                ]
            })
        };
        let counts = counts.unwrap_or([None; 4]);
        let index = match self.tab.get() {
            Tab::Containers => 0,
            Tab::Volumes => 1,
            Tab::Images => 2,
            Tab::Networks => 3,
        };
        for (position, (_tab, button, count_label)) in self.tab_buttons.borrow().iter().enumerate()
        {
            match counts[position] {
                Some(count) => count_label.set_text(&count.to_string()),
                None => count_label.set_text("—"),
            }
            let context = button.style_context();
            if position == index {
                context.add_class("active");
            } else {
                context.remove_class("active");
            }
        }
    }

    fn render_body(self: &Rc<Self>) {
        if let Some(source) = self.scroll_source.borrow_mut().take() {
            source.remove();
        }
        let scroll_position = self.scrolled.vadjustment().value();
        for child in self.body.children() {
            self.body.remove(&child);
        }
        self.controls.borrow_mut().clear();

        let error = self.last_error.borrow().clone();
        if let Some(error) = error {
            self.add_empty(&error);
        } else {
            let snapshot = self.snapshot.borrow();
            if let Some(snapshot) = snapshot.as_ref() {
                match self.tab.get() {
                    Tab::Containers => self.render_containers(snapshot),
                    Tab::Volumes => self.render_volumes(snapshot),
                    Tab::Images => self.render_images(snapshot),
                    Tab::Networks => self.render_networks(snapshot),
                }
            } else {
                self.add_empty("尚未读取 Docker 数据。");
            }
        }
        self.body.show_all();
        self.restore_scroll(scroll_position);
    }

    fn restore_scroll(self: &Rc<Self>, position: f64) {
        if position <= 0.0 {
            return;
        }
        let weak = Rc::downgrade(self);
        // The adjustment's upper bound is only correct after GTK has laid out
        // the rebuilt rows.
        let source = gtk::glib::timeout_add_local_once(Duration::from_millis(20), move || {
            if let Some(pane) = weak.upgrade() {
                pane.scroll_source.take();
                pane.scrolled.vadjustment().set_value(position);
            }
        });
        self.scroll_source.replace(Some(source));
    }

    fn render_containers(self: &Rc<Self>, snapshot: &Snapshot) {
        if snapshot.containers.is_empty() {
            self.add_empty("Docker 已连接，但当前没有容器。");
            return;
        }

        let (groups, standalone) = group_views(&snapshot.containers);
        let epoch = self.epoch.get();
        for group in groups {
            self.add_group(&group, epoch);
        }

        if !standalone.is_empty() {
            let title_row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
            title_row.pack_start(&ui::lucide("boxes", 13, ui::Ink::Muted), false, false, 0);
            let title = ui::text("独立容器", "tool-secondary");
            title_row.add(&title);
            title_row.set_margin_top(8);
            title_row.set_margin_start(2);
            self.body.pack_start(&title_row, false, false, 0);
            let card = gtk::Box::new(gtk::Orientation::Vertical, 2);
            ui::class(&card, "tool-card");
            card.set_margin_bottom(2);
            for container in standalone {
                let row = self.container_row(&container, false, epoch);
                card.pack_start(&row, false, false, 0);
            }
            self.body.pack_start(&card, false, false, 0);
        }
    }

    fn add_group(self: &Rc<Self>, group: &GroupView, epoch: u64) {
        let card = gtk::Box::new(gtk::Orientation::Vertical, 2);
        ui::class(&card, "tool-card");
        card.set_margin_bottom(2);

        let head = gtk::Box::new(gtk::Orientation::Horizontal, 5);
        ui::bounds(&head, 10, 12, 4);
        let expanded = self.expanded.borrow().contains(&group.project);

        let toggle = ui::icon_button(
            if expanded {
                "pan-down-symbolic"
            } else {
                "pan-end-symbolic"
            },
            if expanded {
                "折叠分组"
            } else {
                "展开分组"
            },
        );
        let weak = Rc::downgrade(self);
        let project = group.project.clone();
        toggle.connect_clicked(move |_| {
            if let Some(pane) = weak.upgrade() {
                pane.toggle_group(&project);
            }
        });
        head.pack_start(&toggle, false, false, 0);

        let info = gtk::Box::new(gtk::Orientation::Vertical, 0);
        info.set_hexpand(true);

        let title_line = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        title_line.pack_start(&ui::lucide("boxes", 13, ui::Ink::Muted), false, false, 0);
        let name_label = ellipsized(&group.project, "tool-title", 22);
        name_label.set_tooltip_text(Some(&group.project));
        let count = gtk::Label::new(Some(&format!(
            "{}/{}",
            group.running(),
            group.containers.len()
        )));
        count.set_xalign(0.0);
        ui::class(&count, "tool-secondary");
        count.set_tooltip_text(Some("运行中 / 容器总数"));
        title_line.pack_start(&name_label, false, true, 0);
        title_line.pack_start(&count, false, false, 0);
        info.pack_start(&title_line, false, false, 0);

        if !group.working_dir.is_empty() {
            let directory = ellipsized(&group.working_dir, "tool-secondary", 34);
            directory.set_tooltip_text(Some(&group.working_dir));
            info.pack_start(&directory, false, false, 0);
        }
        head.pack_start(&info, true, true, 0);

        let actions = gtk::Box::new(gtk::Orientation::Horizontal, 1);
        let start_enabled = group.action_enabled(Action::Start);
        let start = ui::lucide_button(
            "play",
            if start_enabled {
                "启动分组内已停止容器"
            } else {
                "分组内没有可启动的有效容器"
            },
        );
        let weak = Rc::downgrade(self);
        let project = group.project.clone();
        start.connect_clicked(move |_| {
            if let Some(pane) = weak.upgrade() {
                pane.perform_group_action(&project, Action::Start, epoch);
            }
        });
        self.track(&start, start_enabled);
        actions.pack_start(&start, false, false, 0);

        let restart_enabled = group.action_enabled(Action::Restart);
        let restart = ui::lucide_button(
            "rotate-cw",
            if restart_enabled {
                "重启分组内容器"
            } else {
                "分组内没有可重启的有效容器"
            },
        );
        let weak = Rc::downgrade(self);
        let project = group.project.clone();
        restart.connect_clicked(move |_| {
            if let Some(pane) = weak.upgrade() {
                pane.perform_group_action(&project, Action::Restart, epoch);
            }
        });
        self.track(&restart, restart_enabled);
        actions.pack_start(&restart, false, false, 0);

        let more = ui::icon_button("view-more-symbolic", "分组操作");
        let weak = Rc::downgrade(self);
        let project = group.project.clone();
        more.connect_clicked(move |button| {
            if let Some(pane) = weak.upgrade() {
                pane.show_group_menu(button, &project, epoch);
            }
        });
        self.track(&more, true);
        actions.pack_start(&more, false, false, 0);
        head.pack_end(&actions, false, false, 0);

        card.pack_start(&head, false, false, 0);
        if expanded {
            for container in &group.containers {
                let row = self.container_row(container, true, epoch);
                card.pack_start(&row, false, false, 0);
            }
        }
        self.body.pack_start(&card, false, false, 0);
    }

    fn container_row(
        self: &Rc<Self>,
        container: &ContainerInfo,
        nested: bool,
        epoch: u64,
    ) -> gtk::Box {
        let row = gtk::Box::new(gtk::Orientation::Horizontal, 7);
        ui::class(&row, "tool-row");
        ui::bounds(&row, 5, 8, 5);
        if nested {
            row.set_margin_start(12);
        }

        let ink = if container.is_running() {
            ui::Ink::Accent
        } else if container.is_paused() {
            ui::Ink::Info
        } else {
            ui::Ink::Muted
        };
        let state_icon = ui::lucide("container", 15, ink);
        state_icon.set_tooltip_text(Some(if container.is_running() {
            "运行中"
        } else if container.is_paused() {
            "已暂停"
        } else {
            "未运行"
        }));
        row.pack_start(&state_icon, false, false, 0);

        let info = gtk::Box::new(gtk::Orientation::Vertical, 0);
        info.set_hexpand(true);
        let name = ellipsized(&container.name, "tool-title", 26);
        info.pack_start(&name, false, false, 0);

        let secondary = if container.image.is_empty() {
            container.state.clone()
        } else if container.is_running() {
            container.image.clone()
        } else if container.state.is_empty() {
            container.image.clone()
        } else {
            format!("{} · {}", container.image, container.state)
        };
        let meta = ellipsized(&secondary, "tool-secondary", 30);
        info.pack_start(&meta, false, false, 0);
        row.pack_start(&info, true, true, 0);

        let actions = gtk::Box::new(gtk::Orientation::Horizontal, 1);
        let start_enabled = container.valid_id && Action::Start.allows(container);
        let start = ui::lucide_button(
            "play",
            if !container.valid_id {
                "容器 ID 不完整，已禁用操作"
            } else if start_enabled {
                "启动容器"
            } else {
                "容器已在运行"
            },
        );
        let weak = Rc::downgrade(self);
        let id = container.id.clone();
        start.connect_clicked(move |_| {
            if let Some(pane) = weak.upgrade() {
                pane.perform(Action::Start, vec![id.clone()], None, epoch);
            }
        });
        self.track(&start, start_enabled);
        actions.pack_start(&start, false, false, 0);

        let restart_enabled = container.valid_id && Action::Restart.allows(container);
        let restart = ui::lucide_button(
            "rotate-cw",
            if !container.valid_id {
                "容器 ID 不完整，已禁用操作"
            } else if restart_enabled {
                "重启容器"
            } else {
                "容器未运行"
            },
        );
        let weak = Rc::downgrade(self);
        let id = container.id.clone();
        restart.connect_clicked(move |_| {
            if let Some(pane) = weak.upgrade() {
                pane.perform(Action::Restart, vec![id.clone()], None, epoch);
            }
        });
        self.track(&restart, restart_enabled);
        actions.pack_start(&restart, false, false, 0);

        let more = ui::icon_button(
            "view-more-symbolic",
            if container.valid_id {
                "更多容器操作"
            } else {
                "容器 ID 不完整，已禁用操作"
            },
        );
        let weak = Rc::downgrade(self);
        let id = container.id.clone();
        more.connect_clicked(move |button| {
            if let Some(pane) = weak.upgrade() {
                pane.show_container_menu(button, &id, epoch);
            }
        });
        self.track(&more, container.valid_id);
        actions.pack_start(&more, false, false, 0);
        row.pack_end(&actions, false, false, 0);

        row.set_tooltip_text(Some(&container.tooltip()));
        row
    }

    fn render_volumes(&self, snapshot: &Snapshot) {
        if snapshot.volumes.is_empty() {
            self.add_empty("当前没有 Docker 卷。");
            return;
        }
        for (unused, title) in [
            (Some(false), "IN USE"),
            (Some(true), "UNUSED"),
            (None, "卷"),
        ] {
            let volumes = snapshot.volumes.iter().filter(|v| v.unused == unused);
            let count = volumes.clone().count();
            if count == 0 {
                continue;
            }
            let header = gtk::Box::new(gtk::Orientation::Horizontal, 8);
            ui::class(&header, "volume-heading");
            header.add(&ui::text(title, "tool-secondary"));
            header.add(&ui::text(&count.to_string(), "docker-count"));
            self.body.add(&header);
            for volume in volumes {
                self.body.add(&volume_row(volume));
            }
        }
    }

    fn render_images(self: &Rc<Self>, snapshot: &Snapshot) {
        if snapshot.images.is_empty() {
            self.add_empty("当前没有 Docker 镜像。");
            return;
        }
        let epoch = self.epoch.get();
        for image in &snapshot.images {
            let title = image_title(image);
            let id = short_id(&image.id);
            let secondary =
                join_fields(&[id.as_str(), image.size.as_str(), image.created.as_str()]);
            let remove = ui::lucide_button("trash-2", &format!("删除镜像 {title}"));
            ui::class(&remove, "danger");
            let enabled = image_remove_args(&image.id).is_some();
            self.track(&remove, enabled);
            self.inventory_row(&title, &secondary, Some(&remove));
            if enabled {
                let id = image.id.clone();
                let weak = Rc::downgrade(self);
                remove.connect_clicked(move |_| {
                    if let Some(pane) = weak.upgrade() {
                        pane.remove_image(&id, &title, epoch);
                    }
                });
            } else {
                remove.set_tooltip_text(Some("镜像 ID 不完整，已禁用删除"));
            }
        }
    }

    fn render_networks(&self, snapshot: &Snapshot) {
        if snapshot.networks.is_empty() {
            self.add_empty("当前没有 Docker 网络。");
            return;
        }
        for network in &snapshot.networks {
            let secondary = join_fields(&[network.driver.as_str(), network.scope.as_str()]);
            let row = self.inventory_row(&network.name, &secondary, None);
            if !network.id.is_empty() {
                row.set_tooltip_text(Some(&network.id));
            }
        }
    }

    fn inventory_row(
        &self,
        title: &str,
        secondary: &str,
        action: Option<&gtk::Button>,
    ) -> gtk::Box {
        let info = gtk::Box::new(gtk::Orientation::Vertical, 0);
        let title = ellipsized(title, "tool-title", 32);
        info.pack_start(&title, false, false, 0);
        if !secondary.is_empty() {
            let meta = ellipsized(secondary, "tool-secondary", 38);
            info.pack_start(&meta, false, false, 0);
        }
        let row = if let Some(action) = action {
            let row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
            action.set_valign(gtk::Align::Center);
            row.pack_start(&info, true, true, 0);
            row.pack_end(action, false, false, 0);
            row
        } else {
            info
        };
        ui::class(&row, "tool-row");
        ui::bounds(&row, 3, 4, 3);
        self.body.pack_start(&row, false, false, 0);
        row
    }

    fn add_empty(&self, message: &str) {
        let label = ui::text(message, "tool-empty");
        label.set_line_wrap(true);
        label.set_max_width_chars(46);
        label.set_margin_top(6);
        self.body.pack_start(&label, false, false, 0);
    }

    fn toggle_group(self: &Rc<Self>, project: &str) {
        let mut expanded = self.expanded.borrow_mut();
        if !expanded.remove(project) {
            expanded.insert(project.to_string());
        }
        drop(expanded);
        self.render_body();
    }

    fn track(&self, button: &gtk::Button, enabled: bool) {
        button.set_sensitive(enabled && !self.busy());
        self.controls.borrow_mut().push((button.clone(), enabled));
    }

    fn busy(&self) -> bool {
        self.loading.get() || self.op_busy.get()
    }

    fn update_controls(&self) {
        let busy = self.busy();
        for (button, enabled) in self.controls.borrow().iter() {
            button.set_sensitive(*enabled && !busy);
        }
    }

    fn set_status(&self, text: impl Into<String>, error: bool) {
        self.status.set_text(&text.into());
        self.status.show();
        let context = self.status.style_context();
        context.remove_class("danger");
        context.remove_class("tool-good");
        if error {
            context.add_class("danger");
        }
    }
}

// ---------------------------------------------------------------------------
// Snapshot collection and parsing
// ---------------------------------------------------------------------------

#[cfg(windows)]
fn collect_snapshot(endpoint: &Endpoint) -> ui::TaskResult<Snapshot> {
    if matches!(endpoint, Endpoint::Local) {
        return collect_snapshot_windows(endpoint);
    }
    let output = exec(endpoint, INVENTORY_SCRIPT, INVENTORY_TIMEOUT)?;
    parse_snapshot(&output)
}

#[cfg(not(windows))]
fn collect_snapshot(endpoint: &Endpoint) -> ui::TaskResult<Snapshot> {
    let output = exec(endpoint, INVENTORY_SCRIPT, INVENTORY_TIMEOUT)?;
    parse_snapshot(&output)
}

/// Windows has no `sh`, so every inventory section is a literal `docker.exe`
/// argv call assembled into the same marker format `parse_snapshot` expects.
#[cfg(windows)]
fn collect_snapshot_windows(endpoint: &Endpoint) -> ui::TaskResult<Snapshot> {
    let docker_version = exec_args(
        endpoint,
        "docker.exe",
        &["version", "--format", "{{.Server.Version}}"],
        INVENTORY_TIMEOUT,
    )
    .map(|output| first_line(&output))
    .unwrap_or_default();
    if docker_version.is_empty() {
        anyhow::bail!(
            "未检测到 Docker 数据：Docker 可能未安装、守护进程未运行，或当前用户无权访问。"
        );
    }

    let compose_version = exec_args(
        endpoint,
        "docker.exe",
        &["compose", "version", "--short"],
        INVENTORY_TIMEOUT,
    )
    .or_else(|_| {
        exec_args(
            endpoint,
            "docker-compose.exe",
            &["version", "--short"],
            INVENTORY_TIMEOUT,
        )
    })
    .map(|output| first_version_line(&output))
    .ok()
    .filter(|version| !version.is_empty());

    let containers = parse_json_lines(&docker_section(
        endpoint,
        &["ps", "-a", "--no-trunc", "--format", "{{json .}}"],
    )?)
    .iter()
    .filter_map(parse_container)
    .collect();
    let volume_list = docker_section(endpoint, &["volume", "ls", "--format", "{{json .}}"])?;
    let unused = docker_section(
        endpoint,
        &["volume", "ls", "--filter", "dangling=true", "--quiet"],
    )
    .ok();
    let volumes = parse_volumes(&volume_list, unused.as_deref());
    let images = parse_json_lines(&docker_section(
        endpoint,
        &["images", "--no-trunc", "--format", "{{json .}}"],
    )?)
    .iter()
    .filter_map(parse_image)
    .collect();
    let networks = parse_json_lines(&docker_section(
        endpoint,
        &["network", "ls", "--format", "{{json .}}"],
    )?)
    .iter()
    .filter_map(parse_network)
    .collect();

    Ok(Snapshot {
        docker_version,
        compose_version,
        containers,
        volumes,
        images,
        networks,
    })
}

#[cfg(windows)]
fn docker_section(endpoint: &Endpoint, args: &[&str]) -> ui::TaskResult<String> {
    let output = exec_args(endpoint, "docker.exe", args, INVENTORY_TIMEOUT)?;
    if output.trim_end().ends_with("[输出已截断]") {
        anyhow::bail!("Docker 清单不完整，已停止显示和控制容器。");
    }
    Ok(output)
}

fn parse_snapshot(source: &str) -> anyhow::Result<Snapshot> {
    anyhow::ensure!(
        !source.ends_with("\n[输出已截断]"),
        "Docker 清单不完整，已停止显示和控制容器。"
    );
    let sections = split_sections(source);
    let docker_version = first_line(
        sections
            .get(MARKER_DOCKER)
            .map(String::as_str)
            .unwrap_or(""),
    );
    if docker_version.is_empty() {
        anyhow::bail!(
            "未检测到 Docker 数据：Docker 可能未安装、守护进程未运行，或当前用户无权访问。"
        );
    }
    let compose_version = {
        let text = first_version_line(
            sections
                .get(MARKER_COMPOSE)
                .map(String::as_str)
                .unwrap_or(""),
        );
        if text.is_empty() { None } else { Some(text) }
    };

    let containers = parse_json_lines(section_text(&sections, MARKER_CONTAINERS))
        .iter()
        .filter_map(parse_container)
        .collect();
    let volumes = parse_volumes(
        section_text(&sections, MARKER_VOLUMES),
        sections.get(MARKER_UNUSED).map(String::as_str),
    );
    let images = parse_json_lines(section_text(&sections, MARKER_IMAGES))
        .iter()
        .filter_map(parse_image)
        .collect();
    let networks = parse_json_lines(section_text(&sections, MARKER_NETWORKS))
        .iter()
        .filter_map(parse_network)
        .collect();

    Ok(Snapshot {
        docker_version,
        compose_version,
        containers,
        volumes,
        images,
        networks,
    })
}

fn split_sections(source: &str) -> HashMap<&'static str, String> {
    let mut sections = HashMap::new();
    let mut current: Option<&'static str> = None;
    for line in source.lines() {
        let trimmed = line.trim();
        if let Some(marker) = MARKERS.iter().find(|marker| **marker == trimmed) {
            current = Some(*marker);
            sections.entry(*marker).or_insert_with(String::new);
            continue;
        }
        if let Some(marker) = current
            && !trimmed.is_empty()
        {
            if let Some(section) = sections.get_mut(marker) {
                if !section.is_empty() {
                    section.push('\n');
                }
                section.push_str(line);
            }
        }
    }
    sections
}

fn section_text<'a>(sections: &'a HashMap<&'static str, String>, marker: &str) -> &'a str {
    sections.get(marker).map(String::as_str).unwrap_or("")
}

fn first_line(source: &str) -> String {
    source
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("")
        .to_string()
}

/// Compose failures are suppressed on stderr, but an older CLI can still print
/// a help or error sentence to stdout. Only a version-shaped token counts.
fn first_version_line(source: &str) -> String {
    source
        .lines()
        .map(str::trim)
        .find(|line| {
            let token = line.strip_prefix('v').unwrap_or(line);
            token
                .chars()
                .next()
                .is_some_and(|first| first.is_ascii_digit())
                && token
                    .chars()
                    .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '-' | '+' | '_'))
        })
        .unwrap_or("")
        .to_string()
}

fn parse_container(value: &Value) -> Option<ContainerInfo> {
    let id = text_field(value, "ID");
    if id.is_empty() {
        return None;
    }
    let names = text_field(value, "Names");
    let name = names
        .split(',')
        .next()
        .unwrap_or_default()
        .trim()
        .trim_start_matches('/')
        .to_string();
    let name = if name.is_empty() { id.clone() } else { name };
    let labels = parse_labels(&text_field(value, "Labels"));
    let project = labels
        .get("com.docker.compose.project")
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
        .map(str::to_string);
    let working_dir = compose_working_dir(&labels);

    Some(ContainerInfo {
        valid_id: is_full_container_id(&id),
        id,
        name,
        image: text_field(value, "Image"),
        state: text_field(value, "State"),
        status: text_field(value, "Status"),
        ports: text_field(value, "Ports"),
        project,
        working_dir,
    })
}

fn compose_working_dir(labels: &HashMap<String, String>) -> String {
    if let Some(directory) = labels
        .get("com.docker.compose.project.working_dir")
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
    {
        return directory.to_string();
    }
    labels
        .get("com.docker.compose.project.config_files")
        .and_then(|value| value.split(',').next())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .and_then(|config| std::path::Path::new(config).parent())
        .map(|parent| parent.to_string_lossy().into_owned())
        .unwrap_or_default()
}

fn parse_volumes(source: &str, unused: Option<&str>) -> Vec<VolumeRow> {
    let unused = unused.map(|names| names.lines().map(str::trim).collect::<HashSet<_>>());
    parse_json_lines(source)
        .iter()
        .filter_map(|value| {
            let name = text_field(value, "Name");
            if name.is_empty() {
                return None;
            }
            Some(VolumeRow {
                unused: unused.as_ref().map(|names| names.contains(name.as_str())),
                name,
                driver: text_field(value, "Driver"),
                scope: text_field(value, "Scope"),
                mountpoint: text_field(value, "Mountpoint"),
            })
        })
        .collect()
}

fn parse_image(value: &Value) -> Option<ImageRow> {
    let repository = text_field(value, "Repository");
    let id = text_field(value, "ID");
    if repository.is_empty() && id.is_empty() {
        return None;
    }
    Some(ImageRow {
        repository,
        tag: text_field(value, "Tag"),
        id,
        size: text_field(value, "Size"),
        created: text_field(value, "CreatedAt"),
    })
}

fn parse_network(value: &Value) -> Option<NetworkRow> {
    let name = text_field(value, "Name");
    if name.is_empty() {
        return None;
    }
    Some(NetworkRow {
        id: text_field(value, "ID"),
        name,
        driver: text_field(value, "Driver"),
        scope: text_field(value, "Scope"),
    })
}

fn parse_json_lines(source: &str) -> Vec<Value> {
    source
        .lines()
        .filter_map(|line| {
            let line = line.trim();
            if !line.starts_with('{') {
                return None;
            }
            serde_json::from_str(line).ok()
        })
        .collect()
}

/// Docker's `Labels` field is `key=value,key=value`. Config-file label values
/// can themselves contain commas, so a fragment without `=` is folded back
/// into the previous value instead of being mistaken for a new label.
fn parse_labels(source: &str) -> HashMap<String, String> {
    let mut pairs: Vec<(String, String)> = Vec::new();
    for part in source.split(',') {
        if let Some((key, value)) = part.split_once('=') {
            let key = key.trim();
            if !key.is_empty() {
                pairs.push((key.to_string(), value.trim().to_string()));
            }
        } else if let Some((_, value)) = pairs.last_mut()
            && !part.trim().is_empty()
        {
            value.push(',');
            value.push_str(part.trim());
        }
    }
    pairs.into_iter().collect()
}

fn text_field(value: &Value, key: &str) -> String {
    value
        .get(key)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_string()
}

fn group_views(containers: &[ContainerInfo]) -> (Vec<GroupView>, Vec<ContainerInfo>) {
    let mut groups: BTreeMap<String, GroupView> = BTreeMap::new();
    let mut standalone = Vec::new();
    for container in containers {
        match &container.project {
            Some(project) => {
                let group = groups.entry(project.clone()).or_insert_with(|| GroupView {
                    project: project.clone(),
                    working_dir: String::new(),
                    containers: Vec::new(),
                });
                if group.working_dir.is_empty() && !container.working_dir.is_empty() {
                    group.working_dir = container.working_dir.clone();
                }
                group.containers.push(container.clone());
            }
            None => standalone.push(container.clone()),
        }
    }
    (groups.into_values().collect(), standalone)
}

fn is_full_container_id(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn image_remove_args(id: &str) -> Option<[&str; 5]> {
    let hash = id.strip_prefix("sha256:").unwrap_or(id);
    if hash.len() != 64
        || !hash
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return None;
    }
    Some(["image", "rm", "--no-prune", "--", id])
}

fn verified_affected(output: &str, ids: &[String], names: &[String]) -> usize {
    let ids: HashSet<&str> = ids.iter().map(String::as_str).collect();
    let names: HashSet<&str> = names.iter().map(String::as_str).collect();
    let mut count = 0usize;
    for line in output
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
    {
        let name = line.trim_start_matches('/');
        if ids.contains(line) || names.contains(name) {
            count += 1;
        }
    }
    count.min(ids.len())
}

fn log_args(id: &str) -> [&str; 4] {
    ["-c", LOG_SCRIPT, "misaki-docker-logs", id]
}

fn parse_stat_reply(output: &str) -> Option<StatReply> {
    let line = output
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())?;
    let fields: Vec<&str> = line.split('|').map(str::trim).collect();
    if fields.len() < 5 {
        return None;
    }
    Some(StatReply {
        cpu: fields[0].to_string(),
        memory: fields[1].to_string(),
        network: fields[2].to_string(),
        block: fields[3].to_string(),
        pids: fields[4].to_string(),
    })
}

// ---------------------------------------------------------------------------
// Lifecycle operations
// ---------------------------------------------------------------------------

impl DockerPane {
    fn snapshot_is_current(&self, epoch: u64) -> bool {
        if !self.root.is_mapped() {
            return false;
        }
        if self.loading.get() {
            self.set_status("正在刷新 Docker 数据，请稍后重试。", false);
            return false;
        }
        if self.op_busy.get() {
            self.set_status("已有 Docker 操作正在进行，请等待完成。", false);
            return false;
        }
        if self.epoch.get() != epoch {
            self.set_status("Docker 列表已刷新，操作已取消。请重新选择。", true);
            return false;
        }
        if self.snapshot.borrow().is_none() {
            self.set_status("当前没有可用的 Docker 列表数据。", true);
            return false;
        }
        true
    }

    fn remove_image(self: &Rc<Self>, id: &str, title: &str, epoch: u64) {
        // The row's ID and label are from this exact inventory generation.
        if !self.snapshot_is_current(epoch) || self.tab.get() != Tab::Images {
            return;
        }
        let Some(window) = self.app_window() else {
            return;
        };
        let body = format!(
            "位置：当前会话的{} Docker\n镜像：{title}\nID：{id}\n\n删除不可撤销。不会强制删除、清理其他镜像或删除容器、卷、网络。",
            source_label(&self.endpoint)
        );
        self.dialog_open.set(true);
        let accepted = ui::confirm(&window, "删除 Docker 镜像？", &body);
        self.dialog_open.set(false);
        if !accepted || self.tab.get() != Tab::Images || !self.snapshot_is_current(epoch) {
            return;
        }

        self.op_busy.set(true);
        self.refresh_button.set_sensitive(false);
        self.update_controls();
        self.set_status(format!("正在删除镜像 {title}…"), false);
        let endpoint = self.endpoint.clone();
        let id = id.to_owned();
        let weak = Rc::downgrade(self);
        ui::background_work(
            move || {
                let args = image_remove_args(&id)
                    .ok_or_else(|| anyhow::anyhow!("镜像 ID 不完整，已拒绝删除。"))?;
                exec_args(&endpoint, docker_program(&endpoint), &args, ACTION_TIMEOUT).map(|_| ())
            },
            move |result| {
                let Some(pane) = weak.upgrade() else {
                    return;
                };
                pane.op_busy.set(false);
                pane.request_refresh();
                match result {
                    Ok(()) => pane.set_status("删除命令已完成，正在刷新镜像列表…", false),
                    Err(error) => {
                        let detail = clean_error(&error);
                        pane.set_status(format!("删除镜像失败：{detail}"), true);
                        if let Some(window) = pane.app_window() {
                            ui::message(
                                &window,
                                "Docker 镜像删除失败",
                                &detail,
                                gtk::MessageType::Error,
                            );
                        }
                    }
                }
            },
        );
    }

    fn verify_targets(
        &self,
        ids: &[String],
        action: Action,
    ) -> Result<Vec<(String, String)>, String> {
        let snapshot = self.snapshot.borrow();
        let snapshot = snapshot
            .as_ref()
            .ok_or_else(|| "容器列表尚未加载。".to_string())?;
        let mut targets = Vec::with_capacity(ids.len());
        for id in ids {
            let container = snapshot
                .containers
                .iter()
                .find(|container| &container.id == id)
                .ok_or_else(|| "目标容器已不在当前列表中，操作已取消。".to_string())?;
            if !container.valid_id {
                return Err(format!(
                    "容器 {} 的 ID 不是 Docker 返回的完整 ID，已拒绝操作。",
                    container.name
                ));
            }
            if !action.allows(container) {
                return Err(format!(
                    "容器 {} 当前状态为 {}，无法{}。",
                    container.name,
                    if container.state.is_empty() {
                        "未知"
                    } else {
                        container.state.as_str()
                    },
                    action.label()
                ));
            }
            targets.push((container.id.clone(), container.name.clone()));
        }
        if targets.is_empty() {
            return Err(format!("没有可{}的容器。", action.label()));
        }
        Ok(targets)
    }

    fn perform(
        self: &Rc<Self>,
        action: Action,
        ids: Vec<String>,
        group: Option<String>,
        epoch: u64,
    ) {
        if !self.snapshot_is_current(epoch) {
            return;
        }
        if let Some(problem) = self.endpoint_problem() {
            self.set_status(problem, true);
            return;
        }
        let targets = match self.verify_targets(&ids, action) {
            Ok(targets) => targets,
            Err(error) => {
                self.set_status(error, true);
                return;
            }
        };

        let bulk = group.is_some() || targets.len() > 1;
        let needs_confirmation = action.requires_confirmation() || bulk;
        if needs_confirmation && !self.confirm(action, &targets, group.as_deref()) {
            return;
        }

        // The confirmation dialog runs a nested GTK loop: the periodic refresh
        // may have replaced the snapshot while it was open. Revalidate before
        // sending anything to the daemon.
        if !self.snapshot_is_current(epoch) {
            return;
        }
        if let Some(problem) = self.endpoint_problem() {
            self.set_status(problem, true);
            return;
        }
        let targets = match self.verify_targets(&ids, action) {
            Ok(targets) => targets,
            Err(error) => {
                self.set_status(error, true);
                return;
            }
        };
        self.dispatch(action, targets);
    }

    fn perform_group_action(self: &Rc<Self>, project: &str, action: Action, epoch: u64) {
        if !self.snapshot_is_current(epoch) {
            return;
        }
        let ids = {
            let snapshot = self.snapshot.borrow();
            let Some(snapshot) = snapshot.as_ref() else {
                return;
            };
            snapshot
                .containers
                .iter()
                .filter(|container| container.project.as_deref() == Some(project))
                .filter(|container| action.allows(container))
                .map(|container| container.id.clone())
                .collect::<Vec<_>>()
        };
        if ids.is_empty() {
            self.set_status(format!("该分组没有可{}的容器。", action.label()), true);
            return;
        }
        self.perform(action, ids, Some(project.to_string()), epoch);
    }

    fn confirm(&self, action: Action, targets: &[(String, String)], group: Option<&str>) -> bool {
        let Some(window) = self.app_window() else {
            self.set_status("无法打开确认对话框，操作已取消。", true);
            return false;
        };
        let names = summarize_names(targets);
        let heading = match group {
            Some(group) => format!("{}分组“{}”？", action.label(), group),
            None => format!(
                "{}容器“{}”？",
                action.label(),
                targets
                    .first()
                    .map(|(_, name)| name.as_str())
                    .unwrap_or("未知")
            ),
        };
        let effect = match action {
            Action::Start => "Docker 将启动这些已停止的容器。",
            Action::Stop => "Docker 将停止这些容器；未保存的进程状态可能丢失。",
            Action::Restart => "Docker 将重启这些容器；未保存的进程状态可能丢失。",
            Action::Pause => "Docker 将暂停这些容器的全部进程，直到手动继续。",
            Action::Resume => "Docker 将继续这些已暂停的容器。",
        };
        let body = format!(
            "{effect}\n\n目标（{} 个）：{names}\n\n不会删除容器、卷、镜像或网络，也不会执行清理。",
            targets.len()
        );
        // Keep the auto-refresh timer from invalidating the snapshot while the
        // user is reading this confirmation.
        self.dialog_open.set(true);
        let accepted = ui::confirm(&window, &heading, &body);
        self.dialog_open.set(false);
        accepted
    }

    fn dispatch(self: &Rc<Self>, action: Action, targets: Vec<(String, String)>) {
        let ids: Vec<String> = targets.iter().map(|(id, _)| id.clone()).collect();
        let names: Vec<String> = targets.iter().map(|(_, name)| name.clone()).collect();
        self.op_busy.set(true);
        self.refresh_button.set_sensitive(false);
        self.update_controls();
        self.set_status(
            format!("{} {} 个容器…", action.progress(), ids.len()),
            false,
        );

        let endpoint = self.endpoint.clone();
        let work_ids = ids.clone();
        let ready_ids = ids.clone();
        let ready_names = names.clone();
        let weak = Rc::downgrade(self);
        ui::background_work(
            move || {
                let args = action.args(&work_ids);
                let refs: Vec<&str> = args.iter().map(String::as_str).collect();
                exec_args(&endpoint, docker_program(&endpoint), &refs, ACTION_TIMEOUT)
            },
            move |result| {
                let Some(pane) = weak.upgrade() else {
                    return;
                };
                pane.op_busy.set(false);
                pane.refresh_button.set_sensitive(true);
                match result {
                    Ok(output) => {
                        let affected = verified_affected(&output, &ready_ids, &ready_names);
                        let detail = if affected > 0 {
                            format!(" · 守护进程确认 {affected} 个")
                        } else {
                            String::new()
                        };
                        pane.set_status(
                            format!("{}已提交{detail}，正在刷新…", action.label()),
                            false,
                        );
                        pane.request_refresh();
                    }
                    Err(error) => {
                        let detail = clean_error(&error);
                        pane.set_status(format!("{}失败：{detail}", action.label()), true);
                        if let Some(window) = pane.app_window() {
                            ui::message(
                                &window,
                                &format!("Docker {}失败", action.label()),
                                &detail,
                                gtk::MessageType::Error,
                            );
                        }
                        pane.request_refresh();
                    }
                }
            },
        );
    }

    fn show_container_menu(self: &Rc<Self>, anchor: &gtk::Button, id: &str, epoch: u64) {
        if !self.snapshot_is_current(epoch) {
            return;
        }
        let container = {
            let snapshot = self.snapshot.borrow();
            let Some(snapshot) = snapshot.as_ref() else {
                return;
            };
            snapshot
                .containers
                .iter()
                .find(|container| container.id == id)
                .cloned()
        };
        let Some(container) = container else {
            self.set_status("目标容器已不在当前列表中。", true);
            return;
        };
        if !container.valid_id {
            self.set_status("该容器的 ID 不是完整 ID，已禁用操作。", true);
            return;
        }

        let menu = gtk::Menu::new();
        let mut has_actions = false;
        if Action::Start.allows(&container) {
            self.append_action_item(&menu, Action::Start, &container.id, epoch);
            has_actions = true;
        }
        if Action::Stop.allows(&container) {
            self.append_action_item(&menu, Action::Stop, &container.id, epoch);
            has_actions = true;
        }
        if Action::Restart.allows(&container) {
            self.append_action_item(&menu, Action::Restart, &container.id, epoch);
            has_actions = true;
        }
        if container.is_paused() {
            self.append_action_item(&menu, Action::Resume, &container.id, epoch);
            has_actions = true;
        } else if container.is_running() {
            self.append_action_item(&menu, Action::Pause, &container.id, epoch);
            has_actions = true;
        }
        if has_actions {
            menu.append(&gtk::SeparatorMenuItem::new());
        }

        for (label, action) in [
            ("查看日志", MenuAction::Logs),
            ("载入统计与详情", MenuAction::Stats),
        ] {
            let item = gtk::MenuItem::with_label(label);
            let weak = Rc::downgrade(self);
            let id = container.id.clone();
            item.connect_activate(move |_| {
                if let Some(pane) = weak.upgrade() {
                    match action {
                        MenuAction::Logs => pane.view_logs(&id, epoch),
                        MenuAction::Stats => pane.view_stats(&id, epoch),
                    }
                }
            });
            menu.append(&item);
        }

        self.popup_menu(anchor, &menu);
    }

    fn append_action_item(self: &Rc<Self>, menu: &gtk::Menu, action: Action, id: &str, epoch: u64) {
        let item = gtk::MenuItem::with_label(action.label());
        let weak = Rc::downgrade(self);
        let id = id.to_string();
        item.connect_activate(move |_| {
            if let Some(pane) = weak.upgrade() {
                pane.perform(action, vec![id.clone()], None, epoch);
            }
        });
        menu.append(&item);
    }

    fn show_group_menu(self: &Rc<Self>, anchor: &gtk::Button, project: &str, epoch: u64) {
        if !self.snapshot_is_current(epoch) {
            return;
        }
        let group = {
            let snapshot = self.snapshot.borrow();
            let Some(snapshot) = snapshot.as_ref() else {
                return;
            };
            group_views(&snapshot.containers)
                .0
                .into_iter()
                .find(|group| group.project == project)
        };
        let Some(group) = group else {
            self.set_status("分组已不在当前列表中。", true);
            return;
        };

        let menu = gtk::Menu::new();
        for action in [Action::Start, Action::Stop, Action::Restart] {
            let count = group
                .containers
                .iter()
                .filter(|container| action.allows(container))
                .count();
            if count == 0 {
                continue;
            }
            let label = format!("{}全部（{count}）", action.label());
            let item = gtk::MenuItem::with_label(&label);
            item.set_sensitive(group.action_enabled(action));
            let weak = Rc::downgrade(self);
            let project = group.project.clone();
            item.connect_activate(move |_| {
                if let Some(pane) = weak.upgrade() {
                    pane.perform_group_action(&project, action, epoch);
                }
            });
            menu.append(&item);
        }
        if menu.children().is_empty() {
            let item = gtk::MenuItem::with_label("没有可执行的分组操作");
            item.set_sensitive(false);
            menu.append(&item);
        }
        self.popup_menu(anchor, &menu);
    }

    fn popup_menu(&self, anchor: &gtk::Button, menu: &gtk::Menu) {
        menu.set_attach_widget(Some(anchor));
        menu.connect_deactivate(|menu| menu.detach());
        menu.show_all();
        menu.popup_at_widget(
            anchor,
            gtk::gdk::Gravity::SouthWest,
            gtk::gdk::Gravity::NorthWest,
            None::<&gtk::gdk::Event>,
        );
    }
}

#[derive(Clone, Copy)]
enum MenuAction {
    Logs,
    Stats,
}

// ---------------------------------------------------------------------------
// On-demand details, logs and stats
// ---------------------------------------------------------------------------

impl DockerPane {
    fn view_logs(self: &Rc<Self>, id: &str, epoch: u64) {
        if !self.snapshot_is_current(epoch) {
            return;
        }
        if let Some(problem) = self.endpoint_problem() {
            self.set_status(problem, true);
            return;
        }
        let container = self.current_container(id);
        let Some(container) = container else {
            self.set_status("目标容器已不在当前列表中。", true);
            return;
        };
        if !container.valid_id {
            self.set_status("该容器的 ID 不是完整 ID，已禁用日志读取。", true);
            return;
        }

        self.op_busy.set(true);
        self.refresh_button.set_sensitive(false);
        self.update_controls();
        self.set_status("正在读取最近日志…", false);
        let endpoint = self.endpoint.clone();
        let work_id = container.id.clone();
        let name = container.name.clone();
        let weak = Rc::downgrade(self);
        ui::background_work(
            move || {
                #[cfg(windows)]
                if matches!(&endpoint, Endpoint::Local) {
                    return exec_args_merged(
                        &endpoint,
                        "docker.exe",
                        &["logs", "--tail", "200", work_id.as_str()],
                        LOG_TIMEOUT,
                    );
                }
                let args = log_args(work_id.as_str());
                exec_args(&endpoint, "sh", &args, LOG_TIMEOUT)
            },
            move |result| {
                let Some(pane) = weak.upgrade() else {
                    return;
                };
                pane.op_busy.set(false);
                pane.refresh_button.set_sensitive(true);
                pane.update_controls();
                match result {
                    Ok(output) => {
                        pane.set_status("日志已读取（最近 200 行）。", false);
                        pane.show_logs_dialog(&name, &output);
                    }
                    Err(error) => {
                        let detail = clean_error(&error);
                        pane.set_status(format!("日志读取失败：{detail}"), true);
                        if let Some(window) = pane.app_window() {
                            ui::message(
                                &window,
                                "Docker 日志读取失败",
                                &detail,
                                gtk::MessageType::Error,
                            );
                        }
                    }
                }
            },
        );
    }

    fn view_stats(self: &Rc<Self>, id: &str, epoch: u64) {
        if !self.snapshot_is_current(epoch) {
            return;
        }
        if let Some(problem) = self.endpoint_problem() {
            self.set_status(problem, true);
            return;
        }
        let container = self.current_container(id);
        let Some(container) = container else {
            self.set_status("目标容器已不在当前列表中。", true);
            return;
        };
        if !container.valid_id {
            self.set_status("该容器的 ID 不是完整 ID，已禁用统计读取。", true);
            return;
        }
        let details = container.clone();

        self.op_busy.set(true);
        self.refresh_button.set_sensitive(false);
        self.update_controls();
        self.set_status("正在读取容器统计…", false);
        let endpoint = self.endpoint.clone();
        let work_id = container.id.clone();
        let weak = Rc::downgrade(self);
        ui::background_work(
            move || {
                let args = [
                    "stats",
                    "--no-stream",
                    "--format",
                    "{{.CPUPerc}}|{{.MemUsage}}|{{.NetIO}}|{{.BlockIO}}|{{.PIDs}}",
                    work_id.as_str(),
                ];
                exec_args(&endpoint, docker_program(&endpoint), &args, STATS_TIMEOUT)
            },
            move |result| {
                let Some(pane) = weak.upgrade() else {
                    return;
                };
                pane.op_busy.set(false);
                pane.refresh_button.set_sensitive(true);
                pane.update_controls();
                match result {
                    Ok(output) => {
                        let stats = parse_stat_reply(&output);
                        let note = stats
                            .is_none()
                            .then_some("Docker 未返回实时统计；容器可能未运行。以下为清单信息。");
                        pane.set_status("容器详情已读取。", false);
                        pane.show_details_dialog(&details, stats.as_ref(), note);
                    }
                    Err(error) => {
                        let detail = clean_error(&error);
                        let note = format!("统计读取失败：{detail}。以下为清单信息，可稍后重试。");
                        pane.set_status(format!("统计读取失败：{detail}"), true);
                        pane.show_details_dialog(&details, None, Some(&note));
                    }
                }
            },
        );
    }

    fn current_container(&self, id: &str) -> Option<ContainerInfo> {
        self.snapshot
            .borrow()
            .as_ref()?
            .containers
            .iter()
            .find(|container| container.id == id)
            .cloned()
    }

    fn show_logs_dialog(&self, name: &str, output: &str) {
        let Some(window) = self.app_window() else {
            self.set_status("无法打开日志窗口。", true);
            return;
        };
        let dialog = ui::dialogue(
            &format!("日志 · {name}"),
            &window,
            &[("关闭", gtk::ResponseType::Close)],
        );
        dialog.set_default_size(760, 520);
        let body = gtk::Box::new(gtk::Orientation::Vertical, 0);
        ui::bounds(&body, 16, 20, 16);
        let view = gtk::TextView::new();
        view.set_editable(false);
        view.set_cursor_visible(false);
        view.set_monospace(true);
        ui::class(&view, "tool-mono");
        let text = if output.trim().is_empty() {
            "（最近 200 行没有输出）"
        } else {
            output
        };
        if let Some(buffer) = view.buffer() {
            buffer.set_text(text);
        }
        let scrolled = gtk::ScrolledWindow::new(None::<&gtk::Adjustment>, None::<&gtk::Adjustment>);
        scrolled.set_policy(gtk::PolicyType::Automatic, gtk::PolicyType::Automatic);
        scrolled.add(&view);
        ui::class(&scrolled, "notes-field");
        body.pack_start(&scrolled, true, true, 0);
        dialog.content_area().pack_start(&body, true, true, 0);
        dialog.show_all();
        self.dialog_open.set(true);
        dialog.run();
        self.dialog_open.set(false);
        ui::dismiss(&dialog);
    }

    fn show_details_dialog(
        &self,
        container: &ContainerInfo,
        stats: Option<&StatReply>,
        note: Option<&str>,
    ) {
        let Some(window) = self.app_window() else {
            self.set_status("无法打开详情窗口。", true);
            return;
        };
        let dialog = ui::dialogue("容器详情", &window, &[("关闭", gtk::ResponseType::Close)]);
        dialog.set_default_size(520, -1);
        let grid = gtk::Grid::new();
        grid.set_row_spacing(10);
        grid.set_column_spacing(16);
        ui::bounds(&grid, 16, 20, 16);
        let mut row = 0;

        let fields = [
            ("容器", container.name.clone()),
            ("完整 ID", container.id.clone()),
            ("镜像", container.image.clone()),
            (
                "状态",
                if container.status.is_empty() {
                    container.state.clone()
                } else {
                    container.status.clone()
                },
            ),
            ("端口", container.ports.clone()),
            (
                "Compose 项目",
                container.project.clone().unwrap_or_default(),
            ),
            ("项目目录", container.working_dir.clone()),
        ];
        for (name, value) in fields {
            let label = ui::text(
                if value.is_empty() {
                    "—"
                } else {
                    value.as_str()
                },
                "tool-secondary",
            );
            label.set_selectable(true);
            label.set_line_wrap(true);
            label.set_max_width_chars(48);
            ui::field(&grid, row, name, &label);
            row += 1;
        }

        if let Some(stats) = stats {
            ui::section(&grid, row, "实时统计（仅本次按需读取）");
            row += 1;
            for (name, value) in [
                ("CPU", stats.cpu.as_str()),
                ("内存", stats.memory.as_str()),
                ("网络 I/O", stats.network.as_str()),
                ("块 I/O", stats.block.as_str()),
                ("PIDs", stats.pids.as_str()),
            ] {
                let label = ui::text(value, "tool-mono");
                label.set_selectable(true);
                ui::field(&grid, row, name, &label);
                row += 1;
            }
        } else {
            let label = ui::text(
                note.unwrap_or("Docker 未返回实时统计。以下为清单信息。"),
                "tool-secondary",
            );
            label.set_line_wrap(true);
            grid.attach(&label, 0, row, 2, 1);
        }

        dialog.content_area().pack_start(&grid, true, true, 0);
        dialog.show_all();
        self.dialog_open.set(true);
        dialog.run();
        self.dialog_open.set(false);
        ui::dismiss(&dialog);
    }

    fn app_window(&self) -> Option<gtk::ApplicationWindow> {
        self.root
            .toplevel()
            .and_then(|widget| widget.downcast::<gtk::ApplicationWindow>().ok())
    }
}

// ---------------------------------------------------------------------------
// Small display helpers
// ---------------------------------------------------------------------------

fn volume_row(volume: &VolumeRow) -> gtk::Box {
    let row = gtk::Box::new(gtk::Orientation::Horizontal, 10);
    ui::class(&row, "tool-row");
    ui::class(&row, "volume-row");
    row.add(&ui::lucide("database", 16, ui::Ink::Muted));
    let details = gtk::Box::new(gtk::Orientation::Vertical, 3);
    let title = ellipsized(&volume.name, "volume-name", 36);
    title.set_tooltip_text(Some(&volume.name));
    details.add(&title);
    let (source, hint) = if volume.mountpoint.is_empty() {
        if !volume.scope.is_empty() {
            details.add(&ellipsized(&volume.scope, "tool-secondary", 40));
        }
        (title, "复制卷名称")
    } else {
        let path = ellipsized(&volume.mountpoint, "tool-secondary", 40);
        path.set_tooltip_text(Some(&volume.mountpoint));
        details.add(&path);
        (path, "复制挂载路径")
    };
    details.set_valign(gtk::Align::Center);
    row.pack_start(&details, true, true, 0);
    let driver = ellipsized(&volume.driver, "tool-secondary", 8);
    driver.set_tooltip_text(Some(&join_fields(&[&volume.driver, &volume.scope])));
    row.add(&driver);
    let copy = ui::lucide_button_sized("copy", hint, 15);
    copy.set_valign(gtk::Align::Center);
    copy.connect_clicked(move |_| {
        gtk::Clipboard::get(&gtk::gdk::SELECTION_CLIPBOARD).set_text(&source.text());
    });
    row.add(&copy);
    row
}

fn ellipsized(text: &str, class: &str, max_chars: i32) -> gtk::Label {
    let label = ui::text(text, class);
    label.set_ellipsize(pango::EllipsizeMode::End);
    label.set_max_width_chars(max_chars);
    label
}

fn subtitle_text(snapshot: &Snapshot) -> String {
    let docker = if snapshot.docker_version.is_empty() {
        "版本未知"
    } else {
        snapshot.docker_version.as_str()
    };
    match &snapshot.compose_version {
        Some(compose) => format!("Docker {docker} · Compose {compose}"),
        None => format!("Docker {docker} · Compose 未安装"),
    }
}

fn source_label(endpoint: &Endpoint) -> &'static str {
    match endpoint {
        Endpoint::Local => "本机",
        Endpoint::Ssh(_) => "远程",
        Endpoint::Ftp(_) => "FTP",
        Endpoint::Unavailable => "不可用",
    }
}

fn summarize_names(targets: &[(String, String)]) -> String {
    let names: Vec<&str> = targets
        .iter()
        .map(|(_, name)| name.as_str())
        .take(4)
        .collect();
    let more = targets.len().saturating_sub(names.len());
    let mut text = names.join("、");
    if more > 0 {
        text.push_str(&format!(" 等 {more} 个"));
    }
    text
}

fn join_fields(fields: &[&str]) -> String {
    fields
        .iter()
        .map(|field| field.trim())
        .filter(|field| !field.is_empty())
        .collect::<Vec<_>>()
        .join(" · ")
}

fn short_id(id: &str) -> String {
    id.strip_prefix("sha256:")
        .unwrap_or(id)
        .chars()
        .take(12)
        .collect()
}

fn image_title(image: &ImageRow) -> String {
    let repository = image.repository.as_str();
    let tag = image.tag.as_str();
    if repository.is_empty() || repository == "<none>" {
        let short = short_id(&image.id);
        if short.is_empty() {
            "<none>".to_string()
        } else {
            short
        }
    } else if tag.is_empty() || tag == "<none>" {
        repository.to_string()
    } else {
        format!("{repository}:{tag}")
    }
}

fn clean_error(error: &anyhow::Error) -> String {
    let mut text = ui::error_chain(error)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if text.is_empty() {
        text = "Docker 操作失败".to_string();
    }
    if text.chars().count() > 420 {
        text = text.chars().take(417).collect::<String>();
        text.push_str("...");
    }
    text
}

// ---------------------------------------------------------------------------
// Tests use real Docker CLI output shapes; they never touch a daemon.
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn full_id(character: char) -> String {
        character.to_string().repeat(64)
    }

    fn container(state: &str, project: Option<&str>) -> ContainerInfo {
        ContainerInfo {
            id: full_id('a'),
            valid_id: true,
            name: "demo".to_string(),
            image: "demo:1".to_string(),
            state: state.to_string(),
            status: format!("{state} now"),
            ports: String::new(),
            project: project.map(str::to_string),
            working_dir: String::new(),
        }
    }

    fn inventory_source(containers: &[Value]) -> String {
        let containers = containers
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        let volume = json!({
            "Name": "shop_data",
            "Driver": "local",
            "Scope": "local",
            "Mountpoint": "/var/lib/docker/volumes/shop_data/_data"
        });
        let image = json!({
            "Repository": "nginx",
            "Tag": "1.27",
            "ID": format!("sha256:{}", full_id('e')),
            "Size": "188MB",
            "CreatedAt": "2026-01-02 03:04:05 +0000 UTC"
        });
        let network = json!({
            "ID": "0123456789ab",
            "Name": "shop_default",
            "Driver": "bridge",
            "Scope": "local"
        });
        format!(
            "{MARKER_DOCKER}\n29.9.3\n\
             {MARKER_COMPOSE}\n5.7.0\n\
             {MARKER_CONTAINERS}\n{containers}\n\
             {MARKER_VOLUMES}\n{volume}\n\
             {MARKER_IMAGES}\n{image}\n\
             {MARKER_NETWORKS}\n{network}\n"
        )
    }

    #[test]
    fn snapshot_parses_versions_inventories_and_compose_groups() {
        let first = full_id('a');
        let second = full_id('b');
        let third = full_id('c');
        let source = inventory_source(&[
            json!({
                "ID": first,
                "Names": "artex-web-1",
                "Image": "nginx:1.27",
                "State": "running",
                "Status": "Up 2 hours",
                "Ports": "0.0.0.0:80->80/tcp",
                "Labels": "com.docker.compose.project=artex,com.docker.compose.project.working_dir=/srv/artex,com.docker.compose.service=web"
            }),
            json!({
                "ID": second,
                "Names": "artex-db-1",
                "Image": "postgres:16-alpine",
                "State": "exited",
                "Status": "Exited (0) 4 minutes ago",
                "Ports": "",
                "Labels": "com.docker.compose.project=artex,com.docker.compose.service=db"
            }),
            json!({
                "ID": third,
                "Names": "scratch",
                "Image": "ubuntu:22.04",
                "State": "running",
                "Status": "Up 1 hour",
                "Ports": "",
                "Labels": ""
            }),
        ]);

        let snapshot = parse_snapshot(&source).expect("snapshot");
        assert_eq!(snapshot.docker_version, "29.9.3");
        assert_eq!(snapshot.compose_version.as_deref(), Some("5.7.0"));
        assert_eq!(snapshot.containers.len(), 3);
        assert_eq!(snapshot.volumes.len(), 1);
        assert_eq!(snapshot.images.len(), 1);
        assert_eq!(snapshot.networks.len(), 1);
        assert_eq!(snapshot.volumes[0].driver, "local");
        assert_eq!(snapshot.images[0].tag, "1.27");
        assert_eq!(snapshot.networks[0].name, "shop_default");

        let (groups, standalone) = group_views(&snapshot.containers);
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].project, "artex");
        assert_eq!(groups[0].working_dir, "/srv/artex");
        assert_eq!(groups[0].running(), 1);
        assert_eq!(groups[0].containers.len(), 2);
        assert_eq!(standalone.len(), 1);
        assert_eq!(standalone[0].name, "scratch");
        assert_eq!(subtitle_text(&snapshot), "Docker 29.9.3 · Compose 5.7.0");
    }

    #[test]
    fn missing_daemon_and_missing_compose_are_distinct() {
        let error = parse_snapshot("").expect_err("empty output must be an error");
        assert!(format!("{error:#}").contains("未检测到 Docker"));

        let valid_id = full_id('d');
        let source = format!(
            "{MARKER_DOCKER}\n29.1.0\n{MARKER_COMPOSE}\n\n\
             {MARKER_CONTAINERS}\n{}\n",
            json!({
                "ID": valid_id,
                "Names": "only",
                "Image": "alpine:3",
                "State": "exited",
                "Status": "Exited (0) 1 hour ago",
                "Ports": "",
                "Labels": "com.docker.compose.project=solo,com.docker.compose.project.config_files=/srv/solo/docker-compose.yml"
            })
        );
        let snapshot = parse_snapshot(&source).expect("snapshot without compose");
        assert_eq!(snapshot.compose_version, None);
        assert_eq!(snapshot.containers.len(), 1);
        let (groups, standalone) = group_views(&snapshot.containers);
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].working_dir, "/srv/solo");
        assert!(standalone.is_empty());
        assert!(subtitle_text(&snapshot).contains("Compose 未安装"));
    }

    #[test]
    fn compose_error_text_is_not_reported_as_a_version() {
        let source = format!(
            "{MARKER_DOCKER}\n29.9.3\n{MARKER_COMPOSE}\n\
             docker: 'compose' is not a docker command.\n{MARKER_CONTAINERS}\n"
        );
        let snapshot = parse_snapshot(&source).expect("docker without compose");
        assert_eq!(snapshot.compose_version, None);
        assert_eq!(first_version_line("v2.29.7\n"), "v2.29.7");
    }

    #[test]
    fn volume_groups_follow_exact_daemon_names_and_distinguish_missing_usage() {
        let source = inventory_source(&[]);
        let snapshot = parse_snapshot(&source).unwrap();
        assert_eq!(snapshot.volumes[0].unused, None);
        for (names, expected) in [("shop_data", true), ("shop_data_old", false), ("", false)] {
            let inventory = source.replace(
                MARKER_IMAGES,
                &format!("{MARKER_UNUSED}\n{names}\n{MARKER_IMAGES}"),
            );
            let snapshot = parse_snapshot(&inventory).unwrap();
            assert_eq!(snapshot.volumes[0].unused, Some(expected));
            assert_eq!(
                snapshot.volumes[0].mountpoint,
                "/var/lib/docker/volumes/shop_data/_data"
            );
        }
    }

    #[test]
    fn empty_inventories_are_ready_not_missing() {
        let snapshot = parse_snapshot(&format!(
            "{MARKER_DOCKER}\n29.9.3\n{MARKER_COMPOSE}\n5.7.0\n\
             {MARKER_CONTAINERS}\n{MARKER_VOLUMES}\n{MARKER_IMAGES}\n{MARKER_NETWORKS}\n"
        ))
        .expect("empty inventories");
        assert_eq!(snapshot.docker_version, "29.9.3");
        assert!(snapshot.containers.is_empty());
        assert!(snapshot.volumes.is_empty());
        assert!(snapshot.images.is_empty());
        assert!(snapshot.networks.is_empty());
    }

    #[test]
    fn short_ids_are_visible_but_never_operable() {
        let source = format!(
            "{MARKER_DOCKER}\n29.9.3\n{MARKER_CONTAINERS}\n{}\n",
            json!({
                "ID": "abc123",
                "Names": "short",
                "Image": "alpine:3",
                "State": "running",
                "Status": "Up",
                "Ports": "",
                "Labels": ""
            })
        );
        let snapshot = parse_snapshot(&source).expect("snapshot");
        assert_eq!(snapshot.containers.len(), 1);
        assert!(!snapshot.containers[0].valid_id);
        assert!(is_full_container_id(&full_id('f')));
        assert!(!is_full_container_id("abc123"));
        assert!(!is_full_container_id(
            &full_id('f').to_uppercase().repeat(2)
        ));
    }

    #[test]
    fn image_removal_targets_only_the_full_id_without_force_or_pruning() {
        let bare = full_id('b');
        let digest = format!("sha256:{}", full_id('a'));
        for id in [bare.as_str(), digest.as_str()] {
            assert_eq!(
                image_remove_args(id),
                Some(["image", "rm", "--no-prune", "--", id])
            );
        }
        for id in [
            "",
            "sha256:abcdef012345",
            "nginx:1.27",
            "--force",
            &full_id('g'),
        ] {
            assert!(
                image_remove_args(id).is_none(),
                "allowed incomplete or invalid ID: {id}"
            );
        }
    }

    #[test]
    fn label_commas_stay_in_the_previous_value() {
        let labels = parse_labels(
            "com.docker.compose.project.config_files=/a/docker-compose.yml,/b/override.yml,\
             com.docker.compose.project=shop",
        );
        assert_eq!(
            labels
                .get("com.docker.compose.project.config_files")
                .map(String::as_str),
            Some("/a/docker-compose.yml,/b/override.yml")
        );
        assert_eq!(
            labels.get("com.docker.compose.project").map(String::as_str),
            Some("shop")
        );
    }

    #[test]
    fn lifecycle_commands_use_literal_ids_only() {
        let first = full_id('a');
        let second = full_id('b');
        assert_eq!(
            Action::Stop.args(&[first.clone(), second.clone()]),
            vec!["stop".to_string(), first.clone(), second.clone()]
        );
        assert_eq!(
            Action::Restart.args(&[first.clone()]),
            vec!["restart".to_string(), first]
        );
        let argv = Action::Pause.args(&[full_id('c')]);
        assert_eq!(argv[0], "pause");
        assert_eq!(argv.len(), 2);
        assert_eq!(
            Action::Resume.args(&[full_id('c')]),
            vec!["unpause".to_string(), full_id('c')]
        );
        assert!(!argv.iter().any(|arg| arg.contains('/')));
    }

    #[test]
    fn daemon_output_is_only_counted_when_it_matches_targets() {
        let first = full_id('a');
        let output = format!("{first}\ndemo-one\nunexpected-container\n");
        assert_eq!(
            verified_affected(&output, &[first.clone()], &["demo-one".to_string()]),
            1
        );
        assert_eq!(
            verified_affected("unexpected-container\n", &[first], &["demo-one".into()]),
            0
        );
    }

    #[test]
    fn action_state_rules_cover_pause_and_resume() {
        let running = container("running", None);
        let paused = container("paused", None);
        let exited = container("exited", None);
        assert!(Action::Stop.allows(&running));
        assert!(Action::Restart.allows(&paused));
        assert!(Action::Pause.allows(&running));
        assert!(!Action::Pause.allows(&paused));
        assert!(Action::Resume.allows(&paused));
        assert!(Action::Start.allows(&exited));
        assert!(!Action::Start.allows(&running));
        assert!(Action::Stop.requires_confirmation());
        assert!(Action::Pause.requires_confirmation());
        assert!(!Action::Start.requires_confirmation());
    }

    #[test]
    fn log_script_keeps_the_id_out_of_the_shell_source() {
        let id = full_id('e');
        let args = log_args(&id);
        assert_eq!(args[0], "-c");
        assert_eq!(args[3], id);
        assert!(!args[1].contains(&id));
        assert!(args[1].starts_with("exec docker logs --tail 200 -- "));
    }

    #[test]
    fn stats_reply_parses_docker_format() {
        let reply =
            parse_stat_reply("0.12%|12MiB / 1GiB|1.2kB / 3.4kB|0B / 0B|4\n").expect("stats");
        assert_eq!(reply.cpu, "0.12%");
        assert_eq!(reply.memory, "12MiB / 1GiB");
        assert_eq!(reply.pids, "4");
        assert!(parse_stat_reply("").is_none());
        assert!(parse_stat_reply("garbage").is_none());
    }
}
