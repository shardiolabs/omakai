# omakai-vault

Optional local credential vault: metadata and secret storage (`src/store.rs`), RFC 6238 TOTP (`src/totp.rs`), output redaction (`src/redact.rs`) and the deferred tools (`src/tools.rs`: `vault__list`, `vault__request`, `vault__exec`).

- Opt-in (`[vault] enabled = false` by default). When off, `VaultHost` exposes no tools and the bundled `vault` skill is hidden so the cached prompt does not change.
- Vault tools stay deferred behind `find_tools` and `call_tool`; never add them to the fixed six-tool list.
- Metadata (`vault.toml`, `0600`) never holds secret values. Secrets go to the system keyring (`secret-tool` on Linux, `security -i` on macOS — over stdin, never `argv`), with an atomic `0600` file fallback in a `0700` directory under the state directory.
- A stored secret is an envelope, not the bare value: `omakai-vault-v1:` followed by lowercase hex of the JSON `{"rev", "origin", "secret"}` (`wrap_secret`). `rev` is the entry's number in the `[revisions]` table of `vault.toml`, raised on every `add`, so a secret is only read with the metadata it was saved for (a mismatch is "updated concurrently", never a password for another origin). It is printable ASCII on purpose: every backend passes the value as text (`secret-tool` over stdin and stdout, a file read as UTF-8), and `security find-generic-password -w` prints a value holding any other byte as hex instead of the value. Do not put a control character or raw secret bytes in it.
- Upgrade and rollback. An entry with no revision was written before envelopes and its value is the bare secret: it is read as before (`unwrap_secret`) and gets an envelope the next time it is saved; nothing is migrated at start. An entry that has a revision must have an envelope, so a bare value there is an error that says to re-add it. Going back to an older version works only while no entry was saved by the new one: the older version refuses to read a `vault.toml` that has `[revisions]` (it fails closed and says the file could not be parsed), and it knows nothing of envelopes. To go back, remove `[revisions]` and re-add the entries saved by the new version.
- A login refusal is shown to the model, so `login_bound_to` names the entry and its bound origin and never the page it was asked for.
- `vault__exec` always asks (`always_ask = true`), refuses `login` entries, refuses commands over 240 characters or containing anything outside printable ASCII (control characters and Unicode format characters can hide or reorder what the approver sees), and refuses commands denied by `omakai-omarchy`'s shell policy.
- Approval and execution must resolve the same entry. `risk_in_session` and `call` both check the calling session's session-only entry before `vault.toml`, refuse ambiguous cross-session lookups when no session is given, and refuse if the entry changed after approval or resolves to `login`.
- An entry name from the model is escaped (`shown_name`) before it reaches a summary or an error: a refused call is still shown to the user.
- `vault__request` prompts by itself, so it refuses in an unattended run and from a read-only channel (`ToolCtx.read_only`).
- Output redaction is a safety net, not a guarantee; keep `vault__exec` output marked untrusted. The approval reason says so.

Test: `cargo test -p omakai-vault`. Use `MemorySecretStore`, `FileSecretStore` or fake keyring scripts in `tests/vault.rs`; tests must pass on Linux and macOS without a desktop keyring.

When a vault command, kind, config key or approval rule changes, update `docs/vault.md` and `docs/configuration.md`.
