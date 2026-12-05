use anyhow::{Context, Result};
use gtk::{glib, pango, prelude::*};
use std::{
    cell::OnceCell,
    ffi::c_char,
    fs,
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
};

const INTER: &[u8] = include_bytes!("../assets/fonts/Inter-Variable.ttf");

static FC_READY: AtomicBool = AtomicBool::new(false);

thread_local! {
    static INTER_FILES: OnceCell<Option<tempfile::TempDir>> = const { OnceCell::new() };
}

// This Pango 1.56 API isn't in gtk-rs 0.18. The Windows bundle ships Pango
// from UCRT64, where it registers the file only in this process's font map.
unsafe extern "C" {
    fn pango_font_map_add_font_file(
        font_map: *mut pango::ffi::PangoFontMap,
        filename: *const c_char,
        error: *mut *mut glib::ffi::GError,
    ) -> glib::ffi::gboolean;
}

/// Prefer Pango's FreeType/Fontconfig backend on Windows so Inter Variable and
/// Microsoft YaHei UI render with clean grayscale antialiasing instead of GDI's
/// harsh CJK hinting, matching modern Chromium/DirectWrite apps like Termark.
pub fn configure_gtk() {
    match prepare_fontconfig() {
        Ok(conf_path) => {
            if let Err(error) = glib::setenv("PANGOCAIRO_BACKEND", "fc", true) {
                eprintln!("Miter: 无法启用 FreeType 字体渲染：{error}");
                return;
            }
            if let Err(error) = glib::setenv("FONTCONFIG_FILE", &conf_path, true) {
                eprintln!("Miter: 无法设置 Fontconfig 配置：{error}");
                return;
            }
            FC_READY.store(true, Ordering::Relaxed);
        }
        Err(error) => {
            eprintln!("Miter: 无法初始化 Fontconfig 字体配置，回退至 Win32 后端：{error:#}");
        }
    }
}

pub fn install() {
    let Some(settings) = gtk::Settings::default() else {
        return;
    };
    let font = if FC_READY.load(Ordering::Relaxed) {
        "Inter Variable, Microsoft YaHei UI, Microsoft YaHei, Segoe UI 10"
    } else {
        let installed = INTER_FILES.with(|files| {
            files
                .get_or_init(|| match add_inter() {
                    Ok(directory) => Some(directory),
                    Err(error) => {
                        eprintln!("Miter: 无法加载 Inter 界面字体：{error:#}");
                        None
                    }
                })
                .is_some()
        });
        if installed {
            "Inter Variable Text, Microsoft YaHei UI, Segoe UI 10"
        } else {
            "Segoe UI, Microsoft YaHei UI 10"
        }
    };
    settings.set_gtk_font_name(Some(font));
    settings.set_gtk_xft_antialias(1);
    settings.set_gtk_xft_hinting(1);
    settings.set_gtk_xft_hintstyle(Some("hintslight"));
    settings.set_gtk_xft_rgba(Some("none"));
}

fn prepare_fontconfig() -> Result<PathBuf> {
    let root = font_cache_root();
    let fonts_dir = root.join("fonts");
    let cache_dir = root.join("fontconfig-cache");
    fs::create_dir_all(&fonts_dir).context("无法创建字体缓存目录")?;
    fs::create_dir_all(&cache_dir).context("无法创建 Fontconfig 缓存目录")?;

    let inter_path = fonts_dir.join("Inter-Variable.ttf");
    let needs_font = fs::metadata(&inter_path)
        .map(|meta| meta.len() != INTER.len() as u64)
        .unwrap_or(true);
    if needs_font {
        fs::write(&inter_path, INTER).context("无法写入内置 Inter 字体")?;
    }

    let conf_path = fonts_dir.join("fonts.conf");
    let xml = fonts_conf_xml(&fonts_dir, &cache_dir);
    let needs_conf = fs::read_to_string(&conf_path)
        .map(|existing| existing != xml)
        .unwrap_or(true);
    if needs_conf {
        fs::write(&conf_path, xml.as_bytes()).context("无法写入 fonts.conf")?;
    }
    Ok(conf_path)
}

