use crate::{model::Appearance, transport::Spawn};
use anyhow::{Context, Result};
use gtk::glib::translate::{ToGlibPtr, from_glib_full, from_glib_none};
use gtk::{gdk, gio, glib, pango, prelude::*};
use std::{
    cell::Cell,
    ffi::{CStr, CString, OsStr, c_char, c_int, c_long, c_uint, c_void},
    os::unix::ffi::{OsStrExt, OsStringExt},
    path::PathBuf,
    ptr,
    rc::Rc,
};

// VTE is a GtkWidget with a floating reference. Keep the raw ABI confined to
// this module so all widgets and signals above it use GTK's normal ownership.
mod ffi {
    use super::*;
    pub const SPAWN_NO_PARENT_ENVV: glib::ffi::GSpawnFlags = 1 << 25;
    pub type Callback =
        unsafe extern "C" fn(*mut c_void, c_int, *mut glib::ffi::GError, *mut c_void);
    unsafe extern "C" {
        pub fn vte_terminal_new() -> *mut gtk::ffi::GtkWidget;
        pub fn vte_terminal_spawn_async(
            terminal: *mut c_void,
            flags: c_uint,
            cwd: *const c_char,
            argv: *mut *mut c_char,
            envv: *mut *mut c_char,
            spawn_flags: glib::ffi::GSpawnFlags,
            child_setup: glib::ffi::GSpawnChildSetupFunc,
            setup_data: *mut c_void,
            destroy: glib::ffi::GDestroyNotify,
            timeout: c_int,
            cancel: *mut gio::ffi::GCancellable,
            cb: Option<Callback>,
            data: *mut c_void,
        );
        pub fn vte_terminal_set_clear_background(t: *mut c_void, clear: glib::ffi::gboolean);
        pub fn vte_terminal_set_colors(
            t: *mut c_void,
            fg: *const gdk::ffi::GdkRGBA,
            bg: *const gdk::ffi::GdkRGBA,
            ansi: *const gdk::ffi::GdkRGBA,
            len: usize,
        );
        pub fn vte_terminal_set_color_cursor(t: *mut c_void, color: *const gdk::ffi::GdkRGBA);
        pub fn vte_terminal_set_font(t: *mut c_void, font: *const pango::ffi::PangoFontDescription);
        pub fn vte_terminal_set_scrollback_lines(t: *mut c_void, lines: c_long);
        pub fn vte_terminal_set_audible_bell(t: *mut c_void, enabled: c_int);
        pub fn vte_terminal_set_scroll_on_output(t: *mut c_void, enabled: c_int);
        pub fn vte_terminal_set_scroll_on_keystroke(t: *mut c_void, enabled: c_int);
        pub fn vte_terminal_set_bold_is_bright(t: *mut c_void, enabled: c_int);
        pub fn vte_terminal_set_cursor_blink_mode(t: *mut c_void, mode: c_int);
        pub fn vte_terminal_set_cursor_shape(t: *mut c_void, shape: c_int);
        pub fn vte_terminal_set_allow_hyperlink(t: *mut c_void, enabled: c_int);
        pub fn vte_terminal_get_current_directory_uri(t: *mut c_void) -> *const c_char;
        pub fn vte_terminal_get_row_count(t: *mut c_void) -> c_long;
        pub fn vte_terminal_get_column_count(t: *mut c_void) -> c_long;
        pub fn vte_terminal_get_char_width(t: *mut c_void) -> c_long;
        pub fn vte_terminal_get_char_height(t: *mut c_void) -> c_long;
        pub fn vte_terminal_get_text_range_format(
            t: *mut c_void,
            format: c_int,
            start_row: c_long,
            start_col: c_long,
            end_row: c_long,
            end_col: c_long,
            length: *mut usize,
        ) -> *mut c_char;
        pub fn vte_terminal_copy_clipboard_format(t: *mut c_void, format: c_int);
        pub fn vte_terminal_paste_clipboard(t: *mut c_void);
        pub fn vte_terminal_select_all(t: *mut c_void);
        pub fn vte_terminal_feed(t: *mut c_void, text: *const c_char, len: isize);
        pub fn vte_terminal_feed_child(t: *mut c_void, text: *const c_char, len: isize);
        pub fn vte_terminal_set_input_enabled(t: *mut c_void, enabled: c_int);
        pub fn vte_terminal_search_set_regex(t: *mut c_void, regex: *mut c_void, flags: u32);
        pub fn vte_terminal_search_set_wrap_around(t: *mut c_void, wrap: c_int);
        pub fn vte_terminal_search_find_next(t: *mut c_void) -> c_int;
        pub fn vte_terminal_search_find_previous(t: *mut c_void) -> c_int;
        pub fn vte_regex_new_for_search(
            text: *const c_char,
            len: isize,
            flags: u32,
            error: *mut *mut glib::ffi::GError,
        ) -> *mut c_void;
        pub fn vte_regex_unref(regex: *mut c_void) -> *mut c_void;
    }
}

