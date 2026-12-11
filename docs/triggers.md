# Triggers

A trigger is something Omakai does by itself on a schedule, when a file changes, or when a pre-execution condition is met.

## Asking in chat

The easiest way is to ask Omakai directly in chat:

- **Daily briefings:** *"Send me a briefing of my daughter's school activities every day at 5pm."*
- **Reminders:** *"Remind me to take my vitamins at 7am."* Omakai asks whether you mean every day or just once, then schedules a lightweight reminder notification.
- **File and spreadsheet watches:** *"Watch my expenses.xlsx file and let me know when a new row is added."* Omakai hashes the file, stays idle while it is unchanged, and compares against the previous copy when it changes.
- **Conditional alerts:** *"Notify me every day at 9am if you see a task with my name."* Omakai checks the condition first and stays quiet if nothing matches.
- **Recurring chores:** *"Every 3 days clean up my Downloads folder. Keep files I opened in the last 5 days."* Omakai previews what would be affected, proposes the exact command, and schedules it once you agree.

Type `/schedule`, `/schedules`, or `/triggers` in the chat anytime to open the interactive **Triggers & Schedules** modal where you can see active, paused, and completed items, pause or resume (`Space`), run immediately (`r`), or cancel and remove one (`d` then `y`).

## Three kinds

| Kind | Runs | Use for |
|---|---|---|
| Reminder (`--remind`) | A desktop notification directly, without shell or model | Personal reminders at a time or after a delay |
| Command (`--command`) | One fixed shell command, without the model | Chores that are the same every time |
| Prompt (`--prompt`) | A request to Omakai, in a new unattended session | Briefings, file diffs, or conditional checks that need judgment |

A prompt trigger's sessions are left out of `omakai sessions` and `omakai -c`. `omakai sessions --all` lists them as `trigger`, and `omakai --resume <id>` opens one to see what it did.

## Schedules

Choose one schedule when adding a trigger:

- `--at HH:MM` — local 24-hour wall-clock time (`07:00`, `17:00`). Combine with `--days daily|weekdays|weekends|mon,wed,fri` (default `daily`) or `--once` to fire once and disable automatically.
- `--in <duration>` — one-shot delay from now (`30m`, `2h`, `1d`), then disables automatically.
- `--every <interval>` — fixed repeating interval (`30m`, `12h`, `3d`, `1w`). The first run is one interval after creation.
- `--watch <path>` — watches a file or directory for content changes (`~/` supported). Unchanged files are skipped using `(size, mtime)` and SHA-256 without waking the model. For regular files up to 4 MiB, Omakai keeps a private (`0600`) previous copy so prompt triggers (and `OMAKAI_WATCH_PREV` in command triggers) can diff what changed.

## Pre-execution conditions

Conditions let a trigger stay silent when there is nothing to act on:

- `--when '<shell check>'` — runs a shell command (`bash -lc`) before executing the trigger action. Exit code `0` runs the trigger; any non-zero exit skips execution cleanly without waking the model or sending a notification. Works with `--command`, `--prompt`, and `--remind`.
- `--if '<condition>'` (with `--prompt`) — Omakai evaluates the condition first; if it is not met, Omakai replies `NONE`, records `skipped: condition not met` in the log, and sends no notification.
- `--cooldown <duration>` — minimum time between actual (non-skipped) fires (e.g. `--every 1m --when '<RAM > 80%>' --cooldown 15m`), so threshold alerts react within a minute without repeating every minute while the condition stays true.

## Commands

`omakai schedule` is an alias for `omakai trigger`.

```
omakai trigger list
omakai trigger add school-briefing --at 17:00 --prompt 'Summarise today'\''s school activities'
omakai trigger add take-vitamins --at 07:00 --once --remind 'Take your vitamins'
omakai trigger add check-oven --in 30m --remind 'Check the oven'
omakai trigger add watch-expenses --watch ~/Documents/expenses.xlsx --prompt 'Check what rows were added'
omakai trigger add my-tasks-9am --at 09:00 --if 'there is a task with my name' --prompt 'List my tasks'
omakai trigger add clean-downloads --every 3d --when 'test -d ~/Downloads' --command '<command>'
omakai trigger show <name>
omakai trigger run <name>          # run now (add --force to bypass --when)
omakai trigger log <name>          # what the last runs printed
omakai trigger disable <name>      # pause
omakai trigger enable <name>
omakai trigger remove <name>
```

`add` shows what the trigger will do and asks before saving; `--yes` skips the question.

## Staying in control

Nobody is there to approve anything when a trigger runs, so the rules are fixed when you create it:

- A **reminder** trigger sends only its notification text; no shell or model runs.
- A **command** trigger runs exactly the command you approved.
- A **prompt** trigger may read freely, but may only change things with commands covered by its `--allow` patterns. `*` stands for anything within one command: `gio trash *` does not cover `gio trash x; rm -rf ~`. Anything else is refused and the run is reported as failed.
- Yolo mode does not apply to triggers.
- Prefer the trash (`gio trash`) over deleting, so a wrong rule can be undone.

Every run is logged in `~/.local/state/omakai/triggers/<name>.log`. Runs that execute raise a desktop notification with a one-line result; runs skipped by `--when` or `--if` are logged quietly without a notification.

## How it works

Each trigger is a file in `~/.config/omakai/triggers/`:

```toml
description = "Daily task check"
at = "09:00"
days = "weekdays"
condition = "there is an open task assigned to me"
prompt = "List my open tasks and due dates."
enabled = true
timeout_secs = 600
```

One systemd user timer (`omakai-triggers.timer`) checks every minute and runs whatever is due (or whose watched file changed). Missed wall-clock or interval runs happen on the next check.
