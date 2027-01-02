//! The OS-neutral `shell` tool, with an extensible [`ShellRootHook`] for profile-specific
//! root helpers and configurable `[approvals] untrusted_shell_prefixes` output tainting.

use crate::policy::{self, Verdict};
use crate::run::{self, Env};
use async_trait::async_trait;
use omakai_core::config::{SandboxConfig, SudoConfig};
use omakai_core::{Risk, RiskDecision, Tool, ToolCtx, ToolOutput, ToolSpec};
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::Duration;

/// How long one non-root shell command may run before it is stopped.
pub const COMMAND_TIMEOUT: Duration = Duration::from_secs(60);

/// Default OS-neutral `shell` tool description used on the `generic` profile.
pub const GENERIC_SHELL_DESCRIPTION: &str =
    "Run a bash command on the user's computer and return its output. Use it for files, git, \
     packages, services, system information and anything the other tools do not cover. \
     Every command is shown to the user for approval first. No sudo. Stops after 60 seconds.";

/// Profile-specific extension point for narrow root helpers (such as Arch/Omarchy
/// `omakai-root`, `pacman`, and `omarchy update`).
#[async_trait]
pub trait ShellRootHook: Send + Sync {
    /// Optionally classify `command` under profile-specific `[sudo]` rules.
    /// Returning `None` falls back to universal `shell_risk` / `shell_risk_all`.
    fn classify(&self, command: &str, sudo: &SudoConfig) -> Option<Verdict>;

    /// Optionally execute `command` under profile-specific `[sudo]` rules.
    /// Returning `None` falls back to universal execution.
    async fn execute(&self, command: &str, sudo: &SudoConfig, ctx: &ToolCtx) -> Option<ToolOutput>;
}

fn string_arg<'a>(args: &'a Value, key: &str, example: &str) -> Result<&'a str, String> {
    match args.get(key) {
        Some(Value::String(text)) => Ok(text),
        Some(_) => Err(format!("`{key}` must be a string, e.g. {{\"{key}\": \"{example}\"}}")),
        None => Err(format!("missing `{key}`. Call this tool with {{\"{key}\": \"{example}\"}}")),
    }
}

fn cwd_of(ctx: &ToolCtx) -> Option<&std::path::Path> {
    ctx.cwd.is_dir().then_some(ctx.cwd.as_path())
}

fn finish(finished: run::Finished) -> ToolOutput {
    let (content, is_error) = finished.into_text();
    ToolOutput { content, is_error, untrusted: false, images: Vec::new() }
}

/// Nothing runs as root for a trigger or from a read-only chat, whatever is turned on.
pub fn no_root_here(ctx: &ToolCtx) -> Option<ToolOutput> {
    if ctx.unattended {
        return Some(ToolOutput::error(
            "The command was not run: nothing runs as root with nobody there. A trigger cannot use sudo.",
        ));
    }
    if ctx.read_only {
        return Some(ToolOutput::error(
            "The command was not run: this chat is read-only, and nothing runs as root from it.",
        ));
    }
    None
}

/// Format the result of a command that used `sudo` as written (`[sudo] all`), explaining how
/// to configure passwordless sudo when `sudo` asked for a password or terminal.
pub fn finish_root(finished: run::Finished) -> ToolOutput {
    let still_running = matches!(finished.outcome, run::Outcome::TimedOut(_) | run::Outcome::Cancelled);
    let asked = !finished.success()
        && ["a password is required", "a terminal is required", "is not in the sudoers", "is not allowed to"]
            .iter()
            .any(|s| finished.output.contains(s));
    let (mut content, is_error) = finished.into_text();
    if asked {
        content.push_str(
            "\nsudo asked for a password, so root is not set up for Omakai on this machine. The user sets it up once, in a terminal: omakai sudo setup --all",
        );
    } else if still_running {
        content.push_str(
            "\nWhat was started as root cannot be stopped from here: it may still be running. Do not start it again.",
        );
    }
    ToolOutput { content, is_error, untrusted: false, images: Vec::new() }
}

pub struct ShellTool {
    env: Arc<Env>,
    cap: usize,
    timeout: Duration,
    sandbox: SandboxConfig,
    sudo: SudoConfig,
    description: String,
    root_hook: Option<Arc<dyn ShellRootHook>>,
    untrusted_prefixes: Vec<String>,
    read_only_prefixes: Vec<String>,
}

