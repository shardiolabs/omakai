# omakai-proto

The wire protocol (`src/lib.rs`) and the standard directories (`src/paths.rs`). Types only; no logic lives here.

- Every client and daemon version in use must keep talking to each other. Add fields with `#[serde(default)]`; never rename or remove one, and never change what an existing value means.
- A new `Call` or `State` is not finished here. It needs handling in `omakaid` (`server.rs`, `hub.rs`), in `omakai-cli` (commands, one-shot and the chat under `src/tui`) and in `shell-plugin/BarWidget.qml`, which matches states by their text.
- `PromptParams.asking` is filled in by the daemon, never read from the socket. Keep it that way: a client must not be able to switch asking off for itself. Anything else that lowers a safeguard follows the same rule.
- `ApprovalMode` is `ask`, `auto` or `yolo`. `Status.approval_mode` is absent from an older daemon and then reads as `ask`, so a client looks at `yolo` as well; a new daemon keeps sending `yolo` for older clients. `Call::Mode` changes the desktop's mode only. A channel's mode is in its file and is never set through a prompt.
- A session's `origin` is reported, never requested: there is no field for it in `PromptParams`. `SessionsList` lists desktop sessions unless `all` is set, so a client from before `all` gets the same list a new one gets by default.
- `RecipeInfo.needs_setup` says, in words a person reads, what must be set up before a model can be used (CapyCTL missing, or its server down). It is left out of the JSON when there is nothing to set up, and it never stands in for `unfit_reason`, which is about the hardware.
- `Call::ModelUse.download_ok` is the download command of a recipe that did not ship with Omakai, as the person read it and agreed to it. Only a client that showed the command and asked may send it; the daemon runs such a command only when it equals this field, and an absent field (every older client) agrees to nothing.
- `ToolStarted.agent` and `ToolFinished.agent` name the sub-agent (`agent__run`) that ran a step, and are left out of the JSON for the turn's own steps, so an older client reads those as before. A sub-agent's call id is prefixed (`a<n>-`) so it cannot match one of the turn's own. Sub-agents add no event type: a client that knows nothing of them still shows their steps.
- `Unattended.pretend` accepts a change without running it. It exists for the benchmark and only applies to unattended runs; do not let it reach normal turns.
- All paths come from `paths.rs` and honour `OMAKAI_CONFIG_DIR`, `OMAKAI_DATA_DIR`, `OMAKAI_STATE_DIR`, `OMAKAI_CACHE_DIR`, `OMAKAI_RUNTIME_DIR` and `OMAKAI_SHARE_DIR`. Other crates must not build a path from the home directory themselves (a `~` in a setting is expanded with `paths::home_dir`): the tests and the benchmark sandbox depend on those overrides.

Test: `cargo test -p omakai-proto`. The round-trip tests in `src/lib.rs` are the compatibility record; when you add a field, add the case where it is absent.
