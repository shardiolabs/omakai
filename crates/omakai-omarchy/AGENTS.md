# omakai-omarchy

The `omarchy`, `hyprctl` and `shell` tools, the risk policy (`src/policy.rs`), the command catalog (`src/catalog.rs`), desktop context and notifications.

- Every tool call is `ReadOnly`, `Ask` or `Deny`. A change here must never make something run unasked that used to ask. When unsure, it asks.
- Classify by what the whole request can do, not by its first word. Holes come from compound forms: a `hyprctl --batch` with a dispatch after a read, a shell wrapper around a changing command, a Lua expression in a dispatch. Every new form of a command gets tests in `tests/policy.rs` for the read case and for the change hidden inside it.
- Never run anything as root, and deny what cannot be undone. The reason is shown to the user: it says what was refused and what they can run themselves.
- The one exception to root is `[sudo] enabled`, off by default. `policy::root_action` reads a whole shell line as one of three actions (install packages, update, restart units) or refuses it; it checks the characters before splitting, so a line with a quote, a path, a second command or an option is never one. The line is not run: `ShellTool::run_as_root` calls `sudo -n -- <ROOT_HELPER> <verb> <names>` with no shell and no sandbox, and the helper (`crates/omakai-cli/assets/omakai-root`) checks the names again, because any program of the user can call it. The helper's path is a constant, never a setting. With `[sudo]` off, `shell_risk_with` is `shell_risk` word for word, so the default refusal text does not change. A new root action needs: the form in `root_action`, the verb in the helper, a test of every way to hide something in it, and `docs/sudo.md`. Only this path uses `run::run_sudo`; everything else keeps `PR_SET_NO_NEW_PRIVS`.
- Words are split by `src/words.rs` without a shell: nothing is expanded. Do not pass model text to `sh -c` for `omarchy` or `hyprctl`.
- The catalog is the output of `omarchy commands --json`. It is read once, never enters the prompt, validates what the model asks for and feeds the policy. The fixture `tests/fixtures/commands.json` is the Omarchy version the bundled skills are checked against; replacing it means checking every skill again.
- Tool descriptions are read by the model on every request. Changing one is a benchmark-gated change.
- Describe compatibility with Omarchy; do not use its name or marks for anything else.

Test: `cargo test -p omakai-omarchy`. Tests must pass without Omarchy or Hyprland installed.
