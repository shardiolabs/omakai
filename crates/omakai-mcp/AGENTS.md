# omakai-mcp

The MCP host: stdio and HTTP servers (`src/host.rs`), their configuration (`src/config.rs`), OAuth (`src/oauth.rs`) and token storage (`src/tokens.rs`).

- MCP tools are never added to the model's tool list. They are found with `find_tools` and run with `call_tool`, so adding or removing a server does not change the cached prompt.
- What a server returns is untrusted text from outside. It is shown to the model as tool output and nothing more; it never changes what may run without asking.
- Tokens go to the keyring when there is one, else to a `0600` file under the state directory. The server configuration is written `0600` too. Never log a token, an authorisation header or a callback address with its code.
- A server that is slow, down or misbehaving must not block a turn or the daemon's start. Every call has a timeout (`mcp.call_timeout_secs`) and a clear error.
- A server that dropped is connected again by a background task with backoff and a limit (`ReconnectPolicy`). `tools()` and `list()` only start that task; they never wait for a connection. Nothing watches a connection: a drop is noticed by `tools()`, `list()` or a call, and `docs/mcp.md` says so.
- An attempt that connects still counts against the limit until the connection has stayed up for `stable_after` (`Slot::attempts`). Do not set the count to zero on connecting: a server that answers `initialize` and `tools/list` and then exits was started again forever, with no wait. Connecting by hand (add, enable, reload, login, a stored secret) makes a new slot and so starts the count again.
- A reconnection is applied only to the slot it was started for (`generation`). `NeedsLogin` ends the attempts and never opens a browser. `shutdown` and every change by hand cancel the server's reconnect task.
- `tools/list_changed` is answered by one reading of the list per server at a time, and at most one per `tools_refresh_interval`; what arrives meanwhile becomes one more reading. A server that sends the notification after every `tools/list` was listed thousands of times a second before this. The notification carries the generation of its connection: one from a replaced connection is dropped, and one from a connection that is not in `servers` yet is kept (`early_changes`) and read once it is.
- A refresh that changes a tool's read-only hint logs a warning naming the tool. The hint still decides the risk, so `always_ask` is what keeps a tool asking.
- A call is repeated after a lost connection only when the tool is read-only and not in `always_ask`, or the request was never sent. A tool that may change something is not run twice under one approval: it reports that it may have run. The request, the reconnection and the repeat share one deadline of `call_timeout_secs`.
- Resources and prompts are deferred tools like the rest (`<server>__read_resource`), offered only when the server advertises the capability. Only the two list tools are read-only: `read_resource` and `get_prompt` carry input the model chose, so they ask and are not repeated after a lost connection. Their output is untrusted and capped, and `always_ask` and `deny` apply to them.
- OAuth runs against real providers that differ in small ways. Keep the checks strict and add a test in `tests/oauth.rs` for each difference found.

Test: `cargo test -p omakai-mcp`. The tests start fake servers on loopback; none may reach the network.

When a command, a config key or the sign-in flow changes, update `docs/mcp.md`.
