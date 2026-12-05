//! Tools bound to the selected session; collectors run off the GTK main thread.

mod docker;
mod history;
mod metrics;
mod network;

use crate::{
    transport::{Endpoint, exec},
    ui,
};
use gtk::{glib, prelude::*};
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    time::{Duration, Instant},
};

const PROCESS_CMD: &str =
    "ps -eo pid=,ppid=,user=,pcpu=,pmem=,rss=,etime=,comm=,args= --sort=-pcpu 2>/dev/null";
const EXEC_TIMEOUT: Duration = Duration::from_secs(12);

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub enum Tool {
    Docker,
    Processes,
    History,
    Network,
    Metrics,
}

impl Tool {
    pub fn label(self) -> &'static str {
        match self {
            Self::Docker => "Docker",
            Self::Processes => "进程管理",
            Self::History => "历史命令",
            Self::Network => "网络连接",
            Self::Metrics => "指标监控",
        }
    }

    pub fn icon(self) -> &'static str {
        match self {
            Self::Docker => "container",
            Self::Processes => "list-tree",
            Self::History => "history",
            Self::Network => "network",
            Self::Metrics => "activity",
        }
    }
}

pub struct Monitor(Panel);

enum Panel {
    Docker(Rc<docker::DockerPane>),
    Network(Rc<network::NetworkPane>),
    Metrics(Rc<metrics::MetricsPane>),
    Processes(Rc<ProcessPane>),
    History(Rc<history::HistoryPane>),
}

impl Monitor {
    pub fn new(endpoint: Endpoint, tool: Tool) -> Self {
        Self(match tool {
            Tool::Docker => Panel::Docker(docker::DockerPane::new(endpoint)),
            Tool::Network => Panel::Network(network::NetworkPane::new(endpoint)),
            Tool::Metrics => Panel::Metrics(metrics::MetricsPane::new(endpoint)),
            Tool::Processes => Panel::Processes(ProcessPane::new(endpoint)),
            Tool::History => Panel::History(history::HistoryPane::new(endpoint)),
        })
    }

    pub fn widget(&self) -> &gtk::Box {
        match &self.0 {
            Panel::Docker(pane) => pane.widget(),
            Panel::Network(pane) => pane.widget(),
            Panel::Metrics(pane) => pane.widget(),
            Panel::Processes(pane) => &pane.root,
            Panel::History(pane) => pane.widget(),
        }
    }

    pub fn refresh(&self) {
        if !self.widget().is_mapped() {
            return;
        }
        match &self.0 {
            Panel::Docker(pane) => pane.refresh(),
            Panel::Network(pane) => pane.refresh(),
            Panel::Metrics(pane) => pane.refresh(),
            Panel::Processes(pane) => pane.refresh(),
            Panel::History(pane) => pane.refresh(),
        }
    }
}

fn heading(tool: Tool, subtitle: &str) -> (gtk::Box, gtk::Label, gtk::Button) {
    let header = gtk::Box::new(gtk::Orientation::Horizontal, 10);
    ui::class(&header, "tool-heading");
    let mark = gtk::Box::new(gtk::Orientation::Vertical, 0);
    ui::class(&mark, "panel-mark");
    mark.set_valign(gtk::Align::Center);
    mark.add(&ui::lucide(tool.icon(), 16, ui::Ink::Text));
    header.pack_start(&mark, false, false, 0);
    let copy = gtk::Box::new(gtk::Orientation::Vertical, 2);
    copy.pack_start(&ui::text(tool.label(), "tool-title"), false, false, 0);
    let subtitle = ui::narrow(subtitle, "tool-secondary");
    subtitle.set_max_width_chars(62);
    copy.pack_start(&subtitle, false, false, 0);
    header.pack_start(&copy, true, true, 0);
    let refresh = ui::lucide_button("refresh-cw", "刷新");
    let close = ui::lucide_button("x", "关闭工具面板");
    close.set_action_name(Some("win.close-dock"));
    header.pack_end(&close, false, false, 0);
    header.pack_end(&refresh, false, false, 0);
    (header, subtitle, refresh)
}

