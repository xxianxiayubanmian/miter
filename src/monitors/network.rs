//! Read-only TCP/UDP socket monitor.
//!
//! Collection prefers `ss -tunap` and falls back to `netstat -tunap`.  Both
//! commands run through the authenticated transport with a fixed argv, a
//! bounded timeout and bounded output.  Process owners are filled in from one
//! targeted `ps` call; when the kernel hides another user's socket process
//! information the card says so instead of pretending the socket has no
//! process.  No command escalates privileges.

use anyhow::Result;
use gtk::prelude::*;
use gtk::{glib, pango};
use std::{
    cell::{Cell, RefCell},
    cmp::Ordering,
    collections::{BTreeSet, HashMap, HashSet},
    rc::Rc,
    time::Duration,
};

use crate::transport::{Endpoint, exec_args};
use crate::ui;

use super::{Tool, apply_when_mapped, heading, wire_refresh};

const EXEC_TIMEOUT: Duration = Duration::from_secs(10);
const REFRESH_SECONDS: u32 = 4;
const SEARCH_PLACEHOLDER: &str = "搜索地址、端口、状态、PID 或进程…";
const EMPTY_SOCKETS: &str = "未发现 TCP/UDP 套接字。";
const EMPTY_MATCH: &str = "没有匹配的连接。";
const UNKNOWN_PROCESS: &str = "进程信息不可见";
const UNKNOWN_OWNER: &str = "所有者不可见";

/// One socket row collected from `ss` or `netstat`.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Proc {
    pid: String,
    name: String,
    fd: String,
    owner: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Socket {
    proto: String,
    state: String,
    local: String,
    peer: String,
    procs: Vec<Proc>,
    search: String,
}

#[derive(Debug)]
enum Parsed {
    Rows(Vec<Socket>),
    Empty,
    Unknown,
}

impl Socket {
    fn new(proto: String, state: String, local: String, peer: String, procs: Vec<Proc>) -> Self {
        let mut socket = Self {
            proto,
            state,
            local,
            peer,
            procs,
            search: String::new(),
        };
        socket.rebuild_search();
        socket
    }

    fn rebuild_search(&mut self) {
        let mut text = format!(
            "{} {} {} {} {} {}",
            self.proto,
            self.state,
            self.state_text(),
            self.state_phrase(),
            self.local,
            self.peer
        );
        text.push(' ');
        text.push_str(&self.process_text());
        text.push(' ');
        text.push_str(&self.owner_text());
        for proc in &self.procs {
            text.push(' ');
            text.push_str(&proc.name);
            text.push(' ');
            text.push_str(&proc.pid);
            text.push(' ');
            text.push_str(&proc.fd);
            text.push(' ');
            text.push_str(&proc.owner);
        }
        self.search = text.to_lowercase();
    }

    fn state_text(&self) -> String {
        if self.state.is_empty() {
            return "未知".into();
        }
        match self.state.as_str() {
            "LISTEN" => "监听",
            "ESTAB" => "已连接",
            "SYN-SENT" => "连接中",
            "SYN-RECV" => "握手",
            "TIME-WAIT" => "等待超时",
            "CLOSE-WAIT" => "远端关闭",
            "FIN-WAIT-1" | "FIN-WAIT-2" => "关闭中",
            "LAST-ACK" => "最后确认",
            "CLOSING" => "关闭中",
            "CLOSE" => "已关闭",
            "UNCONN" => "未连接",
            other => other,
        }
        .to_string()
    }

    fn state_phrase(&self) -> String {
        match self.state.as_str() {
            "LISTEN" => "监听端口",
            "ESTAB" => "已连接",
            "SYN-SENT" => "正在连接",
            "SYN-RECV" => "等待握手",
            "TIME-WAIT" => "等待超时",
            "CLOSE-WAIT" => "远端已关闭",
            "FIN-WAIT-1" | "FIN-WAIT-2" => "关闭中",
            "LAST-ACK" => "最后确认",
            "CLOSING" => "正在关闭",
            "CLOSE" => "已关闭",
            "UNCONN" => "未连接",
            "" => "未知状态",
            other => other,
        }
        .to_string()
    }

    /// Names plus PIDs, deduplicated by process rather than by file descriptor.
    fn process_text(&self) -> String {
        if self.procs.is_empty() {
            return UNKNOWN_PROCESS.into();
        }
        let mut seen = Vec::new();
        let mut parts = Vec::new();
        for proc in &self.procs {
            let key = (proc.pid.clone(), proc.name.clone());
            if seen.contains(&key) {
                continue;
            }
            seen.push(key);
            let name = if proc.name.is_empty() {
                "未知进程".to_string()
            } else {
                proc.name.clone()
            };
            if proc.pid.is_empty() {
                parts.push(name);
            } else {
                parts.push(format!("{name} (PID {})", proc.pid));
            }
        }
        parts.join(", ")
    }

    fn owner_text(&self) -> String {
        if self.procs.is_empty() {
            return String::new();
        }
        let mut owners = Vec::new();
        for proc in &self.procs {
            if !proc.owner.is_empty() && !owners.contains(&proc.owner) {
                owners.push(proc.owner.clone());
            }
        }
        if owners.is_empty() {
            UNKNOWN_OWNER.into()
        } else {
            owners.join(", ")
        }
    }

    /// Stable across state changes.  File descriptors keep SO_REUSEPORT sockets
    /// distinct so a refresh never folds two records into one card.
    fn identity(&self) -> String {
        let sep = "\u{1f}";
        let mut procs: Vec<String> = self
            .procs
            .iter()
            .map(|proc| format!("{}{}{}{}{}", proc.pid, sep, proc.fd, sep, proc.name))
            .collect();
        procs.sort();
        format!(
            "{}{}{}{}{}{}{}",
            self.proto,
            sep,
            self.local,
            sep,
            self.peer,
            sep,
            procs.join(sep)
        )
    }

