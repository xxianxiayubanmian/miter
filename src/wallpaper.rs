use crate::{model::Appearance, ui};
use anyhow::{Context, Result, bail, ensure};
use gtk::{gdk_pixbuf, glib, prelude::*};
#[cfg(windows)]
use std::sync::Arc;
use std::{
    cell::{Cell, RefCell},
    io::{Read, Write},
    path::{Component, Path},
    process::{Command, Stdio},
    rc::Rc,
};

const LIMIT: u64 = 20 * 1024 * 1024;
const MAX_DIMENSION: i32 = 4096;

pub struct Wallpaper {
    surface: gtk::Overlay,
    state: Rc<State>,
}

struct CachedCover {
    generation: u64,
    width: i32,
    height: i32,
    pixbuf: gdk_pixbuf::Pixbuf,
}
#[derive(Default)]
struct State {
    generation: Cell<u64>,
    source: RefCell<String>,
    image: RefCell<Option<gdk_pixbuf::Pixbuf>>,
    #[cfg(windows)]
    web_image: RefCell<Option<Arc<[u8]>>>,
    opacity: Cell<f64>,
    radius: Cell<i32>,
}

#[cfg(windows)]
pub struct TerminalWallpaper {
    state: std::rc::Weak<State>,
    surface: glib::WeakRef<gtk::Overlay>,
}

#[cfg(windows)]
#[derive(Clone, Copy, PartialEq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TerminalWallpaperGeometry {
    pub revision: u64,
    opacity: f64,
    width: i32,
    height: i32,
    x: i32,
    y: i32,
    terminal_width: i32,
}

#[cfg(windows)]
impl TerminalWallpaper {
    pub fn geometry(&self, terminal: &gtk::DrawingArea) -> Option<TerminalWallpaperGeometry> {
        let state = self.state.upgrade()?;
        let opacity = state.opacity.get();
        if opacity <= 0.0 || state.image.borrow().is_none() {
            return None;
        }
        let surface = self.surface.upgrade()?;
        let (x, y) = terminal.translate_coordinates(&surface, 0, 0)?;
        Some(TerminalWallpaperGeometry {
            revision: state.generation.get(),
            opacity,
            width: surface.allocated_width(),
            height: surface.allocated_height(),
            x,
            y,
            terminal_width: terminal.allocated_width(),
        })
    }

    pub fn png(&self, revision: u64) -> Option<Arc<[u8]>> {
        let state = self.state.upgrade()?;
        if state.generation.get() != revision {
            return None;
        }
        let mut cached = state.web_image.borrow_mut();
        if cached.is_none() {
            let image = state.image.borrow();
            *cached = match image
                .as_ref()?
                .save_to_bufferv("png", &[("compression", "1")])
            {
                Ok(buffer) => Some(buffer.into()),
                Err(error) => {
                    eprintln!("Miter: 无法为终端编码背景图片：{error}");
                    None
                }
            };
        }
        cached.clone()
    }
}

