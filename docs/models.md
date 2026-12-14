# Models

Omakai uses one model at a time. `omakai model` lists every model it can reach, from three sources, in one list.

| Source | What it is | How models get there |
|---|---|---|
| `capyctl` | [CapyCTL](https://github.com/edurdias/capyctl) recipes | Two ship with Omakai, one of them optional; add more with `omakai model add <directory-or-git-url>` |
| `omarchy` | Omarchy's local models | `omarchy models` on Omarchy releases that have it |
| `endpoint` | Any OpenAI-compatible server | `omakai model endpoint add` |

## The recommended model

Omakai ships two recipes for an 8 GB NVIDIA GPU and marks the model it suggests for your machine in `omakai model`:

- **With an NVIDIA GPU of 8 GB or more and 20 GB of RAM:** `qwen4-35b-a3b-8gib`, Qwen4 35B-A3B at about 40 tokens a second.
- **Otherwise:** one of Omarchy's local models that is already set up.

`omakai model use qwen4-35b-a3b-8gib` downloads the model first, about 20 GB, into `~/models`. Nothing is downloaded unless you ask for it.

The second recipe is optional: `gemma4-26b-8gib`, Gemma 4 26B-A4B official QAT `Q4_0` (4-bit), 32k context, about 30 tokens a second, 16 GB of RAM, a 13.5 GB download. Its tool calls are not measured yet, so Omakai never suggests it and never starts it by itself. Use it with `omakai model use gemma4-26b-8gib`.

Both need CapyCTL 0.2.3 or later with a `llamacpp` engine registered (`capyctl engine add <path to llama-server> --name llamacpp`).

Which model starts when the daemon does:

1. the one you chose last with `omakai model use`,
2. else `default_recipe` under `[model]` in the configuration,
3. else the recommended model, when it is already downloaded.

See [Benchmark](benchmark.md) for how the models compare.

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
