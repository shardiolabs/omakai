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

## Sending the result to a channel, and running in a Space

- `--channel <name>` sends each run's result to a [channel](channels.md) (Telegram or WhatsApp), as well as the log and the desktop notification. A `--prompt` trigger sends its final answer; the commands it ran stay in `omakai trigger log`. A `--command` trigger sends what the command printed, so do not point one that prints secrets at a chat. A failed run sends its one-line result. A long result is cut at 3,600 characters.
- `--notify-on always|failure` says when `--channel` sends: `always` (the default) on every run, `failure` only when a run fails.
- The message goes to the one chat the channel is locked to: the Telegram `chat_id`, or the person who created the WhatsApp agent, who must have written to it once. It is sent whatever the channel's approvals mode is, since nothing in it asks the computer to do anything. A disabled channel sends nothing. A message that cannot be sent within 15 seconds is given up; the reason is written to `omakai trigger log <name>` and the run keeps its own result.
- `--space <slug>` (with `--prompt`) runs the trigger in an existing [Space](spaces.md): the model is given the Space's instructions and the names of its artifacts. Reading and writing artifacts needs `[spaces] tools = true`, as in a chat. A Space does not widen what the run may do: writing an artifact is still refused unless an `--allow` pattern covers it, such as `--allow 'artifact write briefing/daily.md*'`. If the Space is removed later, the run fails and says so.
- A command trigger can send a message or a picture (PNG, JPEG or WebP, up to 10 MiB) itself with `omakai channel send <name> --image <path> "<caption>"`, for example a chart it has just drawn.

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
