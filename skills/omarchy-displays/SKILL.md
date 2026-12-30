---
name: omarchy-displays
description: Monitors and screens on Omarchy: scale, resolution, refresh rate, rotation, brightness, night light, laptop screen on/off, mirroring, text size.
requires: [omarchy]
---

# Omarchy displays

Code is a tool call written `tool: argument`. Example: `hyprctl: -j monitors` means call tool `hyprctl` with args `-j monitors`. Replace `<...>` with real values.

## Look first

```
hyprctl: -j monitors
```

For each monitor read: `name` (for example `eDP-1`, `DP-2`), `width`, `height`, `refreshRate`, `scale`, `transform`, `focused`, and `availableModes` (the resolutions it supports). `eDP-1` is normally the laptop's own screen.

- Disabled monitors too: `hyprctl: monitors all`
- Name of the laptop screen: `omarchy: hyprland monitor laptop`
- Name of the focused monitor: `omarchy: hyprland monitor focused`

## Scale (everything bigger or smaller)

These change the focused monitor and are saved.

```
omarchy: hyprland monitor scaling 1.6
```

- Common values: `1`, `1.25`, `1.6`, `2`, `3`. Bigger number means bigger things.
- One step: `omarchy: hyprland monitor scaling up` or `omarchy: hyprland monitor scaling down`
- Show the current scale: `omarchy: hyprland monitor scaling`
- Another monitor: ask the user to click a window on it first, then run the command.
- Only text bigger: `omarchy: display text size 16` (show: `omarchy: display text size`; default: `omarchy: display text size reset`).

## Brightness

```
omarchy: brightness display 50%
```

- Up or down: `omarchy: brightness display +10%`, `omarchy: brightness display 10%-`
- Show: `omarchy: brightness display`
- A named monitor: `omarchy: brightness display --monitor DP-1 50%`
- Screen off / on: `omarchy: brightness display off`, `omarchy: brightness display on`
- Keyboard backlight: `omarchy: brightness keyboard up` (or `down`, `off`)

## Night light and staying awake

- Warm colors on/off: `omarchy: toggle nightlight`
- Is it on: `omarchy: toggle nightlight --status`
- Keep the screen awake: `omarchy: toggle idle stay-awake`. Normal again: `omarchy: toggle idle allow-idle`. State: `omarchy: toggle idle status`

## Laptop screen and mirroring

- Laptop screen off (when an external monitor is used): `omarchy: hyprland monitor internal off`. Back: `omarchy: hyprland monitor internal on`
- Show the same picture on the external monitor: `omarchy: hyprland monitor internal mirror on`. Stop: `omarchy: hyprland monitor internal mirror off`
- Is an external monitor connected: `omarchy: hw external monitors`
- Never turn the laptop screen off unless `hyprctl: -j monitors` shows a second monitor.

## Resolution, refresh rate, rotation, position

There is no command for these. Add a line to `~/.config/hypr/monitors.lua`.

1. Choose a mode from `availableModes` of that monitor. Never invent one.
2. Back up.

```
shell: cp ~/.config/hypr/monitors.lua ~/.config/hypr/monitors.lua.bak
```

3. Append one line. Keep the single quotes around the Lua.

```
shell: printf '%s\n' 'hl.monitor({ output = "DP-2", mode = "2560x1440@144", position = "auto", scale = 1.25 })' >> ~/.config/hypr/monitors.lua
```

4. Reload, then check.

```
hyprctl: reload
hyprctl: configerrors
hyprctl: -j monitors
```

Fields of the line:

| Field | Value |
|---|---|
| `output` | monitor name, for example `"DP-2"` |
| `mode` | `"<width>x<height>@<rate>"`, or `"preferred"` |
| `position` | `"auto"`, or `"<x>x<y>"` such as `"1920x0"` (right of a 1920-wide monitor at `"0x0"`) |
| `scale` | a number such as `1`, `1.25`, `1.6`, `2` |
| `transform` | optional rotation: `1` = 90 degrees, `2` = 180, `3` = 270 |
| `disabled = true` | keeps that monitor off |

If there are errors, or the screen looks wrong, or the user cannot see anything, restore at once:

```
shell: cp ~/.config/hypr/monitors.lua.bak ~/.config/hypr/monitors.lua
hyprctl: reload
```

The file starts with commented examples. If your line gives a config error, read them with `shell: cat ~/.config/hypr/monitors.lua` and copy their form.

If nothing changed after a clean reload: a choice saved from the monitor panel in the top bar wins over this file. Tell the user to set it in that panel.

## Apps look too big

GTK apps follow `GDK_SCALE`. On a monitor with scale 1, append `hl.env("GDK_SCALE", "1")` to `~/.config/hypr/monitors.lua` the same way (back up, append, reload, check). The user must restart the apps that looked too big.

## Rules

- Look first. Use the monitor names and modes that `hyprctl` printed.
- One change at a time. Say what changed.
- After a resolution or position change, ask the user if the picture is right. If not, restore the backup.
- Windows, workspaces and moving windows between monitors: skill `omarchy-windows`.
