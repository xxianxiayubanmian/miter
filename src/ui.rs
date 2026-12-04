use gdk::prelude::GdkContextExt;
use gtk::{gdk, gdk_pixbuf, glib, pango, prelude::*};
use std::{cell::RefCell, collections::HashMap};

/// Theme ink for embedded line icons.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)]
pub enum Ink {
    Text,
    Muted,
    Accent,
    Inverse,
    Info,
    Warning,
    Danger,
}

fn ink_name(ink: Ink) -> &'static str {
    match ink {
        Ink::Text => "text",
        Ink::Muted => "muted",
        Ink::Accent => "accent",
        Ink::Inverse => "accent-dark",
        Ink::Info => "info",
        Ink::Warning => "warning",
        Ink::Danger => "danger",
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
        let color = style
            .lookup_color(ink_name(ink))
            .unwrap_or_else(|| style.color(gtk::StateFlags::NORMAL));
        if let Some(mask) = icon_mask(&icon, size) {
            cr.set_source_rgba(color.red(), color.green(), color.blue(), 1.0);
            let _ = cr.mask_surface(&mask, 0.0, 0.0);
        }
        glib::Propagation::Proceed
    });
    area.connect_style_updated(|area| area.queue_draw());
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
    let color = style
        .lookup_color(ink_name(ink))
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
    button.add(&lucide(name, size, Ink::Muted));
    if let Some(accessible) = button.accessible() {
        accessible.set_name(tooltip);
    }
    button.set_tooltip_text(Some(tooltip));
    class(&button, "icon-button");
    button
}
pub fn icon_tile(icon: &gtk::Image) -> gtk::Box {
    let tile = gtk::Box::new(gtk::Orientation::Vertical, 0);
    class(&tile, "icon-tile");
    tile.set_valign(gtk::Align::Center);
    tile.add(icon);
    tile
}

/// Icon chip plus title/subtitle, shared by the dock and tool panes.
pub fn panel_header(icon: &str, title: &str, subtitle: &str) -> (gtk::Box, gtk::Label) {
    let header = gtk::Box::new(gtk::Orientation::Horizontal, 10);
    class(&header, "panel-header");
    let mark = gtk::Box::new(gtk::Orientation::Vertical, 0);
    class(&mark, "panel-mark");
    mark.set_valign(gtk::Align::Center);
    mark.add(&lucide(icon, 16, Ink::Text));
    header.pack_start(&mark, false, false, 0);
    let copy = gtk::Box::new(gtk::Orientation::Vertical, 2);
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
    row.pack_start(&lucide(icon, 16, ink), false, false, 0);
    row.pack_start(&text(name, "action-label"), false, false, 0);
    button.add(&row);
    if let Some(accessible) = button.accessible() {
        accessible.set_name(name);
    }
    button
}

pub fn action(name: &str, icon_name: &str) -> gtk::Button {
    let button = gtk::Button::new();
    button.set_focus_on_click(false);
    let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    row.pack_start(&icon(icon_name, 16), false, false, 0);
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

pub fn protocol_icon(kind: &str) -> &'static str {
    match kind {
        "local" => "utilities-terminal-symbolic",
        "web" => "web-browser-symbolic",
        "serial" => "preferences-system-devices-symbolic",
        "ftp" | "ftps" => "folder-remote-symbolic",
        "rdp" | "vnc" | "spice" => "video-display-symbolic",
        _ => "network-server-symbolic",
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
@define-color workspace-bg #0e1014;
@define-color sidebar-bg #151a22;
@define-color sidebar-row #1c222d;
@define-color avatar-bg #343e4d;
@define-color window-rule #424b59;
@define-color welcome-edge #758193;";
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
@define-color workspace-bg #f2f2f7;
@define-color sidebar-bg #f2f2f7;
@define-color sidebar-row #f7f7f7;
@define-color avatar-bg #d9d9d9;
@define-color window-rule #b1b1b4;
@define-color welcome-edge #8a8a91;";
    let result = provider.load_from_data(
        format!(
            "{}\n{}",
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
    let dialog = gtk::Dialog::with_buttons(
        Some(title),
        Some(parent.upcast_ref::<gtk::Window>()),
        gtk::DialogFlags::MODAL | gtk::DialogFlags::DESTROY_WITH_PARENT,
        buttons,
    );
    class(&dialog, "misaki");
    class(&dialog.content_area(), "glass-body");
    enable_glass(&dialog);
    install_titlebar(&dialog, title);
    dialog.set_resizable(true);
    dialog.set_default_width(560);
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

fn enable_glass<W: IsA<gtk::Window> + IsA<gtk::Widget>>(window: &W) {
    let widget = window.upcast_ref::<gtk::Widget>();
    widget.set_app_paintable(true);
    if let Some(screen) = widget.screen()
        && let Some(visual) = screen.rgba_visual()
    {
        widget.set_visual(Some(&visual));
    }
}

fn install_titlebar<W: IsA<gtk::Window>>(window: &W, title: &str) {
    let header = gtk::HeaderBar::new();
    header.set_title(Some(title));
    header.set_show_close_button(true);
    header.set_decoration_layout(Some(":close"));
    class(&header, "dialog-header");
    window.set_titlebar(Some(&header));
}

pub fn message(parent: &gtk::ApplicationWindow, heading: &str, body: &str, kind: gtk::MessageType) {
    let dialog = gtk::MessageDialog::new(
        Some(parent),
        gtk::DialogFlags::MODAL | gtk::DialogFlags::DESTROY_WITH_PARENT,
        kind,
        gtk::ButtonsType::Close,
        heading,
    );
    class(&dialog, "misaki");
    class(&dialog.content_area(), "glass-body");
    enable_glass(&dialog);
    install_titlebar(&dialog, heading);
    dialog.set_secondary_text(Some(body));
    dialog.connect_response(|dialog, _| dismiss(dialog));
    dialog.show();
}

pub fn confirm(parent: &gtk::ApplicationWindow, heading: &str, body: &str) -> bool {
    let dialog = gtk::MessageDialog::new(
        Some(parent),
        gtk::DialogFlags::MODAL | gtk::DialogFlags::DESTROY_WITH_PARENT,
        gtk::MessageType::Question,
        gtk::ButtonsType::None,
        heading,
    );
    class(&dialog, "misaki");
    class(&dialog.content_area(), "glass-body");
    enable_glass(&dialog);
    install_titlebar(&dialog, heading);
    dialog.set_secondary_text(Some(body));
    dialog.add_button("取消", gtk::ResponseType::Cancel);
    dialog.add_button("继续", gtk::ResponseType::Accept);
    dialog.set_default_response(gtk::ResponseType::Cancel);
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
