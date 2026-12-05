use gdk::prelude::GdkContextExt;
use gtk::{gdk, gdk_pixbuf, glib, pango, prelude::*};
use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    rc::Rc,
};

/// Theme ink for embedded line icons.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)]
pub enum Ink {
    Current,
    Text,
    Muted,
    Accent,
    Inverse,
    Info,
    Warning,
    Danger,
}

fn ink_name(ink: Ink) -> Option<&'static str> {
    match ink {
        Ink::Current => None,
        Ink::Text => Some("text"),
        Ink::Muted => Some("muted"),
        Ink::Accent => Some("accent"),
        Ink::Inverse => Some("accent-dark"),
        Ink::Info => Some("info"),
        Ink::Warning => Some("warning"),
        Ink::Danger => Some("danger"),
    }
}

macro_rules! icon_table {
    ($($name:literal),* $(,)?) => {
        #[cfg(test)]
        const ICON_NAMES: &[&str] = &[$($name),*];

        fn icon_bytes(name: &str) -> Option<&'static [u8]> {
            match name {
                $($name => Some(include_bytes!(concat!("../assets/icons/", $name, ".svg"))),)*
                _ => None,
            }
        }
    };
}

icon_table!(
    "activity",
    "arrow-down",
    "arrow-left",
    "arrow-up",
    "bookmark",
    "boxes",
    "clock",
    "chevron-down",
    "chevron-right",
    "cloud-upload",
    "container",
    "copy",
    "cpu",
    "database",
    "download",
    "eye",
    "eye-off",
    "file",
    "folder",
    "folder-open",
    "folder-plus",
    "folder-sync",
    "gauge",
    "globe",
    "hard-drive",
    "history",
    "image",
    "info",
    "layers",
    "link",
    "list-tree",
    "memory-stick",
    "minus",
    "monitor",
    "network",
    "package",
    "panel-left",
    "pencil",
    "play",
    "plus",
    "power",
    "refresh-cw",
    "rotate-cw",
    "search",
    "search-x",
    "server",
    "settings",
    "shield",
    "square-terminal",
    "terminal",
    "thermometer",
    "trash-2",
    "upload",
    "wifi",
    "x",
);

thread_local! {
    static ICON_MASKS: RefCell<HashMap<(String, i32), gtk::cairo::ImageSurface>> =
        RefCell::new(HashMap::new());
}

/// Whether the bundled Lucide set ships this icon.
#[allow(dead_code)]
pub fn has_icon(name: &str) -> bool {
    icon_bytes(name).is_some()
}

/// Embedded Lucide line icon drawn with the theme ink, so a live theme switch
/// recolours it without rebuilding the pane.
pub fn lucide(name: &str, size: i32, ink: Ink) -> gtk::DrawingArea {
    let area = gtk::DrawingArea::new();
    area.set_size_request(size, size);
    area.set_halign(gtk::Align::Center);
    area.set_valign(gtk::Align::Center);
    let icon = name.to_string();
    area.connect_draw(move |area, cr| {
        let style = area.style_context();
        let (color, alpha) = match ink_name(ink) {
            Some(name) => (
                style
                    .lookup_color(name)
                    .unwrap_or_else(|| style.color(style.state())),
                1.0,
            ),
            None => {
                let color = style.color(style.state());
                (color, color.alpha())
            }
        };
        if let Some(mask) = icon_mask(&icon, size) {
            cr.set_source_rgba(color.red(), color.green(), color.blue(), alpha);
            let _ = cr.mask_surface(&mask, 0.0, 0.0);
        }
        glib::Propagation::Proceed
    });
    area.connect_style_updated(|area| area.queue_draw());
    area.connect_state_flags_changed(|area, _| area.queue_draw());
    area
}

fn icon_mask(name: &str, size: i32) -> Option<gtk::cairo::ImageSurface> {
    let cached = ICON_MASKS.with(|cache| cache.borrow().get(&(name.to_string(), size)).cloned());
    if cached.is_some() {
        return cached;
    }
    let pixmap = render_svg(icon_bytes(name)?, size)?;
    let side = size.max(1) as u32;
    let mut surface =
        gtk::cairo::ImageSurface::create(gtk::cairo::Format::A8, side as i32, side as i32).ok()?;
    {
        let stride = surface.stride() as usize;
        let mut mask = surface.data().ok()?;
        let pixels = pixmap.data();
        for y in 0..side as usize {
            for x in 0..side as usize {
                mask[y * stride + x] = pixels[(y * side as usize + x) * 4 + 3];
            }
        }
    }
    ICON_MASKS.with(|cache| {
        cache
            .borrow_mut()
            .insert((name.to_string(), size), surface.clone())
    });
    Some(surface)
}

fn render_svg(bytes: &[u8], size: i32) -> Option<resvg::tiny_skia::Pixmap> {
    let tree = resvg::usvg::Tree::from_data(bytes, &resvg::usvg::Options::default()).ok()?;
    let side = size.max(1) as u32;
    let tree_size = tree.size();
    if tree_size.width() <= 0.0 || tree_size.height() <= 0.0 {
        return None;
    }
    let mut pixmap = resvg::tiny_skia::Pixmap::new(side, side)?;
    let scale = side as f32 / tree_size.width().max(tree_size.height());
    resvg::render(
        &tree,
        resvg::tiny_skia::Transform::from_scale(scale, scale),
        &mut pixmap.as_mut(),
    );
    Some(pixmap)
}

