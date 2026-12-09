# MCP servers

Omakai can use tools from MCP servers, local or remote. You choose which.

```
omakai mcp list
omakai mcp add docs https://example.com/mcp
omakai mcp add files -- npx -y files-server
omakai mcp add files "npx -y files-server" --env ROOT=/srv/files
omakai mcp login docs          # sign in to a remote server in the browser
omakai mcp disable docs
omakai mcp enable docs
omakai mcp remove docs
```

A URL adds a remote server; a command line adds a local one that Omakai starts itself.

MCP tools are not put in the model's prompt. Omakai searches them when a request needs one, so adding servers does not slow down ordinary questions. Calling an MCP tool asks for approval like any other action that can change something.

Because MCP tool outputs and tool descriptions come from an external server, once an MCP tool (or `find_tools` listing MCP tools) returns data in a session, Omakai asks for approval before any further state-changing action for the rest of that session — even with `yolo` on (on the desktop or on a channel), and `s` / `always` applies once only. Triggers are unaffected (allow-listed commands still run; anything else is still refused). Note that MCP tools a server marks read-only (`read_only_hint`) still run without asking. Set `ask_after_untrusted = false` under `[approvals]` in `config.toml` to disable this check.

Remote servers that need it are signed in to with OAuth; tokens are kept on this machine.
