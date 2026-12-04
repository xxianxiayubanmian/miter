fn main() {
    pkg_config::Config::new()
        .atleast_version("0.70")
        .probe("vte-2.91")
        .expect(
            "install the GTK 3 VTE development package (vte3 on Arch, libvte-2.91-dev on Debian)",
        );
}