macro_rules! host_icon_table {
    ($($name:literal),* $(,)?) => {
        fn host_icon_bytes(name: &str) -> Option<&'static [u8]> {
            match name {
                $($name => Some(include_bytes!(concat!("../assets/host-icons/", $name, ".png"))),)*
                _ => None,
            }
        }
    };
}

host_icon_table!(
    "alibabacloud",
    "alpine",
    "android",
    "apple",
    "archlinux",
    "aws",
    "centos",
    "cloud",
    "cloudflare",
    "database",
    "debian",
    "digitalocean",
    "docker",
    "fedora",
    "freebsd",
    "github",
    "gitlab",
    "globe",
    "googlecloud",
    "kubernetes",
    "laptop",
    "linode",
    "linux",
    "linuxmint",
    "microsoftazure",
    "monitor",
    "opensuse",
    "openwrt",
    "oracle",
    "proxmox",
    "raspberrypi",
    "redhat",
    "rockylinux",
    "router",
    "server",
    "synology",
    "terminal",
    "truenas",
    "ubuntu",
    "vultr",
    "windows",
);

/// Built-in host icon ids and their picker labels.
pub const HOST_ICONS: &[(&str, &str)] = &[
    ("linux", "Linux"),
    ("ubuntu", "Ubuntu"),
    ("debian", "Debian"),
    ("centos", "CentOS"),
    ("fedora", "Fedora"),
    ("redhat", "Red Hat"),
    ("archlinux", "Arch"),
    ("alpine", "Alpine"),
    ("rockylinux", "Rocky"),
    ("linuxmint", "Mint"),
    ("opensuse", "openSUSE"),
    ("freebsd", "FreeBSD"),
    ("windows", "Windows"),
    ("apple", "macOS"),
    ("android", "Android"),
    ("aws", "AWS"),
    ("microsoftazure", "Azure"),
    ("googlecloud", "Google Cloud"),
    ("alibabacloud", "阿里云"),
    ("digitalocean", "DigitalOcean"),
    ("linode", "Linode"),
    ("vultr", "Vultr"),
    ("oracle", "Oracle"),
    ("cloudflare", "Cloudflare"),
    ("docker", "Docker"),
    ("kubernetes", "Kubernetes"),
    ("raspberrypi", "Raspberry Pi"),
    ("proxmox", "Proxmox"),
    ("openwrt", "OpenWrt"),
    ("synology", "群晖"),
    ("truenas", "TrueNAS"),
    ("github", "GitHub"),
    ("gitlab", "GitLab"),
    ("server", "服务器"),
    ("cloud", "云主机"),
    ("database", "数据库"),
    ("router", "路由器"),
    ("laptop", "笔记本"),
    ("terminal", "终端"),
    ("globe", "公网"),
];

pub fn host_icon(id: &str, size: i32, icon_dir: &std::path::Path) -> Option<gtk::Image> {
    let pixbuf = if let Some(name) = id.strip_prefix("custom:") {
        let name = std::path::Path::new(name).file_name()?;
        if name.to_string_lossy().starts_with('.') {
            return None;
        }
        gdk_pixbuf::Pixbuf::from_file_at_scale(&icon_dir.join("icons").join(name), size, size, true)
            .ok()?
    } else {
        let bytes = host_icon_bytes(id)?;
        let loader = gdk_pixbuf::PixbufLoader::new();
        loader.write(bytes).ok()?;
        loader.close().ok()?;
        let source = loader.pixbuf()?;
        source
            .scale_simple(size, size, gdk_pixbuf::InterpType::Bilinear)
            .unwrap_or(source)
    };
    Some(gtk::Image::from_pixbuf(Some(&pixbuf)))
}

/// Tinted Lucide icon for cell renderers that need a pixbuf.
pub fn lucide_pixbuf(name: &str, size: i32, ink: Ink) -> Option<gdk_pixbuf::Pixbuf> {
    let mask = icon_mask(name, size)?;
    let probe = gtk::Label::new(None);
    let style = probe.style_context();
    let color = ink_name(ink)
        .and_then(|name| style.lookup_color(name))
        .unwrap_or_else(|| style.color(gtk::StateFlags::NORMAL));
    let surface = gtk::cairo::ImageSurface::create(gtk::cairo::Format::ARgb32, size, size).ok()?;
    let ctx = gtk::cairo::Context::new(&surface).ok()?;
    ctx.set_source_rgba(color.red(), color.green(), color.blue(), 1.0);
    let _ = ctx.mask_surface(&mask, 0.0, 0.0);
    drop(ctx);
    gdk::pixbuf_get_from_surface(&surface, 0, 0, size, size)
}