fn font_cache_root() -> PathBuf {
    if let Some(local) = std::env::var_os("LOCALAPPDATA")
        && !local.is_empty()
    {
        return PathBuf::from(local).join("Miter");
    }
    std::env::temp_dir().join("miter-fonts")
}

fn fonts_conf_xml(fonts_dir: &Path, cache_dir: &Path) -> String {
    let fonts = xml_escape(&fonts_dir.to_string_lossy());
    let cache = xml_escape(&cache_dir.to_string_lossy());
    format!(
        r#"<?xml version="1.0"?>
<fontconfig>
  <dir>{fonts}</dir>
  <dir>WINDOWSFONTDIR</dir>
  <dir>WINDOWSUSERFONTDIR</dir>
  <cachedir>{cache}</cachedir>
  <match target="font">
    <edit name="antialias" mode="assign"><bool>true</bool></edit>
    <edit name="hinting" mode="assign"><bool>true</bool></edit>
    <edit name="hintstyle" mode="assign"><const>hintslight</const></edit>
    <edit name="rgba" mode="assign"><const>none</const></edit>
    <edit name="autohint" mode="assign"><bool>false</bool></edit>
    <edit name="embeddedbitmap" mode="assign"><bool>false</bool></edit>
  </match>
  <alias>
    <family>sans-serif</family>
    <prefer>
      <family>Inter Variable</family>
      <family>Microsoft YaHei UI</family>
      <family>Microsoft YaHei</family>
      <family>Segoe UI</family>
    </prefer>
  </alias>
  <alias>
    <family>system-ui</family>
    <prefer>
      <family>Inter Variable</family>
      <family>Microsoft YaHei UI</family>
      <family>Microsoft YaHei</family>
      <family>Segoe UI</family>
    </prefer>
  </alias>
  <alias>
    <family>monospace</family>
    <prefer>
      <family>Cascadia Mono</family>
      <family>Cascadia Code</family>
      <family>Consolas</family>
      <family>Microsoft YaHei UI</family>
    </prefer>
  </alias>
</fontconfig>
"#
    )
}

fn xml_escape(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(ch),
        }
    }
    out
}

fn add_inter() -> Result<tempfile::TempDir> {
    use glib::translate::{ToGlibPtr, from_glib_full};

    let context = gtk::Label::new(None).pango_context();
    let map = context.font_map().context("无法获取 GTK 字体映射")?;
    let directory = tempfile::Builder::new().prefix("miter-fonts-").tempdir()?;
    let path = directory.path().join("InterVariable.ttf");
    fs::write(&path, INTER)?;
    let filename = std::ffi::CString::new(path.to_str().context("字体路径不是 UTF-8")?)?;
    let mut error = std::ptr::null_mut();
    // SAFETY: GTK owns the live font map; the filename is a terminated UTF-8
    // string, and on failure Pango transfers ownership of the GError.
    let added = unsafe {
        pango_font_map_add_font_file(map.to_glib_none().0, filename.as_ptr(), &mut error)
    };
    if !error.is_null() {
        return Err(unsafe { from_glib_full::<_, glib::Error>(error) }.into());
    }
    anyhow::ensure!(added != 0, "Pango 未注册 Inter 字体");
    Ok(directory)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generates_escaped_fontconfig_xml() {
        let xml = fonts_conf_xml(
            Path::new(r"C:\Users\A&B\AppData\Local\Miter\fonts"),
            Path::new(r"C:\Users\A&B\AppData\Local\Miter\fontconfig-cache"),
        );
        assert!(xml.contains(r"<dir>C:\Users\A&amp;B\AppData\Local\Miter\fonts</dir>"));
        assert!(xml.contains("<dir>WINDOWSFONTDIR</dir>"));
        assert!(xml.contains("<family>Inter Variable</family>"));
        assert!(xml.contains("<family>Microsoft YaHei UI</family>"));
        assert!(xml.contains("<const>hintslight</const>"));
    }
}
