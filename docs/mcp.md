# MCP servers

Omakai can use tools from MCP servers, local or remote. You choose which.

```
omakai mcp list
omakai mcp add docs https://example.com/mcp
omakai mcp add files -- npx -y files-server
omakai mcp add files "npx -y files-server" --env ROOT=/srv/files
omakai mcp add files "node /srv/mcp/files-server.js" --sandbox --sandbox-rw ~/workspace --no-net
omakai mcp login docs          # sign in to a remote server in the browser
omakai mcp disable docs
omakai mcp enable docs
omakai mcp remove docs
```

A URL adds a remote server; a command line adds a local one that Omakai starts itself.

MCP tools are not put in the model's prompt. Omakai searches them when a request needs one, so adding servers does not slow down ordinary questions. Calling an MCP tool asks for approval like any other action that can change something.

Because MCP tool outputs and tool descriptions come from an external server, once an MCP tool (or `find_tools` listing MCP tools) returns data in a session, Omakai asks for approval before any further state-changing action for the rest of that session — even with `yolo` on (on the desktop or on a channel), and `s` / `always` applies once only. Triggers are unaffected (allow-listed commands still run; anything else is still refused). Note that MCP tools a server marks read-only (`read_only_hint`) still run without asking unless overridden below. Set `ask_after_untrusted = false` under `[approvals]` in `config.toml` to disable this check.

Remote servers that need it are signed in to with OAuth; tokens are kept on this machine.

## Per-server approval overrides

In `~/.config/omakai/mcp.toml`, each `[servers.<name>]` table accepts `always_ask` and `deny` lists. Entries match a raw tool name (`read_file`), a prefixed name (`files__read_file`), or `"*"` for every tool on that server:

```toml
[servers.files]
command = "npx"
args = ["-y", "@modelcontextprotocol/server-filesystem", "/srv/files"]
always_ask = ["read_file"]
deny = ["delete_file"]
```

`deny` takes precedence over `always_ask` and blocks a tool even when the server marks it read-only (`read_only_hint`). `always_ask` overrides `read_only_hint`, requires approval even with `yolo` on, and is always refused in unattended runs. After editing `mcp.toml`, run `omakai skill reload`, which re-reads the MCP servers too.

## Sandboxing local servers

On Linux, local stdio MCP servers always run with `PR_SET_NO_NEW_PRIVS` so they cannot escalate privileges via setuid or file-capability binaries (which also means helpers such as rootless `podman run` cannot elevate privileges).

To also wrap a local stdio server with Linux `bwrap` (bubblewrap), pass `--sandbox` (plus optional `--sandbox-rw <path>`, `--sandbox-ro <path>`, and `--no-net`) when adding it, or set `sandbox = true`, `sandbox_rw = ["/abs/path"]`, `sandbox_ro = ["/abs/path"]`, and `sandbox_no_net = true` in `~/.config/omakai/mcp.toml`. The CLI resolves relative and `~` paths against your current directory; paths written directly in `mcp.toml` must be existing absolute paths.

The `bwrap` sandbox runs with `--die-with-parent`, `--unshare-pid`, read-only `/`, a private `/tmp`, and masks `/run/user` (blocking Hyprland, D-Bus, and `omakaid` sockets) plus `~/.ssh`, `~/.gnupg`, `~/.aws`, `~/.config/omakai`, and `~/.local/state/omakai`. Other files under `/` and `$HOME` remain readable, and network access stays enabled unless `--no-net` / `sandbox_no_net = true` is set.
