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
--auto             let the decision model of auto mode answer plain steps
--bypass             make changes without asking in the chat
```

**WhatsApp** is rolling the Agents feature out gradually, so you may not have it yet.

**Telegram** bots can be written to by anyone who finds them, which is why `--chat-id` is required. It is your numeric Telegram user ID: ask `@userinfobot`, or message your bot and look at `getUpdates`.

## In the chat

| You send | What happens |
|---|---|
| Any request | Omakai does it and answers |
| `yes` / `no` | Answers a question about a change (`always`: yes for the rest of the conversation). When the question is about a web site, `yes` covers that site until the answer arrives, and `always` keeps it allowed in every conversation, at the desktop too, until `omakai site remove <site>` is run on the computer; see [allowing a site](browser.md#allowing-a-site) |
| `stop` | Cancels the request that is running |
| `/new` or `/clear` | Starts a fresh conversation |
| `/mode` | Shows how this channel asks. On a writable channel, `/mode ask`, `/mode auto`, or `/mode bypass` switches its approval mode and starts a fresh conversation (without editing `config.toml`). A `read-only` channel cannot be changed from chat; use `omakai channel approvals <name> <mode>` on the computer |
| `/spaces` | Lists your [Spaces](spaces.md); pick one to list its artifacts. `/spaces <name>` goes straight to one. Opening an artifact from the chat needs `[spaces] remote_view`; see [below](#browsing-spaces-and-artifacts-spaces) |
| `/browser` | Sends a scoped HTTPS live browser link (`/s/<token>`) when `[browser] enabled` and `--tailscale` (or `live_public_url`) are on, even when continuous screenshot `previews` are off |
| `/screen` | Sends a scoped HTTPS live desktop and voice link (`/d/<token>`) when `[computer] enabled` and `remote_view` are on; see [below](#live-desktop-and-voice-screen) |

A conversation left alone for four hours starts fresh by itself. Text messages (on Telegram, replying to one of your own messages or one of the bot's messages includes a quoted excerpt for context; replying `yes`/`no` to an approval card or sending a slash command still acts as an approval or command, and quoting a bot message keeps post-untrusted approval protections on), images (PNG, JPEG, WebP, or GIF under 10 MiB, with an optional caption; forwarded to a vision-capable model and treated as untrusted input so approvals stay protected), voice notes (transcribed locally with `superwhisper` by default, up to 10 MiB, or forwarded directly as `input_audio` WAV clips up to 25 MiB when `[voice] native_audio = true` is set for native-audio models such as Fish Audio Realtime1-Mini Thinker; with `[voice.tts]` enabled and `reply_on_voice = true`, Omakai also sends a synthesized OGG/Opus voice reply — see [Voice and Fish Audio](voice.md)), and WhatsApp emoji reactions are read (reacting to an approval question answers that prompt; reacting to a regular message passes the reaction into the conversation; removing a reaction is ignored). While Omakai works on a message, the chat shows it as typing. The mark rests while a question to you or a request for a secret waits, and ends with the answer.

You can write again while Omakai is still working on a request:

- A plain message is added to the request that is running, and the model reads it before its next step. If it had just finished an answer, that answer is sent and the work goes on, so one request may bring more than one answer.
- A command such as `/new` or `/spaces` waits until the request ends, and so does anything sent after it, including a number that picks from the `/spaces` list. They then run in the order they were sent. A menu button tapped meanwhile does nothing; tap it again afterwards.
- `stop` cancels the request and drops what was waiting.
- A bare `yes` or `no` with no question waiting is not passed on; the chat says Omakai is still working.
- While a secret is being asked for, nothing typed in the chat is passed on, and a message sent just before the request is taken back, in case it was the secret.

A message that came too late to be added runs as the next request. When a message is not taken up at all (more than sixteen are waiting, or the request failed), the chat says so and you can send it again.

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

Or set `tailscale = true` under `[browser]` in `config.toml`. It is off by default. Omakai listens on this machine only (`127.0.0.1:18443`) and runs `tailscale serve --bg --https=8443` in front of it, so the page is reachable from your tailnet over HTTPS and never from the internet (Omakai does not use `tailscale funnel`). If Tailscale refuses, run `sudo tailscale set --operator=$USER` once. The rule is removed when the daemon stops. After a crash, the next start of `omakaid` turns off the rule on the port the last run recorded; to do it yourself, run `tailscale serve --https=8443 off`.

- Send `/browser` in the chat at any time (even with `previews = false`) to get an **Open live browser** button on Telegram or a link on WhatsApp, or let the assistant ask to send one via `browser__share_live` (which always asks for approval, is refused on `read-only` channels, desktop sessions, and triggers, and never exposes the viewer token to the model). When `previews = true`, each picture also carries the link, and while you have the page open Omakai sends no pictures.
- **Take control** makes Omakai wait while you tap, scroll and type on the page yourself; **Resume agent** hands it back. Control also goes back by itself when the request ends, or two minutes after you close the page. What you type goes to the browser only: not to the model, not to a log.
- **Approvals and mode.** On a writable channel, the live view header lets you switch the approval mode (`Ask`, `Auto`, or `Bypass`, without editing `config.toml`), and any pending approval for that channel appears above the dock with **Allow** (with an Allow/Always dropdown when Always is permitted) and **Deny**.
- **Stop task** (shown as **Close** once a request finishes) stops any running request, ends the live view, and closes the viewer window when the browser allows it.
- A link lasts across follow-up turns in the conversation so you can watch or guide the browser between turns. It stops working `share_ttl_secs` after your last request (15 minutes by default, configurable from 30 seconds to 2 hours), and two hours after it was made at the latest, however much you write; the next request that uses the browser sends a new one. When Omakai finishes the browser task (`browser__close_live`), or when you send `/new` or `/clear`, send `stop` after a link was sent, tap **Stop task** / **Close**, or start a fresh conversation after the idle timeout, the link ends immediately and closes the viewer window when the browser allows it. It also ends when another conversation starts using the browser while yours is idle.
- **One conversation at a time, with tab reset on handoff.** While one conversation's turn actively owns the managed browser (or holds live viewer control), any concurrent browser tool call or `/browser` request from a different conversation (another channel, the desktop, or a trigger) is refused with `"managed browser is currently in use"`. When managed browser ownership moves from one conversation (desktop, trigger, or channel) to another after a turn ends, the previous conversation's idle live view ends and existing tabs are closed and reset to `about:blank` before the new conversation runs.
- A read-only channel (`omakai channel approvals <name> read-only`), or `[browser] share_mode = "view"`, gets a link that can watch and stop, not take control, switch modes, or answer approvals (`share_mode = "off"` disables `/s/<token>` browser links altogether).
- Only the browser Omakai started itself is shown, and only web pages.

**Who can use the link.** The link is the first key: a link to the live view is made for one conversation and travels through Telegram or WhatsApp. The same server also hands out two other kinds of link, each with its own life: the form for a secret ([below](#entering-a-secret-from-the-chat), one secret, ten minutes) and, only with `[spaces] remote_view` on, the artifact viewer ([below](#browsing-spaces-and-artifacts-spaces), one Space for one channel, thirty minutes, not tied to a request). The second check described here applies to all three. With `--tailscale` there is a second check. Tailscale Serve tells Omakai which Tailscale user opened the page, and only the user who owns this machine gets in, so another person on a shared tailnet cannot use a forwarded link. To let other logins in, list them: `live_allowed_users = ["you@example.com"]` under `[browser]` replaces the owner. A request with no Tailscale user is refused, and that includes a device that is tagged instead of signed in as a user.

- A machine that is itself tagged has no owner. There the live view stays off until `live_allowed_users` is set; the log says so.
- The check is about other devices on the tailnet. A program already running on this machine can reach `127.0.0.1:18443` directly and claim any login, so there the link is the only key.
- While a link works, whoever passes both checks sees what the browser shows, signed-in pages too, and can take control of that browser with your logins. Do not forward the picture or the link.
- No other web site can show these pages inside one of its own. Only Telegram's web client (`web.telegram.org`) may, because that is how it opens the button; so a page that learned a link cannot put the live view under your finger and have you take control or stop the task without seeing it. No address of the link is ever sent on to another site.

Instead of Tailscale you can put your own HTTPS proxy in front of `127.0.0.1:18443` and set `live_public_url` to its `https://` address. Then the link is the only key and works from wherever that address is reachable: if that is the internet, so is the browser, for anyone who gets the link. Keep the proxy on a private network. `live_allowed_users` is still checked if you set it, against the `Tailscale-User-Login` header of each request; that protects only when your proxy sets the header itself and drops the one a client sends, as Tailscale Serve does.

