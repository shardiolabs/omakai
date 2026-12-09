# omakai-core

The traits the other crates meet at (`ModelClient`, `ModelManager`, `Tool`, `Approver`, `SkillSource`) and `Config`.

- Keep this crate small and free of behaviour. If a change needs a process, a file format or a network call, it belongs in the crate that owns that concern.
- A change to a trait touches every implementation and every fake in the other crates' `tests/` directories. Find them all before changing a signature.
- `Config` (`src/config.rs`) is the user's `config.toml`. Every key has a default, so an old file keeps loading; a new key needs a default and a line in `docs/configuration.md`. Never make an existing file fail to parse.
- A default must be safe on a machine nobody has configured: asking stays on, nothing runs unattended, no network address is assumed.
- `model.default_recipe` names the recipe to use when the user has not picked one. It is a fallback only; a recorded choice wins. See `crates/omakai-model/AGENTS.md`.

Test: `cargo test -p omakai-core`.
