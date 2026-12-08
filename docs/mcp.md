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

MCP tools are not put in the model's prompt. Omakai searches them when a request needs one, so adding servers does not slow down ordinary questions. Calling an MCP tool asks for approval by default (even if the server marks it read-only); to trust a server's `readOnlyHint` annotations, set `trust_read_only_hints = true` under `[servers.<name>]` in `mcp.toml`.

Remote servers that need it are signed in to with OAuth; tokens are kept on this machine.
