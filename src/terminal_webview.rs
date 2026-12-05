//! Windows-only host for the bundled terminal page. The WebView has no access
//! to the workspace profile, network endpoints or the SSH implementation.
use crate::{
    model::{Appearance, HighlightRule},
    wallpaper::TerminalWallpaperGeometry,
    windows_frame::surface_hwnd,
};
use anyhow::{Context, Result, anyhow, ensure};
use gtk::{glib, prelude::*};
use serde::{Deserialize, Serialize};
use std::{
    borrow::Cow,
    cell::Cell,
    num::NonZeroIsize,
    path::PathBuf,
    sync::{Arc, Mutex},
};
use windows_core::HSTRING;
use windows_sys::Win32::{
    Foundation::{HWND, RECT},
    UI::WindowsAndMessaging::GetClientRect,
};
use wry::{
    NewWindowResponse, PermissionResponse, Rect, WebContext, WebView, WebViewBuilder,
    WebViewBuilderExtWindows, WebViewExtWindows,
    dpi::{PhysicalPosition, PhysicalSize},
    http::{Method, Request, Response, StatusCode, Uri},
    raw_window_handle::{HasWindowHandle, RawWindowHandle, Win32WindowHandle, WindowHandle},
};

const PAGE_URL: &str = "miter-terminal://localhost/index.html";
const IPC_URL: &str = "https://miter-terminal.localhost/index.html";
const CSP: &str = "default-src 'none'; script-src 'self'; style-src 'self' 'unsafe-inline'; \
                   font-src 'self'; img-src 'self' data:; base-uri 'none'; \
                   frame-ancestors 'none'; form-action 'none'";
const MAX_IPC_BYTES: usize = 4 * 1024 * 1024;

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum FromPage {
    Failed { message: String },
    Ready { rows: u16, cols: u16 },
    Resize { rows: u16, cols: u16 },
    Data { text: String },
    Binary { data: String },
    Directory { uri: String },
    Clipboard { text: String },
    Shortcut { action: Shortcut },
    Drained,
}

#[derive(Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Shortcut {
    Find,
    NewConnection,
    LocalTerminal,
    CloseSession,
    FileDock,
    NextTab,
    PreviousTab,
    Paste,
}

impl Shortcut {
    pub fn name(&self) -> &'static str {
        match self {
            Self::Find => "find",
            Self::NewConnection => "new-connection",
            Self::LocalTerminal => "local-terminal",
            Self::CloseSession => "close-session",
            Self::FileDock => "file-dock",
            Self::NextTab => "next-tab",
            Self::PreviousTab => "previous-tab",
            Self::Paste => "paste",
        }
    }
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum ToPage<'a> {
    Settings(&'a Options),
    Output {
        data: &'a str,
    },
    Paste {
        text: &'a str,
    },
    Copy,
    Focus,
    Search {
        text: &'a str,
        backward: Option<bool>,
    },
    Wallpaper {
        wallpaper: Option<TerminalWallpaperGeometry>,
    },
}

#[derive(Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Options {
    font: String,
    font_size: u16,
    scrollback: u32,
    cursor_blink: bool,
    cursor_style: &'static str,
    pub enabled: bool,
    light: bool,
    canvas: [u8; 3],
    theme: Theme,
    highlights: Vec<HighlightRule>,
}

impl Options {
    pub fn new(appearance: &Appearance, enabled: bool) -> Self {
        let light = appearance.light;
        Self {
            font: appearance.font.trim().to_owned(),
            font_size: appearance.font_size.clamp(8, 42),
            scrollback: appearance.scrollback.clamp(100, 200_000),
            cursor_blink: appearance.cursor_blink,
            cursor_style: match appearance.cursor_shape.as_str() {
                "bar" => "bar",
                "underline" => "underline",
                _ => "block",
            },
            enabled,
            light,
            canvas: crate::ui::workspace_background(light),
            theme: Theme::new(light),
            highlights: appearance.highlight_rules.clone(),
        }
    }
}

