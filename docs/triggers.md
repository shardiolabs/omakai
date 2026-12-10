# Triggers

A trigger is something Omakai does by itself on a schedule.

The easy way is to ask:

> Every 3 days clean up my Downloads folder. Keep files I opened in the last 5 days.

Omakai shows what would be affected, proposes the exact command, and schedules it once you agree.

## Two kinds

| Kind | Runs | Use for |
|---|---|---|
| Command | One fixed shell command, without the model | Chores that are the same every time |
| Prompt | A request to Omakai, in a new session | Jobs that need judgment each time |

A prompt trigger's sessions are left out of `omakai sessions` and `omakai -c`. `omakai sessions --all` lists them as `trigger`, and `omakai --resume <id>` opens one to see what it did.

## Commands

```
omakai trigger list
omakai trigger add clean-downloads --every 3d --command '<command>'
omakai trigger add morning-report --every 1d --prompt '<request>' --allow '<pattern>'
omakai trigger show <name>
omakai trigger run <name>          # run now
omakai trigger log <name>          # what the last runs printed
omakai trigger disable <name>      # pause
omakai trigger enable <name>
omakai trigger remove <name>
```

`--every` takes a number and a unit: `30m`, `12h`, `3d`, `1w`. The first run is one interval after you add the trigger. `add` shows what the trigger will do and asks before saving; `--yes` skips the question.

## Staying in control

Nobody is there to approve anything when a trigger runs, so the rules are fixed when you create it:

- A **command** trigger runs exactly the command you approved.
- A **prompt** trigger may read freely, but may only change things with commands covered by its `--allow` patterns. `*` stands for anything within one command: `gio trash *` does not cover `gio trash x; rm -rf ~`. Anything else is refused and the run is reported as failed.
- Yolo mode does not apply to triggers.
- Prefer the trash (`gio trash`) over deleting, so a wrong rule can be undone.

Every run is logged and raises a notification with a one-line result.

## How it works

Each trigger is a file in `~/.config/omakai/triggers/`:

```
description = "Trash Downloads not opened for 5 days"
every = "3d"
command = 'find ~/Downloads -mindepth 1 -maxdepth 1 -amin +7200 -print0 | xargs -0 -r gio trash'
enabled = true
timeout_secs = 600
```

One systemd user timer (`omakai-triggers.timer`) looks every ten minutes and runs what is due. Runs missed while the machine was off happen at the next check.
