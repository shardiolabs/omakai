//! Deferred tools exposed by [`crate::VaultHost`]: `vault__list` and `vault__exec`.

use crate::redact::redact_secret;
use crate::store::{Vault, check_env_var, check_name};
use async_trait::async_trait;
use omakai_core::config::VaultConfig;
use omakai_core::{Risk, RiskDecision, Tool, ToolCtx, ToolOutput, ToolSpec};
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::Duration;

pub fn all_tools(vault: Arc<Vault>, config: VaultConfig) -> Vec<Arc<dyn Tool>> {
    vec![Arc::new(VaultListTool { vault: vault.clone() }), Arc::new(VaultExecTool { vault, config })]
}

struct VaultListTool {
    vault: Arc<Vault>,
}

#[async_trait]
impl Tool for VaultListTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "vault__list".into(),
            description: "List configured credential vault entries (names, kinds, bound origins, usernames, and environment variable names). Never returns secret values.".into(),
            parameters: json!({
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }),
        }
    }

    fn risk(&self, _args: &Value) -> RiskDecision {
        RiskDecision::read_only("vault list")
    }

    fn returns_untrusted(&self) -> Option<bool> {
        Some(false)
    }

    async fn call(&self, _args: Value, _ctx: &ToolCtx) -> ToolOutput {
        let entries = match self.vault.list() {
            Ok(entries) => entries,
            Err(e) => return ToolOutput::error(format!("cannot read vault metadata: {e:#}")),
        };
        if entries.is_empty() {
            return ToolOutput::ok(
                "No vault entries configured. Add one in a terminal with: omakai vault add <name> --env <VAR>",
            );
        }
        let mut lines = Vec::with_capacity(entries.len());
        for (name, meta) in entries {
            let mut parts = vec![format!("{name} ({})", meta.kind.as_str())];
            if let Some(origin) = meta.origin {
                parts.push(format!("origin={origin}"));
            }
            if let Some(username) = meta.username {
                parts.push(format!("username={username}"));
            }
            if let Some(env_var) = meta.env_var {
                parts.push(format!("env={env_var}"));
            }
            if !meta.description.is_empty() {
                parts.push(format!("- {}", meta.description));
            }
            lines.push(parts.join(" "));
        }
        ToolOutput::ok(lines.join("\n"))
    }
}

struct VaultExecTool {
    vault: Arc<Vault>,
    config: VaultConfig,
}

impl VaultExecTool {
    fn validate_request(&self, args: &Value) -> std::result::Result<(String, String, String), (String, String)> {
        let entry = args.get("entry").and_then(Value::as_str).map(str::trim).unwrap_or("");
        let command = args.get("command").and_then(Value::as_str).map(str::trim).unwrap_or("");
        let summary = if entry.is_empty() {
            "vault exec".to_string()
        } else if command.is_empty() {
            format!("vault exec [{entry}]")
        } else {
            format!("vault exec [{entry}] {}", compact_one_line(command, 160))
        };
        if entry.is_empty() {
            return Err((summary, "missing `entry`: pass a vault entry name from `vault__list`".into()));
        }
        if let Err(e) = check_name(entry) {
            return Err((summary, format!("{e:#}")));
        }
        if command.is_empty() {
            return Err((summary, "missing `command`: pass the shell command to run".into()));
        }
        let verdict = omakai_omarchy::policy::shell_risk(command);
        if verdict.risk == Risk::Deny {
            return Err((summary, verdict.reason));
        }
        let meta = match self.vault.get_meta(entry) {
            Ok(Some(meta)) => meta,
            Ok(None) => return Err((summary, format!("no vault entry named `{entry}`. List entries with: omakai vault list"))),
            Err(e) => return Err((summary, format!("cannot read vault metadata: {e:#}"))),
        };
        let Some(env_var) = meta.env_var else {
            return Err((
                summary,
                format!(
                    "vault entry `{entry}` has no environment variable configured. Re-add it with: omakai vault add {entry} --env <VAR>"
                ),
            ));
        };
        if let Err(e) = check_env_var(&env_var) {
            return Err((summary, format!("{e:#}")));
        }
        Ok((entry.to_string(), env_var, command.to_string()))
    }
}

#[async_trait]
impl Tool for VaultExecTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "vault__exec".into(),
            description: "Run a shell command with one vault secret injected into its configured environment variable. Always asks the user for approval and redacts the secret value from command output.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "entry": {
                        "type": "string",
                        "description": "Vault entry name from vault__list"
                    },
                    "command": {
                        "type": "string",
                        "description": "Shell command to run with the entry's environment variable set"
                    }
                },
                "required": ["entry", "command"],
                "additionalProperties": false
            }),
        }
    }

    fn risk(&self, args: &Value) -> RiskDecision {
        match self.validate_request(args) {
            Ok((entry, env_var, command)) => {
                let shown = compact_one_line(&command, 160);
                RiskDecision::ask_always(
                    format!("vault exec [{entry} -> ${env_var}] {shown}"),
                    "it runs a command with a secret injected from your vault (always asks; secret is redacted from output)",
                )
            }
            Err((summary, why)) => RiskDecision::deny(summary, why),
        }
    }

    fn returns_untrusted(&self) -> Option<bool> {
        Some(true)
    }

    async fn call(&self, args: Value, ctx: &ToolCtx) -> ToolOutput {
        let (entry, _, command) = match self.validate_request(&args) {
            Ok(valid) => valid,
            Err((_, why)) => return ToolOutput::error(why),
        };
        let (env_var, secret) = match self.vault.secret_for_env(&entry).await {
            Ok(pair) => pair,
            Err(e) => return ToolOutput::error(format!("{e:#}")),
        };

        let mut cmd = tokio::process::Command::new("bash");
        cmd.args(["-lc", &command]).current_dir(&ctx.cwd).env(&env_var, &secret);

        let timeout = Duration::from_secs(self.config.timeout_secs.clamp(5, 300));
        let output_cap = self.config.output_bytes.max(512);
        // Capture extra bytes before redaction so a secret is scrubbed before final capping.
        let capture_cap = output_cap.saturating_mul(4).clamp(16_384, 262_144);

        let finished = omakai_omarchy::run::run(cmd, timeout, capture_cap, &ctx.cancel).await;
        let (text, is_error) = finished.into_text();
        let scrubbed = redact_secret(&text, &entry, &secret);
        let capped = omakai_omarchy::run::cap_output(&scrubbed, output_cap);
        ToolOutput { content: capped, is_error, untrusted: true }
    }
}

fn compact_one_line(text: &str, max_chars: usize) -> String {
    let single: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut chars = single.chars();
    let head: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() { format!("{head}...") } else { head }
}
