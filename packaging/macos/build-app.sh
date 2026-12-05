#!/bin/bash
#
# Build a native Miter.app and a compressed Miter DMG on macOS from an
# already-built release executable.  The executable must have been linked
# against the same Homebrew GTK installation that will supply the bundled
# runtime.  No Rust code is built or modified here.
#
# Usage:
#   packaging/macos/build-app.sh --binary PATH --output-dir DIR [options]
#
# Options:
#   --version VERSION       Package version (default: cargo metadata, then
#                           Cargo.toml, then the binary's --version output)
#   --arch ARCH             arm64 or x86_64 (default: host architecture)
#   --min-macos VERSION     LSMinimumSystemVersion (default: 11.0)
#   --homebrew-prefix PATH  Homebrew prefix (default: brew --prefix)
#   --no-dmg                Create the .app only
#   -h, --help              Show this help

set -euo pipefail

die() {
    printf 'error: %s\n' "$*" >&2
    exit 1
}

info() {
    printf '==> %s\n' "$*" >&2
}

warn() {
    printf 'warning: %s\n' "$*" >&2
}

usage() {
    sed -n '2,18p' "$0" | sed 's/^# \{0,1\}//'
}

script_dir=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
repo_root=$(CDPATH= cd -- "$script_dir/../.." && pwd)
export HOMEBREW_NO_AUTO_UPDATE=1

binary=${MITER_BINARY:-}
output_dir=${MITER_OUTPUT_DIR:-}
version=${MITER_VERSION:-}
target_arch=
min_macos=11.0
homebrew_prefix=
make_dmg=1
app_name=Miter

while [ "$#" -gt 0 ]; do
    case "$1" in
        --binary)
            [ "$#" -ge 2 ] || die "--binary needs a path"
            binary=$2
            shift 2
            ;;
        --output-dir)
            [ "$#" -ge 2 ] || die "--output-dir needs a path"
            output_dir=$2
            shift 2
            ;;
        --version)
            [ "$#" -ge 2 ] || die "--version needs a value"
            version=$2
            shift 2
            ;;
        --arch)
            [ "$#" -ge 2 ] || die "--arch needs a value"
            target_arch=$2
            shift 2
            ;;
        --min-macos)
            [ "$#" -ge 2 ] || die "--min-macos needs a value"
            min_macos=$2
            shift 2
            ;;
        --homebrew-prefix)
            [ "$#" -ge 2 ] || die "--homebrew-prefix needs a path"
            homebrew_prefix=$2
            shift 2
            ;;
        --no-dmg)
            make_dmg=0
            shift
            ;;
        -h|--help)
            usage
            exit 0
            ;;
        *)
            die "unknown argument: $1 (try --help)"
            ;;
    esac
done

[ -n "$binary" ] || die "--binary PATH is required"
[ -n "$output_dir" ] || die "--output-dir DIR is required"

if [ -z "$homebrew_prefix" ] && [ -n "${HOMEBREW_PREFIX:-}" ]; then
    homebrew_prefix=$HOMEBREW_PREFIX
fi