impl ShellTool {
    pub fn new(env: Arc<Env>, cap: usize, sandbox: SandboxConfig, sudo: SudoConfig) -> Self {
        Self {
            env,
            cap,
            timeout: COMMAND_TIMEOUT,
            sandbox,
            sudo,
            description: GENERIC_SHELL_DESCRIPTION.to_string(),
            root_hook: None,
            untrusted_prefixes: Vec::new(),
            read_only_prefixes: Vec::new(),
        }
    }

    pub fn with_description(mut self, description: impl Into<String>) -> Self {
        self.description = description.into();
        self
    }

    pub fn with_root_hook(mut self, hook: Arc<dyn ShellRootHook>) -> Self {
        self.root_hook = Some(hook);
        self
    }

    pub fn with_untrusted_prefixes(mut self, prefixes: Vec<String>) -> Self {
        self.untrusted_prefixes = prefixes;
        self
    }

    pub fn with_read_only_prefixes(mut self, prefixes: Vec<String>) -> Self {
        self.read_only_prefixes = prefixes;
        self
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    fn verdict(&self, command: &str) -> Verdict {
        let base = if let Some(hook) = &self.root_hook
            && let Some(verdict) = hook.classify(command, &self.sudo)
        {
            verdict
        } else if self.sudo.enabled && self.sudo.all {
            policy::shell_risk_all(command)
        } else {
            policy::shell_risk(command)
        };
        if base.risk == Risk::Ask
            && base.auto_judgeable
            && !base.always_ask
            && !self.read_only_prefixes.is_empty()
            && policy::command_matches_read_only_prefixes(command, &self.read_only_prefixes)
        {
            return Verdict::read_only();
        }
        base
    }

    async fn run_with_sudo(&self, command: &str, ctx: &ToolCtx) -> ToolOutput {
        if let Some(refusal) = no_root_here(ctx) {
            return refusal;
        }
        let bash = self.env.find("bash").unwrap_or_else(|| "/bin/bash".into());
        let mut cmd = self.env.command(&bash);
        cmd.arg("-lc").arg(command);
        if let Some(cwd) = cwd_of(ctx) {
            cmd.current_dir(cwd);
        }
        let out = finish_root(
            run::run_sudo(cmd, Duration::from_secs(self.sudo.timeout_secs), self.cap, &ctx.cancel).await,
        );
        self.apply_taint(command, out)
    }

    fn apply_taint(&self, command: &str, mut out: ToolOutput) -> ToolOutput {
        if !self.untrusted_prefixes.is_empty()
            && policy::command_matches_untrusted_prefixes(command, &self.untrusted_prefixes)
        {
            out.untrusted = true;
        }
        out
    }
}

#[async_trait]
impl Tool for ShellTool {
    fn spec(&self) -> ToolSpec {
        let mut description = if self.sudo.enabled && self.sudo.all {
            self.description.replace(
                "No sudo. Stops after 60 seconds.",
                "`sudo` works and needs no password. Stops after 60 seconds, later with sudo.",
            )
        } else {
            self.description.clone()
        };
        if !self.read_only_prefixes.is_empty() {
            description.push_str(
                " Configured read-only commands piped only through pure filters (single-quoted `jq`, `grep`, `head`, `tail`, `wc`, `sort`, `uniq`, `cut`, `tr`) run without prompting; never pipe read output into `python`/`python3 -c`, `node -e`, `awk`, or `sed`, which require manual user approval.",
            );
        }
        ToolSpec {
            name: "shell".into(),
            description,
            parameters: json!({
                "type": "object",
                "properties": {
                    "command": { "type": "string", "description": "The bash command line, e.g. `ls -la ~/Downloads`." }
                },
                "required": ["command"]
            }),
        }
    }

    fn risk(&self, args: &Value) -> RiskDecision {
        match string_arg(args, "command", "ls -la") {
            Ok(command) => policy::shell_verdict_decision(self.verdict(command), command),
            Err(_) => RiskDecision::ask("shell (invalid arguments)", "the arguments could not be read"),
        }
    }

    fn reports_after_stop(&self) -> bool {
        self.sudo.enabled
    }

