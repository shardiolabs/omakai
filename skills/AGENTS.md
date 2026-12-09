# skills

The bundled skills: one directory each with a `SKILL.md`. A small local model follows them literally, so they are the product as much as the code is.

- Write for a small model. Short sentences, one way to do each thing, the exact command written as `tool: argument` (for example `omarchy: theme set <name>`). A choice between two commands is a choice the model will get wrong.
- Limits, checked by `crates/omakai-skills/tests/bundled.rs`: description under 160 characters, body under 6,000 bytes, and every `omarchy` command must exist in the catalog fixture. Check a command on a real desktop before writing it down; a plausible word order that does not exist is the most common failure.
- The description decides whether the skill is loaded at all. Write it from the words a person would use to ask, not from the name of the feature.
- Say what to do when there is nothing to act on (the app is not installed, the monitor does not exist): look first, then say so, and change nothing.
- A request to look must not change anything. Keep looking commands and changing commands clearly apart in the text.
- The benchmark is the gate. A changed skill is kept only when it passes at least as many tasks and is not slower, measured on the same tasks under the same grading; see `bench/AGENTS.md`. Fix the skill for the kind of request, never for the wording of one benchmark task.
- Adding or removing a skill: update `EXPECTED` in the bundled test and `docs/skills.md`.

Test: `cargo test -p omakai-skills`.