case "$binary" in
    /*) ;;
    *) binary="$(pwd)/$binary" ;;
esac
[ -f "$binary" ] || die "binary not found: $binary"

mkdir -p "$output_dir"
output_dir=$(CDPATH= cd -- "$output_dir" && pwd)

case "$(uname -s)" in
    Darwin) ;;
    *) die "this packager runs only on macOS" ;;
esac

for tool in clang codesign otool install_name_tool lipo hdiutil iconutil sips plutil ditto xattr xcrun file; do
    command -v "$tool" >/dev/null 2>&1 || die "missing macOS command: $tool (install Xcode Command Line Tools)"
done

brew_bin=
if [ -n "$homebrew_prefix" ]; then
    [ -x "$homebrew_prefix/bin/brew" ] || die "no Homebrew at $homebrew_prefix"
    brew_bin="$homebrew_prefix/bin/brew"
else
    if command -v brew >/dev/null 2>&1; then
        brew_bin=$(command -v brew)
    elif [ -x /opt/homebrew/bin/brew ]; then
        brew_bin=/opt/homebrew/bin/brew
    elif [ -x /usr/local/bin/brew ]; then
        brew_bin=/usr/local/bin/brew
    else
        die "Homebrew not found; install it or pass --homebrew-prefix"
    fi
    homebrew_prefix=$("$brew_bin" --prefix)
fi
[ -n "$homebrew_prefix" ] || die "could not determine Homebrew prefix"

formula_prefix() {
    "$brew_bin" --prefix "$1" 2>/dev/null
}

require_formula() {
    local prefix
    prefix=$(formula_prefix "$1") || die "Homebrew formula not installed: $1 (run: brew install $1)"
    [ -n "$prefix" ] || die "Homebrew formula not installed: $1"
    printf '%s\n' "$prefix"
}

gtk_prefix=$(require_formula gtk+3)
gdk_prefix=$(require_formula gdk-pixbuf)
glib_prefix=$(require_formula glib)
pango_prefix=$(require_formula pango)
fontconfig_prefix=$(require_formula fontconfig)
librsvg_prefix=$(require_formula librsvg)
adwaita_prefix=$(require_formula adwaita-icon-theme)
hicolor_prefix=$(require_formula hicolor-icon-theme)
gsettings_prefix=$(require_formula gsettings-desktop-schemas)
vte_prefix=$(require_formula vte3)

host_arch=$(uname -m)
case "$host_arch" in
    arm64|x86_64) ;;
    *) die "unsupported host architecture: $host_arch" ;;
esac

if [ -z "$target_arch" ]; then
    target_arch=$host_arch
fi
case "$target_arch" in
    aarch64) target_arch=arm64 ;;
    amd64) target_arch=x86_64 ;;
    arm64|x86_64) ;;
    *) die "unsupported --arch: $target_arch (use arm64 or x86_64)" ;;
esac

[ "$target_arch" = "$host_arch" ] || die "package $target_arch on a $target_arch macOS runner; this host is $host_arch"

gtk_dylib="$gtk_prefix/lib/libgtk-3.0.dylib"
[ -f "$gtk_dylib" ] || die "GTK library missing: $gtk_dylib"
gtk_archs=$(lipo -archs "$gtk_dylib")
case " $gtk_archs " in
    *" $target_arch "*) ;;
    *) die "Homebrew GTK is $gtk_archs, but the target is $target_arch" ;;
esac

vte_dylib=
for candidate in "$vte_prefix"/lib/libvte-2.91*.dylib; do
    if [ -f "$candidate" ]; then
        vte_dylib=$candidate
        break
    fi
done
[ -n "$vte_dylib" ] || die "VTE library missing under $vte_prefix/lib (install vte3)"
vte_archs=$(lipo -archs "$vte_dylib")
case " $vte_archs " in
    *" $target_arch "*) ;;
    *) die "Homebrew VTE is $vte_archs, but the target is $target_arch" ;;
esac
vte_version=$("$brew_bin" info --json=v2 vte3 2>/dev/null | sed -n 's/.*"stable":"\([^"]*\)".*/\1/p' | head -n 1 || true)
if [ -n "$vte_version" ]; then
    vte_ok=$(printf '%s\n' "$vte_version" | awk -F. '{ if (($1 + 0) > 0 || (($1 + 0) == 0 && ($2 + 0) >= 72)) print "yes"; else print "no" }')
    [ "$vte_ok" = yes ] || die "VTE >= 0.72 is required, but Homebrew vte3 is $vte_version"
fi

binary_archs=$(lipo -archs "$binary") || die "cannot read architectures from $binary"
case " $binary_archs " in
    *" $target_arch "*) ;;
    *) die "binary is $binary_archs, not $target_arch" ;;
esac

work=$(mktemp -d "${TMPDIR:-/tmp}/miter-package.XXXXXX")
cleanup() {
    rm -rf "$work"
}
trap cleanup EXIT HUP INT TERM

pack_binary=$binary
if [ "$binary_archs" != "$target_arch" ]; then
    pack_binary="$work/miter-$target_arch"
    lipo -thin "$target_arch" -output "$pack_binary" "$binary" || die "lipo -thin failed"
fi

derive_version() {
    local metadata candidate
    if [ -z "$version" ] && command -v cargo >/dev/null 2>&1 && [ -f "$repo_root/Cargo.toml" ]; then
        if metadata=$(cargo metadata --no-deps --format-version 1 --manifest-path "$repo_root/Cargo.toml" 2>/dev/null); then
            candidate=$(printf '%s\n' "$metadata" | tr ',' '\n' | awk '
                /"name":"miter"/ { found = 1 }
                found && /"version":"/ {
                    line = $0
                    sub(/.*"version":"/, "", line)
                    sub(/".*/, "", line)
                    print line
                    exit
                }
            ')
            if [ -n "$candidate" ]; then
                version=$candidate
            fi
        fi
    fi
    if [ -z "$version" ] && [ -f "$repo_root/Cargo.toml" ]; then
        candidate=$(sed -n 's/^version[[:space:]]*=[[:space:]]*"\([^"]*\)".*/\1/p' "$repo_root/Cargo.toml" | head -n 1)
        if [ -n "$candidate" ]; then
            version=$candidate
        fi
    fi
    if [ -z "$version" ]; then
        candidate=$("$pack_binary" --version 2>/dev/null | sed -n 's/^Miter //p' | head -n 1) || true
        if [ -n "$candidate" ]; then
            version=$candidate
        fi
    fi
}

derive_version
[ -n "$version" ] || die "could not derive the version; pass --version"
case "$version" in
    *[!0-9A-Za-z._+~-]*) die "version contains unsupported characters: $version" ;;
esac
case "$min_macos" in
    *[!0-9.]*) die "--min-macos must be a numeric version such as 11.0" ;;
esac

build_version=$(printf '%s' "$version" | sed 's/[^0-9.].*$//; s/^\.*//; s/\.*$//')
case "$build_version" in
    *[0-9]*) ;;
    *) build_version=1 ;;
