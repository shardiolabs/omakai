# recipes

Model recipes that ship with Omakai. Each directory holds a Keystone (formerly CapyCTL; the format did not change with the rename) `deployment.yaml`, an `omakai.toml` saying what the model needs and how to fetch it, and the download script.

- A recipe is shipped only after it was run through Omakai on the hardware it claims to fit. The numbers in `omakai.toml` (`tokens_per_second`, `tool_call_score`, `gpu_mib`, `ram_mib`, `download_mib`) are measured, not copied from a model card. `tool_call_score` comes from the benchmark; `docs/benchmark.md` says how.
- The directory name is the deployment name and the model name sent in requests. Keep the three the same.
- `description` is what the model picker shows: one or two short sentences saying which hardware it is for, how fast it is and what must be installed.
- Nothing is downloaded unless the user asks. `[download]` gives the command and a `check_path` that exists once the model is there. The script must be safe to run again, resume a partial download and pin the revision it fetches.
- Paths use `~` or are relative to the recipe directory. No user names, hostnames or addresses.
- These are the only recipes Omakai vouches for. Others come from a recipe repository through `omakai model browse` and `omakai model add <source> <name>` (`crates/omakai-model/src/browse.rs`): browsing fetches the repository into the cache and runs nothing from it, adding copies only the recipes named, and such a recipe is never recommended, never started unasked, and has its download command and any custom engine (`manifest.yaml`) shown and agreed to in a terminal before `omakai model use` runs or registers them. A shipped recipe's manifest is registered without asking, so a manifest added here is read as carefully as a download script. A recipe added here must not rely on any of that: it is trusted because it was read and measured before it shipped.
- A shipped recipe's name is not given up to a repository: `omakai model add` refuses a recipe from a git URL whose name a shipped one has. Keep shipped names stable for that reason too.
- The picker marks one recipe as recommended for the machine, and `model.default_recipe` in the config can name the one to start with. A recipe that should be preferred on some hardware states its requirements truthfully; do not add a special case in code. A recipe that must never be suggested or started unasked (not measured yet, or a matter of taste) says `optional = true` in `omakai.toml`.

Test: `cargo test -p omakai-model` (`tests/recipes.rs` covers the recipe format and the search order).

When a recipe is added or its numbers change, update `docs/models.md`.