#[derive(Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
struct Theme {
    foreground: &'static str,
    background: &'static str,
    cursor: &'static str,
    cursor_accent: &'static str,
    selection_background: &'static str,
    black: &'static str,
    red: &'static str,
    green: &'static str,
    yellow: &'static str,
    blue: &'static str,
    magenta: &'static str,
    cyan: &'static str,
    white: &'static str,
    bright_black: &'static str,
    bright_red: &'static str,
    bright_green: &'static str,
    bright_yellow: &'static str,
    bright_blue: &'static str,
    bright_magenta: &'static str,
    bright_cyan: &'static str,
    bright_white: &'static str,
}

impl Theme {
    fn new(light: bool) -> Self {
        let palette = if light {
            [
                "#3a3a3c", "#d70015", "#248a3d", "#b25000", "#0071e3", "#8944ab", "#0b7285",
                "#636366", "#8e8e93", "#ff3b30", "#34c759", "#ff9f0a", "#409cff", "#bf5af2",
                "#64d2ff", "#1d1d1f",
            ]
        } else {
            [
                "#3a3a3c", "#ff6961", "#32d74b", "#ffd60a", "#0a84ff", "#bf5af2", "#64d2ff",
                "#d1d1d6", "#8e8e93", "#ff453a", "#30d158", "#ff9f0a", "#64d2ff", "#da8fff",
                "#70d7ff", "#f5f5f7",
            ]
        };
        let [
            black,
            red,
            green,
            yellow,
            blue,
            magenta,
            cyan,
            white,
            bright_black,
            bright_red,
            bright_green,
            bright_yellow,
            bright_blue,
            bright_magenta,
            bright_cyan,
            bright_white,
        ] = palette;
        Self {
            foreground: if light { "#1d1d1f" } else { "#f6f7f9" },
            background: "#00000000",
            cursor: if light { "#0071e3" } else { "#5aabff" },
            cursor_accent: if light { "#f5f5f7" } else { "#0e1014" },
            selection_background: "#4a8fff50",
            black,
            red,
            green,
            yellow,
            blue,
            magenta,
            cyan,
            white,
            bright_black,
            bright_red,
            bright_green,
            bright_yellow,
            bright_blue,
            bright_magenta,
            bright_cyan,
            bright_white,
        }
    }
}

// Wry only borrows the HWND during construction. Keep its GDK owner alive
// until the child WebView is closed, before the parent widget is unrealized.
struct Parent {
    _surface: gtk::gdk::Window,
    hwnd: NonZeroIsize,
}

impl HasWindowHandle for Parent {
    fn window_handle(
        &self,
    ) -> std::result::Result<WindowHandle<'_>, wry::raw_window_handle::HandleError> {
        let raw = RawWindowHandle::Win32(Win32WindowHandle::new(self.hwnd));
        // SAFETY: _surface owns the realized native GDK window.
        Ok(unsafe { WindowHandle::borrow_raw(raw) })
    }
}

type Image = (u64, Arc<[u8]>);

pub struct View {
    webview: WebView,
    parent: Parent,
    image: Arc<Mutex<Option<Image>>>,
    size: Cell<(i32, i32)>,
    visible: Cell<bool>,
}

