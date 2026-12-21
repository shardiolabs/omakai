---
name: manage-triggers
description: Schedule things Omakai does by itself ("every 3 days clean my downloads", "each morning check X"); list, pause, run or remove these triggers.
---

# Triggers: things done on a schedule

Code is a tool call written `tool: argument`. Replace `<...>` with real values.

A trigger runs by itself every so often, with nobody watching. There are two kinds:

| Kind | Use it when | What runs |
|---|---|---|
| Command | The job is the same every time (clean a folder, back up, sync) | One fixed shell command. No model. Prefer this. |
| Prompt | The job needs judgment each time (summarise, decide, report) | A request to you, in a new chat |

## See what exists

```
call_tool: {"name": "trigger__list", "arguments": {}}
call_tool: {"name": "trigger__show", "arguments": {"name": "<name>"}}
call_tool: {"name": "trigger__log", "arguments": {"name": "<name>"}}
```

## Add a command trigger

1. Work out the exact command. It must not ask questions, and it should print one last line saying what it did: that line becomes the notification.
2. Move files to the trash with `gio trash`. Never use `rm` in a trigger: a wrong rule must be undoable.
3. Preview first. Run a version that only lists what would be touched, and show the user that list.
4. Tell the user the command and how often it will run. Add it only after they agree.

```
call_tool: {"name": "trigger__add", "arguments": {"name": "<name>", "every": "<interval>", "description": "<what it is for>", "command": "<command>"}}
```

- `<name>`: lowercase words joined by hyphens, like `clean-downloads`.
- Schedule options: `"every": "30m"|"12h"|"3d"|"1w"`, `"at": "09:00"` (with optional `"days": "weekdays"` and `"once": true`), `"in_duration": "45m"`, or `"watch": "<path>"`. Optional `"when": "<shell check>"`, `"cooldown": "15m"`, `"channel": "<name>"`.
- The first run is one interval from now. To run it at once: `call_tool: {"name": "trigger__run", "arguments": {"name": "<name>"}}`.

### Example: clean Downloads, keep what was opened lately

"Every 3 days clean my Downloads, keep files opened in the last 5 days." 5 days is 7200 minutes.

Preview (only lists):

```
shell: find ~/Downloads -mindepth 1 -maxdepth 1 -amin +7200 -printf "%A+  %p\n" | sort | head -40
```

Add:

```
call_tool: {"name": "trigger__add", "arguments": {"name": "clean-downloads", "every": "3d", "description": "Trash Downloads not opened for 5 days", "command": "n=$(find ~/Downloads -mindepth 1 -maxdepth 1 -amin +7200 | wc -l); find ~/Downloads -mindepth 1 -maxdepth 1 -amin +7200 -print0 | xargs -0 -r gio trash; echo \"moved $n items from Downloads to the trash\""}}
```

Change the folder and the number of minutes (days x 1440) to fit. "Not changed for N days" is `-mmin` instead of `-amin`. Linux updates "last opened" about once a day, so do not promise more precision than a day.

## Add a prompt trigger or reminder

Nobody can approve anything during the run. Commands that only read still work. A command that changes something works only if a pattern in `"allow"` covers it; `*` stands for anything.

```
call_tool: {"name": "trigger__add", "arguments": {"name": "<name>", "every": "<interval>", "prompt": "<the request, written so it needs no questions>", "allow": ["<command pattern>"]}}
```

- For a plain reminder (no shell/model): pass `"remind": "<message>"` instead of `"prompt"`.
- Give the smallest set of patterns that does the job: `["gio trash *"]`, not `["*"]`.
- A pattern covers one command only: `*` never matches `;`, `&&`, `|`, `>` or `$(...)`. In the request, tell yourself to run one command at a time.
- With no `"allow"`, the run can only look and report. Optional `"condition"` skips notifying unless met; optional `"space"` binds a Space.
- Tell the user exactly which patterns you are giving it, before adding.

## Change, pause, remove

| Goal | Call |
|---|---|
| Run now | `call_tool: {"name": "trigger__run", "arguments": {"name": "<name>"}}` |
| Pause | `call_tool: {"name": "trigger__disable", "arguments": {"name": "<name>"}}` |
| Resume | `call_tool: {"name": "trigger__enable", "arguments": {"name": "<name>"}}` |
| Change it | `trigger__add` again with `"replace": true` |
| Delete | `call_tool: {"name": "trigger__remove", "arguments": {"name": "<name>"}}` |

## Rules

- Never add, change or remove a trigger the user did not ask for.
- Before adding: show the command (or the request and its allowed patterns) and the interval, and get a yes.
- After adding: call `trigger__list` and tell the user the name, the interval and when it first runs.
- If a run failed, call `trigger__log` for `<name>` before guessing why.
