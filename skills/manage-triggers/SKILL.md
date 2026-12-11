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
shell: omakai trigger list
shell: omakai trigger show <name>
shell: omakai trigger log <name>
```

## Add a command trigger

1. Work out the exact command. It must not ask questions, and it should print one last line saying what it did: that line becomes the notification.
2. Move files to the trash with `gio trash`. Never use `rm` in a trigger: a wrong rule must be undoable.
3. Preview first. Run a version that only lists what would be touched, and show the user that list.
4. Tell the user the command and how often it will run. Add it only after they agree.

```
shell: omakai trigger add <name> --every <interval> --description '<what it is for>' --command '<command>' --yes
```

- `<name>`: lowercase words joined by hyphens, like `clean-downloads`.
- `<interval>`: a number and a unit. `30m`, `12h`, `3d`, `1w`.
- Put the command in single quotes, and use only double quotes inside it.
- The first run is one interval from now. To run it at once: `shell: omakai trigger run <name>`.

### Example: clean Downloads, keep what was opened lately

"Every 3 days clean my Downloads, keep files opened in the last 5 days." 5 days is 7200 minutes.

Preview (only lists):

```
shell: find ~/Downloads -mindepth 1 -maxdepth 1 -amin +7200 -printf "%A+  %p\n" | sort | head -40
```

Add:

```
shell: omakai trigger add clean-downloads --every 3d --description 'Trash Downloads not opened for 5 days' --command 'n=$(find ~/Downloads -mindepth 1 -maxdepth 1 -amin +7200 | wc -l); find ~/Downloads -mindepth 1 -maxdepth 1 -amin +7200 -print0 | xargs -0 -r gio trash; echo "moved $n items from Downloads to the trash"' --yes
```

Change the folder and the number of minutes (days x 1440) to fit. "Not changed for N days" is `-mmin` instead of `-amin`. Linux updates "last opened" about once a day, so do not promise more precision than a day.

## Add a prompt trigger

Nobody can approve anything during the run. Commands that only read still work. A command that changes something works only if a pattern given with `--allow` covers it; `*` stands for anything.

```
shell: omakai trigger add <name> --every <interval> --prompt '<the request, written so it needs no questions>' --allow '<command pattern>' --yes
```

- Give the smallest set of patterns that does the job: `--allow 'gio trash *'`, not `--allow '*'`.
- A pattern covers one command only: `*` never matches `;`, `&&`, `|`, `>` or `$(...)`. In the request, tell yourself to run one command at a time.
- Repeat `--allow` for more patterns. With none, the run can only look and report.
- Tell the user exactly which patterns you are giving it, before adding.

## Change, pause, remove

| Goal | Call |
|---|---|
| Run now | `shell: omakai trigger run <name>` |
| Pause | `shell: omakai trigger disable <name>` |
| Resume | `shell: omakai trigger enable <name>` |
| Change it | the `add` command again with `--replace` |
| Delete | `shell: omakai trigger remove <name>` |

## Rules

- Never add, change or remove a trigger the user did not ask for.
- Before adding: show the command (or the request and its allowed patterns) and the interval, and get a yes.
- After adding: run `omakai trigger list` and tell the user the name, the interval and when it first runs.
- If a run failed, read `omakai trigger log <name>` before guessing why.
