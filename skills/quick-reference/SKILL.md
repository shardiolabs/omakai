---
name: quick-reference
description: The most common commands, always in view. Not loaded with load_skill: Omakai reads it at the start of every chat.
---

Written `tool: argument`. Replace `<...>`. When a line here does the job, call it at once; no skill needed.

Look and feel
- `omarchy: theme current`
- `omarchy: theme list`
- `omarchy: theme set "<name>"`
- `omarchy: theme bg next`
- `omarchy: toggle nightlight`

Software
- `shell: pacman -Q <package>`
- `omarchy: install app '<Name>' <package>`
- `omarchy: update available`
- `omarchy: default browser <name>`

Screen
- `hyprctl: -j monitors`
- `omarchy: hyprland monitor scaling up`
- `omarchy: hyprland monitor scaling down`
- `omarchy: brightness display <number>%`
- `omarchy: toggle idle stay-awake`
- `omarchy: toggle idle allow-idle`

Windows (the action is Lua in single quotes; no window given means the focused one)
- `hyprctl: -j clients`
- `hyprctl: -j activewindow`
- `hyprctl: dispatch 'hl.dsp.focus({ workspace = "<number>" })'`
- `hyprctl: dispatch 'hl.dsp.window.close()'`
- `hyprctl: dispatch 'hl.dsp.window.fullscreen({ mode = "fullscreen" })'`
- `hyprctl: dispatch 'hl.dsp.window.float({ action = "toggle" })'`
- `hyprctl: dispatch 'hl.dsp.window.move({ workspace = "<number>" })'`

Fixes
- `omarchy: network status`
- `omarchy: restart wifi`
- `omarchy: restart audio`
- `omarchy: restart bluetooth`
- `omarchy: restart shell`
- `omarchy: battery status`

Keys and files
- `shell: omarchy menu keybindings --print | grep -i '<word>'`
- `shell: fd -i '<part of name>' ~ | head -40`
- `shell: rg -il '<words>' <folder> | head -40`
- `shell: df -h ~`

Omakai itself
- `shell: omakai status`
- `shell: omakai yolo on` (stop asking for approval; `off` asks again)
- `shell: omakai model keep always` (keep the model loaded; `smart` lets it sleep)
- `shell: omakai trigger list`
- `shell: omakai skill list`

Anything not here: search Omarchy's commands with `omarchy: help <word>` (for example `omarchy: help bluetooth`), or find the skill in the list and load it. To schedule something, load manage-triggers. To learn something new, load create-skill.
