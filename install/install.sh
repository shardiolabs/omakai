#!/bin/bash

# omarchy:summary=Install the Omakai assistant: daemon, CLI, bar widget, menu entry and keybinding
# omarchy:args=[--check|--now] [--from-dir <path>|--from-release <url>] [--bind <keys>|--no-bind] [--no-model|--with-keystone]
# omarchy:examples=install.sh | install.sh --check | install.sh --from-dir target/release
# omarchy:requires-sudo=true

# One command sets Omakai up for the user running it, the way Omarchy's own
# omarchy-install-ai-* commands do: run as the desktop user, never as root;
# sudo is only asked for by the package step. Running it again is safe: every
# step first looks at what is already there.
#
#   --now    install (the default)
#   --check  change nothing; say what is missing; exit 0 only when nothing is
#
# What it does, in order:
#   1. binaries and service unit: the AUR package omakai-bin, or with
#      --from-dir / --from-release a local build copied into ~/.local/bin, with
#      its skills and recipes under ~/.local/share/omakai/share and the unit in
#      ~/.config/systemd/user
#   2. systemctl --user enable --now omakai.service
#   3. the bar widget: copied to ~/.config/omarchy/plugins/omakai.assistant and
#      enabled through the shell (which puts it in shell.json's bar layout)
#   4. the Omakai entries in ~/.config/omarchy/extensions/omarchy-menu.jsonc
#   5. a window rule and a keybinding in ~/.config/hypr/bindings.lua
#   6. omakai doctor, then a model: omakai model to pick one where one can be
#      used, else the offer of omakai model setup, which sets up a local one
#      (Keystone, a llama.cpp engine, the model) and asks before each of its
#      steps
#
# Your files are never clobbered. A file this script edits (the menu, the
# Hyprland bindings, shell.json) only gains a marked block or one entry, and is
# first copied once to <file>.bak. A file it replaces that it did not write
# itself, or that changed since it wrote it, is copied to <file>.bak first as
# well. What was written is recorded in ~/.local/state/omakai/install so that
# uninstall.sh can take exactly that back.

set -euo pipefail

PLUGIN_ID="omakai.assistant"
PACKAGE="omakai-bin"
SERVICE="omakai.service"
DEFAULT_KEYS="SUPER + ALT + O"
STOP_KEYS="SUPER + ALT + ESCAPE"
CAPSULE_KEYS="SUPER + SHIFT + ALT + O"
MARK_BEGIN=">>> omakai >>>"
MARK_END="<<< omakai <<<"

CONFIG_HOME="${XDG_CONFIG_HOME:-$HOME/.config}"
DATA_HOME="${XDG_DATA_HOME:-$HOME/.local/share}"
STATE_HOME="${XDG_STATE_HOME:-$HOME/.local/state}"

BIN_DIR="$HOME/.local/bin"
UNIT_DIR="$CONFIG_HOME/systemd/user"
SHARE_DIR="$DATA_HOME/omakai/share"
STATE_DIR="$STATE_HOME/omakai/install"

# Omarchy and Hyprland read these fixed paths, whatever XDG_CONFIG_HOME says.
PLUGIN_DIR="$HOME/.config/omarchy/plugins/$PLUGIN_ID"
MENU_FILE="$HOME/.config/omarchy/extensions/omarchy-menu.jsonc"
DESKTOP_FILE="$DATA_HOME/applications/omakai.desktop"
ICON_FILE="$DATA_HOME/icons/hicolor/scalable/apps/omakai.svg"
SHELL_JSON="$HOME/.config/omarchy/shell.json"
HYPR_LUA="$HOME/.config/hypr/bindings.lua"
HYPR_CONF="$HOME/.config/hypr/bindings.conf"

MODE="now"
SOURCE="aur"
FROM_DIR=""
FROM_RELEASE=""
RELEASE_SHA256=""
KEYS="$DEFAULT_KEYS"
BIND="yes"
RUN_MODEL="yes"
WITH_KEYSTONE="no"

ASSETS=""
MISSING=0
MODEL_ROWS=""
BINARIES_CHANGED=0
WORK_DIR=""

usage() {
  cat <<USAGE
Usage: install.sh [--check|--now] [options]

Installs the Omakai assistant for the current user on systemd Linux (with optional
Omarchy desktop widget, menu and Hyprland keybinding integration). Run it as your
user, without sudo.

Modes:
  --now                 Install (the default). Safe to run again.
  --check               Change nothing. List what is missing; exit 1 if anything is.

Where the binaries come from:
  (default)             On Omarchy, the AUR package $PACKAGE via 'omarchy pkg aur add'
                        (or binaries beside this script in an unpacked release tarball).
  --from-dir <path>     A local build: <path> (or <path>/bin, <path>/target/release)
                        holds omakai and omakaid. skills/, recipes/ and
                        shell-plugin/ are taken from <path> or from the checkout
                        this script sits in.
  --from-release <url>  A release tarball (https URL or local file) with the same
                        layout as --from-dir.
  --sha256 <hex>        Refuse the release tarball unless it has this checksum.

Desktop:
  --bind <keys>         Keys that open the chat (default: "$DEFAULT_KEYS").
  --no-bind             Do not add a keybinding.
  --with-keystone       When no model can be used yet, run 'omakai model setup' without
                        offering it first. It still asks before each of its steps:
                        installing Keystone, building llama.cpp, downloading the model.
  --no-model            Skip choosing or setting up a model at the end.
USAGE
}

say() { printf '%s\n' "$*"; }
warn() { printf 'install.sh: %s\n' "$*" >&2; }
die() {
  printf 'install.sh: %s\n' "$*" >&2
  exit 1
}

have() { command -v "$1" >/dev/null 2>&1; }
checking() { [[ $MODE == "check" ]]; }

ok() { say "  ok       $*"; }
did() { say "  done     $*"; }
skipped() { say "  skipped  $*"; }
missing() {
  say "  missing  $*"
  MISSING=1
}

cleanup() {
  if [[ -n $WORK_DIR && -d $WORK_DIR ]]; then
    rm -rf -- "$WORK_DIR"
  fi
}
trap cleanup EXIT

work_dir() {
  if [[ -z $WORK_DIR ]]; then
    WORK_DIR=$(mktemp -d "${TMPDIR:-/tmp}/omakai-install.XXXXXX")
  fi
}

# --- the record of what was written -------------------------------------------
#
# created   <cksum>\t<path>   files this script wrote, with what it wrote
# replaced  <path>            files it replaced, whose original is <path>.bak
# edited    <path>            files it added a block or entry to; original in <path>.bak

checksum() { cksum <"$1" | tr -s ' \t' ' '; }

recorded_checksum() {
  [[ -f $STATE_DIR/created ]] || return 0
  awk -F'\t' -v p="$1" '$2 == p { print $1 }' "$STATE_DIR/created" | tail -n 1
}

record_created() {
  local path="$1" sum
  sum=$(checksum "$path")
  mkdir -p "$STATE_DIR"
  if [[ -f $STATE_DIR/created ]]; then
    awk -F'\t' -v p="$path" '$2 != p' "$STATE_DIR/created" >"$STATE_DIR/created.tmp"
    mv -f "$STATE_DIR/created.tmp" "$STATE_DIR/created"
  fi
  printf '%s\t%s\n' "$sum" "$path" >>"$STATE_DIR/created"
}

record_once() {
  local list="$STATE_DIR/$1" path="$2"
  mkdir -p "$STATE_DIR"
  if [[ -f $list ]] && grep -qxF -- "$path" "$list"; then
    return 0
  fi
  printf '%s\n' "$path" >>"$list"
}

