#!/bin/bash

# omarchy:summary=Take Omakai out of the Omarchy Agents bar panel
# omarchy:examples=remove.sh

# Undoes apply.sh for the user running it: the timer is stopped and disabled,
# the two units and omakai-agents-record are removed, and Omakai's record
# leaves ~/.local/state/omarchy/agents/usage/, which takes its line out of the
# panel. A file that changed since apply.sh wrote it is left where it is, and
# an original kept as <file>.bak is put back. Safe to run again.
#
# uninstall.sh should run this before its own file step: that step would
# remove the recorded files too, but would leave the timer enabled and the
# record in the panel.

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
USAGE_DIR="$STATE_HOME/omarchy/agents/usage"
USAGE_RECORD="$USAGE_DIR/omakai.json"

say() { printf '%s\n' "$*"; }
have() { command -v "$1" >/dev/null 2>&1; }

checksum() { cksum <"$1" | tr -s ' \t' ' '; }

recorded_checksum() {
  [[ -f $STATE_DIR/created ]] || return 0
  awk -F'\t' -v p="$1" '$2 == p { print $1 }' "$STATE_DIR/created" | tail -n 1
}

forget() {
  local list
  if [[ -f $STATE_DIR/created ]]; then
    awk -F'\t' -v p="$1" '$2 != p' "$STATE_DIR/created" >"$STATE_DIR/created.tmp"
    mv -f "$STATE_DIR/created.tmp" "$STATE_DIR/created"
    [[ -s $STATE_DIR/created ]] || rm -f -- "$STATE_DIR/created"
  fi
  list="$STATE_DIR/replaced"
  if [[ -f $list ]]; then
    grep -vxF -- "$1" "$list" >"$list.tmp" || true
    mv -f "$list.tmp" "$list"
    [[ -s $list ]] || rm -f -- "$list"
  fi
}

# Remove one file apply.sh wrote, unless it changed since.
take_back() {
  local path="$1" sum
  sum=$(recorded_checksum "$path")
  if [[ -f $path ]]; then
    if [[ -z $sum ]]; then
      say "  kept     $path (no record that apply.sh wrote it)"
      return 0
    fi
    if [[ $(checksum "$path") != "$sum" ]]; then
      say "  kept     $path (changed since it was installed)"
      return 0
    fi
    rm -f -- "$path"
    say "  done     removed $path"
  fi
  if [[ -f $STATE_DIR/replaced ]] && grep -qxF -- "$path" "$STATE_DIR/replaced" && [[ -e $path.bak ]]; then
    mv -f -- "$path.bak" "$path"
    say "  done     restored your earlier $path"
  fi
  forget "$path"
}

main() {
  [[ $# -eq 0 ]] || {
    printf 'remove.sh: takes no options\n' >&2
    exit 1
  }
  [[ $EUID -ne 0 ]] || {
    printf 'remove.sh: run this as your own user, not root\n' >&2
    exit 1
  }

  say "Agents panel"
  local systemd="no"
  if have systemctl && systemctl --user show-environment >/dev/null 2>&1; then
    systemd="yes"
    systemctl --user disable --now --quiet "$TIMER" 2>/dev/null || true
    systemctl --user stop --quiet "$SERVICE" 2>/dev/null || true
    say "  done     $TIMER stopped and disabled"
  else
    # Without a user manager, the enablement link is all there is to undo.
    rm -f -- "$UNIT_DIR/timers.target.wants/$TIMER"
    say "  skipped  no systemd user manager in this session"
  fi

  take_back "$UNIT_DIR/$TIMER"
  take_back "$UNIT_DIR/$SERVICE"
  take_back "$TOOL_DIR/$RECORD_SCRIPT"
  rmdir -- "$TOOL_DIR" 2>/dev/null || true
  rmdir -- "$STATE_DIR" 2>/dev/null || true
  [[ $systemd == "yes" ]] && systemctl --user daemon-reload || true

  # The record is rewritten as Omakai's state changes, so it is known by what
  # it says, not by a checksum: only a record that names Omakai is removed.
  if [[ -f $USAGE_RECORD ]]; then
    if grep -Eq '"id"[[:space:]]*:[[:space:]]*"omakai"' "$USAGE_RECORD"; then
      rm -f -- "$USAGE_RECORD"
      say "  done     removed $USAGE_RECORD; Omakai leaves the panel"
    else
      say "  kept     $USAGE_RECORD (not an Omakai record)"
    fi
  else
    say "  ok       no Omakai record in the panel"
  fi
  rm -f -- "$USAGE_DIR"/.omakai.??????
}

main "$@"
