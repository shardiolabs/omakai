---
name: manage-triggers
description: Schedule briefings, reminders, file watches, and conditional checks ("every day at 5pm", "remind me at 7am"); list, pause or cancel.
---

# Triggers: scheduled tasks, reminders and file watches

Code is a tool call written `tool: argument`. Replace `<...>` with real values.

A trigger runs on its own, with nobody watching. Users ask in plain chat; you set up the trigger behind the scenes. Tell users they can type `/schedule` in chat anytime to see active schedules, pause, run, or cancel them.

## Kinds

| Kind | Flag | Use when |
|---|---|---|
| Reminder | `--remind '<text>'` | Plain notification at a time (no shell, no model). Prefer for reminders. |
| Command | `--command '<cmd>'` | Same fixed shell job every time (clean a folder, back up). No model. |
| Prompt | `--prompt '<request>'` | Needs judgment, browsing, MCP, or reading files (briefings, diffs, checks). |

## Schedules

Pick one schedule flag:

- `--at HH:MM` (24-hour local time, e.g. `07:00`, `17:00`) with optional `--days daily|weekdays|weekends|mon,wed,fri`.
- `--at HH:MM --once` or `--in <duration>` (`45m`, `2h`, `1d`) for one-time schedules (auto-disables after firing).
- `--every <interval>` (`30m`, `12h`, `3d`, `1w`) for repeating intervals.
- `--watch <path>` to fire only when a file or folder's contents change (works with Excel/CSV/logs; Omakai saves a `.prev` copy so a prompt can diff newly added rows).

## Pre-execution conditions and cadence

Pick the cadence from the user's ask instead of guessing an arbitrary interval:

- **Threshold / system alerts** (RAM > 80%, disk full, service down): `--every 1m --when '<shell check>' --cooldown 15m --command '<alert command>'` (fast check every minute, zero model cost while below threshold, `--cooldown` avoids repeat spam).
- **File / spreadsheet watches**: `--watch <path>`.
- **Briefings, reminders, task checks**: `--at HH:MM` (plus `--days` or `--once`).
- **Housekeeping / cleanup**: `--every 1d` or `--every 3d`.

Condition flags:
- `--when '<shell check>'`: run before any trigger; non-zero exit skips execution without waking the model or notifying.
- `--if '<condition>'` (with `--prompt`): Omakai checks the condition first and stays silent if it is not met.
- `--cooldown <duration>`: minimum wait between actual (non-skipped) fires, e.g. `15m` or `1h`.

## See what exists

```
shell: omakai trigger list
shell: omakai trigger show <name>
shell: omakai trigger log <name>
```

## Reminders (ask if recurrence is unclear)

If the user says "remind me to take my vitamins at 7am" without saying whether it repeats, ask first: every day, or just once (next 7:00)? Once they answer:

```
shell: omakai trigger add take-vitamins --at 07:00 --remind 'Take your vitamins' --yes
shell: omakai trigger add take-vitamins --at 07:00 --once --remind 'Take your vitamins' --yes
shell: omakai trigger add check-oven --in 30m --remind 'Check the oven' --yes
```

## Wall-clock briefings and conditional checks

```
shell: omakai trigger add school-briefing --at 17:00 --description 'Daily school activities briefing' --prompt 'Summarise today school activities and upcoming events.' --yes
shell: omakai trigger add my-tasks-9am --at 09:00 --if 'there is an open task assigned to my name' --prompt 'List the open tasks assigned to me and their due dates.' --yes
```

- Avoid single quotes inside single-quoted shell arguments; rephrase without apostrophes or use double quotes inside single quotes.

## Watch a file (Excel, CSV, notes)

Check the path exists first, then add `--watch`:

```
shell: omakai trigger add watch-expenses --watch ~/Documents/expenses.xlsx --description 'Notify on new spreadsheet rows' --prompt 'Compare the watched spreadsheet with its previous snapshot and tell me any newly added rows.' --yes
```

## Add a command trigger

1. Work out the exact command. It must not ask questions, and it should print one last line saying what it did: that line becomes the notification.
2. Move files to the trash with `gio trash`. Never use `rm` in a trigger: a wrong rule must be undoable.
3. Preview first. Run a version that only lists what would be touched, and show the user that list.
4. Tell the user the command and schedule. Add it only after they agree.

```
shell: omakai trigger add clean-downloads --every 3d --description 'Trash Downloads not opened for 5 days' --command 'n=$(find ~/Downloads -mindepth 1 -maxdepth 1 -amin +7200 | wc -l); find ~/Downloads -mindepth 1 -maxdepth 1 -amin +7200 -print0 | xargs -0 -r gio trash; echo "moved $n items from Downloads to the trash"' --yes
```

- `<name>`: lowercase words joined by hyphens, like `clean-downloads`.
- Change the folder and minutes (days x 1440) to fit. "Not changed for N days" is `-mmin` instead of `-amin`.

## Add a prompt trigger with `--allow`

Nobody can approve anything during an unattended run. Read-only tools work without `--allow`. To allow changes, pass the narrowest `--allow '<command pattern>'` (`*` never matches `;`, `&&`, `|`, `>` or `$(...)`) and tell the user those exact patterns before adding.

## Change, pause, cancel

| Goal | Call |
|---|---|
| Run now | `shell: omakai trigger run <name>` |
| Pause | `shell: omakai trigger disable <name>` |
| Resume | `shell: omakai trigger enable <name>` |
| Change it | the `add` command again with `--replace` |
| Cancel / delete | `shell: omakai trigger remove <name>` |

## Rules

- Never add, change or remove a trigger the user did not ask for.
- Before adding: confirm the schedule, condition (if any), and action (or allowed patterns), and get a yes.
- After adding: run `omakai trigger list` and tell the user the name, schedule, when it first runs, and that `/schedule` manages active schedules in chat.
- If a run failed, read `omakai trigger log <name>` before guessing why.
