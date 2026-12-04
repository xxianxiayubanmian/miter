#!/usr/bin/env bash
# Build native Linux packages for Miter from an already-built release binary.
#
# The script only writes package files. It never installs a package or a
# dependency, never invokes apt/pacman, and never adds maintainer scripts.
# glibc and every other shared library stay outside the package; only the
# executable, desktop entry, icon and license texts are staged.
set -euo pipefail

PROG=${0##*/}
SCRIPT_DIR=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
REPO_ROOT=$(CDPATH= cd -- "$SCRIPT_DIR/../.." && pwd)

HOMEPAGE='https://github.com/xxianxiayubanmian/miter'
DEFAULT_MAINTAINER='Miter Maintainers <maintainers@miter.invalid>'
DEB_DESCRIPTION='Native terminal, SSH and SFTP client'
DEB_DESCRIPTION_LINE1='Miter is a GTK 3 terminal and server workspace written in Rust,'
DEB_DESCRIPTION_LINE2='with SSH, SFTP, and saved host profiles.'
ARCH_DESCRIPTION='Native GTK terminal, SSH and SFTP client'

# Ubuntu 24.04 (noble) package names for the direct DT_NEEDED libraries of a
# release build. Used only when dpkg-shlibdeps cannot resolve them locally.
# libgdk-3.so.0 is shipped by libgtk-3-0t64 on noble, so it has no own package.
FALLBACK_DEB_DEPS='libc6 (>= 2.39), libgcc-s1, libgtk-3-0t64, libvte-2.91-0, libglib2.0-0t64, libpango-1.0-0, libatk1.0-0t64, libcairo2, libgdk-pixbuf-2.0-0, libssl3t64, libsqlite3-0'

# Arch package names for the same libraries. glibc and gcc-libs are part of
# base and are deliberately omitted.
ARCH_DEPS=(gtk3 'vte3>=0.72' glib2 pango at-spi2-core cairo gdk-pixbuf2 openssl sqlite openssh curl xdg-utils)

STAGE=
cleanup() {
  if [[ -n $STAGE && -d $STAGE ]]; then
    rm -rf -- "$STAGE"
  fi
}
trap cleanup EXIT HUP INT TERM

die() {
  printf '%s: %s\n' "$PROG" "$*" >&2
  exit 1
}

note() {
  printf '%s: %s\n' "$PROG" "$*" >&2
}

usage() {
  cat <<'EOF'
Usage:
  package.sh deb  --binary PATH [--output-dir DIR] [--version VERSION]
  package.sh arch --binary PATH [--output-dir DIR] [--version VERSION]

Builds a package from an already-built x86-64 release executable. Nothing is
installed and no package manager is invoked.

Targets:
  deb     Ubuntu 24.04 amd64 .deb; run it on a Ubuntu 24.04 amd64 build host
          with the binary built on that host. Runtime dependencies are read
          from the ELF with dpkg-shlibdeps, with a supported static list as a
          fallback.
  arch    Arch Linux x86_64 .pkg.tar.zst; run it on an Arch x86_64 build host
          with the binary built against Arch libraries.

Options:
  --binary PATH        Release executable to package (required).
  --output-dir DIR     Directory for the artifact (default: REPO_ROOT/dist).
  --version VERSION    Override the version; accepted forms are 0.1.2 or
                       v0.1.2. By default the miter package version is read
                       with `cargo metadata`.
  --maintainer VALUE   Packager string for .deb and Arch metadata.
  -h, --help           Show this help.

Environment:
  SOURCE_DATE_EPOCH    Optional Unix timestamp used for reproducible package
                       metadata and file mtimes.

Examples:
  packaging/linux/package.sh deb  --binary target/release/miter --output-dir dist
  packaging/linux/package.sh arch --binary target/release/miter --output-dir dist

Requirements:
  deb:  bash, coreutils, findutils, binutils (readelf), dpkg-deb,
        dpkg-shlibdeps (optional but recommended).
  arch: bash, coreutils, findutils, binutils (readelf), bsdtar, gzip, zstd.
EOF
}

check_elf() {
  command -v readelf >/dev/null 2>&1 || die 'readelf from binutils is required'
  local header needed
  header=$(readelf -h -- "$BINARY") || die "not an ELF file: $BINARY"
  [[ $header == *'ELF64'* ]] || die "not a 64-bit ELF file: $BINARY"
  [[ $header == *'X86-64'* ]] || die "not an x86-64 ELF file: $BINARY"
  needed=$(readelf -d -- "$BINARY" \
    | sed -n 's/.*(NEEDED).*\[\(.*\)\]/\1/p' \
    | LC_ALL=C sort -u | paste -sd ' ' -)
  if [[ -n $needed ]]; then
    note "ELF NEEDED: $needed"
  else
    note 'ELF has no NEEDED entries (static binary); no runtime library packages are bundled'
  fi
}

# A binary built on a newer distribution may reference GLIBC symbols that the
# Ubuntu 24.04 runtime does not provide. Fail before producing a package that
# would not start on the supported target.
check_deb_glibc() {
  local highest
  highest=$(readelf --version-info -- "$BINARY" \
    | sed -n 's/.*Name: GLIBC_\([0-9][0-9.]*\).*/\1/p' \
    | LC_ALL=C sort -Vu | tail -n 1)
  if [[ -z $highest ]]; then
    note 'no GLIBC symbol versions found; assuming a non-glibc or static binary'
    return
  fi
  if [[ $(printf '%s\n' 2.39 "$highest" | LC_ALL=C sort -V | tail -n 1) != 2.39 ]]; then
    die "binary requires GLIBC_$highest but Ubuntu 24.04 provides GLIBC_2.39; rebuild on Ubuntu 24.04 amd64"
  fi
  note "highest glibc requirement: GLIBC_$highest"
}

resolve_version() {
  if [[ -n $VERSION ]]; then
    return
  fi
  command -v cargo >/dev/null 2>&1 \
    || die 'cargo is required to read the package version; pass --version to skip it'
  local metadata
  metadata=$(cargo metadata --no-deps --format-version 1 \
    --manifest-path "$REPO_ROOT/Cargo.toml") \
    || die 'cargo metadata failed'
  VERSION=$(printf '%s' "$metadata" \
    | grep -o '"name":"miter","version":"[^"]*"' \
    | head -n 1 \
    | sed 's/.*"version":"//; s/"$//') || true
  [[ -n $VERSION ]] || die 'could not read the miter version from cargo metadata'
}

normalize_version() {
  VERSION=${VERSION#v}
  [[ $VERSION =~ ^[0-9][0-9A-Za-z.+~]*$ ]] \
    || die "unsupported version string: $VERSION"
}

prepare_desktop() {
  local destination=$1
  [[ -f $REPO_ROOT/miter.desktop.in ]] || die "missing desktop template: $REPO_ROOT/miter.desktop.in"
  sed 's|@MITER_BINARY@|/usr/bin/miter|g' "$REPO_ROOT/miter.desktop.in" > "$destination"
  chmod 644 "$destination"
}

install_common_files() {
  local root=$1
  [[ -f $REPO_ROOT/assets/miter.svg ]] || die "missing icon: $REPO_ROOT/assets/miter.svg"
  install -Dm755 -- "$BINARY" "$root/usr/bin/miter"
  prepare_desktop "$STAGE/miter.desktop"
  install -Dm644 -- "$STAGE/miter.desktop" "$root/usr/share/applications/miter.desktop"
  install -Dm644 -- "$REPO_ROOT/assets/miter.svg" \
    "$root/usr/share/icons/hicolor/scalable/apps/miter.svg"
}

indent_license() {
  sed -e 's/[[:space:]]*$//' -e 's/^$/./' -e 's/^/ /' "$1"
}

write_debian_copyright() {
  local destination=$1
  {
    printf 'Format: https://www.debian.org/doc/packaging-manuals/copyright-format/1.0/\n'
    printf 'Upstream-Name: miter\n'
    printf 'Source: %s\n\n' "$HOMEPAGE"
    printf 'Files: *\n'
    printf 'Copyright: 2017-2026 ZHAO Xudong <zxdong@gmail.com>\n'
    printf 'License: MIT\n'
    indent_license "$REPO_ROOT/LICENSE"
    printf '\n'
    printf 'Files: assets/icons/*\n'
    printf 'Copyright: 2026 Lucide Icons and Contributors\n'
    printf 'Copyright: 2013-present Cole Bemis\n'
    printf 'Comment: Lucide icons are ISC licensed. Icons derived from Feather are\n'
    printf ' MIT licensed; the complete notices, including the Feather text, are in\n'
    printf ' /usr/share/doc/miter/LICENSE-Lucide.txt.\n'
    printf 'License: ISC\n'
    indent_license "$REPO_ROOT/assets/icons/LICENSE-Lucide.txt"
    printf '\n'
    printf 'Files: assets/host-icons/*\n'
    printf 'Copyright: Simple Icons contributors\n'
    printf 'License: CC0-1.0\n'
    indent_license "$REPO_ROOT/assets/host-icons/LICENSE-SimpleIcons.txt"
  } > "$destination"
  chmod 644 "$destination"
}

debian_deps() {
  local work=$STAGE/shlibdeps
  mkdir -p "$work/debian"
  cat > "$work/debian/control" <<EOF
Source: miter
Section: x11
Priority: optional
Maintainer: $MAINTAINER
Standards-Version: 4.6.2
Homepage: $HOMEPAGE

Package: miter
Architecture: amd64
Description: $DEB_DESCRIPTION
EOF

  local deps=
  if command -v dpkg-shlibdeps >/dev/null 2>&1; then
    deps=$(cd "$work" && dpkg-shlibdeps -O "$BINARY" 2>"$work/stderr") || deps=
    deps=$(printf '%s\n' "$deps" | sed -n 's/^shlibs:Depends=//p' | head -n 1)
  fi
  if [[ -z $deps ]]; then
    note 'dpkg-shlibdeps could not resolve dependencies; using the Ubuntu 24.04 supported list'
    deps=$FALLBACK_DEB_DEPS
  fi
  printf '%s, libvte-2.91-0 (>= 0.72), openssh-client, curl, xdg-utils' "$deps"
}

build_deb() {
  local root=$STAGE/deb
  local artifact="$OUTDIR/miter_${VERSION}_amd64.deb"
  local epoch=${SOURCE_DATE_EPOCH:-$(date +%s)}
  [[ $epoch =~ ^[0-9]+$ ]] || die "SOURCE_DATE_EPOCH must be a Unix timestamp: $epoch"

  install_common_files "$root"
  install -Dm644 -- "$REPO_ROOT/LICENSE" "$root/usr/share/doc/miter/LICENSE"
  install -Dm644 -- "$REPO_ROOT/assets/icons/LICENSE-Lucide.txt" \
    "$root/usr/share/doc/miter/LICENSE-Lucide.txt"
  install -Dm644 -- "$REPO_ROOT/assets/host-icons/LICENSE-SimpleIcons.txt" \
    "$root/usr/share/doc/miter/LICENSE-SimpleIcons.txt"
  write_debian_copyright "$root/usr/share/doc/miter/copyright"

  local installed_size
  installed_size=$(du -sk -- "$root" | cut -f 1)
  local deps
  deps=$(debian_deps)
  note "Depends: $deps"

  mkdir -p "$root/DEBIAN"
  cat > "$root/DEBIAN/control" <<EOF
Package: miter
Version: $VERSION
Architecture: amd64
Maintainer: $MAINTAINER
Installed-Size: $installed_size
Depends: $deps
Section: x11
Priority: optional
Homepage: $HOMEPAGE
Description: $DEB_DESCRIPTION
 $DEB_DESCRIPTION_LINE1
 $DEB_DESCRIPTION_LINE2
EOF
  chmod 644 "$root/DEBIAN/control"

  (
    cd "$root"
    find . -path ./DEBIAN -prune -o -type f -printf '%P\0' \
      | LC_ALL=C sort -z \
      | xargs -0 md5sum
  ) > "$root/DEBIAN/md5sums"
  chmod 644 "$root/DEBIAN/md5sums"

  find "$root" -exec touch -h -d "@$epoch" {} +
  rm -f -- "$artifact"
  SOURCE_DATE_EPOCH=$epoch dpkg-deb --root-owner-group --build "$root" "$artifact" >/dev/null
  printf '%s\n' "$artifact"
}

build_arch() {
  local root=$STAGE/arch
  local artifact="$OUTDIR/miter-${VERSION}-1-x86_64.pkg.tar.zst"
  local epoch=${SOURCE_DATE_EPOCH:-$(date +%s)}
  local size
  [[ $epoch =~ ^[0-9]+$ ]] || die "SOURCE_DATE_EPOCH must be a Unix timestamp: $epoch"
  local depend

  install_common_files "$root"
  install -Dm644 -- "$REPO_ROOT/LICENSE" "$root/usr/share/licenses/miter/LICENSE"
  install -Dm644 -- "$REPO_ROOT/assets/icons/LICENSE-Lucide.txt" \
    "$root/usr/share/licenses/miter/LICENSE-Lucide.txt"
  install -Dm644 -- "$REPO_ROOT/assets/host-icons/LICENSE-SimpleIcons.txt" \
    "$root/usr/share/licenses/miter/LICENSE-SimpleIcons.txt"

  size=$(find "$root" -type f -printf '%s\n' | awk '{ total += $1 } END { printf "%d", total }')

  cat > "$root/.PKGINFO" <<EOF
# Generated by miter packaging/linux/package.sh
pkgname = miter
pkgbase = miter
xdata = pkgtype=pkg
pkgver = $VERSION-1
pkgdesc = $ARCH_DESCRIPTION
url = $HOMEPAGE
builddate = $epoch
packager = $MAINTAINER
size = $size
arch = x86_64
license = MIT
EOF
  for depend in "${ARCH_DEPS[@]}"; do
    printf 'depend = %s\n' "$depend" >> "$root/.PKGINFO"
  done

  cat > "$root/.BUILDINFO" <<EOF
format = 2
pkgname = miter
pkgbase = miter
pkgver = $VERSION-1
pkgarch = x86_64
packager = $MAINTAINER
builddate = $epoch
buildtool = packaging/linux/package.sh
buildtoolver = 1
options = !strip
EOF

  find "$root" -exec touch -h -d "@$epoch" {} +

  (
    cd "$root"
    export LC_COLLATE=C
    shopt -s dotglob globstar
    printf '%s\0' **/* \
      | LANG=C bsdtar -cnf - --format=mtree --uid 0 --gid 0 --uname root --gname root \
          --options='!all,use-set,type,uid,gid,mode,time,size,sha256,link' \
          --null --files-from - --exclude .MTREE \
      | gzip -c -f -n > .MTREE
  )
  chmod 644 "$root/.MTREE"
  touch -h -d "@$epoch" "$root/.MTREE"

  rm -f -- "$artifact"
  (
    cd "$root"
    export LC_COLLATE=C
    shopt -s dotglob globstar
    printf '%s\0' **/* \
      | LANG=C bsdtar --no-fflags --no-read-sparse -cnf - --uid 0 --gid 0 --uname root --gname root --null --files-from - \
      | zstd -c -q -T0 -3 > "$artifact"
  )
  printf '%s\n' "$artifact"
}

TARGET=
BINARY=
OUTDIR=
VERSION=
MAINTAINER=$DEFAULT_MAINTAINER

while (($#)); do
  case $1 in
    deb|arch)
      [[ -z $TARGET ]] || die 'choose exactly one target: deb or arch'
      TARGET=$1
      ;;
    --binary)
      [[ $# -ge 2 ]] || die '--binary needs a value'
      BINARY=$2
      shift
      ;;
    --output-dir)
      [[ $# -ge 2 ]] || die '--output-dir needs a value'
      OUTDIR=$2
      shift
      ;;
    --version)
      [[ $# -ge 2 ]] || die '--version needs a value'
      VERSION=$2
      shift
      ;;
    --maintainer)
      [[ $# -ge 2 ]] || die '--maintainer needs a value'
      MAINTAINER=$2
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
  shift
done

[[ -n $TARGET ]] || die 'choose a target: deb or arch (try --help)'
[[ -n $BINARY ]] || die '--binary is required'
[[ -f $BINARY ]] || die "binary not found: $BINARY"
BINARY=$(realpath -- "$BINARY")
OUTDIR=${OUTDIR:-$REPO_ROOT/dist}
mkdir -p -- "$OUTDIR"
OUTDIR=$(realpath -- "$OUTDIR")

resolve_version
normalize_version
check_elf
if [[ $TARGET == deb ]]; then
  check_deb_glibc
fi

STAGE=$(mktemp -d "${TMPDIR:-/tmp}/miter-package.XXXXXXXX")
case $TARGET in
  deb)
    artifact=$(build_deb)
    ;;
  arch)
    artifact=$(build_arch)
    ;;
esac

[[ -f $artifact ]] || die "package was not created: $artifact"
printf 'Created %s\n' "$artifact"
