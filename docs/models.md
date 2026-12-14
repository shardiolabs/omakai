# Models

Omakai uses one model at a time. `omakai model` lists every model it can reach, from three sources, in one list.

| Source | What it is | How models get there |
|---|---|---|
| `capyctl` | [CapyCTL](https://github.com/edurdias/capyctl) recipes | Two ship with Omakai, one of them optional; add more with `omakai model add <directory-or-git-url>` |
| `omarchy` | Omarchy's local models | `omarchy models` on Omarchy releases that have it |
| `endpoint` | Any OpenAI-compatible server | `omakai model endpoint add` |

## The list

```
omakai model list
```

```
  MODEL               SOURCE   CONTEXT  SPEED   TOOLS    SIZE     STATE        ABOUT
* inkling-2-mini      omarchy  256k     -       -        -        downloaded   Inkling 2 Mini, an Omarchy local model.
  qwen4-35b-a3b-8gib  capyctl  32k      40 t/s  113/140  19.8 GB  needs setup  recommended for this machine. needs CapyCTL, which is not installed. ...
10 more do not fit this machine. See them with: omakai model list --all
To use a model that needs CapyCTL, run: omakai model setup
```

The columns are the name (`*` marks the one in use), who runs it, the context size, measured tokens a second, the tool-call score from the [benchmark](benchmark.md), the download size, the state, and a description. A `-` means not known.

The model in use comes first, then the recommended one, then those ready to use, then those that still need a download or setup.

- **`needs setup`** means the machine can run the model, but CapyCTL, the program that runs it, is not installed or its server is not running. The description says which. `omakai model setup` fixes both; see [Install](install.md#a-local-model) for the steps by hand. `omakai model use` on such a model downloads nothing and tells you the same.
- **Models that do not fit this machine** are counted in one line. `omakai model list --all` lists them last, each with the reason. When no model fits, they are listed anyway.
- When no model can be used yet, the list ends with the command to run.

`omakai model list --json` prints every model, one JSON object per line, neither reordered nor shortened; `needs_setup` is present only on a model that needs it.

## The recommended model

Omakai ships two recipes for an 8 GB NVIDIA GPU and marks the model it suggests for your machine in `omakai model`:

- **With an NVIDIA GPU of 8 GB or more and 20 GB of RAM:** `qwen4-35b-a3b-8gib`, Qwen4 35B-A3B at about 40 tokens a second.
- **Otherwise:** one of Omarchy's local models that is already set up.

`omakai model use qwen4-35b-a3b-8gib` downloads the model first, about 20 GB, into `~/models`. Nothing is downloaded unless you ask for it.

The second recipe is optional: `gemma4-26b-8gib`, Gemma 4 26B-A4B official QAT `Q4_0` (4-bit), 32k context, about 30 tokens a second, 16 GB of RAM, a 13.5 GB download. Its tool calls are not measured yet, so Omakai never suggests it and never starts it by itself. Use it with `omakai model use gemma4-26b-8gib`.

Both need CapyCTL 0.2.3 or later with a `llamacpp` engine registered. `omakai model setup` does all of that for you; see [Set up a local model](#set-up-a-local-model). By hand it is the steps in [Install](install.md#a-local-model). Without CapyCTL the two are still listed, marked `needs setup`, and the first is still the one recommended.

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
| CapyCTL | Downloads [CapyCTL's installer](https://edurdias.github.io/capyctl/install.sh) to a private file, then runs that file. The installer checks the release against its checksums. A CapyCTL older than 0.2.3 is offered the same. | `~/.local/bin/capyctl`, and the user service `capyctl-standalone` in `~/.config/systemd/user`, not started |
| Engine | Registers a `llama-server` with CapyCTL as the engine `llamacpp`: one on your `PATH`, else one it builds from llama.cpp v1.1.0 with CUDA. The build takes 10 to 30 minutes and about 3 GB, and shows its output as it runs. | `~/.local/share/omakai/llama.cpp/v1.1.0` |
| Service | Starts CapyCTL now and at every login (`systemctl --user enable --now capyctl-standalone`) and waits until it answers. A CapyCTL server that already answers is left alone. | nothing |
| Settings | Adds what the daemon needs to reach CapyCTL and is not in your settings: the file with its API key, and its path when it is not the first `capyctl` on your `PATH`. A value you set yourself is never changed. Then restarts the daemon. | lines under `[capyctl]` in `~/.config/omakai/config.toml` |
| Model | Downloads the model recommended for the machine, about 20 GB, and starts it, as `omakai model use` does. | `~/models` |

The engine comes before the service because CapyCTL does not start with no engine registered.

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
capyctl engine remove llamacpp                      # forget the engine
rm -r ~/.local/share/omakai/llama.cpp               # delete the build
systemctl --user disable --now capyctl-standalone   # stop the service
```

To remove CapyCTL itself, follow [its install guide](https://github.com/edurdias/capyctl/blob/main/docs/operations/install.md): its installer takes `--uninstall`. Then delete the lines the setup added under `[capyctl]` in `~/.config/omakai/config.toml` and run `omakai daemon restart`.

## Switch

```
omakai model                 # pick from the list
omakai model use <name>      # switch
omakai model stop            # unload
```

A switch stops the running local model, waits until its memory is really free, starts the new one and checks that it can call tools. If the new model fails, the previous one comes back. When two sources have a model of the same name, use `source:name`.

## Endpoints

```
omakai model endpoint add desk http://127.0.0.1:8080/v1 --model qwen
omakai model endpoint add big https://api.example.com/v1 --model big-1 --key-env BIG_API_KEY --context 128000
omakai model endpoint remove big
```

Omakai never stores a key: an endpoint names an environment variable (`--key-env`) or a file (`--key-file`) that holds it. An endpoint is checked before the local model is stopped, so a dead endpoint costs nothing.

Omakai does not start an endpoint's server, so it asks whether it is there: when the daemon starts, and every 20 seconds after. While the server does not answer, the status says no model is running instead of ready, and a local model that is up is used in its place. When the server is back, Omakai takes it up again by itself.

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

A model that is asleep loads again when you ask something. One that could not be loaded is different: `omakai status`, `omakai doctor` and the chat say it is not running and why (its server does not answer, CapyCTL is not started), with what to run. Omakai tries again the next time you ask.

## Speed

Two things make answers start quickly on a local model:

- **Reading ahead.** When the model loads, when you open the popup, and after each answer, Omakai has the model read everything up to your words. Your question is then the only new text.
- **Thinking effort.** Local models are asked to think at `minimal` effort. Change it with `reasoning_effort` under `[agent]` in the configuration. A model that does not take that level gets the nearest one it supports.

See [Configuration](configuration.md) for the settings, and [Benchmark](benchmark.md) for measured pass rates and speed by model.