pub struct Terminal {
    widget: gtk::Box,
    vte: gtk::Widget,
    rules: Rc<std::cell::RefCell<Vec<(String, gdk::RGBA)>>>,
    cancel: gio::Cancellable,
    pid: Rc<Cell<i32>>,
}

type SpawnCallback = Box<dyn FnOnce(Result<i32, String>)>;

unsafe extern "C" fn spawned(
    _: *mut c_void,
    pid: i32,
    error: *mut glib::ffi::GError,
    data: *mut c_void,
) {
    let cb = unsafe { Box::from_raw(data.cast::<SpawnCallback>()) };
    let outcome = if error.is_null() {
        Ok(pid)
    } else {
        let error: glib::Error = unsafe { from_glib_none(error) };
        Err(error.message().to_string())
    };
    if let Err(panic) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| cb(outcome))) {
        eprintln!("terminal spawn callback panicked: {panic:?}");
    }
}

fn as_rgba(color: &str) -> gdk::ffi::GdkRGBA {
    let rgba = gdk::RGBA::parse(color).expect("internal theme color");
    unsafe { *rgba.to_glib_none().0 }
}

impl Terminal {
    pub fn new(appearance: &Appearance, wallpaper_visible: bool) -> Self {
        let vte: gtk::Widget = unsafe { from_glib_none(ffi::vte_terminal_new()) };
        vte.set_hexpand(true);
        vte.set_vexpand(true);
        vte.style_context().add_class("terminal");
        let widget = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        widget.style_context().add_class("terminal-surface");
        // VTE scrolls its own buffer. Share its adjustment with the scrollbar,
        // rather than wrapping the terminal in a scrollable viewport.
        let adjustment = vte
            .dynamic_cast_ref::<gtk::Scrollable>()
            .and_then(gtk::prelude::ScrollableExt::vadjustment)
            .expect("VTE vertical adjustment");
        let scrollbar = gtk::Scrollbar::new(gtk::Orientation::Vertical, Some(&adjustment));
        scrollbar.set_focus_on_click(false);
        widget.pack_start(&vte, true, true, 0);
        widget.pack_start(&scrollbar, false, false, 0);

        // Paint into VTE after its native draw handler. A windowed drawing
        // area above VTE can intercept pointer events even with pass-through.
        let rules = Rc::new(std::cell::RefCell::new(Vec::new()));
        let draw_rules = Rc::clone(&rules);
        vte.connect_local("draw", true, move |values| {
            let rules = draw_rules.borrow();
            if !rules.is_empty() {
                let vte = values[0].get::<gtk::Widget>().expect("draw widget");
                let cr = values[1]
                    .get::<&gtk::cairo::Context>()
                    .expect("draw context");
                draw_highlights(cr, &vte, adjustment.value(), &rules);
            }
            Some(false.to_value())
        });
        let term = Self {
            widget,
            vte,
            rules,
            cancel: gio::Cancellable::new(),
            pid: Rc::new(Cell::new(0)),
        };
        let p = term.ptr();
        unsafe {
            ffi::vte_terminal_set_audible_bell(p, 0);
            ffi::vte_terminal_set_scroll_on_output(p, 0);
            ffi::vte_terminal_set_scroll_on_keystroke(p, 1);
            ffi::vte_terminal_set_bold_is_bright(p, 1);
            ffi::vte_terminal_set_allow_hyperlink(p, 1);
            ffi::vte_terminal_search_set_wrap_around(p, 1);
        }
        term.apply(appearance, wallpaper_visible);
        term
    }

    fn ptr(&self) -> *mut c_void {
        self.vte.as_ptr().cast()
    }
    pub fn widget(&self) -> &gtk::Box {
        &self.widget
    }
    pub fn focus(&self) {
        self.vte.grab_focus();
    }

