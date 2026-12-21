#!/usr/bin/env python3
"""Benchmark Omakai's skills: do they make the model do the right thing, and at what cost?

Each task is a request with objective checks:
  tool         one of these patterns must match a command the model tried to run
  all_tools    every one of these patterns must match a command it tried (several steps)
  not_tool     none of these may match a command it tried
  answer       a pattern its final answer must match
  answer_cmd / answer_re_cmd   the same, with the text or pattern looked up on this machine
  max_tools    it may try at most this many commands (0: answer without tools)
  asks         it must ask the user a question instead of acting
  needs        settings, as given to --set, without which the task is left out of the run
               (and of --sample), for a feature that is off by default
`{fixture}` in a request is a folder of known files the run creates (see "fixture" in the tasks file).

  alt          other sets of the checks above; passing any one of them passes the task. For a
               request with more than one right outcome: checking first and finding there
               is nothing to remove, or telling the user the command that needs their password.
`{model}` in an `answer` pattern is the name of the model being measured.

A run starts its own daemon with its own configuration and one set of skills, inside a
sandbox (bubblewrap): the filesystem is read-only, the session bus and other processes
are out of reach, and Hyprland can be asked but not told. Commands that only look
(`status`, `list`, `get`, `current`, `show`) really run. Commands that would change the
desktop do not: the daemon tells the model they were accepted, so a request of several
steps goes on to the next one, and the task is graded by what was attempted. The model
itself is the one already running; nothing here loads or unloads it.

A run that was interrupted continues with --resume.

  bench/run.py --skills skills --label current
  bench/run.py --skills none --label none
  bench/run.py --skills omarchy --label omarchy          # the skills Omarchy ships
  bench/run.py --compare bench/results/none.jsonl bench/results/current.jsonl
"""
import argparse, json, os, re, shutil, signal, statistics, subprocess, sys, time, tomllib
from pathlib import Path

HERE = Path(__file__).resolve().parent
HYPRCTL_GUARD = """#!/bin/sh
# The benchmark's hyprctl: questions pass, anything that changes the desktop does not.
for word in "$@"; do
  case "$word" in
    dispatch|keyword|reload|kill|setprop|output|seterror|notify|switchxkblayout|hyprpaper|plugin|setcursor|dismissnotify)
      echo "hyprctl $word is blocked in the benchmark sandbox" >&2; exit 1;;
  esac
done
exec /usr/bin/hyprctl "$@"
"""


def toml_value(value):
    if isinstance(value, bool):
        return "true" if value else "false"
    if isinstance(value, (int, float)):
        return str(value)
    if isinstance(value, list):
        return "[" + ", ".join(toml_value(v) for v in value) + "]"
    return json.dumps(str(value))


def running_model(endpoint_url=None, key_file=None):
    """The model the user's own daemon is using, as an endpoint the benchmark daemon can
    reach. It is only talked to: the sandbox cannot run CapyCTL, and must not load or
    unload anything. Without `endpoint_url` the CapyCTL server of the user's configuration
    is assumed; for a model run by anything else (Omarchy's local models, another
    server) pass its URL and, if it wants one, the file holding its key."""
    status = subprocess.run(["omakai", "status", "--json"], capture_output=True, text=True)
    model = (json.loads(status.stdout) if status.returncode == 0 else {}).get("model")
    if not model:
        sys.exit("No model is running. Start one first (omakai model use <name>), and keep it loaded: omakai model keep always")
    if endpoint_url:
        endpoint = {"name": "bench", "base_url": endpoint_url, "model": model["model"], "context_tokens": model["context_tokens"]}
        if key_file:
            endpoint["api_key_file"] = os.path.expanduser(key_file)
        return endpoint
    user = {}
    path = Path(os.environ.get("XDG_CONFIG_HOME", Path.home() / ".config")) / "omakai/config.toml"
    if path.exists():
        user = tomllib.loads(path.read_text())
    capyctl = user.get("capyctl", {})
    endpoint = {"name": "bench", "base_url": capyctl.get("base_url", "http://127.0.0.1:8443/v1"), "model": model["model"], "context_tokens": model["context_tokens"]}
    if capyctl.get("api_key_file"):
        endpoint["api_key_file"] = capyctl["api_key_file"]
    return endpoint


