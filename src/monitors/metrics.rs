//! System metrics pane: host, CPU, memory, GPU and per-interface throughput.
//!
//! A single fixed, read-only shell script collects one Linux snapshot through
//! the authenticated endpoint.  The GTK widgets are built once; every refresh
//! only updates existing labels and progress bars, so the dock keeps its scroll
//! position.  Rates come from counter deltas between two snapshots together
//! with the measured sample time.  A missing counter, a first sample or a
//! counter reset is reported as "—", never as a fake zero.

use gtk::prelude::*;
use gtk::{glib, pango};
use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    rc::Rc,
    time::Duration,
};

use super::{Tool, apply_when_mapped, heading, wire_refresh};
use crate::transport::{Endpoint, exec};
use crate::ui;

const EXEC_TIMEOUT: Duration = Duration::from_secs(8);
const REFRESH_SECONDS: u32 = 3;
const MAX_CORE_ROWS: usize = 64;

/// One pass over `/proc`, `/sys` and `nvidia-smi`.
///
/// Everything is read-only and every section is independent: a missing tool
/// leaves its marker empty instead of failing the whole snapshot.  Timestamps
/// are taken at the start of the collection so rate intervals reflect the
/// actual sample time rather than the UI poll interval.
const SNAPSHOT_CMD: &str = r#"
printf '%s\n' '@@TIME'
ts=$(date +%s%N 2>/dev/null)
case "$ts" in
  ''|*[!0-9]*) ts=$(date +%s 2>/dev/null); case "$ts" in ''|*[!0-9]*) ts=0 ;; *) ts="${ts}000000000" ;; esac ;;
esac
printf '%s\n' "$ts"
printf '%s\n' '@@HOST'
uname -n 2>/dev/null
uname -r 2>/dev/null
uname -m 2>/dev/null
uname -s 2>/dev/null
printf '%s\n' '@@OS'
cat /etc/os-release 2>/dev/null
printf '%s\n' '@@UPTIME'
cat /proc/uptime 2>/dev/null
printf '%s\n' '@@LOAD'
cat /proc/loadavg 2>/dev/null
printf '%s\n' '@@CPUMODEL'
grep -m1 -E '^(model name|Model|Hardware|cpu model)[[:space:]]*:' /proc/cpuinfo 2>/dev/null
printf '%s\n' '@@NPROC'
getconf _NPROCESSORS_ONLN 2>/dev/null || nproc 2>/dev/null || grep -c '^processor[[:space:]]*:' /proc/cpuinfo 2>/dev/null
printf '%s\n' '@@STAT'
cat /proc/stat 2>/dev/null
printf '%s\n' '@@MEM'
cat /proc/meminfo 2>/dev/null
printf '%s\n' '@@NET'
cat /proc/net/dev 2>/dev/null
printf '%s\n' '@@LINK'
for iface in /sys/class/net/*; do
  [ -e "$iface" ] || continue
  name=${iface##*/}
  state=$(cat "$iface/operstate" 2>/dev/null)
  speed=$(cat "$iface/speed" 2>/dev/null)
  printf '%s|%s|%s\n' "$name" "$state" "$speed"
done
printf '%s\n' '@@NVIDIA'
if command -v nvidia-smi >/dev/null 2>&1; then
  nvidia-smi --query-gpu=name,utilization.gpu,memory.used,memory.total,temperature.gpu --format=csv,noheader,nounits 2>/dev/null
fi
printf '%s\n' '@@SYSGPU'
for card in /sys/class/drm/card*; do
  [ -d "$card/device" ] || continue
  name=${card##*/}
  case "$name" in card[0-9]*) ;; *) continue ;; esac
  case "$name" in *-*) continue ;; esac
  base="$card/device"
  driver=$(basename "$(readlink -f "$base/driver" 2>/dev/null)" 2>/dev/null)
  vendor=$(cat "$base/vendor" 2>/dev/null)
  device=$(cat "$base/device" 2>/dev/null)
  product=$(cat "$base/product_name" 2>/dev/null)
  busy=$(cat "$base/gpu_busy_percent" 2>/dev/null)
  used=$(cat "$base/mem_info_vram_used" 2>/dev/null)
  total=$(cat "$base/mem_info_vram_total" 2>/dev/null)
  temp=''
  for hw in "$base"/hwmon/hwmon*; do
    if [ -r "$hw/temp1_input" ]; then
      temp=$(cat "$hw/temp1_input" 2>/dev/null)
      break
    fi
  done
  printf '%s|%s|%s|%s|%s|%s|%s|%s|%s\n' "$name" "$driver" "$vendor" "$device" "$product" "$busy" "$used" "$total" "$temp"
done
exit 0
"#;

