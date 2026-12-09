#!/bin/bash

# Install Omakai with one line:
#
#   curl -fsSL https://raw.githubusercontent.com/alvaroinckot/omakai/main/install/get.sh | bash
#
# It fetches the latest release, checks its checksum and runs the install.sh
# inside it. When there is no release for this machine it builds from source
# instead, which needs git and cargo. Options after `bash -s --` go to
# install.sh, for example:
#
#   curl -fsSL .../install/get.sh | bash -s -- --no-bind
#
# Environment:
#   OMAKAI_REPO         owner/name on GitHub (default: alvaroinckot/omakai)
#   OMAKAI_VERSION      a release to install, such as 0.1.0 (default: the latest)
#   OMAKAI_FROM_SOURCE  1 to build from source even when a release exists
#   OMAKAI_REF          branch or tag to build from source (default: main)
#   OMAKAI_GIT_URL      where to clone from (default: the GitHub repository)

set -euo pipefail

REPO="${OMAKAI_REPO:-alvaroinckot/omakai}"
GIT_URL="${OMAKAI_GIT_URL:-https://github.com/$REPO}"
REF="${OMAKAI_REF:-main}"

say() { printf '%s\n' "$*"; }
die() {
  printf 'omakai: %s\n' "$*" >&2
  exit 1
}
have() { command -v "$1" >/dev/null 2>&1; }

# The newest release's version, or nothing when there is none. GitHub redirects
# releases/latest to releases/tag/v<version>.
latest_version() {
  local url
  url=$(curl -fsSLI --proto '=https' --tlsv1.2 -o /dev/null -w '%{url_effective}' "https://github.com/$REPO/releases/latest" 2>/dev/null) || return 0
  case "$url" in
  */releases/tag/v*) printf '%s' "${url##*/releases/tag/v}" ;;
  esac
}

from_release() {
  local version="${1#v}" work="$2" name base expected actual
  if [[ ! $version =~ ^[0-9]+(\.[0-9]+)*(-[A-Za-z0-9.-]+)?(\+[A-Za-z0-9.-]+)?$ ]]; then
    [[ -z ${OMAKAI_VERSION:-} ]] && return 1
    die "invalid Omakai version '$1'; expected a version like 0.2.0"
  fi
  have sha256sum || die "installing a release needs sha256sum"
  have tar || die "installing a release needs tar"
  name="omakai-$version-x86_64-linux.tar.gz"
  base="https://github.com/$REPO/releases/download/v$version"
  say "Downloading Omakai $version"
  curl -fL --proto '=https' --tlsv1.2 -o "$work/$name" "$base/$name" || return 1
  curl -fsSL --proto '=https' --tlsv1.2 -o "$work/$name.sha256" "$base/$name.sha256" || return 1
  expected=$(awk '{ print $1; exit }' "$work/$name.sha256")
  actual=$(sha256sum "$work/$name" | awk '{ print $1 }')
  [[ -n $expected && $expected == "$actual" ]] ||
    die "the download does not match its checksum; nothing was installed. Try again, or build from source with OMAKAI_FROM_SOURCE=1"
  mkdir -p "$work/release"
  tar -xzf "$work/$name" -C "$work/release"
  local dir="$work/release/omakai-$version"
  [[ -x $dir/install/install.sh ]] || die "the release has no install/install.sh; build from source with OMAKAI_FROM_SOURCE=1"
  bash "$dir/install/install.sh" --from-dir "$dir" "${ARGS[@]}"
}

from_source() {
  local work="$1" target
  have git || die "building from source needs git. Install it with: sudo pacman -S git"
  have cargo || die "building from source needs Rust. Install it with: sudo pacman -S rust"
  say "Building Omakai from source ($GIT_URL, $REF). This takes a few minutes."
  git clone --quiet --depth 1 --branch "$REF" "$GIT_URL" "$work/src" ||
    die "could not clone $GIT_URL at $REF"
  (cd "$work/src" && cargo build --release --locked -p omakaid -p omakai-cli) ||
    die "the build failed; nothing was installed"
  target="${CARGO_TARGET_DIR:-$work/src/target}"
  bash "$work/src/install/install.sh" --from-dir "$target/release" "${ARGS[@]}"
}

# Everything runs from here, so a download cut short runs nothing.
main() {
  ARGS=("$@")
  ((EUID != 0)) || die "run this as your desktop user, without sudo"
  [[ $(uname -s) == Linux ]] || die "Omakai runs on Linux with the Omarchy desktop"
  have curl || die "curl is needed. Install it with: sudo pacman -S curl"

  # Global, so the cleanup still sees it once main has returned.
  WORK=$(mktemp -d)
  trap 'rm -rf "$WORK"' EXIT
  local work="$WORK" version=""

  if [[ ${OMAKAI_FROM_SOURCE:-} != 1 && $(uname -m) == x86_64 ]]; then
    version="${OMAKAI_VERSION:-$(latest_version)}"
  fi
  if [[ -n $version ]]; then
    from_release "$version" "$work" && return 0
    [[ -z ${OMAKAI_VERSION:-} ]] || die "could not download release $version of $REPO"
    say "Could not download release $version; building from source instead."
  fi
  from_source "$work"
}

main "$@"