### Entering a secret from the chat

When the [vault](vault.md) is on (`[vault] enabled = true`) and Omakai needs a credential during a request from a channel, the chat gets a link to a form instead of a note to go to the desktop. It uses the same server and the same setup as the live view: `--tailscale`, or your own proxy in `live_public_url`. It does not need the browser or `previews` to be on. With the vault on and the browser off, `--tailscale` still publishes the Tailscale Serve address, for this form only; the live view stays off.

- On Telegram the message has an **Enter credentials** button; on WhatsApp it carries the link. What you type goes over HTTPS to this machine and into the vault, or into the daemon's memory for this conversation if you untick saving. It does not pass through the chat service and the model never sees it.
- The form names the vault entry, its kind and the one site the secret will be bound to, as the vault will record them. The reason shown is the assistant's own wording, and a web page it has read can shape that wording. Check the entry and the site, and press **Cancel** if you did not expect the request.
- **Who can use the link** is the same as above, with both checks: the link, and under `--tailscale` (or with `live_allowed_users`) the Tailscale login of whoever opens it. With your own proxy and no `live_allowed_users`, the link is the only key; anyone who gets it within its ten minutes can put a secret of their choosing into that entry, so keep that proxy private. A proxy of your own may also write the link into its access log.
- A link takes one secret, once. It stops working when it is used or cancelled, when the request is answered on the desktop, when the request ends or is stopped, when the daemon stops, and after 10 minutes at the latest. When it runs out unanswered, or after five posts that fail, the request for the secret is cancelled and Omakai says so in the chat; ask again to get a new link. It can still be answered on the desktop until then.
- The link is offered only over HTTPS. With no `https://` address there is no link, and the chat is told to open `omakai` on the desktop.
- A read-only channel gets no link: it cannot ask for a secret at all.
- A secret can be up to about 4,000 characters. Add a longer one on the desktop with `omakai vault add`.

