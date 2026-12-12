---
name: manage-triggers
description: Schedule things Omakai does by itself ("every 3 days clean my downloads", "each morning check X"); list, pause, run or remove these triggers.
---

# Triggers: things done on a schedule

A trigger runs automatically in the background with nobody watching. Prefer the native `trigger__*` deferred tools instead of shelling out to `omakai trigger ...`.

## Discover the tools

Search once before calling a trigger tool:

- `find_tools: {"query": "trigger list show log add remove"}`

This returns `trigger__list`, `trigger__show`, `trigger__log`, `trigger__add`, `trigger__enable`, `trigger__disable`, `trigger__remove`, and `trigger__run`.

## Inspect existing triggers (read-only)

```
call_tool: {"name": "trigger__list", "arguments": {}}
call_tool: {"name": "trigger__show", "arguments": {"name": "<name>"}}
call_tool: {"name": "trigger__log", "arguments": {"name": "<name>", "lines": 40}}
```

## Choose the schedule and action

Schedules (pick one):
- `every`: fixed interval (`1m`, `30m`, `12h`, `3d`, `1w`).
- `at` (+ optional `days`): local 24h time like `"09:00"` with `"daily"`, `"weekdays"`, `"weekends"`, or `"mon,wed,fri"`. Pair with `"once": true` for a one-time alarm.
- `in_duration`: one-shot delay from now (`"45m"`, `"2h"`).
- `watch`: full or `~/` path of a file or folder; fires when its content changes.

Actions (pick one):
- `remind`: plain notification, no shell or model (best for simple reminders).
- `command`: fixed bash command, no model (prefer this for deterministic jobs). Print one short summary line at the end.
- `prompt`: unattended Omakai prompt (only read-only tools work unless `allow` lists the exact command patterns). Pair with `space` to attach a Space, `condition` to notify only when a condition holds, or `when` for a cheap shell pre-check (exit 0 proceeds; non-zero skips silently).

Delivery: pass `channel` (`"telegram"` or `"whatsapp"`) to send results to a chat, plus optional `notify_on` (`"always"` or `"failure"`) and `cooldown` (`"15m"`, `"1h"`).

## Add a command trigger

1. Move files with `gio trash`, never `rm`.
2. Preview first with a read-only listing and show the user what would be touched:
   - `shell: find ~/Downloads -mindepth 1 -maxdepth 1 -amin +7200 -printf "%A+  %p\n" | sort | head -40`
3. Confirm the schedule and action with the user, then add:
   - `call_tool: {"name": "trigger__add", "arguments": {"name": "clean-downloads", "every": "3d", "description": "Trash Downloads not opened for 5 days", "command": "n=$(find ~/Downloads -mindepth 1 -maxdepth 1 -amin +7200 | wc -l); find ~/Downloads -mindepth 1 -maxdepth 1 -amin +7200 -print0 | xargs -0 -r gio trash; echo \"moved $n items to trash\""}}`

## Add a prompt or reminder trigger

- Daily conditional check sent to WhatsApp:
  - `call_tool: {"name": "trigger__add", "arguments": {"name": "morning-tasks", "at": "09:00", "days": "weekdays", "prompt": "Check my tasks and list any assigned to me.", "condition": "at least one task is assigned to me", "channel": "whatsapp"}}`
- One-shot reminder:
  - `call_tool: {"name": "trigger__add", "arguments": {"name": "tea-timer", "in_duration": "10m", "remind": "Tea is ready"}}`
- For `prompt` triggers that make changes, pass the smallest `allow` patterns needed (e.g. `["gio trash *"]`, never `["*"]`), and tell the user those patterns first.

## Pause, resume, edit, run, remove

- Run now: `call_tool: {"name": "trigger__run", "arguments": {"name": "<name>"}}`
- Pause / resume: `trigger__disable` / `trigger__enable`
- Edit: call `trigger__add` again with `"replace": true`
- Delete: `call_tool: {"name": "trigger__remove", "arguments": {"name": "<name>"}}`

## Rules

- Never add, change, or remove a trigger the user did not ask for.
- Before adding, clearly state the schedule, action, and any `allow` patterns.
- If a run failed, check `trigger__log` before guessing why.
