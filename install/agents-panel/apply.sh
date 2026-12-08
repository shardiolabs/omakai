#!/bin/bash

# omarchy:summary=Show Omakai as a line in the Omarchy Agents bar panel
# omarchy:args=[--check]
# omarchy:examples=apply.sh | apply.sh --check

# Puts Omakai in the Agents panel (the omarchy.agents shell plugin) the way the
# panel supports for any agent: a usage record in
# ~/.local/state/omarchy/agents/usage/. Nothing under /usr is touched, and
# Omarchy's default agent is left alone. See README.md beside this script for
# what the panel shows and what it cannot.
#
#   1. omakai-agents-record   -> ~/.local/share/omakai/agents-panel/
#   2. omakai-agents-panel.service and .timer -> ~/.config/systemd/user/,
#      and the timer enabled, so the record follows the daemon and its model
#   3. the record written once, now
#
# Safe to run again. What it writes is recorded in ~/.local/state/omakai/install
# in install.sh's format, so remove.sh (or uninstall.sh) can take it back.
#
#   --check  change nothing; say what is missing; exit 0 only when nothing is

set -euo pipefail

TIMER="omakai-agents-panel.timer"
SERVICE="omakai-agents-panel.service"
RECORD_SCRIPT="omakai-agents-record"

CONFIG_HOME="${XDG_CONFIG_HOME:-$HOME/.config}"
DATA_HOME="${XDG_DATA_HOME:-$HOME/.local/share}"
STATE_HOME="${XDG_STATE_HOME:-$HOME/.local/state}"

UNIT_DIR="$CONFIG_HOME/systemd/user"
TOOL_DIR="$DATA_HOME/omakai/agents-panel"
STATE_DIR="$STATE_HOME/omakai/install"
USAGE_RECORD="$STATE_HOME/omarchy/agents/usage/omakai.json"

MODE="now"
MISSING=0
WORK_DIR=""

say() { printf '%s\n' "$*"; }
die() {
  printf 'apply.sh: %s\n' "$*" >&2
  exit 1
}
have() { command -v "$1" >/dev/null 2>&1; }
checking() { [[ $MODE == "check" ]]; }
ok() { say "  ok       $*"; }
did() { say "  done     $*"; }
skipped() { say "  skipped  $*"; }
missing() {
  say "  missing  $*"
  MISSING=$((MISSING + 1))
}

cleanup() {
  if [[ -n $WORK_DIR && -d $WORK_DIR ]]; then
    rm -rf -- "$WORK_DIR"
  fi
}
trap cleanup EXIT

# --- the record of what was written (install.sh's format) ----------------------
#
# created   <cksum>\t<path>   files written, with what was written
# replaced  <path>            files replaced, whose original is <path>.bak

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

backup_once() {
  local path="$1"
  [[ -e $path ]] || return 0
  if [[ -e $path.bak || -L $path.bak ]]; then
    return 0
  fi
  cp -p -- "$path" "$path.bak"
  mkdir -p "$STATE_DIR"
  if ! { [[ -f $STATE_DIR/replaced ]] && grep -qxF -- "$path" "$STATE_DIR/replaced"; }; then
    printf '%s\n' "$path" >>"$STATE_DIR/replaced"
  fi
}

# Install one file. Returns 0 when it wrote, 1 when the file was already right.
put_file() {
  local src="$1" dst="$2" mode="$3" ours current
  if [[ -f $dst ]] && cmp -s -- "$src" "$dst"; then
    [[ -n $(recorded_checksum "$dst") ]] || record_created "$dst"
    return 1
  fi
  if [[ -e $dst || -L $dst ]]; then
    [[ -f $dst ]] || die "cannot replace $dst: it is not a regular file. Move it aside and run this again."
    ours=$(recorded_checksum "$dst")
    current=$(checksum "$dst")
    if [[ -z $ours || $ours != "$current" ]]; then
      backup_once "$dst"
    fi
  fi
  mkdir -p -- "$(dirname -- "$dst")"
  cp -- "$src" "$dst.omakai-new"
  chmod "$mode" "$dst.omakai-new"
  mv -f -- "$dst.omakai-new" "$dst"
  record_created "$dst"
  return 0
}

