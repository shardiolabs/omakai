# omakai-omarchy

The `omarchy`, `hyprctl` and `shell` tools, the risk policy (`src/policy.rs`), the command catalog (`src/catalog.rs`), desktop context and notifications.

- Every tool call is `ReadOnly`, `Ask` or `Deny`. A change here must never make something run unasked that used to ask. When unsure, it asks.
- Classify by what the whole request can do, not by its first word. Holes come from compound forms: a `hyprctl --batch` with a dispatch after a read, a shell wrapper around a changing command, a Lua expression in a dispatch. Every new form of a command gets tests in `tests/policy.rs` for the read case and for the change hidden inside it.
- Never run anything as root, and deny what cannot be undone. The reason is shown to the user: it says what was refused and what they can run themselves.
- Words are split by `src/words.rs` without a shell: nothing is expanded. Do not pass model text to `sh -c` for `omarchy` or `hyprctl`.
- The catalog is the output of `omarchy commands --json`. It is read once, never enters the prompt, validates what the model asks for and feeds the policy. The fixture `tests/fixtures/commands.json` is the Omarchy version the bundled skills are checked against; replacing it means checking every skill again.
- Tool descriptions are read by the model on every request. Changing one is a benchmark-gated change.
- Describe compatibility with Omarchy; do not use its name or marks for anything else.

Test: `cargo test -p omakai-omarchy`. Tests must pass without Omarchy or Hyprland installed.