# Keep the original of a file about to change, once. A .bak that is already
# there is somebody's earlier original and is never overwritten.
backup_once() {
  local path="$1" list="$2"
  [[ -e $path ]] || return 0
  if [[ -e $path.bak || -L $path.bak ]]; then
    return 0
  fi
  cp -p -- "$path" "$path.bak"
  record_once "$list" "$path"
}

# Install one file. Returns 0 when it wrote, 1 when the file was already right.
put_file() {
  local src="$1" dst="$2" mode="$3" ours current
  if [[ -f $dst ]] && cmp -s -- "$src" "$dst"; then
    return 1
  fi
  if [[ -e $dst || -L $dst ]]; then
    [[ -f $dst ]] || die "cannot replace $dst: it is not a regular file. Move it aside and run this again."
    ours=$(recorded_checksum "$dst")
    current=$(checksum "$dst")
    if [[ -z $ours || $ours != "$current" ]]; then
      backup_once "$dst" replaced
    fi
  fi
  mkdir -p -- "$(dirname -- "$dst")"
  cp -- "$src" "$dst.omakai-new"
  chmod "$mode" "$dst.omakai-new"
  mv -f -- "$dst.omakai-new" "$dst"
  record_created "$dst"
  return 0
}

tree_files() {
  (cd -- "$1" && find . -type f ! -name '.DS_Store' ! -path './.git/*' | sed 's|^\./||' | LC_ALL=C sort)
}

# Install a directory of files. Sets TREE_CHANGED to how many it wrote.
put_tree() {
  local src="$1" dst="$2" rel mode
  TREE_CHANGED=0
  while IFS= read -r rel; do
    mode=644
    [[ -x $src/$rel ]] && mode=755
    if put_file "$src/$rel" "$dst/$rel" "$mode"; then
      TREE_CHANGED=$((TREE_CHANGED + 1))
    fi
  done < <(tree_files "$src")
}

tree_matches() {
  local src="$1" dst="$2" rel
  while IFS= read -r rel; do
    [[ -f $dst/$rel ]] && cmp -s -- "$src/$rel" "$dst/$rel" || return 1
  done < <(tree_files "$src")
  return 0
}

# Replace an edited file's content, keeping its permissions and any symlink it
# is reached through (dotfile managers link these files).
write_edited() {
  local path="$1" content="$2"
  if [[ -f $path ]] && cmp -s -- "$content" "$path"; then
    return 1
  fi
  mkdir -p -- "$(dirname -- "$path")"
  if [[ -e $path ]]; then
    backup_once "$path" edited
    cat -- "$content" >"$path"
  else
    cat -- "$content" >"$path"
    record_created "$path"
  fi
  return 0
}

# --- marked blocks ---------------------------------------------------------------

has_block() {
  [[ -f $1 ]] && grep -qF -- "$MARK_BEGIN" "$1"
}

# A file's JSONC as plain JSON, by Omarchy's own rules (shell/plugins/menu
# MenuModel.js): whole-line // comments and trailing commas are dropped.
jsonc_to_json() {
  awk '
    /^[[:space:]]*\/\// { next }
    { text = text $0 "\n" }
    END {
      while (match(text, /,[[:space:]]*[}\]]/)) {
        text = substr(text, 1, RSTART - 1) substr(text, RSTART + 1)
      }
      printf "%s", text
    }
  ' "$1"
}

jsonc_is_object() {
  jsonc_to_json "$1" | jq -e 'type == "object"' >/dev/null 2>&1
}

# --- arguments ---------------------------------------------------------------------

parse_args() {
  while (($# > 0)); do
    case "$1" in
    --check) MODE="check" ;;
    --now) MODE="now" ;;
    --from-dir)
      [[ -n ${2:-} ]] || die "--from-dir needs a path"
      SOURCE="dir"
      FROM_DIR="$2"
      shift
      ;;
    --from-release)
      [[ -n ${2:-} ]] || die "--from-release needs a URL or a file"
      SOURCE="release"
      FROM_RELEASE="$2"
      shift
      ;;
    --sha256)
      [[ -n ${2:-} ]] || die "--sha256 needs a checksum"
      RELEASE_SHA256="$2"
      shift
      ;;
    --bind)
      [[ -n ${2:-} ]] || die "--bind needs keys, for example --bind \"SUPER + ALT + O\""
      KEYS="$2"
      shift
      ;;
    --no-bind) BIND="no" ;;
    --no-model) RUN_MODEL="no" ;;
    --with-keystone)
      WITH_KEYSTONE="yes"
      ;;
    -h | --help)
      usage
      exit 0
      ;;
    *) die "unknown option: $1 (see --help)" ;;
    esac
    shift
  done

  [[ $RUN_MODEL == "no" && $WITH_KEYSTONE == "yes" ]] && die "--no-model and --with-keystone contradict each other; pass one"

  # The keys end up inside a Lua string and a Hyprland config line.
  [[ $KEYS =~ ^[A-Za-z0-9_:\ +]+$ && $KEYS == *+* ]] || die "--bind takes key names joined by +, for example \"SUPER + ALT + O\""
  KEYS=$(printf '%s' "$KEYS" | sed -E 's/[[:space:]]*\+[[:space:]]*/ + /g; s/^[[:space:]]+//; s/[[:space:]]+$//')
}

# --- where things come from -----------------------------------------------------------

script_dir() {
  local source="${BASH_SOURCE[0]:-}"
  if [[ -n $source && -f $source ]]; then
    (cd -- "$(dirname -- "$source")" && pwd)
  fi
}

# The directory holding shell-plugin/ and install/: the local build, the
# checkout this script sits in, or what the package installed.
find_assets() {
  local here candidate
  here=$(script_dir)
  for candidate in "$FROM_DIR" "${here:+$here/..}" /usr/share/omakai; do
    if [[ -n $candidate && -f $candidate/shell-plugin/manifest.json && -f $candidate/install/omakai.service ]]; then
      ASSETS=$(cd -- "$candidate" && pwd)
      return 0
    fi
  done
  return 1
}

# skills/ and recipes/ sit beside the binaries or in the checkout.
find_beside() {
  local name="$1" here candidate
  here=$(script_dir)
  for candidate in "$FROM_DIR" "${here:+$here/..}"; do
    if [[ -n $candidate && -d $candidate/$name ]]; then
      (cd -- "$candidate/$name" && pwd)
      return 0
    fi
  done
  return 1
}

find_local_binaries() {
  local dir
  for dir in "$FROM_DIR" "$FROM_DIR/bin" "$FROM_DIR/target/release"; do
    if [[ -f $dir/omakai && -f $dir/omakaid ]]; then
      (cd -- "$dir" && pwd)
      return 0
    fi
  done
  return 1
}