place() {
  local src="$1" dst="$2" mode="$3"
  if checking; then
    if [[ -f $dst ]] && cmp -s -- "$src" "$dst"; then ok "$dst"; else missing "$dst"; fi
  elif put_file "$src" "$dst" "$mode"; then
    did "wrote $dst"
  else
    ok "$dst"
  fi
}

user_systemd() {
  have systemctl && systemctl --user show-environment >/dev/null 2>&1
}

# The panel ships with Omarchy; without it there is nothing to appear in.
agents_panel() {
  local root
  for root in "${OMARCHY_PATH:-}" "$HOME/.local/share/omarchy" /usr/share/omarchy; do
    [[ -n $root && -f $root/shell/plugins/agents/Main.qml ]] && return 0
  done
  return 1
}

main() {
  local here unit_src

  case "${1:-}" in
  "") ;;
  --check) MODE="check" ;;
  -h | --help)
    sed -n '3,22p' "${BASH_SOURCE[0]}" | sed 's/^# \{0,1\}//'
    exit 0
    ;;
  *) die "unknown option: $1" ;;
  esac
  [[ $EUID -ne 0 ]] || die "run this as your own user, not root"

  here=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
  for unit_src in "$RECORD_SCRIPT" "$SERVICE" "$TIMER"; do
    [[ -f $here/$unit_src ]] || die "$here/$unit_src is missing"
  done

  say "Agents panel"
  if ! agents_panel; then
    skipped "this Omarchy has no Agents panel (shell/plugins/agents)"
    exit 0
  fi
  if ! have jq; then
    if checking; then
      missing "jq, which the record needs"
      exit 1
    fi
    die "jq is not installed; the record needs it (Omarchy ships it: omarchy pkg add jq)"
  fi

  place "$here/$RECORD_SCRIPT" "$TOOL_DIR/$RECORD_SCRIPT" 755

  # The unit names the script by where it was just put. Avoid bash patsub (`&` expansion
  # on Bash 5.2+) and quote/escape for systemd ExecStart=.
  WORK_DIR=$(mktemp -d)
  RECORD_PATH="$TOOL_DIR/$RECORD_SCRIPT" awk '
    BEGIN {
      p = ENVIRON["RECORD_PATH"]
      gsub(/\\/, "\\\\", p)
      gsub(/"/, "\\\"", p)
      gsub(/%/, "%%", p)
      repl = "\"" p "\""
    }
    {
      while ((idx = index($0, "@RECORD_SCRIPT@")) > 0) {
        $0 = substr($0, 1, idx - 1) repl substr($0, idx + 15)
      }
      print
    }
  ' "$here/$SERVICE" >"$WORK_DIR/$SERVICE"
  place "$WORK_DIR/$SERVICE" "$UNIT_DIR/$SERVICE" 644
  place "$here/$TIMER" "$UNIT_DIR/$TIMER" 644

  if user_systemd; then
    if checking; then
      if systemctl --user is-enabled --quiet "$TIMER" 2>/dev/null; then ok "$TIMER is enabled"; else missing "$TIMER is not enabled"; fi
      if systemctl --user is-active --quiet "$TIMER" 2>/dev/null; then ok "$TIMER is running"; else missing "$TIMER is not running"; fi
    else
      systemctl --user daemon-reload
      if systemctl --user enable --now --quiet "$TIMER"; then
        did "$TIMER enabled; the line follows the daemon within a minute"
      else
        die "could not enable $TIMER. See: systemctl --user status $TIMER"
      fi
    fi
  elif checking; then
    missing "no systemd user manager in this session, so $TIMER cannot be checked"
  else
    skipped "no systemd user manager in this session. Enable later with: systemctl --user enable --now $TIMER"
  fi

  if checking; then
    if [[ -f $USAGE_RECORD ]] && jq -e '.id == "omakai"' "$USAGE_RECORD" >/dev/null 2>&1; then
      ok "$USAGE_RECORD"
    else
      missing "$USAGE_RECORD"
    fi
    if ((MISSING > 0)); then
      say "$MISSING missing. Run apply.sh without --check."
      exit 1
    fi
    exit 0
  fi

  if "$TOOL_DIR/$RECORD_SCRIPT"; then
    did "Omakai is in the Agents panel: $(jq -r '"\(.name), \(.tierLabel)"' "$USAGE_RECORD")"
  else
    die "could not write $USAGE_RECORD"
  fi
}

main "$@"
