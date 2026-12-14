# omakai-model

The OpenAI-compatible streaming client and the model sources: CapyCTL recipes, Omarchy's local models and endpoints. A source is one implementation of `Provider` (`src/provider.rs`), added in `manager_with`.

- A local server has one slot. Requests queue; a read-ahead call is never cancelled mid-flight and a turn waits for one in progress. Do not add a second concurrent request path.
- Which model is used: the user's recorded choice, else `config.model.default_recipe`, else the recommended one that is ready (`src/manager.rs`). Starting a model the user did not choose is only ever a fallback, and nothing is downloaded unless the user asks.
- Recipes are found in this order, first name wins: the user's, community, shipped, then `config.model.recipe_dirs` (`src/recipe.rs`). A broken recipe is skipped with a warning, never fatal. Unknown hardware never rules a recipe out.
- A recipe is a file on disk, so `CapyRecipes::list` lists it whether or not CapyCTL is installed or running: a new user must see Omakai's own models before anything is set up. What is missing is said in `RecipeInfo.needs_setup` (`Provider::needs_setup`, asked once per listing people read, never for the catalog a switch resolves names in). `needs_setup` is not `unfit_reason`: the machine can run the model, the program that runs it is missing or down. Such a recipe may be the recommended one; it is never started unasked (`built_in_default`), and `prepare` refuses it before anything is downloaded, naming `omakai model setup`.
- The external tools change their output between versions. CapyCTL 0.2 changed its deployment listing; both shapes are kept as fixtures in `tests/fixtures/` and both must keep parsing. When a tool's output changes, add a fixture; do not replace one.
- Fixtures are trimmed real output with every home directory, hostname and address removed.
- An endpoint's API key is read from a file and never logged.
- An endpoint is a model Omakai does not start, so being chosen does not make it the running model: `Provider::answers` asks its server (`GET <base>/models`, any answer counts, two seconds at most). `probe` adopts it only when it answers and otherwise falls back to a model that is up; `active` asks again at most every `ASK_EVERY`, dropping one that went away and taking up one that came back. Without this the status said ready after a restart of the machine and the first message failed. A test's fake server must answer that `GET` apart from the model calls it scripts.

Test: `cargo test -p omakai-model`. The tests use fake servers and fixture files; none may need CapyCTL, a GPU or the network.

When a source, a recipe field or the choice order changes, update `docs/models.md`.
