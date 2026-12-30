# AGENTS.md

Guidance for coding agents working in this repository.

## What this is

Omakai is a local-first assistant for the Omarchy desktop: a per-user daemon (`omakaid`), a CLI and terminal chat (`omakai`), and a bar widget. It drives a small local model through tool calls. User documentation is in `docs/`.

## Layout

| Path | What |
|---|---|
| `crates/omakai-proto` | Wire protocol (newline-delimited JSON over a unix socket) and standard paths. No logic. |
| `crates/omakai-core` | Traits (`ModelClient`, `ModelManager`, `Tool`, `Approver`, `SkillSource`) and `Config`. |
| `crates/omakai-model` | OpenAI-compatible streaming client; model sources (Keystone; Omarchy models; endpoints) and switching. |
| `crates/omakai-agent` | The agent loop, prompt building, session store (SQLite), read-ahead. |
| `crates/omakai-omarchy` | The `omarchy`, `hyprctl` and `shell` tools, the risk policy, desktop context, notifications. |
| `crates/omakai-skills` | Skill discovery, frontmatter, `load_skill`, scaffolding. |
| `crates/omakai-browser` | Native CDP browser navigation (`browser__*` deferred tools). |
| `crates/omakai-computer` | Native zero-root Wayland/Hyprland desktop control (`computer__*` deferred tools). |
| `crates/omakai-mcp` | MCP host: stdio and HTTP servers, OAuth. |
| `crates/omakai-channels` | Channels: chats that reach the daemon from outside the desktop (WhatsApp, Telegram), their files and message loop. |
| `crates/omakai-spaces` | Persistent local Spaces (instructions + project context) and versioned Artifacts (`space__*`, `artifact__*`), plus a loopback HTTP server so sibling HTML/JSON/SVG artifacts reach each other. |
| `crates/omakai-vault` | Optional local origin-bound credential vault (`vault__list`, `vault__request`, `vault__exec`), keyring/file secret storage, TOTP, output redaction. |
| `crates/omakaid` | The daemon: wiring, socket server, status hub, model keeper (sleep and wake). |
| `crates/omakai-cli` | The `omakai` binary: commands, one-shot, chat (ratatui), triggers. |
| `crates/omakai-testkit` | Helpers shared by the tests of the other crates (writing a stub script that can be run at once). Dev-dependency only. |
| `skills/` | Bundled skills, one directory each with a `SKILL.md`. |
| `recipes/` | Model recipes that ship with Omakai: a Keystone `deployment.yaml` and an `omakai.toml` saying what it needs and how to download it. |
| `shell-plugin/` | The bar widget (Quickshell QML). |
| `install/` | Installer, uninstaller, service unit, menu and Hyprland snippets, packaging. |

Each crate, and `skills/`, `bench/`, `install/`, `recipes/` and `docs/`, has its own `AGENTS.md`. Read it before changing that module: it holds the invariants and past mistakes that are specific to it. The widget's notes are below, because everything in `shell-plugin/` is installed into the bar.

## Build and test

```
cargo build --workspace
cargo test --workspace
cargo clippy --workspace --all-targets
```

Tests must pass on Linux and macOS and must not need Omarchy, a GPU, a model or the network: use the fakes in each crate's `tests/` directory.

## Rules that are easy to break

**Prompt cache.** A request is always `system prompt + stored messages` with the session's stored tool list. Never rebuild, reorder or edit anything already sent: request N must be a byte prefix of request N+1. Anything that changes per turn (desktop context) goes in the new user message; the clock time goes after the user's text, so everything before it can be read ahead.

**Tools.** The model sees six tools, always in this order: `omarchy`, `hyprctl`, `shell`, `load_skill`, `find_tools`, `call_tool`. MCP tools are reached through the last two and are never added to the list.

