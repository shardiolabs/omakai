# omakai-cli

The `omakai` binary: commands (`src/commands.rs`), one-shot `ask` (`src/oneshot.rs`), the chat (`src/tui`), output (`src/render.rs`) and triggers (`src/triggers.rs`).

- What the user reads is brief and plain. No emojis. An error says what happened and what to do next, with the command to run.
- Output that another program reads (`ask --json`, `watch --json`, `model list --json`, `trigger list --json`) is a contract with the bar widget and the benchmark. Add fields; do not rename or remove them, and keep one object per line.
- `model list` for people is built in `render::recipe_list`: a heading, the models in `render::recipe_order` (in use, recommended, ready, needing a download or setup, not fitting), those that do not fit counted in one line unless `--all`, and one closing line naming `omakai model setup` when a shown model needs it or nothing can be used yet. The picker uses the same order. `--json` is not touched by any of this: every model, one object per line.
- The CLI is a client. It never decides risk or changes asking; it sends the request and shows what the daemon answers.
- A slash command in the chat runs the matching `omakai` command (the table is in `src/tui/app.rs`), and the widget does the same. A new command should be reachable from all three.
- A trigger is one file, `triggers/<name>.toml` in the config directory. A prompt trigger runs unattended: only the commands in its `allow` list may run, nobody is asked, and yolo does not widen the list.
- `ask --unattended --pretend` exists for the benchmark: changes are accepted and not run. It is hidden from the help; never make it a default.

Test: `cargo test -p omakai-cli`. `tests/cli.rs` runs the real binary against a fake daemon.

A new command or flag is not done until `docs/usage.md` (or the page for its feature) and, for a headline feature, the README describe it.
