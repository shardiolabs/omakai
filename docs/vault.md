# Credential vault

Omakai includes an optional local credential vault so API tokens, keys, and web logins stay out of prompts, tool outputs, and session history.

- **Off by default.** The model sees no vault tools until you set `[vault] enabled = true` in `~/.config/omakai/config.toml` and restart `omakaid`.
- **Metadata and secrets are separate.** Entry metadata lives in `~/.config/omakai/vault.toml` (`0600`) and never contains secret values. Secret values live in the system keyring (`secret-tool` on Linux), falling back to one `0600` file per entry under `~/.local/state/omakai/vault-secrets/` (`0700`).
- **Origin-bound.** Entries can be bound to an exact canonical origin (`https://<host>[:port]`, or loopback `http://`). `login` entries always require `--origin`.
- **Always asks.** `vault__exec` always asks for confirmation—even with `yolo` on, `AllowSession`, channel yolo, or unattended triggers—and refuses commands blocked by the shell policy (`sudo`, `rm -rf /`, `curl ... | sh`, etc.).
- **Redacted output.** Before command output reaches the model or session database, raw, base64, hex, and URL-encoded forms of the injected secret are replaced with `[REDACTED:vault:<name>]`.

## Managing entries

Secrets are read from a hidden terminal prompt or stdin—never from command-line flags.

```
omakai vault add github --kind token --env GITHUB_TOKEN --origin https://api.github.com
omakai vault add docs-site --kind login --origin https://docs.example.com --username alice
omakai vault list
omakai vault check docs-site --origin https://docs.example.com/login
omakai vault remove github
```

Protected environment variables (`PATH`, `HOME`, `LD_*`, `DYLD_*`, `XDG_*`, `OMAKAI_*`, `HTTP_PROXY`, `BASH_ENV`, etc.) cannot be bound to vault entries.

## Enabling vault tools for the model

Add to `~/.config/omakai/config.toml` and run `omakai daemon restart`:

```toml
[vault]
enabled = true
timeout_secs = 60
output_bytes = 8000
```

When enabled, two deferred tools become discoverable via `find_tools` and `call_tool` (without changing the fixed six-tool prompt):

- `vault__list` (`ReadOnly`): lists entry names, kinds, origins, usernames, and environment variable names—never secret values.
- `vault__exec` (`Ask`, always asks): runs a shell command with one entry's secret injected into its configured environment variable, redacts the secret from stdout/stderr, and marks the output as untrusted external content.
