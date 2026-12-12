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
| Answering a question about a change | Type `yes`, `no` or `always`, or react on the question with thumbs up, heart/star, or thumbs down | Tap Allow, Always or Deny, or type the answer |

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
| `yes` / `no` | Answers a question about a change (`always`: yes for the rest of the conversation). When the question is about a web site, `yes` covers that site until the answer arrives, and `always` keeps it allowed in every conversation, at the desktop too, until `omakai site remove <site>` is run on the computer; see [allowing a site](browser.md#allowing-a-site) |
| `stop` | Cancels the request that is running |
| `/new` | Starts a fresh conversation |
| `/spaces` | Lists your [Spaces](spaces.md); pick one to list and open its artifacts |

A conversation left alone for four hours starts fresh by itself. Text messages and WhatsApp emoji reactions are read (reacting to an approval question answers that prompt; reacting to a regular message passes the reaction into the conversation; removing a reaction is ignored). While Omakai works on a message, the chat shows it as typing. The mark rests while a question to you or a request for a secret waits, and ends with the answer.

Answers are shown in the chat app's own formatting: bold, code and links as the app writes them, and a table as one short block per row, since a phone has no room for columns. A table whose rows do not match its header is sent as it was written, so nothing is left out.

A question about a change is never reformatted. It shows the command exactly as it will run, character for character, so what you allow is what you read.

A question asked in a channel does not count as a no after two minutes, as one at the desktop does. It waits until you answer it or send `stop`, so you can answer after a meeting. While it waits the model stays loaded and the bar shows an approval waiting; it can also be answered at the desktop. To have an unanswered question count as a no after a while, set `channel_timeout_secs` under `[approvals]` in [`config.toml`](configuration.md).

## Seeing the browser

With [browser navigation](browser.md) on, a request from the chat can send Omakai to a web page. You are not at the screen, so the chat can get a picture of the page with its title and site name under it: after Omakai opens a page, and after a click, typed text, key press or history step changes it. Pictures are a few seconds apart at least; when the page changes faster than that, the last page is shown just before the answer. On Telegram the pictures of one turn replace each other in a single message.

Pictures are off until you ask for them: set `previews = true` in the channel's file, then run `omakai skill reload`.

- The picture shows what is on the page, signed-in pages too, since Omakai's browser keeps its logins. Like every answer it passes through the chat service.
- A picture never holds up the chat. One that takes longer than ten seconds to take and send is dropped, a question for approval goes before it, and a turn you stop shows nothing more.
- Pictures come only from the browser Omakai started itself. A browser of your own that Omakai is attached to (`attach_existing = true`) is never pictured.
- The picture is only for you: the model does not see it.

### Live view and takeover (`--tailscale`)

A picture is one moment. To watch Omakai's browser as it works from your phone, and to step in yourself (to sign in, say, or to pay), start the daemon with Tailscale:

```
omakaid --tailscale
```

Or set `tailscale = true` under `[browser]` in `config.toml`. It is off by default and needs `previews = true` on the channel. Omakai listens on this machine only (`127.0.0.1:18443`) and runs `tailscale serve --bg --https=8443` in front of it, so the page is reachable from your tailnet over HTTPS and never from the internet (Omakai does not use `tailscale funnel`). If Tailscale refuses, run `sudo tailscale set --operator=$USER` once. The rule is removed when the daemon stops. After a crash, the next start of `omakaid` turns off the rule on the port the last run recorded; to do it yourself, run `tailscale serve --https=8443 off`.

- On Telegram the picture gets an **Open browser** button; on WhatsApp the first picture of a request carries the link.
- **Take control** makes Omakai wait while you tap, scroll and type on the page yourself; **Resume agent** hands it back. Control also goes back by itself when the request ends, or two minutes after you close the page. What you type goes to the browser only: not to the model, not to a log.
- **Stop task** stops the request the link came with, like sending `stop`.
- A link is for one request. It stops working when that request ends or is stopped, and after 15 minutes at the latest; the next request gets a new one.
- A read-only channel (`omakai channel approvals <name> read-only`) gets a link that can watch and stop, not take control.
- Only the browser Omakai started itself is shown, and only web pages.

**Who can use the link.** The link is the first key: it is made for one request and travels through Telegram or WhatsApp. With `--tailscale` there is a second check. Tailscale Serve tells Omakai which Tailscale user opened the page, and only the user who owns this machine gets in, so another person on a shared tailnet cannot use a forwarded link. To let other logins in, list them: `live_allowed_users = ["you@example.com"]` under `[browser]` replaces the owner. A request with no Tailscale user is refused, and that includes a device that is tagged instead of signed in as a user.

- A machine that is itself tagged has no owner. There the live view stays off until `live_allowed_users` is set; the log says so.
- The check is about other devices on the tailnet. A program already running on this machine can reach `127.0.0.1:18443` directly and claim any login, so there the link is the only key.
- While a link works, whoever passes both checks sees what the browser shows, signed-in pages too, and can take control of that browser with your logins. Do not forward the picture or the link.

Instead of Tailscale you can put your own HTTPS proxy in front of `127.0.0.1:18443` and set `live_public_url` to its `https://` address. Then the link is the only key and works from wherever that address is reachable: if that is the internet, so is the browser, for anyone who gets the link. Keep the proxy on a private network. `live_allowed_users` is still checked if you set it, against the `Tailscale-User-Login` header of each request; that protects only when your proxy sets the header itself and drops the one a client sends, as Tailscale Serve does.

### Entering a secret from the chat

When the [vault](vault.md) is on (`[vault] enabled = true`) and Omakai needs a credential during a request from a channel, the chat gets a link to a form instead of a note to go to the desktop. It uses the same server and the same setup as the live view: `--tailscale`, or your own proxy in `live_public_url`. It does not need the browser or `previews` to be on. With the vault on and the browser off, `--tailscale` still publishes the Tailscale Serve address for this form (and `/spaces` artifact links when `[spaces] artifact_server` is enabled); the live browser view stays off.

- On Telegram the message has an **Enter credentials** button; on WhatsApp it carries the link. What you type goes over HTTPS to this machine and into the vault, or into the daemon's memory for this conversation if you untick saving. It does not pass through the chat service and the model never sees it.
- The form names the vault entry, its kind and the one site the secret will be bound to, as the vault will record them. The reason shown is the assistant's own wording, and a web page it has read can shape that wording. Check the entry and the site, and press **Cancel** if you did not expect the request.
- **Who can use the link** is the same as above, with both checks: the link, and under `--tailscale` (or with `live_allowed_users`) the Tailscale login of whoever opens it. With your own proxy and no `live_allowed_users`, the link is the only key; anyone who gets it within its ten minutes can put a secret of their choosing into that entry, so keep that proxy private. A proxy of your own may also write the link into its access log.
- A link takes one secret, once. It stops working when it is used or cancelled, when the request is answered on the desktop, when the request ends or is stopped, when the daemon stops, and after 10 minutes at the latest. When it runs out unanswered, or after five posts that fail, the request for the secret is cancelled and Omakai says so in the chat; ask again to get a new link. It can still be answered on the desktop until then.
- The link is offered only over HTTPS. With no `https://` address there is no link, and the chat is told to open `omakai` on the desktop.
- A read-only channel gets no link: it cannot ask for a secret at all.
- A secret can be up to about 4,000 characters. Add a longer one on the desktop with `omakai vault add`.

### Browsing Spaces and artifacts (`/spaces`)

Send `/spaces` in the chat to list existing [Spaces](spaces.md), or `/spaces <name>` to jump straight to one Space's artifacts.

- **Telegram**: `/spaces` sends inline buttons for each Space. Tapping a Space lists its artifacts as **Mini App** buttons that open the artifact viewer (`Preview`, `Code`, and `Diff`, with sibling artifact tabs) directly inside Telegram.
- **WhatsApp**: `/spaces` sends a numbered list; reply with the number (or `/spaces <name>`) to list the Space's artifacts with clickable HTTPS links that open the viewer in your browser.
- **Setup and access**: Artifact links use the same HTTPS server and Tailscale login checks as the live view (`omakaid --tailscale`, or `live_public_url`). Links expire after 30 minutes and are scoped to one Space (read-only). When `--tailscale` / `live_public_url` is off, `/spaces <name>` still lists the artifacts and their versions.

## Manage

```
omakai channel                      list channels and whether each is connected
omakai channel disable whatsapp     stop listening, keep the key
omakai channel enable whatsapp
omakai channel approvals whatsapp ask         ask in the chat before changes (the default)
omakai channel approvals whatsapp yolo        make changes without asking
omakai channel approvals whatsapp read-only   answer questions only; refuse every change
omakai channel send whatsapp "Backup done"    send a message to the channel's own chat
omakai channel send whatsapp --image <path> "<caption>"   send a PNG, JPEG or WebP picture (WebP is converted to JPEG when `magick` is installed)
omakai channel send whatsapp --file <path> "<caption>"    send any file as it is, up to 50 MiB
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