### Browsing Spaces and artifacts (`/spaces`)

Send `/spaces` in the chat to list your [Spaces](spaces.md), or `/spaces <name>` to go straight to one Space's artifacts. This starts no request and the model sees none of it.

- **Telegram**: each Space is a button. Tapping one lists its artifacts.
- **WhatsApp**: the Spaces come as a numbered list. Reply with the number, or send `/spaces <name>`. A number counts as a choice only in the message right after the list, within five minutes; after that, or after any other message, a number is an ordinary message again.

By default that is all: the names and versions, as text. Nothing is served and no link is sent.

**Opening an artifact from the chat** is off until you turn it on, because it lets a chat read your Spaces from outside this machine:

```toml
[spaces]
remote_view = true
```

It uses the same server and the same setup as the live view: `omakaid --tailscale`, or your own proxy in `live_public_url`. It does not need the browser, the vault or `previews` to be on; with only this on, `--tailscale` publishes the Tailscale Serve address for the artifact viewer alone. Run `omakai daemon restart` after changing it. Each artifact in the list is then a button that opens the viewer inside Telegram (`Preview`, `Code` and `Diff`, with a tab per artifact), or a link on WhatsApp.

- It is one switch for every channel. A read-only channel and a channel with `previews` off get links too: looking at an artifact changes nothing.
- A link shows one Space, read-only, to the channel it was sent to. It stops working after 30 minutes, when you send `/new` in that chat, when the channel is removed or disabled, and when the daemon stops. Send `/spaces` again for a new one.
- **Who can use the link** is the same as for the live view: the link, and under `--tailscale` (or with `live_allowed_users`) the Tailscale login of whoever opens it. With your own proxy and no `live_allowed_users` the link is the only key, so anyone who gets it can read that Space until it runs out.
- The page is told an artifact's name, format, version, date and size, and its content. It is not told where the files are on this machine.
- An HTML or SVG artifact may hold script the model wrote. It runs shut off from the rest of the server: it cannot reach the live view or the secret form, and it can load only files of its own Space. Its address holds the link's key, so a script in an artifact can read the other artifacts of that Space while the link works, and nothing else. The files themselves open only for the viewer page you opened: each opening gets a key of its own, so a link that got out does not let a page on another site read your artifacts through your browser.
- The `Preview` of an HTML or SVG artifact works in Telegram's web client (`web.telegram.org`) as in the app.

## Manage

