#!/usr/bin/env bash
# Assemble a relocatable Windows x64 ZIP from the UCRT64 release build.
set -euo pipefail
export LC_ALL=C

fatal() { printf '%s\n' "$*" >&2; exit 1; }
[[ $# == 3 && ${MSYSTEM:-} == UCRT64 ]] || fatal 'Usage (in MSYS2 UCRT64): package.sh BINARY OUTPUT_DIR VERSION'
[[ $3 =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || fatal 'Invalid package version'
root=$(cd -- "$(dirname -- "$0")/../.." && pwd)
prefix=${MINGW_PREFIX:?Missing MSYS2 UCRT64 prefix}
binary=$(realpath -- "$1")
mkdir -p -- "$2"
output=$(cd -- "$2" && pwd)
artifact="$output/Miter-$3-windows-x64.zip"
version=$3
loader=${MITER_WEBVIEW2_LOADER:?Missing WebView2Loader.dll from the locked Rust build}
[[ -f $loader ]] || fatal 'WebView2 loader not found'
stage=$(mktemp -d)
trap 'rm -rf -- "$stage"' EXIT
bundle="$stage/Miter"
mkdir -p "$bundle/bin" "$bundle/share" "$bundle/licenses"
objdump -f "$binary" | awk '/file format pei-x86-64/{ok=1} END{exit !ok}' || fatal 'Expected a native x64 Windows executable'
install -m755 "$binary" "$bundle/bin/miter.exe"
install -m755 "$loader" "$bundle/bin/webview2loader.dll"
gcc -municode -mwindows -O2 -Wall -Wextra "$root/packaging/windows/launcher.c" -o "$bundle/Miter.exe"

# The Windows GdkPixbuf build resolves relative module paths against the
# package root (one level above our bin directory). No machine paths in cache.
shopt -s nullglob
modules=("$prefix"/lib/gdk-pixbuf-2.0/*/loaders/*.dll)
for module in "${modules[@]}"; do
    install -Dm755 "$module" "$bundle/${module#"$prefix"/}"
done
for loader_dir in "$bundle"/lib/gdk-pixbuf-2.0/*/loaders; do
    loader_lib=${loader_dir%/loaders}
    "$prefix/bin/gdk-pixbuf-query-loaders.exe" "$loader_dir"/*.dll | awk -v rel="${loader_dir#"$bundle"/}" '
        /^".*\.dll"\r?$/ {
            path=$0
            gsub(/\\+/, "/", path)
            sub(/^.*\//, "", path)
            print "\"" rel "/" path
            count++
            next
        }
        /^#/ { next }
        { print }
        END { if (!count) exit 1 }
    ' > "$loader_lib/loaders.cache"
done
for theme in Adwaita hicolor; do
    source="$prefix/share/icons/$theme"
    if [[ -d $source ]]; then
        mkdir -p "$bundle/share/icons"
        cp -RL "$source" "$bundle/share/icons/$theme"
    fi
done
mkdir -p "$bundle/share/icons/hicolor/scalable/apps"
install -m644 "$root/assets/miter.svg" "$bundle/share/icons/hicolor/scalable/apps/miter.svg"
if [[ -d $prefix/share/glib-2.0/schemas ]]; then
    mkdir -p "$bundle/share/glib-2.0/schemas"
    cp "$prefix"/share/glib-2.0/schemas/*.xml "$bundle/share/glib-2.0/schemas/"
    "$prefix/bin/glib-compile-schemas.exe" "$bundle/share/glib-2.0/schemas"
fi
if [[ -f $prefix/share/mime/mime.cache ]]; then
    install -Dm644 "$prefix/share/mime/mime.cache" "$bundle/share/mime/mime.cache"
fi

# Copy only native PE dependencies, including those of image loaders.
# MSYS or Cygwin DLLs must never enter this distribution.
queue=("$bundle/Miter.exe" "$bundle/bin/miter.exe" "$bundle"/lib/gdk-pixbuf-2.0/*/loaders/*.dll)
license_sources=("${modules[@]}")
for ((i=0; i<${#queue[@]}; i++)); do
    imports=$(objdump -p "${queue[i]}" | awk '/DLL Name:/{print $3}')
    while IFS= read -r dll; do
        [[ -n $dll ]] || continue
        dll=${dll,,}
        case $dll in
            msys-*.dll|cygwin*.dll) fatal "Unix emulation DLL found in native package: $dll" ;;
            api-ms-*.dll|ext-ms-*.dll) continue ;;
        esac
        [[ ! -f $bundle/bin/$dll ]] || continue
        if [[ -f $prefix/bin/$dll ]]; then
            install -m755 "$prefix/bin/$dll" "$bundle/bin/$dll"
            license_sources+=("$prefix/bin/$dll")
            queue+=("$bundle/bin/$dll")
        elif [[ ! -f $(cygpath -u "$SYSTEMROOT")/System32/$dll ]]; then
            fatal "Unresolved native DLL $dll required by ${queue[i]}"
        fi
    done <<< "$imports"
done
install -m644 "$root/LICENSE" "$root/assets/icons/LICENSE-Lucide.txt" "$root/assets/host-icons/LICENSE-SimpleIcons.txt" "$bundle/licenses/"
install -m644 "$root/packaging/windows/licenses/"*.txt "$bundle/licenses/"
install -m644 "$root/src/terminal_web/vendor/"*.txt "$bundle/licenses/"
install -m644 "$root/assets/fonts/Inter-OFL.txt" "$bundle/licenses/"
{
    if ((${#license_sources[@]})); then pacman -Qoq "${license_sources[@]}"; fi
    printf '%s\n' "$MINGW_PACKAGE_PREFIX-adwaita-icon-theme" "$MINGW_PACKAGE_PREFIX-hicolor-icon-theme"
} | sort -u > "$stage/runtime-packages"
: > "$bundle/licenses/runtime-packages.txt"
while IFS= read -r package; do
    pacman -Q "$package" >> "$bundle/licenses/runtime-packages.txt"
    while IFS= read -r text; do
        [[ -f $text && $text == */share/licenses/* ]] || continue
        install -Dm644 "$text" "$bundle/licenses/${text#*/share/licenses/}"
    done < <(pacman -Qlq "$package")
done < "$stage/runtime-packages"

# tar's ZIP writer preserves the folder layout and supports spaces in paths.
bsdtar -acf "$stage/Miter.zip" -C "$stage" Miter
mv -f -- "$stage/Miter.zip" "$artifact"
printf 'Created native Windows x64 package: %s (Miter %s)\n' "$artifact" "$version"
