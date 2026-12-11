# Triggers

A trigger is something Omakai does by itself: on a schedule, at a time of day, once, or when a file changes.

The easy way to schedule a chore is to ask:

> Every 3 days clean up my Downloads folder. Keep files I opened in the last 5 days.

Omakai shows what would be affected, proposes the exact command, and schedules it once you agree. Times of day, reminders, watched files and conditions are added with `omakai trigger add`, below.

## Three kinds

| Kind | Runs | Use for |
|---|---|---|
| Reminder (`--remind`) | A desktop notification with your text. No shell, no model | Reminders at a time or after a delay |
| Command (`--command`) | One fixed shell command, without the model | Chores that are the same every time |
| Prompt (`--prompt`) | A request to Omakai, in a new session | Jobs that need judgment each time |

A prompt trigger's sessions are left out of `omakai sessions` and `omakai -c`. `omakai sessions --all` lists them as `trigger`, and `omakai --resume <id>` opens one to see what it did.

## When it runs

Give one of these to `add`:

| Option | Runs |
|---|---|
| `--every <interval>` | Again and again: `30m`, `12h`, `3d`, `1w`. The first run is one interval after you add it |
| `--at HH:MM` | At that time on your clock, 24-hour (`07:00`, `17:00`), every day. `--days weekdays`, `--days weekends` or `--days mon,wed,fri` picks the days |
| `--at HH:MM --once` | The next time the clock shows that time, then never again |
| `--in <duration>` | Once, that long from now (`30m`, `2h`, `1d`), then never again |
| `--watch <path>` | When that file or folder changes |

A trigger that ran once stays in the list as `done` until you remove it.

Times follow your clock, including summer time. On the day the clock goes forward, a time that is skipped runs an hour later; on the day it goes back, a time that happens twice runs the first time only. A time that passed while the machine was off or asleep runs once at the next check, however many days were missed.

### Watching a file or folder

`--watch` looks at the path every minute. A file counts as changed when its content is different, not when it was only saved again. A folder counts as changed when something directly in it is added, removed, renamed or modified; folders inside it are not looked into. Adding the trigger does not run it: the first run is the first change after that. If the path is missing at a check, nothing happens until it is back.

A path that is not written in full is taken from the directory you are in and saved in full.

For a file of up to 4 MiB, Omakai keeps a private copy of it as it was at the last run, in `~/.local/state/omakai/triggers/<name>.prev`, so a run can see what is new:

- A prompt trigger is told the path of the file and of that copy. To compare them it needs a command that reads both, such as `--allow 'diff *'`.
- A command trigger, and a `--when` check, get them as `OMAKAI_WATCH_PATH` and `OMAKAI_WATCH_PREV`. `OMAKAI_WATCH_PREV` is not set when there is no copy.

## Running only when there is a reason

- `--when '<shell check>'` runs a shell command first, as it is, without the model. If it exits with 0 the trigger runs. If it exits with anything else the run is skipped: nothing else runs and there is no notification. A check that cannot start, or takes longer than 30 seconds, is reported as a failed run. Like `--command`, the check is yours: it runs exactly as written, every time the trigger is due.
- `--if '<condition>'`, with `--prompt`, asks Omakai to check the condition first and to answer only `NONE` when it does not hold. That answer is recorded as skipped, without a notification. Any other answer is the result. This costs a model run each time, so use `--when` where a shell check can decide.
- `--cooldown <duration>` is the least time between two runs that were not skipped. With `--every 1m --when '<check>' --cooldown 15m`, a problem is noticed within a minute and reported at most every 15 minutes while it lasts.

## Commands

```
omakai trigger list
omakai trigger add clean-downloads --every 3d --command '<command>'
omakai trigger add morning-report --at 08:00 --days weekdays --prompt '<request>' --allow '<pattern>'
omakai trigger add take-vitamins --at 07:00 --remind 'Take your vitamins'
omakai trigger add check-oven --in 30m --remind 'Check the oven'
omakai trigger add watch-expenses --watch ~/Documents/expenses.csv --prompt 'Say which rows were added' --allow 'diff *'
omakai trigger add my-tasks --at 09:00 --if 'a task is assigned to me' --prompt '<request>'
omakai trigger show <name>
omakai trigger run <name>          # run now
omakai trigger run <name> --force  # run now, without the --when check
omakai trigger log <name>          # what the last runs printed
omakai trigger disable <name>      # pause
omakai trigger enable <name>
omakai trigger remove <name>
```

`add` shows what the trigger will do and asks before saving; `--yes` skips the question. `omakai schedule` is another name for `omakai trigger`.

In the chat, `/schedule` (or `/triggers`) opens a window with every trigger, when it runs next and how its last run went. `Space` pauses or resumes the selected one; `r` runs it now and `d` removes it, each after you answer `y`; `Esc` closes the window.

## Staying in control

Nobody is there to approve anything when a trigger runs, so the rules are fixed when you create it:

- A **reminder** trigger only shows its text.
- A **command** trigger runs exactly the command you approved, and a `--when` check exactly the check you wrote.
- A **prompt** trigger may read freely, but may only change things with commands covered by its `--allow` patterns. `*` stands for anything within one command: `gio trash *` does not cover `gio trash x; rm -rf ~`. Anything else is refused and the run is reported as failed.
- Yolo mode does not apply to triggers.
- Prefer the trash (`gio trash`) over deleting, so a wrong rule can be undone.

When Omakai itself sets up, changes or runs a trigger for you in a conversation, it asks first, as for any shell command (unless yolo is on).

Every run is logged, and a run that did something raises a notification with a one-line result. A skipped run raises none, and of several skips in a row only the first is written to the log.

## How it works

Each trigger is a file in `~/.config/omakai/triggers/`:

```
description = "Trash Downloads not opened for 5 days"
every = "3d"
command = 'find ~/Downloads -mindepth 1 -maxdepth 1 -amin +7200 -print0 | xargs -0 -r gio trash'
enabled = true
timeout_secs = 600
```

One systemd user timer (`omakai-triggers.timer`) looks every minute and runs what is due. A look that finds nothing due reads the trigger files and stops: the model is not woken. Runs missed while the machine was off happen at the next check.

A timer installed by an earlier version looks every ten minutes. It is replaced the next time you run `omakai trigger add` or `omakai trigger enable`.