fetch_release() {
  local archive top
  work_dir
  archive="$WORK_DIR/release.tar"
  if [[ -f $FROM_RELEASE ]]; then
    cp -- "$FROM_RELEASE" "$archive"
  else
    [[ $FROM_RELEASE == https://* ]] || die "--from-release takes an https:// URL or a local file"
    have curl || die "curl is needed to download $FROM_RELEASE"
    say "Downloading $FROM_RELEASE"
    curl -fL --proto '=https' --tlsv1.2 -o "$archive" -- "$FROM_RELEASE" ||
      die "could not download $FROM_RELEASE"
  fi
  if [[ -n $RELEASE_SHA256 ]]; then
    have sha256sum || die "sha256sum is needed to check --sha256"
    printf '%s  %s\n' "$RELEASE_SHA256" "$archive" | sha256sum -c - >/dev/null 2>&1 ||
      die "the release does not have the checksum given with --sha256; nothing was installed"
  fi
  mkdir -p "$WORK_DIR/release"
  tar -xf "$archive" -C "$WORK_DIR/release" || die "could not unpack the release"
  FROM_DIR="$WORK_DIR/release"
  # A tarball usually wraps everything in one top-level directory.
  if [[ ! -f $FROM_DIR/omakai && ! -d $FROM_DIR/bin ]]; then
    top=$(find "$FROM_DIR" -mindepth 1 -maxdepth 1 -type d | head -n 2)
    if [[ -n $top && $(printf '%s\n' "$top" | wc -l) -eq 1 ]]; then
      FROM_DIR="$top"
    fi
  fi
}

# omarchy-shell refuses to run without OMARCHY_PATH, which a login shell sets
# but an ssh command line may not.
find_omarchy() {
  local candidate
  if [[ -n ${OMARCHY_PATH:-} ]]; then
    return 0
  fi
  for candidate in "$HOME/.local/share/omarchy" /usr/share/omarchy; do
    if [[ -d $candidate/bin ]]; then
      export OMARCHY_PATH="$candidate"
      case ":$PATH:" in
      *":$candidate/bin:"*) ;;
      *) export PATH="$PATH:$candidate/bin" ;;
      esac
      return 0
    fi
  done
  return 0
}

omakai_bin() {
  if have "$1"; then
    command -v "$1"
  elif [[ -x $BIN_DIR/$1 ]]; then
    printf '%s\n' "$BIN_DIR/$1"
  else
    return 1
  fi
}

shell_up() {
  have omarchy-shell && omarchy-shell shell ping >/dev/null 2>&1
}

user_systemd() {
  have systemctl && systemctl --user show-environment >/dev/null 2>&1
}

is_headless() {
  [[ -z ${DISPLAY:-} && -z ${WAYLAND_DISPLAY:-} ]]
}

linger_user() {
  if [[ -n ${USER:-} ]]; then
    printf '%s' "$USER"
  elif id -un >/dev/null 2>&1; then
    id -un
  else
    printf '$USER'
  fi
}

# --- 1. binaries, skills, recipes, unit ------------------------------------------------

step_package() {
  say "Binaries"

  if checking; then
    if omakai_bin omakai >/dev/null && omakai_bin omakaid >/dev/null; then
      ok "omakai and omakaid are installed ($(omakai_bin omakaid))"
    else
      missing "omakai and omakaid are not installed"
    fi
    if [[ -f $UNIT_DIR/$SERVICE || -f /usr/lib/systemd/user/$SERVICE ]]; then
      ok "$SERVICE is installed"
    else
      missing "$SERVICE is not installed"
    fi
    return 0
  fi

  if [[ $SOURCE == "aur" ]]; then
    if have pacman && pacman -Q -- "$PACKAGE" >/dev/null 2>&1; then
      ok "$PACKAGE is installed"
      return 0
    fi
    say "  Installing $PACKAGE from the AUR (this may ask for your password)..."
    if have omarchy-pkg-aur-add; then
      omarchy-pkg-aur-add "$PACKAGE" || die "could not install $PACKAGE. Until it is published, install a local build with: install.sh --from-dir <path>"
    elif have omarchy; then
      omarchy pkg aur add "$PACKAGE" || die "could not install $PACKAGE. Until it is published, install a local build with: install.sh --from-dir <path>"
    else
      die "this is not an Omarchy system (no omarchy command), so $PACKAGE cannot be installed from AUR. Install a release tarball or local build with: install.sh --from-dir <path> (or --from-release <tarball-or-url>)"
    fi
    BINARIES_CHANGED=1
    did "$PACKAGE installed"
    return 0
  fi

  local bins name tree unit wrote=0
  bins=$(find_local_binaries) ||
    die "no omakai and omakaid found in $FROM_DIR (also looked in bin/ and target/release/). Build them with: cargo build --release -p omakai-cli -p omakaid"

  for name in omakai omakaid; do
    if put_file "$bins/$name" "$BIN_DIR/$name" 755; then
      wrote=1
      BINARIES_CHANGED=1
    fi
  done
  if ((wrote)); then did "omakai and omakaid copied to $BIN_DIR"; else ok "omakai and omakaid in $BIN_DIR are current"; fi

  # The daemon reads bundled skills and recipes from OMAKAI_SHARE_DIR, which
  # the unit below points here; your own stay in ~/.config/omakai.
  for name in skills recipes; do
    if tree=$(find_beside "$name"); then
      put_tree "$tree" "$SHARE_DIR/$name"
      if ((TREE_CHANGED)); then
        did "$name copied to $SHARE_DIR/$name ($TREE_CHANGED files)"
        BINARIES_CHANGED=1
      else
        ok "$name in $SHARE_DIR/$name are current"
      fi
    else
      skipped "no $name/ directory found to install"
    fi
  done

  work_dir
  unit="$WORK_DIR/$SERVICE"
  local unit_mode="graphical" stale_want="$UNIT_DIR/default.target.wants/$SERVICE"
  if ! have omarchy || is_headless; then
    unit_mode="default"
    stale_want="$UNIT_DIR/graphical-session.target.wants/$SERVICE"
  fi
  OMAKAI_BIN_PATH="$BIN_DIR/omakaid" OMAKAI_SHARE_PATH="$SHARE_DIR" OMAKAI_UNIT_MODE="$unit_mode" awk '
    function sd_escape(s) {
      gsub(/\\/, "\\\\", s)
      gsub(/"/, "\\\"", s)
      gsub(/%/, "%%", s)
      return s
    }
    ENVIRON["OMAKAI_UNIT_MODE"] == "default" && /^(After|PartOf)=graphical-session\.target$/ {
      next
    }
    ENVIRON["OMAKAI_UNIT_MODE"] == "default" && /^WantedBy=graphical-session\.target$/ {
      print "WantedBy=default.target"
      next
    }
    /^ExecStart=/ {
      print "ExecStart=\"" sd_escape(ENVIRON["OMAKAI_BIN_PATH"]) "\""
      print "Environment=\"OMAKAI_SHARE_DIR=" sd_escape(ENVIRON["OMAKAI_SHARE_PATH"]) "\""
      next
    }
    { print }
  ' "$ASSETS/install/$SERVICE" >"$unit"
  if put_file "$unit" "$UNIT_DIR/$SERVICE" 644; then
    BINARIES_CHANGED=1
    if [[ -L $stale_want ]]; then
      rm -f -- "$stale_want"
      rmdir -- "$(dirname -- "$stale_want")" 2>/dev/null || true
    fi
    did "$SERVICE written to $UNIT_DIR"
  else
    ok "$SERVICE in $UNIT_DIR is current"
  fi

  # A local install has no package to bring the uninstaller along.
  put_file "$ASSETS/install/uninstall.sh" "$SHARE_DIR/install/uninstall.sh" 755 || true

  case ":$PATH:" in
  *":$BIN_DIR:"*) ;;
  *) warn "$BIN_DIR is not on your PATH in this shell; open a new terminal, or add it, to run omakai" ;;
  esac
}

# --- 2. the user service ---------------------------------------------------------------