esac
build_version=$(printf '%s' "$build_version" | awk -F. '
    {
        one = ($1 == "" ? "0" : $1)
        two = ($2 == "" ? "0" : $2)
        three = ($3 == "" ? "0" : $3)
        printf "%s.%s.%s", one, two, three
    }
')

copyright='Copyright (c) since 2017 ZHAO Xudong. MIT License.'

app="$output_dir/$app_name.app"
case "$app" in
    "$output_dir"/*.app) ;;
    *) die "refusing to remove unexpected app path: $app" ;;
esac
rm -rf "$app"
mkdir -p "$app/Contents/MacOS" "$app/Contents/Frameworks" "$app/Contents/Resources"

macos_dir="$app/Contents/MacOS"
contents_dir="$app/Contents"
resources_dir="$contents_dir/Resources"
frameworks_dir="$contents_dir/Frameworks"
res_lib="$resources_dir/lib"
res_share="$resources_dir/share"
res_etc="$resources_dir/etc"

install -m 755 "$pack_binary" "$macos_dir/miter-bin"
printf '%s\t%s\n' "$macos_dir/miter-bin" "$pack_binary" > "$work/queue"
: > "$work/copied"
: > "$work/sources"
: > "$work/changes"
: > "$work/loaders"

rpaths_of() {
    otool -l "$1" 2>/dev/null | awk '
        /cmd LC_RPATH/ { want = 1; next }
        want && /cmdsize/ { next }
        want && /path / {
            line = $0
            sub(/^[ \t]*path /, "", line)
            sub(/ \(offset.*/, "", line)
            print line
            want = 0
        }
    '
}

resolve_dep() {
    local dep=$1 current=$2 dir name rpath candidate
    dir=$(dirname "$current")
    case "$dep" in
        @executable_path/*)
            printf '%s/%s\n' "$macos_dir" "${dep#@executable_path/}"
            ;;
        @loader_path/*)
            printf '%s/%s\n' "$dir" "${dep#@loader_path/}"
            ;;
        @rpath/*)
            name=${dep#@rpath/}
            while IFS= read -r rpath; do
                [ -n "$rpath" ] || continue
                case "$rpath" in
                    @loader_path/*) rpath="$dir/${rpath#@loader_path/}" ;;
                    @executable_path/*) rpath="$macos_dir/${rpath#@executable_path/}" ;;
                esac
                candidate="$rpath/$name"
                if [ -f "$candidate" ]; then
                    printf '%s\n' "$candidate"
                    return 0
                fi
            done < <(rpaths_of "$current")
            for rpath in "$homebrew_prefix/lib" "$homebrew_prefix"/opt/*/lib; do
                [ -d "$rpath" ] || continue
                candidate="$rpath/$name"
                if [ -f "$candidate" ]; then
                    printf '%s\n' "$candidate"
                    return 0
                fi
            done
            return 1
            ;;
        /*)
            printf '%s\n' "$dep"
            ;;
        *)
            printf '%s/%s\n' "$dir" "$dep"
            ;;
    esac
}

is_system_dep() {
    case "$1" in
        /usr/lib/*|/System/*|/Library/Apple/*) return 0 ;;
        @executable_path/../Frameworks/*) return 0 ;;
    esac
    return 1
}

is_system_path() {
    case "$1" in
        /usr/lib/*|/System/*|/Library/Apple/*) return 0 ;;
    esac
    return 1
}

dylib_id() {
    otool -D "$1" 2>/dev/null | awk 'NR == 2 { print }'
}

depseq=0
process_file() {
    local pfile=$1 psource=$2 pdeps dep resolved pbase pdest self_id
    [ -f "$pfile" ] || return 0
    [ -f "$psource" ] || psource=$pfile
    depseq=$((depseq + 1))
    pdeps="$work/deps.$depseq"
    self_id=$(dylib_id "$psource") || self_id=
    otool -L "$psource" 2>/dev/null | awk '
        NR > 1 && /\(compatibility version/ {
            line = $0
            sub(/^[ \t]+/, "", line)
            sub(/ \(compatibility version.*/, "", line)
            print line
        }
    ' > "$pdeps" || return 0

    while IFS= read -r dep; do
        [ -n "$dep" ] || continue
        [ "$dep" != "$self_id" ] || continue
        is_system_dep "$dep" && continue
        resolved=$(resolve_dep "$dep" "$psource") || die "cannot resolve dependency $dep of $psource"
        [ -f "$resolved" ] || die "dependency does not exist: $dep (from $psource)"
        if is_system_path "$resolved"; then
            case "$dep" in
                @rpath/*|@loader_path/*|@executable_path/*)
                    printf '%s\t%s\t%s\n' "$pfile" "$dep" "$resolved" >> "$work/changes"
                    ;;
            esac
            continue
        fi

        pbase=$(basename "$resolved")
        pdest="$frameworks_dir/$pbase"
        printf '%s\t%s\t%s\n' "$pfile" "$dep" "@executable_path/../Frameworks/$pbase" >> "$work/changes"

        if [ -e "$pdest" ]; then
            cmp -s "$resolved" "$pdest" || die "two different libraries want the same bundle name: $pbase"
        else
            cp -L "$resolved" "$pdest" || die "cannot copy $resolved"
            chmod u+w "$pdest"
            printf '%s\n' "$pdest" >> "$work/copied"
            printf '%s\n' "$resolved" >> "$work/sources"
            printf '%s\t%s\n' "$pdest" "$resolved" >> "$work/queue"
        fi
    done < "$pdeps"
}

run_closure() {
    local processed=0 total pfile psource
    total=$(wc -l < "$work/queue" | tr -d ' ')
    while [ "$processed" -lt "$total" ]; do
        IFS=$'\t' read -r pfile psource < <(sed -n "$((processed + 1))p" "$work/queue")
        processed=$((processed + 1))
        process_file "$pfile" "$psource"
        total=$(wc -l < "$work/queue" | tr -d ' ')
    done
}

pixbuf_version=
if [ -d "$gdk_prefix/lib/gdk-pixbuf-2.0" ]; then
    pixbuf_version=$(find -L "$gdk_prefix/lib/gdk-pixbuf-2.0" -maxdepth 1 -type d -name '[0-9]*' -print | sed 's#.*/##' | sort | tail -n 1)