// ---------------------------------------------------------------------------
// Parsed snapshot
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct CpuCounters {
    total: u64,
    idle: u64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct LoadAvg {
    one: f64,
    five: f64,
    fifteen: f64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct MemInfo {
    total: u64,
    available: u64,
    swap_total: u64,
    swap_free: u64,
}

impl MemInfo {
    fn used(self) -> u64 {
        self.total.saturating_sub(self.available)
    }

    fn swap_used(self) -> u64 {
        self.swap_total.saturating_sub(self.swap_free)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct HostInfo {
    hostname: String,
    kernel: String,
    arch: String,
    distro: String,
    uptime: Option<u64>,
}

#[derive(Clone, Debug, Default, PartialEq)]
struct GpuInfo {
    name: String,
    driver: String,
    utilization: Option<f64>,
    mem_used: Option<u64>,
    mem_total: Option<u64>,
    temp: Option<f64>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct NetIface {
    name: String,
    rx_bytes: u64,
    tx_bytes: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct LinkInfo {
    state: String,
    speed: Option<u64>,
}

#[derive(Debug, Default)]
struct Sample {
    at_ns: Option<u64>,
    cpu: Option<CpuCounters>,
    cores: Vec<CpuCounters>,
    nets: HashMap<String, (u64, u64)>,
    /// Filled by the sysinfo collector; `None` keeps the `/proc` counter path.
    cpu_usage: Option<f64>,
    core_usage: Vec<f64>,
}

#[derive(Debug, Default)]
struct Snapshot {
    sample: Sample,
    host: HostInfo,
    cpu_model: Option<String>,
    nproc: Option<u64>,
    load: Option<LoadAvg>,
    memory: Option<MemInfo>,
    gpus: Vec<GpuInfo>,
    links: HashMap<String, LinkInfo>,
    interfaces: Vec<NetIface>,
}

#[derive(Clone, Debug, Default, PartialEq)]
struct NetView {
    name: String,
    state: String,
    speed: Option<u64>,
    rx_rate: Option<f64>,
    tx_rate: Option<f64>,
    rx_total: u64,
    tx_total: u64,
}

// ---------------------------------------------------------------------------
// Widgets
// ---------------------------------------------------------------------------

/// A metrics pane bound to exactly one session endpoint.
pub(super) struct MetricsPane {
    endpoint: Endpoint,
    root: gtk::Box,
    subtitle: gtk::Label,
    refresh_button: gtk::Button,
    scrolled: gtk::ScrolledWindow,
    busy: Cell<bool>,
    previous: RefCell<Option<Sample>>,

    host: gtk::Label,
    distro: gtk::Label,
    arch: gtk::Label,
    uptime: gtk::Label,

    cpu_model: gtk::Label,
    cpu_cores: gtk::Label,
    ring: Ring,
    cpu_load: gtk::Label,
    cpu_avg: gtk::Label,
    cpu_bar: gtk::ProgressBar,
    cpu_note: gtk::Label,
    core_label: gtk::Label,
    core_expander: gtk::Expander,
    core_grid: gtk::Grid,
    core_rows: RefCell<Vec<CoreRow>>,

    ram_ring: Ring,
    ram: Meter,
    swap: Meter,

    gpu_count: gtk::Label,
    gpu_empty: gtk::Label,
    gpu_list: gtk::Box,
    gpu_rows: RefCell<Vec<GpuRow>>,

    net_count: gtk::Label,
    net_empty: gtk::Label,
    net_list: gtk::Box,
    net_rows: RefCell<Vec<NetRow>>,
}

struct CoreRow {
    name: gtk::Label,
    bar: gtk::ProgressBar,
    pct: gtk::Label,
}

struct GpuRow {
    container: gtk::Box,
    name: gtk::Label,
    key: String,
    temp: gtk::Label,
    bar: gtk::ProgressBar,
    usage: gtk::Label,
    meta: gtk::Label,
}

struct NetRow {
    container: gtk::Box,
    name: gtk::Label,
    key: String,
    rx: gtk::Label,
    tx: gtk::Label,
}

struct Meter {
    value: gtk::Label,
    bar: gtk::ProgressBar,
    pct: gtk::Label,
}

struct Card {
    root: gtk::Box,
    head: gtk::Box,
    body: gtk::Box,
}

struct Ring {
    area: gtk::DrawingArea,
    overlay: gtk::Overlay,
    value: gtk::Label,
    fraction: Rc<Cell<f64>>,
    label: &'static str,
}

// ---------------------------------------------------------------------------
// Construction
// ---------------------------------------------------------------------------

impl MetricsPane {
    pub(super) fn new(endpoint: Endpoint) -> Rc<Self> {
        let root = gtk::Box::new(gtk::Orientation::Vertical, 10);
        ui::class(&root, "tool-panel");
        root.set_size_request(260, -1);
        ui::bounds(&root, 10, 12, 10);
        let (header, subtitle, refresh_button) =
            heading(Tool::Metrics, "系统概况 · CPU、内存、GPU 与网络");
        root.pack_start(&header, false, false, 0);

        let body = gtk::Box::new(gtk::Orientation::Vertical, 10);
        ui::bounds(&body, 2, 0, 6);
        let scrolled = ui::scrolled();
        scrolled.add(&body);
        root.pack_start(&scrolled, true, true, 0);

        // System card -------------------------------------------------------
        let system = card("系统", "monitor");
        let facts = gtk::Grid::new();
        facts.set_row_spacing(10);
        facts.set_column_spacing(16);
        facts.set_column_homogeneous(true);
        facts.set_hexpand(true);
        let host = add_fact(&facts, 0, 0, "monitor", "主机");
        let arch = add_fact(&facts, 0, 1, "cpu", "架构");
        let distro = add_fact(&facts, 2, 0, "hard-drive", "系统");
        let uptime = add_fact(&facts, 2, 1, "clock", "运行时长");
        system.body.add(&facts);
        body.add(&system.root);

        // CPU card ----------------------------------------------------------
        let cpu = card("CPU", "cpu");
        let cpu_cores = chip("—");
        cpu.head.pack_end(&cpu_cores, false, false, 0);
        let cpu_model = wide_label("—", "tool-secondary");
        cpu.body.add(&cpu_model);

        let cpu_top = hbox(12);
        let ring = Ring::new("CPU 使用率");
        cpu_top.pack_start(&ring.overlay, false, false, 0);
        let cpu_side = vbox(4);
        cpu_side.set_hexpand(true);
        cpu_side.set_valign(gtk::Align::Center);
        let avg_row = hbox(6);
        avg_row.pack_start(&ui::lucide("activity", 13, ui::Ink::Muted), false, false, 0);
        let avg_name = ui::text("平均使用率", "tool-secondary");
        avg_name.set_hexpand(true);
        let cpu_avg = ui::text("—", "tool-mono");
        ui::class(&cpu_avg, "tool-good");
        cpu_avg.set_xalign(1.0);
        avg_row.pack_start(&avg_name, true, true, 0);
        avg_row.pack_end(&cpu_avg, false, false, 0);
        cpu_side.pack_start(&avg_row, false, false, 0);
        let cpu_bar = progress_bar();
        cpu_side.pack_start(&cpu_bar, false, false, 0);
        let load_row = hbox(6);
        load_row.pack_start(&ui::lucide("clock", 12, ui::Ink::Muted), false, false, 0);
        let cpu_load = wide_label("负载 —", "tool-secondary");
        cpu_load.set_max_width_chars(28);
        load_row.add(&cpu_load);
        let cpu_note = ui::text("", "tool-secondary");
        cpu_note.set_line_wrap(true);
        cpu_note.set_max_width_chars(24);
        cpu_side.pack_start(&load_row, false, false, 0);
        cpu_side.pack_start(&cpu_note, false, false, 0);
        cpu_top.pack_start(&cpu_side, true, true, 0);
        cpu.body.add(&cpu_top);

        let core_label = ui::text("各核心", "tool-secondary");
        let core_expander = gtk::Expander::new(None::<&str>);
        core_expander.set_label_widget(Some(&core_label));
        let core_grid = gtk::Grid::new();
        core_grid.set_column_spacing(8);
        core_grid.set_row_spacing(6);
        core_grid.set_hexpand(true);
        core_expander.add(&core_grid);
        cpu.body.add(&core_expander);
        body.add(&cpu.root);

        // Memory card -------------------------------------------------------
        let memory = card("内存", "memory-stick");
        let ram_top = hbox(10);
        let ram_ring = Ring::new("内存使用率");
        let (ram_box, ram) = meter_body("RAM");
        ram_box.set_hexpand(true);
        ram_top.pack_start(&ram_ring.overlay, false, false, 0);
        ram_top.pack_start(&ram_box, true, true, 0);
        memory.body.add(&ram_top);
        let rule = gtk::Separator::new(gtk::Orientation::Horizontal);
        ui::class(&rule, "rule");
        memory.body.add(&rule);
        let swap = meter(&memory.body, "Swap");
        body.add(&memory.root);

        // GPU card ----------------------------------------------------------
        let gpu = card("GPU", "gauge");
        let gpu_count = chip("—");
        gpu.head.pack_end(&gpu_count, false, false, 0);
        let gpu_empty = empty_label("尚未读取 GPU 信息");
        gpu.body.add(&gpu_empty);
        let gpu_list = vbox(6);
        gpu.body.add(&gpu_list);
        body.add(&gpu.root);

        // Network card ------------------------------------------------------
        let network = card("网络", "network");
        let net_count = chip("—");
        network.head.pack_end(&net_count, false, false, 0);
        let net_empty = empty_label("尚未读取网络接口");
        network.body.add(&net_empty);
        let net_list = vbox(6);
        network.body.add(&net_list);
        body.add(&network.root);

        root.show_all();
        // show_all() runs last for the initial placeholders; dynamic
        // visibility is set explicitly from now on.
        gpu_empty.set_text("正在读取 GPU 信息…");
        net_empty.set_text("正在读取网络接口…");
        cpu_note.set_visible(false);
        cpu_bar.set_visible(false);
        ram.unavailable("—");
        swap.unavailable("—");

        let pane = Rc::new(Self {
            endpoint,
            root,
            subtitle,
            refresh_button,
            scrolled,
            busy: Cell::new(false),
            previous: RefCell::new(None),
            host,
            distro,
            arch,
            uptime,
            cpu_model,
            cpu_cores,
            ring,
            cpu_load,
            cpu_avg,
            cpu_bar,
            cpu_note,
            core_label,
            core_expander,
            core_grid,
            core_rows: RefCell::new(Vec::new()),
            ram_ring,
            ram,
            swap,
            gpu_count,
            gpu_empty,
            gpu_list,
            gpu_rows: RefCell::new(Vec::new()),
            net_count,
            net_empty,
            net_list,
            net_rows: RefCell::new(Vec::new()),
        });
        wire_refresh(
            &pane,
            &pane.root,
            &pane.refresh_button,
            REFRESH_SECONDS,
            Self::refresh,
        );
        pane
    }

    pub(super) fn widget(&self) -> &gtk::Box {
        &self.root
    }

    /// One collector at a time; a pending refresh is simply dropped.
    pub(super) fn refresh(self: &Rc<Self>) {
        if !self.root.is_mapped() || self.busy.get() {
            return;
        }
        if let Some(reason) = self.unavailable_reason() {
            self.subtitle.set_text(reason);
            return;
        }
        self.busy.set(true);
        self.refresh_button.set_sensitive(false);
        self.subtitle.set_text("正在读取系统指标…");

        let endpoint = self.endpoint.clone();
        let need_baseline = self.previous.borrow().is_none();
        let weak = Rc::downgrade(self);
        ui::background_work(
            move || -> ui::TaskResult<(Option<Snapshot>, Snapshot)> {
                let first = collect_snapshot(&endpoint)?;
                if !need_baseline {
                    return Ok((None, first));
                }
                // CPU and interface rates are deltas; without a baseline the
                // first view would be empty. Sample again after a short gap.
                std::thread::sleep(std::time::Duration::from_millis(300));
                let second = collect_snapshot(&endpoint)?;
                Ok((Some(first), second))
            },
            move |result| {
                let Some(pane) = weak.upgrade() else {
                    return;
                };
                apply_when_mapped(&pane, &pane.root, result, Self::apply_collection);
            },
        );
    }

    fn apply_collection(self: &Rc<Self>, result: ui::TaskResult<(Option<Snapshot>, Snapshot)>) {
        self.busy.set(false);
        self.refresh_button.set_sensitive(true);
        match result {
            Ok((baseline, snapshot)) => {
                if let Some(baseline) = baseline {
                    *self.previous.borrow_mut() = Some(baseline.sample);
                }
                self.apply(snapshot);
            }
            Err(error) => self.fail(&error),
        }
    }

    fn unavailable_reason(&self) -> Option<&'static str> {
        match &self.endpoint {
            Endpoint::Unavailable => Some("当前会话不可用，无法读取系统指标"),
            Endpoint::Ftp(_) => Some("FTP 会话不支持系统指标"),
            _ => None,
        }
    }

    fn fail(&self, error: &anyhow::Error) {
        let detail = clean_error(error);
        let full = format!("{error:#}");
        self.subtitle.set_text(&format!("读取失败 · {detail}"));
        self.subtitle.set_tooltip_text(Some(&full));
    }

    fn apply(self: &Rc<Self>, snapshot: Snapshot) {
        let Snapshot {
            sample,
            host,
            cpu_model,
            nproc,
            load,
            memory,
            gpus,
            links,
            interfaces,
        } = snapshot;

        let first_sample = self.previous.borrow().is_none();
        let cpu_present = sample.cpu.is_some() || sample.cpu_usage.is_some();
        let (cpu_usage, core_usage, net_views) = {
            let previous = self.previous.borrow();
            let prev = previous.as_ref();
            let elapsed = elapsed_seconds(prev.and_then(|s| s.at_ns), sample.at_ns);
            let cpu_usage = sample
                .cpu_usage
                .or_else(|| cpu_usage(prev.and_then(|s| s.cpu), sample.cpu));
            let core_usage = if sample.core_usage.is_empty() {
                let previous_cores = prev.map(|s| s.cores.as_slice()).unwrap_or(&[]);
                per_core_usage(previous_cores, &sample.cores)
            } else {
                sample.core_usage.iter().map(|value| Some(*value)).collect()
            };

            let mut views = Vec::new();
            for iface in interfaces
                .iter()
                .filter(|iface| is_visible_interface(iface, links.get(&iface.name)))
            {
                let prior = prev.and_then(|s| s.nets.get(&iface.name).copied());
                let rx_rate = transfer_rate(prior.map(|(rx, _)| rx), iface.rx_bytes, elapsed);
                let tx_rate = transfer_rate(prior.map(|(_, tx)| tx), iface.tx_bytes, elapsed);
                let link = links.get(&iface.name);
                views.push(NetView {
                    name: iface.name.clone(),
                    state: link.map(|l| l.state.clone()).unwrap_or_default(),
                    speed: link.and_then(|l| l.speed),
                    rx_rate,
                    tx_rate,
                    rx_total: iface.rx_bytes,
                    tx_total: iface.tx_bytes,
                });
            }
            (cpu_usage, core_usage, views)
        };

        self.update_host(&host);
        self.update_cpu(
            &cpu_model,
            nproc,
            cpu_usage,
            &core_usage,
            &sample.cores,
            load,
            cpu_present,
            first_sample,
        );
        self.update_memory(memory.as_ref());
        self.update_gpus(&gpus);
        self.update_network(&net_views);

        let source = self.source_label();
        self.subtitle.set_text(&format!(
            "{source} · 更新于 {} · 每 {REFRESH_SECONDS} 秒刷新",
            format_clock()
        ));
        self.subtitle.set_tooltip_text(None);

        *self.previous.borrow_mut() = Some(sample);
        // CPU and interface rates are deltas; the first snapshot cannot show them.
        // Take one more sample shortly after so the panel is never blank on open.
        if first_sample {
            let weak = Rc::downgrade(self);
            glib::timeout_add_local_once(std::time::Duration::from_millis(1200), move || {
                if let Some(pane) = weak.upgrade()
                    && pane.root.is_mapped()
                {
                    pane.refresh();
                }
            });
        }
    }

    fn source_label(&self) -> &'static str {
        match &self.endpoint {
            Endpoint::Local => "本机",
            Endpoint::Ssh(_) => "远程",
            Endpoint::Ftp(_) => "FTP",
            Endpoint::Unavailable => "不可用",
        }
    }

    fn update_host(&self, host: &HostInfo) {
        let hostname = text_or_dash(&host.hostname);
        self.host.set_text(hostname);
        let kernel = host.kernel.trim();
        let host_tip = if kernel.is_empty() {
            hostname.to_string()
        } else {
            format!("{hostname}\n内核 {kernel}")
        };
        self.host.set_tooltip_text(Some(host_tip.as_str()));

        let distro = if host.distro.trim().is_empty() {
            "未知发行版"
        } else {
            host.distro.trim()
        };
        self.distro.set_text(distro);
        self.distro.set_tooltip_text(Some(distro));

        set_value(&self.arch, text_or_dash(&host.arch));
        let uptime = format_uptime(host.uptime);
        self.uptime.set_text(&uptime);
    }

    #[allow(clippy::too_many_arguments)]
    fn update_cpu(
        &self,
        model: &Option<String>,
        nproc: Option<u64>,
        usage: Option<f64>,
        core_usage: &[Option<f64>],
        cores: &[CpuCounters],
        load: Option<LoadAvg>,
        cpu_present: bool,
        first_sample: bool,
    ) {
        let model_text = model
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .unwrap_or("未知 CPU");
        self.cpu_model.set_text(model_text);
        self.cpu_model.set_tooltip_text(Some(model_text));

        self.cpu_cores.set_text(&match nproc {
            Some(count) if count > 0 => format!("{count} 核"),
            _ => "核心数未知".to_string(),
        });

        self.ring.set(usage);
        self.cpu_avg.set_text(&format_percent(usage));
        self.cpu_bar.set_visible(usage.is_some());
        self.cpu_bar.set_fraction(
            usage
                .map(|value| (value / 100.0).clamp(0.0, 1.0))
                .unwrap_or(0.0),
        );
        let load_text = match load {
            Some(load) => format!(
                "负载 {:.2} · {:.2} · {:.2}",
                load.one, load.five, load.fifteen
            ),
            None => "负载 —".to_string(),
        };
        self.cpu_load.set_text(&load_text);
        self.cpu_load.set_tooltip_text(Some(load_text.as_str()));

        if usage.is_some() {
            self.cpu_note.set_visible(false);
        } else {
            let note = if !cpu_present {
                "CPU 统计不可用"
            } else if first_sample {
                "首次采样，使用率将在下次刷新后显示"
            } else {
                "使用率数据不可用"
            };
            self.cpu_note.set_text(note);
            self.cpu_note.set_visible(true);
        }

        let shown = cores.len().min(MAX_CORE_ROWS);
        self.core_expander.set_visible(shown > 0);
        if shown > 0 {
            self.core_label.set_text(&if cores.len() > MAX_CORE_ROWS {
                format!("各核心（前 {MAX_CORE_ROWS} / 共 {}）", cores.len())
            } else {
                format!("各核心（{}）", cores.len())
            });
            if self.core_rows.borrow().len() != shown {
                self.rebuild_cores(shown);
            }
            for (row, usage) in self.core_rows.borrow().iter().zip(core_usage.iter()) {
                row.set(*usage);
            }
        }
    }

    fn rebuild_cores(&self, shown: usize) {
        for child in self.core_grid.children() {
            self.core_grid.remove(&child);
        }
        let mut rows = self.core_rows.borrow_mut();
        rows.clear();
        for index in 0..shown {
            let name = ui::text(&format!("核 {index}"), "tool-secondary");
            name.set_width_chars(4);
            let bar = progress_bar();
            let pct = ui::text("—", "tool-mono");
            pct.set_width_chars(4);
            pct.set_xalign(1.0);
            self.core_grid.attach(&name, 0, index as i32, 1, 1);
            self.core_grid.attach(&bar, 1, index as i32, 1, 1);
            self.core_grid.attach(&pct, 2, index as i32, 1, 1);
            rows.push(CoreRow { name, bar, pct });
        }
        self.core_grid.show_all();
        for row in rows.iter() {
            row.bar.set_visible(false);
        }
    }

    fn update_memory(&self, memory: Option<&MemInfo>) {
        match memory {
            Some(memory) if memory.total > 0 => {
                let used = memory.used();
                self.ram.show(used, memory.total);
                self.ram_ring
                    .set(Some(used as f64 / memory.total as f64 * 100.0));
                if memory.swap_total > 0 {
                    self.swap.show(memory.swap_used(), memory.swap_total);
                } else {
                    self.swap.unavailable("未配置");
                }
            }
            _ => {
                self.ram.unavailable("—");
                self.ram_ring.set(None);
                self.swap.unavailable("—");
            }
        }
    }

    fn update_gpus(&self, gpus: &[GpuInfo]) {
        self.gpu_count.set_text(&if gpus.is_empty() {
            "—".to_string()
        } else {
            format!("{} 个", gpus.len())
        });
        self.gpu_empty.set_visible(gpus.is_empty());
        self.gpu_list.set_visible(!gpus.is_empty());

        if gpus.is_empty() {
            self.gpu_empty.set_text(
                "未检测到可用的 GPU 指标。\n需要 nvidia-smi，或可读的 /sys/class/drm GPU 文件。",
            );
            let mut rows = self.gpu_rows.borrow_mut();
            clear_children(&self.gpu_list);
            rows.clear();
            return;
        }

        let rebuild = {
            let rows = self.gpu_rows.borrow();
            rows.len() != gpus.len() || rows.iter().zip(gpus).any(|(row, gpu)| row.key != gpu.name)
        };
        if rebuild {
            self.rebuild_gpus(gpus);
        }
        for (row, gpu) in self.gpu_rows.borrow().iter().zip(gpus) {
            row.bind(gpu);
        }
    }

    fn rebuild_gpus(&self, gpus: &[GpuInfo]) {
        let position = self.scrolled.vadjustment().value();
        let mut rows = self.gpu_rows.borrow_mut();
        clear_children(&self.gpu_list);
        rows.clear();
        for _ in gpus {
            let row = GpuRow::new();
            self.gpu_list.add(&row.container);
            rows.push(row);
        }
        self.gpu_list.show_all();
        for row in rows.iter() {
            row.bar.set_visible(false);
        }
        drop(rows);
        restore_scroll(&self.scrolled, position);
    }

    fn update_network(&self, views: &[NetView]) {
        self.net_count.set_text(&if views.is_empty() {
            "—".to_string()
        } else {
            format!("{} 个", views.len())
        });
        self.net_empty.set_visible(views.is_empty());
        self.net_list.set_visible(!views.is_empty());

        if views.is_empty() {
            self.net_empty
                .set_text("未发现可用的网络接口。\n（回环、已关闭接口与容器网桥不参与吞吐统计）");
            let mut rows = self.net_rows.borrow_mut();
            clear_children(&self.net_list);
            rows.clear();
            return;
        }

        let rebuild = {
            let rows = self.net_rows.borrow();
            rows.len() != views.len()
                || rows
                    .iter()
                    .zip(views)
                    .any(|(row, view)| row.key != view.name)
        };
        if rebuild {
            self.rebuild_networks(views);
        }
        for (row, view) in self.net_rows.borrow().iter().zip(views) {
            row.bind(view);
        }
    }

    fn rebuild_networks(&self, views: &[NetView]) {
        let position = self.scrolled.vadjustment().value();
        let mut rows = self.net_rows.borrow_mut();
        clear_children(&self.net_list);
        rows.clear();
        for _ in views {
            let row = NetRow::new();
            self.net_list.add(&row.container);
            rows.push(row);
        }
        self.net_list.show_all();
        drop(rows);
        restore_scroll(&self.scrolled, position);
    }
}

// ---------------------------------------------------------------------------
// Row widgets
// ---------------------------------------------------------------------------

impl CoreRow {
    fn set(&self, usage: Option<f64>) {
        self.pct.set_text(&format_percent(usage));
        self.bar.set_visible(usage.is_some());
        self.bar.set_fraction(
            usage
                .map(|value| (value / 100.0).clamp(0.0, 1.0))
                .unwrap_or(0.0),
        );
        let tooltip = match usage {
            Some(_) => format!("{} 本次采样使用率", self.name.text()),
            None => format!("{} 使用率不可用", self.name.text()),
        };
        self.name.set_tooltip_text(Some(tooltip.as_str()));
    }
}

impl GpuRow {
    fn new() -> Self {
        let container = vbox(3);
        ui::class(&container, "tool-row");

        let top = hbox(6);
        top.pack_start(&ui::lucide("gauge", 14, ui::Ink::Muted), false, false, 0);
        let name = wide_label("—", "tool-secondary");
        name.set_hexpand(true);
        let usage = ui::text("—", "tool-mono");
        ui::class(&usage, "tool-good");
        usage.set_width_chars(4);
        usage.set_xalign(1.0);
        top.pack_start(&name, true, true, 0);
        top.pack_end(&usage, false, false, 0);
        container.add(&top);

        let bar = progress_bar();
        container.add(&bar);

        let meta_row = hbox(6);
        meta_row.pack_start(&ui::lucide("database", 12, ui::Ink::Muted), false, false, 0);
        let meta = wide_label("—", "tool-secondary");
        meta.set_hexpand(true);
        let temp = chip("—");
        ui::class(&temp, "tool-good");
        meta_row.pack_start(&meta, true, true, 0);
        meta_row.pack_end(&temp, false, false, 0);
        container.add(&meta_row);

        Self {
            container,
            name,
            key: String::new(),
            temp,
            bar,
            usage,
            meta,
        }
    }

    fn bind(&self, gpu: &GpuInfo) {
        self.name.set_text(&gpu.name);
        self.name.set_tooltip_text(Some(gpu.name.as_str()));

        let temp = gpu.temp.map(|value| format!("{value:.0}°C"));
        self.temp.set_visible(temp.is_some());
        if let Some(temp) = &temp {
            self.temp.set_text(temp);
        }

        match gpu.utilization {
            Some(value) => {
                self.bar.set_fraction((value / 100.0).clamp(0.0, 1.0));
                self.usage.set_text(&format_percent(Some(value)));
                self.bar.set_visible(true);
            }
            None => {
                self.bar.set_visible(false);
                self.usage.set_text("—");
            }
        }

        let vram = format_vram(gpu.mem_used, gpu.mem_total);
        self.meta.set_text(&vram);
        let tooltip = if gpu.driver.trim().is_empty() {
            vram
        } else {
            format!("{vram}\n驱动 {}", gpu.driver.trim())
        };
        self.meta.set_tooltip_text(Some(tooltip.as_str()));
    }
}

impl NetRow {
    fn new() -> Self {
        let container = hbox(8);
        ui::class(&container, "tool-row");
        ui::bounds(&container, 3, 2, 3);

        let name = wide_label("—", "tool-secondary");
        name.set_hexpand(true);
        container.pack_start(&name, true, true, 0);

        let rates = hbox(10);
        let up = hbox(3);
        up.pack_start(
            &ui::lucide("arrow-up", 12, ui::Ink::Accent),
            false,
            false,
            0,
        );
        let tx = ui::text("—", "tool-mono");
        ui::class(&tx, "tool-good");
        up.add(&tx);
        let down = hbox(3);
        down.pack_start(
            &ui::lucide("arrow-down", 12, ui::Ink::Info),
            false,
            false,
            0,
        );
        let rx = ui::text("—", "tool-mono");
        ui::class(&rx, "tool-info");
        down.add(&rx);
        rates.pack_start(&up, false, false, 0);
        rates.pack_start(&down, false, false, 0);
        container.pack_end(&rates, false, false, 0);

        Self {
            container,
            name,
            key: String::new(),
            rx,
            tx,
        }
    }

    fn bind(&self, view: &NetView) {
        self.name.set_text(&view.name);
        self.name.set_tooltip_text(Some(view.name.as_str()));
        self.rx
            .set_text(&format!("↓ {}", format_rate(view.rx_rate)));
        self.tx
            .set_text(&format!("↑ {}", format_rate(view.tx_rate)));
        let link = format_link(&view.state, view.speed);
        let tooltip = if view.rx_rate.is_none() || view.tx_rate.is_none() {
            format!(
                "{} · {}\n速率将在下一次采样后显示\n累计 RX {} / TX {}",
                view.name,
                link,
                format_bytes(view.rx_total),
                format_bytes(view.tx_total)
            )
        } else {
            format!(
                "{} · {}\nRX {} / TX {}\n累计 RX {} / TX {}",
                view.name,
                link,
                format_rate(view.rx_rate),
                format_rate(view.tx_rate),
                format_bytes(view.rx_total),
                format_bytes(view.tx_total)
            )
        };
        self.container.set_tooltip_text(Some(tooltip.as_str()));
    }
}

impl Meter {
    fn show(&self, used: u64, total: u64) {
        let fraction = if total == 0 {
            0.0
        } else {
            (used as f64 / total as f64).clamp(0.0, 1.0)
        };
        self.value
            .set_text(&format!("{} / {}", format_bytes(used), format_bytes(total)));
        self.bar.set_fraction(fraction);
        self.bar.set_visible(true);
        self.pct.set_text(&format!("{:.0}%", fraction * 100.0));
        self.pct.set_visible(true);
    }

    fn unavailable(&self, text: &str) {
        self.value.set_text(text);
        self.bar.set_visible(false);
        self.pct.set_visible(false);
    }
}

impl Ring {
    fn new(label: &'static str) -> Self {
        let area = gtk::DrawingArea::new();
        area.set_size_request(74, 74);
        let fraction = Rc::new(Cell::new(0.0));
        let shared = fraction.clone();
        area.connect_draw(move |area, cr| {
            draw_ring(area, cr, shared.get());
            glib::Propagation::Proceed
        });

        let stack = gtk::Box::new(gtk::Orientation::Vertical, 0);
        stack.set_halign(gtk::Align::Center);
        stack.set_valign(gtk::Align::Center);
        let value = ui::text("—", "ring-value");
        value.set_xalign(0.5);
        value.set_halign(gtk::Align::Center);
        let suffix = ui::text("%", "ring-suffix");
        suffix.set_xalign(0.5);
        suffix.set_halign(gtk::Align::Center);
        stack.add(&value);
        stack.add(&suffix);

        let overlay = gtk::Overlay::new();
        overlay.set_size_request(74, 74);
        overlay.add(&area);
        overlay.add_overlay(&stack);

        Self {
            area,
            overlay,
            value,
            fraction,
            label,
        }
    }

    fn set(&self, usage: Option<f64>) {
        let fraction = usage
            .map(|value| (value / 100.0).clamp(0.0, 1.0))
            .unwrap_or(0.0);
        self.fraction.set(fraction);
        self.value.set_text(&match usage {
            Some(percent) => format!("{percent:.0}"),
            None => "—".to_string(),
        });
        self.area.queue_draw();
        let tooltip = if usage.is_some() {
            format!("{}（本次采样）", self.label)
        } else {
            format!("{}：等待下一次采样", self.label)
        };
        self.overlay.set_tooltip_text(Some(tooltip.as_str()));
    }
}

fn draw_ring(area: &gtk::DrawingArea, cr: &gtk::cairo::Context, fraction: f64) {
    let allocation = area.allocation();
    let size = f64::from(allocation.width().min(allocation.height()));
    if size <= 0.0 {
        return;
    }
    let center_x = f64::from(allocation.width()) / 2.0;
    let center_y = f64::from(allocation.height()) / 2.0;
    let line_width = (size * 0.075).clamp(4.0, 7.0);
    let radius = (size - line_width) / 2.0;
    let style = area.style_context();
    let accent = style
        .lookup_color("accent")
        .unwrap_or_else(|| style.color(gtk::StateFlags::NORMAL));
    let track = style
        .lookup_color("muted")
        .unwrap_or_else(|| style.color(gtk::StateFlags::NORMAL));

    cr.set_line_width(line_width);
    cr.set_line_cap(gtk::cairo::LineCap::Round);
    cr.set_source_rgba(track.red(), track.green(), track.blue(), 0.30);
    cr.arc(center_x, center_y, radius, 0.0, std::f64::consts::TAU);
    let _ = cr.stroke();

    if fraction > 0.0 {
        let start = -std::f64::consts::FRAC_PI_2;
        cr.set_source_rgba(accent.red(), accent.green(), accent.blue(), 1.0);
        cr.arc(
            center_x,
            center_y,
            radius,
            start,
            start + std::f64::consts::TAU * fraction.clamp(0.0, 1.0),
        );
        let _ = cr.stroke();
    }
}

// ---------------------------------------------------------------------------
// Small widget helpers
// ---------------------------------------------------------------------------

fn card(title: &str, icon_name: &str) -> Card {
    let root = gtk::Box::new(gtk::Orientation::Vertical, 5);
    ui::class(&root, "tool-card");
    root.set_margin_bottom(2);
    root.set_hexpand(true);

    let head = hbox(7);
    ui::class(&head, "tool-card-head");
    let icon = ui::lucide(icon_name, 15, ui::Ink::Muted);
    head.pack_start(&icon, false, false, 0);
    let label = ui::text(title, "tool-card-title");
    label.set_hexpand(true);
    label.set_xalign(0.0);
    head.pack_start(&label, true, true, 0);
    root.pack_start(&head, false, false, 0);

    let body = gtk::Box::new(gtk::Orientation::Vertical, 6);
    ui::class(&body, "tool-card-body");
    body.set_hexpand(true);
    root.pack_start(&body, false, false, 0);

    Card { root, head, body }
}

fn meter(body: &gtk::Box, title: &str) -> Meter {
    let (wrapper, meter) = meter_body(title);
    body.add(&wrapper);
    meter
}

fn meter_body(title: &str) -> (gtk::Box, Meter) {
    let wrapper = vbox(4);
    let head = hbox(6);
    let name = ui::text(title, "tool-secondary");
    name.set_hexpand(true);
    let pct = ui::text("—", "tool-secondary");
    ui::class(&pct, "tool-good");
    pct.set_xalign(1.0);
    head.pack_start(&name, true, true, 0);
    head.pack_end(&pct, false, false, 0);
    wrapper.add(&head);

    let bar = progress_bar();
    wrapper.add(&bar);

    let foot = hbox(6);
    let value = wide_label("—", "tool-mono");
    value.set_xalign(1.0);
    value.set_max_width_chars(24);
    foot.pack_end(&value, false, false, 0);
    wrapper.add(&foot);

    (wrapper, Meter { value, bar, pct })
}

fn add_fact(grid: &gtk::Grid, row: i32, column: i32, icon: &str, name: &str) -> gtk::Label {
    let key_row = hbox(5);
    key_row.pack_start(&ui::lucide(icon, 12, ui::Ink::Muted), false, false, 0);
    let key = ui::text(name, "tool-secondary");
    key.set_xalign(0.0);
    key_row.add(&key);
    grid.attach(&key_row, column, row, 1, 1);
    let value = wide_label("—", "tool-mono");
    value.set_xalign(0.0);
    value.set_hexpand(true);
    value.set_max_width_chars(18);
    grid.attach(&value, column, row + 1, 1, 1);
    value
}

fn wide_label(value: &str, class: &str) -> gtk::Label {
    let label = ui::text(value, class);
    label.set_ellipsize(pango::EllipsizeMode::End);
    label.set_max_width_chars(40);
    label.set_xalign(0.0);
    label
}

fn empty_label(value: &str) -> gtk::Label {
    let label = ui::text(value, "tool-empty");
    label.set_line_wrap(true);
    label.set_max_width_chars(30);
    label
}

fn chip(value: &str) -> gtk::Label {
    let label = ui::text(value, "tool-chip");
    label.set_xalign(1.0);
    label
}

fn progress_bar() -> gtk::ProgressBar {
    let bar = gtk::ProgressBar::new();
    ui::class(&bar, "tool-progress");
    bar.set_show_text(false);
    bar.set_hexpand(true);
    bar.set_size_request(-1, 6);
    bar
}

fn hbox(spacing: i32) -> gtk::Box {
    gtk::Box::new(gtk::Orientation::Horizontal, spacing)
}

fn vbox(spacing: i32) -> gtk::Box {
    gtk::Box::new(gtk::Orientation::Vertical, spacing)
}

fn clear_children(container: &gtk::Box) {
    for child in container.children() {
        container.remove(&child);
    }
}

fn restore_scroll(scrolled: &gtk::ScrolledWindow, position: f64) {
    if position <= 0.0 {
        return;
    }
    let adjustment = scrolled.vadjustment();
    glib::timeout_add_local_once(Duration::from_millis(20), move || {
        let _ = adjustment.set_value(position);
    });
}

// ---------------------------------------------------------------------------
// Snapshot parsing
// ---------------------------------------------------------------------------

#[cfg(any(windows, target_os = "macos"))]
fn collect_snapshot(endpoint: &Endpoint) -> anyhow::Result<Snapshot> {
    if matches!(endpoint, Endpoint::Local) {
        return local_snapshot(endpoint);
    }
    let output = exec(endpoint, SNAPSHOT_CMD, EXEC_TIMEOUT)?;
    Ok(parse_snapshot(&output))
}

#[cfg(not(any(windows, target_os = "macos")))]
fn collect_snapshot(endpoint: &Endpoint) -> anyhow::Result<Snapshot> {
    let output = exec(endpoint, SNAPSHOT_CMD, EXEC_TIMEOUT)?;
    Ok(parse_snapshot(&output))
}

/// Local Windows and macOS have no Linux `/proc`, so one snapshot comes from
/// sysinfo plus the optional `nvidia-smi` argv. Counters stay cumulative in a
/// persistent state object, which keeps the rate math in `apply` unchanged.
#[cfg(any(windows, target_os = "macos"))]
fn local_snapshot(endpoint: &Endpoint) -> anyhow::Result<Snapshot> {
    use std::sync::{LazyLock, Mutex};
    use std::time::{SystemTime, UNIX_EPOCH};
    use sysinfo::{CpuRefreshKind, MemoryRefreshKind, Networks, RefreshKind, System};

    use crate::transport::exec_args;

    struct State {
        system: System,
        networks: Networks,
    }

    static STATE: LazyLock<Mutex<State>> = LazyLock::new(|| {
        Mutex::new(State {
            system: System::new_with_specifics(
                RefreshKind::nothing()
                    .with_cpu(CpuRefreshKind::everything())
                    .with_memory(MemoryRefreshKind::everything()),
            ),
            networks: Networks::new_with_refreshed_list(),
        })
    });

    let at_ns = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .map(|elapsed| elapsed.as_nanos() as u64);
    let mut state = STATE
        .lock()
        .map_err(|_| anyhow::anyhow!("系统采样状态不可用"))?;
    let State { system, networks } = &mut *state;
    system.refresh_cpu_usage();
    system.refresh_memory();
    networks.refresh(true);

    let nproc = system.cpus().len();
    let cpu_model = system
        .cpus()
        .first()
        .map(|cpu| cpu.brand().trim().to_string())
        .filter(|brand| !brand.is_empty());
    let cores: Vec<CpuCounters> = system
        .cpus()
        .iter()
        .map(|_| CpuCounters::default())
        .collect();
    let core_usage: Vec<f64> = system
        .cpus()
        .iter()
        .map(|cpu| f64::from(cpu.cpu_usage()))
        .collect();
    let cpu_usage = Some(f64::from(system.global_cpu_usage()));

    let mut interfaces = Vec::new();
    for (name, data) in networks.iter() {
        if !portable_interface_visible(name) {
            continue;
        }
        interfaces.push(NetIface {
            name: name.clone(),
            rx_bytes: data.total_received(),
            tx_bytes: data.total_transmitted(),
        });
    }
    interfaces.sort_by(|left, right| left.name.cmp(&right.name));
    let nets = interfaces
        .iter()
        .map(|iface| (iface.name.clone(), (iface.rx_bytes, iface.tx_bytes)))
        .collect();

    let memory = {
        let total = system.total_memory();
        if total == 0 {
            None
        } else {
            let swap_total = system.total_swap();
            Some(MemInfo {
                total,
                available: system.available_memory().min(total),
                swap_total,
                swap_free: swap_total.saturating_sub(system.used_swap()),
            })
        }
    };

    let load = System::load_average();
    let distro = System::long_os_version()
        .filter(|value| !value.trim().is_empty())
        .or_else(|| {
            let text = format!(
                "{} {}",
                System::name().unwrap_or_default(),
                System::os_version().unwrap_or_default()
            )
            .trim()
            .to_string();
            (!text.is_empty()).then_some(text)
        })
        .unwrap_or_default();

    let mut gpus = Vec::new();
    if let Ok(output) = exec_args(
        endpoint,
        "nvidia-smi",
        &[
            "--query-gpu=name,utilization.gpu,memory.used,memory.total,temperature.gpu",
            "--format=csv,noheader,nounits",
        ],
        EXEC_TIMEOUT,
    ) {
        gpus = parse_nvidia(&output.lines().collect::<Vec<_>>());
    }

    Ok(Snapshot {
        sample: Sample {
            at_ns,
            cpu: None,
            cores,
            nets,
            cpu_usage,
            core_usage,
        },
        host: HostInfo {
            hostname: System::host_name().unwrap_or_default(),
            kernel: System::kernel_version().unwrap_or_default(),
            arch: System::cpu_arch(),
            distro,
            uptime: Some(System::uptime()),
        },
        cpu_model,
        nproc: (nproc > 0).then_some(nproc as u64),
        load: Some(LoadAvg {
            one: load.one,
            five: load.five,
            fifteen: load.fifteen,
        }),
        memory,
        gpus,
        links: HashMap::new(),
        interfaces,
    })
}

#[cfg(any(windows, target_os = "macos"))]
fn portable_interface_visible(name: &str) -> bool {
    if matches!(name, "lo" | "lo0") {
        return false;
    }
    const VIRTUAL_PREFIXES: [&str; 9] = [
        "utun",
        "awdl",
        "llw",
        "bridge",
        "vEthernet",
        "Loopback",
        "Teredo",
        "isatap",
        "vmnet",
    ];
    !VIRTUAL_PREFIXES
        .iter()
        .any(|prefix| name.starts_with(prefix))
}

fn parse_snapshot(source: &str) -> Snapshot {
    let sections = split_sections(source);
    let host_lines = lines(&sections, "HOST");
    let hostname = host_lines
        .first()
        .map(|line| line.trim().to_string())
        .unwrap_or_default();
    let kernel = host_lines
        .get(1)
        .map(|line| line.trim().to_string())
        .unwrap_or_default();
    let arch = host_lines
        .get(2)
        .map(|line| line.trim().to_string())
        .unwrap_or_default();

    let distro = os_pretty_name(lines(&sections, "OS")).unwrap_or_default();
    let uptime = parse_uptime(lines(&sections, "UPTIME"));
    let cpu_model = parse_cpu_model(lines(&sections, "CPUMODEL"));
    let nproc = parse_nproc(lines(&sections, "NPROC"));
    let (cpu, cores) = parse_cpu_stat(lines(&sections, "STAT"));
    let load = parse_load(lines(&sections, "LOAD"));
    let memory = parse_meminfo(lines(&sections, "MEM"));
    let interfaces = parse_netdev(lines(&sections, "NET"));
    let links = parse_links(lines(&sections, "LINK"));

    let mut gpus = parse_nvidia(lines(&sections, "NVIDIA"));
    let sysfs_gpus = parse_sysfs_gpus(lines(&sections, "SYSGPU"));
    if gpus.is_empty() {
        gpus = sysfs_gpus;
    } else {
        gpus.extend(
            sysfs_gpus
                .into_iter()
                .filter(|gpu| !gpu.driver.eq_ignore_ascii_case("nvidia")),
        );
    }

    let at_ns = lines(&sections, "TIME")
        .first()
        .and_then(|line| line.trim().parse::<u64>().ok())
        .filter(|value| *value > 0);

    let nets = interfaces
        .iter()
        .map(|iface| (iface.name.clone(), (iface.rx_bytes, iface.tx_bytes)))
        .collect();

    Snapshot {
        sample: Sample {
            at_ns,
            cpu,
            cores,
            nets,
            cpu_usage: None,
            core_usage: Vec::new(),
        },
        host: HostInfo {
            hostname,
            kernel,
            arch,
            distro,
            uptime,
        },
        cpu_model,
        nproc,
        load,
        memory,
        gpus,
        links,
        interfaces,
    }
}

fn split_sections(source: &str) -> HashMap<String, Vec<&str>> {
    let mut sections: HashMap<String, Vec<&str>> = HashMap::new();
    let mut current: Option<String> = None;
    for raw in source.lines() {
        let line = raw.strip_suffix('\r').unwrap_or(raw);
        if let Some(marker) = line.strip_prefix("@@") {
            let name = marker.trim();
            if !name.is_empty() {
                sections.entry(name.to_string()).or_default();
                current = Some(name.to_string());
            }
        } else if let Some(name) = &current
            && let Some(section) = sections.get_mut(name)
        {
            section.push(line);
        }
    }
    sections
}

fn lines<'a>(sections: &'a HashMap<String, Vec<&'a str>>, key: &str) -> &'a [&'a str] {
    sections.get(key).map(Vec::as_slice).unwrap_or(&[])
}

fn parse_cpu_line(line: &str) -> Option<(&str, CpuCounters)> {
    let mut parts = line.split_whitespace();
    let tag = parts.next()?;
    let suffix = tag.strip_prefix("cpu")?;
    if !suffix.is_empty() && !suffix.chars().all(|ch| ch.is_ascii_digit()) {
        return None;
    }
    let values: Option<Vec<u64>> = parts
        .take(8)
        .map(|value| value.parse::<u64>().ok())
        .collect();
    let values = values?;
    if values.len() < 4 {
        return None;
    }
    let idle = values[3] + values.get(4).copied().unwrap_or(0);
    let total = values.iter().sum();
    Some((tag, CpuCounters { total, idle }))
}

fn parse_cpu_stat(lines: &[&str]) -> (Option<CpuCounters>, Vec<CpuCounters>) {
    let mut total = None;
    let mut indexed: Vec<(usize, CpuCounters)> = Vec::new();
    for line in lines {
        let Some((tag, counters)) = parse_cpu_line(line) else {
            continue;
        };
        if tag == "cpu" {
            total = Some(counters);
        } else if let Ok(index) = tag[3..].parse::<usize>() {
            indexed.push((index, counters));
        }
    }
    indexed.sort_by_key(|(index, _)| *index);
    (
        total,
        indexed.into_iter().map(|(_, counters)| counters).collect(),
    )
}

fn parse_cpu_model(lines: &[&str]) -> Option<String> {
    for line in lines {
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        let key = key.trim();
        if matches!(key, "model name" | "Model" | "Hardware" | "cpu model") {
            let value = value.trim();
            if !value.is_empty() {
                return Some(value.to_string());
            }
        }
    }
    None
}

fn parse_nproc(lines: &[&str]) -> Option<u64> {
    lines
        .iter()
        .find_map(|line| line.trim().parse::<u64>().ok().filter(|value| *value > 0))
}

fn parse_load(lines: &[&str]) -> Option<LoadAvg> {
    let mut parts = lines.first()?.split_whitespace();
    Some(LoadAvg {
        one: parts.next()?.parse().ok()?,
        five: parts.next()?.parse().ok()?,
        fifteen: parts.next()?.parse().ok()?,
    })
}

fn parse_uptime(lines: &[&str]) -> Option<u64> {
    let seconds = lines
        .first()?
        .split_whitespace()
        .next()?
        .parse::<f64>()
        .ok()?;
    (seconds.is_finite() && seconds >= 0.0).then(|| seconds as u64)
}

fn parse_meminfo(lines: &[&str]) -> Option<MemInfo> {
    let mut fields: HashMap<&str, u64> = HashMap::new();
    for line in lines {
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        let Some(kb) = value
            .split_whitespace()
            .next()
            .and_then(|number| number.parse::<u64>().ok())
        else {
            continue;
        };
        fields.insert(key.trim(), kb);
    }

    let total = fields.get("MemTotal").copied()?;
    if total == 0 {
        return None;
    }
    let available = fields
        .get("MemAvailable")
        .copied()
        .or_else(|| {
            let free = fields.get("MemFree").copied()?;
            let buffers = fields.get("Buffers").copied().unwrap_or(0);
            let cached = fields.get("Cached").copied().unwrap_or(0);
            Some(free + buffers + cached)
        })?
        .min(total);
    let swap_total = fields.get("SwapTotal").copied().unwrap_or(0);
    let swap_free = fields.get("SwapFree").copied().unwrap_or(0).min(swap_total);

    Some(MemInfo {
        total: total.saturating_mul(1024),
        available: available.saturating_mul(1024),
        swap_total: swap_total.saturating_mul(1024),
        swap_free: swap_free.saturating_mul(1024),
    })
}

fn parse_netdev(lines: &[&str]) -> Vec<NetIface> {
    let mut interfaces = Vec::new();
    for line in lines {
        let Some((name, rest)) = line.split_once(':') else {
            continue;
        };
        let name = name.trim();
        if name.is_empty() || name.contains('|') || name.contains(' ') {
            continue;
        }
        let values: Option<Vec<u64>> = rest
            .split_whitespace()
            .map(|value| value.parse::<u64>().ok())
            .collect();
        let Some(values) = values else {
            continue;
        };
        if values.len() < 9 {
            continue;
        }
        interfaces.push(NetIface {
            name: name.to_string(),
            rx_bytes: values[0],
            tx_bytes: values[8],
        });
    }
    interfaces.sort_by(|left, right| left.name.cmp(&right.name));
    interfaces
}

/// Throughput belongs to real host links; down links and container bridges
/// only add zero-rate noise, so they stay out of the card.
fn is_visible_interface(iface: &NetIface, link: Option<&LinkInfo>) -> bool {
    if iface.name == "lo" || link.is_some_and(|link| link.state == "down") {
        return false;
    }
    const VIRTUAL_PREFIXES: [&str; 4] = ["docker", "br-", "veth", "virbr"];
    !VIRTUAL_PREFIXES
        .iter()
        .any(|prefix| iface.name.starts_with(prefix))
}

fn parse_links(lines: &[&str]) -> HashMap<String, LinkInfo> {
    let mut links = HashMap::new();
    for line in lines {
        let mut parts = line.splitn(3, '|');
        let Some(name) = parts.next().map(str::trim).filter(|name| !name.is_empty()) else {
            continue;
        };
        let state = parts.next().unwrap_or_default().trim().to_string();
        let speed = parts
            .next()
            .map(str::trim)
            .and_then(|value| value.parse::<u64>().ok())
            .filter(|value| *value > 0 && *value <= 1_000_000);
        links.insert(name.to_string(), LinkInfo { state, speed });
    }
    links
}

fn parse_nvidia(lines: &[&str]) -> Vec<GpuInfo> {
    let mut gpus = Vec::new();
    for line in lines {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let fields: Vec<&str> = line.rsplitn(5, ',').collect();
        if fields.len() != 5 {
            continue;
        }
        let name = fields[4].trim().trim_matches('"').trim();
        if name.is_empty() {
            continue;
        }
        gpus.push(GpuInfo {
            name: name.to_string(),
            driver: String::new(),
            utilization: parse_number(fields[3]).map(|value| value.clamp(0.0, 100.0)),
            mem_used: parse_number(fields[2]).map(mib_to_bytes),
            mem_total: parse_number(fields[1])
                .filter(|value| *value > 0.0)
                .map(mib_to_bytes),
            temp: parse_number(fields[0]).filter(|value| *value > 0.0 && *value < 200.0),
        });
    }
    gpus
}

fn parse_sysfs_gpus(lines: &[&str]) -> Vec<GpuInfo> {
    let mut gpus = Vec::new();
    for line in lines {
        let fields: Vec<&str> = line.split('|').collect();
        if fields.len() != 9 {
            continue;
        }
        let driver = fields[1].trim();
        let vendor = fields[2].trim();
        let device = fields[3].trim();
        let product = fields[4].trim();
        if driver.is_empty() && vendor.is_empty() && product.is_empty() {
            continue;
        }
        let utilization = parse_number(fields[5]).map(|value| value.clamp(0.0, 100.0));
        let mem_used = parse_number(fields[6]).map(|value| value.max(0.0) as u64);
        let mem_total = parse_number(fields[7])
            .filter(|value| *value > 0.0)
            .map(|value| value as u64);
        let temp = parse_number(fields[8])
            .map(|value| value / 1000.0)
            .filter(|value| *value > 0.0 && *value < 200.0);

        gpus.push(GpuInfo {
            name: gpu_display_name(product, vendor, device, driver),
            driver: driver.to_string(),
            utilization,
            mem_used,
            mem_total,
            temp,
        });
    }
    gpus
}

fn gpu_display_name(product: &str, vendor: &str, device: &str, driver: &str) -> String {
    let product = product.trim();
    if !product.is_empty() {
        return product.to_string();
    }
    let family = match vendor.trim().to_ascii_lowercase().as_str() {
        "0x10de" => "NVIDIA GPU",
        "0x1002" => "AMD GPU",
        "0x8086" => "Intel 显卡",
        "0x1af4" => "虚拟 GPU（virtio）",
        "0x15ad" => "虚拟 GPU（VMware）",
        _ => "GPU",
    };
    let device = device.trim().trim_start_matches("0x");
    if !driver.trim().is_empty() {
        format!("{family} · {}", driver.trim())
    } else if !device.is_empty() {
        format!("{family} {device}")
    } else {
        family.to_string()
    }
}

fn parse_number(value: &str) -> Option<f64> {
    let value = value.trim();
    let normalized = value
        .trim_matches(|ch| ch == '[' || ch == ']')
        .trim()
        .trim_end_matches('%')
        .trim();
    if normalized.is_empty()
        || normalized.eq_ignore_ascii_case("n/a")
        || normalized.eq_ignore_ascii_case("not supported")
    {
        return None;
    }
    normalized
        .parse::<f64>()
        .ok()
        .filter(|value| value.is_finite())
}

fn mib_to_bytes(value: f64) -> u64 {
    (value.max(0.0) * 1024.0 * 1024.0).round() as u64
}

fn os_pretty_name(lines: &[&str]) -> Option<String> {
    let mut fields: HashMap<&str, String> = HashMap::new();
    for line in lines {
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        fields.insert(key.trim(), unquote(value));
    }
    fields
        .get("PRETTY_NAME")
        .filter(|value| !value.trim().is_empty())
        .cloned()
        .or_else(|| {
            let name = fields.get("NAME")?;
            let version = fields.get("VERSION");
            Some(match version {
                Some(version) if !version.trim().is_empty() => {
                    format!("{} {}", name.trim(), version.trim())
                }
                _ => name.trim().to_string(),
            })
        })
        .filter(|value| !value.trim().is_empty())
}

fn unquote(value: &str) -> String {
    let value = value.trim();
    if value.len() >= 2 {
        let bytes = value.as_bytes();
        let quoted = (bytes[0] == b'"' && bytes[value.len() - 1] == b'"')
            || (bytes[0] == b'\'' && bytes[value.len() - 1] == b'\'');
        if quoted {
            return value[1..value.len() - 1].to_string();
        }
    }
    value.to_string()
}

// ---------------------------------------------------------------------------
// Deltas and formatting
// ---------------------------------------------------------------------------

fn cpu_usage(previous: Option<CpuCounters>, current: Option<CpuCounters>) -> Option<f64> {
    let previous = previous?;
    let current = current?;
    if current.total <= previous.total {
        return None;
    }
    let total_delta = current.total - previous.total;
    let idle_delta = current.idle.saturating_sub(previous.idle);
    if idle_delta > total_delta {
        return None;
    }
    Some(((total_delta - idle_delta) as f64 / total_delta as f64 * 100.0).clamp(0.0, 100.0))
}

fn per_core_usage(previous: &[CpuCounters], current: &[CpuCounters]) -> Vec<Option<f64>> {
    current
        .iter()
        .enumerate()
        .map(|(index, counters)| cpu_usage(previous.get(index).copied(), Some(*counters)))
        .collect()
}

fn elapsed_seconds(previous: Option<u64>, current: Option<u64>) -> Option<f64> {
    let (previous, current) = (previous?, current?);
    if current <= previous {
        return None;
    }
    Some((current - previous) as f64 / 1_000_000_000.0)
}

fn transfer_rate(previous: Option<u64>, current: u64, elapsed: Option<f64>) -> Option<f64> {
    let previous = previous?;
    let elapsed = elapsed?;
    if elapsed <= 0.0 || current < previous {
        return None;
    }
    Some((current - previous) as f64 / elapsed)
}

fn format_rate(rate: Option<f64>) -> String {
    let Some(rate) = rate else {
        return "—".to_string();
    };
    let rate = rate.max(0.0);
    if rate < 1024.0 {
        format!("{rate:.0} B/s")
    } else if rate < 1024.0 * 1024.0 {
        format!("{:.1} KB/s", rate / 1024.0)
    } else if rate < 1024.0 * 1024.0 * 1024.0 {
        format!("{:.1} MB/s", rate / (1024.0 * 1024.0))
    } else {
        format!("{:.1} GB/s", rate / (1024.0 * 1024.0 * 1024.0))
    }
}

fn format_bytes(bytes: u64) -> String {
    const UNITS: [(u64, &str); 4] = [
        (1 << 40, "TB"),
        (1 << 30, "GB"),
        (1 << 20, "MB"),
        (1 << 10, "KB"),
    ];
    for (scale, unit) in UNITS {
        if bytes >= scale {
            return format!("{:.1} {unit}", bytes as f64 / scale as f64);
        }
    }
    format!("{bytes} B")
}

fn format_percent(value: Option<f64>) -> String {
    value
        .map(|value| format!("{:.0}%", value.clamp(0.0, 100.0)))
        .unwrap_or_else(|| "—".to_string())
}

fn format_uptime(seconds: Option<u64>) -> String {
    let Some(seconds) = seconds else {
        return "—".to_string();
    };
    if seconds < 60 {
        return "不足 1 分钟".to_string();
    }
    let days = seconds / 86_400;
    let hours = seconds % 86_400 / 3_600;
    let minutes = seconds % 3_600 / 60;
    if days > 0 {
        format!("{days} 天 {hours} 小时 {minutes} 分")
    } else if hours > 0 {
        format!("{hours} 小时 {minutes} 分")
    } else {
        format!("{minutes} 分")
    }
}

fn format_vram(used: Option<u64>, total: Option<u64>) -> String {
    match (used, total) {
        (Some(used), Some(total)) => {
            format!("显存 {} / {}", format_bytes(used), format_bytes(total))
        }
        (Some(used), None) => format!("显存 {}", format_bytes(used)),
        (None, Some(total)) => format!("显存总量 {}", format_bytes(total)),
        (None, None) => "显存 —".to_string(),
    }
}

fn format_link(state: &str, speed: Option<u64>) -> String {
    let state = match state.trim() {
        "" => "未知",
        "up" => "up",
        "down" => "down",
        other => other,
    };
    match speed {
        Some(speed) if speed >= 1000 => {
            format!("{state} · {:.0} Gb/s", speed as f64 / 1000.0)
        }
        Some(speed) => format!("{state} · {speed} Mb/s"),
        None => state.to_string(),
    }
}

fn format_clock() -> String {
    glib::DateTime::now_local()
        .ok()
        .and_then(|date| date.format("%H:%M:%S").ok())
        .map(|value| value.to_string())
        .unwrap_or_else(|| "刚刚".to_string())
}

fn text_or_dash(value: &str) -> &str {
    if value.trim().is_empty() {
        "—"
    } else {
        value.trim()
    }
}

fn set_value(label: &gtk::Label, value: &str) {
    label.set_text(value);
    label.set_tooltip_text(Some(value));
}

fn clean_error(error: &anyhow::Error) -> String {
    let text = format!("{error:#}");
    let line = text
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("未知错误");
    line.chars().take(120).collect()
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    const FIXTURE: &str = r#"
@@TIME
1700000000000000000
@@HOST
box
6.8.0-test
x86_64
Linux
@@OS
NAME="Debian GNU/Linux"
VERSION="12 (bookworm)"
PRETTY_NAME="Debian GNU/Linux 12 (bookworm)"
@@UPTIME
93784.55 123.45
@@LOAD
0.42 0.31 0.22 2/345 6789
@@CPUMODEL
model name	: AMD Ryzen 7 7840U w/ Radeon 780M Graphics
@@NPROC
16
@@STAT
cpu  1000 10 300 8000 200 30 20 50 0 0
cpu1 200 2 60 1600 40 6 4 10 0 0
cpu0 100 1 30 800 20 3 2 5 0 0
@@MEM
MemTotal:       32768000 kB
MemAvailable:   16384000 kB
SwapTotal:       8388608 kB
SwapFree:        7340032 kB
@@NET
Inter-|   Receive                                                |  Transmit
 face |bytes    packets errs drop fifo frame compressed multicast|bytes    packets errs drop fifo colls carrier compressed
    lo: 1000 1 0 0 0 0 0 0 1000 1 0 0 0 0 0 0
  eth0: 1048576 100 0 0 0 0 0 0 524288 50 0 0 0 0 0 0
@@LINK
eth0|up|1000
lo|unknown|
@@NVIDIA
NVIDIA RTX 4090, 37, 4096, 24576, 62
@@SYSGPU
card0|nvidia|0x10de|0x2684||37|4294967296|25769803776|62000
"#;

    fn approx(left: Option<f64>, right: f64) -> bool {
        left.is_some_and(|value| (value - right).abs() < 1e-6)
    }

    #[test]
    fn parses_full_snapshot() {
        let snapshot = parse_snapshot(FIXTURE);
        assert_eq!(snapshot.sample.at_ns, Some(1_700_000_000_000_000_000));
        assert_eq!(snapshot.host.hostname, "box");
        assert_eq!(snapshot.host.kernel, "6.8.0-test");
        assert_eq!(snapshot.host.arch, "x86_64");
        assert_eq!(snapshot.host.distro, "Debian GNU/Linux 12 (bookworm)");
        assert_eq!(snapshot.host.uptime, Some(93_784));
        assert_eq!(snapshot.nproc, Some(16));
        assert!(snapshot.cpu_model.as_deref().unwrap().contains("Ryzen 7"));

        let cpu = snapshot.sample.cpu.unwrap();
        assert_eq!(cpu.total, 9_610);
        assert_eq!(cpu.idle, 8_200);
        assert_eq!(snapshot.sample.cores.len(), 2);
        assert_eq!(snapshot.sample.cores[0].total, 961);

        let load = snapshot.load.unwrap();
        assert!((load.one - 0.42).abs() < 1e-9);

        let memory = snapshot.memory.unwrap();
        assert_eq!(memory.total, 32_768_000 * 1024);
        assert_eq!(memory.used(), (32_768_000 - 16_384_000) * 1024);
        assert_eq!(memory.swap_used(), (8_388_608 - 7_340_032) * 1024);

        assert_eq!(snapshot.gpus.len(), 1);
        let gpu = &snapshot.gpus[0];
        assert_eq!(gpu.name, "NVIDIA RTX 4090");
        assert_eq!(gpu.utilization, Some(37.0));
        assert_eq!(gpu.mem_total, Some(24576 * 1024 * 1024));
        assert_eq!(gpu.temp, Some(62.0));

        assert_eq!(snapshot.interfaces.len(), 2);
        let eth0 = snapshot
            .interfaces
            .iter()
            .find(|iface| iface.name == "eth0")
            .unwrap();
        assert_eq!(eth0.rx_bytes, 1_048_576);
        assert_eq!(eth0.tx_bytes, 524_288);
        assert_eq!(snapshot.links.get("eth0").unwrap().speed, Some(1000));
        assert_eq!(
            snapshot.sample.nets.get("eth0").copied().unwrap().0,
            1_048_576
        );
    }

    #[test]
    fn parses_missing_sections_without_panicking() {
        let snapshot = parse_snapshot("@@HOST\n@@STAT\n");
        assert!(snapshot.sample.cpu.is_none());
        assert!(snapshot.memory.is_none());
        assert!(snapshot.gpus.is_empty());
        assert!(snapshot.interfaces.is_empty());
        assert_eq!(snapshot.host.hostname, "");
        assert_eq!(parse_snapshot("").host.distro, "");
    }

    #[test]
    fn memory_available_falls_back_to_free_plus_buffers() {
        let memory = parse_meminfo(&[
            "MemTotal:       1000 kB",
            "MemFree:         100 kB",
            "Buffers:          20 kB",
            "Cached:           80 kB",
            "SwapTotal:         0 kB",
            "SwapFree:          0 kB",
        ])
        .unwrap();
        assert_eq!(memory.available, 200 * 1024);
        assert_eq!(memory.used(), 800 * 1024);
        assert_eq!(memory.swap_total, 0);
    }

    #[test]
    fn nvidia_names_with_commas_keep_the_left_fields() {
        let gpus = parse_nvidia(&["NVIDIA RTX, Special, 12, 100, 49152, 55"]);
        assert_eq!(gpus.len(), 1);
        assert_eq!(gpus[0].name, "NVIDIA RTX, Special");
        assert_eq!(gpus[0].utilization, Some(12.0));
        assert_eq!(gpus[0].mem_used, Some(100 * 1024 * 1024));
        assert_eq!(gpus[0].mem_total, Some(49152 * 1024 * 1024));
        assert_eq!(gpus[0].temp, Some(55.0));
    }

    #[test]
    fn sysfs_gpu_fallback_reports_millidegree_and_bytes() {
        let gpus = parse_sysfs_gpus(&[
            "card1|amdgpu|0x1002|0x73ff|Navi 23 [Radeon RX 6600]|25|1073741824|8589934592|48000",
        ]);
        assert_eq!(gpus.len(), 1);
        assert_eq!(gpus[0].name, "Navi 23 [Radeon RX 6600]");
        assert_eq!(gpus[0].utilization, Some(25.0));
        assert_eq!(gpus[0].mem_used, Some(1_073_741_824));
        assert_eq!(gpus[0].mem_total, Some(8_589_934_592));
        assert_eq!(gpus[0].temp, Some(48.0));
    }

    #[test]
    fn sysfs_gpu_without_metrics_keeps_unavailable_marks() {
        let gpus = parse_sysfs_gpus(&["card0|i915|0x8086|0x46a6|||0|0|"]);
        assert_eq!(gpus.len(), 1);
        assert_eq!(gpus[0].name, "Intel 显卡 · i915");
        assert!(gpus[0].utilization.is_none());
        assert!(gpus[0].mem_total.is_none());
        assert!(gpus[0].temp.is_none());
    }

    #[test]
    fn gpu_unavailable_when_no_source_reports_data() {
        let snapshot = parse_snapshot("@@NVIDIA\n\n@@SYSGPU\n");
        assert!(snapshot.gpus.is_empty());
    }

    #[test]
    fn nvidia_is_not_duplicated_by_sysfs() {
        let source = "@@NVIDIA\nNVIDIA RTX 4090, 37, 4096, 24576, 62\n@@SYSGPU\ncard0|nvidia|0x10de|0x2684||37|4294967296|25769803776|62000\n";
        let snapshot = parse_snapshot(source);
        assert_eq!(snapshot.gpus.len(), 1);
        assert_eq!(snapshot.gpus[0].name, "NVIDIA RTX 4090");
    }

    #[test]
    fn cpu_usage_requires_two_samples_and_handles_reset() {
        let previous = CpuCounters {
            total: 1_000,
            idle: 500,
        };
        let current = CpuCounters {
            total: 2_000,
            idle: 1_000,
        };
        assert_eq!(cpu_usage(None, Some(current)), None);
        assert_eq!(cpu_usage(Some(previous), None), None);
        assert!(approx(cpu_usage(Some(previous), Some(current)), 50.0));
        assert_eq!(
            cpu_usage(
                Some(previous),
                Some(CpuCounters {
                    total: 1_000,
                    idle: 800
                })
            ),
            None
        );
        assert_eq!(
            cpu_usage(
                Some(previous),
                Some(CpuCounters {
                    total: 500,
                    idle: 100
                })
            ),
            None
        );
        assert_eq!(
            cpu_usage(
                Some(CpuCounters {
                    total: 1_000,
                    idle: 100
                }),
                Some(CpuCounters {
                    total: 1_010,
                    idle: 500
                })
            ),
            None
        );
    }

    #[test]
    fn per_core_usage_marks_missing_previous_cores() {
        let previous = [CpuCounters {
            total: 1_000,
            idle: 500,
        }];
        let current = [
            CpuCounters {
                total: 2_000,
                idle: 1_000,
            },
            CpuCounters {
                total: 2_000,
                idle: 1_500,
            },
        ];
        let usage = per_core_usage(&previous, &current);
        assert_eq!(usage.len(), 2);
        assert!(approx(usage[0], 50.0));
        assert_eq!(usage[1], None);
    }

    #[test]
    fn transfer_rate_uses_actual_elapsed_time() {
        assert_eq!(transfer_rate(None, 2_024, Some(2.0)), None);
        assert_eq!(transfer_rate(Some(1_000), 2_024, None), None);
        assert_eq!(transfer_rate(Some(1_000), 2_024, Some(0.0)), None);
        assert_eq!(transfer_rate(Some(2_024), 1_000, Some(2.0)), None);
        assert!(approx(transfer_rate(Some(1_000), 2_024, Some(2.0)), 512.0));
        assert!(approx(transfer_rate(Some(1_000), 1_000, Some(3.0)), 0.0));
    }

    #[test]
    fn elapsed_uses_real_sample_timestamps() {
        assert_eq!(elapsed_seconds(None, Some(2_000_000_000)), None);
        assert_eq!(
            elapsed_seconds(Some(2_000_000_000), Some(2_000_000_000)),
            None
        );
        assert_eq!(
            elapsed_seconds(Some(1_000_000_000), Some(3_000_000_000)),
            Some(2.0)
        );
    }

    #[test]
    fn unavailable_rates_are_not_zero() {
        assert_eq!(format_rate(None), "—");
        assert_eq!(format_rate(Some(0.0)), "0 B/s");
        assert_eq!(format_rate(Some(1_536.0)), "1.5 KB/s");
        assert_eq!(format_rate(Some(2.5 * 1024.0 * 1024.0)), "2.5 MB/s");
    }

    #[test]
    fn formats_host_and_storage_values() {
        assert_eq!(format_uptime(None), "—");
        assert_eq!(format_uptime(Some(30)), "不足 1 分钟");
        assert_eq!(format_uptime(Some(3_784)), "1 小时 3 分");
        assert_eq!(format_uptime(Some(93_784)), "1 天 2 小时 3 分");
        assert_eq!(format_bytes(1 << 30), "1.0 GB");
        assert_eq!(format_bytes(5 << 20), "5.0 MB");
        assert_eq!(format_percent(None), "—");
        assert_eq!(format_percent(Some(37.4)), "37%");
        assert_eq!(format_percent(Some(0.0)), "0%");
    }

    #[test]
    fn os_release_quotes_and_name_fallback_are_parsed() {
        let pretty =
            os_pretty_name(&["NAME=\"Ubuntu\"", "VERSION=\"24.04.1 LTS (Noble Numbat)\""]).unwrap();
        assert_eq!(pretty, "Ubuntu 24.04.1 LTS (Noble Numbat)");
        assert_eq!(
            os_pretty_name(&["PRETTY_NAME=\"Debian GNU/Linux 12\""]).unwrap(),
            "Debian GNU/Linux 12"
        );
        assert_eq!(os_pretty_name(&[]), None);
    }

    #[test]
    fn interface_filter_skips_loopback_down_and_container_bridges() {
        let iface = |name: &str| NetIface {
            name: name.to_string(),
            rx_bytes: 0,
            tx_bytes: 0,
        };
        let up = LinkInfo {
            state: "up".to_string(),
            speed: Some(1000),
        };
        let down = LinkInfo {
            state: "down".to_string(),
            speed: None,
        };
        assert!(!is_visible_interface(&iface("lo"), Some(&up)));
        assert!(!is_visible_interface(&iface("eth0"), Some(&down)));
        assert!(!is_visible_interface(&iface("docker0"), Some(&up)));
        assert!(!is_visible_interface(&iface("br-1234"), Some(&up)));
        assert!(!is_visible_interface(&iface("veth9"), None));
        assert!(is_visible_interface(&iface("wlp0s20f3"), Some(&up)));
        assert!(is_visible_interface(&iface("tailscale0"), None));
    }

    #[test]
    fn link_speed_and_state_formatting() {
        assert_eq!(format_link("up", Some(1000)), "up · 1 Gb/s");
        assert_eq!(format_link("down", Some(100)), "down · 100 Mb/s");
        assert_eq!(format_link("", None), "未知");
    }

    #[test]
    fn number_parser_rejects_na_but_keeps_zero() {
        assert_eq!(parse_number("0"), Some(0.0));
        assert_eq!(parse_number(" 42 "), Some(42.0));
        assert_eq!(parse_number("[N/A]"), None);
        assert_eq!(parse_number("N/A"), None);
        assert_eq!(parse_number(""), None);
    }
}
