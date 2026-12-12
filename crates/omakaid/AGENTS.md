# omakaid

The daemon: wiring (`src/lib.rs`, `src/main.rs`), the socket server (`src/server.rs`), the status hub and approvals (`src/hub.rs`), the model keeper (`src/keeper.rs`), and the deferred Omakai self-management tools (`src/self_tools.rs`).

- One daemon per user, on a unix socket in the runtime directory. It must start and answer `status` with no model, no Omarchy and no network; a missing piece becomes a state the clients show, not a failure to start.
- The server decides what a client may ask for. Fields that lower a safeguard (`asking`) are set here from where the request came from, never taken from the request.
- Where a session came from (`desktop`, `channel:<name>`, `trigger`) is decided here too, when its first turn arrives: a channel's own loop names the channel, a socket turn is the desktop's, or a trigger's when it is unattended. It is never read from the request and never changes. `tests/origin.rs` covers it.
- An approval nobody answers is denied when it times out: after `approvals.timeout_secs` at the desktop, after `approvals.channel_timeout_secs` in a channel. `0` (the default for a channel) means it waits; it is then ended by an answer, a `stop`, the client or the channel going away, or the daemon stopping, and a wait never allows anything. Which limit applies comes from where the running turn came from, as the server decided it (`begin_origin`), never from the request. A waiting approval holds no model slot, but its turn counts as busy, so the model is not put to sleep meanwhile. Yolo is remembered across restarts in the state directory; an approval marked `always_ask` asks even with yolo on, and cannot be allowed from the desktop notification, which may cut the command short.
- A new `State` changes what `hub.rs` reports and must be shown by the CLI, the chat and the bar widget in the same change.
- The keeper frees the model's memory when it is idle and loads it again when asked. A session marked busy is always released when its turn ends, including on an error and on a dropped client.
- Log what happened and what was decided, never message text, keys or tokens.

Test: `cargo test -p omakaid`. `tests/e2e.rs` runs a real daemon against fakes in a temporary directory, using the `OMAKAI_*_DIR` overrides.