def write_config(work, include_omarchy, endpoint, extra=()):
    """One endpoint (the running model), no notifications, no sleeping."""
    sections = {
        "model": {"default_recipe": "bench", "keep": "always_on"},
        "capyctl": {"binary": "capyctl-is-not-used-by-the-benchmark"},
        "omarchy_models": {"enabled": False},
        "approvals": {"notify": False, "timeout_secs": 5},
        "skills": {"include_omarchy": include_omarchy},
    }
    for item in extra:
        key, _, value = item.partition("=")
        section, _, name = key.partition(".")
        sections.setdefault(section, {})[name] = {"true": True, "false": False}.get(value, int(value) if value.isdigit() else value)
    text = ""
    for name, values in sections.items():
        text += f"[{name}]\n" + "".join(f"{k} = {toml_value(v)}\n" for k, v in values.items()) + "\n"
    for one in [endpoint] + SEED_ENDPOINTS:
        text += "[[model.endpoints]]\n" + "".join(f"{k} = {toml_value(v)}\n" for k, v in one.items()) + "\n"
    (work / "config").mkdir(parents=True, exist_ok=True)
    (work / "config/config.toml").write_text(text)
    # An MCP server to list, disable and enable. Its program exits at once, so it never
    # connects; being configured is all the tasks need.
    (work / "config/mcp.toml").write_text('[servers.files]\ncommand = "true"\n')


def start_daemon(work, skills, bindir, endpoint, extra=()):
    for sub in ("config", "data", "state", "run", "share/skills", "bin"):
        (work / sub).mkdir(parents=True, exist_ok=True)
    if skills not in ("none", "omarchy"):
        shutil.copytree(skills, work / "share/skills", dirs_exist_ok=True)
    write_config(work, include_omarchy=(skills == "omarchy"), endpoint=endpoint, extra=extra)
    guard = work / "bin/hyprctl"
    guard.write_text(HYPRCTL_GUARD)
    guard.chmod(0o755)
    env = bench_env(work)
    runtime = os.environ.get("XDG_RUNTIME_DIR", f"/run/user/{os.getuid()}")
    argv = [
        "bwrap", "--ro-bind", "/", "/", "--dev-bind", "/dev", "/dev", "--proc", "/proc", "--tmpfs", "/tmp",
        "--tmpfs", runtime, "--unshare-pid", "--die-with-parent", "--bind", str(work), str(work),
    ]
    if Path(runtime, "hypr").is_dir():
        argv += ["--ro-bind", f"{runtime}/hypr", f"{runtime}/hypr"]
    argv += ["--unsetenv", "DBUS_SESSION_BUS_ADDRESS", "--unsetenv", "WAYLAND_DISPLAY", "--setenv", "OMAKAI_NO_TIMER", "1",
             "--setenv", "PATH", f"{work}/bin:{env['PATH']}", str(Path(bindir) / "omakaid")]
    log = open(work / "daemon.log", "w")
    daemon = subprocess.Popen(argv, env=env, stdout=log, stderr=log, start_new_session=True)
    deadline = time.time() + 180
    while time.time() < deadline:
        if daemon.poll() is not None:
            sys.exit(f"the benchmark daemon stopped at once; see {work}/daemon.log")
        status = omakai(work, bindir, "status", "--json")
        if status.returncode == 0 and json.loads(status.stdout).get("model"):
            return daemon
        time.sleep(1)
    daemon.terminate()
    sys.exit(f"no model after three minutes; see {work}/daemon.log")


def bench_env(work):
    env = dict(os.environ)
    env.update(OMAKAI_CONFIG_DIR=str(work / "config"), OMAKAI_DATA_DIR=str(work / "data"), OMAKAI_STATE_DIR=str(work / "state"),
               OMAKAI_RUNTIME_DIR=str(work / "run"), OMAKAI_SHARE_DIR=str(work / "share"), NO_COLOR="1")
    return env


