#!/bin/bash

# omarchy:summary=Remove the Omakai assistant and undo what its installer changed
# omarchy:args=[--purge]
# omarchy:examples=uninstall.sh | uninstall.sh --purge

# Takes back what install.sh did for the user running it, using the record in
# ~/.local/state/omakai/install:
#
#   - the bar widget is disabled and its plugin folder removed
#   - the marked Omakai blocks leave the Omarchy menu file and the Hyprland
#     bindings; nothing else in those files is touched
#   - the user service is stopped and disabled
#   - what 'omakai sudo setup' put on the machine (the root helper and its
#     sudoers rules) is removed with 'omakai sudo remove' while omakai is still
#     there; when that cannot run, the command to remove them by hand is printed
#   - files install.sh wrote (a --from-dir install's binaries, skills, recipes
#     and unit) are removed, and any original it kept as <file>.bak is put back
#
# A <file>.bak beside an edited file is deleted when the file is byte for byte
# what it was before the install; otherwise it stays, and the script says so.
# A file that changed since install.sh wrote it is left where it is.
#
# Your own Omakai data (configuration, sessions, Spaces and their artifacts,
# downloaded recipes, the llama.cpp build) is kept unless --purge is given. The
# omakai-bin package, if installed, is yours to remove: omarchy pkg drop omakai-bin.

set -euo pipefail

PLUGIN_ID="omakai.assistant"
PACKAGE="omakai-bin"
SERVICE="omakai.service"
MARK_BEGIN=">>> omakai >>>"
MARK_END="<<< omakai <<<"

CONFIG_HOME="${XDG_CONFIG_HOME:-$HOME/.config}"
DATA_HOME="${XDG_DATA_HOME:-$HOME/.local/share}"
STATE_HOME="${XDG_STATE_HOME:-$HOME/.local/state}"

UNIT_DIR="$CONFIG_HOME/systemd/user"
STATE_DIR="$STATE_HOME/omakai/install"

PLUGIN_DIR="$HOME/.config/omarchy/plugins/$PLUGIN_ID"
MENU_FILE="$HOME/.config/omarchy/extensions/omarchy-menu.jsonc"
SHELL_JSON="$HOME/.config/omarchy/shell.json"
HYPR_LUA="$HOME/.config/hypr/bindings.lua"
HYPR_CONF="$HOME/.config/hypr/bindings.conf"

# What 'omakai sudo setup' installs as root (crates/omakai-cli/assets/root-setup.sh).
ROOT_HELPER="/usr/local/lib/omakai/omakai-root"
ROOT_MARK="/usr/local/lib/omakai/full-update"
ROOT_RULES=(
  /etc/sudoers.d/omakai-root
  /etc/sudoers.d/zz-omakai-update-window
  /etc/sudoers.d/zz-omakai-all
)

PURGE="no"
WORK_DIR=""
ROOT_LEFT=0

say() { printf '%s\n' "$*"; }
warn() { printf 'uninstall.sh: %s\n' "$*" >&2; }
die() {
  printf 'uninstall.sh: %s\n' "$*" >&2
  exit 1
}
have() { command -v "$1" >/dev/null 2>&1; }

cleanup() {
  if [[ -n $WORK_DIR && -d $WORK_DIR ]]; then
    rm -rf -- "$WORK_DIR"
  fi
}
trap cleanup EXIT

checksum() { cksum <"$1" | tr -s ' \t' ' '; }

recorded() {
  [[ -f $STATE_DIR/$1 ]] && grep -qxF -- "$2" "$STATE_DIR/$1"
}

recorded_checksum() {
  [[ -f $STATE_DIR/created ]] || return 0
  awk -F'\t' -v p="$1" '$2 == p { print $1 }' "$STATE_DIR/created" | tail -n 1
}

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

shell_up() {
  have omarchy-shell && omarchy-shell shell ping >/dev/null 2>&1
}

