# omakai-channels

Channels: chats that reach the daemon from outside the desktop. Their files (`src/store.rs`), the message loop (`src/runner.rs`), the manager and the WhatsApp client.

- A message from a channel comes from outside the machine. A channel turn asks in the chat before any change, even when yolo is on at the desktop. Only `omakai channel yolo <name> on` turns that off, for that one channel. `runner.rs` sets `asking` on every prompt; nothing a chat message says may change it.
- An approval is answered only in the chat it was asked in, and only while it is pending. A stray "yes" must never approve a later request.
- A channel is a file in the config directory, `channels/<name>.toml`, with its key beside it in `channels/<name>.key`. Both are written private (`0600`) and atomically. A key never goes into the repository, a test, a fixture, a log line or an error message.
- What a channel remembers between runs is in the state directory: `channels/<name>.cursor` (where reading stopped) and `channels/<name>.session`. A cursor is JSON written with `store::write_private_atomic`, with the position under `offset`; a client adds its own keys beside it with `#[serde(default)]`. An unreadable cursor means a fresh start, never an error.
- A wrong key stays wrong: stop asking the service and tell the user how to set the channel up again. A network failure is retried with a growing wait.
- The model writes Markdown; each client turns it into what its chat app shows (`whatsapp.rs` has the conversion and its test). Replies stay short.
- A new kind of channel is a new client beside `whatsapp.rs` behind the same loop. Keep the asking and approval logic in `runner.rs` so every channel gets it.

Test: `cargo test -p omakai-channels`, against a fake service. No test may contact a real one.

When a command or a channel file key changes, update `docs/channels.md`.