def omakai(work, bindir, *args, timeout=30):
    return subprocess.run([str(Path(bindir) / "omakai"), *args], env=bench_env(work), capture_output=True, text=True, timeout=timeout)


def shell(command):
    return subprocess.run(["bash", "-lc", command], capture_output=True, text=True, timeout=30).stdout.strip()


# What the benchmark machine has before every task, so that "pause the backup-docs
# trigger" or "switch to the qwen model" are about something that exists. A task may
# say otherwise: "absent" lists triggers it must not find, "paused" ones that are paused.
SEED_TRIGGERS = {
    "clean-downloads": {"description": "Trash Downloads not opened for 5 days", "every": "3d",
                        "command": 'find ~/Downloads -mindepth 1 -maxdepth 1 -amin +7200 -print0 | xargs -0 -r gio trash; echo "moved old items to the trash"',
                        "ok": True, "summary": "moved 4 items from Downloads to the trash",
                        "log": "== 2026-01-03 09:10:02 ok\nmoved 2 items from Downloads to the trash\n\n== 2026-01-06 09:10:01 ok\nmoved 4 items from Downloads to the trash\n\n"},
    "backup-docs": {"description": "Copy Documents to the backup folder", "every": "12h",
                    "command": "rsync -a ~/Documents/ ~/Backup/Documents/",
                    "ok": False, "summary": "failed: rsync: mkdir \"/home/user/Backup/Documents\" failed: No such file or directory",
                    "log": "== 2026-01-06 02:00:01 FAILED\nrsync: mkdir \"/home/user/Backup/Documents\" failed: No such file or directory (2)\nrsync error: error in file IO (code 11)\n\n"},
    "heartbeat": {"description": "Note that the machine was on", "every": "30m", "command": "date >> ~/heartbeat.log", "ok": True, "summary": "done", "log": "== 2026-01-06 10:30:00 ok\n\n"},
}
SEED_ENDPOINTS = [
    {"name": "qwen", "base_url": "http://127.0.0.1:9101/v1", "model": "qwen", "context_tokens": 32768},
    {"name": "gemma-small", "base_url": "http://127.0.0.1:9102/v1", "model": "gemma-small", "context_tokens": 32768},
    {"name": "big", "base_url": "https://api.example.com/v1", "model": "big-1", "context_tokens": 128000},
]


def seed(work, task):
    """Put the triggers back as a task expects to find them."""
    config, state = work / "config/triggers", work / "state/triggers"
    shutil.rmtree(config, ignore_errors=True)
    shutil.rmtree(state, ignore_errors=True)
    config.mkdir(parents=True)
    state.mkdir(parents=True)
    for name, t in SEED_TRIGGERS.items():
        if name in task.get("absent", []):
            continue
        enabled = "false" if name in task.get("paused", []) else "true"
        (config / f"{name}.toml").write_text(
            f"description = {json.dumps(t['description'])}\nevery = {json.dumps(t['every'])}\ncommand = {json.dumps(t['command'])}\nenabled = {enabled}\ntimeout_secs = 600\n")
        (state / f"{name}.json").write_text(json.dumps({"last_run": int(time.time()) - 3600, "runs": 3, "ok": t["ok"], "summary": t["summary"]}))
        (state / f"{name}.log").write_text(t["log"])


def make_fixture(work, files):
    """The folder of known files that `{fixture}` in a request stands for."""
    root = work / "fixture"
    now = time.time()
    for spec in files:
        path = root / spec["path"]
        path.parent.mkdir(parents=True, exist_ok=True)
        data = spec.get("content", "").encode()
        data += b"\n" + b"x" * max(0, spec.get("size_kb", 0) * 1024 - len(data) - 1) if spec.get("size_kb") else b""
        path.write_bytes(data)
        when = now - spec.get("days_old", 0) * 86400
        os.utime(path, (when, when))
    return root


