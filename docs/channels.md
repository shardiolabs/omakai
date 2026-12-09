# Channels

A channel lets you talk to Omakai from outside the desktop. Supported transports are **WhatsApp Agents** and **Telegram Bots**: you write to your own bot/agent from your phone, and Omakai answers from your computer.

Nothing on your computer has to be reachable from the internet. Omakai connects outward and polls for messages.

## Before you connect one

- **It is not private like the rest of Omakai.** Messages to the chat and the answers pass through WhatsApp's or Telegram's servers and are not end-to-end encrypted.
- **It is a remote control.** Whoever holds your unlocked phone can ask your computer to do things. By default Omakai asks in the chat before anything changes the system, and waits for your yes.
- **The computer must be on.** A sleeping or powered-off computer does not answer; messages sent meanwhile are answered when it is back.

## Connect WhatsApp

WhatsApp is rolling the Agents feature out gradually, so you may not have it yet.

1. In WhatsApp: Settings, Agents, create an agent. Copy its API key (also in the agent's chat: Chat info, API key).
2. On the computer:

   ```
   omakai channel add whatsapp
   ```

   Paste the key when asked. It is not shown, and is stored in `~/.config/omakai/channels/whatsapp.key`, readable only by you.
3. Send the agent a message.

Only you can write to your agent, and it can only write back to you.

## Connect Telegram

Telegram bots work immediately without waiting for a feature rollout, support inline **Allow / Always / Deny** buttons, and are locked strictly to your numeric `chat_id` (messages from anyone else are ignored).

1. In Telegram, message `@BotFather`, run `/newbot`, and copy the bot token.
2. Find your numeric Telegram user ID (for example via `@userinfobot` or by messaging your bot and checking `getUpdates`).
3. On the computer:

   ```
   omakai channel add telegram --chat-id <YOUR_USER_ID>
   ```

   Pass `--read-only` to allow queries only and automatically deny every state-changing action from Telegram. Paste the bot token when asked; it is stored `0600` in `~/.config/omakai/channels/telegram.key`.
4. Send your bot a message.

## In the chat

| You send | What happens |
|---|---|
| Any request | Omakai does it and answers |
| `yes` / `no` | Answers a question about a change (`always`: yes for the rest of the conversation) |
| `stop` | Cancels the request that is running |
| `/new` | Starts a fresh conversation |

A conversation left alone for four hours starts fresh by itself. Only text messages are read for now.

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

Asking is separate from `omakai yolo`: with yolo on at the desktop, a channel still asks unless you set that channel to `yolo`. The mode is the `approvals` key in the channel's file, and works the same for every kind of channel. `omakai channel yolo <name> on|off` still works as an older spelling. Even when a channel is set to yolo, once an MCP tool has returned output in that session, state-changing actions ask in the chat for the rest of the session (set `ask_after_untrusted = false` under `[approvals]` to turn this off).

If the list says `key rejected`, generate a new API key in WhatsApp (or rotate your Telegram bot token with `@BotFather`) and run `omakai channel add ...` again. `unreachable` means the network or the chat service (WhatsApp or Telegram) is down; Omakai keeps trying.

## The file

`~/.config/omakai/channels/<name>.toml`:

```toml
kind = "telegram"              # or "whatsapp"
enabled = true
approvals = "ask"              # "ask", "yolo", or "read_only"
chat_id = 123456789            # required for telegram
new_session_after_hours = 4
```

After editing it by hand, run `omakai skill reload`, which re-reads channels too.
