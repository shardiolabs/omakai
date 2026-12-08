# AGENTS.md

Guidance for coding agents working in this repository.

## What this is

Omakai is a local-first assistant for the Omarchy desktop: a per-user daemon (`omakaid`), a CLI and terminal chat (`omakai`), and a bar widget. It drives a small local model through tool calls. User documentation is in `docs/`.

## Layout

| Path | What |
|---|---|
| `crates/omakai-proto` | Wire protocol (newline-delimited JSON over a unix socket) and standard paths. No logic. |
| `crates/omakai-core` | Traits (`ModelClient`, `ModelManager`, `Tool`, `Approver`, `SkillSource`) and `Config`. |
| `crates/omakai-model` | OpenAI-compatible streaming client; model sources (CapyCTL, Omarchy models, endpoints) and switching. |
| `crates/omakai-agent` | The agent loop, prompt building, session store (SQLite), read-ahead. |
| `crates/omakai-omarchy` | The `omarchy`, `hyprctl` and `shell` tools, the risk policy, desktop context, notifications. |
| `crates/omakai-skills` | Skill discovery, frontmatter, `load_skill`, scaffolding. |
| `crates/omakai-mcp` | MCP host: stdio and HTTP servers, OAuth. |
| `crates/omakai-channels` | Channels: chats that reach the daemon from outside the desktop (WhatsApp), their files and message loop. |
| `crates/omakaid` | The daemon: wiring, socket server, status hub, model keeper (sleep and wake). |
| `crates/omakai-cli` | The `omakai` binary: commands, one-shot, chat (ratatui), triggers. |
| `skills/` | Bundled skills, one directory each with a `SKILL.md`. |
| `recipes/` | Model recipes that ship with Omakai: a CapyCTL `deployment.yaml` and an `omakai.toml` saying what it needs and how to download it. |
| `shell-plugin/` | The bar widget (Quickshell QML). |
| `install/` | Installer, uninstaller, service unit, menu and Hyprland snippets, packaging. |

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

**Risk.** Every tool call is classified `ReadOnly`, `Ask` or `Deny` in `crates/omakai-omarchy/src/policy.rs`. New behaviour must not make something run unasked that used to ask. Unattended runs (triggers) never ask: they refuse anything outside their allow-list, and yolo does not apply to them. A turn from a channel asks in the chat even with yolo on, unless that channel was set to yolo; a client cannot set this for itself (`PromptParams.asking` is never read from the socket).

**One model request at a time.** A local server has one slot. Read-ahead calls queue and are never cancelled mid-flight; a turn waits for one in progress.

**Small model.** Bundled skills are limited in size by `crates/omakai-skills/tests/bundled.rs`: description under 160 characters, body under 6,000 bytes, exact commands written as `tool: argument`. Every `omarchy` command named in a skill must exist in the command catalog the tests check against.

**Protocol.** Add fields with `#[serde(default)]` so older clients and daemons keep working. A new `Call` or `State` needs handling in the daemon, the CLI, the chat and the widget.

**Messages.** Errors say what happened and what to do next, in plain words, with the command to run.

## The benchmark is the gate

`bench/run.py` runs graded tasks (`bench/tasks.json`) against a sandboxed daemon on a machine with Omarchy and a running model. A change to a skill, the instructions, a tool description or command search is kept only when it passes at least as many tasks and is not slower. Compare on the same tasks: `bench/run.py --sample 140 --label before`, then `--label after`, then `--compare`.

## Conventions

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
