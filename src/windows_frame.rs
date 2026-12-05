use gtk::{gdk, prelude::*};
use windows_sys::Win32::{
    Foundation::HWND,
    Graphics::Dwm::{
        DWMWA_BORDER_COLOR, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND, DWMWINDOWATTRIBUTE,
        DwmSetWindowAttribute,
    },
    UI::WindowsAndMessaging::{HTCAPTION, SendMessageW, WM_NCLBUTTONDOWN},
};

unsafe extern "C" {
    fn gdk_win32_window_get_handle(window: *mut gdk::ffi::GdkWindow) -> HWND;
}

unsafe extern "system" {
    fn ReleaseCapture() -> i32;
}
pub fn configure_gtk() {
    // DWM cannot round per-pixel layered windows. GTK 3 uses them for
    // frameless Win32 windows unless this is set before initialization.
    if let Err(error) = gtk::glib::setenv("GDK_WIN32_LAYERED", "0", true) {
        eprintln!("Miter: {error}");
    }
}

pub fn install(window: &gtk::Window) {
    window.connect_realize(|window| {
        if let Some(handle) = hwnd(window) {
            set_attribute(handle, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND as u32);
        }
        update_border(window);
    });
    window.connect_is_active_notify(update_border);
}

pub fn update_border(window: &gtk::Window) {
    let color_name = if window.is_active() {
        "accent"
    } else {
        "window-frame"
    };
    if let Some(handle) = hwnd(window)
        && let Some(color) = window.style_context().lookup_color(color_name)
    {
        let channel = |value: f64| (value * 255.0).round() as u32;
        let colorref =
            channel(color.red()) | (channel(color.green()) << 8) | (channel(color.blue()) << 16);
        set_attribute(handle, DWMWA_BORDER_COLOR, colorref);
    }
}

/// Start a native Win32 titlebar drag (supports Aero Snap and smooth tracking).
pub fn begin_drag(window: &gtk::Window) -> bool {
    let Some(handle) = hwnd(window) else {
        return false;
    };
    // SAFETY: `handle` is a live top-level Win32 HWND on the UI thread.
    unsafe {
        ReleaseCapture();
        SendMessageW(handle, WM_NCLBUTTONDOWN, HTCAPTION as usize, 0);
    }
    true
}

fn hwnd(window: &gtk::Window) -> Option<HWND> {
    let surface = window.window()?;
    surface_hwnd(&surface)
}

pub fn surface_hwnd(surface: &gdk::Window) -> Option<HWND> {
    // SAFETY: callers pass a live GDK surface on its owning GTK thread.
    let handle = unsafe { gdk_win32_window_get_handle(surface.as_ptr()) };
    (!handle.is_null()).then_some(handle)
}

fn set_attribute(handle: HWND, attribute: DWMWINDOWATTRIBUTE, value: u32) {
    // SAFETY: Both supported attributes read a 32-bit value during this call.
    // Older versions of Windows leave the frame unchanged.
    unsafe {
        DwmSetWindowAttribute(
            handle,
            attribute as u32,
            std::ptr::from_ref(&value).cast(),
            size_of::<u32>() as u32,
        );
    }
}
