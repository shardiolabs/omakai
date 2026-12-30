#!/bin/bash

# Install Omakai with one line:
#
#   curl -fsSL https://labs.shardio.ai/omakai/install.sh | bash
#
# It fetches the latest release, checks its checksum and runs the install.sh
# inside it. When there is no release for this machine, or the release cannot
# be downloaded or unpacked, it builds from source instead, which needs git and
# cargo. Two things stop it instead, and no source build follows either:
#
#   - a download that does not match its checksum, which is never unpacked;
#   - a release whose install.sh has started and failed, which ends with that
#     exit code.
#
# Options after `bash -s --` go to install.sh (`--from-source` forces a source
# build here before calling install.sh), for example:
#
#   curl -fsSL .../install/get.sh | bash -s -- --no-bind
#   curl -fsSL .../install/get.sh | bash -s -- --from-source --no-model
#
# Environment:
#   OMAKAI_REPO         owner/name on GitHub (default: shardiolabs/omakai)
#   OMAKAI_VERSION      a release to install, such as 0.1.0 (default: the latest)
#   OMAKAI_FROM_SOURCE  1 to build from source even when a release exists
#   OMAKAI_REF          branch or tag to build from source (default: main)
#   OMAKAI_GIT_URL      where to clone from (default: the GitHub repository)

set -euo pipefail

REPO="${OMAKAI_REPO:-shardiolabs/omakai}"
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

# Download a release, check it and unpack it. On success RELEASE_DIR is the
# unpacked tree. On failure it returns 1 with the reason in FETCH_WHY, and
# nothing of the download has been run: that is when a source build is the next
# thing to try. A download that does not match its checksum is not such a
# failure: it stops everything here, because a release that is not the one
# published is a reason to look, not to carry on another way. install.sh is not
# run here, so that its failure is never taken for a failed download.
release_arch() {
  case "$(uname -m)" in
  x86_64 | amd64) printf 'x86_64' ;;
  aarch64 | arm64) printf 'aarch64' ;;
  *) return 1 ;;
  esac
}

pkg_hint() {
  local pkg="$1"
  if have pacman; then
    printf 'Install it with: sudo pacman -S %s' "$pkg"
  else
    printf 'Install %s with your system package manager' "$pkg"
  fi
}

fetch_release() {
  local version="${1#v}" work="$2" arch="$3" name base expected actual
  if [[ ! $version =~ ^[0-9]+(\.[0-9]+)*(-[A-Za-z0-9.-]+)?(\+[A-Za-z0-9.-]+)?$ ]]; then
    [[ -z ${OMAKAI_VERSION:-} ]] || die "invalid Omakai version '$1'; expected a version like 0.2.0"
    FETCH_WHY="the latest release has a version that cannot be used ('$1')"
    return 1
  fi
  have sha256sum || die "installing a release needs sha256sum"
  have tar || die "installing a release needs tar"
  name="omakai-$version-$arch-linux.tar.gz"
  base="https://github.com/$REPO/releases/download/v$version"
  if [[ $arch != x86_64 ]]; then
    FETCH_WHY="no prebuilt $arch Linux tarball for Omakai $version (prebuilt Linux tarballs are currently published for x86_64 only)"
    curl -fsSL --proto '=https' --tlsv1.2 -o "$work/$name" "$base/$name" || return 1
  else
    say "Downloading Omakai $version"
    FETCH_WHY="could not download release $version of $REPO"
    curl -fL --proto '=https' --tlsv1.2 -o "$work/$name" "$base/$name" || return 1
  fi
  curl -fsSL --proto '=https' --tlsv1.2 -o "$work/$name.sha256" "$base/$name.sha256" || return 1
  expected=$(awk '{ print $1; exit }' "$work/$name.sha256")
  actual=$(sha256sum "$work/$name" | awk '{ print $1 }')
  if [[ -z $expected || $expected != "$actual" ]]; then
    die "$name does not match its checksum (expected ${expected:-none}, got $actual), so it was not unpacked and nothing was installed. Try again, or build from source with --from-source (or OMAKAI_FROM_SOURCE=1)"
  fi
  mkdir -p "$work/release"
  if ! tar -xzf "$work/$name" -C "$work/release"; then
    FETCH_WHY="release $version could not be unpacked"
    return 1
  fi
  RELEASE_DIR="$work/release/omakai-$version"
  if [[ ! -x $RELEASE_DIR/install/install.sh ]]; then
    FETCH_WHY="release $version has no install/install.sh"
    return 1
  fi
}

