---
name: quick-reference
description: The most common commands, always in view. Not loaded with load_skill: Omakai reads it at the start of every chat.
---

Written `tool: argument`. Replace `<...>`. When a line here does the job, call it at once; no skill needed. A question is answered by looking: change nothing the user did not ask to change.

Look and feel
- `omarchy: theme current`
- `omarchy: theme list`
- `omarchy: theme set "<name>"`
- `omarchy: theme bg next`
- `omarchy: theme bg current` (which wallpaper is showing)
- `omarchy: toggle nightlight` (is it on: `omarchy: toggle nightlight --status`)
- `omarchy: toggle bar` (hide or show the top bar)
- `omarchy: toggle screensaver` (stop it coming on, or allow it again)
- `omarchy: launch screensaver` (start it now)
- `omarchy: plugin enable <id>` (a bar plugin such as weather; `omarchy: plugin list` shows them)
- `omarchy: language list` (the languages the desktop can use)

Software
- `shell: pacman -Q <package>`
- `omarchy: install app '<Name>' <package>`
- `omarchy: install preinstalls` (put back the apps that came with the system)
- `omarchy: update available`
- `omarchy: default browser <name>`
- `omarchy: dock pin <app>` (keep an app in the dock)

Screen
- `hyprctl: -j monitors`
- `omarchy: hyprland monitor focused`
- `omarchy: hyprland monitor scaling up`
- `omarchy: hyprland monitor scaling down`
- `omarchy: brightness display <number>%`
- `omarchy: toggle idle stay-awake`
- `omarchy: toggle idle allow-idle`

Windows (the action is Lua in single quotes; no window given means the focused one)
- `hyprctl: -j clients`
- `hyprctl: -j activewindow`
- `hyprctl: -j activeworkspace`
- `hyprctl: dispatch 'hl.dsp.focus({ workspace = "<number>" })'` (next is `"m+1"`, back one is `"m-1"`)
- `hyprctl: dispatch 'hl.dsp.workspace.toggle_special("scratchpad")'` (show or hide the scratchpad)
- `omarchy: hyprland focus app <name>` (jump to an app's window)
- `omarchy: launch or focus <app>` (switch to an app, opening it when it is not open)
- `omarchy: hyprland window transparency glassy`
- `omarchy: hyprland workspace layout toggle <dwindle|floating|scrolling>`
- `hyprctl: dispatch 'hl.dsp.window.close()'`
- `hyprctl: dispatch 'hl.dsp.window.fullscreen({ mode = "fullscreen" })'` (`"maximized"` keeps the top bar)
- `hyprctl: dispatch 'hl.dsp.window.resize({ x = 100, y = 0, relative = true })'` (100 pixels wider; `y` is taller; no other form)
- `hyprctl: dispatch 'hl.dsp.window.float({ action = "toggle" })'`
- `hyprctl: dispatch 'hl.dsp.window.move({ workspace = "<number>" })'` (you go with it)
- `hyprctl: dispatch 'hl.dsp.window.move({ workspace = "<number>", follow = false })'` (you stay here)

Fixes
- `omarchy: network status`
- `omarchy: restart wifi`
- `omarchy: restart audio`
- `omarchy: restart bluetooth`
- `omarchy: restart shell`
- `omarchy: battery status`
- `omarchy: hibernation available`
- `omarchy: menu clipboard` (what was copied)
- A frozen touchpad: tell the user to run `omarchy restart trackpad` in a terminal; it needs the password.

Keys and files
- `shell: omarchy menu keybindings --print | grep -i '<word>'`
- `shell: fd -i '<part of name>' ~ | head -40`
- `shell: rg -il '<words>' <folder> | head -40`
- `shell: fd -i -e <extension> . <folder> | wc -l` (count files of a type, subfolders too)
- `shell: fd -HI -t f '^\.' <folder>` (hidden files, subfolders too)
- `shell: df -h ~`

Omakai itself (reads need no approval; use `call_tool` directly)
- `call_tool: {"name": "omakai__status", "arguments": {}}`
- `call_tool: {"name": "model__list", "arguments": {}}`
- `call_tool: {"name": "model__keep", "arguments": {"mode": "always"}}` (`"smart"` lets it sleep)
- `call_tool: {"name": "trigger__list", "arguments": {}}` (one in full: `trigger__show` with `{"name": "<name>"}`)
- `call_tool: {"name": "skill__list", "arguments": {}}` (after a skill file changed: `skill__reload`)
- `call_tool: {"name": "mcp__list", "arguments": {}}`, `call_tool: {"name": "channel__list", "arguments": {}}`, `call_tool: {"name": "site__list", "arguments": {}}`
- `call_tool: {"name": "omakai__sessions", "arguments": {"limit": 20}}` (recent conversations)
- Send image(s) or a file into chat: `call_tool: {"name": "channel__send_image", "arguments": {"path": "<path>", "caption": "<text>"}}` (or `"paths": [...]`, up to 10; omit `channel` for the active chat; files: `channel__send_file`)
- `shell: omakai mode bypass` (skip ordinary prompts) or `shell: omakai mode ask` (ask again)
- `shell: omakai doctor` (check that Omakai's whole setup is healthy)
- Unload the model: you cannot, it is writing this answer. Tell the user to type `omakai model stop`.

Coding agents
- `omarchy: agent prompt <prompt>` (start the coding agent with a prompt)
- `omarchy: agent make <theme|plugin|app|game>` (have an agent build one)
- `omarchy: agent account add <claude|codex|copilot|cursor>` (sign in to a subscription)
- `omarchy: default agent <claude|codex>` (which agent is the default)

A command that `omarchy help` shows as blocked: give the user the exact command to type.

Anything not here: search Omarchy's commands with `omarchy: help <word>` (for example `omarchy: help bluetooth`), or find the skill in the list and load it. To remove software, load omarchy-packages. To add a model server, load omakai-self. To schedule something, load manage-triggers. To learn something new, load create-skill.