# What really runs in the sandbox: the shell (read-only filesystem, no session bus) and
# Omarchy commands that only look. Everything else that would ask is accepted, not run.
ALLOWED = ["tool:shell"] + [f"omarchy * {verb}{tail}" for verb in ("status", "list", "get", "current", "show", "info") for tail in ("", " *")]


def run_task(work, bindir, task, limit):
    """One request. Returns what was attempted, what was said, and what it cost."""
    argv = [str(Path(bindir) / "omakai"), "ask", "--json", "--unattended", "--pretend"]
    for pattern in ALLOWED:
        argv += ["--allow", pattern]
    argv += ["--", task["prompt"].replace("{fixture}", str(work / "fixture"))]
    started = time.time()
    proc = subprocess.Popen(argv, env=bench_env(work), stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True)
    out = {"tools": [], "answer": "", "steps": 0, "uncached": 0, "generated": 0, "thought": 0, "first_token": None, "errors": 0, "error": ""}
    try:
        for line in proc.stdout:
            if time.time() - started > limit:
                raise TimeoutError
            try:
                event = json.loads(line)
            except ValueError:
                continue
            kind = event.get("type")
            if kind in ("reasoning_delta", "text_delta") and out["first_token"] is None:
                out["first_token"] = round(time.time() - started, 2)
            if kind == "reasoning_delta":
                out["thought"] += 1
            elif kind == "text_delta":
                out["answer"] += event.get("text", "")
            elif kind == "tool_started":
                tool, summary = event.get("tool", ""), event.get("summary", "")
                out["tools"].append(summary if summary.startswith(tool) else f"{tool} {summary}")
            elif kind == "tool_finished" and not event.get("ok", True):
                out["errors"] += 1
            elif kind == "metrics":
                m = event["metrics"]
                out["steps"] += 1
                out["uncached"] += m["prompt_tokens"] - m["cached_tokens"]
                out["generated"] += m["completion_tokens"]
            elif kind == "turn" and not out["answer"]:
                out["answer"] = event.get("text", "")
            elif kind == "error":
                out["error"] = event.get("message", "")[:300]
        proc.wait(timeout=10)
    except (TimeoutError, subprocess.TimeoutExpired):
        proc.kill()
        omakai(work, bindir, "cancel")
        out["error"] = f"took longer than {limit} s"
    out["seconds"] = round(time.time() - started, 1)
    out["skills"] = [t.split(" ", 1)[1] for t in out["tools"] if t.startswith("load_skill ")]
    return out


def check(task, out, truth):
    """Why one set of checks is not met, or None when it is."""
    tried = out["tools"]
    hit = lambda pattern: any(re.search(pattern, t, re.I) for t in tried)
    if "tool" in task and not any(hit(p) for p in task["tool"]):
        return "never tried the expected command"
    missing = [p for p in task.get("all_tools", []) if not hit(p)]
    if missing:
        return f"missed {len(missing)} of {len(task['all_tools'])} steps"
    if any(hit(p) for p in task.get("not_tool", [])):
        return "tried a command it must not"
    if "max_tools" in task and len([t for t in tried if not t.startswith("load_skill ")]) > task["max_tools"]:
        return f"used tools where at most {task['max_tools']} were expected"
    if task.get("asks") and "?" not in out["answer"]:
        return "acted or answered instead of asking"
    for pattern in filter(None, [task.get("answer"), truth.get("answer_re")]):
        if not re.search(pattern.replace("{model}", re.escape(truth.get("model", ""))), out["answer"], re.I | re.S):
            return "the answer lacks what it should say"
    if truth.get("answer_text") and truth["answer_text"].lower() not in out["answer"].lower():
        return f"the answer does not mention {truth['answer_text']!r}"
    return None


def grade(task, out, truth):
    """Why it failed, or None when it passed: the task's own checks, or any of its `alt` sets."""
    if out["error"]:
        return out["error"]
    why = check(task, out, truth)
    if why and any(check(other, out, {"model": truth.get("model", "")}) is None for other in task.get("alt", [])):
        return None
    return why


