# Credential vault

Omakai includes an optional local credential vault so API tokens, keys, and web logins stay out of prompts, tool outputs, and session history.

![In-chat Secure Store prompt and vault execution demo](vault-demo.gif)

- **Off by default.** The model sees no vault tools until you set `[vault] enabled = true` in `~/.config/omakai/config.toml` and restart `omakaid`.
- **Metadata and secrets are separate.** Entry metadata lives in `~/.config/omakai/vault.toml` (`0600`) and never contains secret values. Secret values live in the system keyring (`secret-tool` on Linux, Keychain via `security -i` on macOS—never passing secrets in command-line arguments), falling back to one `0600` file per entry under `~/.local/state/omakai/vault-secrets/` (`0700`). A secret saved by this version is stored encoded together with its entry's revision (the `[revisions]` table in `vault.toml`); entries saved by an older version keep working unchanged, but an older Omakai cannot read a vault once an entry has been saved by this one, so re-add those entries after going back. If the keyring cannot be reached, a secret is saved to the private file instead and read from there; `omakai vault remove <name>` then refuses while a secret may still be in the keyring, keeps the entry listed and says to run it again once the keyring is unlocked. If a secret no longer matches its entry (an update that did not finish), the error says to run `omakai vault add <name>` again.
- **Origin-bound.** Entries can carry a canonical origin (`https://<host>[:port]`, or loopback `http://`). `login` entries always require `--origin`, are refused by `vault__exec`, and can only be filled into a web page through `browser__fill_login` after verifying that the live tab's origin and form action match the entry's bound origin (the model never sees the password). For non-login entries (`api_key`, `token`, `totp`), any configured `--origin` is shown as a label in the `vault__exec` approval prompt; the user reviews the full shell command before allowing it.
- **Always asks.** `vault__exec` always asks for confirmation—showing the full single-line command without truncation (commands longer than 240 characters, or containing anything outside printable ASCII such as newlines, control characters, accented letters or invisible Unicode characters, are refused), even with `yolo` on, `AllowSession`, channel yolo, or unattended triggers—and refuses commands blocked by the shell policy (`sudo`, `rm -rf /`, `curl ... | sh`, etc.). This guarantee applies to `vault__exec` only: with `yolo` on, the plain `shell` tool can still run `omakai vault totp <name>`, read `0600` fallback files under `~/.local/state/omakai/vault-secrets/`, or call `secret-tool lookup` / `security` unasked.
- **Non-login shell and optional sandbox confinement.** `vault__exec` runs via `bash --noprofile --norc -c` with `BASH_ENV` cleared and an explicit `PATH`, so login and startup files (`~/.bash_profile`, `~/.profile`, `~/.bashrc`, `$BASH_ENV`) are never sourced while the secret is in the environment. When `[sandbox] shell = true` is set on Linux, `vault__exec` runs inside `bwrap` with the same confinement as `shell` (`--die-with-parent`, `--unshare-pid`, read-only `/`, private `/tmp`, and `--tmpfs` masks over `/run/user`, `~/.ssh`, `~/.gnupg`, `~/.aws`, `~/.config/omakai`, and `~/.local/state/omakai`). The injected secret is passed only through the child process environment (never in `bwrap` command-line arguments). Network access stays enabled by default (`[sandbox] unshare_net = false`) so commands can reach external APIs, and is dropped too if you explicitly set `[sandbox] unshare_net = true`.
- **Redacted output (safety net).** Before command output reaches the model or session database, raw, base64, hex, and URL-encoded forms of the injected secret are replaced with `[REDACTED:vault:<name>]`. Redaction is a best-effort safety net rather than a hard guarantee (transformed output such as `rev` or `cut` can bypass it), so always review the command in the approval prompt.

## Managing entries

### In the TUI chat (on-demand Secure Store & `/vault`)

Inside `omakai`, secrets are requested and stored fluidly during a conversation without ever exposing secret values to the model or transcript:

- **Automatic Secure Store prompt (`vault__request`):** when Omakai needs a credential that isn't in your vault yet, an inline **Secure Store** card appears right in the chat (`[Enter] Add secret   [Esc] Cancel`). Pressing `Enter` opens the pre-filled **Secure credentials store** sheet focused directly on the masked (`••••••`) secret/password field with a **`[x] Save to secure credentials store`** toggle (`Ctrl+T`).
  - When checked (default), the TUI stores the secret directly into your local vault (so it never crosses the daemon socket) and resumes the task automatically.
  - When unchecked, the secret crosses the local user-only Unix socket to `omakaid` in `SecretRespond`, is held in daemon memory for that session only (never written to disk), and is still redacted from command output. It is dropped when a channel's conversation ends (`/new`), after 8 hours without use, or when `omakaid` restarts.
