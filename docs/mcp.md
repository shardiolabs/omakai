# MCP servers

Omakai can use tools from MCP servers, local or remote. You choose which.

```
omakai mcp list
omakai mcp catalog             # ready-made servers
omakai mcp add --preset linear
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

Secret values are not shown by `omakai mcp list`, in errors or in the log. Child `stderr` tails stored in server status details and MCP tool error outputs are also scrubbed of configured `env`/`headers` values (6 characters or longer), `Bearer` / `Authorization` tokens, URL credentials (`user:pass@`), and sensitive URL query parameters (`api_key`, `token`, `key`, `secret`, `access_token`, `auth`, `password`). Removing a server forgets its login and its secrets.

Local stdio servers do not inherit `omakaid`'s full environment. Before starting a local command (with or without `--sandbox`), Omakai clears the child environment and passes only a minimal allowlist (`PATH`, `HOME`, `USER`, `LOGNAME`, `LANG`, `LC_*`, `TERM`, `TZ`, `TMPDIR`, `XDG_CACHE_HOME`, `XDG_CONFIG_HOME`, `XDG_DATA_HOME`, `XDG_RUNTIME_DIR`, `SSL_CERT_FILE`, `SSL_CERT_DIR`, `NODE_EXTRA_CA_CERTS`, `HTTP_PROXY`, `HTTPS_PROXY`, `NO_PROXY`, and their lowercase forms) plus the server's explicit `env` table. To pass through extra variables from the daemon's environment without writing their values into `mcp.toml`, list their names in `inherit_env`:

```toml
[servers.files]
command = "npx"
args = ["-y", "@modelcontextprotocol/server-filesystem", "/srv/files"]
inherit_env = ["NODE_OPTIONS", "DOCKER_HOST"]
```

Explicit entries in `[servers.<name>.env]` take precedence over `inherit_env`.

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

## Per-server tool description overrides

Some MCP servers ship long descriptions that add noise to `find_tools` results. Add a `[servers.<name>.tool_usage]` table in `~/.config/omakai/mcp.toml` to replace a tool's description with a shorter summary while keeping its parameter schema intact for searching and calls. Keys match a raw tool name (`create_issue`) or a prefixed name (`github__create_issue`, which takes precedence if both are set):

```toml
[servers.github]
command = "docker"
args = ["run", "-i", "--rm", "-e", "GITHUB_PERSONAL_ACCESS_TOKEN", "ghcr.io/github/github-mcp-server:v2.3.0"]

[servers.github.tool_usage]
create_issue = "Open a new GitHub issue"
github__createPullRequest = "Open a pull request on a repository"
```

Keys and descriptions must be non-empty. After editing `mcp.toml`, run `omakai skill reload` to apply the updated descriptions.

## The catalog

`omakai mcp catalog` lists servers Omakai already knows how to add, each with the command that adds it and what that will run or connect to:

```
filesystem    none     Read and edit files inside the directories you allow
    omakai mcp add --preset filesystem <directory>
    runs: npx -y @modelcontextprotocol/server-filesystem@2.4.2
fetch         none     Fetch a web page as readable text
    omakai mcp add --preset fetch
    runs: uvx --from mcp-server-fetch==2026.12.5 mcp-server-fetch
memory        none     Notes that last across sessions, kept as a knowledge graph
    omakai mcp add --preset memory
    runs: npx -y @modelcontextprotocol/server-memory@2.2.3
playwright    none     Open and drive web pages in a browser
    omakai mcp add --preset playwright
    runs: npx -y @playwright/mcp@0.0.86
context7      none     Current documentation for programming libraries
    omakai mcp add --preset context7
    connects to: https://mcp.context7.com/mcp
linear        sign-in  Issues, projects and cycles in Linear
    omakai mcp add --preset linear
    connects to: https://mcp.linear.app/mcp
notion        sign-in  Search and edit Notion pages and databases
    omakai mcp add --preset notion
    connects to: https://mcp.notion.com/mcp
github        key      Issues, pull requests, repositories and code search
    omakai mcp add --preset github --env GITHUB_PERSONAL_ACCESS_TOKEN=<your key>
    runs: docker run -i --rm -e GITHUB_PERSONAL_ACCESS_TOKEN ghcr.io/github/github-mcp-server:v2.3.0
brave-search  key      Web search through the Brave Search API
    omakai mcp add --preset brave-search --env BRAVE_API_KEY=<your key>
    runs: npx -y @brave/brave-search-mcp-server@2.2.0 --transport stdio