step_service() {
  say "Service"

  if ! user_systemd; then
    if checking; then
      missing "cannot reach the systemd user manager to check $SERVICE"
    else
      skipped "no systemd user manager in this session. Start Omakai later with: systemctl --user enable --now $SERVICE"
    fi
    if is_headless; then
      say "  note     headless session: keep user services active without a graphical login with: loginctl enable-linger $(linger_user)"
    fi
    return 0
  fi

  if checking; then
    if systemctl --user is-enabled --quiet "$SERVICE" 2>/dev/null; then ok "$SERVICE is enabled"; else missing "$SERVICE is not enabled"; fi
    if systemctl --user is-active --quiet "$SERVICE" 2>/dev/null; then ok "$SERVICE is running"; else missing "$SERVICE is not running"; fi
    if is_headless; then
      say "  note     headless session: keep user services active after logout with: loginctl enable-linger $(linger_user)"
    fi
    return 0
  fi

  systemctl --user daemon-reload
  if systemctl --user is-active --quiet "$SERVICE" 2>/dev/null; then
    if ((BINARIES_CHANGED)); then
      systemctl --user restart "$SERVICE"
      did "$SERVICE restarted on the new files"
    else
      ok "$SERVICE is running"
    fi
    systemctl --user enable --quiet "$SERVICE" 2>/dev/null || true
  elif systemctl --user enable --now --quiet "$SERVICE"; then
    did "$SERVICE enabled and started"
  else
    warn "$SERVICE did not start. See why with: journalctl --user -u $SERVICE -n 50"
  fi
  if is_headless; then
    say "  note     headless session: keep user services active after logout with: loginctl enable-linger $(linger_user)"
  fi
}

# --- 3. the bar widget ---------------------------------------------------------------------

plugin_enabled() {
  if shell_up; then
    omarchy-shell shell listPlugins 2>/dev/null |
      jq -e --arg id "$PLUGIN_ID" 'any(.[]; .id == $id and .enabled == true)' >/dev/null 2>&1
  else
    [[ -f $SHELL_JSON ]] &&
      jq -e --arg id "$PLUGIN_ID" '[.. | objects | select(.id? == $id)] | length > 0' "$SHELL_JSON" >/dev/null 2>&1
  fi
}

# With no shell to ask, add the widget to the bar layout by hand, the way the
# shell would: one entry in bar.layout.right. A user without a shell.json runs
# on Omarchy's defaults, so start from those.
enable_plugin_in_file() {
  local base="$SHELL_JSON" defaults="${OMARCHY_PATH:-}/config/omarchy/shell.json" next
  if [[ ! -f $base ]]; then
    base="$defaults"
  fi
  if [[ ! -f $base ]] || ! jq -e '.bar.layout | type == "object"' "$base" >/dev/null 2>&1; then
    skipped "the shell is not running and no bar layout was found. Put the widget on the bar later with: omarchy plugin enable $PLUGIN_ID"
    return 0
  fi
  work_dir
  next="$WORK_DIR/shell.json"
  jq --arg id "$PLUGIN_ID" '.bar.layout.right = ((.bar.layout.right // []) + [{id: $id}])' "$base" >"$next"
  write_edited "$SHELL_JSON" "$next" || true
  did "widget added to the bar layout in $SHELL_JSON (the shell was not running)"
}

step_plugin() {
  say "Bar widget"

  if ! have omarchy; then
    skipped "this is not an Omarchy desktop (no omarchy command)"
    return 0
  fi
  have jq || die "jq is needed to set up the bar widget"

  if checking; then
    if [[ ! -f $PLUGIN_DIR/manifest.json || ! -f $PLUGIN_DIR/BarWidget.qml || ! -f $PLUGIN_DIR/DesktopOverlay.qml || ! -f $PLUGIN_DIR/logo.svg ]]; then
      missing "the widget is not fully installed in $PLUGIN_DIR"
    elif [[ -n $ASSETS ]] && ! tree_matches "$ASSETS/shell-plugin" "$PLUGIN_DIR"; then
      missing "the widget in $PLUGIN_DIR is not the current version"
    else
      ok "the widget is in $PLUGIN_DIR"
    fi
    if plugin_enabled; then ok "the widget is on the bar"; else missing "the widget is not on the bar"; fi
    return 0
  fi

  local plugin_file
  for plugin_file in manifest.json BarWidget.qml DesktopOverlay.qml logo.svg; do
    [[ -f $ASSETS/shell-plugin/$plugin_file ]] ||
      die "missing $ASSETS/shell-plugin/$plugin_file; cannot install the bar widget"
  done

  if have omarchy-plugin-validate; then
    omarchy-plugin-validate "$ASSETS/shell-plugin" || die "the widget in $ASSETS/shell-plugin failed Omarchy's plugin validation; nothing was changed"
  fi

  put_tree "$ASSETS/shell-plugin" "$PLUGIN_DIR"
  if ((TREE_CHANGED)); then did "widget copied to $PLUGIN_DIR"; else ok "the widget in $PLUGIN_DIR is current"; fi

  if plugin_enabled; then
    ok "the widget is on the bar"
    # A running shell keeps the widget it already loaded (seen on Omarchy 4.5: neither a
    # rescan nor disable/enable picks up changed QML), so an update needs a shell restart.
    if ((TREE_CHANGED)) && shell_up; then
      if have omarchy-restart-shell && omarchy-restart-shell >/dev/null 2>&1; then
        did "restarted the Omarchy shell so the bar shows the updated widget"
      else
        warn "the bar still shows the old widget. Load the new one with: omarchy restart shell"
      fi
    fi
    return 0
  fi

  if ! shell_up; then
    enable_plugin_in_file
    return 0
  fi

  # The shell writes shell.json itself; keep the original first.
  backup_once "$SHELL_JSON" edited
  omarchy-shell shell rescanPlugins >/dev/null 2>&1 || true
  local attempt known=0
  for attempt in 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20; do
    if omarchy-shell shell listPlugins 2>/dev/null | jq -e --arg id "$PLUGIN_ID" 'any(.[]; .id == $id)' >/dev/null 2>&1; then
      known=1
      break
    fi
    sleep 0.1
  done
  if ((known)) && omarchy plugin enable "$PLUGIN_ID"; then
    did "widget enabled on the bar (move it by dragging, or with: omarchy bar move $PLUGIN_ID --section <section>)"
  else
    warn "the shell did not pick the widget up. Enable it later with: omarchy plugin enable $PLUGIN_ID"
  fi
}

# --- 4. the menu entry ------------------------------------------------------------------------

# The entry lines of the snippet, wrapped in markers. The first carries a
# leading comma when the entry before the block does not end in one, so no line
# of yours has to change.
menu_block() {
  local need_comma="$1" first=1 line
  printf '  // %s added by the Omakai installer; uninstall.sh removes this block\n' "$MARK_BEGIN"
  while IFS= read -r line; do
    if ((first)) && [[ $need_comma == "yes" ]]; then
      printf '  ,%s\n' "${line#"${line%%[![:space:]]*}"}"
    else
      printf '%s\n' "$line"
    fi
    first=0
  done < <(grep -E '^[[:space:]]*"omakai' "$ASSETS/install/omarchy-menu.jsonc")
  printf '  // %s\n' "$MARK_END"
}

