# omakai-spaces

Persistent local Spaces, versioned Artifacts (`src/store.rs`), deferred tools (`src/tools.rs`), loopback preview server (`src/serve.rs`), and chromeless launcher (`src/open.rs`).

- Space and artifact slugs are strictly `[a-z0-9][a-z0-9_-]{0,47}` (`check_slug`), and artifact extensions come from `ALLOWED_FORMATS` (`normalize_format`). Never accept `/`, `\`, leading `.`, or symlinks that escape the Space's `artifacts/` directory.
- Space directories are created `0700` and files `0600` on Unix. Previous artifact revisions are snapshotted automatically under `artifacts/.history/`.
- The six tools (`space__list`, `space__read`, `artifact__list`, `artifact__read`, `artifact__write`, `artifact__open`) stay deferred behind `find_tools` / `call_tool` via `SpacesHost` so the fixed 6-tool prompt prefix never changes. Reads are `ReadOnly`; writes and opens are `Ask`; all six override `returns_untrusted()` to `Some(false)` because they operate only on the user's local Spaces store.
- Every loopback listener (`AllSpaces`, `SingleSpace`, `Sandbox`) rejects any request whose `Host` header is missing, duplicated, or not strictly `127.0.0.1:<own port>` or `localhost:<own port>`.
- Every API, viewer, and file route requires a 128-bit random token checked in constant time; `POST` routes also require a matching loopback `Origin` or `X-Omakai-Token`.
- Never pass a `/t/<token>/...` URL on a browser command line or print it in `omakai artifact open` output: issue a short-lived, single-use `/open/<ticket>` launch URL (`POST /t/<token>/api/ticket` or `ArtifactServer::issue_*_ticket`) that redeems once via `302 Found` with `Cache-Control: no-store` and `Referrer-Policy: no-referrer`. `open_webapp` and `open_default` refuse `/t/` URLs directly as defense in depth.
- Executable HTML/SVG previews in multi-space mode are served only from the separate sandbox loopback origin (`/s/<space-token>/<file>`) inside `<iframe sandbox="allow-scripts allow-same-origin">` with a strict `Content-Security-Policy` blocking external requests and cross-Space access.

Test: `cargo test -p omakai-spaces`.

When Space behaviour, CLI commands, or server security properties change, update `docs/spaces.md`.
