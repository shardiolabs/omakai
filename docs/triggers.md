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
omakai trigger add morning-brief --every 1d --prompt '<request>' --space briefing --channel telegram
omakai trigger add disk-watch --every 1h --command 'df -h /' --channel telegram --notify-on failure
omakai trigger show <name>
omakai trigger run <name>          # run now
omakai trigger log <name>          # what the last runs printed
omakai trigger disable <name>      # pause
omakai trigger enable <name>
omakai trigger remove <name>
```

`--every` takes a number and a unit: `30m`, `12h`, `3d`, `1w`. The first run is one interval after you add the trigger. `add` shows what the trigger will do and asks before saving; `--yes` skips the question.

## Delivering to a channel or Space

- **`--channel <name>`** sends the trigger's result directly to an enabled [channel](channels.md) (Telegram or WhatsApp), in addition to the local log and desktop notification. For a `--prompt` trigger, only the final answer is sent (the tool trace stays in `omakai trigger log`).
- **`--notify-on always|failure`** controls when `--channel` sends: `always` (default) sends every run; `failure` stays quiet while runs succeed and pings your phone only when a check fails.
- **`--space <slug>`** (with `--prompt`) runs the trigger inside an existing [Space](spaces.md) so the model receives that Space's instructions and can read its artifacts (`space__read`, `artifact__list`, `artifact__read`). To let a scheduled trigger update a specific artifact, grant it explicitly with `--allow`, e.g. `--allow 'artifact write briefing/daily.md*'`.

## Staying in control

Nobody is there to approve anything when a trigger runs, so the rules are fixed when you create it:

- A **command** trigger runs exactly the command you approved.
- A **prompt** trigger may read freely, but may only change things with commands covered by its `--allow` patterns. `*` stands for anything within one command: `gio trash *` does not cover `gio trash x; rm -rf ~`. Anything else is refused and the run is reported as failed.
- Yolo mode does not apply to triggers.
- Prefer the trash (`gio trash`) over deleting, so a wrong rule can be undone.

Every run is logged and raises a notification with a one-line result (and delivers to `channel` when set).

## How it works

Each trigger is a file in `~/.config/omakai/triggers/`:

```toml
description = "Trash Downloads not opened for 5 days"
every = "3d"
command = 'find ~/Downloads -mindepth 1 -maxdepth 1 -amin +7200 -print0 | xargs -0 -r gio trash'
channel = "telegram"
notify_on = "failure"
enabled = true
timeout_secs = 600
```

One systemd user timer (`omakai-triggers.timer`) looks every ten minutes and runs what is due. Runs missed while the machine was off happen at the next check.
