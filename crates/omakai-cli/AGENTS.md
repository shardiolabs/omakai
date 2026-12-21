# omakai-cli

The `omakai` binary: commands (`src/commands.rs`), one-shot `ask` (`src/oneshot.rs`), the chat (`src/tui`), output (`src/render.rs`) and triggers (`src/triggers.rs`).

- What the user reads is brief and plain. No emojis. An error says what happened and what to do next, with the command to run.
- Output that another program reads (`ask --json`, `watch --json`, `model list --json`, `trigger list --json`) is a contract with the bar widget and the benchmark. Add fields; do not rename or remove them, and keep one object per line.
- `model list` for people is built in `render::recipe_list`: a heading, the models in `render::recipe_order` (in use, recommended, ready, needing a download or setup, not fitting), those that do not fit counted in one line unless `--all`, and one closing line naming `omakai model setup` when a shown model needs it or nothing can be used yet. The picker uses the same order. `--json` is not touched by any of this: every model, one object per line.
- `model browse`, `model add` and `model remove` work on recipe files and run here, not in the daemon (`model_files` in `src/commands.rs`): they must work before a daemon or a model is there, they add no `Call`, and an older daemon would add a whole repository where recipes were named. `model browse` prints the table of `model list` (`render::model_table`, shared; `render::offer_list` adds the columns of an offer) and ends with the line that adds one. Its `--json` is a `RecipeInfo` per line with `engine`, `path`, `weights` and `in_list` beside it.
- `model use` asks before a download command that did not ship with Omakai is run (`agree_to_download`): it shows the command and takes `y` on a terminal, and refuses without one. There is no flag that answers for the person; do not add one. The daemon checks the same thing itself, so the chat, the picker and the widget are refused with the way to agree.
- The CLI is a client. It never decides risk or changes asking; it sends the request and shows what the daemon answers.
- A step a sub-agent ran (`agent` set on `ToolStarted`/`ToolFinished`) starts with `render::agent_mark` (`agent 2 · `) wherever a step is shown: the chat, one-shot notes and a trigger's log. `ask --json` passes the field through untouched.
- A slash command in the chat runs the matching `omakai` command (the table is in `src/tui/app.rs`), and the widget does the same. A new command should be reachable from all three.
- A trigger is one file, `triggers/<name>.toml` in the config directory. A prompt trigger runs unattended: only the commands in its `allow` list may run, nobody is asked, and bypass does not widen the list.
- `omakai model setup` (`src/setup.rs`) is the one command that installs things from outside: Keystone (formerly CapyCTL), a llama.cpp build, the model. Its rules:
  - It finds the program as the daemon does (`omakai_model::capyctl::candidates`). A CapyCTL 0.2.3 or later that is there is used as it is, with `capyctl-standalone` and its key; Keystone is installed (from `https://labs.shardio.ai/keystone/install.sh`) only when neither works, and is never offered as CapyCTL's service. CapyCTL's running service is stopped for a new Keystone only after a yes.
  - Every step looks first and does nothing when its part is there, so it can be run again at any time. `--check` changes nothing at all.
  - Nothing is downloaded, built, started or registered without a yes. A download or a build defaults to no on an empty answer. With no terminal and no `--yes` it only checks.
  - A download is never piped into a shell: the installer is written to a private file, then that file is run.
  - It never installs a system package and never runs `sudo`. A missing tool is named with the command that installs it, and the step stops.
  - llama.cpp is built from a pinned release tag whose commit is checked, never from `master`. The comment at `LLAMA_CPP_TAG` says how to move it.
  - The engine is registered before the service is started: the standalone role refuses to start with no engine.
  - `config.toml` only gains keys under `[capyctl]` that it does not have. A value the user wrote stays, and a file that would not read back as the old settings plus the new lines is not written.
  - Everything outside the process goes through the `World` trait, and `src/setup/tests.rs` runs the whole flow against a described machine. `tests/cli.rs` runs it against stub programs on a `PATH` that holds nothing else, so a test cannot reach a real `curl`, `git` or `cmake`. Keep both true: no test may install, download or build.
- `ask --unattended --pretend` exists for the benchmark: changes are accepted and not run. It is hidden from the help; never make it a default.

Test: `cargo test -p omakai-cli`. `tests/cli.rs` runs the real binary against a fake daemon.

A new command or flag is not done until `docs/usage.md` (or the page for its feature) and, for a headline feature, the README describe it.