from_source() {
  local work="$1" target
  have git || die "building from source needs git. $(pkg_hint git)"
  have cargo || die "building from source needs Rust 1.90+. $(pkg_hint rust)"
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
  local from_source_flag="${OMAKAI_FROM_SOURCE:-}" arg
  ARGS=()
  for arg in "$@"; do
    if [[ $arg == "--from-source" ]]; then
      from_source_flag=1
    else
      ARGS+=("$arg")
    fi
  done
  ((EUID != 0)) || die "run this as your user, without sudo"
  [[ $(uname -s) == Linux ]] || die "this installer runs on Linux"
  have curl || die "curl is needed. $(pkg_hint curl)"

  # Global, so the cleanup still sees it once main has returned.
  WORK=$(mktemp -d)
  trap 'rm -rf "$WORK"' EXIT
  local work="$WORK" version="" arch="" machine
  machine=$(uname -m)
  RELEASE_DIR=""
  FETCH_WHY=""

  if [[ $from_source_flag != 1 ]]; then
    if arch=$(release_arch); then
      version="${OMAKAI_VERSION:-$(latest_version)}"
    elif [[ -n ${OMAKAI_VERSION:-} ]]; then
      die "prebuilt Linux tarballs are currently published for x86_64 only (this machine is $machine); pass --from-source (or set OMAKAI_FROM_SOURCE=1 OMAKAI_REF=v${OMAKAI_VERSION#v}) to build from source"
    else
      printf 'omakai: prebuilt Linux tarballs are currently published for x86_64 only (this machine is %s); building from source instead (--from-source).\n' "$machine" >&2
    fi
  fi
  if [[ -n $version && -n $arch ]]; then
    if fetch_release "$version" "$work" "$arch"; then
      # The release is here and checked. What its install.sh says is the
      # answer: a failure is reported with its exit code, not hidden behind a
      # source build that would run the same steps again.
      local code=0
      bash "$RELEASE_DIR/install/install.sh" --from-dir "$RELEASE_DIR" "${ARGS[@]}" || code=$?
      return "$code"
    fi
    # A release asked for by version is that release or nothing.
    if [[ -n ${OMAKAI_VERSION:-} ]]; then
      if [[ $arch != x86_64 ]]; then
        die "$FETCH_WHY; nothing was installed. Pass --from-source (or set OMAKAI_FROM_SOURCE=1 OMAKAI_REF=v${OMAKAI_VERSION#v}) to build from source"
      fi
      die "$FETCH_WHY; nothing was installed. Try again, or build from source with --from-source (or OMAKAI_FROM_SOURCE=1)"
    fi
    if [[ $arch != x86_64 ]] && ! have cargo; then
      die "$FETCH_WHY, and cargo is not installed to build from source. $(pkg_hint rust), then re-run with --from-source"
    fi
    printf 'omakai: %s; building from source instead (--from-source).\n' "$FETCH_WHY" >&2
  elif [[ $from_source_flag != 1 && -n $arch && $arch != x86_64 ]]; then
    if ! have cargo; then
      die "prebuilt Linux tarballs are currently published for x86_64 only (this machine is $arch), and cargo is not installed to build from source. $(pkg_hint rust), then re-run with --from-source"
    fi
    printf 'omakai: prebuilt Linux tarballs are currently published for x86_64 only (this machine is %s); building from source instead (--from-source).\n' "$arch" >&2
  fi
  from_source "$work"
}

main "$@"
