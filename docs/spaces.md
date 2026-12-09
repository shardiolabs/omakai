# Spaces and Artifacts

Omakai includes local-first **Spaces** (persistent project workspaces) and **Artifacts** (versioned deliverables stored as plain files inside a Space).

- **Space** = the project container (`~/.local/share/omakai/spaces/<slug>/`), holding `space.toml`, optional pinned instructions (`INSTRUCTIONS.md`), and all artifacts for that topic.
- **Artifact** = a living, versioned file inside a Space (`artifacts/<name>.<ext>`), such as a Markdown itinerary, CSV table, JSON dataset, SVG diagram, or interactive HTML dashboard. Every update snapshots the previous version under `artifacts/.history/`.
- **Integrated chromeless Artifact Panel (zero CLI commands):** `omakaid` automatically serves every Space on loopback (`127.0.0.1`, `Cache-Control: no-store`) with a clean chromeless viewer at `/view/<space>/<file>` (sibling files live at `/spaces/<space>/<file>` so `fetch('./data.json')` works natively). Pressing **`Ctrl+O`** in chat, clicking an artifact in the bar widget, or letting the model call `artifact__open` opens the panel in a chromeless window (`omarchy-launch-webapp`, Chromium `--app=`, or chromeless Firefox—no tabs, no URL bar, no browser navigation) right beside your chat.
- **Prompt-cache & safety friendly:** Space tools (`space__list`, `space__read`, `artifact__list`, `artifact__read`, `artifact__write`, `artifact__open`) stay deferred behind `find_tools` / `call_tool`, leaving the fixed 6-tool prompt untouched. Active Space context goes into the new turn's `<context>` block, and `artifact__write` / `artifact__open` ask for approval (`Ask`).

## In the TUI chat (`omakai`)

- `/spaces` (or `/space`) opens the Space switcher (`Enter` switches and opens the Space & Artifact Sidebar beside your chat, `n` creates a new Space with instructions, `c` clears, `d` deletes).
- `/space <name>` switches directly to `<name>`; `/space off` detaches.
- `/artifacts` browses artifacts in the active Space (`Enter` focuses it in the sidebar, `o` opens the chromeless Artifact Panel, `d` deletes).
- **Space & Artifact Sidebar** (auto-opens when you enter a Space with artifacts or write one; **`Ctrl+A`** toggles hide/show):
  - **`Alt+↑` / `Alt+↓`** (or `Ctrl+]`) switch between sibling artifacts (`dashboard.html`, `budget.json`, `itinerary.md`) right inside the sidebar.
  - **`Alt+←` / `Alt+→`** step through saved revisions (`v1`, `v2`, `v3`, …).
  - **`Alt+D`** toggles between **Preview** and unified **Diff** view.
  - **`Ctrl+O`** opens the chromeless right-split **Artifact Panel** (stays live even after closing chat, and auto-updates as you keep chatting).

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