**Risk.** Every tool call is classified `ReadOnly`, `Ask` or `Deny` in `crates/omakai-omarchy/src/policy.rs`. New behaviour must not make something run unasked that used to ask. Unattended runs (triggers) never ask: they refuse anything outside their allow-list, and bypass does not apply to them. A turn from a channel asks in the chat unless bypass is on or that channel was set to bypass, and a read-only channel refuses every change whatever bypass says; a client cannot set this for itself (`PromptParams.asking` is never read from the socket). Nothing runs as root unless the owner turned on `[sudo] enabled`; then exactly three things do (`pacman -S`, `pacman -Syu`, `systemctl restart`), through a root-owned helper and never through a shell, asked about like any shell command, and never unattended or from a read-only channel (`crates/omakai-omarchy/AGENTS.md`). `[sudo] full_update`, a second switch that is also off by default and also needs a mark only root can leave on the machine, lets `omarchy update` run: for that one command the helper opens root to the user until the update ends, so it is asked about in those words and held to the same limits. `[sudo] all`, a third switch, off by default and needing `omakai sudo setup --all`, lets a shell line with `sudo` run as written and Omarchy commands that need root run: what the policy refuses without `sudo` it refuses with it, however the line is quoted or wrapped, and it is never unattended, never from a read-only channel and never answered by `auto` mode; there the same holds for a launch into a new window, which could use `sudo` unseen. The approval mode is `ask` by default; in `auto` (`omakai mode auto`) a decision model may answer a plain `Ask` in the person's place, never one that always asks, never after the session read untrusted content, never unattended or for a read-only channel, never a root command or one that touches Omakai's own settings, and any failure of it asks the person (`crates/omakai-agent/AGENTS.md`). Sub-agents (`agent__run`, off by default) run under the rules of the turn that started them, never looser: every call they make is classified and asked about as the parent's would be, and they cannot start sub-agents (`crates/omakai-agent/AGENTS.md`). The one lasting permission is a web site the person allowed by answering "always" to a question that named it: it covers only the browser steps listed in `crates/omakai-browser/AGENTS.md`, is never used unattended or by a read-only channel, and is shown and removed with `omakai site`.

**One model request at a time.** A local server has one slot. On a single local model or single endpoint, read-ahead calls queue and are never cancelled mid-flight; a turn waits for one in progress. When an endpoint configures `fallbacks`, background read-ahead primes on the primary leg are bounded and preempted by real turns so a stalled primary cannot block failover.

**Small model.** Bundled skills are limited in size by `crates/omakai-skills/tests/bundled.rs`: description under 160 characters, body under 6,000 bytes, exact commands written as `tool: argument`. Every `omarchy` command named in a skill must exist in the command catalog the tests check against.

**Protocol.** Add fields with `#[serde(default)]` so older clients and daemons keep working. A new `Call` or `State` needs handling in the daemon, the CLI, the chat and the widget.

**Messages.** Errors say what happened and what to do next, in plain words, with the command to run.

## The benchmark is the gate

`bench/run.py` runs graded tasks (`bench/tasks.json`) against a sandboxed daemon on a machine with Omarchy and a running model. A change to a skill, the instructions, a tool description or command search is kept only when it passes at least as many tasks and is not slower. Compare on the same tasks: `bench/run.py --sample 140 --label before`, then `--label after`, then `--compare`.

A comparison is only valid on the same tasks, with the same model and the same grading rules; a result measured under older rules is run again, not set beside a new one. When a task fails, read what the model did: fix the task if the answer was right, fix the skill if it was wrong. See `bench/AGENTS.md`.

## The bar widget

`shell-plugin/BarWidget.qml` has no logic of its own: it runs the `omakai` CLI (`watch --json`, `ask --json`, `approve`, `mode`, `model list --json`, `model use`, `trigger list --json`, `vault respond`) and shows the result. The comment at the top of the file lists the commands; keep it true.

- It matches daemon states by their text (`waiting_approval`, `thinking`, `loading`, `asleep`, `model_down`). A new `State` needs its icon, tooltip and colour there in the same change, and an unknown state must still show something sensible.
- The daemon or the CLI may be missing or may start later. Each such case is a state the widget shows with what to run, not an error or an empty bar.
- An approval must not be missed: it takes the urgent colour and can be answered from the popup.
- Use the shell's own colours so the widget follows the user's theme. `version` in `manifest.json` follows the workspace version.
- After an edit, restart the shell (`omarchy restart shell`) and look at the widget on a real bar in each state before calling the change done.

## Conventions

- What a user reads (output, errors, docs, the widget) is brief and plain, with no emojis.
- A feature is not done until `docs/` and, for a headline feature, the README describe it. Docs change in the same pull request as the behaviour.
- One concern per pull request, small enough to review in one sitting. Split a large feature into steps that each build and pass the tests.
- Secrets (channel keys, API keys, tokens) live in private files under the config or state directory. They never appear in the repository, a fixture, a log or an error message.
- Releases are cut only from `main`, once CI is green; see `install/RELEASING.md`.
- Omakai is MIT licensed.

- Rust 2024, one crate per concern, no `unwrap` outside tests.
- Comments explain why, not what.
- Nothing machine-specific in the repository: no home directories, hostnames, addresses or local folder names, in code, tests, fixtures or docs.
- A fix to a commit that is not yet pushed is squashed into that commit, not added as a separate "fix" commit.
- User-facing docs live in `docs/` and the README; keep them in step with behaviour. No planning documents in the repository.
- The project is independent of Omarchy: do not use its name or marks beyond describing compatibility.

## Trying it on a desktop

```
cargo build --release -p omakaid -p omakai-cli
install/install.sh --from-dir .
omakai doctor
```

The bar keeps old widget code until the shell restarts; the installer does that when the widget changes.