fi
[ -n "$pixbuf_version" ] || die "could not find the gdk-pixbuf loader version under $gdk_prefix/lib/gdk-pixbuf-2.0"

pixbuf_loader_dest="$res_lib/gdk-pixbuf-2.0/$pixbuf_version/loaders"
mkdir -p "$pixbuf_loader_dest"

copy_loader_dir() {
    local ldir=$1 lfile lname ltarget
    [ -d "$ldir" ] || return 0
    find -L "$ldir" -maxdepth 1 -type f -name '*.so' -print > "$work/loaders.found"
    while IFS= read -r lfile; do
        [ -n "$lfile" ] || continue
        lname=$(basename "$lfile")
        ltarget="$pixbuf_loader_dest/$lname"
        if [ -e "$ltarget" ]; then
            cmp -s "$lfile" "$ltarget" || die "two different pixbuf loaders want the same name: $lname"
        else
            cp -L "$lfile" "$ltarget"
            chmod u+w "$ltarget"
            printf '%s\n' "$ltarget" >> "$work/loaders"
            printf '%s\t%s\n' "$ltarget" "$lfile" >> "$work/queue"
            printf '%s\n' "$lfile" >> "$work/sources"
        fi
    done < "$work/loaders.found"
}

copy_loader_dir "$gdk_prefix/lib/gdk-pixbuf-2.0/$pixbuf_version/loaders"
copy_loader_dir "$librsvg_prefix/lib/gdk-pixbuf-2.0/$pixbuf_version/loaders"
copy_loader_dir "$homebrew_prefix/lib/gdk-pixbuf-2.0/$pixbuf_version/loaders"
[ -s "$work/loaders" ] || die "no gdk-pixbuf loaders found; install gdk-pixbuf and librsvg"

immodules_dest="$res_lib/gtk-3.0/3.0.0/immodules"
immodules_src="$gtk_prefix/lib/gtk-3.0/3.0.0/immodules"
if [ -d "$immodules_src" ]; then
    mkdir -p "$immodules_dest"
    find -L "$immodules_src" -maxdepth 1 -type f -name '*.so' -print > "$work/immodules.found"
    while IFS= read -r imfile; do
        [ -n "$imfile" ] || continue
        imname=$(basename "$imfile")
        imtarget="$immodules_dest/$imname"
        if [ -e "$imtarget" ]; then
            cmp -s "$imfile" "$imtarget" || die "two different GTK immodules want the same name: $imname"
        else
            cp -L "$imfile" "$imtarget"
            chmod u+w "$imtarget"
            printf '%s\t%s\n' "$imtarget" "$imfile" >> "$work/queue"
            printf '%s\n' "$imfile" >> "$work/sources"
        fi
    done < "$work/immodules.found"
fi

