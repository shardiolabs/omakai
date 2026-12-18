# bench

`run.py` runs the graded tasks in `tasks.json` against a sandboxed daemon on a machine with the Omarchy desktop and a running model. It is the gate for every change to a skill, the instructions, a tool description or command search.

- A change is kept only when it passes at least as many tasks and is not slower. Compare like with like: the same tasks, the same model and the same grading rules. A run graded under older rules is not comparable with a newer one; run both sides again.
- Quick check: `bench/run.py --sample 140 --label before`, then `--label after`, then `--compare`. The complete run is all 562 tasks that need no setting (`--label full`). A task with `needs` runs only when every setting it names is given with `--set`, so a feature that is off by default does not change the sample: the seven `subagents` tasks run with `--set subagents.enabled=true`, on both sides of a comparison. `--resume` continues an interrupted run of the same label; `--only <id>` runs single tasks.
- The daemon runs in a bubblewrap sandbox with its own `OMAKAI_*_DIR` directories: the filesystem is read-only, the session bus and other processes are out of reach, Hyprland can be asked but not told, and the network stays open. Changes are accepted without being run (`omakai ask --unattended --pretend`). Looking commands and shell commands do run, inside that sandbox, so a shell command that writes fails with a read-only error. A model that then reports a broken disk is reacting to the sandbox, not to the machine.
- A task accepts every command that is right, not one spelling of it. `tool` is any-of; `alt` holds other acceptable outcomes, such as saying there is nothing to act on when the app is not installed or the monitor does not exist. `not_tool` and `asks` hold what must not happen.
- When a task fails, read what the model did before changing anything. If the answer was right, fix the task. If it was wrong, fix the skill for that kind of request. Never widen a task to let a wrong answer pass.
- Regrade (`--regrade`) on the machine that produced the run: the expected answers come from that machine's own state.
- `tasks.json` holds one task per line so a diff shows what changed. It contains no machine paths; use the `{fixture}` and `{model}` placeholders.
- Result files hold paths and output from the machine they ran on. Do not commit them. `docs/benchmark.md` gets numbers and method only, including how many tasks were corrected after a run and why.

Check: `python3 -m py_compile bench/run.py` and `python3 -c "import json; json.load(open('bench/tasks.json'))"`.
