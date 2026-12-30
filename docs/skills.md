# Skills

A skill is a short instruction file. Omakai sees only each skill's name and one-line description until a request fits; then it loads the rest. The one exception is `quick-reference`, which it reads at the start of every chat. This keeps a small model's prompt short and its knowledge wide.

```
omakai skill list
omakai skill show <name>
```

Each row shows whether the skill is enabled or disabled and where it comes from (`user`, `agents`, `bundled` or `omarchy`). In the chat, type `/skills` to browse skills, read their instructions, reload or turn them on and off.

## Managing skills

Turn a skill off without deleting it (remembered under `[skills] disabled` in `config.toml`):

```
omakai skill disable <name>
omakai skill enable <name>
```

Disabled skills are left out of new chats and cannot be loaded until re-enabled.

Install a skill from a local `SKILL.md` file, a local skill directory (including companion files), or an `https://` URL to a raw `SKILL.md`:

```
omakai skill install ./my-skill
omakai skill install https://example.invalid/my-skill/SKILL.md
omakai skill install ./my-skill --name other-name --force
```

A skill is known by the `name:` in its `SKILL.md`, not by its directory. `--force` replaces your skill of that name where it is; when the directory a new skill would use holds a skill with another name, the install is refused and names that skill.

Symbolic links in a skill directory are not copied; the install lists the ones it left out.

A download follows a redirect only to the address you typed or to another `https://` address that is not on this machine or the local network.

Remove a user skill from `~/.config/omakai/skills/`:

```
omakai skill remove <name>
```

Bundled, `~/.agents/skills`, and Omarchy skills are never deleted by `remove`; use `omakai skill disable <name>` instead.

## What ships

| Skill | For |
|---|---|
| `omarchy-themes` | Themes, wallpapers, fonts (`omarchy` profile) |
| `omarchy-packages` | Installing and finding software (`omarchy` profile) |
| `omarchy-keybindings` | Keyboard shortcuts (`omarchy` profile) |
| `omarchy-displays` | Monitors, scale, resolution (`omarchy` profile) |
| `omarchy-windows` | Windows and workspaces (`omarchy` profile) |
| `omarchy-troubleshooting` | Wi-Fi, Bluetooth, sound and other problems (`omarchy` profile) |
| `root-commands` | Installing packages, updating the system and restarting services as root; only on the `omarchy` profile while [root is turned on](sudo.md) |
| `find-files` | Finding files by name, content, size or date |
| `manage-triggers` | Chores on a schedule |
| `browser-navigation` | Navigating web pages, reading content, clicking and typing in Chromium/Chrome (listed only when `[browser] enabled = true`) |
| `vault` | Using a stored token, key or login without showing it to the model (listed only when `[vault] enabled = true`) |
| `create-skill` | Teaching Omakai a new skill |
| `spaces` | Creating and updating persistent Spaces and versioned artifacts |
| `sub-agents` | Handing big reads and separate lookups to [sub-agents](sub-agents.md), which return only short results (listed only when `[subagents] enabled = true`) |
| `local-models` | What runs and what fits, finding, adding and writing model recipes, and switching the model (see [Models](models.md#ask-omakai-to-do-it)) |
| `omakai-self` | Omakai's own commands and settings |
| `quick-reference` | The most common commands; always in view, not loaded on request |

## Teach it something

Just say so:

> Teach yourself this: to publish my blog, run `make publish` in `~/blog` and tell me the URL it prints. Call it publish-blog.

Omakai writes `~/.config/omakai/skills/publish-blog/SKILL.md` and uses it in new chats.

Before it writes, it asks, every time and also with bypass on. The question shows the skill's name, its whole description and its body, and says when it replaces a skill you have. Read it: a skill is instructions that later chats follow.

A body of up to 1,500 characters is shown whole. A longer one is cut there, and the question says how many characters are not shown. A skill written that way was approved without being read in full, so loading it counts as reading text from outside: for the rest of that session, changes are asked about even with bypass on, the same as after MCP output (see `ask_after_untrusted` in [configuration](configuration.md)). Once you have read the file, delete `.not-shown-in-full` in the skill's folder (`~/.config/omakai/skills/<name>/`) and it is trusted like any skill you wrote. Skills you write or install yourself, and the ones that ship with Omakai, never have this effect.

## Write one by hand

```
omakai skill new my-skill     # creates the file from a template
omakai skill reload           # optional: force a reload now
```

Changes under `~/.config/omakai/skills/` are picked up automatically when a new chat starts or when you list or show skills. Open chats keep the prompt they started with.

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
- Commands are written as tool calls: `shell: ...` (and `omarchy: ...`, `hyprctl: ...` on Omarchy).
- Optional `requires: [omarchy]` in the YAML frontmatter restricts a skill to profiles that provide those capabilities (`omarchy` provides `["omarchy"]`; `generic` provides none). Skills whose `requires` are not met are omitted from new chat prompts and refused by `load_skill`.
- No passwords or keys in a skill.

Your skills live in `~/.config/omakai/skills/`. One with the same name as a bundled skill replaces it. A directory there whose name starts with `.` is skipped.

Omarchy ships its own, much longer skills for coding agents. Omakai leaves them out by default; `include_omarchy = true` under `[skills]` adds them. To disable individual skills in `config.toml`, list them in `disabled = ["<name>"]` under `[skills]`.

## A skill as the rules for auto mode

In [auto mode](usage.md#auto-mode) a decision model answers some approval questions in your place. You can give it your own rules by naming one skill in `config.toml`:

```toml
[approvals.decision]
policy_skill = "house-rules"
```

Only that skill is used, and only because you named it there. Omakai cannot write or remove that skill from a chat: edit `~/.config/omakai/skills/<name>/SKILL.md` yourself. A skill the assistant loads during a request, a skill someone else wrote, and a skill that happens to be called `auto-approval` are never passed to the decision model, whatever they say.

The rules are the skill's `approval_policy:` line when it has one, otherwise its body:

```yaml
---
name: house-rules
description: When a change may run without asking.
approval_policy: Reading system state and writing charts to /tmp can run; ask before deleting files or changing settings.
---
```

Keep the rules under 800 bytes. Longer rules are not cut short: every step is asked about instead, and the question says the policy skill is too long. The rules can only make the decision model more careful about what it is allowed to answer; what always asks, and anything after untrusted content was read, is still asked of you.