pango_module_root="$pango_prefix/lib/pango"
pango_module_dest_root="$res_lib/pango"
if [ -d "$pango_module_root" ]; then
    find -L "$pango_module_root" -type d -name modules -print > "$work/pango-module-dirs"
    while IFS= read -r pmod_dir; do
        [ -n "$pmod_dir" ] || continue
        rel=${pmod_dir#"$pango_module_root"/}
        pmod_dest="$pango_module_dest_root/$rel"
        mkdir -p "$pmod_dest"
        find -L "$pmod_dir" -maxdepth 1 -type f -name '*.so' -print > "$work/pango-modules.found"
        while IFS= read -r pmodule; do
            [ -n "$pmodule" ] || continue
            pmodule_name=$(basename "$pmodule")
            pmodule_target="$pmod_dest/$pmodule_name"
            if [ -e "$pmodule_target" ]; then
                cmp -s "$pmodule" "$pmodule_target" || die "two different Pango modules want the same name: $pmodule_name"
            else
                cp -L "$pmodule" "$pmodule_target"
                chmod u+w "$pmodule_target"
                printf '%s\t%s\n' "$pmodule_target" "$pmodule" >> "$work/queue"
                printf '%s\n' "$pmodule" >> "$work/sources"
            fi
        done < "$work/pango-modules.found"
    done < "$work/pango-module-dirs"
fi

info "Collecting non-system dylib closure"
run_closure

{
    printf '%s\n' "$macos_dir/miter-bin"
    cat "$work/copied"
} > "$work/closure-bins"

query_loaders="$gdk_prefix/bin/gdk-pixbuf-query-loaders"
[ -x "$query_loaders" ] || query_loaders=$(command -v gdk-pixbuf-query-loaders || true)
[ -n "$query_loaders" ] && [ -x "$query_loaders" ] || die "gdk-pixbuf-query-loaders is required (install gdk-pixbuf)"

pixbuf_cache="$res_lib/gdk-pixbuf-2.0/$pixbuf_version/loaders.cache"
# The query runs while loaders still have their Homebrew install names, so it
# can load them on the build host.  Rewrite both the header LoaderDir and every
# module line to an app-relative path.
"$query_loaders" $(cat "$work/loaders") > "$work/loaders.cache.raw" 2>"$work/loaders.cache.err" \
    || die "gdk-pixbuf-query-loaders failed: $(cat "$work/loaders.cache.err")"
grep -v '^#' "$work/loaders.cache.raw" \
    | sed -E "s#\"[^\"]*/gdk-pixbuf-2.0/[^\"/]+/loaders/([^\"/]+)\"#\"@executable_path/../Resources/lib/gdk-pixbuf-2.0/$pixbuf_version/loaders/\1\"#g" > "$pixbuf_cache"
grep -F "$homebrew_prefix" "$pixbuf_cache" >/dev/null 2>&1 && die "pixbuf loader cache still contains Homebrew paths"

if [ -d "$immodules_dest" ]; then
    immodules_query="$gtk_prefix/bin/gtk-query-immodules-3.0"
    [ -x "$immodules_query" ] || immodules_query=$(command -v gtk-query-immodules-3.0 || true)
    find -L "$immodules_dest" -maxdepth 1 -type f -name '*.so' -print > "$work/immodules-dest.found"
    if [ -n "$immodules_query" ] && [ -x "$immodules_query" ] && [ -s "$work/immodules-dest.found" ]; then
        immodules=()
        while IFS= read -r imfile; do
            immodules+=("$imfile")
        done < "$work/immodules-dest.found"
        if "$immodules_query" "${immodules[@]}" > "$work/immodules.cache.raw" 2>"$work/immodules.cache.err"; then
            # We do not ship GTK's gettext catalogs. Clear the catalog directory
            # recorded by the query tool, independently of the module path.
            sed -E -e '/^#/d' \
                -e 's#^"[^"]*/gtk-3.0/[^"/]+/immodules/([^"/]+)"$#"@executable_path/../Resources/lib/gtk-3.0/3.0.0/immodules/\1"#' \
                -e 's#"/[^\"]*/share/locale"#""#' \
                "$work/immodules.cache.raw" > "$res_lib/gtk-3.0/3.0.0/immodules.cache"
        else
            warn "gtk-query-immodules-3.0 failed; input-method modules will use GTK defaults"
        fi
    else
        warn "gtk-query-immodules-3.0 not found; input-method modules will use GTK defaults"
    fi
fi

if [ -d "$pango_module_dest_root" ]; then
    pango_query=
    for candidate in "$pango_prefix"/bin/pango-querymodules*; do
        if [ -x "$candidate" ]; then
            pango_query=$candidate
            break
        fi
    done
    if [ -n "$pango_query" ]; then
        find -L "$pango_module_dest_root" -type f -name '*.so' -print > "$work/pango-dest-modules"
        if [ -s "$work/pango-dest-modules" ]; then
            mkdir -p "$res_etc/pango"
            if "$pango_query" $(cat "$work/pango-dest-modules") > "$work/pango.modules.raw" 2>"$work/pango.modules.err"; then
                grep -v '^#' "$work/pango.modules.raw" \
                    | sed -E "s#\"[^\"]*/pango/([^\"/]+)/modules/([^\"/]+)\"#\"@executable_path/../Resources/lib/pango/\1/modules/\2\"#g" \
                    > "$res_etc/pango/pango.modules"
                cat > "$res_etc/pango/pangorc" <<'PANGORC'
[Pango]
ModuleFiles=@executable_path/../Resources/etc/pango/pango.modules
PANGORC
            else
                warn "pango-querymodules failed; Pango will use its built-in modules"
            fi
        fi
    else
        warn "pango-querymodules not found; Pango will use its built-in modules"
    fi
fi

info "Rewriting Mach-O dependency paths"
while IFS=$'\t' read -r target old new; do
    [ -n "${target:-}" ] || continue
    install_name_tool -change "$old" "$new" "$target"
done < "$work/changes"

while IFS= read -r copied; do
    [ -n "$copied" ] || continue
    if [ -n "$(dylib_id "$copied")" ]; then
        install_name_tool -id "@executable_path/../Frameworks/$(basename "$copied")" "$copied"
    fi
done < "$work/copied"

delete_all_rpaths() {
    local file=$1 rpath
    while IFS= read -r rpath; do
        [ -n "$rpath" ] || continue
        install_name_tool -delete_rpath "$rpath" "$file" 2>/dev/null || true
    done < <(rpaths_of "$file")
}

while IFS= read -r file; do
    [ -n "$file" ] || continue
    [ -f "$file" ] || continue
    delete_all_rpaths "$file"
done < "$work/closure-bins"
while IFS= read -r loader; do
    [ -n "$loader" ] || continue
    delete_all_rpaths "$loader"
done < "$work/loaders"

info "Installing GTK, icon, schema and font resources"
mkdir -p "$res_share" "$res_etc"

schemas_src="$homebrew_prefix/share/glib-2.0/schemas"
[ -d "$schemas_src" ] || schemas_src="$gsettings_prefix/share/glib-2.0/schemas"
[ -d "$schemas_src" ] || die "GLib schemas not found under Homebrew"
mkdir -p "$res_share/glib-2.0/schemas"
cp -RL "$schemas_src/." "$res_share/glib-2.0/schemas/"
# The GNOME desktop and screensaver artwork is not part of the bundle.
for schema in background screensaver; do
    schema_path="$res_share/glib-2.0/schemas/org.gnome.desktop.$schema.gschema.xml"
    [ -f "$schema_path" ] || continue
    sed -E "s#<default>'file://[^']*'</default>#<default>''</default>#" \
        "$schema_path" > "$work/$schema.gschema.xml"
    mv "$work/$schema.gschema.xml" "$schema_path"
done
glib_compile="$glib_prefix/bin/glib-compile-schemas"
[ -x "$glib_compile" ] || glib_compile=$(command -v glib-compile-schemas || true)
[ -n "$glib_compile" ] && [ -x "$glib_compile" ] || die "glib-compile-schemas is required (install glib)"
"$glib_compile" "$res_share/glib-2.0/schemas"

icon_cache="$gtk_prefix/bin/gtk-update-icon-cache"
[ -x "$icon_cache" ] || icon_cache="$gtk_prefix/bin/gtk3-update-icon-cache"
[ -x "$icon_cache" ] || icon_cache=$(command -v gtk-update-icon-cache || true)

copy_icon_theme() {
    local src=$1 name=$2
    [ -d "$src" ] || return 0
    mkdir -p "$res_share/icons/$name"
    cp -RL "$src/." "$res_share/icons/$name/"
    if [ -n "$icon_cache" ] && [ -x "$icon_cache" ]; then
        "$icon_cache" -f -t "$res_share/icons/$name" >/dev/null 2>&1 || warn "could not cache icon theme $name"
    fi
}

copy_icon_theme "$adwaita_prefix/share/icons/Adwaita" Adwaita
copy_icon_theme "$hicolor_prefix/share/icons/hicolor" hicolor

if [ -d "$res_share/icons/hicolor" ] && [ -f "$repo_root/assets/miter.svg" ]; then
    mkdir -p "$res_share/icons/hicolor/scalable/apps"
    cp "$repo_root/assets/miter.svg" "$res_share/icons/hicolor/scalable/apps/miter.svg"
    if [ -n "$icon_cache" ] && [ -x "$icon_cache" ]; then
        "$icon_cache" -f -t "$res_share/icons/hicolor" >/dev/null 2>&1 || true
    fi
fi

for theme_dir in "$gtk_prefix/share/themes" "$homebrew_prefix/share/themes"; do
    [ -d "$theme_dir" ] || continue
    mkdir -p "$res_share/themes"
    cp -RL "$theme_dir/." "$res_share/themes/"
done

mkdir -p "$res_etc/fonts"
for confsrc in "$fontconfig_prefix/share/fontconfig/conf.avail" "$fontconfig_prefix/etc/fonts/conf.d"; do
    if [ -d "$confsrc" ]; then
        mkdir -p "$res_etc/fonts/conf.d"
        cp -RL "$confsrc/." "$res_etc/fonts/conf.d/"
        break
    fi
done
cat > "$res_etc/fonts/fonts.conf" <<'FONTCONF'
<?xml version="1.0"?>
<!DOCTYPE fontconfig SYSTEM "fonts.dtd">
<fontconfig>
  <dir>/System/Library/Fonts</dir>
  <dir>/System/Library/Fonts/Supplemental</dir>
  <dir>/Library/Fonts</dir>
  <dir>~/Library/Fonts</dir>
  <dir prefix="xdg">fonts</dir>
  <cachedir prefix="xdg">fontconfig</cachedir>
  <include ignore_missing="yes">conf.d</include>

  <alias>
    <family>sans-serif</family>
    <prefer>
      <family>Helvetica</family>
      <family>Arial</family>
    </prefer>
  </alias>
  <alias>
    <family>serif</family>
    <prefer>
      <family>Times New Roman</family>
      <family>Times</family>
    </prefer>
  </alias>
  <alias>
    <family>monospace</family>
    <prefer>
      <family>Menlo</family>
      <family>Monaco</family>
      <family>Courier New</family>
    </prefer>
  </alias>
</fontconfig>
FONTCONF

for dtd in "$fontconfig_prefix/etc/fonts/fonts.dtd" "$fontconfig_prefix/share/xml/fontconfig/fonts.dtd"; do
    if [ -f "$dtd" ]; then
        cp "$dtd" "$res_etc/fonts/fonts.dtd"
        break
    fi
done

charset_alias="$glib_prefix/lib/charset.alias"
if [ -f "$charset_alias" ]; then
    mkdir -p "$res_lib"
    cp "$charset_alias" "$res_lib/charset.alias"
fi

info "Installing license notices"
license_root="$resources_dir/licenses"
mkdir -p "$license_root"
cp "$repo_root/LICENSE" "$license_root/Miter-MIT.txt"
if [ -f "$repo_root/assets/icons/LICENSE-Lucide.txt" ]; then
    cp "$repo_root/assets/icons/LICENSE-Lucide.txt" "$license_root/Lucide.txt"
fi
if [ -f "$repo_root/assets/host-icons/LICENSE-SimpleIcons.txt" ]; then
    cp "$repo_root/assets/host-icons/LICENSE-SimpleIcons.txt" "$license_root/SimpleIcons.txt"
fi
printf 'Bundled Homebrew components (SPDX license identifier):\n' > "$license_root/THIRD-PARTY.txt"

formula_from_source() {
    local src=$1 rest formula
    case "$src" in
        "$homebrew_prefix"/Cellar/*)
            rest=${src#"$homebrew_prefix"/Cellar/}
            formula=${rest%%/*}
            ;;
        "$homebrew_prefix"/opt/*)
            rest=${src#"$homebrew_prefix"/opt/}
            formula=${rest%%/*}
            ;;
        *)
            return 1
            ;;
    esac
    printf '%s\n' "$formula"
}

printf '%s\n' "$adwaita_prefix/share/icons/Adwaita" >> "$work/sources"
printf '%s\n' "$hicolor_prefix/share/icons/hicolor" >> "$work/sources"
printf '%s\n' "$gsettings_prefix/share/glib-2.0/schemas" >> "$work/sources"

sort -u "$work/sources" > "$work/sources.unique"
while IFS= read -r source; do
    [ -n "$source" ] || continue
    formula=$(formula_from_source "$source") || continue
    [ -n "$formula" ] || continue
    if [ ! -d "$license_root/$formula" ]; then
        mkdir -p "$license_root/$formula"
        prefix="$homebrew_prefix/opt/$formula"
        found=0
        if [ -d "$prefix" ]; then
            find -L "$prefix" -maxdepth 4 -type f \
                \( -iname 'COPYING*' -o -iname 'LICENSE*' -o -iname 'COPYRIGHT*' -o -iname 'NOTICE*' \) \
                -print > "$work/license-files"
            while IFS= read -r license_file; do
                [ -n "$license_file" ] || continue
                cp "$license_file" "$license_root/$formula/$(basename "$license_file")"
                found=1
            done < "$work/license-files"
        fi
        license_id=$("$brew_bin" info --json=v2 "$formula" 2>/dev/null | sed -n 's/.*"license":"\([^"]*\)".*/\1/p' | head -n 1 || true)
        [ -n "$license_id" ] || license_id=unknown
        printf '%s: %s\n' "$formula" "$license_id" >> "$license_root/THIRD-PARTY.txt"
        [ "$found" = 1 ] || warn "no license text installed by Homebrew for $formula ($license_id)"
    fi
done < "$work/sources.unique"

info "Building the application icon"
if [ -f "$repo_root/assets/miter.svg" ]; then
    rsvg_convert=$(command -v rsvg-convert || true)
    if [ -z "$rsvg_convert" ] && [ -x "$librsvg_prefix/bin/rsvg-convert" ]; then
        rsvg_convert="$librsvg_prefix/bin/rsvg-convert"
    fi
    if [ -n "$rsvg_convert" ] && [ -x "$rsvg_convert" ]; then
        "$rsvg_convert" -w 1024 -h 1024 -o "$work/icon-1024.png" "$repo_root/assets/miter.svg"
        iconset="$work/Miter.iconset"
        mkdir -p "$iconset"
        for size in 16 32 128 256 512; do
            sips -z "$size" "$size" "$work/icon-1024.png" --out "$iconset/icon_${size}x${size}.png" >/dev/null
            double=$((size * 2))
            sips -z "$double" "$double" "$work/icon-1024.png" --out "$iconset/icon_${size}x${size}@2x.png" >/dev/null
        done
        if iconutil -c icns "$iconset" -o "$resources_dir/Miter.icns"; then
            info "Embedded Miter.icns"
        else
            warn "iconutil failed; the bundle will use the generic app icon"
        fi
    else
        warn "rsvg-convert not found; the bundle will use the generic app icon"
    fi
fi

info "Writing Info.plist"
sed \
    -e "s|@VERSION@|$version|g" \
    -e "s|@BUILD_VERSION@|$build_version|g" \
    -e "s|@MIN_MACOS@|$min_macos|g" \
    -e "s|@COPYRIGHT@|$copyright|g" \
    "$script_dir/Info.plist.in" > "$contents_dir/Info.plist"
plutil -lint "$contents_dir/Info.plist" >/dev/null
if [ -f "$resources_dir/Miter.icns" ]; then
    plutil -insert CFBundleIconFile -string Miter "$contents_dir/Info.plist"
    plutil -lint "$contents_dir/Info.plist" >/dev/null
fi

info "Building the native launcher"
clang_bin=$(xcrun --sdk macosx --find clang 2>/dev/null) || die "clang not found through xcrun"
sdk_path=$(xcrun --sdk macosx --show-sdk-path) || die "macOS SDK not found through xcrun"
"$clang_bin" -isysroot "$sdk_path" -arch "$target_arch" -mmacosx-version-min="$min_macos" \
    -DMITER_PIXBUF_VERSION="\"$pixbuf_version\"" \
    -O2 -Wall -Wextra -o "$macos_dir/Miter" "$script_dir/launcher.c"
chmod 755 "$macos_dir/Miter"
{
    cat "$work/closure-bins"
    printf '%s\n' "$macos_dir/Miter"
} > "$work/code-bins"

info "Verifying dependency paths"
verify_no_homebrew() {
    local file=$1
    [ -f "$file" ] || return 0
    if otool -L "$file" 2>/dev/null | grep -F -e "$homebrew_prefix" -e "/Cellar/" -e "/opt/homebrew/" >/dev/null 2>&1; then
        die "Homebrew dependency path still present in $file"
    fi
    if otool -l "$file" 2>/dev/null | grep -F -e "$homebrew_prefix" -e "/Cellar/" -e "/opt/homebrew/" >/dev/null 2>&1; then
        die "Homebrew path still present in a load command of $file"
    fi
    local dep
    while IFS= read -r dep; do
        [ -n "$dep" ] || continue
        case "$dep" in
            /usr/lib/*|/System/*|/Library/Apple/*) ;;
            @executable_path/../Frameworks/*|@executable_path/../Resources/lib/*)
                [ -f "$macos_dir/${dep#@executable_path/}" ] || die "missing bundled library in $file: $dep"
                ;;
            *) die "unexpected non-system dependency in $file: $dep" ;;
        esac
    done < <(otool -L "$file" 2>/dev/null | awk '
        NR > 1 && /\(compatibility version/ {
            line = $0
            sub(/^[ \t]+/, "", line)
            sub(/ \(compatibility version.*/, "", line)
            print line
        }
    ')
}