impl Wallpaper {
    pub fn new(content: &impl IsA<gtk::Widget>) -> Self {
        let surface = gtk::Overlay::new();
        // GTK measures the main child, not overlays. Keep workspace sizing on content,
        // with the image painted behind it in the overlay container's draw handler.
        surface.add(content);
        let state = Rc::new(State::default());
        let shared = state.clone();
        let cache: RefCell<Option<CachedCover>> = RefCell::new(None);
        surface.connect_draw(move |widget, cr| {
            let image = shared.image.borrow();
            if let Some(image) = image.as_ref().filter(|_| shared.opacity.get() > 0.0) {
                let allocation = widget.allocation();
                let width = f64::from(allocation.width());
                let height = f64::from(allocation.height());
                let radius = f64::from(shared.radius.get());
                if radius > 0.0 {
                    let _ = cr.save();
                    rounded_rect(cr, 0.5, 0.5, width - 1.0, height - 1.0, radius);
                    let _ = cr.clip();
                }
                let fallback = f64::from(widget.scale_factor().max(1));
                let (dx, _) = cr.user_to_device_distance(1.0, 0.0).unwrap_or((fallback, 0.0));
                let (_, dy) = cr.user_to_device_distance(0.0, 1.0).unwrap_or((0.0, fallback));
                let target_w = (width * dx.abs().max(1.0)).round().max(1.0) as i32;
                let target_h = (height * dy.abs().max(1.0)).round().max(1.0) as i32;
                let generation = shared.generation.get();
                let mut cached = cache.borrow_mut();
                let needs_rebuild = cached.as_ref().is_none_or(|entry| {
                    entry.generation != generation
                        || entry.width != target_w
                        || entry.height != target_h
                });
                if needs_rebuild {
                    *cached = cover_pixbuf(image, target_w, target_h).map(|pixbuf| CachedCover {
                        generation,
                        width: target_w,
                        height: target_h,
                        pixbuf,
                    });
                }
                if let Some(entry) = cached.as_ref() {
                    use gtk::gdk::prelude::GdkContextExt;
                    let _ = cr.save();
                    cr.scale(width / f64::from(entry.width), height / f64::from(entry.height));
                    cr.set_source_pixbuf(&entry.pixbuf, 0.0, 0.0);
                    cr.source().set_filter(gtk::cairo::Filter::Fast);
                    let _ = cr.paint_with_alpha(shared.opacity.get());
                    let _ = cr.restore();
                } else {
                    ui::background_cover(cr, image, width, height, shared.opacity.get());
                }
                if radius > 0.0 {
                    let _ = cr.restore();
                    rounded_rect(cr, 0.5, 0.5, width - 1.0, height - 1.0, radius);
                    cr.set_line_width(1.0);
                    if let Some(color) = widget.style_context().lookup_color("line") {
                        cr.set_source_rgba(color.red(), color.green(), color.blue(), 0.55);
                    }
                    let _ = cr.stroke();
                }
            }
            glib::Propagation::Proceed
        });
        Self { surface, state }
    }

    pub fn widget(&self) -> &gtk::Overlay {
        &self.surface
    }

    pub fn preview(&self, content: &impl IsA<gtk::Widget>) -> Self {
        let preview = Self::new(content);
        preview
            .state
            .source
            .replace(self.state.source.borrow().clone());
        preview
            .state
            .image
            .replace(self.state.image.borrow().clone());
        preview.set_opacity((self.state.opacity.get() * 100.0).round() as u8);
        preview.state.radius.set(16);
        preview
    }

    #[cfg(not(windows))]
    pub fn is_visible(&self) -> bool {
        self.state.opacity.get() > 0.0 && self.state.image.borrow().is_some()
    }

    #[cfg(windows)]
    pub fn for_terminal(&self) -> TerminalWallpaper {
        TerminalWallpaper {
            state: Rc::downgrade(&self.state),
            surface: self.surface.downgrade(),
        }
    }

    pub fn set_opacity(&self, opacity: u8) {
        self.state.opacity.set(f64::from(opacity.min(100)) / 100.0);
        update_surface(&self.state, &self.surface);
    }

    pub fn apply(
        &self,
        settings: &Appearance,
        proxy: Option<&str>,
        cb: impl FnOnce(Result<()>) + 'static,
    ) {
        let source = settings.wallpaper.trim();
        if self.state.source.borrow().as_str() == source
            && (source.is_empty() || self.state.image.borrow().is_some())
        {
            self.set_opacity(settings.wallpaper_opacity);
            return;
        }
        self.state.source.replace(source.to_owned());
        let generation = self.state.generation.get().wrapping_add(1);
        self.state.generation.set(generation);
        self.state.image.replace(None);
        #[cfg(windows)]
        self.state.web_image.take();
        self.set_opacity(settings.wallpaper_opacity);
        if source.is_empty() {
            return;
        }
        let state = Rc::downgrade(&self.state);
        let surface = self.surface.downgrade();
        let source = source.to_owned();
        let proxy = proxy.map(|address| zeroize::Zeroizing::new(address.to_owned()));
        ui::background_work(
            move || read_image(&source, proxy.as_ref().map(|address| address.as_str())),
            move |result| {
                let (Some(state), Some(surface)) = (state.upgrade(), surface.upgrade()) else {
                    return;
                };
                if state.generation.get() != generation {
                    return;
                }
                match result.and_then(|bytes| decode(&bytes)) {
                    Ok(image) => {
                        state.image.replace(Some(image));
                        update_surface(&state, &surface);
                        cb(Ok(()));
                    }
                    Err(error) => cb(Err(error)),
                }
            },
        );
    }
}

