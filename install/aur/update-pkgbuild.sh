#!/bin/bash

# Fill install/aur/PKGBUILD in for one release and write the pair the AUR
# wants, PKGBUILD and .SRCINFO, into a directory.
#
#   install/aur/update-pkgbuild.sh <version> <sha256 | tarball | .sha256 file>
#                                   [--pkgrel <n>] [--repo <owner/name>] [--out <dir>]
#
#   install/aur/update-pkgbuild.sh 0.2.0 dist/omakai-0.2.0-x86_64-linux.tar.gz --out dist/aur
#
# Sets pkgver, pkgrel and sha256sums, and with --repo the GitHub repository
# (_repo) the tarball is downloaded from; everything else is taken from the
# PKGBUILD in this directory as it is. --out defaults to this directory, which
# rewrites the PKGBUILD in place. .SRCINFO comes from makepkg --printsrcinfo,
# so it is only written on a machine that has makepkg, and not as root (makepkg
# refuses to run as root).

set -euo pipefail

here=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
template="$here/PKGBUILD"

die() {
  echo "update-pkgbuild.sh: $*" >&2
  exit 1
}

version=""
checksum=""
pkgrel="1"
repo=""
out="$here"
while (($# > 0)); do
  case "$1" in
  --pkgrel)
    [[ -n ${2:-} ]] || die "--pkgrel needs a number"
    pkgrel="$2"
    shift
    ;;
  --repo)
    [[ -n ${2:-} ]] || die "--repo needs owner/name"
    repo="$2"
    shift
    ;;
  --out)
    [[ -n ${2:-} ]] || die "--out needs a directory"
    out="$2"
    shift
    ;;
  -h | --help)
    sed -n '3,17p' "${BASH_SOURCE[0]}" | sed 's/^# \{0,1\}//'
    exit 0
    ;;
  -*) die "unknown option: $1 (see --help)" ;;
  *)
    if [[ -z $version ]]; then
      version="$1"
    elif [[ -z $checksum ]]; then
      checksum="$1"
    else
      die "too many arguments (see --help)"
    fi
    ;;
  esac
  shift
done

[[ -n $version && -n $checksum ]] || die "usage: update-pkgbuild.sh <version> <sha256 | tarball | .sha256 file> [--pkgrel <n>] [--repo <owner/name>] [--out <dir>]"
version="${version#v}"
# pacman's pkgver cannot hold a hyphen, so a pre-release like 0.2.0-rc.1 has no package.
[[ $version =~ ^[0-9]+(\.[0-9]+)*$ ]] || die "the version must be numbers and dots (for example 0.2.0), not: $version"
[[ $pkgrel =~ ^[1-9][0-9]*$ ]] || die "--pkgrel must be a positive number, not: $pkgrel"
[[ -z $repo || $repo =~ ^[A-Za-z0-9._-]+/[A-Za-z0-9._-]+$ ]] || die "--repo takes owner/name, not: $repo"

if [[ -f $checksum ]]; then
  if [[ $checksum == *.sha256 ]]; then
    checksum=$(awk 'NR == 1 { print $1 }' "$checksum")
  elif command -v sha256sum >/dev/null 2>&1; then
    checksum=$(sha256sum -- "$checksum" | cut -d' ' -f1)
  else
    checksum=$(shasum -a 256 -- "$checksum" | cut -d' ' -f1)
  fi
fi
[[ $checksum =~ ^[0-9a-f]{64}$ ]] || die "not a sha256 checksum, a tarball or a .sha256 file: $checksum"

[[ -f $template ]] || die "$template not found"
for field in _repo pkgver pkgrel sha256sums; do
  [[ $(grep -c "^$field=" "$template") -eq 1 ]] || die "$template must have exactly one $field= line"
done

mkdir -p "$out"
out=$(cd -- "$out" && pwd)
next="$out/PKGBUILD.new"
awk -v ver="$version" -v rel="$pkgrel" -v sum="$checksum" -v repo="$repo" '
  /^_repo=/ && repo != "" { print "_repo=\"" repo "\""; next }
  /^pkgver=/ { print "pkgver=" ver; next }
  /^pkgrel=/ { print "pkgrel=" rel; next }
  /^sha256sums=/ { print "sha256sums=(\x27" sum "\x27)"; next }
  { print }
' "$template" >"$next"
grep -q "^sha256sums=('$checksum')\$" "$next" || die "could not set sha256sums"
if grep -q 'SKIP' <(grep '^sha256sums=' "$next"); then
  die "the PKGBUILD still has a SKIP checksum"
fi
mv -f -- "$next" "$out/PKGBUILD"
echo "$out/PKGBUILD"

if ! command -v makepkg >/dev/null 2>&1; then
  echo "update-pkgbuild.sh: no makepkg here, so .SRCINFO was not written. On Arch: cd $out && makepkg --printsrcinfo > .SRCINFO" >&2
elif ((EUID == 0)); then
  echo "update-pkgbuild.sh: makepkg does not run as root, so .SRCINFO was not written. As a user: cd $out && makepkg --printsrcinfo > .SRCINFO" >&2
else
  (cd -- "$out" && makepkg --printsrcinfo >.SRCINFO.new && mv -f .SRCINFO.new .SRCINFO)
  echo "$out/.SRCINFO"
fi