    async fn call(&self, args: Value, ctx: &ToolCtx) -> ToolOutput {
        let command = match string_arg(&args, "command", "ls -la") {
            Ok(command) => command,
            Err(e) => return ToolOutput::error(e),
        };
        if command.trim().is_empty() {
            return ToolOutput::error("empty command. Pass the bash command line in `command`.");
        }
        let verdict = self.verdict(command);
        if verdict.risk == Risk::Deny {
            return ToolOutput::error(format!("The command was not run: {}", verdict.reason));
        }
        if let Some(hook) = &self.root_hook
            && let Some(out) = hook.execute(command, &self.sudo, ctx).await
        {
            if out.content.starts_with("The command was not run:")
                || out.content.starts_with("The update was not run:")
            {
                return out;
            }
            return self.apply_taint(command, out);
        }

        let all = self.sudo.enabled && self.sudo.all;
        let names_root = all && policy::names_root(command);
        if names_root && let Some(refusal) = no_root_here(ctx) {
            return refusal;
        }
        if names_root && policy::runs_sudo(command) {
            return self.run_with_sudo(command, ctx).await;
        }
        let cmd = match run::bash_command(&self.env, &self.sandbox, command, cwd_of(ctx)) {
            Ok(cmd) => cmd,
            Err(why) => return ToolOutput::error(why),
        };
        let finished = if self.sandbox.write_guard && !self.sandbox.shell {
            let scope = if verdict.risk == Risk::ReadOnly || ctx.read_only {
                crate::landlock::WriteScope::ReadOnly
            } else {
                crate::landlock::WriteScope::Scoped { rw_paths: self.sandbox.rw_paths.clone() }
            };
            run::run_with_write_guard(cmd, self.timeout, self.cap, &ctx.cancel, &scope).await
        } else {
            run::run(cmd, self.timeout, self.cap, &ctx.cancel).await
        };
        let mut out = finish(finished);
        if names_root && out.is_error && out.content.contains("no new privileges") {
            out.content.push_str(
                "\nsudo works here only where it is the command itself. Write `sudo` in front of the command it should run, not inside another program's arguments.",
            );
        }
        self.apply_taint(command, out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio_util::sync::CancellationToken;

    #[tokio::test]
    async fn shell_stops_a_command_at_the_timeout() {
        let tool = ShellTool::new(Arc::new(Env::default()), 4000, SandboxConfig::default(), SudoConfig::default())
            .with_timeout(Duration::from_secs(3));
        let ctx = ToolCtx::new("s", std::env::temp_dir(), CancellationToken::new());
        let started = std::time::Instant::now();
        let out = tool.call(json!({"command": "echo before; sleep 30; echo finished"}), &ctx).await;
        assert!(started.elapsed() < Duration::from_secs(15));
        assert!(out.is_error);
        assert!(out.content.contains("before") && !out.content.contains("finished"), "{}", out.content);
        assert!(out.content.contains("[stopped: still running after"), "{}", out.content);
    }

    #[tokio::test]
    async fn shell_marks_output_untrusted_only_when_matching_configured_prefixes() {
        let tool = ShellTool::new(Arc::new(Env::default()), 4000, SandboxConfig::default(), SudoConfig::default())
            .with_untrusted_prefixes(vec!["printf".into()]);
        let ctx = ToolCtx::new("s", std::env::temp_dir(), CancellationToken::new());

        let tainted = tool.call(json!({"command": "echo clean | printf 'external-data'"}), &ctx).await;
        assert!(!tainted.is_error && tainted.untrusted, "{tainted:?}");
        assert_eq!(tainted.content, "external-data");

        let clean = tool.call(json!({"command": "echo local-only"}), &ctx).await;
        assert!(!clean.is_error && !clean.untrusted, "{clean:?}");

        // Denied commands do not run and do not taint.
        let denied = tool.call(json!({"command": "sudo printf nope"}), &ctx).await;
        assert!(denied.is_error && !denied.untrusted, "{denied:?}");
    }

    #[tokio::test]
    async fn read_only_prefixes_classify_as_read_only_while_preserving_output_taint() {
        let tool = ShellTool::new(Arc::new(Env::default()), 4000, SandboxConfig::default(), SudoConfig::default())
            .with_untrusted_prefixes(vec!["echo untrusted".into()])
            .with_read_only_prefixes(vec!["echo".into()]);
        let ctx = ToolCtx::new("s", std::env::temp_dir(), CancellationToken::new());

        let ro_dec = tool.risk(&json!({"command": "echo untrusted | head -5"}));
        assert_eq!(ro_dec.risk, Risk::ReadOnly);

        let out = tool.call(json!({"command": "echo untrusted | head -5"}), &ctx).await;
        assert!(!out.is_error && out.untrusted, "{out:?}");

        let write_dec = tool.risk(&json!({"command": "echo untrusted > /tmp/omakai-ro-test"}));
        assert_eq!(write_dec.risk, Risk::Ask);

        for bypass_attempt in [
            "echo a \\\r\ntouch marker1",
            "echo x\x0c# ; touch marker2",
            "echo x\u{a0}# ; touch marker2",
            "echo x | grep -E -e\x0c'|^|'\x0c-e /etc/hostname",
            "echo PWNED >&1\x0cx",
        ] {
            assert_eq!(
                tool.risk(&json!({"command": bypass_attempt})).risk,
                Risk::Ask,
                "must ask on non-IFS/CRLF Differential: {bypass_attempt:?}"
            );
        }
    }

    #[test]
    fn generic_shell_description_has_no_omarchy_references() {
        let tool = ShellTool::new(Arc::new(Env::default()), 4000, SandboxConfig::default(), SudoConfig::default());
        let desc = tool.spec().description;
        let low = desc.to_lowercase();
        assert!(!low.contains("omarchy"), "{low}");
        assert!(!low.contains("hypr"), "{low}");
        assert!(
            !desc.contains("pure filters"),
            "default shell description without read_only_prefixes must stay unchanged: {desc}"
        );

        let ro_tool = ShellTool::new(Arc::new(Env::default()), 4000, SandboxConfig::default(), SudoConfig::default())
            .with_read_only_prefixes(vec!["shardio-ops* episodes".into()]);
        let ro_desc = ro_tool.spec().description;
        assert!(
            ro_desc.ends_with(
                " Configured read-only commands piped only through pure filters (single-quoted `jq`, `grep`, `head`, `tail`, `wc`, `sort`, `uniq`, `cut`, `tr`) run without prompting; never pipe read output into `python`/`python3 -c`, `node -e`, `awk`, or `sed`, which require manual user approval."
            ),
            "{ro_desc}"
        );
    }

    #[test]
    fn shell_tool_distinguishes_omakai_repo_arguments_from_omakai_self_control() {
        let tool = ShellTool::new(
            Arc::new(Env::default()),
            4000,
            SandboxConfig::default(),
            SudoConfig::default(),
        )
        .with_read_only_prefixes(vec!["t3-escalate list".into()]);

        // Read-only prefix command passing `--repo omakai` classifies as `Risk::ReadOnly`.
        let ro = tool.risk(&json!({"command": "t3-escalate list --repo omakai"}));
        assert_eq!(ro.risk, Risk::ReadOnly, "{ro:?}");
        assert!(!ro.always_ask);

        let ro_piped = tool.risk(&json!({"command": "t3-escalate list --repo omakai | jq ."}));
        assert_eq!(ro_piped.risk, Risk::ReadOnly, "{ro_piped:?}");

        // Non-read-only commands merely mentioning `omakai` as a repo/crate/prose arg stay plain Ask.
        for plain_ask in [
            r#"t3-escalate start --repo omakai "investigate omakai trigger""#,
            "git -C /work/shardiolabs/omakai status",
            "cargo test -p omakai-proto",
            "rg foo crates/omakai-shell",
        ] {
            let dec = tool.risk(&json!({"command": plain_ask}));
            assert_eq!(dec.risk, Risk::Ask, "{plain_ask}: {dec:?}");
            assert!(!dec.always_ask, "{plain_ask} must not force always_ask: {dec:?}");
            assert!(dec.auto_judgeable, "{plain_ask} must remain auto_judgeable: {dec:?}");
        }

        // Actual Omakai commands, services, env vars, and config/state files still force `always_ask`.
        for protected in [
            "omakai mode ask",
            r#"bash -c "omakai trigger remove x""#,
            r#"om"ak"ai status"#,
            "cat ~/.config/omakai/config.toml",
            "pkill omakaid",
            "systemctl --user stop omakai.service",
            "OMAKAI_CONFIG_DIR=/tmp ls",
            "t3-escalate list --repo omakai ~/.config/omakai/config.toml",
        ] {
            let dec = tool.risk(&json!({"command": protected}));
            assert_eq!(dec.risk, Risk::Ask, "{protected}: {dec:?}");
            assert!(dec.always_ask, "{protected} must force always_ask: {dec:?}");
            assert!(!dec.auto_judgeable, "{protected} must disable auto_judgeable: {dec:?}");
        }
    }
}
