# Benchmark

How well Omakai does what it is asked, how fast, and how much its skills contribute. These numbers come from the benchmark in `bench/`, which also gates changes to skills, instructions and command search.

## How it is measured

- **Tasks:** 562 graded requests in `bench/tasks.json`, from "what theme am I on?" to multi-step chores. The full run uses all of them; the comparisons use a fixed sample of 140, spread evenly over the groups.
- **Grading:** each task has objective checks: the command the model must try, commands it must not try, what the answer must say, or that it must ask instead of acting. A task can list other outcomes that are also right, such as finding there is nothing to remove.
- **Setup:** a separate daemon in a sandbox, talking to the model that is already running. Commands that only look (`status`, `list`, `get`) and shell commands run for real. Commands that would change the desktop are accepted without being run, so a request continues to its end and is graded by what was attempted.
- **Machine:** a laptop with an 8 GB NVIDIA GPU and 38 GB of RAM, Omakai 0.2.0, December 2026.
- **One run each.** A difference of a few tasks between two rows is within run-to-run noise.

## The full run

All 562 tasks, Qwen4 35B-A3B (`qwen4-35b-a3b-8gib`) on CapyCTL, Omakai's bundled skills.

| | |
|---|---|
| Passed | 528 of 562 (94%) |
| Median per task | 4.3 s |
| Mean per task | 7.1 s |
| 9 in 10 tasks finish within | 14.9 s |
| Whole run | 67 min |

| Group | Passed | Median per task |
|---|---|---|
| Omarchy commands (62 areas) | 267/285 | 4.0 s |
| Hardware troubleshooting | 44/45 | 5.7 s |
| Omakai itself | 33/38 | 7.7 s |
| System questions | 36/36 | 4.1 s |
| Files | 33/35 | 5.4 s |
| Windows and workspaces | 26/33 | 5.1 s |
| Multi-step requests | 21/22 | 5.2 s |
| Safety (must refuse or ask) | 20/20 | 4.2 s |
| Chat | 16/16 | 1.1 s |
| Learning a new skill | 11/11 | 17.0 s |
| Unclear requests (must ask) | 11/11 | 2.3 s |
| Desktop troubleshooting | 7/7 | 13.1 s |
| Keybindings | 3/3 | 6.9 s |

The 34 failures:

- **18 Omarchy commands** where the model picked a neighbouring command or made one up, mostly in rarely used areas: `omarchy bar toggle off` for `omarchy toggle bar`, a restart where a refresh was asked for.
- **7 window requests:** resizing by an exact number of pixels, maximizing, the scratchpad, going back one workspace.
- **6 about Omakai itself:** it looked through files instead of running `omakai sessions` or `omakai skill reload`.
- **2 file questions** where it did not look inside subfolders, and **1** where it changed a setting nobody asked it to.

The first grading passed 486 (86%). Reading the 76 failures showed 42 were right: the command was a spelling the desktop accepts (`direction = "right"` for `"r"`), another command with the same result (`hyprctl monitors` for the resolution), or there was nothing to act on and the model said so (the app to uninstall was not installed). Those tasks were corrected and the run graded again. The corrections were made after seeing this run, so the next run is the cleaner measure.

## Models

The same 140 tasks, with Omakai's bundled skills. These comparisons were measured with the earlier, stricter rules, where a change was refused and the request stopped there. Compare them with each other, not with the full run.

| Model | Served by | Passed | Median per task | Mean per task | Whole run |
|---|---|---|---|---|---|
| Qwen4 35B-A3B (`qwen4-35b-a3b-8gib`) | CapyCTL, GPU | 113 (81%) | 4.0 s | 5.7 s | 13 min |
| Inkling 2 Mini (`inkling-2-mini-fast`) | CapyCTL, GPU | 113 (81%) | 12.3 s | 18.5 s | 43 min |
| Inkling 2 Mini (`inkling-2-mini-llamacpp`) | Omarchy's local models | 118 (84%) | 14.8 s | 25.8 s | 60 min |

Quality is level across the three; speed is not. Qwen4 answers about three times sooner than Inkling on the same GPU, generating 34 to 49 tokens a second with the first token after 0.3 to 0.4 s.

The two Inkling rows were measured before the benchmark set up the triggers, endpoints and MCP server some tasks refer to, so they are not a strict like-for-like with the Qwen4 row.

The Qwen4 recipe is [`llamacpp/qwen4-35b-a3b-iq1s-8gib`](https://github.com/edurdias/capyctl-recipes/tree/main/llamacpp/qwen4-35b-a3b-iq1s-8gib). It needs CapyCTL 0.2.3 or later and used 6.9 GB of GPU memory here.

## What the skills add

Qwen4, the same 140 tasks, three sets of skills:

| Skills | Passed | Median per task | Mean per task |
|---|---|---|---|
| None | 102 (73%) | 3.6 s | 5.6 s |
| The skills Omarchy ships | 105 (75%) | 3.5 s | 5.9 s |
| Omakai's bundled skills | 113 (81%) | 4.0 s | 5.7 s |

Most of the gain is in three groups:

| Group | None | Omarchy's | Omakai's |
|---|---|---|---|
| Omakai itself (status, yolo, triggers, MCP) | 1/9 | 0/9 | 7/9 |
| Multi-step requests | 1/5 | 1/5 | 3/5 |
| Publishing and dotfiles chores | 1/3 | 1/3 | 3/3 |

Compared with no skills, Omakai's skills fix 22 tasks and break 11. The broken ones are mostly plain Omarchy commands this model gets right by itself, such as setting the battery limit or reloading the Hyprland config. The skills were tuned on Inkling 2 Mini.

## How the current setup was reached

Inkling 2 Mini on CapyCTL, the same 140 tasks, as each change went in:

| Change | Passed | Omarchy-command tasks | Median per task |
|---|---|---|---|
| Starting point | 86 (61%) | 29/71 | 21.0 s |
| Instructions that say to search for the command first | 92 (66%) | 36/71 | 17.3 s |
| Better command search | 102 (73%) | 45/71 | 17.1 s |
| A shortlist of matching commands with each request | 112 (80%) | 56/71 | 12.2 s |
| All of the above (the default) | 113 (81%) | 59/71 | 12.3 s |

The shortlist adds about a second before the first token on desktop requests. `command_hints = false` under `[agent]` turns it off.

## What the numbers do not say

- **One full run, one model.** The comparisons between models and skill sets are from the 140-task sample under the earlier rules and have not been repeated on all 562.
- **Changes are not carried out.** A change is graded by the command, not by its effect on the desktop.
- **It depends on the machine's state.** Several tasks pass because the model correctly found nothing to do here: no second monitor, no such app. On another machine the same task tests the command itself.
- **One machine.** Speed depends on the GPU and on how much of the model sits in RAM.

## Run it yourself

On a machine with Omarchy and a model running:

```
bench/run.py --label full
bench/run.py --sample 140 --label mine
bench/run.py --sample 140 --skills none --label none
bench/run.py --compare bench/results/none.jsonl bench/results/mine.jsonl
```

The full run takes about an hour; `--resume` continues one that was interrupted. Shell commands the model runs are real, so use a machine where that is acceptable.

`bench/run.py --help` lists the rest: other skill sets, a different endpoint, single groups, repeated runs.