pub fn class<W: IsA<gtk::Widget>>(w: &W, style: &str) {
    w.style_context().add_class(style);
}
pub fn text(value: &str, style: &str) -> gtk::Label {
    let label = gtk::Label::new(Some(value));
    class(&label, style);
    label.set_xalign(0.0);
    label
}
pub fn narrow(value: &str, style: &str) -> gtk::Label {
    let label = text(value, style);
    label.set_ellipsize(pango::EllipsizeMode::End);
    label.set_max_width_chars(30);
    label
}
pub fn icon(name: &str, size: i32) -> gtk::Image {
    let image = gtk::Image::from_icon_name(Some(name), gtk::IconSize::Button);
    image.set_pixel_size(size);
    image
}
pub fn icon_button(name: &str, tooltip: &str) -> gtk::Button {
    let button = gtk::Button::new();
    // Pointer activation must not move focus away from the terminal or an entry.
    button.set_focus_on_click(false);
    button.add(&icon(name, 16));
    if let Some(accessible) = button.accessible() {
        accessible.set_name(tooltip);
    }
    button.set_tooltip_text(Some(tooltip));
    class(&button, "icon-button");
    button
}
pub fn lucide_button(name: &str, tooltip: &str) -> gtk::Button {
    lucide_button_sized(name, tooltip, 16)
}

pub fn lucide_button_sized(name: &str, tooltip: &str, size: i32) -> gtk::Button {
    let button = gtk::Button::new();
    button.set_focus_on_click(false);
    button.add(&lucide(name, size, Ink::Current));
    if let Some(accessible) = button.accessible() {
        accessible.set_name(tooltip);
    }
    button.set_tooltip_text(Some(tooltip));
    class(&button, "icon-button");
    button
}
pub fn icon_tile(icon: &impl IsA<gtk::Widget>) -> gtk::Box {
    let tile = gtk::Box::new(gtk::Orientation::Vertical, 0);
    class(&tile, "icon-tile");
    tile.set_valign(gtk::Align::Center);
    tile.add(icon);
    tile
}

/// Icon chip plus title/subtitle, shared by the dock and tool panes.
pub fn panel_header(icon: &str, title: &str, subtitle: &str) -> (gtk::Box, gtk::Label) {
    let header = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    class(&header, "panel-header");
    let mark = gtk::Box::new(gtk::Orientation::Vertical, 0);
    class(&mark, "panel-mark");
    mark.set_valign(gtk::Align::Center);
    mark.add(&lucide(icon, 15, Ink::Text));
    header.pack_start(&mark, false, false, 0);
    let copy = gtk::Box::new(gtk::Orientation::Vertical, 1);
    let title_label = text(title, "panel-title");
    let subtitle_label = narrow(subtitle, "panel-subtitle");
    copy.pack_start(&title_label, false, false, 0);
    copy.pack_start(&subtitle_label, false, false, 0);
    header.pack_start(&copy, true, true, 0);
    (header, subtitle_label)
}

pub fn lucide_action(name: &str, icon: &str, ink: Ink) -> gtk::Button {
    let button = gtk::Button::new();
    button.set_focus_on_click(false);
    let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    row.pack_start(&lucide(icon, 15, ink), false, false, 0);
    row.pack_start(&text(name, "action-label"), false, false, 0);
    button.add(&row);
    if let Some(accessible) = button.accessible() {
        accessible.set_name(name);
    }
    button
}

pub fn bounds<W: IsA<gtk::Widget>>(w: &W, top: i32, sides: i32, bottom: i32) {
    w.set_margin_top(top);
    w.set_margin_bottom(bottom);
    w.set_margin_start(sides);
    w.set_margin_end(sides);
}

pub fn scrolled() -> gtk::ScrolledWindow {
    let scroll = gtk::ScrolledWindow::new(None::<&gtk::Adjustment>, None::<&gtk::Adjustment>);
    scroll.set_policy(gtk::PolicyType::Never, gtk::PolicyType::Automatic);
    scroll.set_vexpand(true);
    scroll
}

pub fn protocol_lucide(kind: &str) -> &'static str {
    match kind {
        "local" => "square-terminal",
        "web" => "globe",
        "serial" => "cpu",
        "ftp" | "ftps" | "sftp" => "folder",
        "rdp" | "vnc" | "spice" => "monitor",
        _ => "server",
    }
}

fn brand_pixbuf(size: i32) -> Option<gdk_pixbuf::Pixbuf> {
    let side = size.max(1);
    let pixmap = render_svg(include_bytes!("../assets/miter.svg"), side)?;
    let mut pixels = pixmap.data().to_vec();
    for pixel in pixels.chunks_exact_mut(4) {
        let alpha = u32::from(pixel[3]);
        if alpha > 0 && alpha < 255 {
            for channel in &mut pixel[..3] {
                *channel = (u32::from(*channel) * 255 / alpha).min(255) as u8;
            }
        }
    }
    Some(gdk_pixbuf::Pixbuf::from_mut_slice(
        pixels,
        gdk_pixbuf::Colorspace::Rgb,
        true,
        8,
        side,
        side,
        side * 4,
    ))
}

pub fn mark(size: i32) -> gtk::Image {
    match brand_pixbuf(size) {
        Some(pixbuf) => gtk::Image::from_pixbuf(Some(&pixbuf)),
        None => gtk::Image::new(),
    }
}

