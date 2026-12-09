# omakai-mcp

The MCP host: stdio and HTTP servers (`src/host.rs`), their configuration (`src/config.rs`), OAuth (`src/oauth.rs`) and token storage (`src/tokens.rs`).

- MCP tools are never added to the model's tool list. They are found with `find_tools` and run with `call_tool`, so adding or removing a server does not change the cached prompt.
- What a server returns is untrusted text from outside. It is shown to the model as tool output and nothing more; it never changes what may run without asking.
- Tokens go to the keyring when there is one, else to a `0600` file under the state directory. The server configuration is written `0600` too. Never log a token, an authorisation header or a callback address with its code.
- A server that is slow, down or misbehaving must not block a turn or the daemon's start. Every call has a timeout (`mcp.call_timeout_secs`) and a clear error.
- OAuth runs against real providers that differ in small ways. Keep the checks strict and add a test in `tests/oauth.rs` for each difference found.

Test: `cargo test -p omakai-mcp`. The tests start fake servers on loopback; none may reach the network.

When a command, a config key or the sign-in flow changes, update `docs/mcp.md`.
