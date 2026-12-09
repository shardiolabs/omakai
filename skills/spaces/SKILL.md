---
name: spaces
description: Save, read, and update versioned artifacts (notes, checklists, JSON data, HTML dashboards, SVG diagrams) inside persistent project Spaces.
---

# Spaces and artifacts

Use Spaces and Artifacts when the user wants a persistent note, plan, checklist, table, JSON dataset, SVG diagram, or interactive HTML app that they can revisit and update across turns instead of burying it in chat scrollback.

## Discover the tools

Search once before calling a space or artifact tool:

- `find_tools: {"query": "space artifact"}`

This returns `space__list`, `space__read`, `artifact__list`, `artifact__read`, `artifact__write`, and `artifact__open`.

## Common workflows

1. Inspect existing Spaces or artifacts in the active Space:
   - `call_tool: {"name": "space__list", "arguments": {}}`
   - `call_tool: {"name": "artifact__list", "arguments": {}}`
   - `call_tool: {"name": "artifact__read", "arguments": {"name": "itinerary"}}`
2. Create or update an artifact (previous versions are automatically saved in `.history/`):
   - `call_tool: {"name": "artifact__write", "arguments": {"name": "itinerary", "format": "md", "title": "Japan Trip Itinerary", "content": "# Day 1\n- Arrive in Tokyo\n"}}`
3. Compose multi-artifact apps inside the same Space:
   - Every artifact in a Space lives in the same directory (`artifacts/<name>.<ext>`), so an HTML artifact can load sibling JSON, CSS, JS, or SVG artifacts using relative filenames like `./data.json` or `./diagram.svg`.
   - Write the data artifact first, then the HTML artifact that fetches `./<data-file>`:
     - `call_tool: {"name": "artifact__write", "arguments": {"name": "budget", "format": "json", "title": "Trip Budget Data", "content": "{\"currency\":\"USD\",\"items\":[]}"}}`
     - `call_tool: {"name": "artifact__write", "arguments": {"name": "dashboard", "format": "html", "title": "Trip Budget Dashboard", "content": "<!doctype html>...fetch('./budget.json')..."}}`

## Rules

- Omit `space` to target the active session's Space (defaults to `inbox` when no Space is active).
- Always read an existing artifact with `artifact__read` before editing it so you do not drop earlier items.
- Keep filenames short lowercase slugs (`itinerary`, `budget`, `network-map`).
- After writing an interactive HTML or SVG artifact, call `call_tool: {"name": "artifact__open", "arguments": {"name": "dashboard"}}` when the user wants to view it, or tell them to press `Ctrl+O` in chat to open the chromeless side panel.
