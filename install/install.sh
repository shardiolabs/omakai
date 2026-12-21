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
#      (Keystone, formerly CapyCTL, a llama.cpp engine, the model) and asks
#      before each of its steps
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
WITH_CAPYCTL="no"
WITH_KEYSTONE_FLAG=""

ASSETS=""
MISSING=0
MODEL_ROWS=""
BINARIES_CHANGED=0
WORK_DIR=""

usage() {
  cat <<USAGE
Usage: install.sh [--check|--now] [options]

Installs the Omakai assistant for the current user. Run it as your desktop
user, without sudo.

Modes:
  --now                 Install (the default). Safe to run again.
  --check               Change nothing. List what is missing; exit 1 if anything is.

Where the binaries come from:
  (default)             The AUR package $PACKAGE, through 'omarchy pkg aur add'.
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
                        offering it first (also accepted as --with-capyctl). It still
                        asks before each of its steps: installing Keystone (formerly
                        CapyCTL), building llama.cpp, downloading the model.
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
    --with-keystone | --with-capyctl)
      WITH_CAPYCTL="yes"
      WITH_KEYSTONE_FLAG="$1"
      ;;
    -h | --help)
      usage
      exit 0
      ;;
    *) die "unknown option: $1 (see --help)" ;;
    esac
    shift
  done

  [[ $RUN_MODEL == "no" && $WITH_CAPYCTL == "yes" ]] && die "--no-model and $WITH_KEYSTONE_FLAG contradict each other; pass one"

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
      die "this is not an Omarchy system (no omarchy command), so $PACKAGE cannot be installed. Install a local build with: install.sh --from-dir <path>"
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
  OMAKAI_BIN_PATH="$BIN_DIR/omakaid" OMAKAI_SHARE_PATH="$SHARE_DIR" awk '
    function sd_escape(s) {
      gsub(/\\/, "\\\\", s)
      gsub(/"/, "\\\"", s)
      gsub(/%/, "%%", s)
      return s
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
    return 0
  fi

  if checking; then
    if systemctl --user is-enabled --quiet "$SERVICE" 2>/dev/null; then ok "$SERVICE is enabled"; else missing "$SERVICE is not enabled"; fi
    if systemctl --user is-active --quiet "$SERVICE" 2>/dev/null; then ok "$SERVICE is running"; else missing "$SERVICE is not running"; fi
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
    if checking; then
      missing "this is not an Omarchy desktop (no omarchy command), so there is no bar to add the widget to"
    else
      skipped "this is not an Omarchy desktop (no omarchy command)"
    fi
    return 0
  fi
  have jq || die "jq is needed to set up the bar widget"

  if checking; then
    if [[ ! -f $PLUGIN_DIR/manifest.json ]]; then
      missing "the widget is not in $PLUGIN_DIR"
    elif [[ -n $ASSETS ]] && ! tree_matches "$ASSETS/shell-plugin" "$PLUGIN_DIR"; then
      missing "the widget in $PLUGIN_DIR is not the current version"
    else
      ok "the widget is in $PLUGIN_DIR"
    fi
    if plugin_enabled; then ok "the widget is on the bar"; else missing "the widget is not on the bar"; fi
    return 0
  fi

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
    if checking; then missing "this is not an Omarchy desktop, so there is no menu to extend"; else skipped "this is not an Omarchy desktop (no omarchy command)"; fi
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

# Whether something is already bound to these keys. Unknown without a running
# Hyprland, in which case the binding is added and Hyprland keeps both.
keys_taken() {
  local binds
  have hyprctl && have jq || return 1
  binds=$(hyprctl -j binds 2>/dev/null) || return 1
  jq -e --argjson mask "$(keys_modmask "$1")" --arg key "$(keys_key "$1")" \
    'any(.[]; .modmask == $mask and ((.key // "") | ascii_downcase) == $key)' <<<"$binds" >/dev/null 2>&1
}

step_keybinding() {
  say "Window rule and keybinding"

  local target="" comment="" next with_bind="$BIND"
  if [[ -f $HYPR_LUA ]]; then
    target="$HYPR_LUA"
    comment="--"
  elif [[ -f $HYPR_CONF ]]; then
    target="$HYPR_CONF"
    comment="#"
  else
    if checking; then
      missing "no ~/.config/hypr/bindings.lua to add the keybinding to"
    else
      skipped "no ~/.config/hypr/bindings.lua (or bindings.conf) found. Bind a key yourself to: omarchy-launch-or-focus-tui --app-id=org.omakai.chat omakai"
    fi
    return 0
  fi

  if has_block "$target"; then
    # The window rules are the installer's, the keybinding line is yours. Earlier releases
    # wrote rules that did not float the windows (a tag Omarchy reads before this file loads,
    # then several effects in one rule), so bring those lines up to date and leave the rest.
    local have_rules want_rules
    if [[ $comment == "--" ]]; then
      have_rules=$(grep -F -- 'o.window("^org\\.omakai\\.' "$target" || true)
      want_rules=$(grep -F -- 'o.window("^org\\.omakai\\.' "$ASSETS/install/hypr-bindings.lua" || true)
      if [[ -n $have_rules && -n $want_rules && $have_rules != "$want_rules" ]]; then
        if checking; then
          missing "the Omakai window rules in $target are out of date"
          return 0
        fi
        work_dir
        next="$WORK_DIR/bindings"
        NEW="$want_rules" awk 'index($0, "o.window(\"^org\\\\.omakai\\\\.") { if (!done) { print ENVIRON["NEW"]; done = 1 } next } { print }' "$target" >"$next"
        write_edited "$target" "$next" || true
        have hyprctl && hyprctl reload >/dev/null 2>&1 || true
        did "window rules updated in $target so Omakai's windows float"
        return 0
      fi
    fi
    ok "the Omakai block is in $target (edit the keys there)"
    return 0
  fi
  if checking; then
    missing "the Omakai window rule and keybinding are not in $target"
    return 0
  fi

  if [[ $with_bind == "yes" ]] && keys_taken "$KEYS"; then
    warn "$KEYS is already bound, so no keybinding was added. Pick other keys with: install.sh --bind \"SUPER + CTRL + ALT + O\""
    with_bind="no"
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
      if [[ $with_bind == "yes" ]]; then
        grep -E '^pcall' "$ASSETS/install/hypr-bindings.lua" | sed "s/@KEYS@/$KEYS/"
      else
        grep -E '^pcall' "$ASSETS/install/hypr-bindings.lua" | grep -v '@KEYS@'
      fi
    elif [[ $with_bind == "yes" ]]; then
      # The older hyprlang config: mods, then the key.
      printf 'bindd = %s, %s, Omakai, exec, omarchy-launch-or-focus-tui --app-id=org.omakai.chat omakai\n' \
        "$(printf '%s' "${KEYS% + *}" | sed 's/ *+ */ /g')" "${KEYS##*+ }"
    fi
    printf '%s %s\n' "$comment" "$MARK_END"
  } >"$next"

  write_edited "$target" "$next" || true
  if [[ $with_bind == "yes" ]]; then
    did "$KEYS opens the Omakai chat ($target)"
  else
    did "window rule added to $target, without a keybinding"
  fi
}

# --- 6. first run ------------------------------------------------------------------------------------

# --- the Omarchy Agents panel ------------------------------------------------------------------

# A line for Omakai in Omarchy's own Agents bar panel. The work is in agents-panel/apply.sh;
# its remove.sh is kept beside uninstall.sh so the uninstaller can undo it.
step_agents_panel() {
  local apply="$ASSETS/install/agents-panel/apply.sh"
  [[ -f $apply ]] || return 0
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
  if [[ $WITH_CAPYCTL == "no" ]]; then
    say "Omakai can set up a local one: Keystone (formerly CapyCTL), a llama.cpp engine"
    say "and the model for this machine. It asks before each step, and installs nothing"
    say "where no model fits."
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
    echo "Run this command as your desktop user, without sudo." >&2
    exit 1
  fi

  find_omarchy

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
  say "Omakai is installed. Click the samurai in the bar, or run: omakai"
  local undo="$ASSETS/install/uninstall.sh"
  if [[ -f $SHARE_DIR/install/uninstall.sh ]]; then
    undo="$SHARE_DIR/install/uninstall.sh"
  fi
  say "To undo all of this: $undo"
}

# Run only once the whole script has arrived, so a download cut short does nothing.
main "$@"