fn update_surface(state: &State, surface: &gtk::Overlay) {
    if state.opacity.get() > 0.0 && state.image.borrow().is_some() {
        ui::class(surface, "wallpaper");
    } else {
        surface.style_context().remove_class("wallpaper");
    }
    surface.queue_draw();
}

fn rounded_rect(cr: &gtk::cairo::Context, x: f64, y: f64, w: f64, h: f64, radius: f64) {
    use std::f64::consts::{FRAC_PI_2, PI};
    let radius = radius.min(w / 2.0).min(h / 2.0);
    cr.new_sub_path();
    cr.arc(x + w - radius, y + radius, radius, -FRAC_PI_2, 0.0);
    cr.arc(x + w - radius, y + h - radius, radius, 0.0, FRAC_PI_2);
    cr.arc(x + radius, y + h - radius, radius, FRAC_PI_2, PI);
    cr.arc(x + radius, y + radius, radius, PI, 1.5 * PI);
    cr.close_path();
}

fn read_image(source: &str, proxy: Option<&str>) -> Result<Vec<u8>> {
    let path = Path::new(source);
    // On Windows a drive letter looks like a URL scheme. Resolve native
    // path prefixes before treating the source as a URL.
    if matches!(path.components().next(), Some(Component::Prefix(_))) {
        return read_local(path);
    }
    if let Ok(url) = url::Url::parse(source) {
        match url.scheme() {
            "http" | "https" => {
                ensure!(
                    url.username().is_empty() && url.password().is_none(),
                    "背景地址不允许包含登录凭据"
                );
                let mut curl = Command::new("curl");
                curl.args([
                    "-q",
                    "--fail",
                    "--silent",
                    "--show-error",
                    "--location",
                    "--max-redirs",
                    "3",
                    "--proto",
                    "=http,https",
                    "--proto-redir",
                    "=http,https",
                    "--max-time",
                    "10",
                    "--max-filesize",
                    "20971520",
                    "--url",
                    url.as_str(),
                ]);
                let result = if let Some(proxy) = proxy {
                    ensure!(!proxy.trim().is_empty(), "已启用全局代理，但未填写代理地址");
                    crate::proxy::validate(proxy)?;
                    let mut address = url::Url::parse(proxy.trim())
                        .map_err(|_| anyhow::anyhow!("代理地址无效"))?;
                    if matches!(address.scheme(), "socks" | "socks5") {
                        address
                            .set_scheme("socks5h")
                            .map_err(|_| anyhow::anyhow!("代理地址无效"))?;
                    }
                    // Credentials go through stdin, never argv. An explicit setting wins over NO_PROXY.
                    let config = zeroize::Zeroizing::new(format!(
                        "proxy = \"{}\"\n",
                        address.as_str().replace('\\', "\\\\").replace('"', "\\\"")
                    ));
                    let mut child = curl
                        .args(["--config", "-", "--noproxy", "", "--proxytunnel"])
                        .stdin(Stdio::piped())
                        .stdout(Stdio::piped())
                        .stderr(Stdio::null())
                        .spawn()
                        .context("网络背景需要 curl")?;
                    let send = child
                        .stdin
                        .take()
                        .expect("piped curl stdin")
                        .write_all(config.as_bytes());
                    let result = child.wait_with_output().context("无法下载背景图片")?;
                    send.context("无法配置图片代理")?;
                    ensure!(
                        result.status.success(),
                        "通过全局代理下载图片失败（{}）",
                        result.status
                    );
                    result
                } else {
                    let result = curl.output().context("网络背景需要 curl")?;
                    ensure!(
                        result.status.success(),
                        "下载图片失败：{}",
                        String::from_utf8_lossy(&result.stderr).trim()
                    );
                    result
                };
                ensure!(result.stdout.len() as u64 <= LIMIT, "图片超过 20 MiB");
                return Ok(result.stdout);
            }
            "file" => return read_local(&url.to_file_path().ok().context("无法读取图片路径")?),
            _ => bail!("背景仅支持本地文件和 HTTP(S) 地址"),
        }
    }
    read_local(path)
}

