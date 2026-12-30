---
name: omarchy-windows
description: Control windows and workspaces with hyprctl: list, focus, close, move, float, fullscreen, resize windows, switch workspace, open or focus an app.
requires: [omarchy]
---

# Omarchy windows and workspaces (Hyprland)

Code is a tool call written `tool: argument`. Example: `hyprctl: -j clients` means call tool `hyprctl` with args `-j clients`. Replace `<...>` with real values.

## Look first

| Question | Call |
|---|---|
| Which window has focus | `hyprctl: -j activewindow` |
| All open windows | `hyprctl: -j clients` |
| Workspaces that exist | `hyprctl: -j workspaces` |
| Current workspace | `hyprctl: -j activeworkspace` |
| Monitors | `hyprctl: -j monitors` |

Per window read: `address` (like `0x55d0c1a2b3c0`), `class` (the app, like `firefox`), `title`, `workspace.id`, `floating`, `fullscreen`.

If the window list was cut short, get a short one:

```
shell: hyprctl -j clients | jq -r '.[] | "\(.address) ws=\(.workspace.id) \(.class) | \(.title)"'
```

Find a window by its `class` or `title`, then use its `address`. Never invent an address.

## Act

Actions are Lua inside single quotes after `dispatch`. Strings inside the Lua use double quotes. With no `window = ...` the action applies to the focused window.

```
hyprctl: dispatch 'hl.dsp.focus({ workspace = "3" })'
```

Workspaces:

| Goal | Call |
|---|---|
| Go to workspace 3 | `hyprctl: dispatch 'hl.dsp.focus({ workspace = "3" })'` |
| Next / previous workspace | `hyprctl: dispatch 'hl.dsp.focus({ workspace = "m+1" })'` (or `"m-1"`) |
| Show or hide the scratchpad | `hyprctl: dispatch 'hl.dsp.workspace.toggle_special("scratchpad")'` |
| Change the layout of this workspace | `omarchy: hyprland workspace layout toggle <dwindle|floating|scrolling>` |

Focus:

| Goal | Call |
|---|---|
| Focus a window | `hyprctl: dispatch 'hl.dsp.focus({ window = "address:<address>" })'` |
| Focus an app by name | `omarchy: hyprland focus app <class>` |
| Focus left / right / up / down | `hyprctl: dispatch 'hl.dsp.focus({ direction = "l" })'` (or `"r"`, `"u"`, `"d"`) |
| Focus a monitor | `hyprctl: dispatch 'hl.dsp.focus({ monitor = "<name>" })'` |

Change the focused window:

| Goal | Call |
|---|---|
| Close | `hyprctl: dispatch 'hl.dsp.window.close()'` |
| Move to workspace 4 and follow | `hyprctl: dispatch 'hl.dsp.window.move({ workspace = "4" })'` |
| Move to workspace 4, stay here | `hyprctl: dispatch 'hl.dsp.window.move({ workspace = "4", follow = false })'` |
| Move to another monitor | `hyprctl: dispatch 'hl.dsp.window.move({ monitor = "<name>" })'` |
| Float / tile | `hyprctl: dispatch 'hl.dsp.window.float({ action = "toggle" })'` |
| Full screen on/off | `hyprctl: dispatch 'hl.dsp.window.fullscreen({ mode = "fullscreen" })'` |
| Maximize on/off | `hyprctl: dispatch 'hl.dsp.window.fullscreen({ mode = "maximized" })'` |
| Swap with the window on the left | `hyprctl: dispatch 'hl.dsp.window.swap({ direction = "l" })'` |
| Wider by 100 pixels | `hyprctl: dispatch 'hl.dsp.window.resize({ x = 100, y = 0, relative = true })'` |
| Taller by 100 pixels | `hyprctl: dispatch 'hl.dsp.window.resize({ x = 0, y = 100, relative = true })'` |
| Narrower or shorter | the same with a negative number. Do not work out a new size yourself. |
| Minimize to the dock | `omarchy: hyprland window minimize` |
| Pop out (float and pin) | `omarchy: hyprland window pop` |
| See-through on/off | `omarchy: hyprland window transparency toggle` |

Change another window: add its address. This works with `close`, `move`, `float`, `fullscreen` and `resize`.

```
hyprctl: dispatch 'hl.dsp.window.close({ window = "address:<address>" })'
hyprctl: dispatch 'hl.dsp.window.move({ workspace = "2", follow = false, window = "address:<address>" })'
```

Close every window (ask the user first; unsaved work is lost):

```
omarchy: hyprland window close all
```

## Open an app

- A web page: `omarchy: launch browser <url>`
- A web page as its own app window: `omarchy: launch webapp <url>`
- A terminal: `omarchy: launch terminal`
- A terminal program: `omarchy: launch tui <command>`
- A file in the editor: `omarchy: launch editor <absolute-path>`
- The file manager: `omarchy: launch nautilus`
- Any other app. First check it is not open already (`hyprctl: -j clients`); if it is, focus it. Otherwise start it detached, exactly like this, or the call hangs:

```
shell: setsid -f uwsm-app -- <command> >/dev/null 2>&1
```

To open an app on a given workspace: go to that workspace first, then open the app.

## If dispatch answers with an error

An older Hyprland does not take Lua. Use the old words, without quotes:

| Lua form | Old form |
|---|---|
| `hl.dsp.focus({ workspace = "3" })` | `hyprctl: dispatch workspace 3` |
| `hl.dsp.focus({ window = "address:<address>" })` | `hyprctl: dispatch focuswindow address:<address>` |
| `hl.dsp.focus({ direction = "l" })` | `hyprctl: dispatch movefocus l` |
| `hl.dsp.window.close()` | `hyprctl: dispatch killactive` |
| `hl.dsp.window.close({ window = ... })` | `hyprctl: dispatch closewindow address:<address>` |
| `hl.dsp.window.move({ workspace = "4" })` | `hyprctl: dispatch movetoworkspace 4` |
| the same with `follow = false` | `hyprctl: dispatch movetoworkspacesilent 4` |
| `hl.dsp.window.float({ action = "toggle" })` | `hyprctl: dispatch togglefloating` |
| `hl.dsp.window.fullscreen({ mode = "fullscreen" })` | `hyprctl: dispatch fullscreen 0` |
| `hl.dsp.window.fullscreen({ mode = "maximized" })` | `hyprctl: dispatch fullscreen 1` |

Once one form works, keep using that form.

## Rules

- Look, act, then look again to confirm when the user asked for a result ("move Firefox to 2").
- Several windows match: list them (class, title, workspace) and ask which one.
- Never use `dispatch exit`, `dispatch exec` or `hyprctl kill`. They are refused.
- Closing a window can lose unsaved work. Close only what the user named.
- Monitor scale and resolution: skill `omarchy-displays`. Hotkeys: skill `omarchy-keybindings`.
