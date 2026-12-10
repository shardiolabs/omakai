# MCP servers

Omakai can use tools from MCP servers, local or remote. You choose which.

```
omakai mcp list
omakai mcp add docs https://example.com/mcp
omakai mcp add docs https://example.com/mcp --header 'Authorization=Bearer ${secret:token}'
omakai mcp add files -- npx -y files-server
omakai mcp add files "npx -y files-server" --env ROOT=/srv/files
omakai mcp add files "node /srv/mcp/files-server.js" --sandbox --sandbox-rw ~/workspace --no-net
omakai mcp login docs          # sign in to a remote server in the browser
omakai mcp secret set docs token
omakai mcp secret list docs
omakai mcp secret clear docs token
omakai mcp disable docs
omakai mcp enable docs
omakai mcp remove docs
```

A URL adds a remote server; a command line adds a local one that Omakai starts itself.

MCP tools are not put in the model's prompt. Omakai searches them when a request needs one, so adding servers does not slow down ordinary questions. Calling an MCP tool asks for approval like any other action that can change something.

Because MCP tool outputs and tool descriptions come from an external server, once an MCP tool (or `find_tools` listing MCP tools) returns data in a session, Omakai asks for approval before any further state-changing action for the rest of that session — even with `yolo` on (on the desktop or on a channel), and `s` / `always` applies once only. Triggers are unaffected (allow-listed commands still run; anything else is still refused). Note that MCP tools a server marks read-only (`read_only_hint`) still run without asking unless overridden below. Set `ask_after_untrusted = false` under `[approvals]` in `config.toml` to disable this check.

## Headers and secrets

Remote servers that support OAuth are signed in to with `omakai mcp login <name>`. Tokens are kept in the keyring (through `secret-tool`) when there is one, else in a `0600` file under `~/.local/state/omakai/mcp-tokens/`.

A remote server that wants an API key or another header takes `--header KEY=VALUE` on `omakai mcp add`, once per header. Headers are for remote servers only; a local command takes `--env`.

A value given to `--header` or `--env` as plain text is stored as plain text in `~/.config/omakai/mcp.toml`. The file is written `0600`, but the key is there for anything that can read your files, and it was on the command line. To keep a key out of `mcp.toml`, store it as a secret and refer to it:

```
omakai mcp secret set docs token
omakai mcp add docs https://example.com/mcp --header 'Authorization=Bearer ${secret:token}'
```

`omakai mcp secret set` asks for the value without showing it, or reads one line from stdin; the value is never an argument. It needs a terminal: in the chat, `/mcp secret set` answers with the command to run instead. Secrets are kept where the OAuth tokens are, one set per server. The order does not matter: a server whose secret is missing says so in `omakai mcp list`, with the command to store it, and connects as soon as the secret is stored. A secret stored for a server that is not there yet is kept, and `omakai mcp secret set` says so, in case the name was mistyped.

```
omakai mcp secret list docs    # the names, never the values
omakai mcp secret clear docs token
```

Use single quotes around the header so the shell leaves `${...}` alone. The same can be written in `mcp.toml`:

```toml
[servers.docs]
url = "https://example.com/mcp"

[servers.docs.headers]
Authorization = "Bearer ${secret:token}"
X-Tenant = "${env:DOCS_TENANT}"
```

Two forms are replaced when the server connects, in `headers` and in `env`:

- `${secret:<key>}`: the secret stored under that name for this server.
- `${env:<NAME>}`: a variable from the daemon's environment.

Any other `${...}` is left as it is, so a value such as `p${w0rd!}x` works unchanged. To send the text `${secret:...}` or `${env:...}` itself, double the `$`: `$${secret:...}`.

Secret values are not shown by `omakai mcp list`, in errors or in the log. Removing a server forgets its login and its secrets.

A redirect to another host or port is refused, so a header is never sent anywhere but the server you added. If a server has moved, add it again with its new URL.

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