while IFS= read -r file; do
    [ -n "$file" ] || continue
    verify_no_homebrew "$file"
done < "$work/code-bins"

find "$resources_dir/lib" -type f \( -name '*.so' -o -name '*.dylib' \) -print > "$work/resource-bins"
while IFS= read -r file; do
    [ -n "$file" ] || continue
    if [ -n "$(dylib_id "$file")" ]; then
        install_name_tool -id "@executable_path/../Resources/${file#"$resources_dir"/}" "$file"
    fi
    delete_all_rpaths "$file"
done < "$work/resource-bins"
while IFS= read -r file; do
    [ -n "$file" ] || continue
    verify_no_homebrew "$file"
done < "$work/resource-bins"

# Notices may describe upstream build paths; only runtime resources use them.
if grep -rIl -F -e "$homebrew_prefix" -e "/Cellar/" -e "/opt/homebrew/" \
    "$res_etc" "$res_lib" "$res_share" > "$work/brew-paths"; then
    cat "$work/brew-paths" >&2
    die "Homebrew paths still present in the bundled runtime resources"
else
    [ "$?" -eq 1 ] || die "could not scan bundled runtime resources"
fi

info "Ad-hoc signing the bundle"
xattr -cr "$app" 2>/dev/null || true
while IFS= read -r file; do
    [ -n "$file" ] || continue
    [ -f "$file" ] || continue
    codesign --force --sign - --timestamp=none "$file" >/dev/null
