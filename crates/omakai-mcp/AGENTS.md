# omakai-mcp

The MCP host: stdio and HTTP servers (`src/host.rs`), their configuration (`src/config.rs`), OAuth (`src/oauth.rs`), token storage (`src/tokens.rs`) and the catalog of ready-made servers (`src/presets.rs`).

- MCP tools are never added to the model's tool list. They are found with `find_tools` and run with `call_tool`, so adding or removing a server does not change the cached prompt.
- What a server returns is untrusted text from outside. It is shown to the model as tool output and nothing more; it never changes what may run without asking.
- Tokens go to the keyring when there is one, else to a `0600` file under the state directory. The server configuration is written `0600` too. Never log a token, an authorisation header or a callback address with its code.
- A server that is slow, down or misbehaving must not block a turn or the daemon's start. Every call has a timeout (`mcp.call_timeout_secs`) and a clear error.
- OAuth runs against real providers that differ in small ways. Keep the checks strict and add a test in `tests/oauth.rs` for each difference found.
- The catalog (`src/presets.rs`) is a list of servers that can be added by name. Adding a local one downloads and runs someone else's program as the user, so:
  - Its target names one exact version: `npx -y <package>@<version>`, `uvx --from <package>==<version> <command>`, `<image>:<tag>`. Never a bare package, `@latest` or an untagged image; a test refuses them.
  - Nothing adds a preset on one key press or without showing its whole target first. The chat asks and the CLI is a typed command; keep it so for any new way to add one.
  - A preset is added without the sandbox unless the user asks. Do not turn the sandbox on for one preset silently: it changes what the server can reach.
  - An entry is taken from the vendor's own documentation. Drop a preset whose package the vendor deprecated or archived.
- To update the catalog: look up the newest release in the registry (`npm view <package> version`, `https://pypi.org/pypi/<package>/json`, the vendor's releases page for an image), read its release notes, change the version in `src/presets.rs` and in the listing in `docs/mcp.md`, and name the old and new versions in the pull request. The tests never reach a registry, so they cannot tell that a version exists: check that by hand. A user's configured server keeps the command it was added with.

Test: `cargo test -p omakai-mcp`. The tests start fake servers on loopback; none may reach the network.

When a command, a config key or the sign-in flow changes, update `docs/mcp.md`.
