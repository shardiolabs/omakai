# Models

Omakai uses one model at a time. `omakai model` lists every model it can reach, from three sources, in one list.

| Source | What it is | How models get there |
|---|---|---|
| `keystone` | [Keystone](https://github.com/shardiolabs/keystone) recipes | Five ship with Omakai, three of them optional; find more with `omakai model browse` (see [More models](#more-models)) |
| `omarchy` | Omarchy's local models | `omarchy models` on Omarchy releases that have it |
| `endpoint` | Any OpenAI-compatible server | `omakai model connect`, `/connect` (or `a` in `/model`), or `omakai model endpoint add` |

## The list

```
omakai model list
```

```
  MODEL               SOURCE    CONTEXT  SPEED   TOOLS    SIZE     STATE        ABOUT
* inkling-2-mini      omarchy   256k     -       -        -        downloaded   Inkling 2 Mini, an Omarchy local model.
  qwen4-35b-a3b-8gib  keystone  32k      40 t/s  113/140  19.8 GB  needs setup  recommended for this machine. needs Keystone, which is not installed. ...
10 more do not fit this machine. See them with: omakai model list --all
To use a model that needs Keystone, run: omakai model setup
Find more models with: omakai model browse
```

The columns are the name (`*` marks the one in use), who runs it, the context size, measured tokens a second, the tool-call score from the [benchmark](benchmark.md), the download size, the state, and a description. A `-` means not known.

The model in use comes first, then the recommended one, then those ready to use, then those that still need a download or setup.

- **`needs setup`** means the machine can run the model, but Keystone, the program that runs it, is not installed or its server is not running. The description says which. `omakai model setup` fixes both; see [Install](install.md#a-local-model) for the steps by hand. `omakai model use` on such a model downloads nothing and tells you the same.
- **Models that do not fit this machine** are counted in one line. `omakai model list --all` lists them last, each with the reason. When no model fits, they are listed anyway.
- When no model can be used yet, the list ends with the command to run.
- Until you have added a recipe of your own, the last line names `omakai model browse`, which shows more.

`omakai model list --json` prints every model, one JSON object per line, neither reordered nor shortened; `needs_setup` is present only on a model that needs it.

## The recommended model

Omakai ships five recipes for NVIDIA GPUs (two recommended defaults and three optional alternatives) and marks the model it suggests for your machine in `omakai model`:

- **With an NVIDIA GPU of 12 GB or more and 16 GB of RAM:** `qwen4-35b-a3b-12gib`, Qwen4 35B-A3B (`UD-IQ1_S`) with all MoE layers on the GPU at about 110 tokens a second (`126/140` Omakai tool-call benchmark).
- **With an NVIDIA GPU of 8 GB or more and 20 GB of RAM:** `qwen4-35b-a3b-8gib`, Qwen4 35B-A3B (`UD-IQ1_S`) at about 40 tokens a second (`113/140` Omakai tool-call benchmark).
- **Otherwise:** one of Omarchy's local models that is already set up.

`omakai model use qwen4-35b-a3b-12gib` (or `qwen4-35b-a3b-8gib`) downloads the `UD-IQ1_S` model first, about 20 GB, into `~/models` — both default Qwen4 recipes share that download on disk. Nothing is downloaded unless you ask for it.

The other three shipped recipes are optional (`optional = true`): their Omakai tool-call benchmarks are not measured on Omarchy yet, so Omakai never suggests them and never starts them by itself:

- **`qwen4-35b-a3b-dondon-q2ks-12gib`** and **`qwen4-35b-a3b-dondon-q2ks-8gib`**: Qwen4 35B-A3B `dondon Q2_K_S` (higher-precision 2-shard GGUF, 32k context, ~23.7 GiB shared download separate from `UD-IQ1_S`, using `llama.cpp v1.2.0`'s `--moe-cache-mib` GPU MoE LRU cache). Rated `72.4` vs. `73.2` BF16 (`1.24×` tokens) against `52.4` (`2.31×` tokens) for `UD-IQ1_S` in [The Kaitchup's 5-benchmark evaluation](https://kaitchup.substack.com/p/qwen4-35b-a3b-quantization-guide) (`105/140` vs. `99/140` on `MMLU-Pro-140` upstream; Omakai `bench/run.py` tool score not yet measured): about **95 tok/s** on 12 GB+ GPU / 16 GB RAM (~14% slower than `qwen4-35b-a3b-12gib`'s 111 tok/s), or about **79 tok/s** on 8 GB GPU / 20 GB RAM (~2× faster than `qwen4-35b-a3b-8gib`'s 40 tok/s). Requires a `llama.cpp v1.2.0+` `llama-server` engine. Use with `omakai model use qwen4-35b-a3b-dondon-q2ks-12gib` (or `-8gib`).
- **`gemma4-26b-8gib`**: Gemma 4 26B-A4B official QAT `Q4_0` (4-bit), 32k context, about 30 tokens a second, 16 GB of RAM, a 13.5 GB download. Use with `omakai model use gemma4-26b-8gib`.

All shipped recipes need Keystone with a `llamacpp` engine registered. `omakai model setup` does all of that for you; see [Set up a local model](#set-up-a-local-model). By hand it is the steps in [Install](install.md#a-local-model). Without Keystone, all shipped recipes are still listed, marked `needs setup`, and the best fit for the machine is still the one recommended.

To use image input (`--image`, `/image`, channel photos, or Preview Panel uploads) with a local llama.cpp deployment in Keystone, download the matching multimodal projector into the model directory and set `mmproj_file` under `engine_config.llamacpp` in your copy of `deployment.yaml`:

- **`qwen4-35b-a3b-8gib` / `-12gib`:** `mmproj-F16.gguf` (~858 MiB from `unsloth/Qwen4-35B-A3B-GGUF`)
- **`qwen4-35b-a3b-dondon-q2ks-8gib` / `-12gib`:** `mmproj-BF16.gguf` (~861 MiB from `kaitchup/Qwen4-35B-A3B-dondon-GGUF`)
- **`gemma4-26b-8gib`:** `gemma-4-26B-it-mmproj.gguf` (~1.11 GiB from `google/gemma-4-26B-A4B-it-qat-q4_0-gguf`)

The shipped 8 GB recipes leave under 600 MiB of free VRAM headroom, so on an 8 GB card also add `--no-mmproj-offload` under `engine_config.extra_args` to keep the vision projector on CPU. Endpoints that accept OpenAI `image_url` content parts work without extra setup.

For native audio input (`--audio`, `/audio`, and channel voice notes without a separate transcription pass), browse Keystone's public catalog for Fish Audio Realtime1-Mini Thinker (`omakai model browse --match fish`) or point an endpoint at a remote Keystone host; see [Voice and Fish Audio](voice.md).

Which model starts when the daemon does:

1. the one you chose last with `omakai model use`,
2. else `default_recipe` under `[model]` in the configuration,
3. else the recommended model, when it is already downloaded and nothing it needs is missing.

See [Benchmark](benchmark.md) for how the models compare.

## Set up a local model

On a machine with an NVIDIA GPU and no model yet, one command sets up everything a shipped recipe needs:

```
omakai model setup
```

It runs in your terminal, as you and never as root. Each step first looks at what is already there and skips what is done. Before it changes anything it says what it will do, where that comes from and how big or how long it is, and asks. Run it again at any time: it goes on where it stopped.

| Step | What it does | What it leaves where |
|---|---|---|
| Hardware | Reads the GPU and the memory. Where no shipped recipe fits, it installs nothing and names what works instead: one of Omarchy's local models, or an endpoint. | nothing |
| Keystone | Downloads [Keystone's installer](https://labs.shardio.ai/keystone/install.sh) to a private file, then runs that file. The installer checks the release against its checksums. | `~/.local/bin/keystone`, and the user service `keystone-standalone` in `~/.config/systemd/user`, not started |
| Engine | Registers a `llama-server` with Keystone as the engine `llamacpp`: one on your `PATH`, else one it builds from llama.cpp v1.2.0 with CUDA. The build takes 10 to 30 minutes and about 3 GB, and shows its output as it runs. | `~/.local/share/omakai/llama.cpp/v1.2.0` |
| Service | Starts Keystone now and at every login (`systemctl --user enable --now keystone-standalone`) and waits until it answers. A server that already answers is left alone. | nothing |
| Settings | Adds what the daemon needs to reach Keystone and is not in your settings: the file with its API key (`~/.local/state/keystone/identity/credentials`), and its path when the daemon would not find it by itself. A value you set yourself is never changed; one that names a binary that is not the one found is pointed out. Then restarts the daemon. | lines under `[keystone]` in `~/.config/omakai/config.toml` |
| Model | Downloads the model recommended for the machine, about 20 GB, and starts it, as `omakai model use` does. | `~/models` |

The engine comes before the service because Keystone does not start with no engine registered.

The daemon looks for `keystone` on your `PATH` and in `~/.local/bin`, unless `binary` under `[keystone]` names another.

It never installs a system package. When the build lacks `git`, `cmake`, a C++ compiler, `make` or the CUDA toolkit, or the download lacks the Hugging Face command, it names the command that installs it (`sudo pacman -S cuda`, `sudo pacman -S uv`) and stops there.

An empty answer is no for a download or the build, and yes for starting or registering what is already on the machine. Ctrl-C stops a step; what was finished stays.

```
omakai model setup --check   # change nothing: one row per step, with the command that fixes it
omakai model setup --yes     # answer yes to every question
```

`--check` exits 0 when a model can be used and 1 when not. `--yes` is for scripts: it downloads and builds without asking. Where there is no terminal to ask in, and no `--yes`, the command only does what `--check` does.

To undo, part by part:

```
omakai model stop                                   # stop the model
rm -r ~/models/Qwen4-35B-A3B-UD-IQ1_S               # delete the downloaded model
keystone engine remove llamacpp                     # forget the engine
rm -r ~/.local/share/omakai/llama.cpp               # delete the build
systemctl --user disable --now keystone-standalone  # stop the service
```

To remove Keystone itself, follow [its install guide](https://github.com/shardiolabs/keystone/blob/main/docs/operations/install.md): its installer takes `--uninstall`. Then delete the lines the setup added under `[keystone]` in `~/.config/omakai/config.toml` and run `omakai daemon restart`.

## More models

A recipe is a directory with a Keystone `deployment.yaml`: which engine runs the model, how much memory it takes, and where the model comes from. The makers of Keystone keep a public repository of them, <https://github.com/shardiolabs/recipes>, with recipes for several engines and for cards from 8 GB up. `omakai model browse` shows what is in it:

```
omakai model browse                       # the repository above
omakai model browse --engine llamacpp     # one engine
omakai model browse --match gemma         # a word in the name, engine or description
omakai model browse <git-url-or-directory>
```

With `--match gemma4-26b`, on a machine with an 8 GB card, Keystone and its `llamacpp` engine:

```
Recipes in https://github.com/shardiolabs/recipes. None is measured by Omakai.
  MODEL                                ENGINE    CONTEXT  MEMORY                 STATE         ABOUT
  gemma4-26b-8gib                      llamacpp  32k      6.5 GB GPU, 16 GB RAM  in your list  Gemma 4 26B-A4B QAT Q4_0 on llama.cpp, 8 GiB (1×32k C1). Keystone downloads the model the first time it starts.
  gemma4-26b-8gib-8x16k                llamacpp  16k      6.5 GB GPU, 18 GB RAM  can be added  Gemma 4 26B-A4B QAT Q4_0 on llama.cpp, 8 GiB (8×16k C8). Keystone downloads the model the first time it starts.
  gemma4-26b-a4b-nvfp4-sglang          sglang    128k     not stated             needs engine  needs the engine `sglang`, which is not registered with Keystone. ...
  ...
5 more do not fit this machine. See them with: omakai model browse --match gemma4-26b --all
Add one with: omakai model add https://github.com/shardiolabs/recipes <NAME>
```

The columns are the name to add it by, the engine that runs it, the context size, the memory the recipe states, the state, and a description: the recipe's own, else the title of its README. The states: `can be added`, `in your list` (a recipe of that name is there already), `needs engine`, `needs setup` (no Keystone) and, with `--all`, `does not fit`.

Browsing adds nothing and runs nothing from the repository. A git URL is fetched into `~/.cache/omakai`, text files only, and brought up to date each time you look; without a network the copy from last time is shown. The order is that of `omakai model list`: recipes this machine can run first, then those that lack something, and those that do not fit counted in one line (`--all` lists them with the reason). `--json` prints one object per line: the fields of `omakai model list --json`, plus `engine`, `path`, `weights` (`keystone`, `command`, `by_hand` or `unknown`: who fetches the model) and `in_list`.

What a recipe needs before it runs:

- **Keystone.** Without it every recipe says `needs setup`; `omakai model setup` installs it.
- **Its engine.** A recipe names an engine (`llamacpp`, `vllm`, `sglang`, ...) that must be registered with Keystone. `needs engine` means it is not; the recipe's README says which version to install, and `keystone engine add <path> --name <engine>` registers it. `omakai model setup` registers `llamacpp` only.
- **Memory.** The GPU and RAM the recipe states. Many recipes state none (`not stated`): Omakai cannot tell whether they fit, and does not rule them out.
- **The model files.** Most recipes name the model on Hugging Face, and Keystone downloads it the first time the model starts; a large one takes longer than a start waits, and then `omakai model use` says to run it again when the download is done. Some expect the files to be in Keystone's model store (`~/models`) already and do not say how to fetch them in a way Omakai can follow: the listing says so, and the recipe's README or the comments in its `deployment.yaml` have the command. Decision models (`api: decisions`) are listed as not fitting: they do not chat.

Add the ones you want by name:

```
omakai model add https://github.com/shardiolabs/recipes gemma4-26b-8gib-8x16k
```

```
Added gemma4-26b-8gib-8x16k.
  Keystone downloads its model the first time it starts, which can take a long while.
  Use it with: omakai model use gemma4-26b-8gib-8x16k
```

What is printed after `Added` is what that recipe still needs on this machine: Keystone, its engine, or model files nothing fetches for you.

Only the recipes named are copied (the files directly in each recipe's directory), from a git URL into `~/.local/share/omakai/recipes` and from a directory of yours into `~/.config/omakai/recipes`. A name is what the listing shows, or the recipe's path in the repository when two share a name. A source with more than five recipes is not added whole unless you say `--all`; a single recipe directory or `deployment.yaml` needs no name. A name that is not there lists the closest ones. A recipe of a name that is in your list already is not added again, and one that Omakai ships is not replaced by a repository's.

Recipes from elsewhere are not measured by Omakai: they have no tool-call score. Omakai never recommends one and never starts one unasked; it runs only after `omakai model use <name>`, and the tool-call check that follows every switch still applies.

A recipe may bring its own download command (in an `omakai.toml`, like the recipes Omakai ships). Such a command did not ship with Omakai, so `omakai model use` shows it and asks before running it:

```
The model for scripted is not downloaded. Its recipe did not ship with Omakai, and it fetches the model with this command, run in ~/.local/share/omakai/recipes/scripted:

  bash download.sh

Read it, and any script it names, before you agree: it runs as you.
Run it now? [y/N]
```

A recipe may also bring its own engine: a `manifest.yaml` next to its deployment, which Keystone registers as a program it runs, with the arguments the manifest gives, before the model is first deployed. An engine from a recipe that did not ship with Omakai is shown and asked about the same way, before anything is registered:

```
custom brings its own engine. Its recipe did not ship with Omakai. Keystone would register it and run it as you:

  engine:   my-engine
  program:  /opt/llama.cpp/build/bin/llama-server
  manifest: ~/.local/share/omakai/recipes/custom/manifest.yaml

    kind: custom_engine
    ...

Read the program path and the arguments before you agree.
Register this engine? [y/N]
```

What you agree to is that program and that manifest, byte for byte: if the manifest changes before the switch runs, the switch is refused. Once Keystone has the deployment, nothing is registered and nothing is asked.

Both questions take a terminal. From the picker, the chat or the bar the switch is refused with the same explanation, and the model in use stays as it is.

Remove a recipe you added:

```
omakai model remove gemma4-26b-8gib-8x16k
```

It deletes the recipe, not the model files that were downloaded for it. The recipes Omakai ships cannot be removed, nor the model in use. To update a recipe, remove it and add it again.

## Switch

```
omakai model                 # pick from the list
omakai model use <name>      # switch
omakai model stop            # unload
```

A switch stops the running local model, waits until its memory is really free, starts the new one and checks that it can call tools. If the new model fails, the previous one comes back. When two sources have a model of the same name, use `source:name`.

## Ask Omakai to do it

You can also ask in plain words: "which models fit this machine?", "find me a smaller model for my 8 GB GPU", "add gemma4-26b-8gib-8x16k", "make a recipe for unsloth/Qwen3-8B-GGUF", "switch to qwen4-35b-a3b-8gib". The `local-models` skill teaches the model to use its built-in tools for this: `model__list` and `keystone__status` to look, `recipe__browse` to search the recipe repository, `recipe__add` to add recipes by name, `recipe__hf_files` and `recipe__create` to write a recipe, and `model__use` to switch.

- **Looking asks nothing.** What comes from a repository or from Hugging Face is treated as text written by someone else.
- **Adding, writing and switching ask you,** like any change. `auto` mode never answers for you here, and none of them runs in a trigger or a read-only channel. The question names the recipe, where it comes from, how much it downloads, and whether Omakai measured it.
- **A switch happens after the answer.** The model that asked finishes its answer first; then the switch runs, once no other conversation is using the model, and rolls back if the new model cannot call tools. A switch that works is followed by one more turn in the same conversation, on the new model, so a request like "switch to X and then summarize this file" is carried on: in the chat you see it when you open the conversation again (`omakai -c`), in a channel it arrives as a message. A switch that fails is told: in a channel as a message, at the desktop at the start of your next message in that conversation. That turn cannot ask for another switch. `omakai status` shows the model in use at any time.
- **What needs your agreement in a terminal stays there.** A recipe from elsewhere with its own download command or engine is refused with the `omakai model use <name>` command to run, as above.
- **A recipe Omakai writes is not measured.** It is a llama.cpp deployment for one GGUF file on Hugging Face, pinned to a commit, which Keystone downloads the first time it starts. It goes into `~/.config/omakai/recipes/<name>/`, never replaces a recipe that is there, brings no download command and no custom engine, and gives llama-server only performance options (batch sizes, flash attention, sampling, cache types, reasoning, threads); anything that changes where the server listens, what it loads or what it runs is refused. Its memory comes from a rule, not a measurement: the GPU budget is its memory less 1 GiB; a model whose weights, about 1 GiB of cache per 32k tokens and 1 GiB of buffers fit goes on the GPU whole; a mixture-of-experts model that does not fit keeps its experts in RAM (`--n-cpu-moe`); anything else is refused with the numbers. Omakai never suggests or starts such a recipe by itself. When Keystone can check a deployment offline (`keystone validate config`), the recipe is checked before it is kept.

## Endpoints

Connect to any OpenAI-compatible server (Keystone, Ollama, LM Studio, vLLM, llama.cpp, OpenRouter, OpenAI, Gemini, and others) in one step:

```
omakai model connect                              # interactive: asks for URL, optional key, picks a model, switches
omakai model connect http://127.0.0.1:8080        # auto-detects /v1 and /models, switches immediately
omakai model connect https://api.openai.com/v1    # prompts masked for API key and saves it to a private 0600 file
printf '%s' "$API_KEY" | omakai model connect https://api.example.com/v1 --model big-1 --key-stdin
```

Inside the chat or `omakai model`, press `a` in `/model` (or type `/connect [url]`) to open the same flow in a masked dialog: paste a URL and optional API key, filter the server's `/models` list (or press `Tab` to type a model ID manually), and switch right away.

You can also manage endpoints explicitly without probing:

```
omakai model endpoint add desk http://127.0.0.1:8080/v1 --model qwen --use
omakai model endpoint add big https://api.example.com/v1 --model big-1 --key-env BIG_API_KEY --context 128000
omakai model endpoint remove big
```

Keys are never written into `endpoints.toml` or `config.toml` and never sent over the daemon socket. An endpoint uses an environment variable (`--key-env`), a key file you point to (`--key-file`), or a private `0600` file under `~/.config/omakai/endpoint-keys/` created by `omakai model connect`, `--key-stdin`, or `/connect` (removed automatically when you remove that endpoint). HTTP redirects (`redirect::Policy::none()`) are disabled for all model endpoints so bearer API keys are never forwarded across redirects. An endpoint is checked before the local model is stopped, so a dead endpoint costs nothing.

Omakai does not start an endpoint's server, so it asks whether it is there: when the daemon starts, and every 20 seconds after. While the server does not answer, the status says no model is running instead of ready, and a local model that is up is used in its place. When the server is back, Omakai takes it up again by itself.

### Automatic endpoint model selection (`model = "auto"`)

An endpoint can set `model = "auto"` (via `omakai model connect <url> --model auto`, `omakai model endpoint add <name> <url> --model auto`, or `[[model.endpoints]]` in `config.toml`) to discover and select an available tool-capable chat model from `<base_url>/models` dynamically:

```toml
[[model.endpoints]]
name = "shardio"
base_url = "https://api.shardio.ai/v1"
model = "auto"
api_key_file = "~/.config/omakai/endpoint-keys/shardio.key"
prefer_models = ["qwen4-35b-a3b", "gemma4-26b-a4b"]
```

- **Capability & availability filtering.** Omakai streams `/models` (bounded to 8 MiB), skips models marked unavailable, retired, embedding/rerank/audio/image-only, or `supports_tools = false`, and ranks healthy candidates by vision fit on image turns, prompt context fit, per-session stickiness (preserving KV prefix cache hits across turns), optional `prefer_models` order, class tier, context window, and throughput.
- **Intra-endpoint and cross-endpoint failover.** If the selected model fails before the first streamed token (such as `503` when capacity shifts, or context-window overflow when a larger-context model is available), Omakai cools that candidate for 30 seconds, refreshes `/models` once, and tries the next candidate automatically — or fails over to configured `fallbacks` when no tool-capable model is available on the endpoint. `omakai status` and `omakai model list` (`(auto -> <resolved-id>)`) report the live resolved model and its discovered `context_tokens`.

### Endpoint fallbacks

An endpoint in `config.toml` (or `endpoints.toml`) can name up to three ordered fallback sibling endpoints in `fallbacks`:

```toml
[[model.endpoints]]
name = "primary"
base_url = "https://api.primary.example/v1"
model = "model-a"
api_key_file = "~/.config/omakai/keys/primary.key"
context_tokens = 131072
fallbacks = ["backup"]
allow_cross_origin_fallback = true
first_token_timeout_secs = 45

[[model.endpoints]]
name = "backup"
base_url = "https://api.backup.example/v1"
model = "model-b"
api_key_file = "~/.config/omakai/keys/backup.key"
context_tokens = 131072
```

- **Explicit cross-host consent.** When a fallback endpoint uses a different scheme, host, or port than the primary (for example failing over from a local server to a remote provider), `allow_cross_origin_fallback = true` is required on the primary entry so conversation history never leaves a host silently.
- **Pre-first-token failover only.** Omakai fails over only before the first generated delta (text, reasoning, or tool-call fragment) arrives: on connection errors, `first_token_timeout_secs` expiry (default 45 seconds when `fallbacks` is non-empty; inactive on single endpoints), or HTTP `401`, `402`, `403`, `404`, `408`, `429`, `500`, `502`, `503`, and `504`. Once any token delta arrives, or on cancellation, Omakai never replays the call on another endpoint. Permanent request rejections (`400`, `413`, `422`, and context-length errors) from the primary endpoint are returned immediately without failover, while an incompatible fallback leg's pre-commitment `400`, `413`, or `422` skips to the next fallback leg.
- **Circuit breaker, per-session stickiness, and strict keys.** A leg opens a 60-second cooldown circuit breaker after `breaker_failures` consecutive pre-token failures (default `3`, or immediately on HTTP `401`/`403`), admitting one half-open probe once the cooldown expires and failing fast if every leg in the chain is simultaneously cooling down. Multi-step tool turns stay sticky per session on the working fallback leg to preserve prompt-cache hits, while background prompt warm-up (`prime`) targets only the primary local leg (bounded to 15 seconds and preempted by incoming turns so a stalled primary cannot block failover, whereas standalone endpoints without fallbacks wait for an in-flight prime to finish). Fallback legs with missing or unreadable credentials are skipped with a warning rather than sending unauthenticated requests or blocking a healthy primary, HTTP redirects are disabled, and fallback legs whose `context_tokens` is smaller than the estimated prompt are skipped. Auto-approval decisions (`[approvals.decision]`) never fail over across models.

## Sleeping and waking

A local model holds a lot of memory. By default Omakai lets it sleep:

- unloaded after 15 minutes without use on mains power, 3 minutes on battery,
- unloaded soon after the screen locks, or when another program starts using the GPU,
- loaded again the moment you open the popup or the chat, or ask something.

```
omakai model keep always     # never unload
omakai model keep smart      # the default
```

The same switch is in the widget's right-click menu. A model you stopped yourself stays stopped until you ask a question or choose one.

A model that is asleep loads again when you ask something. One that could not be loaded is different: `omakai status`, `omakai doctor` and the chat say it is not running and why (its server does not answer, Keystone is not started), with what to run. Omakai tries again the next time you ask.

## Speed

Two things make answers start quickly on a local model:

- **Reading ahead.** When the model loads, when you open the popup, and after each answer, Omakai has the model read everything up to your words. Your question is then the only new text.
- **Thinking effort.** Local models are asked to think at `minimal` effort. Change it with `reasoning_effort` under `[agent]` in the configuration. A model that does not take that level gets the nearest one it supports.

See [Configuration](configuration.md) for the settings, and [Benchmark](benchmark.md) for measured pass rates and speed by model.