impl View {
    pub fn new(
        area: &gtk::DrawingArea,
        data_dir: PathBuf,
        options: &Options,
        on_message: impl Fn(FromPage) + 'static,
    ) -> Result<Self> {
        let surface = area.window().context("终端窗口未就绪")?;
        ensure!(surface.ensure_native(), "无法为终端创建原生窗口");
        let hwnd = surface_hwnd(&surface)
            .and_then(|hwnd| NonZeroIsize::new(hwnd as isize))
            .context("无法获取终端窗口句柄")?;
        let parent = Parent {
            _surface: surface,
            hwnd,
        };
        let size = client_size(hwnd).unwrap_or((800, 480));
        let initial = format!(
            "window.miterTerminalOptions = {};",
            serde_json::to_string(options)?
        );
        let image = Arc::new(Mutex::new(None));
        let assets = image.clone();
        let on_message = std::rc::Rc::new(on_message);
        let mut context = WebContext::new(Some(data_dir));
        let [r, g, b] = options.canvas;
        let webview = WebViewBuilder::new_with_web_context(&mut context)
            .with_incognito(true)
            .with_focused(false)
            .with_visible(false)
            .with_bounds(bounds(size))
            .with_background_color((r, g, b, 255))
            .with_autoplay(false)
            .with_devtools(false)
            .with_clipboard(false)
            .with_default_context_menus(false)
            .with_drag_drop_handler(|_| true)
            .with_browser_accelerator_keys(false)
            .with_hotkeys_zoom(false)
            .with_back_forward_navigation_gestures(false)
            .with_additional_browser_args("--disable-features=msWebOOUI,msPdfOOUI")
            .with_https_scheme(true)
            .with_custom_protocol("miter-terminal".into(), move |_, request| {
                resource(request, &assets)
            })
            .with_navigation_handler(|url| url == IPC_URL || url == PAGE_URL)
            .with_new_window_req_handler(|_, _| NewWindowResponse::Deny)
            .with_permission_handler(|_| PermissionResponse::Deny)
            .with_download_started_handler(|_, _| false)
            .with_initialization_script(initial)
            .with_ipc_handler(move |request| {
                if request.uri() != IPC_URL || request.body().len() > MAX_IPC_BYTES {
                    return;
                }
                if let Ok(message) = serde_json::from_str(request.body()) {
                    let on_message = on_message.clone();
                    // No GTK dialog or widget changes from inside a COM callback.
                    glib::idle_add_local_once(move || on_message(message));
                }
            })
            .with_url(PAGE_URL)
            .build_as_child(&parent)
            .map_err(|error| {
                anyhow!(
                    "无法启动终端 WebView2：{error}。请确认已安装 Microsoft Edge WebView2 Runtime。"
                )
            })?;
        Ok(Self {
            webview,
            parent,
            image,
            size: Cell::new(size),
            visible: Cell::new(false),
        })
    }

    pub fn update_geometry(&self, mapped: bool) -> Result<()> {
        let size = if mapped {
            client_size(self.parent.hwnd).unwrap_or(self.size.get())
        } else {
            self.size.get()
        };
        if size != self.size.get() {
            self.webview.set_bounds(bounds(size))?;
            self.size.set(size);
        }
        if mapped != self.visible.get() {
            self.webview.set_visible(mapped)?;
            self.visible.set(mapped);
        }
        Ok(())
    }

    pub fn post(&self, message: ToPage<'_>) -> Result<()> {
        let json = HSTRING::from(serde_json::to_string(&message)?);
        // SAFETY: The controller and document belong to this view; WebView2
        // copies the serialized JSON, never interpreting terminal data as JS.
        unsafe { self.webview.webview().PostWebMessageAsJson(&json) }?;
        Ok(())
    }

    pub fn focus(&self) {
        let _ = self.webview.focus();
        let _ = self.post(ToPage::Focus);
    }

    pub fn focus_parent(&self) {
        let _ = self.webview.focus_parent();
    }

    pub fn update_wallpaper(
        &self,
        geometry: Option<TerminalWallpaperGeometry>,
        png: impl FnOnce(u64) -> Option<Arc<[u8]>>,
    ) -> Result<()> {
        let geometry = {
            let mut image = self.image.lock().unwrap();
            if image.as_ref().map(|(rev, _)| *rev) != geometry.map(|geo| geo.revision) {
                *image =
                    geometry.and_then(|geo| png(geo.revision).map(|bytes| (geo.revision, bytes)));
            }
            geometry.filter(|_| image.is_some())
        };
        self.post(ToPage::Wallpaper {
            wallpaper: geometry,
        })
    }
}

fn client_size(hwnd: NonZeroIsize) -> Option<(i32, i32)> {
    let mut rect = RECT {
        left: 0,
        top: 0,
        right: 0,
        bottom: 0,
    };
    // SAFETY: The GTK drawing area still owns the HWND on this thread.
    let valid = unsafe { GetClientRect(hwnd.get() as HWND, &mut rect) } != 0;
    (valid && rect.right > 8 && rect.bottom > 8).then_some((rect.right, rect.bottom))
}

fn bounds((width, height): (i32, i32)) -> Rect {
    Rect {
        position: PhysicalPosition::new(0, 0).into(),
        size: PhysicalSize::new(width as u32, height as u32).into(),
    }
}