# Remove a directory and its parents while they are empty. Only directories at
# least three levels below $HOME go (~/.local/share/omakai, not ~/.local/share),
# so nothing that was there before Omakai is removed for being empty.
prune_up() {
  local dir="$1" below
  while [[ $dir == "$HOME"/* ]]; do
    below="${dir#"$HOME"/}"
    [[ $below == */*/* ]] || break
    rmdir -- "$dir" 2>/dev/null || break
    dir=$(dirname -- "$dir")
  done
}

same_json() {
  local a b
  [[ -f $1 && -f $2 ]] && have jq || return 1
  a=$(jq -S . "$1" 2>/dev/null) || return 1
  b=$(jq -S . "$2" 2>/dev/null) || return 1
  [[ $a == "$b" ]]
}

# An edited file is back to its original: drop the copy. Otherwise keep it.
settle_backup() {
  local path="$1"
  recorded edited "$path" || return 0
  [[ -f $path.bak ]] || return 0
  if [[ -f $path ]] && cmp -s -- "$path" "$path.bak"; then
    rm -f -- "$path.bak"
  elif [[ -f $path && "$(cat -- "$path")" == "$(cat -- "$path.bak")" ]]; then
    # Only the newline at the end of the file differs: put the original back.
    cat -- "$path.bak" >"$path"
    rm -f -- "$path.bak"
  else
    say "  kept     $path.bak (the file has other changes since the install; delete the copy when you no longer want it)"
  fi
}

# Remove the lines between the two markers, markers included. A file with only
# one of them is left alone rather than cut to its end.
remove_block() {
  local path="$1" begins ends
  [[ -f $path ]] || return 1
  begins=$(grep -cF -- "$MARK_BEGIN" "$path" || true)
  ends=$(grep -cF -- "$MARK_END" "$path" || true)
  if ((begins == 0 && ends == 0)); then
    return 1
  fi
  if ((begins != 1 || ends != 1)); then
    warn "$path has damaged Omakai markers; remove the Omakai lines by hand"
    return 1
  fi
  if [[ -z $WORK_DIR ]]; then
    WORK_DIR=$(mktemp -d "${TMPDIR:-/tmp}/omakai-uninstall.XXXXXX")
  fi
  awk -v begin="$MARK_BEGIN" -v end="$MARK_END" '
    index($0, begin) { inside = 1; next }
    inside && index($0, end) { inside = 0; next }
    !inside { lines[++n] = $0 }
    END {
      # The installer put one blank line before a block it appended.
      if (n > 0 && lines[n] == "" && trailing) n--
      for (i = 1; i <= n; i++) print lines[i]
    }
  ' trailing="$2" "$path" >"$WORK_DIR/stripped"
  cat -- "$WORK_DIR/stripped" >"$path"
  return 0
}

# Whether every file in the widget folder is exactly what install.sh wrote.
plugin_untouched() {
  local file
  while IFS= read -r file; do
    [[ $(recorded_checksum "$file") == "$(checksum "$file")" ]] || return 1
  done < <(find "$PLUGIN_DIR" -type f)
  return 0
}

step_plugin() {
  say "Bar widget"
  local changed=0 aside

  if shell_up; then
    if omarchy-shell shell listPlugins 2>/dev/null | jq -e --arg id "$PLUGIN_ID" 'any(.[]; .id == $id and .enabled == true)' >/dev/null 2>&1; then
      omarchy-shell shell setPluginEnabled "$PLUGIN_ID" false >/dev/null 2>&1 || true
      say "  done     widget taken off the bar"
      changed=1
    fi
  elif [[ -f $SHELL_JSON ]] && have jq &&
    jq -e --arg id "$PLUGIN_ID" '[.. | objects | select(.id? == $id)] | length > 0' "$SHELL_JSON" >/dev/null 2>&1; then
    # No shell to ask: take the entries out of the layout by hand.
    if [[ -z $WORK_DIR ]]; then
      WORK_DIR=$(mktemp -d "${TMPDIR:-/tmp}/omakai-uninstall.XXXXXX")
    fi
    jq --arg id "$PLUGIN_ID" '
      (.bar.layout // {}) |= with_entries(.value |= (if type == "array" then map(select(.id? != $id)) else . end))
      | if (.plugins | type) == "array" then .plugins |= map(select(.id? != $id)) else . end
    ' "$SHELL_JSON" >"$WORK_DIR/shell.json"
    cat -- "$WORK_DIR/shell.json" >"$SHELL_JSON"
    say "  done     widget removed from the bar layout in $SHELL_JSON"
    changed=1
  fi
  settle_backup "$SHELL_JSON"
  # A shell.json the installer started from Omarchy's defaults, and that is
  # those defaults again, goes: without one the shell uses the defaults itself.
  if [[ -n $(recorded_checksum "$SHELL_JSON") ]] && same_json "$SHELL_JSON" "${OMARCHY_PATH:-}/config/omarchy/shell.json"; then
    rm -f -- "$SHELL_JSON"
  fi

  if [[ -d $PLUGIN_DIR ]]; then
    if [[ -f $PLUGIN_DIR/manifest.json ]] && grep -qF "\"$PLUGIN_ID\"" "$PLUGIN_DIR/manifest.json"; then
      if plugin_untouched; then
        rm -rf -- "$PLUGIN_DIR"
        say "  done     removed $PLUGIN_DIR"
      else
        # Your changes to the widget are kept, the way 'omarchy plugin remove'
        # keeps a hand-made plugin: in a hidden folder the shell does not load.
        aside="$(dirname -- "$PLUGIN_DIR")/.$PLUGIN_ID.bak.$(date -u +%Y%m%d%H%M%S)"
        mv -- "$PLUGIN_DIR" "$aside"
        say "  kept     the widget had changes of yours; moved to $aside"
      fi
      changed=1
    else
      warn "$PLUGIN_DIR is not Omakai's widget; left in place"
    fi
  fi
  prune_up "$(dirname -- "$PLUGIN_DIR")"
  if shell_up; then
    omarchy-shell shell rescanPlugins >/dev/null 2>&1 || true
  fi
  ((changed)) || say "  ok       nothing to remove"
}

step_menu() {
  say "Menu entry"
  if remove_block "$MENU_FILE" ""; then
    # A menu file the installer created holds nothing else: remove it again.
    if [[ -n $(recorded_checksum "$MENU_FILE") ]] && [[ $(tr -d '[:space:]' <"$MENU_FILE") == "{}" ]]; then
      rm -f -- "$MENU_FILE"
    fi
    say "  done     Omakai removed from $MENU_FILE"
  else
    say "  ok       nothing to remove"
  fi
  settle_backup "$MENU_FILE"
}

step_keybinding() {
  say "Window rule and keybinding"
  local path changed=0
  for path in "$HYPR_LUA" "$HYPR_CONF"; do
    if remove_block "$path" yes; then
      say "  done     Omakai block removed from $path"
      changed=1
    fi
    settle_backup "$path"
  done
  ((changed)) || say "  ok       nothing to remove"
}

# Take Omakai out of Omarchy's Agents panel (its timer must stop before the files go).
step_agents_panel() {
  local here remove
  here=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
  remove="$here/agents-panel/remove.sh"
  [[ -f $remove ]] || return 0
  bash "$remove" || true
}

step_service() {
  say "Service"
  local want removed_wants=0
  if have systemctl && systemctl --user show-environment >/dev/null 2>&1; then
    if systemctl --user is-active --quiet "$SERVICE" 2>/dev/null || systemctl --user is-enabled --quiet "$SERVICE" 2>/dev/null; then
      systemctl --user disable --now --quiet "$SERVICE" 2>/dev/null || true
      say "  done     $SERVICE stopped and disabled"
    else
      say "  ok       $SERVICE was not running"
    fi
    # The timer `omakai trigger add` installs. The triggers themselves are your files and stay.
    local units="${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user"
    if [[ -f $units/omakai-triggers.timer ]]; then
      systemctl --user disable --now --quiet omakai-triggers.timer 2>/dev/null || true
      rm -f "$units/omakai-triggers.timer" "$units/omakai-triggers.service"
      systemctl --user daemon-reload 2>/dev/null || true
      say "  done     trigger timer removed (your triggers stay in ~/.config/omakai/triggers)"
    fi
  else
    say "  skipped  no systemd user manager in this session"
  fi
  for want in "$UNIT_DIR/graphical-session.target.wants/$SERVICE" "$UNIT_DIR/default.target.wants/$SERVICE"; do
    if [[ -L $want ]]; then
      rm -f -- "$want"
      rmdir -- "$(dirname -- "$want")" 2>/dev/null || true
      removed_wants=1
    fi
  done
  if ((removed_wants)); then
    say "  done     removed $SERVICE target wants symlink"
  fi
}

# Whether anything of 'omakai sudo setup' is on the machine. /etc/sudoers.d is
# often closed to users, so a rule there can go unseen; the helper sits in a
# directory anyone can read and is installed and removed together with its rule.
root_setup_present() {
  local path
  for path in "$ROOT_HELPER" "${ROOT_RULES[@]}"; do
    [[ -e $path ]] && return 0
  done
  return 1
}

root_cleanup_command() {
  printf 'sudo rm -f %s %s %s\n' "${ROOT_RULES[*]}" "$ROOT_HELPER" "$ROOT_MARK"
}

root_left() {
  ROOT_LEFT=1
  warn "$1"
  warn "They let this user run commands as root without a password. Remove them with:"
  warn "  $(root_cleanup_command)"
}

# The root helper and its sudoers rules are removed by 'omakai sudo remove',
# which needs the omakai binary: this runs before the file step takes it away.
step_root() {
  local omakai=""
  root_setup_present || return 0
  say "Root helper"
  if have omakai; then
    omakai=$(command -v omakai)
  elif [[ -x $HOME/.local/bin/omakai ]]; then
    omakai="$HOME/.local/bin/omakai"
  fi
  if [[ -z $omakai ]]; then
    root_left "Omakai's root helper and sudoers rules are still installed, and there is no omakai command to remove them."
    return 0
  fi
  # sudo asks for the password on the terminal. Without one it can only work
  # where sudo already asks for nothing.
  if [[ ! -t 0 ]] && ! sudo -n true >/dev/null 2>&1; then
    root_left "Omakai's root helper and sudoers rules are still installed: there is no terminal for sudo to ask for your password."
    return 0
  fi
  if "$omakai" sudo remove && ! root_setup_present; then
    say "  done     root helper and sudoers rules removed"
  else
    root_left "Omakai's root helper and sudoers rules could not be removed."
  fi
}

# Remove what install.sh wrote, unless it changed since, and put originals back.
step_files() {
  say "Files"
  local sum path current removed=0 kept=0
  if [[ ! -f $STATE_DIR/created ]]; then
    say "  ok       no record of installed files"
    return 0
  fi

  while IFS=$'\t' read -r sum path; do
    [[ -n $path ]] || continue
    # Edited files (menu, bindings, shell.json) were handled above.
    case "$path" in
    "$MENU_FILE" | "$HYPR_LUA" | "$HYPR_CONF" | "$SHELL_JSON") continue ;;
    esac
    # The plugin folder went as a whole.
    case "$path" in
    "$PLUGIN_DIR"/*) continue ;;
    esac
    if [[ -f $path ]]; then
      current=$(checksum "$path")
      if [[ $current == "$sum" ]]; then
        rm -f -- "$path"
        removed=$((removed + 1))
      else
        say "  kept     $path (changed since it was installed)"
        kept=$((kept + 1))
        continue
      fi
    fi
    if recorded replaced "$path" && [[ -e $path.bak ]]; then
      mv -f -- "$path.bak" "$path"
      say "  done     restored your earlier $path"
    fi
    prune_up "$(dirname -- "$path")"
  done <"$STATE_DIR/created"

  say "  done     removed $removed installed files"
  if ((removed > 0)) && [[ -d $DATA_HOME/applications ]] && have update-desktop-database; then
    update-desktop-database "$DATA_HOME/applications" >/dev/null 2>&1 || true
  fi
  if have systemctl && systemctl --user show-environment >/dev/null 2>&1; then
    systemctl --user daemon-reload || true
  fi
  if ((kept == 0)); then
    rm -f -- "$STATE_DIR/created" "$STATE_DIR/replaced" "$STATE_DIR/edited"
    prune_up "$STATE_DIR"
  fi
}

step_purge() {
  local dir
  say "Your Omakai data"
  if [[ $PURGE != "yes" ]]; then
    say "  kept     $CONFIG_HOME/omakai, $DATA_HOME/omakai, $STATE_HOME/omakai (remove them with --purge)"
    return 0
  fi
  for dir in "$CONFIG_HOME/omakai" "$DATA_HOME/omakai" "$STATE_HOME/omakai"; do
    if [[ -d $dir ]]; then
      rm -rf -- "$dir"
      say "  done     removed $dir"
    fi
  done
}

main() {
  while (($# > 0)); do
    case "$1" in
    --purge) PURGE="yes" ;;
    -h | --help)
      say "Usage: uninstall.sh [--purge]"
      say ""
      say "Undoes install.sh for the current user. What 'omakai sudo setup' installed"
      say "is removed too, which asks for your password."
      say ""
      say "--purge also removes your Omakai data: configuration, sessions, Spaces and"
      say "their artifacts, downloaded recipes and the llama.cpp build."
      exit 0
      ;;
    *) die "unknown option: $1 (see --help)" ;;
    esac
    shift
  done

  if ((EUID == 0)); then
    echo "Run this command as your desktop user, without sudo." >&2
    exit 1
  fi

  find_omarchy

  step_plugin
  step_menu
  step_keybinding
  step_agents_panel
  step_service
  step_root
  step_files
  step_purge

  if have pacman && pacman -Q -- "$PACKAGE" >/dev/null 2>&1; then
    say ""
    say "The $PACKAGE package is still installed. Remove it with: omarchy pkg drop $PACKAGE"
  fi
  # What 'omakai model setup' installed at the user's yes is not Omakai's alone.
  if [[ -x $HOME/.local/bin/keystone ]] || have keystone; then
    say ""
    say "Keystone, its service and the models in ~/models stay: other programs may use them."
    say "To remove them: systemctl --user disable --now keystone-standalone, then Keystone's"
    say "installer with --uninstall (https://github.com/shardiolabs/keystone), and delete"
    say "from ~/models the models you no longer want."
  fi
  say ""
  say "Omakai's desktop integration has been removed."
  if ((ROOT_LEFT)); then
    # Said last as well, so it is not lost above the other steps.
    warn "Omakai's root helper and sudoers rules are still on this machine. Remove them with:"
    warn "  $(root_cleanup_command)"
  fi
}

main "$@"