    fn tooltip(&self) -> String {
        let mut lines = vec![format!(
            "{} {} · {} → {}",
            self.proto,
            self.state_text(),
            self.local,
            self.peer
        )];
        if self.procs.is_empty() {
            lines.push(UNKNOWN_PROCESS.into());
        } else {
            for proc in &self.procs {
                let name = if proc.name.is_empty() {
                    "未知进程"
                } else {
                    &proc.name
                };
                let mut line = format!("{name} · PID {}", proc.pid);
                if !proc.fd.is_empty() {
                    line.push_str(&format!(" · fd {}", proc.fd));
                }
                if !proc.owner.is_empty() {
                    line.push_str(&format!(" · {}", proc.owner));
                }
                lines.push(line);
            }
            if self.procs.iter().all(|proc| proc.owner.is_empty()) {
                lines.push(UNKNOWN_OWNER.into());
            }
        }
        lines.join("\n")
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ProtocolFilter {
    All,
    Tcp,
    Udp,
}

impl ProtocolFilter {
    fn from_index(index: Option<u32>) -> Self {
        match index {
            Some(1) => Self::Tcp,
            Some(2) => Self::Udp,
            _ => Self::All,
        }
    }

    fn matches(self, socket: &Socket) -> bool {
        match self {
            Self::All => true,
            Self::Tcp => socket.proto == "TCP",
            Self::Udp => socket.proto == "UDP",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StateFilter {
    All,
    Listen,
    Established,
    SynSent,
    SynRecv,
    TimeWait,
    CloseWait,
    Unconnected,
    Other,
}

impl StateFilter {
    fn from_index(index: Option<u32>) -> Self {
        match index {
            Some(1) => Self::Listen,
            Some(2) => Self::Established,
            Some(3) => Self::SynSent,
            Some(4) => Self::SynRecv,
            Some(5) => Self::TimeWait,
            Some(6) => Self::CloseWait,
            Some(7) => Self::Unconnected,
            Some(8) => Self::Other,
            _ => Self::All,
        }
    }

    fn matches(self, state: &str) -> bool {
        match self {
            Self::All => true,
            Self::Listen => state == "LISTEN",
            Self::Established => state == "ESTAB",
            Self::SynSent => state == "SYN-SENT",
            Self::SynRecv => state == "SYN-RECV",
            Self::TimeWait => state == "TIME-WAIT",
            Self::CloseWait => state == "CLOSE-WAIT",
            Self::Unconnected => state == "UNCONN",
            Self::Other => !matches!(
                state,
                "LISTEN"
                    | "ESTAB"
                    | "SYN-SENT"
                    | "SYN-RECV"
                    | "TIME-WAIT"
                    | "CLOSE-WAIT"
                    | "UNCONN"
            ),
        }
    }
}

#[derive(Clone, Debug)]
struct Filter {
    terms: Vec<String>,
    protocol: ProtocolFilter,
    state: StateFilter,
}

impl Filter {
    fn new(query: &str, protocol: ProtocolFilter, state: StateFilter) -> Self {
        Self {
            terms: query
                .split_whitespace()
                .map(|term| term.to_lowercase())
                .collect(),
            protocol,
            state,
        }
    }

    fn matches(&self, socket: &Socket) -> bool {
        self.protocol.matches(socket)
            && self.state.matches(&socket.state)
            && self
                .terms
                .iter()
                .all(|term| socket.search.contains(term.as_str()))
    }
}

/// One row widget.  The row is reused while its socket identity stays in the
/// snapshot; only labels whose text actually changed are touched.
struct SocketRow {
    row: gtk::ListBoxRow,
    proto: gtk::Label,
    state: gtk::Label,
    phrase: gtk::Label,
    local: gtk::Label,
    peer: gtk::Label,
    process: gtk::Label,
    owner: gtk::Label,
    signature: RefCell<String>,
}

impl SocketRow {
    fn new(socket: &Socket) -> Self {
        let icon = ui::icon("network-workgroup-symbolic", 14);
        ui::class(&icon, "tool-good");

        let proto = gtk::Label::new(None);
        proto.set_xalign(0.0);
        ui::class(&proto, "tool-chip");
        ui::class(&proto, "tool-mono");
        let state = gtk::Label::new(None);
        state.set_xalign(0.0);
        ui::class(&state, "tool-chip");
        state.set_ellipsize(pango::EllipsizeMode::End);
        state.set_max_width_chars(12);
        let phrase = gtk::Label::new(None);
        phrase.set_xalign(1.0);
        phrase.set_ellipsize(pango::EllipsizeMode::End);
        phrase.set_max_width_chars(16);

        let top = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        ui::class(&top, "tool-row");
        top.pack_start(&icon, false, false, 0);
        top.pack_start(&proto, false, false, 0);
        top.pack_start(&state, false, false, 0);
        top.pack_end(&phrase, false, false, 0);

        let local_caption = ui::text("本地", "tool-secondary");
        let peer_caption = ui::text("远程", "tool-secondary");
        let process_caption = ui::text("进程", "tool-secondary");
        for caption in [&local_caption, &peer_caption, &process_caption] {
            caption.set_width_chars(2);
            caption.set_xalign(0.0);
        }

        let local = value_label("tool-mono", pango::EllipsizeMode::Middle);
        let peer = value_label("tool-mono", pango::EllipsizeMode::Middle);
        let process = value_label("", pango::EllipsizeMode::End);
        let owner = ui::text("", "tool-secondary");
        owner.set_xalign(1.0);
        owner.set_ellipsize(pango::EllipsizeMode::End);
        owner.set_max_width_chars(12);

        let grid = gtk::Grid::new();
        grid.set_column_spacing(8);
        grid.set_row_spacing(3);
        grid.set_hexpand(true);
        grid.attach(&local_caption, 0, 0, 1, 1);
        grid.attach(&local, 1, 0, 1, 1);
        grid.attach(&peer_caption, 0, 1, 1, 1);
        grid.attach(&peer, 1, 1, 1, 1);
        grid.attach(&process_caption, 0, 2, 1, 1);
        grid.attach(&process, 1, 2, 1, 1);
        grid.attach(&owner, 2, 2, 1, 1);

        let card = gtk::Box::new(gtk::Orientation::Vertical, 7);
        ui::class(&card, "tool-card");
        ui::class(&card, "tool-card-pad");
        card.set_hexpand(true);
        card.set_margin_bottom(2);
        card.add(&top);
        card.add(&grid);

        let row = gtk::ListBoxRow::new();
        row.set_activatable(false);
        row.set_selectable(false);
        row.add(&card);

        let widget = Self {
            row,
            proto,
            state,
            phrase,
            local,
            peer,
            process,
            owner,
            signature: RefCell::new(String::new()),
        };
        widget.update(socket);
        widget.row.show_all();
        widget
    }

    fn update(&self, socket: &Socket) {
        set_label(&self.proto, &socket.proto);
        set_label(&self.state, &socket.state_text());
        set_label(&self.phrase, &socket.state_phrase());
        set_label(&self.local, &socket.local);
        set_label(&self.peer, &socket.peer);
        set_label(&self.process, &socket.process_text());
        set_label(&self.owner, &socket.owner_text());

        let tooltip = socket.tooltip();
        if self.row.tooltip_text().as_ref().map(|text| text.as_str()) != Some(tooltip.as_str()) {
            self.row.set_tooltip_text(Some(&tooltip));
        }

        let proto_classes = proto_classes(&socket.proto);
        let state_classes = state_classes(&socket.state);
        let phrase_classes = phrase_classes(&socket.state);
        let signature = format!(
            "{}|{}|{}|{}",
            proto_classes.join(","),
            state_classes.join(","),
            phrase_classes.join(","),
            socket.procs.is_empty()
        );
        if *self.signature.borrow() != signature {
            repaint_chip(&self.proto, proto_classes);
            repaint_chip(&self.state, state_classes);
            repaint_chip(&self.phrase, phrase_classes);
            let context = self.process.style_context();
            if socket.procs.is_empty() {
                context.add_class("tool-secondary");
            } else {
                context.remove_class("tool-secondary");
            }
            *self.signature.borrow_mut() = signature;
        }
    }
}

fn value_label(style: &str, ellipsize: pango::EllipsizeMode) -> gtk::Label {
    let label = if style.is_empty() {
        gtk::Label::new(None)
    } else {
        ui::text("", style)
    };
    label.set_xalign(0.0);
    label.set_hexpand(true);
    label.set_ellipsize(ellipsize);
    label.set_max_width_chars(28);
    label
}

fn set_label(label: &gtk::Label, value: &str) {
    if label.text().as_str() != value {
        label.set_text(value);
    }
}

fn proto_classes(proto: &str) -> &'static [&'static str] {
    if proto == "UDP" {
        &["tool-good"]
    } else {
        &["tool-info"]
    }
}

fn state_classes(state: &str) -> &'static [&'static str] {
    match state {
        "LISTEN" => &["tool-good"],
        "ESTAB" => &["tool-info"],
        "CLOSE" | "CLOSING" => &["danger"],
        _ => &["tool-secondary"],
    }
}

fn phrase_classes(state: &str) -> &'static [&'static str] {
    match state {
        "LISTEN" | "ESTAB" => &["tool-good"],
        "CLOSE" | "CLOSING" => &["danger"],
        _ => &["tool-secondary"],
    }
}

fn repaint_chip(label: &gtk::Label, classes: &[&'static str]) {
    let context = label.style_context();
    for class in ["tool-info", "tool-good", "tool-secondary", "danger"] {
        context.remove_class(class);
    }
    for class in classes {
        context.add_class(class);
    }
}

pub(super) struct NetworkPane {
    endpoint: Endpoint,
    root: gtk::Box,
    subtitle: gtk::Label,
    refresh_button: gtk::Button,
    search: gtk::Entry,
    protocols: gtk::ComboBoxText,
    states: gtk::ComboBoxText,
    list: gtk::ListBox,
    scrolled: gtk::ScrolledWindow,
    empty: gtk::Label,
    footer: gtk::Box,
    status: gtk::Label,
    spinner: gtk::Spinner,
    rows: RefCell<HashMap<String, SocketRow>>,
    order: RefCell<Vec<String>>,
    sockets: RefCell<Vec<Socket>>,
    busy: Cell<bool>,
    loaded: Cell<bool>,
    error: Cell<bool>,
}

impl NetworkPane {
    pub(super) fn new(endpoint: Endpoint) -> Rc<Self> {
        let root = gtk::Box::new(gtk::Orientation::Vertical, 6);
        ui::class(&root, "tool-panel");
        root.set_size_request(260, -1);
        ui::bounds(&root, 4, 4, 4);

        let (header, subtitle, refresh_button) = heading(Tool::Network, "TCP / UDP 套接字");
        root.pack_start(&header, false, false, 0);

        let search = gtk::Entry::new();
        search.set_placeholder_text(Some(SEARCH_PLACEHOLDER));
        search.set_icon_from_icon_name(
            gtk::EntryIconPosition::Primary,
            Some("system-search-symbolic"),
        );
        search.set_width_chars(10);
        search.set_hexpand(true);
        root.pack_start(&search, false, false, 0);

        let protocols = gtk::ComboBoxText::new();
        protocols.set_focus_on_click(false);
        protocols.append_text("全部协议");
        protocols.append_text("TCP");
        protocols.append_text("UDP");
        protocols.set_active(Some(0));
        protocols.set_hexpand(true);
        protocols.set_tooltip_text(Some("按协议筛选"));

        let states = gtk::ComboBoxText::new();
        states.set_focus_on_click(false);
        for label in [
            "全部状态",
            "监听",
            "已连接",
            "连接中",
            "等待握手",
            "等待超时",
            "远端关闭",
            "未连接",
            "其他状态",
        ] {
            states.append_text(label);
        }
        states.set_active(Some(0));
        states.set_hexpand(true);
        states.set_tooltip_text(Some("按连接状态筛选"));

        let filters = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        filters.pack_start(&protocols, true, true, 0);
        filters.pack_start(&states, true, true, 0);
        root.pack_start(&filters, false, false, 0);

        let list = gtk::ListBox::new();
        list.set_selection_mode(gtk::SelectionMode::None);
        ui::class(&list, "tool-list");

        let empty = gtk::Label::new(Some("正在读取连接…"));
        ui::class(&empty, "tool-empty");
        empty.set_xalign(0.0);
        empty.set_line_wrap(true);
        empty.set_max_width_chars(30);
        empty.set_margin_top(8);
        empty.set_margin_bottom(8);

        let body = gtk::Box::new(gtk::Orientation::Vertical, 4);
        body.pack_start(&list, false, false, 0);
        body.pack_start(&empty, false, false, 0);

        let scrolled = ui::scrolled();
        scrolled.add(&body);
        root.pack_start(&scrolled, true, true, 0);

        let footer = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        ui::class(&footer, "tool-row");
        footer.set_no_show_all(true);
        let status = ui::text("", "tool-secondary");
        status.set_hexpand(true);
        status.set_ellipsize(pango::EllipsizeMode::End);
        status.set_max_width_chars(46);
        let spinner = gtk::Spinner::new();
        ui::class(&spinner, "tool-progress");
        spinner.set_no_show_all(true);
        footer.pack_start(&status, true, true, 0);
        footer.pack_end(&spinner, false, false, 0);
        root.pack_start(&footer, false, false, 0);

        let pane = Rc::new(Self {
            endpoint,
            root,
            subtitle,
            refresh_button,
            search,
            protocols,
            states,
            list,
            scrolled,
            empty,
            footer,
            status,
            spinner,
            rows: RefCell::new(HashMap::new()),
            order: RefCell::new(Vec::new()),
            sockets: RefCell::new(Vec::new()),
            busy: Cell::new(false),
            loaded: Cell::new(false),
            error: Cell::new(false),
        });

        let weak = Rc::downgrade(&pane);
        pane.search.connect_changed(move |_| {
            if let Some(pane) = weak.upgrade() {
                pane.apply_view(false);
            }
        });
        let weak = Rc::downgrade(&pane);
        pane.protocols.connect_changed(move |_| {
            if let Some(pane) = weak.upgrade() {
                pane.apply_view(false);
            }
        });
        let weak = Rc::downgrade(&pane);
        pane.states.connect_changed(move |_| {
            if let Some(pane) = weak.upgrade() {
                pane.apply_view(false);
            }
        });

        wire_refresh(
            &pane,
            &pane.root,
            &pane.refresh_button,
            REFRESH_SECONDS,
            NetworkPane::refresh,
        );
        pane.root.show_all();
        pane.footer.hide();
        pane.spinner.hide();
        pane
    }

    pub(super) fn widget(&self) -> &gtk::Box {
        &self.root
    }

    pub(super) fn refresh(self: &Rc<Self>) {
        if !self.root.is_mapped() || self.busy.get() {
            return;
        }
        if let Some(problem) = endpoint_problem(&self.endpoint) {
            self.error.set(true);
            self.refresh_button.set_sensitive(true);
            self.spinner.stop();
            self.spinner.hide();
            self.show_footer(&problem, true);
            if self.sockets.borrow().is_empty() {
                self.set_empty(Some(problem.as_str()), true);
                self.subtitle.set_text("连接不可用");
            }
            return;
        }

        self.busy.set(true);
        self.error.set(false);
        self.refresh_button.set_sensitive(false);
        self.show_footer("正在读取套接字…", false);
        self.spinner.show();
        self.spinner.start();

        let endpoint = self.endpoint.clone();
        let weak = Rc::downgrade(self);
        ui::background_work(
            move || collect(&endpoint),
            move |result| {
                if let Some(pane) = weak.upgrade() {
                    apply_when_mapped(&pane, &pane.root, result, Self::apply);
                }
            },
        );
    }

    fn current_filter(&self) -> Filter {
        Filter::new(
            self.search.text().trim(),
            ProtocolFilter::from_index(self.protocols.active()),
            StateFilter::from_index(self.states.active()),
        )
    }

    fn apply(self: &Rc<Self>, result: Result<Vec<Socket>>) {
        self.busy.set(false);
        self.refresh_button.set_sensitive(true);
        self.spinner.stop();
        self.spinner.hide();

        match result {
            Ok(sockets) => {
                self.error.set(false);
                self.loaded.set(true);
                self.hide_footer();
                *self.sockets.borrow_mut() = sockets;
                self.update_subtitle();
                self.apply_view(true);
            }
            Err(error) => {
                self.error.set(true);
                let detail = compact_error(&ui::error_chain(&error));
                let text = format!("读取失败：{detail}");
                self.show_footer(&text, true);
                if self.sockets.borrow().is_empty() {
                    let empty = format!("无法读取套接字。\n{detail}");
                    self.set_empty(Some(empty.as_str()), true);
                    self.subtitle.set_text("读取失败");
                }
            }
        }
    }

    fn update_subtitle(&self) {
        let sockets = self.sockets.borrow();
        let (total, listening, connected) = summarize(&sockets);
        self.subtitle.set_text(&format!(
            "共 {total} 条 · {listening} 个监听端口 · {connected} 条已连接"
        ));
    }

    /// Applies search and dropdown filters without rebuilding rows.  Rows for
    /// the current snapshot stay allocated and only visibility changes, so
    /// clearing a search is instantaneous and refresh keeps unchanged cards.
    fn apply_view(&self, refresh_rows: bool) {
        if !self.loaded.get() {
            return;
        }

        let filter = self.current_filter();
        let sockets = self.sockets.borrow();
        let total = sockets.len();
        let mut ordered: Vec<&Socket> = sockets.iter().collect();
        ordered.sort_by(|left, right| socket_order(left, right));

        let mut occurrences: HashMap<String, usize> = HashMap::new();
        let mut desired_keys = Vec::with_capacity(ordered.len());
        for socket in &ordered {
            let base = socket.identity();
            let occurrence = occurrences.entry(base.clone()).or_insert(0);
            let key = format!("{base}#{occurrence}");
            *occurrence += 1;
            desired_keys.push(key);
        }

        let order_changed = self.order.borrow().as_slice() != desired_keys.as_slice();
        let position = self.scrolled.vadjustment().value();
        let mut visible = 0usize;
        let mut visibility_changed = false;

        {
            let mut rows = self.rows.borrow_mut();
            let wanted: HashSet<&str> = desired_keys.iter().map(String::as_str).collect();
            let list = &self.list;
            rows.retain(|key, row| {
                if wanted.contains(key.as_str()) {
                    true
                } else {
                    list.remove(&row.row);
                    false
                }
            });

            for (key, socket) in desired_keys.iter().zip(ordered.iter()) {
                let row = rows
                    .entry(key.clone())
                    .or_insert_with(|| SocketRow::new(socket));
                if refresh_rows {
                    row.update(socket);
                }
                let show = filter.matches(socket);
                if show {
                    visible += 1;
                }
                if row.row.is_visible() != show {
                    row.row.set_visible(show);
                    visibility_changed = true;
                }
            }

            // Correct only rows that moved or are new. A newly created row
            // has no GtkListBox parent and must be inserted, not removed.
            if order_changed {
                for (index, key) in desired_keys.iter().enumerate() {
                    if let Some(row) = rows.get(key) {
                        if row.row.parent().is_some() {
                            if row.row.index() == index as i32 {
                                continue;
                            }
                            list.remove(&row.row);
                        }
                        list.insert(&row.row, index as i32);
                    }
                }
            }
        }
        *self.order.borrow_mut() = desired_keys;

        if !(self.error.get() && total == 0) {
            if total == 0 {
                self.set_empty(Some(EMPTY_SOCKETS), false);
            } else if visible == 0 {
                self.set_empty(Some(EMPTY_MATCH), false);
            } else {
                self.set_empty(None, false);
            }
        }

        if (order_changed || visibility_changed) && position > 0.0 {
            // Let GTK lay out the new visibility/order before restoring the
            // scroll offset; otherwise the adjustment clamps to the old size.
            let adjustment = self.scrolled.vadjustment();
            glib::timeout_add_local_once(Duration::from_millis(20), move || {
                adjustment.set_value(position);
            });
        }
    }

    fn set_empty(&self, text: Option<&str>, error: bool) {
        match text {
            Some(text) => {
                set_label(&self.empty, text);
                self.empty.set_tooltip_text(Some(text));
                let context = self.empty.style_context();
                if error {
                    context.add_class("danger");
                } else {
                    context.remove_class("danger");
                }
                self.empty.show();
            }
            None => self.empty.hide(),
        }
    }

    fn show_footer(&self, text: &str, error: bool) {
        set_label(&self.status, text);
        self.status.set_tooltip_text(Some(text));
        let context = self.status.style_context();
        if error {
            context.add_class("danger");
        } else {
            context.remove_class("danger");
        }
        self.footer.show();
        self.status.show();
    }

    fn hide_footer(&self) {
        self.spinner.stop();
        self.spinner.hide();
        self.footer.hide();
    }
}

fn endpoint_problem(endpoint: &Endpoint) -> Option<String> {
    match endpoint {
        Endpoint::Unavailable => Some("当前会话不可用，无法读取套接字。".into()),
        Endpoint::Ftp(_) => Some("FTP 会话不支持网络监控。".into()),
        _ => None,
    }
}

#[cfg(any(windows, target_os = "macos"))]
fn collect(endpoint: &Endpoint) -> Result<Vec<Socket>> {
    if matches!(endpoint, Endpoint::Local) {
        return local_sockets(endpoint);
    }
    let mut sockets = read_sockets(endpoint)?;
    join_owners(endpoint, &mut sockets);
    Ok(sockets)
}

#[cfg(not(any(windows, target_os = "macos")))]
fn collect(endpoint: &Endpoint) -> Result<Vec<Socket>> {
    let mut sockets = read_sockets(endpoint)?;
    join_owners(endpoint, &mut sockets);
    Ok(sockets)
}

/// Local Windows uses `netstat -ano`; local macOS uses `lsof` field output and
/// falls back to `netstat`. Remote Linux sessions keep `ss`/`netstat` + `ps`.
#[cfg(any(windows, target_os = "macos"))]
fn local_sockets(endpoint: &Endpoint) -> Result<Vec<Socket>> {
    #[cfg(windows)]
    let mut sockets = {
        let output = exec_args(endpoint, "netstat.exe", &["-ano"], EXEC_TIMEOUT)?;
        parse_windows_netstat(&output)
    };
    #[cfg(target_os = "macos")]
    let mut sockets = local_macos_sockets(endpoint)?;
    attach_portable_owners(&mut sockets);
    Ok(sockets)
}

#[cfg(target_os = "macos")]
fn local_macos_sockets(endpoint: &Endpoint) -> Result<Vec<Socket>> {
    match exec_args(
        endpoint,
        "lsof",
        &["-nP", "-i", "-F", "pcPnT"],
        EXEC_TIMEOUT,
    ) {
        Ok(output) => Ok(parse_lsof_fields(&output)),
        Err(lsof_error) => {
            let tcp = exec_args(endpoint, "netstat", &["-anv", "-p", "tcp"], EXEC_TIMEOUT);
            let udp = exec_args(endpoint, "netstat", &["-anv", "-p", "udp"], EXEC_TIMEOUT);
            let mut sockets = Vec::new();
            let mut available = false;
            if let Ok(output) = tcp {
                available = true;
                sockets.extend(parse_macos_netstat(&output));
            }
            if let Ok(output) = udp {
                available = true;
                sockets.extend(parse_macos_netstat(&output));
            }
            if available {
                Ok(sockets)
            } else {
                Err(anyhow::anyhow!(
                    "无法读取套接字（lsof：{}）；netstat 也不可用。",
                    command_error(&lsof_error.to_string())
                ))
            }
        }
    }
}

#[cfg(any(windows, target_os = "macos"))]
fn attach_portable_owners(sockets: &mut [Socket]) {
    use std::sync::{LazyLock, Mutex};
    use sysinfo::{ProcessRefreshKind, ProcessesToUpdate, System, UpdateKind, Users};

    struct Book {
        system: System,
        users: Users,
    }

    static BOOK: LazyLock<Mutex<Book>> = LazyLock::new(|| {
        Mutex::new(Book {
            system: System::new(),
            users: Users::new_with_refreshed_list(),
        })
    });

    let Ok(mut book) = BOOK.lock() else {
        return;
    };
    let Book { system, users } = &mut *book;
    system.refresh_processes_specifics(
        ProcessesToUpdate::All,
        true,
        ProcessRefreshKind::nothing().with_user(UpdateKind::OnlyIfNotSet),
    );
    let owners: HashMap<u32, (String, String)> = system
        .processes()
        .iter()
        .map(|(pid, process)| {
            let user = process
                .user_id()
                .and_then(|uid| users.get_user_by_id(uid))
                .map(|user| user.name().to_string())
                .unwrap_or_default();
            (
                pid.as_u32(),
                (process.name().to_string_lossy().into_owned(), user),
            )
        })
        .collect();

    for socket in sockets.iter_mut() {
        for proc in &mut socket.procs {
            let Ok(pid) = proc.pid.parse::<u32>() else {
                continue;
            };
            let Some((name, user)) = owners.get(&pid) else {
                continue;
            };
            if proc.name.is_empty() {
                proc.name = name.clone();
            }
            if proc.owner.is_empty() {
                proc.owner = user.clone();
            }
        }
        socket.rebuild_search();
    }
}

#[cfg_attr(not(any(windows, target_os = "macos")), allow(dead_code))]
fn parse_windows_netstat(source: &str) -> Vec<Socket> {
    let mut sockets = Vec::new();
    for line in source.lines() {
        let mut parts = line.split_whitespace();
        let (Some(proto), Some(local), Some(peer)) = (parts.next(), parts.next(), parts.next())
        else {
            continue;
        };
        let proto = if proto.eq_ignore_ascii_case("tcp") {
            "TCP"
        } else if proto.eq_ignore_ascii_case("udp") {
            "UDP"
        } else {
            continue;
        };
        let rest: Vec<&str> = parts.collect();
        let (raw_state, pid) = if proto == "TCP" {
            if rest.len() < 2 {
                continue;
            }
            (rest[0], rest[1])
        } else {
            let Some(pid) = rest.last() else {
                continue;
            };
            ("UNCONN", *pid)
        };
        if pid.is_empty() || !pid.bytes().all(|byte| byte.is_ascii_digit()) {
            continue;
        }
        let state = normalize_socket_state(raw_state);
        let procs = vec![Proc {
            pid: pid.to_string(),
            name: String::new(),
            fd: String::new(),
            owner: String::new(),
        }];
        sockets.push(Socket::new(
            proto.to_string(),
            state,
            local.to_string(),
            peer.to_string(),
            procs,
        ));
    }
    sockets
}

/// Parse `lsof -nP -i -F pcPnT` field output. Each file descriptor starts a
/// record; the pid and command are inherited from the enclosing `p`/`c` lines.
#[cfg_attr(not(any(windows, target_os = "macos")), allow(dead_code))]
fn parse_lsof_fields(source: &str) -> Vec<Socket> {
    let mut sockets = Vec::new();
    let mut pid = String::new();
    let mut command = String::new();
    let mut fd = String::new();
    let mut proto = String::new();
    let mut name = String::new();
    let mut state = String::new();

    fn flush(
        sockets: &mut Vec<Socket>,
        pid: &str,
        command: &str,
        fd: &str,
        proto: &str,
        name: &str,
        state: &str,
    ) {
        if pid.is_empty() || name.is_empty() {
            return;
        }
        let proto = proto.to_ascii_uppercase();
        let proto = if proto.starts_with("TCP") {
            "TCP"
        } else if proto.starts_with("UDP") {
            "UDP"
        } else {
            return;
        };
        let (local, peer) = match name.split_once("->") {
            Some((local, peer)) => (local.trim(), peer.trim()),
            None => (name.trim(), "*:*"),
        };
        let state = if state.is_empty() {
            if proto == "UDP" { "UNCONN" } else { "" }
        } else {
            state
        };
        let procs = vec![Proc {
            pid: pid.to_string(),
            name: command.to_string(),
            fd: fd.to_string(),
            owner: String::new(),
        }];
        sockets.push(Socket::new(
            proto.to_string(),
            state.to_string(),
            local.to_string(),
            peer.to_string(),
            procs,
        ));
    }

    for line in source.lines() {
        let line = line.trim_end_matches('\r');
        let mut chars = line.chars();
        let Some(tag) = chars.next() else {
            continue;
        };
        let value = &line[tag.len_utf8()..];
        match tag {
            'p' => {
                flush(&mut sockets, &pid, &command, &fd, &proto, &name, &state);
                pid = value.to_string();
                command.clear();
                fd.clear();
                proto.clear();
                name.clear();
                state.clear();
            }
            'f' => {
                flush(&mut sockets, &pid, &command, &fd, &proto, &name, &state);
                fd = value.to_string();
                proto.clear();
                name.clear();
                state.clear();
            }
            'c' => command = value.to_string(),
            'P' => proto = value.to_string(),
            'n' => name = value.to_string(),
            'T' => {
                if let Some(state_text) = value.strip_prefix("ST=") {
                    state = normalize_socket_state(state_text);
                }
            }
            _ => {}
        }
    }
    flush(&mut sockets, &pid, &command, &fd, &proto, &name, &state);
    sockets
}

#[cfg_attr(not(any(windows, target_os = "macos")), allow(dead_code))]
fn parse_macos_netstat(source: &str) -> Vec<Socket> {
    let mut sockets = Vec::new();
    for line in source.lines() {
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() < 5 {
            continue;
        }
        let proto = parts[0].to_ascii_lowercase();
        let proto = if proto.starts_with("tcp") {
            "TCP"
        } else if proto.starts_with("udp") {
            "UDP"
        } else {
            continue;
        };
        let raw_state = parts.get(5).copied().unwrap_or("");
        let state = if raw_state.is_empty() && proto == "UDP" {
            "UNCONN".to_string()
        } else {
            normalize_socket_state(raw_state)
        };
        sockets.push(Socket::new(
            proto.to_string(),
            state,
            macos_netstat_address(parts[3]),
            macos_netstat_address(parts[4]),
            Vec::new(),
        ));
    }
    sockets
}

/// BSD `netstat` renders `host.port`; normalize to the `host:port` shape the
/// rest of the pane already displays.
#[cfg_attr(not(any(windows, target_os = "macos")), allow(dead_code))]
fn macos_netstat_address(value: &str) -> String {
    if value == "*.*" {
        return "*:*".to_string();
    }
    if let Some(index) = value.rfind('.') {
        let port = &value[index + 1..];
        if !port.is_empty() && port.bytes().all(|byte| byte.is_ascii_digit()) {
            return format!("{}:{}", &value[..index], port);
        }
    }
    value.to_string()
}

#[cfg_attr(not(any(windows, target_os = "macos")), allow(dead_code))]
fn normalize_socket_state(state: &str) -> String {
    let upper = state.trim().to_ascii_uppercase();
    match upper.as_str() {
        "LISTEN" | "LISTENING" => "LISTEN",
        "ESTAB" | "ESTABLISHED" => "ESTAB",
        "SYN_SENT" | "SYN-SENT" => "SYN-SENT",
        "SYN_RECV" | "SYN_RECEIVED" | "SYN-RECV" => "SYN-RECV",
        "TIME_WAIT" | "TIME-WAIT" => "TIME-WAIT",
        "CLOSE_WAIT" | "CLOSE-WAIT" => "CLOSE-WAIT",
        "FIN_WAIT_1" | "FIN-WAIT-1" => "FIN-WAIT-1",
        "FIN_WAIT_2" | "FIN-WAIT-2" => "FIN-WAIT-2",
        "LAST_ACK" | "LAST-ACK" => "LAST-ACK",
        "CLOSING" => "CLOSING",
        "CLOSED" | "CLOSE" => "CLOSE",
        "UNCONN" | "UNCONNECTED" | "UNBOUND" => "UNCONN",
        _ => return upper,
    }
    .to_string()
}

fn read_sockets(endpoint: &Endpoint) -> Result<Vec<Socket>> {
    let mut problems = Vec::new();

    match exec_args(endpoint, "ss", &["-tunap"], EXEC_TIMEOUT) {
        Ok(output) => match parse_ss(&output) {
            Parsed::Rows(rows) => return Ok(rows),
            Parsed::Empty => return Ok(Vec::new()),
            Parsed::Unknown => problems.push("ss 输出格式无法识别".to_string()),
        },
        Err(error) => problems.push(format!(
            "ss 不可用：{}",
            command_error(&format!("{error:#}"))
        )),
    }

    match exec_args(endpoint, "netstat", &["-tunap"], EXEC_TIMEOUT) {
        Ok(output) => match parse_netstat(&output) {
            Parsed::Rows(rows) => return Ok(rows),
            Parsed::Empty => return Ok(Vec::new()),
            Parsed::Unknown => problems.push("netstat 输出格式无法识别".to_string()),
        },
        Err(error) => problems.push(format!(
            "netstat 不可用：{}",
            command_error(&format!("{error:#}"))
        )),
    }

    anyhow::bail!(
        "无法读取套接字（{}）；请确认 iproute2 的 ss 或 net-tools 的 netstat 可用。",
        problems.join("；")
    )
}

fn join_owners(endpoint: &Endpoint, sockets: &mut [Socket]) {
    let pids: BTreeSet<String> = sockets
        .iter()
        .flat_map(|socket| socket.procs.iter())
        .map(|proc| proc.pid.clone())
        .filter(|pid| !pid.is_empty())
        .collect();
    if pids.is_empty() {
        return;
    }
    let csv = pids.into_iter().collect::<Vec<_>>().join(",");
    let args = ["-o", "pid=,user=,comm=", "-p", csv.as_str()];
    // A PID can disappear between the socket snapshot and this lookup, which
    // makes some `ps` builds exit non-zero after printing other rows.  Fall
    // back to the whole table once before giving up on owners.
    let output = exec_args(endpoint, "ps", &args, EXEC_TIMEOUT)
        .or_else(|_| exec_args(endpoint, "ps", &["-eo", "pid=,user=,comm="], EXEC_TIMEOUT));
    if let Ok(output) = output {
        let _ = apply_owner_output(sockets, &output);
    }
}

/// Returns true when at least one PID could be matched to a user.
fn apply_owner_output(sockets: &mut [Socket], output: &str) -> bool {
    let mut owners: HashMap<String, (String, String)> = HashMap::new();
    for line in output.lines() {
        let mut parts = line.split_whitespace();
        let (Some(pid), Some(user)) = (parts.next(), parts.next()) else {
            continue;
        };
        let comm = parts.collect::<Vec<_>>().join(" ");
        owners.insert(pid.to_string(), (user.to_string(), comm));
    }
    if owners.is_empty() {
        return false;
    }

    let mut found = false;
    for socket in sockets.iter_mut() {
        let mut changed = false;
        for proc in &mut socket.procs {
            if let Some((user, comm)) = owners.get(&proc.pid) {
                found = true;
                if proc.owner.as_str() != user {
                    proc.owner = user.clone();
                    changed = true;
                }
                if proc.name.is_empty() && !comm.is_empty() {
                    proc.name = comm.clone();
                    changed = true;
                }
            }
        }
        if changed {
            socket.rebuild_search();
        }
    }
    found
}

fn command_error(text: &str) -> String {
    let detail = compact_error(text);
    if detail.is_empty() {
        "命令失败".into()
    } else {
        detail
    }
}

fn compact_error(text: &str) -> String {
    let joined = text.split_whitespace().collect::<Vec<_>>().join(" ");
    const LIMIT: usize = 240;
    if joined.chars().count() <= LIMIT {
        return joined;
    }
    let mut short: String = joined.chars().take(LIMIT).collect();
    short.push('…');
    short
}

fn parse_ss(source: &str) -> Parsed {
    parse_source(source, &["netid", "state", "recv-q", "local"])
}

fn parse_netstat(source: &str) -> Parsed {
    parse_source(source, &["proto", "active", "recv-q"])
}

fn parse_source(source: &str, headers: &[&str]) -> Parsed {
    let mut rows = Vec::new();
    let mut recognized_header = false;
    for line in source.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let lower = line.to_ascii_lowercase();
        if headers.iter().any(|header| lower.starts_with(header)) {
            recognized_header = true;
            continue;
        }
        if let Some(socket) = parse_socket_line(line) {
            recognized_header = true;
            rows.push(socket);
        }
    }
    if !rows.is_empty() {
        Parsed::Rows(rows)
    } else if recognized_header {
        Parsed::Empty
    } else {
        Parsed::Unknown
    }
}

fn parse_socket_line(line: &str) -> Option<Socket> {
    let fields: Vec<&str> = line.split_whitespace().collect();
    if fields.len() < 5 {
        return None;
    }
    let token = fields[0].to_ascii_lowercase();
    let proto = if token.starts_with("tcp") {
        "TCP"
    } else if token.starts_with("udp") {
        "UDP"
    } else {
        return None;
    };

    // `ss -tunap`: Netid State Recv-Q Send-Q Local Peer Process.
    if let Some(state) = canonical_state(fields[1]) {
        if fields.len() < 6 {
            return None;
        }
        let local = fields[4].to_string();
        let peer = fields[5].to_string();
        let process = fields[6..].join(" ");
        let procs = parse_ss_processes(&process);
        return Some(Socket::new(proto.into(), state, local, peer, procs));
    }

    // `netstat -tunap`: Proto Recv-Q Send-Q Local Peer [State] [PID/Program].
    if !is_number(fields[1]) || fields.len() < 5 {
        return None;
    }
    let local = fields[3].to_string();
    let peer = fields[4].to_string();
    let mut rest = fields[5..].to_vec();
    let mut state = String::new();
    if let Some(first) = rest.first() {
        if let Some(canonical) = canonical_state(first) {
            state = canonical;
            rest.remove(0);
        }
    }
    if state.is_empty() && proto == "UDP" {
        // netstat leaves the State column blank for unconnected UDP sockets.
        state = "UNCONN".into();
    }
    let procs = parse_netstat_process(&rest.join(" "));
    Some(Socket::new(proto.into(), state, local, peer, procs))
}

fn canonical_state(token: &str) -> Option<String> {
    let normalized = token.trim().to_ascii_uppercase().replace('_', "-");
    let state = match normalized.as_str() {
        "LISTEN" => "LISTEN",
        "ESTAB" | "ESTABLISHED" => "ESTAB",
        "SYN-SENT" => "SYN-SENT",
        "SYN-RECV" => "SYN-RECV",
        "FIN-WAIT-1" | "FIN-WAIT1" => "FIN-WAIT-1",
        "FIN-WAIT-2" | "FIN-WAIT2" => "FIN-WAIT-2",
        "TIME-WAIT" | "TIMEWAIT" => "TIME-WAIT",
        "CLOSE-WAIT" | "CLOSEWAIT" => "CLOSE-WAIT",
        "LAST-ACK" | "LASTACK" => "LAST-ACK",
        "CLOSING" => "CLOSING",
        "CLOSE" => "CLOSE",
        "UNCONN" | "UNCONNECTED" => "UNCONN",
        _ => return None,
    };
    Some(state.to_string())
}

fn parse_ss_processes(text: &str) -> Vec<Proc> {
    let mut procs = Vec::new();
    let mut scan = text;
    while let Some(start) = scan.find("(\"") {
        let after = &scan[start + 2..];
        let Some(end) = after.find('"') else {
            break;
        };
        let name = &after[..end];
        let tail = &after[end + 1..];
        let scope = match tail.find("(\"") {
            Some(next) => &tail[..next],
            None => tail,
        };
        let pid = numeric_after(scope, "pid=").unwrap_or_default();
        let fd = numeric_after(scope, "fd=").unwrap_or_default();
        if !pid.is_empty() {
            push_proc(&mut procs, pid, name.to_string(), fd);
        }
        scan = tail;
    }
    procs
}

fn parse_netstat_process(text: &str) -> Vec<Proc> {
    let mut procs = Vec::new();
    for token in text.split_whitespace() {
        if let Some((pid, program)) = token.split_once('/') {
            if is_number(pid) {
                push_proc(
                    &mut procs,
                    pid.to_string(),
                    program.to_string(),
                    String::new(),
                );
            }
        }
    }
    procs
}

fn push_proc(procs: &mut Vec<Proc>, pid: String, name: String, fd: String) {
    if procs
        .iter()
        .any(|proc| proc.pid == pid && proc.fd == fd && proc.name == name)
    {
        return;
    }
    procs.push(Proc {
        pid,
        name,
        fd,
        owner: String::new(),
    });
}

fn numeric_after(text: &str, key: &str) -> Option<String> {
    let start = text.find(key)? + key.len();
    let digits: String = text[start..]
        .chars()
        .take_while(|ch| ch.is_ascii_digit())
        .collect();
    if digits.is_empty() {
        None
    } else {
        Some(digits)
    }
}

fn is_number(value: &str) -> bool {
    !value.is_empty() && value.chars().all(|ch| ch.is_ascii_digit())
}

fn split_addr(value: &str) -> (String, String) {
    let value = value.trim();
    if let Some(rest) = value.strip_prefix('[') {
        if let Some((host, port)) = rest.split_once("]:") {
            return (host.to_string(), port.to_string());
        }
        if let Some(host) = rest.strip_suffix(']') {
            return (host.to_string(), String::new());
        }
    }
    match value.rsplit_once(':') {
        Some((host, port)) => (host.to_string(), port.to_string()),
        None => (value.to_string(), String::new()),
    }
}

fn port_value(address: &str) -> u32 {
    split_addr(address).1.parse().unwrap_or(u32::MAX)
}

fn state_rank(state: &str) -> u8 {
    match state {
        "LISTEN" => 0,
        "ESTAB" => 1,
        "SYN-SENT" | "SYN-RECV" => 2,
        "TIME-WAIT" | "CLOSE-WAIT" | "FIN-WAIT-1" | "FIN-WAIT-2" => 3,
        "UNCONN" => 4,
        "" => 6,
        _ => 5,
    }
}

fn socket_order(left: &Socket, right: &Socket) -> Ordering {
    state_rank(&left.state)
        .cmp(&state_rank(&right.state))
        .then_with(|| left.proto.cmp(&right.proto))
        .then_with(|| port_value(&left.local).cmp(&port_value(&right.local)))
        .then_with(|| left.local.cmp(&right.local))
        .then_with(|| left.peer.cmp(&right.peer))
}

fn summarize(sockets: &[Socket]) -> (usize, usize, usize) {
    let total = sockets.len();
    let listening = sockets
        .iter()
        .filter(|socket| socket.state == "LISTEN")
        .count();
    let connected = sockets
        .iter()
        .filter(|socket| socket.state == "ESTAB")
        .count();
    (total, listening, connected)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SS_FIXTURE: &str = concat!(
        "Netid State  Recv-Q Send-Q Local Address:Port Peer Address:Port Process\n",
        "tcp   LISTEN 0      128    [::]:22            [::]:*          users:((\"sshd\",pid=900,fd=3))\n",
        "tcp   ESTAB  0      0      [::1]:22           [::1]:5555      users:((\"sshd\",pid=901,fd=4))\n",
        "udp   UNCONN 0      0      127.0.0.53:53      0.0.0.0:*       users:((\"systemd-resolve\",pid=700,fd=12),(\"systemd-resolve\",pid=701,fd=13))\n",
        "udp   UNCONN 0      0      0.0.0.0:5353       0.0.0.0:*\n",
        "tcp   TIME-WAIT 0   0      127.0.0.1:80       127.0.0.1:50000\n",
    );

    const NETSTAT_FIXTURE: &str = concat!(
        "Active Internet connections (servers and established)\n",
        "Proto Recv-Q Send-Q Local Address Foreign Address State PID/Program name\n",
        "tcp6 0 0 :::22 :::* LISTEN 900/sshd\n",
        "tcp 0 0 10.0.0.2:22 10.0.0.3:51322 ESTABLISHED 901/sshd\n",
        "udp 0 0 0.0.0.0:68 0.0.0.0:* 567/dhclient\n",
        "tcp 0 0 127.0.0.1:25 0.0.0.0:* LISTEN -\n",
    );

    fn rows(parsed: Parsed) -> Vec<Socket> {
        match parsed {
            Parsed::Rows(rows) => rows,
            other => panic!("expected socket rows, got {other:?}"),
        }
    }

    #[test]
    fn ss_parses_ipv6_missing_and_multiple_processes() {
        let sockets = rows(parse_ss(SS_FIXTURE));
        assert_eq!(sockets.len(), 5);

        assert_eq!(sockets[0].proto, "TCP");
        assert_eq!(sockets[0].state, "LISTEN");
        assert_eq!(sockets[0].local, "[::]:22");
        assert_eq!(sockets[0].peer, "[::]:*");
        assert_eq!(sockets[0].procs.len(), 1);
        assert_eq!(sockets[0].procs[0].pid, "900");
        assert_eq!(sockets[0].procs[0].name, "sshd");
        assert_eq!(sockets[0].procs[0].fd, "3");

        assert_eq!(sockets[2].procs.len(), 2);
        assert_eq!(sockets[2].procs[0].pid, "700");
        assert_eq!(sockets[2].procs[1].pid, "701");

        assert!(sockets[3].procs.is_empty());
        assert_eq!(sockets[3].process_text(), UNKNOWN_PROCESS);
        assert!(matches!(parse_ss(SS_FIXTURE), Parsed::Rows(_)));
    }

    #[test]
    fn ss_headers_only_is_empty_and_garbage_is_unknown() {
        assert!(matches!(
            parse_ss("Netid State Recv-Q Send-Q Local Address:Port Peer Address:Port\n"),
            Parsed::Empty
        ));
        assert!(matches!(
            parse_ss("not a socket listing\n"),
            Parsed::Unknown
        ));
        assert!(matches!(parse_ss(""), Parsed::Unknown));
    }

    #[test]
    fn netstat_fallback_normalizes_states_and_programs() {
        let sockets = rows(parse_netstat(NETSTAT_FIXTURE));
        assert_eq!(sockets.len(), 4);
        assert_eq!(sockets[0].proto, "TCP");
        assert_eq!(sockets[0].state, "LISTEN");
        assert_eq!(sockets[0].local, ":::22");
        assert_eq!(sockets[0].procs[0].pid, "900");
        assert_eq!(sockets[0].procs[0].name, "sshd");

        assert_eq!(sockets[1].state, "ESTAB");
        assert_eq!(sockets[1].procs[0].pid, "901");

        // Blank netstat UDP state is an unconnected socket, not an error.
        assert_eq!(sockets[2].state, "UNCONN");
        assert_eq!(sockets[2].procs[0].pid, "567");
        assert_eq!(sockets[2].procs[0].name, "dhclient");

        // `-` means netstat could not provide a process.
        assert!(sockets[3].procs.is_empty());
    }

    #[test]
    fn netstat_headers_only_is_empty() {
        let source = concat!(
            "Active Internet connections (only servers)\n",
            "Proto Recv-Q Send-Q Local Address Foreign Address State\n"
        );
        assert!(matches!(parse_netstat(source), Parsed::Empty));
    }

    #[test]
    fn process_parser_handles_spaces_missing_pid_and_dashes() {
        let procs = parse_ss_processes(
            "users:((\"my worker\",pid=42,fd=7),(\"x\",fd=9),(\"y\",pid=43,fd=8))",
        );
        assert_eq!(procs.len(), 2);
        assert_eq!(procs[0].name, "my worker");
        assert_eq!(procs[0].pid, "42");
        assert_eq!(procs[0].fd, "7");
        assert_eq!(procs[1].pid, "43");

        assert!(parse_netstat_process("-").is_empty());
        assert!(parse_netstat_process("users:((\"x\",pid=1,fd=2))").is_empty());
        assert_eq!(parse_netstat_process("1234/sshd")[0].name, "sshd");
    }

    #[test]
    fn split_address_handles_ipv6_and_wildcards() {
        assert_eq!(split_addr("[::]:22"), ("::".into(), "22".into()));
        assert_eq!(
            split_addr("[2001:db8::1]:443"),
            ("2001:db8::1".into(), "443".into())
        );
        assert_eq!(split_addr(":::22"), ("::".into(), "22".into()));
        assert_eq!(split_addr("*:*"), ("*".into(), "*".into()));
        assert_eq!(
            split_addr("127.0.0.1:631"),
            ("127.0.0.1".into(), "631".into())
        );
        assert_eq!(split_addr("[::]"), ("::".into(), "".into()));
    }

    #[test]
    fn filter_matches_address_port_state_pid_process_protocol_and_owner() {
        let mut sockets = rows(parse_ss(SS_FIXTURE));
        let _ = apply_owner_output(&mut sockets, "900 root sshd\n901 alice sshd\n");

        let all = Filter::new("", ProtocolFilter::All, StateFilter::All);
        assert!(sockets.iter().all(|socket| all.matches(socket)));

        let sshd = Filter::new("sshd", ProtocolFilter::All, StateFilter::All);
        assert_eq!(
            sockets.iter().filter(|socket| sshd.matches(socket)).count(),
            2
        );

        let pid = Filter::new("901", ProtocolFilter::All, StateFilter::All);
        assert_eq!(
            sockets.iter().filter(|socket| pid.matches(socket)).count(),
            1
        );

        let address = Filter::new("::1", ProtocolFilter::All, StateFilter::All);
        assert_eq!(
            sockets
                .iter()
                .filter(|socket| address.matches(socket))
                .count(),
            1
        );

        let port = Filter::new("5555", ProtocolFilter::All, StateFilter::All);
        assert_eq!(
            sockets.iter().filter(|socket| port.matches(socket)).count(),
            1
        );

        let owner = Filter::new("ALICE", ProtocolFilter::All, StateFilter::All);
        assert_eq!(
            sockets
                .iter()
                .filter(|socket| owner.matches(socket))
                .count(),
            1
        );

        let chinese_state = Filter::new("监听", ProtocolFilter::All, StateFilter::All);
        assert_eq!(
            sockets
                .iter()
                .filter(|socket| chinese_state.matches(socket))
                .count(),
            1
        );

        let udp = Filter::new("", ProtocolFilter::Udp, StateFilter::All);
        assert_eq!(
            sockets.iter().filter(|socket| udp.matches(socket)).count(),
            2
        );

        let listening = Filter::new("", ProtocolFilter::All, StateFilter::Listen);
        assert_eq!(
            sockets
                .iter()
                .filter(|socket| listening.matches(socket))
                .count(),
            1
        );

        let other = Filter::new("", ProtocolFilter::All, StateFilter::Other);
        assert_eq!(
            sockets
                .iter()
                .filter(|socket| other.matches(socket))
                .count(),
            0
        );
        let fin_wait = Socket::new(
            "TCP".into(),
            "FIN-WAIT-1".into(),
            "127.0.0.1:80".into(),
            "127.0.0.1:1".into(),
            Vec::new(),
        );
        assert!(other.matches(&fin_wait));
        assert!(!StateFilter::TimeWait.matches(&fin_wait.state));

        let combined = Filter::new("SSHD 900", ProtocolFilter::All, StateFilter::All);
        assert_eq!(
            sockets
                .iter()
                .filter(|socket| combined.matches(socket))
                .count(),
            1
        );
        let misses = Filter::new("sshd 901", ProtocolFilter::All, StateFilter::Listen);
        assert_eq!(
            sockets
                .iter()
                .filter(|socket| misses.matches(socket))
                .count(),
            0
        );
    }

    #[test]
    fn owner_join_fills_missing_names_and_is_searchable() {
        let mut sockets = rows(parse_ss(SS_FIXTURE));
        let joined = apply_owner_output(
            &mut sockets,
            " 900 root sshd\n 901 alice sshd\n 700 systemd-resolve resolve\n 701 systemd-resolve resolve\n",
        );
        assert!(joined);
        assert_eq!(sockets[0].procs[0].owner, "root");
        assert_eq!(sockets[1].procs[0].owner, "alice");
        assert_eq!(sockets[1].owner_text(), "alice");
        assert!(sockets[1].search.contains("alice"));
        assert_eq!(sockets[2].owner_text(), "systemd-resolve");

        assert!(!apply_owner_output(&mut sockets, "garbage\n"));
    }

    #[test]
    fn owner_join_replaces_missing_process_name() {
        let mut sockets = vec![Socket::new(
            "TCP".into(),
            "LISTEN".into(),
            "0.0.0.0:80".into(),
            "0.0.0.0:*".into(),
            vec![Proc {
                pid: "42".into(),
                name: String::new(),
                fd: "3".into(),
                owner: String::new(),
            }],
        )];
        assert!(apply_owner_output(
            &mut sockets,
            "42 www-data nginx worker\n"
        ));
        assert_eq!(sockets[0].procs[0].owner, "www-data");
        assert_eq!(sockets[0].process_text(), "nginx worker (PID 42)");
    }

    #[test]
    fn identity_keeps_sockets_that_share_a_tuple_and_pid() {
        let proc = |fd: &str| Proc {
            pid: "42".into(),
            name: "worker".into(),
            fd: fd.into(),
            owner: String::new(),
        };
        let first = Socket::new(
            "UDP".into(),
            "UNCONN".into(),
            "0.0.0.0:5353".into(),
            "0.0.0.0:*".into(),
            vec![proc("7")],
        );
        let second = Socket::new(
            "UDP".into(),
            "UNCONN".into(),
            "0.0.0.0:5353".into(),
            "0.0.0.0:*".into(),
            vec![proc("8")],
        );
        assert_ne!(first.identity(), second.identity());
    }

    #[test]
    fn summary_counts_lists_and_connections() {
        let sockets = rows(parse_ss(SS_FIXTURE));
        assert_eq!(summarize(&sockets), (5, 1, 1));
    }

    #[test]
    fn state_text_and_phrases_are_localized() {
        let socket = |state: &str| {
            Socket::new(
                "TCP".into(),
                state.into(),
                "127.0.0.1:80".into(),
                "127.0.0.1:1".into(),
                Vec::new(),
            )
        };
        assert_eq!(socket("LISTEN").state_text(), "监听");
        assert_eq!(socket("LISTEN").state_phrase(), "监听端口");
        assert_eq!(socket("ESTAB").state_phrase(), "已连接");
        assert_eq!(socket("UNCONN").state_text(), "未连接");
        assert_eq!(socket("").state_text(), "未知");
    }

    #[test]
    fn parses_windows_netstat_rows() {
        let source = concat!(
            "\r\n",
            "活动连接\r\n",
            "\r\n",
            "  协议  本地地址          外部地址        状态           PID\r\n",
            "  TCP    0.0.0.0:135            0.0.0.0:0              LISTENING       900\r\n",
            "  TCP    127.0.0.1:5354         127.0.0.1:5355         ESTABLISHED     4242\r\n",
            "  UDP    0.0.0.0:500            *:*                                    777\r\n",
        );
        let sockets = parse_windows_netstat(source);
        assert_eq!(sockets.len(), 3);
        assert_eq!(sockets[0].proto, "TCP");
        assert_eq!(sockets[0].state, "LISTEN");
        assert_eq!(sockets[0].local, "0.0.0.0:135");
        assert_eq!(sockets[0].peer, "0.0.0.0:0");
        assert_eq!(sockets[0].procs[0].pid, "900");
        assert_eq!(sockets[1].state, "ESTAB");
        assert_eq!(sockets[1].procs[0].pid, "4242");
        assert_eq!(sockets[2].proto, "UDP");
        assert_eq!(sockets[2].state, "UNCONN");
        assert_eq!(sockets[2].procs[0].pid, "777");
    }

    #[test]
    fn parses_lsof_field_output() {
        let source = concat!(
            "p528\n",
            "crapportd\n",
            "f4\n",
            "PTCP\n",
            "n*:49152\n",
            "TST=LISTEN\n",
            "p900\n",
            "cLeagueClient\n",
            "f22\n",
            "PTCP\n",
            "n192.168.1.9:49812->142.250.72.14:443\n",
            "TST=ESTABLISHED\n",
            "f23\n",
            "PUDP\n",
            "n*:5353\n",
            "TST=UNCONN\n",
        );
        let sockets = parse_lsof_fields(source);
        assert_eq!(sockets.len(), 3);
        assert_eq!(sockets[0].proto, "TCP");
        assert_eq!(sockets[0].state, "LISTEN");
        assert_eq!(sockets[0].local, "*:49152");
        assert_eq!(sockets[0].peer, "*:*");
        assert_eq!(sockets[0].procs[0].pid, "528");
        assert_eq!(sockets[0].procs[0].name, "rapportd");
        assert_eq!(sockets[0].procs[0].fd, "4");
        assert_eq!(sockets[1].state, "ESTAB");
        assert_eq!(sockets[1].local, "192.168.1.9:49812");
        assert_eq!(sockets[1].peer, "142.250.72.14:443");
        assert_eq!(sockets[2].proto, "UDP");
        assert_eq!(sockets[2].state, "UNCONN");
    }

    #[test]
    fn parses_macos_netstat_addresses() {
        let source = concat!(
            "Active Internet connections (including servers)\n",
            "Proto Recv-Q Send-Q  Local Address          Foreign Address        (state)\n",
            "tcp4       0      0  127.0.0.1.5432         *.*                    LISTEN\n",
            "tcp6       0      0  ::1.8080               fe80::1%lo0.50123      ESTABLISHED\n",
            "udp4       0      0  192.168.1.5.5353       *.*\n",
        );
        let sockets = parse_macos_netstat(source);
        assert_eq!(sockets.len(), 3);
        assert_eq!(sockets[0].proto, "TCP");
        assert_eq!(sockets[0].local, "127.0.0.1:5432");
        assert_eq!(sockets[0].peer, "*:*");
        assert_eq!(sockets[0].state, "LISTEN");
        assert_eq!(sockets[1].state, "ESTAB");
        assert_eq!(sockets[1].local, "::1:8080");
        assert_eq!(sockets[2].proto, "UDP");
        assert_eq!(sockets[2].state, "UNCONN");
    }
}