    pub fn apply(&self, appearance: &Appearance, wallpaper_visible: bool) {
        let palette = if appearance.light {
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
        }
        .map(as_rgba);
        let pull = |light, dark| as_rgba(if appearance.light { light } else { dark });
        let fg = pull("#1d1d1f", "#f6f7f9");
        let bg = pull("#f5f5f7", "#0e1014");
        let cursor = pull("#0071e3", "#5aabff");
        let mut font = pango::FontDescription::new();
        font.set_family(appearance.font.trim());
        font.set_size(i32::from(appearance.font_size.clamp(8, 42)) * pango::SCALE);
        unsafe {
            let p = self.ptr();
            // The workspace paints the wallpaper and its contrast scrim under VTE.
            // Leave that surface intact; VTE still draws text and explicit ANSI cell colours.
            ffi::vte_terminal_set_clear_background(p, (!wallpaper_visible).into());
            ffi::vte_terminal_set_colors(p, &fg, &bg, palette.as_ptr(), palette.len());
            ffi::vte_terminal_set_color_cursor(p, &cursor);
            ffi::vte_terminal_set_font(p, font.to_glib_none().0);
            ffi::vte_terminal_set_scrollback_lines(
                p,
                appearance.scrollback.clamp(100, 200_000).into(),
            );
            ffi::vte_terminal_set_cursor_blink_mode(p, if appearance.cursor_blink { 1 } else { 2 });
            ffi::vte_terminal_set_cursor_shape(
                p,
                match appearance.cursor_shape.as_str() {
                    "bar" => 1,
                    "underline" => 2,
                    _ => 0,
                },
            );
        }
        let rules = appearance
            .highlight_rules
            .iter()
            .filter(|rule| !rule.keyword.trim().is_empty())
            .map(|rule| {
                (
                    rule.keyword.to_lowercase(),
                    gdk::RGBA::parse(if rule.color.is_empty() {
                        "#ffb340"
                    } else {
                        &rule.color
                    })
                    .unwrap_or_else(|_| {
                        gdk::RGBA::parse("#ffb340").expect("default highlight color")
                    }),
                )
            })
            .collect::<Vec<_>>();
        self.rules.replace(rules);
        self.vte.queue_draw();
    }

    pub fn spawn(&self, spawn: Spawn, cb: impl FnOnce(Result<(), String>) + 'static) -> Result<()> {
        let cwd = CString::new(spawn.cwd.as_os_str().as_bytes()).context("目录含 NUL 字节")?;
        let args = spawn
            .argv
            .iter()
            .map(|s| CString::new(s.as_bytes()))
            .collect::<Result<Vec<_>, _>>()?;
        let is_ssh = spawn
            .argv
            .first()
            .is_some_and(|arg| std::path::Path::new(arg).file_name() == Some(OsStr::new("ssh")));
        // Normally VTE inherits the environment and supplies its own TERM. For SSH,
        // no parent environment is merged back in: only pass filtered values.
        let env = is_ssh
            .then(std::env::vars_os)
            .into_iter()
            .flatten()
            .filter(|(key, _)| {
                !matches!(
                    key.to_str(),
                    Some(
                        "TERM"
                            | "SSH_ASKPASS"
                            | "SSH_ASKPASS_REQUIRE"
                            | "MISAKI_ASKPASS_PASSWORD_FILE"
                            | "MISAKI_ASKPASS_PASSPHRASE_FILE"
                            | "MISAKI_ASKPASS_TTY"
                            | "MISAKI_ASKPASS_STATE_DIR"
                    )
                )
            })
            .chain(spawn.env)
            .map(|(key, value)| {
                let mut binding = key.into_vec();
                binding.reserve(1 + value.len());
                binding.push(b'=');
                binding.extend_from_slice(value.as_bytes());
                CString::new(binding)
            })
            .collect::<Result<Vec<_>, _>>()?;
        let strings = |values: &[CString]| {
            values
                .iter()
                .map(|s| s.as_ptr().cast_mut())
                .chain(std::iter::once(ptr::null_mut()))
                .collect::<Vec<_>>()
        };
        let mut args_p = strings(&args);
        let mut env_p = strings(&env);
        let pid = self.pid.clone();
        let callback: SpawnCallback = Box::new(move |result| {
            if let Ok(n) = result {
                pid.set(n);
            }
            cb(result.map(|_| ()))
        });
        let spawn_flags =
            glib::ffi::G_SPAWN_SEARCH_PATH | if is_ssh { ffi::SPAWN_NO_PARENT_ENVV } else { 0 };
        // VTE copies the directory and argv/envv before returning. Callback
        // ownership is transferred to VTE and released even on cancellation.
        unsafe {
            ffi::vte_terminal_spawn_async(
                self.ptr(),
                0,
                cwd.as_ptr(),
                args_p.as_mut_ptr(),
                env_p.as_mut_ptr(),
                spawn_flags,
                None,
                ptr::null_mut(),
                None,
                10_000,
                self.cancel.to_glib_none().0,
                Some(spawned),
                Box::into_raw(Box::new(callback)).cast(),
            );
        }
        Ok(())
    }

