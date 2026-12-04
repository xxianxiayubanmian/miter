#!/bin/sh
set -eu

root=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
cargo build --release --locked --manifest-path "$root/Cargo.toml" --target-dir "$root/target"

data="${XDG_DATA_HOME:-$HOME/.local/share}"
binary="$HOME/.local/opt/miter/miter"
launcher="$HOME/.local/bin/miter"
desktop="$data/applications/miter.desktop"
icon="$data/icons/hicolor/scalable/apps/miter.svg"
icon_source="$root/assets/miter.svg"

if [ ! -f "$icon_source" ]; then
  printf 'Missing icon: %s\n' "$icon_source" >&2
  exit 1
fi

mkdir -p "$(dirname -- "$binary")" "$(dirname -- "$launcher")" "$(dirname -- "$desktop")" "$(dirname -- "$icon")"

temporary_binary=
temporary_icon=
temporary_desktop=
cleanup() {
  [ -z "$temporary_binary" ] || rm -f -- "$temporary_binary"
  [ -z "$temporary_icon" ] || rm -f -- "$temporary_icon"
  [ -z "$temporary_desktop" ] || rm -f -- "$temporary_desktop"
}
trap cleanup EXIT HUP INT TERM

# Stage and rename so a running old binary keeps its inode.
temporary_binary=$(mktemp "$binary.XXXXXXXX")
install -m 755 "$root/target/release/miter" "$temporary_binary"
mv -f "$temporary_binary" "$binary"

temporary_icon=$(mktemp "$icon.XXXXXXXX")
install -m 644 "$icon_source" "$temporary_icon"
mv -f "$temporary_icon" "$icon"
rm -f "$data/icons/hicolor/64x64/apps/miter.png"
if command -v gtk-update-icon-cache >/dev/null 2>&1; then
  gtk-update-icon-cache -f -t "$data/icons/hicolor" >/dev/null 2>&1 || true
fi

# Exec quoting has two layers: desktop value escaping and argument quoting.
# Escape replacement metacharacters for sed after preparing the Exec value.
exec_path=$(printf '%s' "$binary" | sed 's/%/%%/g; s/\\/\\\\\\\\/g; s/["$`]/\\\\&/g; s/[\\&|]/\\&/g')
temporary_desktop=$(mktemp "$desktop.XXXXXXXX.desktop")
sed "s|@MITER_BINARY@|$exec_path|g" "$root/miter.desktop.in" > "$temporary_desktop"
chmod 644 "$temporary_desktop"
if command -v desktop-file-validate >/dev/null 2>&1; then
  desktop-file-validate "$temporary_desktop"
fi
mv -f "$temporary_desktop" "$desktop"

# The binary owns the link shape and refuses to replace a foreign launcher.
"$binary" --install-path-command

# Retire only the previous native launcher; the legacy Electron "misaki"
# entry and its installation are left untouched.
rm -f "$data/applications/misaki-native.desktop" "$HOME/.local/bin/misaki-native"

printf 'Installed Miter: %s\n' "$binary"
printf 'Command: %s\n' "$launcher"
printf 'Desktop application: %s\n' "$desktop"
printf 'Icon: %s\n' "$icon"
printf 'Shell profiles were not modified. The existing Misaki installation and launcher remain unchanged.\n'
