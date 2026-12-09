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

`deny` takes precedence over `always_ask` and blocks a tool even when the server marks it read-only (`read_only_hint`). `always_ask` overrides `read_only_hint`, requires approval even with `yolo` on, and is always refused in unattended runs. After editing `mcp.toml`, run `omakai daemon restart` to apply the change.

## Resources and prompts

Some servers offer more than tools: resources (files, notes or records to read) and prompts (ready-made instructions). For a server that says it has them, Omakai adds up to four tools, found and run like the server's own:

| Tool | What it does |
|---|---|
| `<name>__list_resources` | Lists the server's resources and resource templates |
| `<name>__read_resource` | Reads one resource by its URI |
| `<name>__list_prompts` | Lists the server's prompts and their arguments |
| `<name>__get_prompt` | Fetches one prompt by name |

The two list tools run without asking, like a tool the server marks read-only. Reading a resource or fetching a prompt asks for approval, because the model chooses the address or the arguments that are sent to the server. `always_ask` and `deny` apply to them too, under the names `list_resources`, `read_resource`, `list_prompts` and `get_prompt`. What they return is treated like any other MCP output: it is cut to the usual size, binary content is left out, and it counts as data from outside (see above).

A server can change its tools while it runs. When it says so, Omakai reads its list again; nothing needs restarting.

## When a server stops

If a server that was connected stops or loses its connection, Omakai connects it again in the background. Your requests do not wait for that: the tools of the other servers stay available, and the stopped server's tools come back once it is connected. A local server is started again with the same command and the same sandbox.

It waits 1 second before the first try and twice as long before each next one (1, 2, 4, 8, 16 seconds). After 5 failed tries in a row it gives up and the server stays in `error`. `omakai mcp list` says where it stands:

```
docs  error  http  0 tools  https://example.com/mcp (the server stopped. Reconnecting in the background. To restart it now: omakai mcp enable docs)
```

To connect it again yourself, at any time and after it gave up:

```
omakai mcp enable docs
```

A server that never connected, was disabled, or needs a login is not retried.

A call that was in progress when the connection dropped is repeated only when that is safe: when the tool only reads and is not in `always_ask`, or when the call had not been sent yet. A tool that can change something is never run a second time. Omakai then reports that the call lost its connection and may have run already; check what it changed before asking for it again.

## Sandboxing local servers

On Linux, local stdio MCP servers always run with `PR_SET_NO_NEW_PRIVS` so they cannot escalate privileges via setuid or file-capability binaries (which also means helpers such as rootless `podman run` cannot elevate privileges).

To also wrap a local stdio server with Linux `bwrap` (bubblewrap), pass `--sandbox` (plus optional `--sandbox-rw <path>`, `--sandbox-ro <path>`, and `--no-net`) when adding it, or set `sandbox = true`, `sandbox_rw = ["/abs/path"]`, `sandbox_ro = ["/abs/path"]`, and `sandbox_no_net = true` in `~/.config/omakai/mcp.toml`. The CLI resolves relative and `~` paths against your current directory; paths written directly in `mcp.toml` must be existing absolute paths.

The `bwrap` sandbox runs with `--die-with-parent`, `--unshare-pid`, read-only `/`, a private `/tmp`, and masks `/run/user` (blocking Hyprland, D-Bus, and `omakaid` sockets) plus `~/.ssh`, `~/.gnupg`, `~/.aws`, `~/.config/omakai`, and `~/.local/state/omakai`. Other files under `/` and `$HOME` remain readable, and network access stays enabled unless `--no-net` / `sandbox_no_net = true` is set.
