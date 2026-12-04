use crate::{model::Appearance, ui};
use anyhow::{Context, Result, bail, ensure};
use gtk::{gdk_pixbuf, glib, prelude::*};
use std::{
    cell::{Cell, RefCell},
    io::{Read, Write},
    path::Path,
    process::{Command, Stdio},
    rc::Rc,
};

const LIMIT: u64 = 20 * 1024 * 1024;

pub struct Wallpaper {
    surface: gtk::Overlay,
    state: Rc<State>,
}

#[derive(Default)]
struct State {
    generation: Cell<u64>,
    source: RefCell<String>,
    image: RefCell<Option<gdk_pixbuf::Pixbuf>>,
    opacity: Cell<f64>,
    radius: Cell<i32>,
}

impl Wallpaper {
    pub fn new(content: &impl IsA<gtk::Widget>) -> Self {
        let surface = gtk::Overlay::new();
        // GTK measures the main child, not overlays. Keep workspace sizing on content,
        // with the image painted behind it in the overlay container's draw handler.
        surface.add(content);
        let state = Rc::new(State::default());
        let shared = state.clone();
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
                ui::background_cover(cr, image, width, height, shared.opacity.get());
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

    pub fn is_visible(&self) -> bool {
        self.state.opacity.get() > 0.0 && self.state.image.borrow().is_some()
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
                        state.image.replace(Some(soften(&image).unwrap_or(image)));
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
    read_local(Path::new(source))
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
        if w.max(h) > 2560 {
            let scale = 2560.0 / f64::from(w.max(h));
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

// Keep a downsampled backdrop so it reads as frosted glass behind text.
// Cairo scales it to fill the window at paint time.
fn soften(image: &gdk_pixbuf::Pixbuf) -> Result<gdk_pixbuf::Pixbuf> {
    let width = (image.width() / 3).max(1);
    let height = (image.height() / 3).max(1);
    image
        .scale_simple(width, height, gdk_pixbuf::InterpType::Bilinear)
        .context("无法柔化背景图片")
}