step_menu() {
  say "Menu entry"

  if ! have omarchy; then
    skipped "this is not an Omarchy desktop (no omarchy command)"
    return 0
  fi

  if has_block "$MENU_FILE"; then
    ok "the Omakai entries are in $MENU_FILE"
    return 0
  fi
  if [[ -f $MENU_FILE ]] && jsonc_to_json "$MENU_FILE" | jq -e 'type == "object" and has("omakai")' >/dev/null 2>&1; then
    ok "$MENU_FILE already has an \"omakai\" entry of your own; left as it is"
    return 0
  fi
  if checking; then
    missing "the Omakai entries are not in $MENU_FILE"
    return 0
  fi

  local next close_line last_line need_comma="no"
  work_dir
  next="$WORK_DIR/omarchy-menu.jsonc"

  if [[ ! -f $MENU_FILE ]] || ! grep -q '[^[:space:]]' "$MENU_FILE"; then
    {
      printf '{\n'
      menu_block no
      printf '}\n'
    } >"$next"
  else
    if ! jsonc_is_object "$MENU_FILE"; then
      warn "$MENU_FILE does not parse as a menu, so it was left alone. Fix it, or add the entries from $ASSETS/install/omarchy-menu.jsonc by hand."
      return 0
    fi
    # The closing brace has to sit on a line of its own to insert before it.
    close_line=$(awk '/^[[:space:]]*}[[:space:]]*$/ { n = NR } END { print n + 0 }' "$MENU_FILE")
    if ((close_line == 0)); then
      warn "could not find the closing brace of $MENU_FILE on a line of its own. Add the entries from $ASSETS/install/omarchy-menu.jsonc by hand."
      return 0
    fi
    last_line=$(awk -v stop="$close_line" '
      NR >= stop { exit }
      /^[[:space:]]*$/ || /^[[:space:]]*\/\// { next }
      { last = $0 }
      END { print last }
    ' "$MENU_FILE")
    if [[ ! $last_line =~ [\{,][[:space:]]*$ ]]; then
      need_comma="yes"
    fi
    {
      awk -v stop="$close_line" 'NR < stop' "$MENU_FILE"
      menu_block "$need_comma"
      awk -v stop="$close_line" 'NR >= stop' "$MENU_FILE"
    } >"$next"
  fi

  if ! jsonc_to_json "$next" | jq -e 'type == "object" and has("omakai.chat")' >/dev/null 2>&1; then
    warn "adding the entries would not leave $MENU_FILE a valid menu, so it was left alone. Add the entries from $ASSETS/install/omarchy-menu.jsonc by hand."
    return 0
  fi
  write_edited "$MENU_FILE" "$next" || true
  did "Omakai added to the Omarchy menu ($MENU_FILE)"
}

step_desktop_entry() {
  say "App launcher entry"

  if ! have omarchy; then
    skipped "this is not an Omarchy desktop (no omarchy command)"
    return 0
  fi

  local omakai_cmd omakai_exec entry icon_changed=0 desktop_changed=0
  omakai_cmd=$(omakai_bin omakai 2>/dev/null) || omakai_cmd="$BIN_DIR/omakai"
  # Desktop Entry Exec= quoting for paths that may contain spaces or quotes.
  omakai_exec=$(printf '%s' "$omakai_cmd" | sed 's/\\/\\\\/g; s/"/\\"/g')

  work_dir
  entry="$WORK_DIR/omakai.desktop"
  cat >"$entry" <<DESKTOP
[Desktop Entry]
Version=1.0
Name=Omakai
Comment=Local-first desktop assistant
Exec=omarchy-launch-or-focus-tui --app-id=org.omakai.chat "$omakai_exec"
Icon=omakai
StartupWMClass=org.omakai.chat
Terminal=false
Type=Application
Categories=Utility;
Keywords=assistant;ai;chat;omakai;
DESKTOP

  if checking; then
    if [[ -f $DESKTOP_FILE ]] && cmp -s -- "$entry" "$DESKTOP_FILE"; then
      ok "the app launcher entry is in $DESKTOP_FILE"
    else
      missing "the app launcher entry is missing or outdated in $DESKTOP_FILE"
    fi
    if [[ -n $ASSETS ]]; then
      if [[ -f $ICON_FILE ]] && cmp -s -- "$ASSETS/shell-plugin/logo.svg" "$ICON_FILE"; then
        ok "the app icon is in $ICON_FILE"
      else
        missing "the app icon is missing or outdated in $ICON_FILE"
      fi
    elif [[ -f $ICON_FILE ]]; then
      ok "the app icon is in $ICON_FILE"
    else
      missing "the app icon is not in $ICON_FILE"
    fi
    return 0
  fi

  if put_file "$ASSETS/shell-plugin/logo.svg" "$ICON_FILE" 644; then icon_changed=1; fi
  if put_file "$entry" "$DESKTOP_FILE" 644; then desktop_changed=1; fi
  if ((icon_changed || desktop_changed)); then
    if have update-desktop-database; then
      update-desktop-database "$DATA_HOME/applications" >/dev/null 2>&1 || true
    fi
    did "Omakai added to the app launcher ($DESKTOP_FILE)"
  else
    ok "the app launcher entry in $DESKTOP_FILE is current"
  fi
}

# --- 5. window rule and keybinding ----------------------------------------------------------------

# Hyprland's modifier mask for "SUPER + ALT + O", and the key itself.
keys_modmask() {
  local mask=0 part rest="$1"
  while [[ $rest == *+* ]]; do
    part="${rest%%+*}"
    rest="${rest#*+}"
    part="${part// /}"
    case "$(printf '%s' "$part" | tr '[:lower:]' '[:upper:]')" in
    SHIFT) mask=$((mask | 1)) ;;
    CTRL | CONTROL) mask=$((mask | 4)) ;;
    ALT) mask=$((mask | 8)) ;;
    SUPER | MOD | WIN) mask=$((mask | 64)) ;;
    esac
  done
  printf '%s\n' "$mask"
}

keys_key() {
  local key="${1##*+}"
  printf '%s' "${key// /}" | tr '[:upper:]' '[:lower:]'
}

keys_equal() {
  [[ $(keys_modmask "$1") == "$(keys_modmask "$2")" && $(keys_key "$1") == "$(keys_key "$2")" ]]
}

# Whether something is already bound to these keys. Unknown without a running
# Hyprland, in which case the binding is added and Hyprland keeps both.
keys_taken() {
  local binds
  have hyprctl && have jq || return 1
  binds=$(hyprctl -j binds 2>/dev/null) || return 1
  jq -e --argjson mask "$(keys_modmask "$1")" --arg key "$(keys_key "$1")" \
    'any(.[]; .modmask == $mask and ((.key // "") | ascii_downcase) == $key)' <<<"$binds" >/dev/null 2>&1
}

# Format a legacy hyprlang bindd line from "MOD + MOD + KEY".
hypr_conf_bind() {
  local keys="$1" label="$2" cmd="$3" mods key
  mods=$(printf '%s' "${keys% + *}" | sed 's/ *+ */ /g')
  key="${keys##*+ }"
  printf 'bindd = %s, %s, %s, exec, %s\n' "$mods" "$key" "$label" "$cmd"
}

# Lines inside the Omakai marker block (excluding the marker lines themselves).
hypr_block_lines() {
  awk -v begin="$MARK_BEGIN" -v end="$MARK_END" '
    index($0, begin) { inside = 1; next }
    inside && index($0, end) { inside = 0; next }
    inside { print }
  ' "$1"
}

# What the emergency stop binding runs: omakai by its full path, as the unit's
# ExecStart names omakaid. Hyprland runs a binding with the PATH it was started
# with, which often has no ~/.local/bin, and the stop must work all the same.
# A path that would need quoting inside the binding is not written there: the
# plain name is used, as before.
stop_command() {
  local bin=""
  if [[ $SOURCE != "aur" && -x $BIN_DIR/omakai ]]; then
    bin="$BIN_DIR/omakai"
  elif [[ -x /usr/bin/omakai ]]; then
    bin="/usr/bin/omakai"
  elif [[ -x $BIN_DIR/omakai ]]; then
    bin="$BIN_DIR/omakai"
  fi
  if [[ $bin =~ ^/[A-Za-z0-9_./+@-]+$ ]]; then
    printf '%s stop\n' "$bin"
  else
    printf 'omakai stop\n'
  fi
}

