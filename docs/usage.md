# Using Omakai

## Ways to ask

**Bar widget.** Click the cube in the top bar and type. The answer appears in the popup; a second question continues the same conversation. Opening the popup also wakes a sleeping model, so it is usually ready before you finish typing. Right-click the widget, or press Settings, for models, the approval and sleep switches, and your triggers.

**Chat window.** `SUPER + ALT + O`, the Omakai entry in the Omarchy menu, or `omakai` in a terminal. The header shows the loaded model, how approvals are set, and the session. `Esc` stops the running answer.

## Slash commands

A line that starts with `/` is a command, in the chat and in the widget. Every `omakai` command works this way: `/yolo on` runs `omakai yolo on` and shows what it printed. In the chat, `Tab` finishes a command and `/help` lists them all.

| Command | Does |
|---|---|
| `/model` | pick another model (`/model use <name>`, `/model stop`) |
| `/vault` | open the credential vault overlay (`/vault add [name]`, `list`, `check`, `remove`) |
| `/new` | start a new session |
| `/sessions` | open an earlier session (chat only) |
| `/status` | what is running |
| `/yolo on` / `/yolo off` | stop or resume asking for approval |
| `/keep always` / `/keep smart` | keep the model loaded, or let it sleep |
| `/skills` | list the skills |
| `/triggers` | list the triggers (`/trigger run <name>`, `log`, `enable`, `disable`, `remove`) |
| `/mcp list` | MCP servers |
| `/channel list` | chats that reach Omakai (`/channel enable`, `disable`, `remove`, `approvals <name> ask\|yolo\|read-only`) |
| `/doctor` | check the setup |
| `/chat` | open the full chat (widget only) |
| `/quit` | leave the chat |

**One question.** `omakai "what is using my disk?"` prints the answer and exits. `omakai -c "and in Downloads?"` continues the last session.

**From your phone.** Connect a WhatsApp chat (`omakai channel add whatsapp`) or a Telegram bot (`omakai channel add telegram --chat-id <ID>`) and write to Omakai from anywhere. See [Channels](channels.md).

## Approvals

Omakai sorts every action into one of three kinds:

| Kind | What happens |
|---|---|
| Only reads | Runs at once |
| Changes something | Asks you first |
| Dangerous by design (for example a download piped into a shell) | Refused, always |

When it asks, answer in the popup, in the chat (`y`, `s` for the rest of the session, `n`), from the notification, or with `omakai approve <id>`. An unanswered request counts as a no after two minutes.

Some requests always ask, even with yolo on: a browser click, an MCP tool you set to `always_ask`, a command run with a vault secret, a change after untrusted content was read, a request from a channel. For these the notification only says that an approval is waiting and offers Deny. Allow them in the chat or the popup, where the whole command is shown.

After an MCP tool (or a `find_tools` search that returns MCP tool metadata) has returned output in a session, changes are asked about again for the rest of that session even if yolo or session-allow is on, and `s` applies once only. Set `ask_after_untrusted = false` under `[approvals]` in `config.toml` to turn this off.

Commands that need `sudo` open in a terminal window, where you type the password yourself.

A request that comes in over a channel is asked about in that chat: reply `yes` or `no` there.

## Yolo

```
omakai yolo on     # allow everything that would ask
omakai yolo off    # ask again
omakai yolo        # show which
```

The same switch is in the widget's right-click menu. What Omakai refuses outright stays refused. Once an MCP tool has returned output in a session, changes ask again for the rest of that session unless `ask_after_untrusted = false` is set under `[approvals]`. The setting survives restarts.

Yolo is for the desktop. A channel keeps asking in its chat until you change its mode: `omakai channel approvals <name> yolo` (skip asking), `ask` (ask again), or `read-only` (refuse all changes).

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
