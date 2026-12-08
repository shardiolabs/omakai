# Benchmark

How well Omakai does what it is asked, how fast, and how much its skills contribute. These numbers come from the benchmark in `bench/`, which also gates changes to skills, instructions and command search.

## How it is measured

- **Tasks:** 562 graded requests in `bench/tasks.json`, from "what theme am I on?" to multi-step chores. The numbers below use a fixed sample of 140, spread evenly over the groups.
- **Grading:** each task has objective checks: the command the model must try, commands it must not try, what the answer must say, or that it must ask instead of acting.
- **Setup:** a separate daemon in a sandbox, talking to the model that is already running. Commands that would change the desktop are refused and graded by what was attempted.
- **Machine:** a laptop with an 8 GB NVIDIA GPU and 38 GB of RAM, Omakai 0.2.0, December 2026.
- **One run each.** A difference of a few tasks between two rows is within run-to-run noise.

## Models

The same 140 tasks, with Omakai's bundled skills.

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

- **No full run.** Every figure is from the 140-task sample; the complete 562 have not been run end to end.
- **Some failures are the grader's.** Checking state first and then declining a change is sensible, and is still marked as a failure by some tasks. The real pass rate is somewhat higher by an amount that has not been measured.
- **One machine.** Speed depends on the GPU and on how much of the model sits in RAM.

## Run it yourself

On a machine with Omarchy and a model running:

```
bench/run.py --sample 140 --label mine
bench/run.py --sample 140 --skills none --label none
bench/run.py --compare bench/results/none.jsonl bench/results/mine.jsonl
```

`bench/run.py --help` lists the rest: other skill sets, a different endpoint, single groups, repeated runs.