- **Channels, bar widget, and `omakai status`:** When a remote channel turn (such as WhatsApp or Telegram) calls `vault__request`:
  - If `omakaid` runs with `--tailscale` (or `[browser] live_public_url` is the `https://` address of your own private proxy), the chat gets a link to a form: an **Enter credentials** button on Telegram, the link itself on WhatsApp. The form shows the entry, its kind and the site it is bound to; what you type goes over HTTPS to this machine and into the vault (or the daemon's memory for this conversation), never through the chat service or to the model, and the request goes on. Under `--tailscale` only the Tailscale user who owns this machine (or those in `live_allowed_users`) can open it. The link takes one secret, lasts 10 minutes at most, and stops working when the request is answered on the desktop, cancelled, or over. See [Entering a secret from the chat](channels.md#entering-a-secret-from-the-chat) for who can use it and its limits.
  - Otherwise, Omakai posts a notice in the chat telling you never to type passwords there and to open `omakai` on your desktop (or reply `stop` to cancel). Pending secret requests are listed on a `secret` line in `omakai status`, surface in the desktop TUI chat (`omakai`), and also appear as a masked **Secure Store** card inside the bar widget popup so you can enter or cancel them without leaving the desktop bar.
- **`/vault`** opens the interactive Vault overlay anytime: browse entries (`↑`/`↓`), press **`Enter`** (or `u`) to insert a safe non-secret reference (like `` Use vault entry `github` ($GITHUB_TOKEN) ``) into your prompt, press **`a`** to add an entry with a masked (`••••••`) secret input, or press **`d`** to remove one.
- **`/vault add [name]`** opens the masked Add form directly.
- **Secret-paste guard:** if you accidentally paste a standalone API key or private key (such as `ghp_...`, `sk-ant-...`, `sk-proj-...`, `AKIA...`, or a PEM private key) into the chat box, the TUI intercepts it into the masked Vault overlay instead of placing it in the chat input.
- **Vault approvals:** `vault__exec` approvals are tagged `[VAULT · always asks]` and only offer `[y]es (once)` / `[n]o` (never `[s]ession`). The approval says that the command's output goes to the model and that redaction cannot catch a transformed secret. If the terminal is too small to show the whole command, the chat says so and takes only `n` until the window is larger.
- **Desktop notification:** for a `vault__exec` approval the notification only says that an approval is waiting, with a Deny button. It cannot be allowed from there: answer in the chat or the bar popup, where the whole command is shown.
- **Read-only channels:** `vault__request` is refused in a chat from a channel set to `read-only`. Nothing is prompted for or stored.

### From the command line

Secrets are read from a hidden terminal prompt or stdin—never from command-line flags.

```
omakai vault add github --kind token --env GITHUB_TOKEN --origin https://api.github.com
omakai vault add docs-site --kind login --origin https://docs.example.com --username alice
omakai vault add github-2fa --kind totp --origin https://github.com --env GITHUB_TOTP
omakai vault totp github-2fa
omakai vault list
omakai vault check docs-site --origin https://docs.example.com/login
omakai vault remove github
```

For `--kind totp`, paste either a base32 TOTP secret or an `otpauth://totp/...` URI. `omakai vault totp <name>` prints the current 6-digit RFC 6238 code for you locally; when a `totp` entry is bound to `--env`, `vault__exec` computes and injects the live 6-digit code (never the raw seed) and redacts both from output.

Protected environment variables (`PATH`, `HOME`, `LD_*`, `DYLD_*`, `XDG_*`, `OMAKAI_*`, `HTTP_PROXY`, `BASH_ENV`, etc.) cannot be bound to vault entries.

## Enabling vault tools for the model

Add to `~/.config/omakai/config.toml` and run `omakai daemon restart`:

```toml
[vault]
enabled = true
timeout_secs = 60
output_bytes = 8000
```

While the vault is off, the bundled `vault` skill is left out too: the model is not told about it and `omakai skill list` does not show it.

When enabled, three deferred tools become discoverable via `find_tools` and `call_tool` (without changing the fixed six-tool prompt):

- `vault__list` (`ReadOnly`): lists entry names, kinds, origins, usernames, and environment variable names—never secret values.
- `vault__request`: pauses the turn and opens an inline **Secure Store** card so the user can enter a missing credential privately (saved to the vault or session-only) and automatically resume the task. Refused during unattended runs.
- `vault__exec` (`Ask`, always asks): runs a single-line shell command (at most 240 characters, printable ASCII only) via non-login `bash --noprofile --norc -c` (with `BASH_ENV` cleared) and one non-login entry's secret injected into its configured environment variable, redacts the secret from stdout/stderr, and marks the output as untrusted external content. When `[sandbox] shell = true` is set on Linux, runs inside `bwrap` with the same confinement settings as `shell` (passing the secret via the child environment, never in `argv`).
- When `[browser] enabled = true` is also on, `browser__fill_login` (`Ask`, always asks, never covered by site grants) becomes available to fill a `login` entry's username and password into a matching origin's login form without ever exposing the password to the model.