## Resources and prompts

Some servers offer more than tools: resources (files, notes or records to read) and prompts (ready-made instructions). For a server that says it has them, Omakai adds up to four tools, found and run like the server's own:

| Tool | What it does |
|---|---|
| `<name>__list_resources` | Lists the server's resources and resource templates |
| `<name>__read_resource` | Reads one resource by its URI |
| `<name>__list_prompts` | Lists the server's prompts and their arguments |
| `<name>__get_prompt` | Fetches one prompt by name |

The two list tools run without asking, like a tool the server marks read-only. Reading a resource or fetching a prompt asks for approval, because the model chooses the address or the arguments that are sent to the server. `always_ask` and `deny` apply to them too, under the names `list_resources`, `read_resource`, `list_prompts` and `get_prompt`. What they return is treated like any other MCP output: it is cut to the usual size, binary content is left out, and it counts as data from outside (see above).

A server can change its tools while it runs. When it says so, Omakai reads its list again; nothing needs restarting. The list is read at most once a second per server, however often the server says it changed. A tool's read-only mark comes from the server, so it can change this way too: when it does, the daemon's log has a warning that names the tool. To keep a tool asking whatever the server says, put it in `always_ask`.

## When a server stops

If a server that was connected stops or loses its connection, Omakai connects it again in the background. Nothing watches the connection: the stop is noticed the next time Omakai looks at the server, which is when the model searches for tools or calls one of the server's, or when you run `omakai mcp list`. Until then a stopped server still shows as `connected`. Your requests do not wait for the reconnection: the tools of the other servers stay available, and the stopped server's tools come back once it is connected. A local server is started again with the same command and the same sandbox.

It waits 1 second before the first try and twice as long before each next one (1, 2, 4, 8, 16 seconds). After 5 tries in a row it gives up and the server stays in `error`. A try that connects still counts until the connection has stayed up for a minute, so a server that starts and stops again at once is given up on in the same way instead of being started over and over. `omakai mcp list` says where it stands:

```
docs  error  http  0 tools  https://example.com/mcp (the server stopped. Reconnecting in the background. To restart it now: omakai mcp enable docs)
```

To connect it again yourself, at any time and after it gave up:

```
omakai mcp enable docs
```

A server that never connected, was disabled, or needs a login is not retried.

A call that was in progress when the connection dropped is repeated only when that is safe: when the tool only reads and is not in `always_ask`, or when the call had not been sent yet. A tool that can change something is never run a second time. Omakai then reports that the call lost its connection and may have run already; check what it changed before asking for it again. The first try, the reconnection and the repeat share one `call_timeout_secs`: a call never takes longer than that, repeated or not.

## Sandboxing local servers

On Linux, local stdio MCP servers always run with `PR_SET_NO_NEW_PRIVS` so they cannot escalate privileges via setuid or file-capability binaries (which also means helpers such as rootless `podman run` cannot elevate privileges).

To also wrap a local stdio server with Linux `bwrap` (bubblewrap), pass `--sandbox` (plus optional `--sandbox-rw <path>`, `--sandbox-ro <path>`, and `--no-net`) when adding it, or set `sandbox = true`, `sandbox_rw = ["/abs/path"]`, `sandbox_ro = ["/abs/path"]`, and `sandbox_no_net = true` in `~/.config/omakai/mcp.toml`. The CLI resolves relative and `~` paths against your current directory; paths written directly in `mcp.toml` must be existing absolute paths.

The `bwrap` sandbox runs with `--die-with-parent`, `--unshare-pid`, read-only `/`, a private `/tmp`, and masks `/run/user` (blocking Hyprland, D-Bus, and `omakaid` sockets) plus `~/.ssh`, `~/.gnupg`, `~/.aws`, `~/.config/omakai`, and `~/.local/state/omakai`. Other files under `/` and `$HOME` remain readable, and network access stays enabled unless `--no-net` / `sandbox_no_net = true` is set.
