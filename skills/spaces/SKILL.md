---
name: spaces
description: Create Spaces; save notes, data and HTML artifacts.
---

# Spaces and artifacts

Use Spaces and Artifacts when the user wants a persistent workspace, note, plan, checklist, table, JSON dataset, SVG diagram, or interactive HTML app that they can revisit and update across turns instead of burying it in chat scrollback.

Never run `omakai space` or `omakai artifact` through `shell`. Always use the deferred tools below.

## Discover the tools

Search once before calling a space or artifact tool:

- `find_tools: {"query": "space artifact"}`

This returns `space__list`, `space__read`, `space__create`, `space__remove`, `artifact__list`, `artifact__read`, `artifact__diff`, `artifact__write`, `artifact__remove`, and `artifact__open`.

## Common workflows

1. Inspect existing Spaces or artifacts:
   - `call_tool: {"name": "space__list", "arguments": {}}`
   - `call_tool: {"name": "space__read", "arguments": {"space": "volleyball"}}`
   - `call_tool: {"name": "artifact__list", "arguments": {"space": "volleyball"}}`
   - `call_tool: {"name": "artifact__read", "arguments": {"space": "volleyball", "name": "scores"}}`
   - `call_tool: {"name": "artifact__diff", "arguments": {"space": "volleyball", "name": "scores"}}`
2. Create a Space (or update its `INSTRUCTIONS.md`):
   - `call_tool: {"name": "space__create", "arguments": {"name": "volleyball", "instructions": "Track volleyball matches and set scores."}}`
   - If you are already creating an initial artifact, you can skip `space__create` and call `artifact__write` directly with `"space": "volleyball"` — it creates the Space automatically.
3. Create or update an artifact (previous versions are automatically saved in `.history/`):
   - `call_tool: {"name": "artifact__write", "arguments": {"space": "volleyball", "name": "scores", "format": "json", "title": "Volleyball Scores", "content": "{\"matches\":[]}\n"}}`
4. Compose multi-artifact apps inside the same Space:
   - Every artifact in a Space lives in the same directory (`artifacts/<name>.<ext>`), so an HTML artifact can load sibling JSON, CSS, JS, or SVG artifacts using relative filenames like `./scores.json` or `./diagram.svg`.
   - Write the data artifact first, then the HTML artifact that fetches `./<data-file>`:
     - `call_tool: {"name": "artifact__write", "arguments": {"space": "volleyball", "name": "dashboard", "format": "html", "title": "Volleyball Dashboard", "content": "<!doctype html>...fetch('./scores.json')..."}}`
5. Delete an artifact or Space (only when the user explicitly asks):
   - `call_tool: {"name": "artifact__remove", "arguments": {"space": "volleyball", "name": "old-notes"}}`
   - `call_tool: {"name": "space__remove", "arguments": {"name": "old-space"}}`

## Rules

- Never shell out to `omakai space ...` or `omakai artifact ...` — use the `space__*` and `artifact__*` tools directly.
- Omit `space` to target the active session's Space (defaults to `inbox` when no Space is active).
- Always read an existing artifact with `artifact__read` before editing it so you do not drop earlier items.
- Keep Space and artifact names short lowercase slugs (`volleyball`, `scores`, `network-map`).
- After writing an interactive HTML or SVG artifact, call `call_tool: {"name": "artifact__open", "arguments": {"space": "volleyball", "name": "dashboard"}}` when the user wants to view it on the desktop, or tell them to press `Ctrl+O` in chat (or `/spaces` in Telegram/WhatsApp).
