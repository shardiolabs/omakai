# Using Omakai

## Three ways to ask

**Bar widget.** Click the cube in the top bar and type. The answer appears in the popup; a second question continues the same conversation. Opening the popup also wakes a sleeping model, so it is usually ready before you finish typing. Right-click the widget, or press Settings, for models, the approval and sleep switches, and your triggers.

**Chat window.** `SUPER + ALT + O`, the Omakai entry in the Omarchy menu, or `omakai` in a terminal. The header shows the loaded model, how approvals are set, and the session. `Esc` stops the running answer.

## Slash commands

A line that starts with `/` is a command, in the chat and in the widget. Every `omakai` command works this way: `/yolo on` runs `omakai yolo on` and shows what it printed. In the chat, `Tab` finishes a command and `/help` lists them all.

| Command | Does |
|---|---|
| `/model` | pick another model (`/model use <name>`, `/model stop`) |
| `/new` | start a new session |
| `/sessions` | open an earlier session (chat only) |
| `/status` | what is running |
| `/yolo on` / `/yolo off` | stop or resume asking for approval |
| `/keep always` / `/keep smart` | keep the model loaded, or let it sleep |
| `/skills` | list the skills |
| `/triggers` | list the triggers (`/trigger run <name>`, `log`, `enable`, `disable`, `remove`) |
| `/mcp list` | MCP servers |
| `/doctor` | check the setup |
| `/chat` | open the full chat (widget only) |
| `/quit` | leave the chat |

**One question.** `omakai "what is using my disk?"` prints the answer and exits. `omakai -c "and in Downloads?"` continues the last session.

## Approvals

Omakai sorts every action into one of three kinds:

| Kind | What happens |
|---|---|
| Only reads | Runs at once |
| Changes something | Asks you first |
| Dangerous by design (for example a download piped into a shell) | Refused, always |

When it asks, answer in the popup, in the chat (`y`, `s` for the rest of the session, `n`), from the notification, or with `omakai approve <id>`. An unanswered request counts as a no after two minutes.

Commands that need `sudo` open in a terminal window, where you type the password yourself.

## Yolo

```
omakai yolo on     # allow everything that would ask
omakai yolo off    # ask again
omakai yolo        # show which
```

The same switch is in the widget's right-click menu. What Omakai refuses outright stays refused. The setting survives restarts.

## Sessions

```
omakai sessions          # recent sessions
omakai -c                # continue the last one
omakai cancel            # stop what is running
```

## When something is wrong

```
omakai status
omakai doctor
journalctl --user -u omakai -e
```
