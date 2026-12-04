fn main() {
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        return;
    }
    pkg_config::Config::new()
        .atleast_version("0.72")
        .probe("vte-2.91")
        .expect(
            "install GTK 3 VTE >= 0.72 (Homebrew vte3, Arch vte3, Debian/Ubuntu libvte-2.91-dev)",
        );
}