fn read_local(path: &Path) -> Result<Vec<u8>> {
    ensure!(path.is_file(), "背景路径不是文件");
    let file = std::fs::File::open(path).context("无法读取背景文件")?;
    ensure!(file.metadata()?.len() <= LIMIT, "图片超过 20 MiB");
    let mut data = Vec::new();
    file.take(LIMIT + 1).read_to_end(&mut data)?;
    ensure!(data.len() as u64 <= LIMIT, "图片超过 20 MiB");
    Ok(data)
}

fn decode(bytes: &[u8]) -> Result<gdk_pixbuf::Pixbuf> {
    let loader = gdk_pixbuf::PixbufLoader::new();
    loader.connect_size_prepared(|loader, w, h| {
        if w.max(h) > MAX_DIMENSION {
            let scale = f64::from(MAX_DIMENSION) / f64::from(w.max(h));
            loader.set_size(
                (f64::from(w) * scale).round().max(1.) as i32,
                (f64::from(h) * scale).round().max(1.) as i32,
            );
        }
    });
    loader.write(bytes)?;
    loader.close()?;
    loader.pixbuf().context("无法解码背景图片")
}

fn cover_pixbuf(
    image: &gdk_pixbuf::Pixbuf,
    target_w: i32,
    target_h: i32,
) -> Option<gdk_pixbuf::Pixbuf> {
    if target_w <= 0 || target_h <= 0 || image.width() <= 0 || image.height() <= 0 {
        return None;
    }
    if image.width() == target_w && image.height() == target_h {
        return Some(image.clone());
    }
    let dest = gdk_pixbuf::Pixbuf::new(
        gdk_pixbuf::Colorspace::Rgb,
        image.has_alpha(),
        8,
        target_w,
        target_h,
    )?;
    let scale = (f64::from(target_w) / f64::from(image.width()))
        .max(f64::from(target_h) / f64::from(image.height()));
    let offset_x = (f64::from(target_w) - f64::from(image.width()) * scale) / 2.0;
    let offset_y = (f64::from(target_h) - f64::from(image.height()) * scale) / 2.0;
    image.scale(
        &dest,
        0,
        0,
        target_w,
        target_h,
        offset_x,
        offset_y,
        scale,
        scale,
        gdk_pixbuf::InterpType::Bilinear,
    );
    Some(dest)
}

#[cfg(all(test, windows))]
mod tests {
    use super::{cover_pixbuf, decode, read_image};
    use gtk::gdk_pixbuf;

    #[test]
    fn reads_wallpaper_from_windows_path_and_file_url() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("背景 图片.png");
        let bytes = b"local wallpaper bytes";
        std::fs::write(&path, bytes).unwrap();
        let url = url::Url::from_file_path(&path).unwrap();
        for source in [path.to_str().unwrap(), url.as_str()] {
            assert_eq!(read_image(source, None).unwrap(), bytes);
        }
    }

    #[test]
    fn keeps_4k_resolution_and_scales_crisp_cover() {
        let raw = gdk_pixbuf::Pixbuf::new(gdk_pixbuf::Colorspace::Rgb, false, 8, 3840, 2160)
            .expect("3840x2160 pixbuf");
        let encoded = raw
            .save_to_bufferv("png", &[("compression", "1")])
            .expect("png bytes");
        let decoded = decode(&encoded).expect("decoded 4k wallpaper");
        assert_eq!((decoded.width(), decoded.height()), (3840, 2160));

        let cover = cover_pixbuf(&decoded, 1280, 800).expect("cover pixbuf");
        assert_eq!((cover.width(), cover.height()), (1280, 800));
    }
}
