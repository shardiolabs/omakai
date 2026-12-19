#!/bin/bash

# Build the release tarball that install.sh --from-release and the omakai-bin
# PKGBUILD consume, from binaries that are already built.
#
#   cargo build --release --locked -p omakaid -p omakai-cli
#   install/make-release.sh [--bin-dir target/release] [--out dist]
#
# Writes <out>/omakai-<version>-x86_64-linux.tar.gz and a .sha256 file beside
# it, and prints the tarball's path. The tarball holds one top-level directory:
#
#   omakai-<version>/omakai, omakaid     -> /usr/bin
#   omakai-<version>/LICENSE             -> /usr/share/licenses/omakai-bin
#   omakai-<version>/skills/             -> /usr/share/omakai/skills
#   omakai-<version>/recipes/            -> /usr/share/omakai/recipes (when the checkout has one)
#   omakai-<version>/shell-plugin/       -> /usr/share/omakai/shell-plugin
#   omakai-<version>/install/            -> /usr/share/omakai/install
#       install.sh, uninstall.sh, omakai.service (also /usr/lib/systemd/user),
#       omarchy-menu.jsonc, hypr-bindings.lua, agents-panel/ when present.
#       Release tooling (aur/, get.sh, make-release.sh, RELEASING.md) is left out.
#
# install/aur/PKGBUILD and install.sh --from-release both read this layout;
# change the three together.
#
# The same inputs give the same bytes: files are listed in sorted order, owned
# by root (0:0), with normalised modes and one fixed modification time
# (SOURCE_DATE_EPOCH, or 1980-01-01 when unset), and gzip stores no name or
# time. "Same inputs" includes the tar and gzip in use: release tarballs are
# made with GNU tar on Linux; bsdtar (macOS) works for trying the script out.
#
# Only an ELF, 64-bit, little-endian, x86-64, Linux (System V or GNU ABI)
# executable is accepted for omakai and omakaid; anything else is refused.

set -euo pipefail
umask 022

ARCH="x86_64"
OS="linux"
BINARIES=(omakai omakaid)
TREES=(skills recipes shell-plugin)
# Files in install/ that are for releasing, not for installing.
INSTALL_EXCLUDE=(aur get.sh make-release.sh RELEASING.md)

root=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)
bins="$root/target/release"
out="$root/dist"

die() {
  echo "make-release.sh: $*" >&2
  exit 1
}

usage() {
  cat <<USAGE
Usage: make-release.sh [--bin-dir <dir>] [--out <dir>]

  --bin-dir <dir>  Directory holding the built omakai and omakaid
                   (default: target/release).
  --out <dir>      Where the tarball and its .sha256 are written (default: dist).

SOURCE_DATE_EPOCH sets the modification time of every file in the tarball.
USAGE
}

positional=()
while (($# > 0)); do
  case "$1" in
  --bin-dir)
    [[ -n ${2:-} ]] || die "--bin-dir needs a directory"
    bins="$2"
    shift
    ;;
  --out)
    [[ -n ${2:-} ]] || die "--out needs a directory"
    out="$2"
    shift
    ;;
  -h | --help)
    usage
    exit 0
    ;;
  -*) die "unknown option: $1 (see --help)" ;;
  *) positional+=("$1") ;;
  esac
  shift
