---
name: omarchy-troubleshooting
description: Diagnose and fix Omarchy problems: Wi-Fi, Bluetooth, sound, frozen bar or app, config errors, updates, logs, slow system, broken hotkeys.
requires: [omarchy]
---

# Omarchy troubleshooting

Code is a tool call written `tool: argument`. Example: `omarchy: restart wifi` means call tool `omarchy` with command `restart wifi`. Replace `<...>` with real values.

Method: 1. Read the state. 2. Try the smallest fix. 3. Check again. 4. Tell the user what you found and did. Never reboot, reset or reinstall on your own.

## Find the symptom

| Symptom | Read first | Then fix |
|---|---|---|
| No internet, Wi-Fi gone | `omarchy: network status` | `omarchy: restart wifi` |
| Bluetooth device will not connect | `omarchy: bluetooth power is-on` | `omarchy: restart bluetooth` |
| No sound, wrong speaker | `shell: wpctl status` | `omarchy: restart audio` |
| Bar, menu or notifications frozen or missing | `omarchy: shell shell ping` | `omarchy: restart shell` |
| A hotkey or config change does nothing | `hyprctl: configerrors` | fix the file it names, then `hyprctl: reload` |
| One app is frozen | `hyprctl: -j clients` | `omarchy: restart app <command-name>` |
| Terminal looks wrong after a change | | `omarchy: restart terminal` |
| Screen does not sleep or lock | `omarchy: debug idle` | `omarchy: toggle idle allow-idle` |
| Colors of one app are stale | `omarchy: theme current` | `omarchy: theme refresh` |
| Battery drains | `omarchy: battery status` | `omarchy: powerprofiles list` |
| A command is "not found" | `omarchy: cmd missing` | install it (skill `omarchy-packages`) |

More fixes for sound:

- Switch to the next output device: `omarchy: audio output switch`
- Unmute or change volume: `omarchy: audio output volume mute-toggle`, `omarchy: audio output volume +10`
- Laptop speakers sound odd: `omarchy: audio tuning status`, then `omarchy: audio tuning off`

More for Bluetooth: turn it on with `omarchy: bluetooth power on`. Connect a known device with `omarchy: bluetooth device connect <address>`.

## Read the logs

Run only what the symptom needs. Output is long; keep the `tail`.

```
shell: journalctl --user -b -p err --no-pager | tail -n 30
shell: journalctl -b -p err --no-pager | tail -n 30
shell: systemctl --user --failed --no-pager
shell: systemctl --failed --no-pager
shell: coredumpctl list --no-pager | tail -n 10
```

- Disk full: `shell: df -h / /home`
- Memory: `shell: free -h`
- What is using the CPU: `shell: ps -eo pid,comm,%cpu,%mem --sort=-%cpu | head -n 8`
- Full report for a bug report (long): `shell: omarchy-debug --no-sudo --print | head -n 120`. Always pass both flags, or it waits for a password.

Quote the one or two log lines that explain the problem. Do not paste whole logs.

## Updates

- Version: `omarchy: version`
- Channel: `omarchy: version channel`
- When packages were last upgraded: `omarchy: version pkgs`
- Is an update available: `omarchy: update available`
- An update failed: `omarchy: update analyze logs`

You cannot run the update. Tell the user to run `omarchy update` in a terminal, or to use the Omarchy menu: Update, Omarchy.

## Hyprland config errors

```
hyprctl: configerrors
```

It names the file and line. Read around that line:

```
shell: grep -n "" ~/.config/hypr/<file> | sed -n '<first>,<last>p'
```

Fix or remove the bad line (back up the file first), then `hyprctl: reload` and run `hyprctl: configerrors` again. Details for hotkeys are in skill `omarchy-keybindings`, for monitors in `omarchy-displays`.

## Known causes with no command

- All `SUPER` hotkeys stopped on an ASUS laptop: `Fn + SUPER` toggles a keyboard lock. Tell the user to press it once.
- Password rejected at login or sudo after many tries: a lockout. It clears itself after two minutes.
- Apps look far too big: see "Apps look too big" in skill `omarchy-displays`.
- External speakers silent: the output device is wrong. Use `omarchy: audio output switch`, or the speaker icon in the bar.
- Trackpad dead after sleep: tell the user to run `omarchy restart trackpad` in a terminal (needs the password).

## Things only the user can run

The tool refuses these because they need a password or destroy settings. Explain what the command does, then give it to the user to run in a terminal.

| Purpose | Command for the user |
|---|---|
| Update the system | `omarchy update` |
| Reset one config file to the default (keeps a backup) | `omarchy refresh config <path-inside-.config>` |
| Reset all Hyprland config (keeps a backup) | `omarchy refresh hyprland` |
| Reset the bar and shell settings | `omarchy refresh shell` |
| Roll the system back to a snapshot | `omarchy snapshot restore` |
| Reinstall Omarchy packages and configs (last resort) | `omarchy reinstall` |
| Reboot | `omarchy system reboot` |

Offer a reset only after the smaller fixes failed, and say what the user will lose.

## Rules

- Read before you fix. One fix at a time, then check again.
- Do not use `sudo` in `shell`. It hangs waiting for a password.
- If a restart did not help, read the logs before trying anything else.
- If you cannot find the cause, say so. Give the user what you checked and the log lines you saw.
- Unsure a command exists: `omarchy: help <words>`.
