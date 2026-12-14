---
name: create-skill
description: Create, edit or remove a custom skill ("teach yourself", "remember how I do X", "make a skill for", "forget that skill").
---

# Create a custom skill

Code is a tool call written `tool: argument`. Replace `<...>` with real values.

A skill is one file of instructions for you: `~/.config/omakai/skills/<name>/SKILL.md`. In every chat you see only its name and description. You read the rest with `load_skill` when the description fits the request. So the description decides whether the skill is ever used.

## 1. Get the facts

Before writing, you need:

- What the skill is for, in the user's words.
- The exact commands or steps. If the user explained them in this chat, use those. If you ran commands in this chat that worked, use those.
- What to check first, and what to tell the user at the end.

Missing a command or a path? Ask one short question. Do not invent commands.

## 2. Pick the name

Lowercase words joined by hyphens: `deploy-blog`, `backup-photos`. One job per skill. See what exists first:

```
call_tool: {"name": "skill__list", "arguments": {}}
```

Same name as a bundled skill replaces it for this user. Do that only when the user asks to change that skill (pass `"force": true`).

## 3. Write the skill

Call `skill__write` (with `name`, `description`, and `body` inside `arguments`). It writes `~/.config/omakai/skills/<name>/SKILL.md` atomically, validates the frontmatter, and reloads skills:

```
call_tool: {"name": "skill__write", "arguments": {"name": "deploy-blog", "description": "Deploy the blog when asked to publish or deploy it.", "body": "# Deploy blog\n\n## Do it\n\n1. shell: cd ~/blog && make publish\n\n## Then\n\nReport the published URL."}}
```

Rules for a skill that works:

- `name`: lowercase words joined by hyphens, matching the folder.
- `description`: one line, under 160 characters, no line breaks. Say when to use it, with the user's own words ("deploy", "publish my blog").
- `body`: short imperative steps, under 1,000 words. You will read it with little context, so say everything needed.
- Write each command in the body as a tool call on its own line: `shell: ls ~/Downloads`, `omarchy: theme set nord`, `hyprctl: -j clients`.
- Put real paths and names in. `<...>` only for what changes each time.
- Never put passwords, tokens or keys in a skill. Name the place they live instead (a file path, an environment variable).
- Say what must never be done, when something is risky.

## 4. Check and tell the user

`skill__write` reloads automatically. Confirm it appears in the list:

```
call_tool: {"name": "skill__list", "arguments": {}}
```

Then tell the user: the skill's name, its path (`~/.config/omakai/skills/<name>/SKILL.md`), and that it is used in a new chat (this chat still has the old list).

## Edit a skill

Read it first, then call `skill__write` with the updated `description` and `body`:

```
call_tool: {"name": "skill__show", "arguments": {"name": "<name>"}}
```

Only skills in `~/.config/omakai/skills/` are the user's. To override a bundled skill, pass `"force": true` to `skill__write`; leave the bundled copy alone. After hand-editing a skill file, call `call_tool: {"name": "skill__reload", "arguments": {}}`.

## Remove a skill

Only when the user asks, and only user skills:

```
call_tool: {"name": "skill__remove", "arguments": {"name": "<name>"}}
```

To turn a bundled skill off or back on: `skill__disable` / `skill__enable` with `{"name": "<name>"}`.