# One binding line in the format matching target ("--" for bindings.lua, "#" for bindings.conf).
hypr_binding_line() {
  local comment="$1" kind="$2" line stop
  stop=$(stop_command)
  if [[ $comment == "--" ]]; then
    case "$kind" in
    chat)
      if [[ -n $ASSETS && -f $ASSETS/install/hypr-bindings.lua ]]; then
        # The quote keeps this to the binding: the file's own comment names @KEYS@ too.
        grep -F -- '"@KEYS@"' "$ASSETS/install/hypr-bindings.lua" | sed "s/@KEYS@/$KEYS/"
      else
        printf 'pcall(function() o.bind("%s", "Omakai", "omarchy-launch-or-focus-tui --app-id=org.omakai.chat omakai") end)\n' "$KEYS"
      fi
      ;;
    stop)
      if [[ -n $ASSETS && -f $ASSETS/install/hypr-bindings.lua ]]; then
        line=$(grep -F -- '"@OMAKAI@ stop"' "$ASSETS/install/hypr-bindings.lua")
        printf '%s\n' "${line//@OMAKAI@ stop/$stop}"
      else
        printf 'pcall(function() o.bind("%s", "Omakai emergency stop", "%s") end)\n' "$STOP_KEYS" "$stop"
      fi
      ;;
    capsule)
      if [[ -n $ASSETS && -f $ASSETS/install/hypr-bindings.lua ]]; then
        grep -F -- '"omarchy-shell omakai capsule"' "$ASSETS/install/hypr-bindings.lua"
      else
        printf 'pcall(function() o.bind("%s", "Omakai capsule", "omarchy-shell omakai capsule") end)\n' "$CAPSULE_KEYS"
      fi
      ;;
    esac
  else
    case "$kind" in
    chat) hypr_conf_bind "$KEYS" "Omakai" "omarchy-launch-or-focus-tui --app-id=org.omakai.chat omakai" ;;
    stop) hypr_conf_bind "$STOP_KEYS" "Omakai emergency stop" "$stop" ;;
    capsule) hypr_conf_bind "$CAPSULE_KEYS" "Omakai capsule" "omarchy-shell omakai capsule" ;;
    esac
  fi
}

