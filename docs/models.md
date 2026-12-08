# Models

Omakai uses one model at a time. `omakai model` lists every model it can reach, from three sources, in one list.

| Source | What it is | How models get there |
|---|---|---|
| `capyctl` | [CapyCTL](https://github.com/edurdias/capyctl) recipes | `omakai model add <directory-or-git-url>` |
| `omarchy` | Omarchy's local models | `omarchy models` on Omarchy releases that have it |
| `endpoint` | Any OpenAI-compatible server | `omakai model endpoint add` |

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

## Speed

Two things make answers start quickly on a local model:

- **Reading ahead.** When the model loads, when you open the popup, and after each answer, Omakai has the model read everything up to your words. Your question is then the only new text.
- **Thinking effort.** Local models are asked to think at `minimal` effort. Change it with `reasoning_effort` under `[agent]` in the configuration. A model that does not take that level gets the nearest one it supports.

See [Configuration](configuration.md) for the settings, and [Benchmark](benchmark.md) for measured pass rates and speed by model.
