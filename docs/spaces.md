# Spaces and Artifacts

Omakai includes local-first **Spaces** (persistent project workspaces) and **Artifacts** (versioned deliverables stored as plain files inside a Space).

- **Space** = the project container (`~/.local/share/omakai/spaces/<slug>/`), holding `space.toml`, optional pinned instructions (`INSTRUCTIONS.md`), and all artifacts for that topic.
- **Artifact** = a living, versioned file inside a Space (`artifacts/<name>.<ext>`), such as a Markdown itinerary, CSV table, JSON dataset, SVG diagram, or interactive HTML dashboard. Every update snapshots the previous version under `artifacts/.history/`.
- **Cross-referencing sibling artifacts:** all artifacts in a Space live side-by-side in the same `artifacts/` directory, so an HTML artifact (e.g., `dashboard.html`) can load sibling artifacts (`fetch('./data.json')`, `<img src="./diagram.svg">`, `<link href="./styles.css">`). When opened from chat (`Ctrl+O`) or via `omakai artifact open` / `omakai artifact serve`, Omakai serves the Space's `artifacts/` directory on loopback (`127.0.0.1`, `Cache-Control: no-store`) so browser `fetch()` works without `file://` CORS restrictions and refreshing picks up new edits immediately.
- **Prompt-cache & safety friendly:** Space tools (`space__list`, `space__read`, `artifact__list`, `artifact__read`, `artifact__write`) stay deferred behind `find_tools` / `call_tool`, leaving the fixed 6-tool prompt untouched. Active Space context goes into the new turn's `<context>` block, and `artifact__write` asks for approval (`Ask`) before writing.

## In the TUI chat (`omakai`)

- `omakai --space japan-trip` starts chat attached to `japan-trip`.
- `/space` opens the Space switcher (browse Spaces, `Enter` to switch, `n` to create a new Space with instructions, `c` to clear, `d` to delete).
- `/space <name>` switches directly to `<name>`; `/space off` detaches.
- `/artifacts` browses artifacts in the active Space (`Enter` opens the side-panel preview, `o` opens externally/serves HTML, `d` deletes).
- **`Ctrl+A`** toggles the right-hand **Artifact Drawer** right beside the chat transcript:
  - **`Alt+←` / `Alt+→`** step through saved revisions (`v1`, `v2`, `v3`, …).
  - **`Alt+D`** toggles between **Preview** and unified **Diff** view.
  - **`Ctrl+O`** opens the artifact on your desktop (for `.html`, serves the Space over `127.0.0.1` while chat remains open so sibling `./data.json` loads cleanly).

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