step_keybinding() {
  say "Window rule and keybinding"

  local target="" comment="" next stop_cmd
  stop_cmd=$(stop_command)
  if [[ -f $HYPR_LUA ]]; then
    target="$HYPR_LUA"
    comment="--"
  elif [[ -f $HYPR_CONF ]]; then
    target="$HYPR_CONF"
    comment="#"
  elif ! have omarchy; then
    skipped "no Hyprland bindings file (~/.config/hypr/bindings.lua or bindings.conf) found"
    return 0
  else
    if checking; then
      missing "no ~/.config/hypr/bindings.lua to add the keybinding to"
    else
      skipped "no ~/.config/hypr/bindings.lua (or bindings.conf) found. Bind a key yourself to: omarchy-launch-or-focus-tui --app-id=org.omakai.chat omakai"
    fi
    return 0
  fi

  if has_block "$target"; then
    # Bring Omakai's own window rules and default emergency-stop / capsule bindings up
    # to date inside the marker block, while keeping the user's chat binding and any
    # custom stop or capsule keys untouched. A stop binding that runs plain "omakai"
    # (what earlier installers wrote) keeps its keys and gets the full path.
    local block have_rules="" want_rules="" update_rules=0
    local has_old_stop=0 has_stop=0 has_plain_stop=0 stop_action="keep" stop_line=""
    local has_old_capsule=0 has_capsule=0 capsule_action="keep" capsule_line=""
    block=$(hypr_block_lines "$target")

    if [[ $comment == "--" && -n $ASSETS && -f $ASSETS/install/hypr-bindings.lua ]]; then
      have_rules=$(printf '%s\n' "$block" | grep -F -- 'o.window("^org\\.omakai\\.' || true)
      want_rules=$(grep -F -- 'o.window("^org\\.omakai\\.' "$ASSETS/install/hypr-bindings.lua" || true)
      if [[ -n $have_rules && -n $want_rules && $have_rules != "$want_rules" ]]; then
        update_rules=1
      fi
    fi

    # Read from a here-string, not a pipe: with pipefail a grep -q that stops
    # reading early could fail the pipe and a binding that is there would be missed.
    if [[ $comment == "--" ]]; then
      grep -Eq 'o\.bind\("SUPER[[:space:]]*\+[[:space:]]*ESCAPE".*["/]omakai stop"' <<<"$block" && has_old_stop=1
      grep -Eq '["/]omakai stop"' <<<"$block" && has_stop=1
      grep -qF -- '"omakai stop"' <<<"$block" && has_plain_stop=1
      grep -Eq 'o\.bind\("SUPER[[:space:]]*\+[[:space:]]*SHIFT[[:space:]]*\+[[:space:]]*SPACE".*"omarchy-shell omakai capsule"' <<<"$block" && has_old_capsule=1
      grep -qF -- '"omarchy-shell omakai capsule"' <<<"$block" && has_capsule=1
    else
      grep -Eq '^[[:space:]]*bindd?[[:space:]]*=[[:space:]]*SUPER[[:space:]]*,[[:space:]]*ESCAPE[[:space:]]*,.*omakai stop' <<<"$block" && has_old_stop=1
      grep -Eq 'omakai stop([[:space:]]|$)' <<<"$block" && has_stop=1
      grep -Eq 'exec,[[:space:]]*omakai stop[[:space:]]*$' <<<"$block" && has_plain_stop=1
      grep -Eq '^[[:space:]]*bindd?[[:space:]]*=[[:space:]]*SUPER[[:space:]]+SHIFT[[:space:]]*,[[:space:]]*SPACE[[:space:]]*,.*omarchy-shell omakai capsule' <<<"$block" && has_old_capsule=1
      grep -Eq 'omarchy-shell omakai capsule([[:space:]]|$)' <<<"$block" && has_capsule=1
    fi

    if ((has_old_stop)); then
      if [[ $BIND == "yes" ]] && ! keys_taken "$STOP_KEYS"; then
        stop_action="replace"
      else
        stop_action="remove"
        if ! checking && [[ $BIND == "yes" ]]; then
          warn "$STOP_KEYS is already bound, so the old colliding SUPER + ESCAPE stop binding was removed from $target. Bind a key yourself to: $stop_cmd"
        fi
      fi
    elif ((!has_stop)) && [[ $BIND == "yes" ]]; then
      if keys_taken "$STOP_KEYS"; then
        if ! checking; then
          warn "$STOP_KEYS is already bound, so the emergency stop keybinding was not added to $target. Bind a key yourself to: $stop_cmd"
        fi
      else
        stop_action="append"
      fi
    elif ((has_plain_stop)) && [[ $stop_cmd != "omakai stop" ]]; then
      stop_action="repath"
    fi

    if ((has_old_capsule)); then
      if [[ $BIND == "yes" ]] && ! keys_taken "$CAPSULE_KEYS"; then
        capsule_action="replace"
      else
        capsule_action="remove"
        if ! checking && [[ $BIND == "yes" ]]; then
          warn "$CAPSULE_KEYS is already bound, so the old colliding SUPER + SHIFT + SPACE capsule binding was removed from $target. Bind a key yourself to: omarchy-shell omakai capsule"
        fi
      fi
    elif ((!has_capsule)) && [[ $BIND == "yes" ]]; then
      if keys_taken "$CAPSULE_KEYS"; then
        if ! checking; then
          warn "$CAPSULE_KEYS is already bound, so the capsule keybinding was not added to $target. Bind a key yourself to: omarchy-shell omakai capsule"
        fi
      else
        capsule_action="append"
      fi
    fi

    if ((update_rules == 0)) && [[ $stop_action == "keep" && $capsule_action == "keep" ]]; then
      ok "the Omakai block is in $target (edit the keys there)"
      return 0
    fi

    if checking; then
      if ((update_rules)); then
        missing "the Omakai window rules in $target are out of date"
      fi
      if [[ $stop_action == "repath" ]]; then
        missing "the emergency stop keybinding in $target runs omakai without its path, which Hyprland may not find"
      fi
      if ((has_old_stop || has_old_capsule)); then
        missing "the Omakai keybindings in $target use colliding defaults and need updating"
      elif [[ $stop_action == "append" || $capsule_action == "append" ]]; then
        missing "the Omakai block in $target is missing the emergency stop or capsule keybinding"
      fi
      return 0
    fi

    if [[ $stop_action == "replace" || $stop_action == "append" ]]; then
      stop_line=$(hypr_binding_line "$comment" stop)
    fi
    if [[ $capsule_action == "replace" || $capsule_action == "append" ]]; then
      capsule_line=$(hypr_binding_line "$comment" capsule)
    fi

    work_dir
    next="$WORK_DIR/bindings"
    MARK_B="$MARK_BEGIN" \
      MARK_E="$MARK_END" \
      COMMENT="$comment" \
      UPDATE_RULES="$update_rules" \
      WANT_RULES="$want_rules" \
      STOP_ACTION="$stop_action" \
      STOP_LINE="$stop_line" \
      STOP_CMD="$stop_cmd" \
      CAPSULE_ACTION="$capsule_action" \
      CAPSULE_LINE="$capsule_line" \
      awk '
        BEGIN {
          begin = ENVIRON["MARK_B"]
          end = ENVIRON["MARK_E"]
          comment = ENVIRON["COMMENT"]
          update_rules = ENVIRON["UPDATE_RULES"]
          want_rules = ENVIRON["WANT_RULES"]
          stop_action = ENVIRON["STOP_ACTION"]
          stop_line = ENVIRON["STOP_LINE"]
          stop_cmd = ENVIRON["STOP_CMD"]
          capsule_action = ENVIRON["CAPSULE_ACTION"]
          capsule_line = ENVIRON["CAPSULE_LINE"]
          inside = 0
          rules_done = 0
        }
        index($0, begin) { inside = 1; print; next }
        inside && index($0, end) {
          if (stop_action == "append" && stop_line != "") print stop_line
          if (capsule_action == "append" && capsule_line != "") print capsule_line
          inside = 0
          print
          next
        }
        inside {
          if (update_rules == "1" && index($0, "o.window(\"^org\\\\.omakai\\\\.")) {
            if (!rules_done) { print want_rules; rules_done = 1 }
            next
          }
          if (stop_action == "replace" || stop_action == "remove") {
            if ((comment == "--" && $0 ~ /o\.bind\("SUPER[ \t]*\+[ \t]*ESCAPE".*["\/]omakai stop"/) ||
                (comment == "#" && $0 ~ /^[ \t]*bindd?[ \t]*=[ \t]*SUPER[ \t]*,[ \t]*ESCAPE[ \t]*,.*omakai stop/)) {
              if (stop_action == "replace" && stop_line != "") print stop_line
              next
            }
          }
          if (stop_action == "repath") {
            # stop_cmd holds no "&" or "\\" (stop_command allows neither), so it is safe as a replacement.
            if (comment == "--") sub(/"omakai stop"/, "\"" stop_cmd "\"")
            else sub(/exec,[ \t]*omakai stop[ \t]*$/, "exec, " stop_cmd)
          }
          if (capsule_action == "replace" || capsule_action == "remove") {
            if ((comment == "--" && $0 ~ /o\.bind\("SUPER[ \t]*\+[ \t]*SHIFT[ \t]*\+[ \t]*SPACE".*"omarchy-shell omakai capsule"/) ||
                (comment == "#" && $0 ~ /^[ \t]*bindd?[ \t]*=[ \t]*SUPER[ \t]+SHIFT[ \t]*,[ \t]*SPACE[ \t]*,.*omarchy-shell omakai capsule/)) {
              if (capsule_action == "replace" && capsule_line != "") print capsule_line
              next
            }
          }
        }
        { print }
      ' "$target" >"$next"
    write_edited "$target" "$next" || true
    have hyprctl && hyprctl reload >/dev/null 2>&1 || true
    did "Omakai block updated in $target"
    return 0
  fi
  if checking; then
    missing "the Omakai window rule and keybinding are not in $target"
    return 0
  fi

  local with_chat="$BIND" with_stop="$BIND" with_capsule="$BIND"
  if [[ $with_chat == "yes" ]] && keys_taken "$KEYS"; then
    warn "$KEYS is already bound, so the chat keybinding was not added. Pick other keys with: install.sh --bind \"SUPER + CTRL + ALT + O\""
    with_chat="no"
  fi
  if [[ $with_stop == "yes" ]]; then
    if [[ $with_chat == "yes" ]] && keys_equal "$KEYS" "$STOP_KEYS"; then
      warn "$STOP_KEYS matches your --bind chat keybinding, so the emergency stop keybinding was not added. Bind another key yourself in $target to: $stop_cmd"
      with_stop="no"
    elif keys_taken "$STOP_KEYS"; then
      warn "$STOP_KEYS is already bound, so the emergency stop keybinding was not added. Bind a key yourself in $target to: $stop_cmd"
      with_stop="no"
    fi
  fi
  if [[ $with_capsule == "yes" ]]; then
    if [[ $with_chat == "yes" ]] && keys_equal "$KEYS" "$CAPSULE_KEYS"; then
      warn "$CAPSULE_KEYS matches your --bind chat keybinding, so the capsule keybinding was not added. Bind another key yourself in $target to: omarchy-shell omakai capsule"
      with_capsule="no"
    elif keys_taken "$CAPSULE_KEYS"; then
      warn "$CAPSULE_KEYS is already bound, so the capsule keybinding was not added. Bind a key yourself in $target to: omarchy-shell omakai capsule"
      with_capsule="no"
    fi
  fi

  work_dir
  next="$WORK_DIR/bindings"
  {
    cat -- "$target"
    # Start the block on a line of its own.
    if [[ -n $(tail -c 1 -- "$target") ]]; then
      printf '\n'
    fi
    printf '\n%s %s added by the Omakai installer; uninstall.sh removes this block\n' "$comment" "$MARK_BEGIN"
    if [[ $comment == "--" ]]; then
      grep -F -- 'o.window("^org\\.omakai\\.' "$ASSETS/install/hypr-bindings.lua"
    fi
    if [[ $with_chat == "yes" ]]; then
      hypr_binding_line "$comment" chat
    fi
    if [[ $with_stop == "yes" ]]; then
      hypr_binding_line "$comment" stop
    fi
    if [[ $with_capsule == "yes" ]]; then
      hypr_binding_line "$comment" capsule
    fi
    printf '%s %s\n' "$comment" "$MARK_END"
  } >"$next"

  write_edited "$target" "$next" || true
  local added=()
  [[ $with_chat == "yes" ]] && added+=("$KEYS (chat)")
  [[ $with_stop == "yes" ]] && added+=("$STOP_KEYS (stop)")
  [[ $with_capsule == "yes" ]] && added+=("$CAPSULE_KEYS (capsule)")
  if ((${#added[@]} > 0)); then
    local joined
    joined=$(printf '%s, ' "${added[@]}")
    did "keybindings added to $target: ${joined%, }"
  elif [[ $comment == "--" ]]; then
    did "window rule added to $target, without keybindings"
  else
    skipped "no keybindings added to $target"
  fi
}

# --- 6. first run ------------------------------------------------------------------------------------

# --- the Omarchy Agents panel ------------------------------------------------------------------

# A line for Omakai in Omarchy's own Agents bar panel. The work is in agents-panel/apply.sh;
# its remove.sh is kept beside uninstall.sh so the uninstaller can undo it.
step_agents_panel() {
  local apply="$ASSETS/install/agents-panel/apply.sh"
  [[ -f $apply ]] || return 0
  if ! have omarchy; then
    say "Agents panel"
    skipped "this is not an Omarchy desktop (no omarchy command)"
    return 0
  fi
  if checking; then
    bash "$apply" --check || MISSING=1
    return 0
  fi
  if [[ $SOURCE == "dir" ]]; then
    put_file "$ASSETS/install/agents-panel/remove.sh" "$SHARE_DIR/install/agents-panel/remove.sh" 755 || true
  fi
  bash "$apply" || warn "Omakai could not be added to the Agents panel; everything else is unaffected"
}

# Whether a model can be used, as 'omakai model setup --check' sees it. It prints
# one row per step and changes nothing. 0: a model answers. 1: something is
# missing. Anything else: this omakai is older than the command.
model_check() {
  local code=0
  MODEL_ROWS=$("$1" model setup --check 2>/dev/null) || code=$?
  return "$code"
}

# The model, for --check: what 'omakai model setup --check' reports.
step_model_check() {
  local omakai code=0
  [[ $RUN_MODEL == "no" ]] && return 0
  # Without the binary the first step has said what is missing.
  omakai=$(omakai_bin omakai) || return 0
  say "Model"
  model_check "$omakai" || code=$?
  case "$code" in
  0) ok "a model can be used" ;;
  1)
    missing "no model can be used yet. Set one up with: omakai model setup"
    printf '%s\n' "$MODEL_ROWS" | sed -n -e '/^ok  /s/^/           /p' -e '/^--  /s/^/           /p'
    ;;
  *) missing "this omakai has no 'model setup'; update it by running install.sh without --check" ;;
  esac
}

step_first_run() {
  local omakai
  if checking; then
    step_model_check
    return 0
  fi
  omakai=$(omakai_bin omakai) || return 0

  # Give a daemon that was just started a moment to open its socket.
  local attempt
  for attempt in 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20 21 22 23 24 25; do
    "$omakai" status >/dev/null 2>&1 && break
    sleep 0.2
  done

  say ""
  say "Checking the installation (omakai doctor)"
  "$omakai" doctor || warn "omakai doctor reported problems; see above"

  if [[ $RUN_MODEL == "no" ]]; then
    return 0
  fi
  # Under 'curl | bash' stdin is the script, so questions and the picker read the terminal.
  local terminal="no" code=0 answer=""
  if [[ -t 1 ]] && (: </dev/tty) 2>/dev/null; then
    terminal="yes"
  fi
  model_check "$omakai" || code=$?
  say ""
  if ((code != 1)); then
    # A model answers already (or this omakai cannot say): choosing one is all there is to do.
    if [[ $terminal == "yes" ]]; then
      say "Choose a model (omakai model)"
      "$omakai" model </dev/tty || warn "no model was started. Pick one later with: omakai model"
    else
      say "Pick and start a model with: omakai model"
    fi
    return 0
  fi

  say "No model can be used yet."
  if [[ $terminal == "no" ]]; then
    # Nobody to ask: say what is missing, change nothing.
    printf '%s\n' "$MODEL_ROWS" | sed -n -e '/^ok  /s/^/  /p' -e '/^--  /s/^/  /p'
    say "Set up a local model with: omakai model setup"
    say "Or use a model you already have: omakai model"
    return 0
  fi
  if [[ $WITH_KEYSTONE == "no" ]]; then
    say "Omakai can set up a local one: Keystone, a llama.cpp engine and the model"
    say "for this machine. It asks before each step, and installs nothing where no"
    say "model fits."
    printf 'Set one up now (omakai model setup)? [Y/n] '
    read -r answer </dev/tty || answer="n"
    case "$answer" in
    "" | y | Y | yes | Yes | YES) ;;
    *)
      say "Set one up later with: omakai model setup"
      say "Or use a model you already have: omakai model"
      return 0
      ;;
    esac
  fi
  "$omakai" model setup </dev/tty || warn "no model is running yet. Go on later with: omakai model setup"
}

main() {
  parse_args "$@"

  if ((EUID == 0)); then
    echo "Run this command as your user, without sudo." >&2
    exit 1
  fi

  find_omarchy

  # Unpacked release tarballs carry omakai and omakaid beside install/install.sh;
  # use them automatically when AUR/Omarchy is absent.
  if [[ $SOURCE == "aur" ]] && ! checking && ! have omarchy; then
    local here
    here=$(script_dir)
    if [[ -n $here && -f $here/../omakai && -f $here/../omakaid ]]; then
      SOURCE="dir"
      FROM_DIR=$(cd -- "$here/.." && pwd)
    fi
  fi

  if [[ $SOURCE == "release" ]] && ! checking; then
    fetch_release
    SOURCE="dir"
  fi
  if [[ $SOURCE == "dir" ]]; then
    [[ -d $FROM_DIR ]] || die "--from-dir: $FROM_DIR is not a directory"
    FROM_DIR=$(cd -- "$FROM_DIR" && pwd)
  fi

  if checking; then
    find_assets || true
    step_package
  else
    # A local build brings its own files; the package brings them with it.
    if [[ $SOURCE == "dir" ]]; then
      find_assets || die "could not find shell-plugin/ and install/ beside this script or in $FROM_DIR"
    fi
    step_package
    find_assets || die "could not find Omakai's shell-plugin/ and install/ files (looked beside this script and in /usr/share/omakai)"
  fi

  step_service
  step_plugin
  step_menu
  step_desktop_entry
  step_keybinding
  step_agents_panel
  step_first_run

  if checking; then
    if ((MISSING)); then
      say ""
      say "Omakai is not fully installed. Run install.sh without --check to finish."
      exit 1
    fi
    say ""
    say "Omakai is installed."
    exit 0
  fi

  say ""
  if have omarchy; then
    say "Omakai is installed. Click the samurai in the bar, or run: omakai"
  else
    say "Omakai is installed. Start a chat with: omakai"
  fi
  if is_headless; then
    say "Keep the user service active without an open login session: loginctl enable-linger $(linger_user)"
  fi
  local undo="$ASSETS/install/uninstall.sh"
  if [[ -f $SHARE_DIR/install/uninstall.sh ]]; then
    undo="$SHARE_DIR/install/uninstall.sh"
  fi
  say "To undo all of this: $undo"
}

# Run only once the whole script has arrived, so a download cut short does nothing.
main "$@"
