# Channels

A channel lets you talk to Omakai from outside the desktop. The first one is a WhatsApp chat: you write to your own agent from your phone, and Omakai answers from your computer.

Nothing on your computer has to be reachable from the internet. Omakai connects outward and waits for messages.

## Before you connect one

- **It is not private like the rest of Omakai.** Messages to the chat and the answers pass through WhatsApp's servers and are not end-to-end encrypted.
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
omakai channel yolo whatsapp on     stop asking in the chat before changes (off: ask again)
omakai channel remove whatsapp      disconnect and delete the key
```

Asking is separate from `omakai yolo`: with yolo on at the desktop, a channel still asks unless you turn yolo on for that channel. Even when a channel is set to yolo, once an MCP tool has returned output in that session, state-changing actions ask in the chat for the rest of the session (set `ask_after_untrusted = false` under `[approvals]` to turn this off).

If the list says `key rejected`, generate a new key in WhatsApp and run `omakai channel add whatsapp` again. `unreachable` means the network or WhatsApp is down; Omakai keeps trying.

## The file

`~/.config/omakai/channels/<name>.toml`:

```toml
kind = "whatsapp"
enabled = true
approvals = "ask"              # or "yolo"
new_session_after_hours = 4
```

After editing it by hand, run `omakai skill reload`, which re-reads channels too.
