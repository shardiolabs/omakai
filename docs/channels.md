# Channels

A channel lets you talk to Omakai from outside the desktop. Supported transports are **WhatsApp Agents** and **Telegram Bots**: you write to your own bot/agent from your phone, and Omakai answers from your computer.

Nothing on your computer has to be reachable from the internet. Omakai connects outward and polls for messages.

## Before you connect one

- **It is not private like the rest of Omakai.** Messages to the chat and the answers pass through WhatsApp's or Telegram's servers and are not end-to-end encrypted.
- **It is a remote control.** Whoever holds your unlocked phone can ask your computer to do things. By default Omakai asks in the chat before anything changes the system, and waits for your yes.
- **The computer must be on.** A sleeping or powered-off computer does not answer; messages sent meanwhile are answered when it is back.

## Connect one

Every channel is connected the same way: get a key from the chat service, give it to `omakai channel add`, then send a message.

| | WhatsApp | Telegram |
|---|---|---|
| Where the key comes from | Settings, Agents, create an agent, copy its API key (also in the agent's chat: Chat info, API key) | Message `@BotFather`, run `/newbot`, copy the bot token |
| Command | `omakai channel add whatsapp` | `omakai channel add telegram --chat-id <YOUR_USER_ID>` |
| Who can write to it | Only you: WhatsApp lets nobody else write to your agent | Only the chat in `--chat-id`; anyone else is ignored |
| Answering a question about a change | Type `yes`, `no` or `always` | Tap Allow, Always or Deny, or type the answer |

The command asks for the key. It is not shown while you paste it, and is stored in `~/.config/omakai/channels/<name>.key`, readable only by you. The channel's settings go in `<name>.toml` beside it.

These work for every kind of channel:

```
--name <name>      what to call it here (default: the service's name)
--key-file <file>  read the key from a file instead of asking
--read-only        answer questions only; refuse every change
--yolo             make changes without asking in the chat
```

**WhatsApp** is rolling the Agents feature out gradually, so you may not have it yet.

**Telegram** bots can be written to by anyone who finds them, which is why `--chat-id` is required. It is your numeric Telegram user ID: ask `@userinfobot`, or message your bot and look at `getUpdates`.

## In the chat

| You send | What happens |
|---|---|
| Any request | Omakai does it and answers |
| `yes` / `no` | Answers a question about a change (`always`: yes for the rest of the conversation) |
| `stop` | Cancels the request that is running |
| `/new` | Starts a fresh conversation |

A conversation left alone for four hours starts fresh by itself. Only text messages are read for now.

Answers are shown in the chat app's own formatting: bold, code and links as the app writes them, and a table as one short block per row, since a phone has no room for columns. A table whose rows do not match its header is sent as it was written, so nothing is left out.

A question about a change is never reformatted. It shows the command exactly as it will run, character for character, so what you allow is what you read.

## Seeing the browser

With [browser navigation](browser.md) on, a request from the chat can send Omakai to a web page. You are not at the screen, so the chat can get a picture of the page with its title and site name under it: after Omakai opens a page, and after a click, typed text, key press or history step changes it. Pictures are a few seconds apart at least; when the page changes faster than that, the last page is shown just before the answer. On Telegram, updates during one turn edit a single preview card in place.

Pictures are off until you ask for them: set `previews = true` in the channel's file, then run `omakai skill reload`.

- The picture shows what is on the page, signed-in pages too, since Omakai's browser keeps its logins. Like every answer it passes through the chat service.
- A picture never holds up the chat. One that takes longer than ten seconds to take and send is dropped, a question for approval goes before it, and a turn you stop shows nothing more.
- Pictures come only from the browser Omakai started itself. A browser of your own that Omakai is attached to (`attach_existing = true`) is never pictured.
- The picture is only for you: the model does not see it.

### Live view and takeover (`--tailscale`)

To watch the managed browser live from your phone and step in when needed (for example to sign in or handle a checkout), start the daemon with Tailscale enabled:

```
omakaid --tailscale
```

Or set `tailscale = true` under `[browser]` in `~/.config/omakai/config.toml`. Omakai binds a local viewer on `127.0.0.1:18443`, reads your node's MagicDNS hostname from `tailscale status --json`, and runs `tailscale serve --bg --https=8443` so traffic stays on your tailnet with Tailscale's automatic HTTPS certificates (grant operator access once with `sudo tailscale set --operator=$USER` if Tailscale asks).

- Without `--tailscale` (and without an explicit `https://` `live_public_url`), live streaming stays off and Telegram sends plain preview photos with no live button.
- With `--tailscale`, Telegram attaches an **Open browser** button to the preview card (opening the live viewer inside Telegram), and WhatsApp includes the link once per turn.
- Inside the live viewer, frames stream only while the viewer is open. **Take control** pauses Omakai's browser tool calls and lets you tap, swipe to scroll, navigate back/reload, and type directly into the managed browser until you tap **Resume agent**. **Stop task** cancels the active turn immediately.
- Live streaming and remote control only work on Omakai's managed browser (`attach_existing` is refused).

## Manage

```
omakai channel                      list channels and whether each is connected
omakai channel disable whatsapp     stop listening, keep the key
omakai channel enable whatsapp
omakai channel approvals whatsapp ask         ask in the chat before changes (the default)
omakai channel approvals whatsapp yolo        make changes without asking
omakai channel approvals whatsapp read-only   answer questions only; refuse every change
omakai channel remove whatsapp      disconnect and delete the key
```

`omakai yolo on` covers the channels too: while it is on, a channel in `ask` mode makes changes without asking, like the desktop. A `read-only` channel stays read-only. To skip asking in one channel only, leave yolo off and set that channel to `yolo`. The mode is the `approvals` key in the channel's file, and works the same for every kind of channel. `omakai channel yolo <name> on|off` still works as an older spelling. Changing a channel's mode starts a new conversation in it, so nothing allowed under the old mode carries over. Even with yolo on, or a channel set to yolo, once an MCP or browser tool has returned output in that session, state-changing actions ask in the chat for the rest of the session (set `ask_after_untrusted = false` under `[approvals]` to turn this off).

If the list says `key rejected`, get a new key from the service (a new API key in WhatsApp, a new bot token from `@BotFather` in Telegram) and run the same `omakai channel add` command again. `unreachable` means the network or the chat service is down; Omakai keeps trying.

## The file

`~/.config/omakai/channels/<name>.toml`, the same for every kind:

```toml
kind = "whatsapp"              # or "telegram"
enabled = true
approvals = "ask"              # "ask", "yolo" or "read_only"
new_session_after_hours = 4
chat_id = 123456789            # telegram only, and required there
base_url = ""                  # another address for the service; empty for its own
previews = true                # send a picture of the page while Omakai works in the browser; left out means off
```

After editing it by hand, run `omakai skill reload`, which re-reads channels too.

What Omakai remembers about a channel's conversation (where reading stopped, the current session) is in `~/.local/state/omakai/channels/`. `omakai channel remove` deletes it with the file and the key.

A channel's sessions are kept apart from the desktop's: `omakai sessions` and `omakai -c` leave them out. `omakai sessions --all` lists them as `channel:<name>`, and `omakai --resume <id>` opens one.
