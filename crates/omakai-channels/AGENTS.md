# omakai-channels

Channels: chats that reach the daemon from outside the desktop. Their files (`src/store.rs`), the message loop (`src/runner.rs`), the manager, and one client per chat service (`src/whatsapp.rs`, `src/telegram.rs`).

- A message from a channel comes from outside the machine. A channel turn asks in the chat before any change, unless yolo is on (`omakai yolo on` covers the channels too, by the owner's decision) or that channel was set to yolo with `omakai channel approvals <name> yolo`. A read-only channel refuses every change whatever yolo says, and asking after untrusted output still applies. `runner.rs` sets `asking` on every prompt; nothing a chat message says may change it.
- An approval is answered only in the chat it was asked in, and only while it is pending. A stray "yes" must never approve a later request.
- A channel is a file in the config directory, `channels/<name>.toml`, with its key beside it in `channels/<name>.key`. Both are written private (`0600`) and atomically. A key never goes into the repository, a test, a fixture, a log line or an error message.
- What a channel remembers between runs is in the state directory: `channels/<name>.cursor` (where reading stopped) and `channels/<name>.session`. A cursor is JSON written with `store::write_private_atomic`, with the position under `offset`; a client adds its own keys beside it with `#[serde(default)]`. An unreadable cursor means a fresh start, never an error.
- A wrong key stays wrong: stop asking the service and tell the user how to set the channel up again. A network failure is retried with a growing wait.
- The model writes Markdown; each client turns it into what its chat app shows (`whatsapp.rs` has the conversion and its test). Replies stay short.
- A picture of the browser's page (`Preview`) goes to the person, never to the model, and only when the channel's `previews` key is on (off by default, and written to the file only when on, so an older daemon still reads it). The runner decides when (after a browser tool that changes the page finishes, with a gap between pictures); a client only knows how to send one (`send_preview`). It is taken and sent in a task beside the loop with a ten-second limit, never awaited while a turn runs: a stop or an approval question must not wait for a page or an upload. A stopped or failed turn sends none. A picture that cannot be sent is logged and dropped: it must not fail the turn or produce a chat message of its own. The caption carries the page's host, not its address.
- A link to the live view of the browser (`Preview::live_url`) rides on a picture, so it too exists only with `previews` on. The runner tells the host when a turn begins and ends (`browser_turn_started` with `may_control = false` for a read-only channel, `browser_turn_ended` on every way out), and asks for the link when a picture is ready; none of these may wait. A client shows the link (a button, a line in the caption) and never logs it, nor a service's answer that could repeat it.
- Every kind of channel is set up, stored, listed and removed the same way. What differs between services belongs in that service's client and in `service()` in the CLI, nowhere else.

Test: `cargo test -p omakai-channels`, against a fake service. No test may contact a real one.

When a command or a channel file key changes, update `docs/channels.md`.

## Adding a kind of channel

A new chat service is one new client behind the same loop. In order:

1. `src/<kind>.rs`: a struct that implements `Channel` (`receive`, `send`; `send_approval`, `send_preview`, `working` and `max_len` when the service has buttons, takes pictures, has a typing mark or a shorter limit). Its constructor takes the key, `base_url` and the cursor file, like the others. `receive` returns `ChannelError::Unauthorized` when the service refuses the key and `Temporary` for anything that may pass. Convert the model's Markdown to what the chat app shows, with a test.
2. Say who may write. If the service lets only the owner write (WhatsApp), nothing more is needed. If anyone can reach it (a Telegram bot), the allowed sender is a required key in the channel file, checked in `store::check`, and every message and button tap from anyone else is dropped in the client before it reaches the runner.
3. `src/store.rs`: add the kind to `KINDS`. Reuse the existing keys; add a key only when the service cannot work without it, with `#[serde(default)]`, and name the kind it is for in its comment. The key always goes in `<name>.key`. Nothing kind-specific goes in another file.
4. `src/manager.rs`: one more arm where the client is built. `src/lib.rs`: `pub mod <kind>`.
5. Leave `src/runner.rs` alone. Asking, approvals, `stop`, `/new` and splitting long replies live there so every channel gets them; a client that needs different behaviour gets a default method on `Channel`, not a branch in the runner.
6. CLI (`crates/omakai-cli`): one more arm in `service()` in `src/commands.rs` (the service's name, who can write, where the key comes from, what to do there after removing). A flag on `channel add` only for a key from step 3. No new subcommand.
7. `tests/channels.rs`: the client against a fake service on a local port: a message arrives, a reply is sent, a wrong key gives `Unauthorized`, the cursor survives a restart, and a sender who is not allowed is ignored.
8. Docs: one more column in the table in `docs/channels.md`, the key in "The file" if step 3 added one, and the service's name where `README.md`, `docs/usage.md` and `docs/install.md` list channels.
