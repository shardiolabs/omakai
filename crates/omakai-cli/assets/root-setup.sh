#!/bin/sh
# Run as root by `omakai sudo setup` and `omakai sudo remove`. Installs or removes the
# root helper and the one sudoers rule that lets a user run it without a password.
set -eu
PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin
export PATH
umask 022

action="${1:-}"
user="${2:-}"
source="${3:-}"
full="${4:-}"
dir=/usr/local/lib/omakai
helper=$dir/omakai-root
rule=/etc/sudoers.d/omakai-root
# The helper opens root for a whole Omarchy update only while this file is there.
mark=$dir/full-update
window=/etc/sudoers.d/zz-omakai-update-window
# With `all`, this user runs anything as root without a password, always.
everything=/etc/sudoers.d/zz-omakai-all

[ "$(id -u)" = 0 ] || { echo "this must run as root" >&2; exit 1; }

case "$action" in
  install)
    case "$user" in
      '' | root | *[!a-z0-9_.-]* | -*) echo "not a user name: $user" >&2; exit 1 ;;
    esac
    id "$user" >/dev/null 2>&1 || { echo "there is no user $user" >&2; exit 1; }
    [ -f "$source" ] || { echo "cannot read $source" >&2; exit 1; }
    install -d -o root -g root -m 0755 "$dir"
    install -o root -g root -m 0755 "$source" "$helper"
    draft=$(mktemp)
    trap 'rm -f "$draft"' EXIT
    printf '# Written by: omakai sudo setup. Remove with: omakai sudo remove\n%s ALL=(root) NOPASSWD: %s\n' "$user" "$helper" >"$draft"
    # A rule sudo cannot read would lock sudo for everyone: check it before it is in place.
    visudo -cf "$draft" >/dev/null
    install -o root -g root -m 0440 "$draft" "$rule"
    # Each setup says anew whether the full update is allowed: without the word it is not.
    rm -f "$mark" "$window" "$everything"
    case "$full" in
      full-update)
        install -o root -g root -m 0644 /dev/null "$mark"
        ;;
      all)
        printf '# Written by: omakai sudo setup --all. Remove with: omakai sudo remove\n%s ALL=(ALL:ALL) NOPASSWD: ALL\n' "$user" >"$draft"
        visudo -cf "$draft" >/dev/null
        install -o root -g root -m 0440 "$draft" "$everything"
        ;;
    esac
    echo "installed $helper and $rule"
    ;;
  remove)
    rm -f "$rule" "$helper" "$mark" "$window" "$everything"
    rmdir "$dir" 2>/dev/null || true
    echo "removed $helper and $rule"
    ;;
  *)
    echo "usage: root-setup.sh install <user> <helper-file> [full-update|all] | remove" >&2
    exit 1
    ;;
esac
