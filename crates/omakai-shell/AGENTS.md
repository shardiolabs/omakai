# omakai-shell

OS-neutral shell execution (`src/run.rs`), word splitting (`src/words.rs`), Linux Landlock write guard (`src/landlock.rs`), universal shell risk classifier (`src/policy.rs`), and `ShellTool` (`src/tool.rs`).

- Every shell command is classified `ReadOnly`, `Ask` or `Deny` in `src/policy.rs` (`shell_risk`, `shell_risk_all`, `shell_deny_reason`). A change here must never make something run unasked that used to ask. When unsure, it asks.
- Keep this crate free of Omarchy, Arch Linux (`pacman`), or Hyprland specifics. Profile-specific privileged helpers (such as Omarchy's `omakai-root` and `omarchy update` window) plug into `ShellTool` through `ShellRootHook` (`ShellTool::with_root_hook`).
- Non-root `ShellTool` invocations and `run::bash_command` (shared with `omakai-vault`'s `vault__exec`) run `bash --noprofile --norc -c` with `BASH_ENV` removed and an explicit usable `PATH` so login and startup profiles are never sourced on tool runs.
- Sandbox and write-guard requests fail closed when the host cannot enforce them:
  - `[sandbox] shell = true` wraps commands in Linux `bwrap` (`run::wrap_bwrap`) with `--die-with-parent`, `--unshare-pid`, read-only `/`, private `/tmp`, and `--tmpfs` masks applied last over `/run/user`, `~/.ssh`, `~/.gnupg`, `~/.aws`, and Omakai's config and state directories. On non-Linux hosts or when `bwrap` is absent, `wrap_bwrap` returns an error and runs nothing.
  - `[sandbox] write_guard = true` (when `shell = false`) confines non-root `ShellTool` and `vault__exec` commands with a pure-syscall Linux Landlock ABI 3+ write guard (`src/landlock.rs`, `WriteScope::ReadOnly` vs `WriteScope::Scoped`). On non-Linux or kernels below Landlock ABI 3, `write_guard = true` fails closed and runs nothing. Never apply Landlock to `[sudo]` execution paths.
- On Linux, non-root `run::run`, `run_stdout`, and `run_with_write_guard` calls that are not wrapped in `bwrap --unshare-pid` spawn through a dedicated forked `PR_SET_CHILD_SUBREAPER` child supervisor so `setsid()` / `setpgid()` grandchildren are reaped on timeout or cancellation.
- When `[approvals] untrusted_shell_prefixes` is non-empty, `ShellTool` checks normalized pipeline/subcommand segments via `policy::command_matches_untrusted_prefixes` (skipping env assignments and common command wrappers) and marks matching command outputs `ToolOutput.untrusted = true` so the session records taint.
- When `[approvals] read_only_shell_prefixes` is non-empty, `ShellTool` classifies a plain `Ask` command as `ReadOnly` only when `policy::command_matches_read_only_prefixes` proves every simple command segment matches a configured prefix (or pipes into a stdin-only `head`/`tail`/`wc`/`grep`/`jq` filter with zero file operands), with no variables, substitutions, globs, wrappers, or file redirections. Empty by default.

Test: `cargo test -p omakai-shell`. Tests must pass on Linux and macOS without `bwrap`, Omarchy, or root access.