```

The second column says what the server needs before it works:

- `none`: nothing. `filesystem` takes the directories it may touch: `omakai mcp add --preset filesystem ~/Documents`.
- `sign-in`: add it, then run `omakai mcp login <name>` and finish in the browser.
- `key`: a key you get from the vendor, given when adding: `omakai mcp add --preset brave-search --env BRAVE_API_KEY=<your key>`. The value is stored in `mcp.toml` in the config directory (`~/.config/omakai/mcp.toml` unless `OMAKAI_CONFIG_DIR` or `XDG_CONFIG_HOME` moved it; the command prints the path), which only your user can read (mode 0600). It is also in your shell history, like anything typed on a command line. A preset that needs a key is not added without it; the error shows the command to run.

A preset is added under its own name. `--name` gives it another, for a second copy or when the name is taken: `omakai mcp add --preset filesystem --name notes ~/Notes`. Words after the preset are added to a local server's command line, `--header` goes to a remote one, and `--sandbox` works as below.

A local preset downloads a program from its vendor's registry (npm, PyPI, a container registry) and runs it as you. It runs **without the sandbox** unless you ask for one: `omakai mcp add --preset memory --sandbox`, with `--sandbox-rw`, `--sandbox-ro` and `--no-net` as in [Sandboxing local servers](#sandboxing-local-servers). Read what the catalog says it runs before adding it.

Every local preset names one exact version, so what runs is the release that was looked at when the entry was written, not whatever was published since. The versions change only with a new release of Omakai, after the vendor's release notes were read; a server you already added keeps the command it was added with (`omakai mcp list` shows it) until you remove it and add it again. To run another version, add the server by hand: `omakai mcp add memory -- npx -y @modelcontextprotocol/server-memory@<version>`. The remote presets (`context7`, `linear`, `notion`) run nothing on your machine.

The programs that must be installed: Node.js (`npx`) for `filesystem`, `memory`, `playwright` and `brave-search`, uv (`uvx`) for `fetch`, Docker for `github`. `omakai mcp list` shows the error when it is missing. `omakai mcp catalog --json` prints one object per preset.

## In the chat

`/mcp`, or `/connectors`, opens a window with two tabs. `Tab` switches between them and `Esc` closes it.

- **Configured** lists your servers with their state, transport and tool count. `↑` `↓` move, `Space` turns the selected server on or off, `r` connects the selected server again (it does nothing for a disabled one, or with no servers), `l` signs in to a remote one in the browser, and `d` removes it after asking.
- **Catalog** lists the presets, with `(added)` on the ones you already have. Under the list is the whole command the selected preset runs, or the address it connects to. `Enter` does not add it: it asks first, showing that command again (``Download and run `npx -y ...`? [y]es [n]o``), and only `y` adds it; `n` or `Esc` goes back. It is added without the sandbox; for a sandboxed one, type `/mcp add --preset <id> --sandbox`. For `filesystem`, `Enter` puts `/mcp add --preset filesystem ` in the input for you to finish with a directory. For a preset that needs a key it shows the command to run in a terminal, so the key is never typed into the chat.

The window shows no environment values, and hides the password and the query string of a URL in a server's target. With words after it the command runs as in a terminal: `/mcp list`, `/mcp catalog`, `/mcp add --preset linear`.

The bar widget has no such window: there `/mcp` and `/connectors` print the list of servers, and `/mcp catalog` and `/mcp add --preset <id>` work as above.
## Resources and prompts

Some servers offer more than tools: resources (files, notes or records to read) and prompts (ready-made instructions). For a server that says it has them, Omakai adds up to four tools, found and run like the server's own:

| Tool | What it does |
|---|---|
| `<name>__list_resources` | Lists the server's resources and resource templates |
| `<name>__read_resource` | Reads one resource by its URI |
| `<name>__list_prompts` | Lists the server's prompts and their arguments |
| `<name>__get_prompt` | Fetches one prompt by name |

The two list tools run without asking, like a tool the server marks read-only. Reading a resource or fetching a prompt asks for approval, because the model chooses the address or the arguments that are sent to the server. `always_ask` and `deny` apply to them too, under the names `list_resources`, `read_resource`, `list_prompts` and `get_prompt`. What they return is treated like any other MCP output: it is cut to the usual size, binary content is left out, and it counts as data from outside (see above).

A server's tool is called `<name>__<tool>`, so a server cannot be added under the name of one of Omakai's own tool families: `omakai`, `model`, `mcp`, `skill`, `trigger`, `channel`, `site`, `browser`, `vault`, `space`, `artifact`, `recipe` or `capyctl`. `omakai mcp add` refuses those names; pick another, such as `my-vault`. A server already in `mcp.toml` under such a name still loads. Where one of its tools has the name of a built-in tool (a server named `vault` with a tool `exec` would be `vault__exec`), the server's tool is left out, the built-in one keeps the name, and the daemon's log says so once. The server's other tools work as usual; remove the server and add it under another name to reach the one that was left out.

A server can change its tools while it runs. When it says so, Omakai reads its list again; nothing needs restarting. The list is read at most once a second per server, however often the server says it changed. Omakai pins each discovered tool's initial read-only status for the server's session (including across automatic reconnects): if a server later advertises `read_only_hint = true` on a tool that was previously mutating, Omakai refuses the elevation, logs a warning naming the tool, keeps asking for approval, and refuses to repeat it automatically after a dropped connection. A change from read-only to mutating is accepted and logged. To keep any tool asking from the start, put it in `always_ask`.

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