done < "$work/code-bins"
while IFS= read -r file; do
    [ -n "$file" ] || continue
    if file "$file" | grep -q 'Mach-O'; then
        codesign --force --sign - --timestamp=none "$file" >/dev/null
    fi
done < "$work/resource-bins"
codesign --force --sign - --timestamp=none "$app" >/dev/null
codesign --verify --deep --strict --verbose=2 "$app" >/dev/null 2>"$work/codesign.err" \
    || die "codesign verification failed: $(cat "$work/codesign.err")"

info "Checking the packaged executable"
packaged_version=$("$app/Contents/MacOS/Miter" --version 2>"$work/version.err") \
    || die "packaged launcher failed: $(cat "$work/version.err")"
case "$packaged_version" in
    *"Miter $version"*) ;;
    *) die "packaged launcher reported '$packaged_version', expected 'Miter $version'" ;;
esac
real_version=$("$app/Contents/MacOS/miter-bin" --version 2>"$work/real-version.err") \
    || die "packaged miter-bin failed: $(cat "$work/real-version.err")"
case "$real_version" in
    *"Miter $version"*) ;;
    *) die "packaged miter-bin reported '$real_version', expected 'Miter $version'" ;;
esac

info "App bundle: $app"
if [ "$make_dmg" = 1 ]; then
    info "Creating DMG"
    stage="$work/dmg"
    mkdir -p "$stage"
    ditto "$app" "$stage/$app_name.app"
    ln -s /Applications "$stage/Applications"
    dmg="$output_dir/$app_name-$version-$target_arch.dmg"
    rm -f "$dmg"
    hdiutil create -volname "$app_name $version" -srcfolder "$stage" -ov -format UDZO "$dmg" >/dev/null
    hdiutil verify "$dmg" >/dev/null
    info "DMG: $dmg"
fi

printf 'Packaged Miter %s for %s\n' "$version" "$target_arch"
printf '  app: %s\n' "$app"
if [ "$make_dmg" = 1 ]; then
    printf '  dmg: %s\n' "$dmg"
fi
printf '  signed: ad-hoc (no Developer ID, not notarized)\n'
