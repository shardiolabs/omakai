---
name: create-skill
description: Create, edit or remove a custom skill ("teach yourself", "remember how I do X", "make a skill for", "forget that skill").
---

# Create a custom skill

A skill is a short instruction file stored at `~/.config/omakai/skills/<name>/SKILL.md`. In every chat you see only its name and one-line description until you call `load_skill`.

Never write skills with `shell` heredocs or `rm -r`. Use the deferred `skill__*` tools below — they validate front matter and size limits and reload skills automatically.

## Discover the tools

Search once before calling a skill tool:

- `find_tools: {"query": "skill list show write remove"}`

This returns `skill__list`, `skill__show`, `skill__write`, `skill__enable`, `skill__disable`, `skill__remove`, and `skill__reload`.

## 1. Gather the facts

Before writing, make sure you know:

- What the skill is for, in the user's own words.
- The exact commands or tool calls (use commands that already worked in this chat; do not invent flags).
- What to check first and what to report at the end.

If a path or command is missing, ask one short question.

## 2. Check existing skills and pick a name

- `call_tool: {"name": "skill__list", "arguments": {}}`

Use lowercase words joined by hyphens (`deploy-blog`, `backup-photos`). One job per skill. Only override a bundled skill name (`force: true`) when the user explicitly asks to customize that bundled skill.

## 3. Write or update the skill

`skill__write` validates the name, description (<= 160 chars, one line), and body (<= 6,000 bytes), writes `~/.config/omakai/skills/<name>/SKILL.md` atomically, and reloads skills in one step:

```
call_tool: {"name": "skill__write", "arguments": {"name": "deploy-blog", "description": "Build and deploy the user's personal blog (deploy blog, publish site).", "body": "# Deploy blog\n\n## Look first\n- `shell: git -C ~/blog status -s`\n\n## Do it\n1. `shell: cd ~/blog && ./deploy.sh`\n\n## Then\nConfirm the site returned HTTP 200 and report the commit hash."}}
```

Rules for a skill that works well on a small model:

- Description: one line, under 160 characters, naming the exact phrases the user would say.
- Body: concise imperative steps, under 1,000 words (<= 6,000 bytes), without front matter (`skill__write` adds the YAML header automatically).
- Write each command as `tool: argument` (`shell: ls ~/Downloads`, `omarchy: theme set nord`, `hyprctl: -j clients`, or `call_tool: ...`).
- Never put passwords, tokens, or API keys in a skill. Point to a vault entry or file path instead.
- Tell the user the skill name, saved path, and that new chats will see it in their skill list.

## 4. Inspect, edit, toggle, or remove

- Read an existing skill before editing: `call_tool: {"name": "skill__show", "arguments": {"name": "<name>"}}`
- Edit by calling `skill__write` again with the updated body.
- Disable or re-enable any skill:
  - `call_tool: {"name": "skill__disable", "arguments": {"name": "<name>"}}`
  - `call_tool: {"name": "skill__enable", "arguments": {"name": "<name>"}}`
- Remove a custom user skill (only when the user asks):
  - `call_tool: {"name": "skill__remove", "arguments": {"name": "<name>"}}`