fn resource(
    request: Request<Vec<u8>>,
    image: &Mutex<Option<Image>>,
) -> Response<Cow<'static, [u8]>> {
    let uri = request.uri();
    let content = if request.method() == Method::GET && local_resource(uri) {
        if uri.path() == "/wallpaper.png" {
            let rev = uri
                .query()
                .and_then(|s| s.strip_prefix("rev="))
                .and_then(|s| s.parse::<u64>().ok());
            let image = image.lock().unwrap();
            image
                .as_ref()
                .filter(|(version, _)| Some(*version) == rev)
                .map(|(_, bytes)| ("image/png", Cow::Owned(bytes.to_vec())))
        } else if uri.query().is_none() {
            asset(uri.path()).map(|(kind, data)| (kind, Cow::Borrowed(data)))
        } else {
            None
        }
    } else {
        None
    };
    let (status, kind, body) = match content {
        Some((kind, body)) => (StatusCode::OK, kind, body),
        None => (
            StatusCode::NOT_FOUND,
            "text/plain",
            Cow::Borrowed(&b"Not found"[..]),
        ),
    };
    Response::builder()
        .status(status)
        .header("Content-Type", kind)
        .header("Content-Security-Policy", CSP)
        .header("X-Content-Type-Options", "nosniff")
        .header("Cache-Control", "no-store")
        .body(body)
        .expect("static terminal response headers")
}

fn local_resource(uri: &Uri) -> bool {
    matches!(
        (uri.scheme_str(), uri.authority().map(|a| a.as_str())),
        (Some("miter-terminal"), Some("localhost"))
            | (Some("https"), Some("miter-terminal.localhost"))
    )
}

fn asset(path: &str) -> Option<(&'static str, &'static [u8])> {
    Some(match path {
        "/index.html" => (
            "text/html; charset=utf-8",
            include_bytes!("terminal_web/index.html"),
        ),
        "/terminal.css" => (
            "text/css; charset=utf-8",
            include_bytes!("terminal_web/terminal.css"),
        ),
        "/terminal.js" => (
            "text/javascript; charset=utf-8",
            include_bytes!("terminal_web/terminal.js"),
        ),
        "/vendor/xterm.js" => (
            "text/javascript; charset=utf-8",
            include_bytes!("terminal_web/vendor/xterm.js"),
        ),
        "/vendor/xterm.css" => (
            "text/css; charset=utf-8",
            include_bytes!("terminal_web/vendor/xterm.css"),
        ),
        "/vendor/addon-fit.js" => (
            "text/javascript; charset=utf-8",
            include_bytes!("terminal_web/vendor/addon-fit.js"),
        ),
        "/vendor/addon-search.js" => (
            "text/javascript; charset=utf-8",
            include_bytes!("terminal_web/vendor/addon-search.js"),
        ),
        "/vendor/addon-unicode11.js" => (
            "text/javascript; charset=utf-8",
            include_bytes!("terminal_web/vendor/addon-unicode11.js"),
        ),
        "/vendor/cascadia-regular.woff2" => (
            "font/woff2",
            include_bytes!("terminal_web/vendor/cascadia-regular.woff2"),
        ),
        "/vendor/cascadia-bold.woff2" => (
            "font/woff2",
            include_bytes!("terminal_web/vendor/cascadia-bold.woff2"),
        ),
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terminal_resources_do_not_expose_foreign_hosts_or_old_wallpaper() {
        let image = Mutex::new(Some((4, Arc::<[u8]>::from(&b"wallpaper"[..]))));
        for (url, status) in [
            (PAGE_URL, StatusCode::OK),
            (
                "miter-terminal://localhost/wallpaper.png?rev=4",
                StatusCode::OK,
            ),
            (
                "miter-terminal://localhost/wallpaper.png?rev=3",
                StatusCode::NOT_FOUND,
            ),
            (
                "miter-terminal://elsewhere/index.html",
                StatusCode::NOT_FOUND,
            ),
            (
                "miter-terminal://localhost/../../workspace.json",
                StatusCode::NOT_FOUND,
            ),
        ] {
            let request = Request::get(url).body(Vec::new()).unwrap();
            assert_eq!(resource(request, &image).status(), status, "{url}");
        }
    }
}