fn wire_refresh<T: 'static>(
    pane: &Rc<T>,
    root: &gtk::Box,
    button: &gtk::Button,
    seconds: u32,
    refresh: fn(&Rc<T>),
) {
    let interval = Duration::from_secs(u64::from(seconds).max(1));
    let last_request = Rc::new(Cell::new(None::<Instant>));
    let request = {
        let last_request = Rc::clone(&last_request);
        let weak = Rc::downgrade(pane);
        move || {
            let Some(pane) = weak.upgrade() else {
                return glib::ControlFlow::Break;
            };
            last_request.set(Some(Instant::now()));
            refresh(&pane);
            glib::ControlFlow::Continue
        }
    };
    let manual = request.clone();
    button.connect_clicked(move |_| {
        manual();
    });

    let timer = Rc::new(RefCell::new(None::<glib::SourceId>));
    root.connect_map({
        let timer = Rc::clone(&timer);
        move |_| {
            if timer.borrow().is_some() {
                return;
            }
            let tick = request.clone();
            let timer_state = Rc::downgrade(&timer);
            let source = glib::timeout_add_local(interval, move || {
                let flow = tick();
                if matches!(flow, glib::ControlFlow::Break)
                    && let Some(timer) = timer_state.upgrade()
                {
                    timer.take();
                }
                flow
            });
            timer.replace(Some(source));
            if last_request.get().is_none_or(|at| at.elapsed() >= interval) {
                request();
            }
        }
    });
    root.connect_unmap(move |_| {
        if let Some(id) = timer.borrow_mut().take() {
            id.remove();
        }
    });
}

