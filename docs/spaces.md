# Spaces and Artifacts

Omakai includes local-first **Spaces** (persistent project workspaces) and **Artifacts** (versioned deliverables stored as plain files inside a Space).

- **Space** = the project container (`~/.local/share/omakai/spaces/<slug>/`), holding `space.toml`, optional pinned instructions (`INSTRUCTIONS.md`), and all artifacts for that topic.
- **Artifact** = a living, versioned file inside a Space (`artifacts/<name>.<ext>`), such as a Markdown itinerary, CSV table, JSON dataset, SVG diagram, or interactive HTML dashboard. Every update snapshots the previous version under `artifacts/.history/`.
- **Unified right-side Preview Panel (zero CLI commands, zero browser chrome):** `omakaid` automatically serves every Space on loopback (`127.0.0.1`, `Cache-Control: no-store`) with a unified chromeless Preview Panel at `/view/<space>/<file>` (and sibling files at `/spaces/<space>/<file>` so `fetch('./data.json')` works natively). It renders:
  - **HTML / SVG** interactively (same-origin iframe + `Code` + `Diff`),
  - **Markdown** in rendered `Preview` or `Code` + `Diff` mode,
  - **CSV** as a formatted table + `Code` + `Diff`,
  - **JSON / code / text** syntax-highlighted + `Diff`, with a one-click **`Edit ↗`** button to open the file in your external editor (`omarchy-launch-editor`, `$VISUAL`, or system default).
- **Prompt-cache & safety friendly:** Space tools (`space__list`, `space__read`, `artifact__list`, `artifact__read`, `artifact__write`, `artifact__open`) stay deferred behind `find_tools` / `call_tool`, leaving the fixed 6-tool prompt untouched. Active Space context goes into the new turn's `<context>` block, and `artifact__write` / `artifact__open` ask for approval (`Ask`).

## In the TUI chat (`omakai`)

- `/spaces` (or `/space`) opens the Space switcher (`Enter` switches Space cleanly without crowding chat, `n` creates a new Space with instructions, `c` clears, `d` deletes).
- `/space <name>` switches directly to `<name>`; `/space off` detaches.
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

## Bar widget

The Quickshell bar widget lists your Spaces in Settings (`SPACES`). Selecting a Space attaches quick-ask turns (`omakai ask --space <name>`) to that Space and lists its artifacts for one-click opening.