    pub fn on_exit(&self, cb: impl Fn(i32) + 'static) {
        let pid = self.pid.clone();
        self.vte.connect_local("child-exited", false, move |args| {
            pid.set(0);
            cb(args[1].get::<i32>().unwrap_or_default());
            None
        });
    }

    pub fn directory_uri(&self) -> Option<String> {
        let uri = unsafe { ffi::vte_terminal_get_current_directory_uri(self.ptr()) };
        if uri.is_null() {
            return None;
        }
        let uri = unsafe { CStr::from_ptr(uri) }.to_str().ok()?;
        (!uri.is_empty()).then(|| uri.to_string())
    }

    /// Decode the terminal-reported OSC 7 working directory.
    /// OSC 7 usually names the host in the authority (`file://host/path`), so the
    /// authority is ignored and only the decoded absolute path is used.
    pub fn remote_directory(&self) -> Option<PathBuf> {
        osc7_path(&self.directory_uri()?)
    }

    pub fn local_cwd(&self) -> Option<PathBuf> {
        if let Some(path) = process_cwd(self.pid.get())
            && path.is_dir()
        {
            return Some(path);
        }
        let uri = self.directory_uri()?;
        url::Url::parse(&uri)
            .ok()?
            .to_file_path()
            .ok()
            .filter(|path| path.is_dir())
    }
    pub fn send(&self, text: &str) {
        unsafe {
            ffi::vte_terminal_feed_child(self.ptr(), text.as_ptr().cast(), text.len() as isize);
        }
    }
    pub fn notice(&self, text: &str) {
        let visible: String = text
            .chars()
            .filter(|&c| !c.is_control() || c == '\n' || c == '\r')
            .collect();
        unsafe {
            ffi::vte_terminal_feed(self.ptr(), visible.as_ptr().cast(), visible.len() as isize);
        }
    }
    pub fn set_input(&self, enabled: bool) {
        unsafe { ffi::vte_terminal_set_input_enabled(self.ptr(), enabled.into()) }
    }
    pub fn copy(&self) {
        unsafe { ffi::vte_terminal_copy_clipboard_format(self.ptr(), 1) }
    }
    pub fn paste(&self) {
        unsafe { ffi::vte_terminal_paste_clipboard(self.ptr()) }
    }
    pub fn select_all(&self) {
        unsafe { ffi::vte_terminal_select_all(self.ptr()) }
    }

    pub fn set_search(&self, text: &str) -> bool {
        if text.is_empty() {
            unsafe {
                ffi::vte_terminal_search_set_regex(self.ptr(), ptr::null_mut(), 0);
            }
            return true;
        }
        let text = escape_regex(text);
        let mut error = ptr::null_mut();
        // VTE defaults plus PCRE2_MULTILINE and PCRE2_CASELESS.
        let regex = unsafe {
            ffi::vte_regex_new_for_search(
                text.as_ptr(),
                text.as_bytes().len() as isize,
                0x40180408,
                &mut error,
            )
        };
        if regex.is_null() {
            if !error.is_null() {
                unsafe {
                    glib::ffi::g_error_free(error);
                }
            }
            return false;
        }
        unsafe {
            ffi::vte_terminal_search_set_regex(self.ptr(), regex, 0);
            ffi::vte_regex_unref(regex);
        }
        true
    }
    pub fn find(&self, backward: bool) -> bool {
        unsafe {
            if backward {
                ffi::vte_terminal_search_find_previous(self.ptr()) != 0
            } else {
                ffi::vte_terminal_search_find_next(self.ptr()) != 0
            }
        }
    }
}

#[cfg(target_os = "linux")]
fn process_cwd(pid: i32) -> Option<PathBuf> {
    if pid <= 0 {
        return None;
    }
    std::fs::read_link(format!("/proc/{pid}/cwd")).ok()
}

#[cfg(target_os = "macos")]
fn process_cwd(pid: i32) -> Option<PathBuf> {
    if pid <= 0 {
        return None;
    }
    let mut info = std::mem::MaybeUninit::<libc::proc_vnodepathinfo>::uninit();
    let size = std::mem::size_of::<libc::proc_vnodepathinfo>() as c_int;
    // The kernel fills the whole structure or returns a short result.
    let written = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDVNODEPATHINFO,
            0,
            info.as_mut_ptr().cast(),
            size,
        )
    };
    if written != size {
        return None;
    }
    let info = unsafe { info.assume_init() };
    let path = info.pvi_cdir.vip_path.as_flattened();
    let bytes = unsafe { std::slice::from_raw_parts(path.as_ptr().cast::<u8>(), path.len()) };
    let raw = CStr::from_bytes_until_nul(bytes).ok()?.to_bytes();
    let path = PathBuf::from(OsStr::from_bytes(raw));
    path.is_absolute().then_some(path)
}

