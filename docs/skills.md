# Skills

A skill is a short instruction file. Omakai sees only each skill's name and one-line description until a request fits; then it loads the rest. The one exception is `quick-reference`, which it reads at the start of every chat. This keeps a small model's prompt short and its knowledge wide.

```
omakai skill list
```

## What ships

| Skill | For |
|---|---|
| `omarchy-themes` | Themes, wallpapers, fonts |
| `omarchy-packages` | Installing and finding software |
| `omarchy-keybindings` | Keyboard shortcuts |
| `omarchy-displays` | Monitors, scale, resolution |
| `omarchy-windows` | Windows and workspaces |
| `omarchy-troubleshooting` | Wi-Fi, Bluetooth, sound and other problems |
| `find-files` | Finding files by name, content, size or date |
| `manage-triggers` | Chores on a schedule |
| `browser-navigation` | Navigating web pages, reading content, clicking and typing in Chromium/Chrome (listed only when `[browser] enabled = true`) |
| `create-skill` | Teaching Omakai a new skill |
| `omakai-self` | Omakai's own commands and settings |
| `quick-reference` | The most common commands; always in view, not loaded on request |

## Teach it something

Just say so:

> Teach yourself this: to publish my blog, run `make publish` in `~/blog` and tell me the URL it prints. Call it publish-blog.

Omakai writes `~/.config/omakai/skills/publish-blog/SKILL.md` and uses it in new chats.

## Write one by hand

```
omakai skill new my-skill     # creates the file from a template
omakai skill reload           # after editing
```

```
---
name: my-skill
description: What it does and the words someone would use to ask for it.
---

# My skill

1. Look first: `shell: <a command that only reads>`
2. Then: `shell: <the command that does it>`
3. Tell the user what happened.
```

What makes a skill work:

- The description decides whether the skill is ever loaded. Say when to use it, in under 160 characters.
- The body is short imperative steps with exact commands, under 6,000 bytes (about 900 words). What is past that is cut off when the skill is loaded.
- Commands are written as tool calls: `shell: ...`, `omarchy: ...`, `hyprctl: ...`.
- No passwords or keys in a skill.

Your skills live in `~/.config/omakai/skills/`. One with the same name as a bundled skill replaces it.

Omarchy ships its own, much longer skills for coding agents. Omakai leaves them out by default; `include_omarchy = true` under `[skills]` adds them.