pub fn workspace_background(light: bool) -> [u8; 3] {
    if light { [242, 242, 247] } else { [14, 16, 20] }
}

pub fn set_theme(provider: &gtk::CssProvider, light: bool) {
    const DARK: &str = "
@define-color canvas #0e1014;
@define-color panel #151a22;
@define-color bar #0e1014;
@define-color field #1b212b;
@define-color raised #181e27;
@define-color hover #252c36;
@define-color line #2b323d;
@define-color text #f5f6f8;
@define-color muted #aab2bd;
@define-color quiet #8b949f;
@define-color accent #4da3ff;
@define-color accent-dark #ffffff;
@define-color accent-bg #162a40;
@define-color info #8cc2ff;
@define-color warning #ffc978;
@define-color danger #ff8a80;
@define-color sidebar-bg #151a22;
@define-color sidebar-row #1c222d;
@define-color avatar-bg #343e4d;
@define-color window-rule #424b59;
@define-color welcome-edge #758193;
@define-color modal-bg #18181b;
@define-color modal-field #222226;
@define-color modal-track #141417;
@define-color modal-seg-active #3a3a40;
@define-color modal-seg-border #52525b;
@define-color modal-border #2c2c31;
@define-color modal-btn #242429;
@define-color modal-btn-hover #303037;
@define-color modal-primary-bg #e4e4e7;
@define-color modal-primary-hover #ffffff;
@define-color modal-primary-fg #111113;
@define-color required-star #ef4444;";
    const LIGHT: &str = "
@define-color canvas #f5f5f7;
@define-color panel #ffffff;
@define-color bar #ffffff;
@define-color field #eef0f4;
@define-color raised #ffffff;
@define-color hover #e7e9ee;
@define-color line #d5d7dd;
@define-color text #1d1d1f;
@define-color muted #6e6e73;
@define-color quiet #86868b;
@define-color accent #0071e3;
@define-color accent-dark #ffffff;
@define-color accent-bg #e3eefc;
@define-color info #0071e3;
@define-color warning #b25000;
@define-color danger #ff3b30;
@define-color sidebar-bg #f2f2f7;
@define-color sidebar-row #f7f7f7;
@define-color avatar-bg #d9d9d9;
@define-color window-rule #b1b1b4;
@define-color welcome-edge #8a8a91;
@define-color modal-bg #ffffff;
@define-color modal-field #f6f6f8;
@define-color modal-track #efeff3;
@define-color modal-seg-active #ffffff;
@define-color modal-seg-border #d4d4d8;
@define-color modal-border #e4e4e7;
@define-color modal-btn #f4f4f6;
@define-color modal-btn-hover #e9e9ee;
@define-color modal-primary-bg #18181b;
@define-color modal-primary-hover #27272a;
@define-color modal-primary-fg #ffffff;
@define-color required-star #dc2626;";
    #[cfg(windows)]
    const PLATFORM_CSS: &str = "
@define-color window-frame mix(@window-rule, @text, 0.3);
window.misaki, dialog.misaki, menu, popover, tooltip {
  font-family: \"Inter Variable\", \"Microsoft YaHei UI\", \"Microsoft YaHei\", \"Segoe UI\", sans-serif;
  font-size: 13px;
}
.misaki .wallpaper .work-card,
.misaki .wallpaper .work-strip,
.misaki .wallpaper .sidebar,
.misaki .wallpaper .dock-card,
.misaki .wallpaper .rail,
.misaki .wallpaper .settings-view,
.misaki .wallpaper .settings-main,
.misaki .wallpaper .settings-top-strip { background: transparent; }
.misaki .wallpaper .settings-nav {
  background: alpha(@sidebar-bg, 0.62);
  border-right-color: alpha(@text, 0.10);
}
.misaki .wallpaper .settings-card {
  background: alpha(@panel, 0.68);
  border-color: alpha(@text, 0.12);
}
.misaki .wallpaper .settings-back,
.misaki .wallpaper .settings-list-row,
.misaki .wallpaper .settings-action-btn {
  background: alpha(@field, 0.66);
  border-color: alpha(@text, 0.12);
}
.misaki .wallpaper .settings-page-subtitle { color: alpha(@text, 0.72); }
.misaki .wallpaper .settings-status-pill { background: alpha(@panel, 0.62); color: @text; }
.misaki .wallpaper .settings-card .segmented-track {
  background: alpha(@workspace-bg, 0.48);
  border-color: alpha(@text, 0.12);
}
.misaki .wallpaper .settings-card .segmented-btn.active {
  background: alpha(@panel, 0.88);
  border-color: alpha(@text, 0.16);
  color: @text;
}
.misaki .wallpaper .settings-back:hover,
.misaki .wallpaper .settings-action-btn:hover,
.misaki .wallpaper .settings-nav-item:hover:not(.active) { background: alpha(@text, 0.14); }
.misaki .wallpaper .settings-nav-item.active {
  background: alpha(@text, 0.16);
  border-color: alpha(@text, 0.14);
}
.misaki .wallpaper .settings-card entry,
.misaki .wallpaper .settings-card spinbutton,
.misaki .wallpaper .settings-card combobox button,
.misaki .wallpaper .settings-card .notes-field {
  background: alpha(@workspace-bg, 0.42);
  border-color: alpha(@text, 0.14);
}
.misaki .wallpaper .tab-chip.active {
  background: alpha(@text, 0.14);
  border-color: alpha(@text, 0.12);
}
.misaki .wallpaper .tab-chip:hover:not(.active) { background: alpha(@text, 0.08); }
.misaki .wallpaper separator.window-rule,
.misaki .wallpaper separator.sidebar-rule { background: alpha(@text, 0.10); }
.misaki .wallpaper .sidebar-split > separator { border-left-color: alpha(@text, 0.10); }
.misaki .wallpaper .dock-card,
.misaki .wallpaper .rail { border-left-color: alpha(@text, 0.10); }
.misaki .wallpaper .term-header,
.misaki .wallpaper .panel-header,
.misaki .wallpaper .dock-header,
.misaki .wallpaper .tool-heading { border-bottom-color: alpha(@text, 0.10); }

/* Keep contrast on controls, not on the panel behind them. */
.misaki .wallpaper .sidebar row.connection-row:not(:selected) { background: transparent; }
.misaki .wallpaper .sidebar row.connection-row:selected {
  background: alpha(@accent, 0.22);
  border-color: alpha(@accent, 0.30);
}
.misaki .wallpaper .sidebar button.sidebar-footer { background: transparent; }
.misaki .wallpaper .sidebar button.sidebar-local,
.misaki .wallpaper .sidebar .group-count,
.misaki .wallpaper .sidebar entry,
.misaki .wallpaper .dock-card entry,
.misaki .wallpaper .dock-card .path-bar,
.misaki .wallpaper .dock-card .panel-mark,
.misaki .wallpaper .dock-card .tool-card,
.misaki .wallpaper .dock-card .tool-tabs,
.misaki .wallpaper .dock-card .process-sort,
.misaki .wallpaper .dock-card .files-notebook > header tab:checked,
.misaki .wallpaper .dock-card .tool-panel combobox button,
.misaki .wallpaper .dock-card .snippet-row,
.misaki .wallpaper .dock-card .process-row,
.misaki .wallpaper .dock-card .history-row,
.misaki .wallpaper .dock-card row.tool-row,
.misaki .wallpaper .session-status {
  background: alpha(@panel, 0.46);
  border-color: alpha(@text, 0.10);
}
.misaki .wallpaper .dock-card .tool-tabs button.active,
.misaki .wallpaper .dock-card .process-sort-button.active {
  background: alpha(@panel, 0.82);
  border-color: alpha(@text, 0.14);
  color: @text;
}
.misaki .wallpaper .session-tag,
.misaki .wallpaper .session-latency { background: alpha(@accent, 0.18); }
.misaki .wallpaper .dock-card treeview.view:not(:selected) { background: transparent; }
.misaki .wallpaper .sidebar row.connection-row:not(:selected):hover,
.misaki .wallpaper .sidebar .group-toggle:hover,
.misaki .wallpaper .sidebar button.sidebar-footer:hover,
.misaki .wallpaper .sidebar button.sidebar-local:hover,
.misaki .wallpaper .dock-card .snippet-row:hover,
.misaki .wallpaper .dock-card .process-row:hover,
.misaki .wallpaper .dock-card .history-row:hover,
.misaki .wallpaper .dock-card row.tool-row:hover,
.misaki .wallpaper .dock-card treeview.view:not(:selected):hover,
.misaki .wallpaper .dock-card .tool-panel combobox button:hover,
.misaki .wallpaper button.icon-button:hover,
.misaki .wallpaper .rail button:hover { background: alpha(@text, 0.14); }
.misaki .wallpaper button.icon-button.shell-icon.close:hover { background: @danger; color: #ffffff; }

.misaki .welcome-title, .misaki .welcome-subtitle { font-family: inherit; }
.misaki.opaque-dialog { background-color: @modal-bg; border-radius: 0; }
.misaki.opaque-dialog decoration { border: 0; margin: 0; box-shadow: none; }
.misaki.opaque-dialog .dialog-header { background-color: @modal-bg; }
.misaki.opaque-dialog .glass-body { background-color: @modal-bg; }
.misaki.opaque-dialog .dialog-action-area { background-color: @modal-bg; }
";
    #[cfg(not(windows))]
    const PLATFORM_CSS: &str = "";
    let [r, g, b] = workspace_background(light);
    let result = provider.load_from_data(
        format!(
            "@define-color workspace-bg #{r:02x}{g:02x}{b:02x};\n{}\n{}\n{PLATFORM_CSS}",
            if light { LIGHT } else { DARK },
            include_str!("style.css")
        )
        .as_bytes(),
    );
    if let Err(error) = result {
        eprintln!("native theme: {error}");
    }
    if let Some(settings) = gtk::Settings::default() {
        settings.set_gtk_application_prefer_dark_theme(!light);
    }
}

pub fn install_theme(light: bool) -> gtk::CssProvider {
    #[cfg(windows)]
    crate::windows_typography::install();
    let provider = gtk::CssProvider::new();
    set_theme(&provider, light);
    if let Some(screen) = gdk::Screen::default() {
        gtk::StyleContext::add_provider_for_screen(
            &screen,
            &provider,
            gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
        );
    }
    provider
}

pub fn dialogue(
    title: &str,
    parent: &impl IsA<gtk::Window>,
    buttons: &[(&str, gtk::ResponseType)],
) -> gtk::Dialog {
    dialogue_opt(title, Some(parent.upcast_ref::<gtk::Window>()), buttons)
}

pub fn dialogue_opt(
    title: &str,
    parent: Option<&gtk::Window>,
    buttons: &[(&str, gtk::ResponseType)],
) -> gtk::Dialog {
    let dialog = gtk::Dialog::with_buttons(
        Some(title),
        parent,
        gtk::DialogFlags::MODAL | gtk::DialogFlags::DESTROY_WITH_PARENT,
        buttons,
    );
    class(&dialog, "misaki");
    class(&dialog.content_area(), "glass-body");
    prepare_dialog_frame(&dialog);
    install_titlebar(&dialog, title);
    dialog.set_resizable(true);
    dialog.set_default_width(540);
    if let Some(button) = dialog.widget_for_response(gtk::ResponseType::Accept) {
        class(&button, "primary-action");
    }
    dialog
}

pub fn dismiss<D>(dialog: &D)
where
    D: gtk::prelude::WidgetExtManual,
{
    // After a dialog response the caller is done with the window and its children.
    // `Window::close` dispatches another delete event, which can be swallowed
    // when started from the nested dialog loop or an active file chooser.
    // SAFETY: Callers have already read the response and no longer use the widgets.
    unsafe { dialog.destroy() };
}

fn prepare_dialog_frame(window: &impl IsA<gtk::Window>) {
    let window = window.upcast_ref::<gtk::Window>();
    #[cfg(windows)]
    {
        class(window, "opaque-dialog");
        crate::windows_frame::install(window);
    }
    #[cfg(not(windows))]
    {
        let widget = window.upcast_ref::<gtk::Widget>();
        widget.set_app_paintable(true);
        if let Some(screen) = widget.screen()
            && let Some(visual) = screen.rgba_visual()
        {
            widget.set_visual(Some(&visual));
        }
    }
}

fn is_interactive_widget(widget: &gtk::Widget) -> bool {
    widget.is::<gtk::Button>()
        || widget.is::<gtk::Entry>()
        || widget.is::<gtk::ComboBox>()
        || widget.is::<gtk::Switch>()
        || widget.is::<gtk::Scale>()
        || widget.is::<gtk::Scrollbar>()
        || widget.is::<gtk::TextView>()
        || widget.is::<gtk::TreeView>()
        || widget.is::<gtk::ListBoxRow>()
        || widget.is::<gtk::Expander>()
        || widget.style_context().has_class("tab-chip")
}

fn point_hits_interactive(
    widget: &gtk::Widget,
    window: &gtk::Window,
    wx: i32,
    wy: i32,
) -> bool {
    if !widget.is_visible() || !widget.is_mapped() {
        return false;
    }
    let alloc = widget.allocation();
    if alloc.width() <= 0 || alloc.height() <= 0 {
        return false;
    }
    if let Some((cx, cy)) = widget.translate_coordinates(window, 0, 0) {
        let inside = wx >= cx
            && wx < cx + alloc.width()
            && wy >= cy
            && wy < cy + alloc.height();
        if !inside {
            return false;
        }
        if is_interactive_widget(widget) {
            return true;
        }
    }
    if let Ok(container) = widget.clone().downcast::<gtk::Container>() {
        for child in container.children() {
            if point_hits_interactive(&child, window, wx, wy) {
                return true;
            }
        }
    }
    false
}

fn event_hits_interactive(
    root: &gtk::Widget,
    window: &gtk::Window,
    event: &gdk::EventButton,
) -> bool {
    let Some(surface) = window.window() else {
        return false;
    };
    let (left, top) = surface.root_coords(0, 0);
    let (rx, ry) = event.root();
    let wx = (rx - f64::from(left)).round() as i32;
    let wy = (ry - f64::from(top)).round() as i32;
    point_hits_interactive(root, window, wx, wy)
}

pub fn resize_from_edge(window: &gtk::Window, event: &gdk::EventButton) -> bool {
    if event.button() != 1 || window.is_maximized() || !window.is_resizable() {
        return false;
    }
    if event_hits_interactive(window.upcast_ref(), window, event) {
        return false;
    }
    let Some(surface) = window.window() else {
        return false;
    };
    let (left, top) = surface.root_coords(0, 0);
    let (root_x, root_y) = event.root();
    let x = root_x as i32 - left;
    let y = root_y as i32 - top;
    let edge = match (
        x <= 5,
        x >= window.allocated_width() - 5,
        y <= 5,
        y >= window.allocated_height() - 5,
    ) {
        (true, _, true, _) => gdk::WindowEdge::NorthWest,
        (_, true, true, _) => gdk::WindowEdge::NorthEast,
        (true, _, _, true) => gdk::WindowEdge::SouthWest,
        (_, true, _, true) => gdk::WindowEdge::SouthEast,
        (true, _, _, _) => gdk::WindowEdge::West,
        (_, true, _, _) => gdk::WindowEdge::East,
        (_, _, true, _) => gdk::WindowEdge::North,
        (_, _, _, true) => gdk::WindowEdge::South,
        _ => return false,
    };
    window.begin_resize_drag(edge, 1, root_x as i32, root_y as i32, event.time());
    true
}

/// Enable top-bar window dragging (and optional double-click maximize) on empty space only.
/// Interactive child controls (buttons, tabs, inputs) are never intercepted.
pub fn attach_window_drag<W: IsA<gtk::Widget>>(
    window: &gtk::Window,
    widget: &W,
    allow_maximize: bool,
) {
    widget.add_events(
        gdk::EventMask::BUTTON_PRESS_MASK
            | gdk::EventMask::BUTTON_RELEASE_MASK
            | gdk::EventMask::BUTTON1_MOTION_MASK,
    );
    let press_origin: Rc<Cell<Option<(f64, f64, u32)>>> = Rc::new(Cell::new(None));

    let weak = window.downgrade();
    let origin_press = press_origin.clone();
    widget.connect_button_press_event(move |widget, event| {
        if event.button() != 1 {
            return glib::Propagation::Proceed;
        }
        let Some(window) = weak.upgrade() else {
            return glib::Propagation::Proceed;
        };
        if event_hits_interactive(widget.upcast_ref(), &window, event) {
            origin_press.set(None);
            return glib::Propagation::Proceed;
        }
        if resize_from_edge(&window, event) {
            origin_press.set(None);
            return glib::Propagation::Stop;
        }
        if allow_maximize && event.event_type() == gdk::EventType::DoubleButtonPress {
            origin_press.set(None);
            if window.is_maximized() {
                window.unmaximize();
            } else {
                window.maximize();
            }
            return glib::Propagation::Stop;
        }
        if event.event_type() == gdk::EventType::ButtonPress {
            let (rx, ry) = event.root();
            origin_press.set(Some((rx, ry, event.time())));
            return glib::Propagation::Stop;
        }
        glib::Propagation::Proceed
    });

    let weak = window.downgrade();
    let origin_motion = press_origin.clone();
    widget.connect_motion_notify_event(move |_, event| {
        let Some((ox, oy, time)) = origin_motion.get() else {
            return glib::Propagation::Proceed;
        };
        if !event.state().contains(gdk::ModifierType::BUTTON1_MASK) {
            origin_motion.set(None);
            return glib::Propagation::Proceed;
        }
        let (rx, ry) = event.root();
        if (rx - ox).hypot(ry - oy) < 4.0 {
            return glib::Propagation::Proceed;
        }
        origin_motion.set(None);
        let Some(window) = weak.upgrade() else {
            return glib::Propagation::Proceed;
        };
        #[cfg(windows)]
        if crate::windows_frame::begin_drag(&window) {
            return glib::Propagation::Stop;
        }
        window.begin_move_drag(1, rx as i32, ry as i32, time);
        glib::Propagation::Stop
    });

    let origin_release = press_origin;
    widget.connect_button_release_event(move |_, event| {
        if event.button() == 1 {
            origin_release.set(None);
        }
        glib::Propagation::Proceed
    });
}

fn install_titlebar<W: IsA<gtk::Window>>(window: &W, title: &str) {
    let bar = gtk::Box::new(gtk::Orientation::Horizontal, 12);
    class(&bar, "dialog-header");
    let title_label = text(title, "dialog-title");
    title_label.set_xalign(0.0);
    title_label.set_ellipsize(pango::EllipsizeMode::End);
    title_label.set_valign(gtk::Align::Center);
    bar.pack_start(&title_label, true, true, 0);
    let close = lucide_button_sized("x", "关闭", 14);
    class(&close, "dialog-close");
    close.set_valign(gtk::Align::Center);
    close.set_can_focus(false);
    let weak = window.upcast_ref::<gtk::Window>().downgrade();
    close.connect_clicked(move |_| {
        if let Some(window) = weak.upgrade() {
            if let Ok(dialog) = window.clone().downcast::<gtk::Dialog>() {
                dialog.response(gtk::ResponseType::DeleteEvent);
            } else {
                window.close();
            }
        }
    });
    bar.pack_end(&close, false, false, 0);
    let drag = gtk::EventBox::new();
    drag.set_visible_window(true);
    class(&drag, "titlebar");
    class(&drag, "dialog-header-wrap");
    drag.add(&bar);
    attach_window_drag(window.upcast_ref::<gtk::Window>(), &drag, false);
    window.set_titlebar(Some(&drag));
}

fn build_alert_body(icon_name: &str, ink: Ink, body: &str) -> gtk::Box {
    let row = gtk::Box::new(gtk::Orientation::Horizontal, 14);
    bounds(&row, 18, 20, 18);
    let badge = gtk::Box::new(gtk::Orientation::Vertical, 0);
    class(&badge, "alert-badge");
    badge.set_valign(gtk::Align::Start);
    badge.add(&lucide(icon_name, 18, ink));
    row.pack_start(&badge, false, false, 0);
    let copy = text(body, "dialog-body-copy");
    copy.set_line_wrap(true);
    copy.set_line_wrap_mode(pango::WrapMode::WordChar);
    copy.set_max_width_chars(52);
    copy.set_selectable(true);
    copy.set_valign(gtk::Align::Center);
    row.pack_start(&copy, true, true, 0);
    row
}

pub fn message(parent: &gtk::ApplicationWindow, heading: &str, body: &str, kind: gtk::MessageType) {
    let dialog = dialogue(heading, parent, &[("确定", gtk::ResponseType::Accept)]);
    dialog.set_default_size(430, -1);
    dialog.set_resizable(false);
    let (icon_name, ink) = match kind {
        gtk::MessageType::Error => ("x", Ink::Danger),
        gtk::MessageType::Warning => ("shield", Ink::Warning),
        _ => ("info", Ink::Info),
    };
    dialog
        .content_area()
        .pack_start(&build_alert_body(icon_name, ink, body), true, true, 0);
    dialog.set_default_response(gtk::ResponseType::Accept);
    dialog.connect_response(|dialog, _| dismiss(dialog));
    dialog.show_all();
}

pub fn confirm(parent: &gtk::ApplicationWindow, heading: &str, body: &str) -> bool {
    confirm_action(
        Some(parent.upcast_ref::<gtk::Window>()),
        heading,
        body,
        "取消",
        "继续",
        false,
    )
}

pub fn confirm_action(
    parent: Option<&gtk::Window>,
    heading: &str,
    body: &str,
    cancel_label: &str,
    accept_label: &str,
    destructive: bool,
) -> bool {
    let dialog = dialogue_opt(
        heading,
        parent,
        &[
            (cancel_label, gtk::ResponseType::Cancel),
            (accept_label, gtk::ResponseType::Accept),
        ],
    );
    dialog.set_default_size(440, -1);
    dialog.set_resizable(false);
    if destructive && let Some(button) = dialog.widget_for_response(gtk::ResponseType::Accept) {
        button.style_context().remove_class("primary-action");
        class(&button, "danger-action");
    }
    let (icon_name, ink) = if destructive {
        ("trash-2", Ink::Danger)
    } else {
        ("shield", Ink::Accent)
    };
    dialog
        .content_area()
        .pack_start(&build_alert_body(icon_name, ink, body), true, true, 0);
    dialog.set_default_response(gtk::ResponseType::Cancel);
    dialog.show_all();
    let accept = dialog.run() == gtk::ResponseType::Accept;
    dismiss(&dialog);
    accept
}

pub fn section(grid: &gtk::Grid, row: i32, value: &str) {
    let label = text(value, "section-kicker");
    label.set_margin_top(8);
    grid.attach(&label, 0, row, 2, 1);
}
pub fn field<W: IsA<gtk::Widget>>(grid: &gtk::Grid, row: i32, name: &str, control: &W) {
    let label = gtk::Label::with_mnemonic(name);
    label.set_mnemonic_widget(Some(control));
    label.set_xalign(0.0);
    class(&label, "field-label");
    grid.attach(&label, 0, row, 1, 1);
    control.set_hexpand(true);
    grid.attach(control, 1, row, 1, 1);
}

pub fn error_chain(error: &anyhow::Error) -> String {
    format!("{error:#}")
}

pub fn background_cover(
    cr: &gtk::cairo::Context,
    image: &gdk_pixbuf::Pixbuf,
    w: f64,
    h: f64,
    opacity: f64,
) {
    let scale = (w / f64::from(image.width())).max(h / f64::from(image.height()));
    if scale <= 0.0 {
        return;
    }
    let _ = cr.save();
    cr.translate(
        (w - f64::from(image.width()) * scale) / 2.0,
        (h - f64::from(image.height()) * scale) / 2.0,
    );
    cr.scale(scale, scale);
    cr.set_source_pixbuf(image, 0.0, 0.0);
    let _ = cr.paint_with_alpha(opacity);
    let _ = cr.restore();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_bundled_icon_renders() {
        for name in ICON_NAMES {
            assert!(
                icon_mask(name, 17).is_some(),
                "icon {name} failed to parse or render"
            );
        }
        assert!(brand_pixbuf(64).is_some(), "app icon failed to render");
    }
}

pub type TaskResult<T> = Result<T, anyhow::Error>;
pub fn background_work<T: Send + 'static>(
    work: impl FnOnce() -> TaskResult<T> + Send + 'static,
    ready: impl FnOnce(TaskResult<T>) + 'static,
) {
    // Let GLib wake the UI once per result instead of polling each worker.
    #[allow(deprecated)]
    let (send, receive) = glib::MainContext::channel(glib::Priority::DEFAULT_IDLE);
    let notification = send.clone();
    let mut ready = Some(ready);
    receive.attach(None, move |result| {
        if let Some(ready) = ready.take() {
            ready(result);
        }
        glib::ControlFlow::Break
    });
    let worker = std::thread::Builder::new()
        .name("miter-work".into())
        .spawn(move || {
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(work))
                .unwrap_or_else(|_| Err(anyhow::anyhow!("后台操作中断")));
            let _ = send.send(result);
        });
    if let Err(error) = worker {
        let _ = notification.send(Err(anyhow::Error::new(error).context("无法启动后台操作")));
    }
}
