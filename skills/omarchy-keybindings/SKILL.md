---
name: omarchy-keybindings
description: Show, add, change or remove keyboard shortcuts (hotkeys, keybindings) on Omarchy. Use when the user asks what a key does or wants a shortcut.
requires: [omarchy]
---

# Omarchy keybindings

Code is a tool call written `tool: argument`. Example: `hyprctl: reload` means call tool `hyprctl` with args `reload`. Replace `<...>` with real values.

The user's bindings are in `~/.config/hypr/bindings.lua` (Lua). Omarchy's defaults load first; lines in this file add to them or replace them. Never edit files under `/usr/share/omarchy/`.

## Show bindings

Search for a key or a word. Always pass `--print`: without it a menu opens on the user's screen.

```
shell: omarchy-menu-keybindings --print | grep -i "<key or word>"
```

- Everything (long): `omarchy: menu keybindings --print`
- Only the user's own lines: `shell: cat ~/.config/hypr/bindings.lua`
- If `--print` is rejected: `hyprctl: binds` (shows the keys, but not what each one runs).

Answer "what does SUPER + F do" from this output. Do not answer from memory.

## Add a binding

1. Check the key is free with the search above. If it is taken, tell the user what it does now and ask before replacing it.
2. Back up the file.

```
shell: cp ~/.config/hypr/bindings.lua ~/.config/hypr/bindings.lua.bak
```

3. Append one line. Keep the single quotes around the whole Lua line.

```
shell: printf '%s\n' 'o.bind("SUPER + SHIFT + Y", "YouTube", { webapp = "https://youtube.com" })' >> ~/.config/hypr/bindings.lua
```

4. Reload, then check for errors.

```
hyprctl: reload
hyprctl: configerrors
```

No errors listed: done. Tell the user the keys and what they do.

Errors listed: restore the backup, reload, and show the error.

```
shell: cp ~/.config/hypr/bindings.lua.bak ~/.config/hypr/bindings.lua
hyprctl: reload
```

## The line format

```
o.bind("<KEYS>", "<Description>", <action>)
```

KEYS: modifiers and one key joined by ` + `. Modifiers: `SUPER`, `SHIFT`, `CTRL`, `ALT`. Keys: `A` to `Z`, `0` to `9`, `F1` to `F12`, `RETURN`, `SPACE`, `TAB`, `ESCAPE`, `LEFT`, `RIGHT`, `UP`, `DOWN`, `COMMA`, `PERIOD`, `SLASH`. Example: `"SUPER + SHIFT + Y"`.

Action, pick one:

| The key should | Action |
|---|---|
| Run a command | `"notify-send hello"` |
| Run a command in a terminal | `"xdg-terminal-exec -e htop"` |
| Open an app | `{ launch = "obsidian" }` |
| Open an app, or focus it when open | `{ launch = "obsidian", focus = "^obsidian$" }` |
| Open a web site as an app | `{ webapp = "https://app.hey.com" }` |
| Open a terminal program | `{ tui = "lazydocker" }` |
| Open the default browser | `{ omarchy = "browser" }` |
| Open the default editor | `{ omarchy = "editor" }` |
| Open an Omarchy menu | `{ menu = "theme" }` |
| Close the window | `hl.dsp.window.close()` |
| Toggle floating | `hl.dsp.window.float({ action = "toggle" })` |
| Full screen | `hl.dsp.window.fullscreen({ mode = "fullscreen" })` |
| Go to workspace 3 | `hl.dsp.focus({ workspace = "3" })` |

The file itself starts with commented examples. If your line gives a config error, read them and copy their form.

## Change a binding that exists

Use `o.rebind` with the same three arguments. It removes the old binding first. Follow the same four steps (back up, append, reload, check).

```
shell: printf '%s\n' 'o.rebind("SUPER + F", "Files", { launch = "nautilus" })' >> ~/.config/hypr/bindings.lua
```

Tell the user what the key did before.

## Remove a binding

A default one: append an unbind line, then reload and check.

```
shell: printf '%s\n' 'hl.unbind("SUPER + SHIFT + B")' >> ~/.config/hypr/bindings.lua
```

One the user added earlier: back up, find the line, delete it, then reload and check.

```
shell: grep -n "SUPER + SHIFT + Y" ~/.config/hypr/bindings.lua
shell: sed -i '/SUPER + SHIFT + Y/d' ~/.config/hypr/bindings.lua
```

## Rules

- Search before adding. Back up before every edit. Reload and check after every edit.
- Append lines. Do not rewrite the whole file.
- One binding per request unless the user asks for more.
- Reset every binding to Omarchy's defaults: you cannot. Tell the user to run `omarchy refresh hyprland` in a terminal; it backs up their files first.
- Useful defaults to tell the user: `SUPER + K` shows all keybindings, `SUPER + SPACE` opens the Omarchy menu.
