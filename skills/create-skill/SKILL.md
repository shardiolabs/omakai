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
shell: omakai skill list
```

Same name as a bundled skill replaces it for this user. Do that only when the user asks to change that skill.

## 3. Write the file

One command writes it. The line `SKILL_END` must stay alone on the last line, and `'SKILL_END'` keeps its quotes so nothing in the text is changed by the shell.

```
shell: mkdir -p ~/.config/omakai/skills/<name> && cat > ~/.config/omakai/skills/<name>/SKILL.md <<'SKILL_END'
---
name: <name>
description: <what it does and the words a user would say to ask for it>
---

# <Title>

## Look first

<commands that only read, to see the current state>

## Do it

1. <step, with the exact command>
2. <step>

## Then

<what to check, and what to tell the user>
SKILL_END
```

Rules for a skill that works:

- The first line is `---`. Then `name:` (the same as the folder), `description:`, and `---` again.
- Description: one line, under 160 characters, no line breaks. Say when to use it, with the user's own words ("deploy", "publish my blog").
- Body: short imperative steps, under 1,000 words. You will read it with little context, so say everything needed.
- Write each command as a tool call on its own line: `shell: ls ~/Downloads`, `omarchy: theme set nord`, `hyprctl: -j clients`.
- Put real paths and names in. `<...>` only for what changes each time.
- Never put passwords, tokens or keys in a skill. Name the place they live instead (a file path, an environment variable).
- Say what must never be done, when something is risky.

## 4. Load it and check

```
shell: omakai skill reload
shell: omakai skill list
```

The new name must be in the list with its description. Not there? The top of the file is wrong: read it and fix it.

```
shell: head -5 ~/.config/omakai/skills/<name>/SKILL.md
```

Then tell the user: the skill's name, the file path, and that it is used in a new chat (this chat still has the old list).

## Edit a skill

Read it, then write the whole file again with the command of step 3, then reload.

```
shell: cat ~/.config/omakai/skills/<name>/SKILL.md
```

Only skills in `~/.config/omakai/skills/` are the user's. To change a bundled skill, write a new file with the same name there; leave the bundled one alone.

## Remove a skill

Only when the user asks, and only from `~/.config/omakai/skills/`:

```
shell: rm -r ~/.config/omakai/skills/<name>
shell: omakai skill reload
```