// Keep at most one completed result per hidden pane. Its busy flag remains set
// until the result is applied, so remapping cannot queue a duplicate first load.
fn apply_when_mapped<T: 'static, S: 'static>(
    pane: &Rc<T>,
    root: &gtk::Box,
    result: S,
    apply: fn(&Rc<T>, S),
) {
    if root.is_mapped() {
        apply(pane, result);
        return;
    }
    let weak = Rc::downgrade(pane);
    let pending = Cell::new(Some(result));
    let handler = Rc::new(Cell::new(None));
    let id = root.connect_map({
        let handler = Rc::clone(&handler);
        move |root| {
            if let Some(id) = handler.take() {
                let result = pending.take();
                root.disconnect(id);
                if let (Some(pane), Some(result)) = (weak.upgrade(), result) {
                    apply(&pane, result);
                }
            }
        }
    });
    handler.set(Some(id));
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProcessSort {
    Memory,
    Cpu,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ProcessRow {
    pid: String,
    ppid: String,
    user: String,
    cpu: String,
    mem: String,
    rss: u64,
    etime: String,
    comm: String,
    args: String,
}

struct ProcessEntry {
    row: gtk::ListBoxRow,
    haystack: String,
}

struct ProcessPane {
    endpoint: Endpoint,
    root: gtk::Box,
    list: gtk::ListBox,
    scrolled: gtk::ScrolledWindow,
    subtitle: gtk::Label,
    status: gtk::Label,
    filter: gtk::SearchEntry,
    entries: RefCell<Vec<ProcessEntry>>,
    rows: RefCell<Vec<ProcessRow>>,
    sort: Cell<ProcessSort>,
    sort_buttons: RefCell<Vec<(ProcessSort, gtk::Button)>>,
    busy: Cell<bool>,
}

impl ProcessPane {
    fn new(endpoint: Endpoint) -> Rc<Self> {
        let root = gtk::Box::new(gtk::Orientation::Vertical, 10);
        ui::class(&root, "tool-panel");
        ui::bounds(&root, 10, 12, 10);

        let (header, subtitle, refresh_button) = heading(Tool::Processes, "正在读取进程…");
        root.pack_start(&header, false, false, 0);
        let filter = gtk::SearchEntry::new();
        filter.set_placeholder_text(Some("搜索进程名称、PID 或用户…"));
        filter.set_width_chars(10);
        root.pack_start(&filter, false, false, 0);

        let sort_row = gtk::Box::new(gtk::Orientation::Horizontal, 3);
        sort_row.set_homogeneous(true);
        ui::class(&sort_row, "process-sort");
        let mut sort_buttons = Vec::new();
        for (sort, label) in [(ProcessSort::Memory, "内存"), (ProcessSort::Cpu, "CPU")] {
            let button = gtk::Button::new();
            button.set_focus_on_click(false);
            ui::class(&button, "process-sort-button");
            let content = gtk::Box::new(gtk::Orientation::Horizontal, 6);
            content.pack_start(
                &ui::lucide(
                    if sort == ProcessSort::Memory {
                        "memory-stick"
                    } else {
                        "cpu"
                    },
                    13,
                    ui::Ink::Muted,
                ),
                false,
                false,
                0,
            );
            content.pack_start(&gtk::Label::new(Some(label)), false, false, 0);
            button.add(&content);
            if let Some(accessible) = button.accessible() {
                accessible.set_name(&format!("按{label}排序"));
            }
            button.set_tooltip_text(Some(&format!("按{label}占用排序")));
            sort_row.pack_start(&button, true, true, 0);
            sort_buttons.push((sort, button));
        }
        root.pack_start(&sort_row, false, false, 0);

        let list = gtk::ListBox::new();
        list.set_selection_mode(gtk::SelectionMode::None);
        ui::class(&list, "tool-list");
        list.set_activate_on_single_click(false);
        let scrolled = gtk::ScrolledWindow::new(gtk::Adjustment::NONE, gtk::Adjustment::NONE);
        scrolled.set_policy(gtk::PolicyType::Never, gtk::PolicyType::Automatic);
        scrolled.set_vexpand(true);
        scrolled.set_hexpand(true);
        scrolled.add(&list);
        root.pack_start(&scrolled, true, true, 0);

        let status = ui::text("", "tool-secondary");
        status.set_line_wrap(true);
        status.set_line_wrap_mode(gtk::pango::WrapMode::WordChar);
        status.set_no_show_all(true);
        root.pack_start(&status, false, false, 0);
        root.show_all();

        let pane = Rc::new(Self {
            endpoint,
            root,
            list,
            scrolled,
            subtitle,
            status,
            filter: filter.clone(),
            entries: RefCell::new(Vec::new()),
            rows: RefCell::new(Vec::new()),
            sort: Cell::new(ProcessSort::Memory),
            sort_buttons: RefCell::new(sort_buttons),
            busy: Cell::new(false),
        });

        let weak = Rc::downgrade(&pane);
        filter.connect_search_changed(move |filter| {
            if let Some(pane) = weak.upgrade() {
                pane.apply_filter(&filter.text());
            }
        });
        for (sort, button) in pane.sort_buttons.borrow().iter() {
            let sort = *sort;
            let weak = Rc::downgrade(&pane);
            button.connect_clicked(move |_| {
                if let Some(pane) = weak.upgrade() {
                    pane.set_sort(sort);
                }
            });
        }
        pane.set_sort(ProcessSort::Memory);
        wire_refresh(&pane, &pane.root, &refresh_button, 4, Self::refresh);
        pane
    }

    fn set_sort(self: &Rc<Self>, sort: ProcessSort) {
        self.sort.set(sort);
        for (kind, button) in self.sort_buttons.borrow().iter() {
            if *kind == sort {
                ui::class(button, "active");
            } else {
                button.style_context().remove_class("active");
            }
        }
        self.render_rows();
    }

    fn refresh(self: &Rc<Self>) {
        if !self.root.is_mapped() || self.busy.replace(true) {
            return;
        }
        self.subtitle.set_text("正在读取进程…");
        let endpoint = self.endpoint.clone();
        let weak = Rc::downgrade(self);
        ui::background_work(
            move || collect_processes(&endpoint),
            move |result| {
                let Some(pane) = weak.upgrade() else {
                    return;
                };
                apply_when_mapped(&pane, &pane.root, result, Self::apply);
            },
        );
    }

    fn apply(self: &Rc<Self>, result: ui::TaskResult<Vec<ProcessRow>>) {
        self.busy.set(false);
        let source = if matches!(self.endpoint, Endpoint::Ssh(_)) {
            "远程"
        } else {
            "本机"
        };
        match result {
            Ok(rows) => {
                self.subtitle
                    .set_text(&format!("共 {} 个进程 · {source}", rows.len()));
                self.set_status("", false);
                let changed = *self.rows.borrow() != rows;
                if changed {
                    self.rows.replace(rows);
                    self.render_rows();
                } else {
                    self.apply_filter(&self.filter.text());
                }
            }
            Err(error) => {
                self.subtitle.set_text("读取失败");
                let detail: String = error.to_string().chars().take(260).collect();
                self.set_status(&detail, true);
            }
        }
    }

    fn render_rows(&self) {
        let scroll_position = self.scrolled.vadjustment().value();
        for child in self.list.children() {
            self.list.remove(&child);
        }
        self.entries.borrow_mut().clear();
        let mut rows = self.rows.borrow().clone();
        match self.sort.get() {
            ProcessSort::Memory => rows.sort_by(|a, b| b.rss.cmp(&a.rss)),
            ProcessSort::Cpu => rows.sort_by(|a, b| {
                b.cpu
                    .parse::<f64>()
                    .unwrap_or(0.0)
                    .total_cmp(&a.cpu.parse::<f64>().unwrap_or(0.0))
            }),
        }
        for process in rows {
            self.add_process(process);
        }
        self.list.show_all();
        self.apply_filter(&self.filter.text());
        if scroll_position > 0.0 {
            let adjustment = self.scrolled.vadjustment();
            glib::timeout_add_local_once(Duration::from_millis(20), move || {
                adjustment.set_value(scroll_position);
            });
        }
    }

    fn add_process(&self, process: ProcessRow) {
        let card = gtk::Box::new(gtk::Orientation::Vertical, 5);
        ui::class(&card, "process-card");
        let top = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        let name = ui::narrow(&process.comm, "tool-item-title");
        name.set_hexpand(true);
        top.pack_start(&name, true, true, 0);
        let pid = ui::text(&format!("PID {}", process.pid), "process-pid");
        top.pack_end(&pid, false, false, 0);
        card.add(&top);

        let meta = ui::text(
            &format!("{} · {}", process.user, process.etime),
            "tool-secondary",
        );
        card.add(&meta);

        let stats = gtk::Box::new(gtk::Orientation::Horizontal, 10);
        let memory = ui::text(
            &format!(
                "内存 {} · {}%",
                format_kb(process.rss),
                format_percent(process.mem.parse::<f64>().unwrap_or(0.0))
            ),
            "process-memory",
        );
        let cpu = ui::text(
            &format!(
                "CPU {}%",
                format_percent(process.cpu.parse::<f64>().unwrap_or(0.0))
            ),
            "process-cpu",
        );
        stats.pack_start(&memory, true, true, 0);
        stats.pack_end(&cpu, false, false, 0);
        card.add(&stats);

        let bars = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        for (class, fraction) in [
            (
                "process-bar-memory",
                process.mem.parse::<f64>().unwrap_or(0.0) / 100.0,
            ),
            (
                "process-bar-cpu",
                process.cpu.parse::<f64>().unwrap_or(0.0) / 100.0,
            ),
        ] {
            let bar = gtk::ProgressBar::new();
            bar.set_show_text(false);
            bar.set_hexpand(true);
            bar.set_size_request(-1, 4);
            bar.set_fraction(fraction.clamp(0.0, 1.0));
            ui::class(&bar, "process-bar");
            ui::class(&bar, class);
            bars.pack_start(&bar, true, true, 0);
        }
        card.add(&bars);

        let row = gtk::ListBoxRow::new();
        row.set_activatable(false);
        row.set_selectable(false);
        ui::class(&row, "process-row");
        row.add(&card);
        let tooltip = if process.args.is_empty() {
            process.comm.clone()
        } else {
            format!(
                "{}\nPID {} · PPID {}\n{}",
                process.comm, process.pid, process.ppid, process.args
            )
        };
        row.set_tooltip_text(Some(&tooltip));
        self.list.add(&row);
        let haystack = format!(
            "{} {} {} {} {}",
            process.comm, process.pid, process.ppid, process.user, process.args
        )
        .to_lowercase();
        self.entries
            .borrow_mut()
            .push(ProcessEntry { row, haystack });
    }

    fn apply_filter(&self, keyword: &str) {
        let keyword = keyword.trim().to_lowercase();
        let mut matches = 0;
        for entry in self.entries.borrow().iter() {
            let visible = keyword.is_empty() || entry.haystack.contains(&keyword);
            entry.row.set_visible(visible);
            if visible {
                matches += 1;
            }
        }
        if !keyword.is_empty() {
            self.status.set_text(&format!("匹配 {matches} 个进程"));
            self.status.set_visible(true);
        } else if self.status.text().starts_with("匹配") {
            self.status.set_visible(false);
        }
    }

    fn set_status(&self, text: &str, error: bool) {
        let context = self.status.style_context();
        context.remove_class("danger");
        if error {
            context.add_class("danger");
        }
        self.status.set_text(text);
        self.status.set_visible(!text.is_empty());
    }
}

// A local Windows or macOS session has no guaranteed GNU `ps`, so its process
// list comes from sysinfo. Remote SSH sessions keep the Linux `ps` collector.
#[cfg(any(windows, target_os = "macos"))]
fn collect_processes(endpoint: &Endpoint) -> ui::TaskResult<Vec<ProcessRow>> {
    if matches!(endpoint, Endpoint::Local) {
        return local_processes();
    }
    let output = exec(endpoint, PROCESS_CMD, EXEC_TIMEOUT)?;
    Ok(parse_processes(&output))
}

#[cfg(not(any(windows, target_os = "macos")))]
fn collect_processes(endpoint: &Endpoint) -> ui::TaskResult<Vec<ProcessRow>> {
    let output = exec(endpoint, PROCESS_CMD, EXEC_TIMEOUT)?;
    Ok(parse_processes(&output))
}

#[cfg(any(windows, target_os = "macos"))]
fn local_processes() -> ui::TaskResult<Vec<ProcessRow>> {
    use std::sync::{LazyLock, Mutex};
    use sysinfo::{ProcessRefreshKind, ProcessesToUpdate, System, UpdateKind, Users};

    struct ProcessState {
        system: System,
        users: Users,
    }

    static STATE: LazyLock<Mutex<ProcessState>> = LazyLock::new(|| {
        Mutex::new(ProcessState {
            system: System::new(),
            users: Users::new_with_refreshed_list(),
        })
    });
    let mut state = STATE
        .lock()
        .map_err(|_| anyhow::anyhow!("进程采样状态不可用"))?;
    let ProcessState { system, users } = &mut *state;
    system.refresh_processes_specifics(
        ProcessesToUpdate::All,
        true,
        ProcessRefreshKind::nothing()
            .with_memory()
            .with_cpu()
            .with_user(UpdateKind::OnlyIfNotSet)
            .with_cmd(UpdateKind::OnlyIfNotSet),
    );
    system.refresh_memory();
    let total_memory = system.total_memory();

    let mut rows = Vec::with_capacity(system.processes().len());
    for (pid, process) in system.processes() {
        let memory = process.memory();
        let mem = if total_memory > 0 {
            memory as f64 * 100.0 / total_memory as f64
        } else {
            0.0
        };
        let user = process
            .user_id()
            .and_then(|uid| users.get_user_by_id(uid))
            .map(|user| user.name().to_string())
            .unwrap_or_default();
        let comm = process.name().to_string_lossy().into_owned();
        let args = if process.cmd().is_empty() {
            comm.clone()
        } else {
            process
                .cmd()
                .iter()
                .map(|arg| arg.to_string_lossy())
                .collect::<Vec<_>>()
                .join(" ")
        };
        rows.push(ProcessRow {
            pid: pid.as_u32().to_string(),
            ppid: process
                .parent()
                .map(|parent| parent.as_u32().to_string())
                .unwrap_or_default(),
            user,
            cpu: format!("{:.1}", f64::from(process.cpu_usage())),
            mem: format!("{mem:.1}"),
            rss: memory / 1024,
            etime: format_etime(process.run_time()),
            comm,
            args,
        });
    }
    Ok(rows)
}

/// Format a run time the way GNU `ps` renders `etime`.
#[cfg_attr(not(any(windows, target_os = "macos")), allow(dead_code))]
fn format_etime(seconds: u64) -> String {
    let days = seconds / 86_400;
    let hours = (seconds % 86_400) / 3_600;
    let minutes = (seconds % 3_600) / 60;
    let rest = seconds % 60;
    if days > 0 {
        format!("{days}-{hours:02}:{minutes:02}:{rest:02}")
    } else {
        format!("{hours:02}:{minutes:02}:{rest:02}")
    }
}

fn format_kb(kb: u64) -> String {
    let bytes = kb as f64 * 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    const GB: f64 = 1024.0 * MB;
    if bytes >= GB {
        format!("{:.2} GB", bytes / GB)
    } else if bytes >= MB {
        format!("{:.1} MB", bytes / MB)
    } else {
        format!("{:.0} KB", kb as f64)
    }
}

fn format_percent(value: f64) -> String {
    if value >= 100.0 {
        format!("{value:.0}")
    } else {
        format!("{value:.1}")
    }
}

fn parse_processes(source: &str) -> Vec<ProcessRow> {
    source.lines().filter_map(parse_process_line).collect()
}

fn parse_process_line(line: &str) -> Option<ProcessRow> {
    let (pid, rest) = split_field(line)?;
    let (ppid, rest) = split_field(rest)?;
    let (user, rest) = split_field(rest)?;
    let (cpu, rest) = split_field(rest)?;
    let (mem, rest) = split_field(rest)?;
    let (rss, rest) = split_field(rest)?;
    let (etime, rest) = split_field(rest)?;
    let (comm, args) = split_field(rest)?;

    if !is_number(pid)
        || !is_number(ppid)
        || cpu.parse::<f64>().is_err()
        || mem.parse::<f64>().is_err()
        || rss.parse::<u64>().is_err()
    {
        return None;
    }

    Some(ProcessRow {
        pid: pid.to_string(),
        ppid: ppid.to_string(),
        user: user.to_string(),
        cpu: cpu.to_string(),
        mem: mem.to_string(),
        rss: rss.parse().ok()?,
        etime: etime.to_string(),
        comm: comm.to_string(),
        args: args.to_string(),
    })
}

fn split_field(input: &str) -> Option<(&str, &str)> {
    let input = input.trim_start();
    if input.is_empty() {
        return None;
    }
    match input.char_indices().find(|(_, ch)| ch.is_whitespace()) {
        Some((index, _)) => Some((&input[..index], input[index..].trim_start())),
        None => Some((input, "")),
    }
}

fn is_number(value: &str) -> bool {
    !value.is_empty() && value.chars().all(|ch| ch.is_ascii_digit())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn process_rows_parse_leading_space_and_multiword_args() {
        let source = concat!(
            "  PID header is not a process\n",
            "   12     1 root       0.0  0.1   2048  01:02:03 bash     /bin/bash -l\n",
            "  333    12 ming      12.5  2.3 524288  2-03:04:05 node     /usr/bin/node --inspect server.js\n",
        );
        let rows = parse_processes(source);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].pid, "12");
        assert_eq!(rows[0].ppid, "1");
        assert_eq!(rows[0].user, "root");
        assert_eq!(rows[0].etime, "01:02:03");
        assert_eq!(rows[0].rss, 2048);
        assert_eq!(rows[0].args, "/bin/bash -l");
        assert_eq!(rows[1].cpu, "12.5");
        assert_eq!(rows[1].rss, 524288);
        assert_eq!(rows[1].args, "/usr/bin/node --inspect server.js");
    }

    #[test]
    fn tool_labels_are_chinese_and_icons_are_bundled() {
        assert_eq!(Tool::Docker.label(), "Docker");
        assert_eq!(Tool::Processes.label(), "进程管理");
        assert_eq!(Tool::History.label(), "历史命令");
        assert_eq!(Tool::Network.label(), "网络连接");
        for tool in [
            Tool::Docker,
            Tool::Processes,
            Tool::History,
            Tool::Network,
            Tool::Metrics,
        ] {
            assert!(ui::has_icon(tool.icon()), "missing icon {}", tool.icon());
        }
    }

    #[test]
    fn memory_formatting_uses_binary_units() {
        assert_eq!(format_kb(512), "512 KB");
        assert_eq!(format_kb(2048), "2.0 MB");
        assert_eq!(format_kb(2 * 1024 * 1024), "2.00 GB");
    }

    #[test]
    fn portable_run_time_matches_ps_etime() {
        assert_eq!(format_etime(0), "00:00:00");
        assert_eq!(format_etime(3_723), "01:02:03");
        assert_eq!(format_etime(2 * 86_400 + 11_045), "2-03:04:05");
    }
}