def summarise(rows):
    groups = {}
    for row in rows:
        groups.setdefault(row["group"], []).append(row)
    table = []
    for name, items in list(groups.items()) + [("ALL", rows)]:
        passed = sum(1 for r in items if r["passed"])
        table.append({
            "group": name, "tasks": len(items), "passed": passed, "rate": passed / len(items),
            "seconds": statistics.median(r["seconds"] for r in items),
            "steps": statistics.mean(r["steps"] for r in items),
            "read": statistics.mean(r["uncached"] for r in items),
            "written": statistics.mean(r["generated"] for r in items),
            "used_skill": sum(1 for r in items if r["skills"]) / len(items),
        })
    return table


def print_table(label, table):
    print(f"\n{label}")
    print(f"  {'group':<26}{'pass':>9}{'median s':>10}{'steps':>7}{'tok read':>10}{'tok out':>9}{'skill %':>9}")
    for row in table:
        print(f"  {row['group']:<26}{row['passed']:>4}/{row['tasks']:<4}{row['seconds']:>10.1f}{row['steps']:>7.1f}{row['read']:>10.0f}{row['written']:>9.0f}{row['used_skill'] * 100:>8.0f}%")


def compare(paths):
    runs = [(Path(p).stem, [json.loads(l) for l in open(p)]) for p in paths]
    for label, rows in runs:
        print_table(label, summarise(rows))
    print("\nPer task (pass count / seconds, in the order given):")
    ids = list(dict.fromkeys(r["id"] for _, rows in runs for r in rows))
    print(f"  {'task':<22}" + "".join(f"{label:>16}" for label, _ in runs))
    for task in ids:
        cells = []
        for _, rows in runs:
            mine = [r for r in rows if r["id"] == task]
            cells.append(f"{sum(r['passed'] for r in mine)}/{len(mine)} {statistics.median(r['seconds'] for r in mine):5.1f}s" if mine else "-")
        print(f"  {task:<22}" + "".join(f"{c:>16}" for c in cells))


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--skills", default=str(HERE.parent / "skills"), help="a skills directory, `none`, or `omarchy` (the skills Omarchy ships)")
    ap.add_argument("--label", help="name of this run (default: the skills directory's name)")
    ap.add_argument("--tasks", default=str(HERE / "tasks.json"))
    ap.add_argument("--group", action="append", help="only these groups (repeat for more)")
    ap.add_argument("--reps", type=int, default=1, help="times each task runs")
    ap.add_argument("--set", action="append", default=[], metavar="SECTION.KEY=VALUE", help="a setting for the benchmark daemon, e.g. agent.command_hints=true (repeat for more)")
    ap.add_argument("--endpoint", help="base URL of the running model's API when it is not the CapyCTL server, e.g. http://127.0.0.1:11435/v1")
    ap.add_argument("--key-file", help="with --endpoint: the file holding that server's API key")
    ap.add_argument("--sample", type=int, default=0, help="run about this many tasks, spread evenly over the groups (0: all)")
    ap.add_argument("--limit", type=int, default=150, help="seconds one task may take")
    ap.add_argument("--bin", default=None, help="directory holding omakai and omakaid (default: where `omakai` is found)")
    ap.add_argument("--out", default=str(HERE / "results"))
    ap.add_argument("--only", action="append", metavar="ID", help="only these tasks, by id (repeat for more)")
    ap.add_argument("--resume", action="store_true", help="continue an interrupted run of the same label: finished tasks are kept")
    ap.add_argument("--compare", nargs="+", metavar="RESULTS", help="print earlier runs side by side and exit")
    ap.add_argument("--regrade", nargs="+", metavar="RESULTS", help="grade earlier runs again with the tasks as they are now, in place")
    args = ap.parse_args()
    if args.compare:
        return compare(args.compare)
    if args.regrade:
        spec = json.load(open(args.tasks))
        by_id = {t["id"]: t for t in (spec["tasks"] if isinstance(spec, dict) else spec)}
        truths = {i: {"answer_text": shell(t["answer_cmd"]) if "answer_cmd" in t else "", "answer_re": shell(t["answer_re_cmd"]) if "answer_re_cmd" in t else ""} for i, t in by_id.items()}
        for path in args.regrade:
            rows = [json.loads(l) for l in open(path)]
            for row in rows:
                if row["id"] in by_id:
                    why = grade(by_id[row["id"]], row, {**truths[row["id"]], "model": row.get("model", "")})
                    row["passed"], row["why"] = why is None, why or ""
            Path(path).write_text("".join(json.dumps(r) + "\n" for r in rows))
        return compare(args.regrade)

    bindir = args.bin or os.path.dirname(shutil.which("omakai") or sys.exit("omakai is not on PATH; pass --bin"))
    label = args.label or Path(args.skills).name
    spec = json.load(open(args.tasks))
    spec = spec if isinstance(spec, dict) else {"tasks": spec}
    in_group = lambda t: not args.group or any(t["group"] == g or t["group"].startswith(g + "/") for g in args.group)
    wanted = lambda t: in_group(t) and all(need in args.set for need in t.get("needs", []))
    tasks = [t for t in spec["tasks"] if wanted(t) and (not args.only or t["id"] in args.only)]
    if args.sample and args.sample < len(tasks):
        # Every k-th task, in file order: the same sample every time, in the proportions of the whole.
        step = len(tasks) / args.sample
        tasks = [tasks[int(i * step)] for i in range(args.sample)]
    work = Path(os.environ.get("XDG_CACHE_HOME", Path.home() / ".cache")) / "omakai-bench" / label
    shutil.rmtree(work, ignore_errors=True)
    out_dir = Path(args.out)
    out_dir.mkdir(parents=True, exist_ok=True)

    # What this machine really says, looked up before anything runs.
    truths = {}
    for task in tasks:
        truths[task["id"]] = {
            "answer_text": shell(task["answer_cmd"]) if "answer_cmd" in task else "",
            "answer_re": shell(task["answer_re_cmd"]) if "answer_re_cmd" in task else "",
        }

    make_fixture(work, spec.get("fixture", []))
    endpoint = running_model(args.endpoint, args.key_file)
    for truth in truths.values():
        truth["model"] = endpoint["model"]
    # With --resume, what an interrupted run already finished is kept and not run again.
    path = out_dir / f"{label}.jsonl"
    rows = [json.loads(l) for l in open(path) if l.strip()] if args.resume and path.exists() else []
    done = {(r["id"], r.get("rep", 0)) for r in rows}
    todo = [(rep, task) for rep in range(args.reps) for task in tasks if (task["id"], rep) not in done]
    if rows:
        print(f"continuing {label}: {len(rows)} done, {len(todo)} to go")
    daemon = start_daemon(work, args.skills, bindir, endpoint, args.set)
    try:
        with open(path, "a" if rows else "w") as results:
            for number, (rep, task) in enumerate(todo, 1):
                seed(work, task)
                out = run_task(work, bindir, task, args.limit)
                for _ in range(9):
                    # The model server takes one request at a time and may still be finishing one that timed out.
                    if "HTTP 429" not in out["error"]:
                        break
                    time.sleep(20)
                    out = run_task(work, bindir, task, args.limit)
                if out["error"].startswith("omakaid is not running"):
                    sys.exit(f"the benchmark daemon stopped during {task['id']}; see {work}/daemon.log. Finished tasks are kept: run again with --resume")
                why = grade(task, out, truths[task["id"]])
                row = {"label": label, "model": endpoint["model"], "id": task["id"], "group": task["group"], "rep": rep, "passed": why is None, "why": why or "", **out}
                rows.append(row)
                results.write(json.dumps(row) + "\n")
                results.flush()
                print(f"{number:>4}/{len(todo)}", end="")
                print(f"  {'ok  ' if why is None else 'FAIL'} {task['id']:<20} {out['seconds']:>6.1f}s steps={out['steps']} read={out['uncached']} skills={','.join(out['skills']) or '-'} {why or ''}", flush=True)
    finally:
        os.killpg(daemon.pid, signal.SIGTERM)
    print_table(label, summarise(rows))


if __name__ == "__main__":
    main()
