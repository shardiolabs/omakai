---
name: root-commands
description: Install packages, update the system or restart a service as root with sudo.
---

# Commands as root

This machine's owner lets you run three things as root. They work in `shell`, without a password, and only when written exactly like this, alone on the line.

## Install a package

- `shell: sudo pacman -S <package>`
- Several at once: `shell: sudo pacman -S <package> <package>`
- Not sure of the name? Search first: `shell: pacman -Ss <word>`

## Update the whole system

- `shell: sudo pacman -Syu`
- It can take many minutes. Say so before you start it, and report what it printed at the end.

## Restart a system service

- `shell: sudo systemctl restart <unit>`
- Check it afterwards: `shell: systemctl status <unit> --no-pager`
- A service of the user needs no root: `shell: systemctl --user restart <unit>`

## Rules

- One command per call. No `&&`, `;`, pipes, quotes, paths or extra options: the line is refused.
- Names only: a package name or a unit name. `--noconfirm` is added for you.
- Everything else as root is refused: removing packages, editing files under `/etc`, AUR helpers (`yay`), `systemctl enable`, `stop` or `start`. Give the user the command to run in a terminal.
- A refused command stays refused. Do not try another spelling.
- If the output says root access is not set up, tell the user to run `omakai sudo setup` in a terminal.
- A root command cannot be stopped once it runs. Do not start it twice.