```
omakai channel                      list channels and whether each is connected
omakai channel disable whatsapp     stop listening, keep the key
omakai channel enable whatsapp
omakai channel approvals whatsapp ask         ask in the chat before changes (the default)
omakai channel approvals whatsapp auto        let the decision model answer plain steps; see auto mode in usage.md
omakai channel approvals whatsapp bypass      make changes without asking
omakai channel approvals whatsapp read-only   answer questions only; refuse every change
omakai channel send whatsapp "Backup done"    send a message to the channel's own chat
omakai channel send telegram "Review request" --button-label "Open review" --button-url https://app.example.com/r/1
omakai channel send whatsapp --image <path> "<caption>"   send a PNG, JPEG or WebP picture (WebP is converted to JPEG when `magick` is installed)
omakai channel send whatsapp --file <path> "<caption>"    send any file as it is, up to 50 MiB
omakai channel remove whatsapp      disconnect and delete the key
```

`omakai bypass on` covers the channels too: while it is on, a channel in `ask` mode makes changes without asking, like the desktop. A `read-only` channel stays read-only. To skip asking in one channel only, leave bypass off and set that channel to `bypass`. This sets `approvals = "bypass"` in that channel's file. Changing a channel's mode starts a fresh conversation. A switch from a live viewer keeps the link open and lets any current turn finish under its original mode. Its reply cannot restore the old conversation. Even with bypass on, or a channel set to bypass, once an MCP or browser tool has returned output in that session, state-changing actions ask in the chat for the rest of the session (set `ask_after_untrusted = false` under `[approvals]` to turn this off).

If the list says `key rejected`, get a new key from the service (a new API key in WhatsApp, a new bot token from `@BotFather` in Telegram) and run the same `omakai channel add` command again. `unreachable` means the network or the chat service is down; Omakai keeps trying.

## The file

`~/.config/omakai/channels/<name>.toml`, the same for every kind:

```toml
kind = "whatsapp"              # or "telegram"
enabled = true
approvals = "ask"              # "ask", "auto", "bypass" or "read_only"
new_session_after_hours = 4
chat_id = 123456789            # telegram only, and required there
base_url = ""                  # another address for the service; empty for its own
previews = true                # send a picture of the page while Omakai works in the browser; left out means off
mini_app_origins = ["https://app.example.com"] # telegram only: exact https://host[:port] origins that open as Mini Apps in private chats
```

On Telegram, inline URL buttons sent with `omakai channel send --button-label ... --button-url ...` (up to three buttons, HTTPS only; assistant reply prose is never auto-converted into buttons) always display the destination host in the button label when cross-origin. In private chats (`chat_id > 0`), URLs matching the daemon's own live viewer origin, global `[channels.telegram] mini_app_origins` in `config.toml`, or per-channel `mini_app_origins` open as native Telegram Mini Apps (`web_app`); any other HTTPS URL opens as a standard Telegram `"url"` button with Telegram's domain confirmation prompt. Every origin listed in `[channels.telegram] mini_app_origins` or any channel's `mini_app_origins` is automatically added to `[browser] blocked_origins`, so `browser__*` agent tools and screenshots never read or operate on those origins in Omakai's browser.

After editing it by hand, run `omakai skill reload`, which re-reads channels too.

What Omakai remembers about a channel's conversation (where reading stopped, the current session) is in `~/.local/state/omakai/channels/`. `omakai channel remove` deletes it with the file and the key.

A channel's sessions are kept apart from the desktop's: `omakai sessions` and `omakai -c` leave them out. `omakai sessions --all` lists them as `channel:<name>`, and `omakai --resume <id>` opens one.

## Live desktop and voice (`/screen`)

When `[computer] enabled = true` and `[computer] remote_view = true` are set in `~/.config/omakai/config.toml` and `omakaid` is running with `--tailscale` (or `[browser] live_public_url`), sending `/screen` in Telegram or WhatsApp replies with a scoped HTTPS link (`/d/<token>`). A turn that runs a `computer__*` tool also sends the link automatically once per conversation:

- Telegram opens it as a native Mini App (`web_app` button); WhatsApp sends a clickable HTTPS link.
- The page uses the same Tailscale login check and token expiry as the browser live view, and is revoked on `/new`, `/clear`, `stop`, or channel shutdown.
- Approvals shown on `/d/<token>` are scoped strictly to that channel; desktop and other channels' approvals are hidden and cannot be answered there.
- Read-only channels get a watch-only link: they cannot take control, send desktop input, switch approval mode, or answer approvals.