fn draw_highlights(
    cr: &gtk::cairo::Context,
    vte: &gtk::Widget,
    top_row: f64,
    rules: &[(String, gdk::RGBA)],
) {
    let first_row = top_row.floor() as c_long;
    let p = vte.as_ptr().cast::<c_void>();
    let rows = unsafe { ffi::vte_terminal_get_row_count(p) };
    let columns = unsafe { ffi::vte_terminal_get_column_count(p) };
    let char_width = unsafe { ffi::vte_terminal_get_char_width(p) };
    let char_height = unsafe { ffi::vte_terminal_get_char_height(p) };
    if rows <= 0 || columns <= 0 || char_width <= 0 || char_height <= 0 {
        return;
    }
    let cw = char_width as f64;
    let ch = char_height as f64;
    let offset = top_row.fract() * ch;
    let rows = rows + c_long::from(offset > 0.0);
    // VTE's range uses buffer rows, not coordinates relative to the viewport.
    let text = unsafe {
        ffi::vte_terminal_get_text_range_format(
            p,
            1,
            first_row,
            0,
            first_row + rows - 1,
            columns - 1,
            ptr::null_mut(),
        )
    };
    if text.is_null() {
        return;
    }
    let text: glib::GString = unsafe { from_glib_full(text) };
    let padding = vte.style_context().padding(gtk::StateFlags::NORMAL);
    for (row, line) in text.lines().enumerate().take(rows as usize) {
        let lower = line.to_lowercase();
        for (keyword, color) in rules {
            let mut start = 0usize;
            while let Some(found) = lower[start..].find(keyword) {
                let byte_index = start + found;
                let column = lower[..byte_index].chars().count();
                let span = keyword.chars().count();
                let x = f64::from(padding.left) + column as f64 * cw;
                let y = f64::from(padding.top) + row as f64 * ch - offset;
                rounded_highlight(cr, x, y, span as f64 * cw, ch, color);
                start = byte_index + keyword.len().max(1);
                if start >= lower.len() {
                    break;
                }
            }
        }
    }
}

fn rounded_highlight(cr: &gtk::cairo::Context, x: f64, y: f64, w: f64, h: f64, color: &gdk::RGBA) {
    let radius = 3.0;
    cr.new_sub_path();
    cr.arc(
        x + w - radius,
        y + radius,
        radius,
        -std::f64::consts::FRAC_PI_2,
        0.0,
    );
    cr.arc(
        x + w - radius,
        y + h - radius,
        radius,
        0.0,
        std::f64::consts::FRAC_PI_2,
    );
    cr.arc(
        x + radius,
        y + h - radius,
        radius,
        std::f64::consts::FRAC_PI_2,
        std::f64::consts::PI,
    );
    cr.arc(
        x + radius,
        y + radius,
        radius,
        std::f64::consts::PI,
        1.5 * std::f64::consts::PI,
    );
    cr.close_path();
    cr.set_source_rgba(color.red(), color.green(), color.blue(), 0.24);
    let _ = cr.fill();
}

fn osc7_path(uri: &str) -> Option<PathBuf> {
    if uri.contains(['?', '#']) {
        return None;
    }
    // OSC 7 names the remote host in the authority; use just the path on
    // the already-bound SFTP connection, never the hostname as a destination.
    let (path, _) = glib::filename_from_uri(uri).ok()?;
    path.is_absolute().then_some(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn osc7_follows_remote_absolute_paths_without_using_the_host() {
        assert_eq!(
            osc7_path("file://server/srv/my%20files"),
            Some(PathBuf::from("/srv/my files"))
        );
        assert_eq!(
            osc7_path("file:///srv/%23notes"),
            Some(PathBuf::from("/srv/#notes"))
        );
        for invalid in [
            "https://server/srv",
            "file://server/srv?x",
            "file://server/%00",
            "file:relative",
        ] {
            assert!(osc7_path(invalid).is_none(), "{invalid}");
        }
    }
}

fn escape_regex(text: &str) -> CString {
    let mut escaped = String::with_capacity(text.len());
    for ch in text.chars() {
        if r"\\.^$|()[]{}*+?".contains(ch) {
            escaped.push('\\');
        }
        escaped.push(ch);
    }
    CString::new(escaped).expect("terminal search text cannot contain NUL")
}
impl Drop for Terminal {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}
