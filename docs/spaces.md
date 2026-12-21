# Spaces and Artifacts

Omakai includes local-first **Spaces** (persistent project workspaces) and **Artifacts** (versioned deliverables stored as plain files inside a Space).

- **Space** = the project container (`~/.local/share/omakai/spaces/<slug>/`), holding `space.toml`, optional pinned instructions (`INSTRUCTIONS.md`), and all artifacts for that topic.
- **Artifact** = a living, versioned file inside a Space (`artifacts/<name>.<ext>`), such as a Markdown itinerary, CSV table, JSON dataset, SVG diagram, or interactive HTML dashboard. Every update snapshots the previous version under `artifacts/.history/`.
- **Unified right-side Preview Panel (zero CLI commands, zero browser chrome):** `omakaid` hosts a token-authenticated loopback HTTP server (`127.0.0.1`, `Cache-Control: no-store`) for the chromeless Preview Panel and sibling artifact previews. It renders:
  - **HTML / SVG** interactively inside a cross-origin sandboxed iframe scoped to that Space (sibling `fetch('./data.json')` works, while scripts are kept from daemon APIs and from other Spaces' files, and may not fetch from other hosts; a script can still send the frame itself to another address, so open only HTML you trust) + `Code` + `Diff`,
  - **Markdown** in rendered `Preview` or `Code` + `Diff` mode,
  - **CSV** as a formatted table + `Code` + `Diff`,
  - **JSON / code / text** syntax-highlighted + `Diff`, with a one-click **`Edit`** button to open the file in your external editor (`omarchy-launch-editor`, `$VISUAL`, or system default).
- **Prompt-cache & safety friendly:** Space tools (`space__list`, `space__read`, `space__create`, `space__remove`, `artifact__list`, `artifact__read`, `artifact__diff`, `artifact__write`, `artifact__remove`, `artifact__open`) stay deferred behind `find_tools` / `call_tool`, leaving the fixed 6-tool prompt untouched. Active Space context goes into the new turn's `<context>` block, and `space__create` / `space__remove` / `artifact__write` / `artifact__remove` / `artifact__open` ask for approval (`Ask`). Removing or opening an artifact names the Space it is in, also when the request left the Space out.
- **Instructions are shown before they are written:** when `space__create` carries instructions, the question shows the text (the first 1,500 characters of a long one, with the number left out), says when it replaces the instructions the Space has, and is asked every time, also with bypass on. Instructions written this way count as text from outside: a later chat or trigger in that Space is given them, so its changes are asked about even with bypass on. Set them yourself with `omakai space instructions <name> "..."` and they are yours again. Creating an empty Space that already exists changes nothing and says so.
- **Links are not followed:** a symbolic link in a Space's `artifacts/` folder, in its `.history/`, or in place of `INSTRUCTIONS.md` is not listed, read, compared or kept as a revision. Put a copy of the file there instead.
- **Stored text is read as untrusted:** what `artifact__read`, `artifact__diff`, `artifact__list` and `space__read` return (file contents, titles, instructions) may have been saved by an earlier session from a web page or an MCP tool. Once one of them has returned output in a session, changes are asked about for the rest of that session even with bypass or session-allow on, the same as after MCP output (see `ask_after_untrusted` in [configuration](configuration.md)). Finding the tools, `space__list`, `space__create` and writing an artifact do not have this effect on the session that makes the call.

## Letting Omakai write artifacts

Spaces work from the chat, the command line and the widget as soon as Omakai is installed. Letting the model itself read and write artifacts is off until you turn it on:

```toml
[spaces]
tools = true
```

Then restart the daemon (`omakai daemon restart`). With it off, the model is told nothing about Spaces: no skill and no tools, so nothing changes for a setup that does not use them.

## In the TUI chat (`omakai`)

- `/spaces` (or `/space`) opens the Space switcher (`Enter` switches Space cleanly without crowding chat, `n` creates a new Space with instructions, `c` clears, `d` deletes).
- `/space <name>` switches directly to `<name>`; `/space off` detaches.
- `/space list`, `new`, `show`, `instructions` and `remove`, and `/artifact list`, `show`, `history`, `diff`, `open` and `remove`, run the `omakai space` and `omakai artifact` commands below and print what they say. `/space instructions <name>` prints the instructions; words after the name replace them.
- `/artifacts` browses artifacts in the active Space (`Enter` or `o` opens it in the right-side Preview Panel, or switches the open panel in place without duplicating windows; `d` deletes).
- **`Ctrl+O`** toggles the chromeless right-side **Preview Panel** open or collapsed (`omarchy-launch-webapp`, Chromium `--app=`, or chromeless Firefox — no tabs, no URL bar, no browser navigation). You can also collapse the panel from inside it with the **`×`** button, `Esc`, or `Ctrl+W`.
- **`Ctrl+A`** toggles an optional slim Space & Artifact list sidebar (`Alt+↑` / `Alt+↓` or `Ctrl+]` select an item, `Ctrl+O` toggles the right-side Preview Panel).

## From the command line

```
omakai space new japan-trip --description "October Tokyo + Kyoto" --instructions "Price everything in USD and JPY."
omakai space list
omakai space show japan-trip
omakai space instructions japan-trip "Prefer Shinkansen and IC card transit."

omakai --space japan-trip "Create a budget.json and an interactive dashboard.html that loads ./budget.json"
omakai artifact list japan-trip
omakai artifact show japan-trip itinerary --version 1
omakai artifact diff japan-trip itinerary
omakai artifact history japan-trip itinerary
omakai artifact open japan-trip dashboard
omakai artifact serve japan-trip --open dashboard
```

A scheduled [trigger](triggers.md) can run in a Space: `omakai trigger add <name> --every 1d --prompt '<request>' --space <slug>`. It gets the Space's instructions; with `[spaces] tools = true` it can also read the artifacts, and write one only when an `--allow` pattern covers it, such as `--allow 'artifact write <slug>/<file>*'`.

## Local preview server and security

When `[spaces] artifact_server = true` (the default), `omakaid` listens on loopback (`127.0.0.1`) with two ephemeral ports. Other local accounts on the same machine can connect to those loopback ports and are stopped only by the per-daemon token and single-use launch tickets.

- **Viewer and API port** (`/t/<token>/...`): serves the Preview Panel UI and local panel/editor/voice APIs (`POST /t/<token>/api/transcribe` transcribes uploaded or recorded audio via `superwhisper`, and `POST /t/<token>/api/ask` submits a desktop prompt from the Voice bar or the **Image** button with inline base64 PNG/JPEG/WebP/GIF uploads; server-side file paths are refused). The random 128-bit per-daemon token is returned to local clients over the `0600` per-user `omakaid.sock` as `artifacts_url` (including `omakai status --json`) and is never written to logs, model transcripts, or `omakai artifact open` output. Every request checks the `Host` header against the listener's own loopback port (blocking DNS rebinding), and `POST` routes require a matching loopback `Origin` or `X-Omakai-Token`.
- **Single-use launch tickets** (`/open/<ticket>`): browser launches (`omakai artifact open`, the TUI `Ctrl+O` panel, `artifact__open`, and `omakai artifact serve --open`) request a short-lived, single-use ticket bound to one target and pass `/open/<ticket>` on the browser command line instead of the daemon token. The server redeems the ticket once with a `302 Found` redirect (`Cache-Control: no-store`, `Referrer-Policy: no-referrer`) to `/t/<token>/view/<space>/<file>`, and refuses reused or expired tickets. Two limits follow from this. The ticket is on the browser's command line for a moment, so another local account that sees it in the process list could redeem it before the browser does; the browser then gets a `403` and the panel does not open. And the redirect target contains the daemon's token, so after the ticket is redeemed the token is in that browser window's address and in its history.
- **Sandboxed artifact port** (`/s/<space-token>/<file>`): serves opened HTML and SVG artifacts inside a cross-origin `<iframe sandbox="allow-scripts allow-same-origin">` with a strict `Content-Security-Policy` (`connect-src 'self'`, `form-action 'none'`, `base-uri 'none'`). Each Space gets its own random token, so an opened HTML artifact can `fetch('./data.json')` within its own Space, while scripts cannot call `/api/*`, read other Spaces, or make external network requests.

To turn off the daemon's loopback HTTP server, set `artifact_server = false` under `[spaces]` in `~/.config/omakai/config.toml` and run `omakai daemon restart`. Artifacts remain plain files under `~/.local/share/omakai/spaces/<slug>/artifacts/` and can still be opened directly or served on demand with `omakai artifact serve <space>` (which exposes only that one Space; opened HTML there runs as a top-level page). That server has a token of its own, which lasts until you stop it. With `--open` the browser is started with a ticket and no URL is printed; without `--open` the command prints the full URL, token included, so that you can open it yourself. Treat that line as a secret while the server runs.

## Bar widget

The Quickshell bar widget lists your Spaces in Settings (`SPACES`). Selecting a Space attaches quick-ask turns (`omakai ask --space <name>`) to that Space and lists its artifacts for one-click opening. In the ask box, `/space <name>` picks the Space and `/space off` drops it, `/spaces` lists them and `/artifacts` lists their artifacts; the other `/space` and `/artifact` words run the commands above. When an answer saved an artifact, an `Open` button beside it shows it in the preview panel.

## In channels (Telegram and WhatsApp)

Send `/spaces` in a connected [channel](channels.md#browsing-spaces-and-artifacts-spaces) to list Spaces and the artifacts in them. That much is text in the chat and needs no setup.

Opening an artifact from the chat is off by default, and it is a different switch from the loopback server above. To turn it on:

```toml
[spaces]
remote_view = true
```

and start the daemon with `omakaid --tailscale` (or set `[browser] live_public_url` to your own HTTPS proxy), then run `omakai daemon restart`. An artifact then opens in a `Preview` / `Code` / `Diff` viewer: a Mini App on Telegram, a link on WhatsApp.

With `remote_view` on, every channel can read every Space from outside this machine, a read-only channel and one with `previews` off included. With it off nothing about Spaces is served beyond loopback: no address is published for it and no link is sent. The viewer page can be shown inside Telegram's web client and in no other site's page, and an artifact's files open only for a viewer page you opened, not for the link alone. See [the channels page](channels.md#browsing-spaces-and-artifacts-spaces) for who can use a link and how long it lasts.