done
# The older form: make-release.sh [<bin dir>] [<output dir>].
((${#positional[@]} > 2)) && die "too many arguments (see --help)"
((${#positional[@]} >= 1)) && bins="${positional[0]}"
((${#positional[@]} == 2)) && out="${positional[1]}"

# --- the binaries --------------------------------------------------------------

# The first 20 bytes of an ELF file, as hex pairs:
#   0-3 magic, 4 class, 5 byte order, 7 OS ABI, 16-17 type, 18-19 machine.
check_elf() {
  local path="$1" header
  local -a b
  header=$(od -An -tx1 -N20 -- "$path" 2>/dev/null | tr -s ' \n' ' ') || header=""
  read -r -a b <<<"$header"
  ((${#b[@]} == 20)) || die "$path is too short to be a program"
  [[ "${b[0]}${b[1]}${b[2]}${b[3]}" == "7f454c46" ]] ||
    die "$path is not an ELF file, so it is not a Linux binary (built on this machine for macOS?). Build on Linux x86_64."
  [[ ${b[4]} == "02" && ${b[5]} == "01" ]] ||
    die "$path is not a 64-bit little-endian ELF file; an x86_64 build is needed"
  [[ "${b[18]}${b[19]}" == "3e00" ]] ||
    die "$path is not built for x86_64 (ELF machine 0x${b[19]}${b[18]}); an x86_64 build is needed"
  [[ ${b[7]} == "00" || ${b[7]} == "03" ]] ||
    die "$path is not a Linux binary (ELF OS ABI 0x${b[7]})"
  [[ "${b[16]}${b[17]}" == "0200" || "${b[16]}${b[17]}" == "0300" ]] ||
    die "$path is not an executable (ELF type 0x${b[17]}${b[16]})"
}

[[ -d $bins ]] || die "$bins is not a directory. Build first: cargo build --release --locked -p omakaid -p omakai-cli"
for name in "${BINARIES[@]}"; do
  [[ -f $bins/$name ]] ||
    die "$bins/$name not found. Build first: cargo build --release --locked -p omakaid -p omakai-cli"
  check_elf "$bins/$name"
done

# --- the version ---------------------------------------------------------------

version=$(awk -F'"' '
  /^\[/ { inside = ($0 ~ /^\[workspace\.package\]/) }
  inside && /^version[[:space:]]*=/ { print $2; exit }
' "$root/Cargo.toml")
[[ -n $version ]] || die "could not read the version from $root/Cargo.toml"
[[ $version =~ ^[0-9A-Za-z.+~-]+$ ]] || die "unexpected version in $root/Cargo.toml: $version"

# --- the tar and checksum tools ------------------------------------------------

if tar --version 2>/dev/null | grep -q 'GNU tar'; then
  tar_owner=(--owner=0 --group=0 --numeric-owner)
elif tar --version 2>/dev/null | grep -q 'bsdtar'; then
  tar_owner=(--uid 0 --gid 0 --numeric-owner)
else
  die "GNU tar or bsdtar is needed"
fi

if command -v sha256sum >/dev/null 2>&1; then
  sha256() { sha256sum -- "$1" | cut -d' ' -f1; }
elif command -v shasum >/dev/null 2>&1; then
  sha256() { shasum -a 256 -- "$1" | cut -d' ' -f1; }
else
  die "sha256sum is needed"
fi

epoch="${SOURCE_DATE_EPOCH:-315532800}"
[[ $epoch =~ ^[0-9]+$ ]] || die "SOURCE_DATE_EPOCH must be a number of seconds, not: $epoch"
# touch -t takes a time, not seconds; GNU date reads @seconds, BSD date -r seconds.
stamp=$(date -u -d "@$epoch" +%Y%m%d%H%M.%S 2>/dev/null || date -u -r "$epoch" +%Y%m%d%H%M.%S) ||
  die "could not turn $epoch into a date"

# --- staging -------------------------------------------------------------------

stage=$(mktemp -d "${TMPDIR:-/tmp}/omakai-release.XXXXXX")
trap 'rm -rf -- "$stage"' EXIT

top="omakai-$version"
dest="$stage/$top"
mkdir -p "$dest/install"

for name in "${BINARIES[@]}"; do
  cp -- "$bins/$name" "$dest/$name"
done

if [[ -f $root/LICENSE ]]; then
  cp -- "$root/LICENSE" "$dest/LICENSE"
else
  echo "make-release.sh: warning: no LICENSE in $root; the tarball and the package will ship without a license file" >&2
fi

for dir in "${TREES[@]}"; do
  if [[ -d $root/$dir ]]; then
    cp -R -- "$root/$dir" "$dest/$dir"
  fi
done

excluded() {
  local entry="$1" skip
  for skip in "${INSTALL_EXCLUDE[@]}"; do
    [[ $entry == "$skip" ]] && return 0
  done
  return 1
}
for entry in "$root"/install/*; do
  [[ -e $entry ]] || continue
  excluded "$(basename -- "$entry")" || cp -R -- "$entry" "$dest/install/"
done

for required in skills shell-plugin/manifest.json shell-plugin/BarWidget.qml \
  shell-plugin/DesktopOverlay.qml shell-plugin/logo.svg install/install.sh \
  install/uninstall.sh install/omakai.service install/omarchy-menu.jsonc \
  install/hypr-bindings.lua; do
  [[ -e $dest/$required ]] || die "$required is missing from the checkout; the release would not install"
done

# Editor and Finder droppings, notes for coding agents (nothing a user's machine
# needs), and anything that is not a plain file or directory.
find "$dest" \( -name '.DS_Store' -o -name '*~' -o -name '.*.swp' -o -name 'AGENTS.md' \) -type f -exec rm -f -- {} +
odd=$(find "$dest" ! -type f ! -type d | head -n 5)
[[ -z $odd ]] || die "only plain files and directories can be packaged; found: $odd"

# Modes do not depend on the checkout's umask: what its owner can run is 755
# (git keeps that bit), everything else 644.
find "$dest" -type d -exec chmod 755 {} +
find "$dest" -type f -perm -100 -exec chmod 755 {} +
find "$dest" -type f ! -perm -100 -exec chmod 644 {} +
for name in "${BINARIES[@]}"; do
  chmod 755 "$dest/$name"
done
for script in install/install.sh install/uninstall.sh; do
  [[ -x $dest/$script ]] || die "$script is not executable in the checkout (chmod +x it)"
done

find "$dest" -exec env TZ=UTC touch -t "$stamp" {} +

# --- the archive ---------------------------------------------------------------

mkdir -p "$out"
out=$(cd -- "$out" && pwd)
archive="$out/omakai-$version-$ARCH-$OS.tar.gz"

(cd -- "$stage" && find "$top" | LC_ALL=C sort) >"$stage/files"
(cd -- "$stage" && LC_ALL=C tar -cf - --format=ustar "${tar_owner[@]}" --no-recursion -T files) | gzip -n -9 >"$archive.tmp"
mv -f -- "$archive.tmp" "$archive"

printf '%s  %s\n' "$(sha256 "$archive")" "$(basename -- "$archive")" >"$archive.sha256"

echo "$archive"
