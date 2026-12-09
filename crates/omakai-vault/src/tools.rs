//! Deferred tools exposed by [`crate::VaultHost`]: `vault__list`, `vault__request`, and `vault__exec`.

use crate::redact::redact_secret;
use crate::store::{Vault, VaultEntry, VaultKind, canonicalize_origin, check_env_var, check_name};
use async_trait::async_trait;
use omakai_core::config::VaultConfig;
use omakai_core::{Risk, RiskDecision, SecretOutcome, SecretRequester, Tool, ToolCtx, ToolOutput, ToolSpec};
use omakai_proto::{Event, SecretRequest};
use serde_json::{Value, json};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

static NEXT_SECRET_REQ: AtomicU64 = AtomicU64::new(1);

pub fn all_tools(
    vault: Arc<Vault>,
    config: VaultConfig,
    requester: Option<Arc<dyn SecretRequester>>,
) -> Vec<Arc<dyn Tool>> {
    let mut out: Vec<Arc<dyn Tool>> = vec![
        Arc::new(VaultListTool { vault: vault.clone() }),
        Arc::new(VaultExecTool { vault: vault.clone(), config }),
    ];
    if let Some(requester) = requester {
        out.push(Arc::new(VaultRequestTool { vault, requester }));
    }
    out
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

    async fn call(&self, _args: Value, ctx: &ToolCtx) -> ToolOutput {
        let mut entries = match self.vault.list() {
            Ok(entries) => entries,
            Err(e) => return ToolOutput::error(format!("cannot read vault metadata: {e:#}")),
        };
        let ephemeral = self.vault.list_ephemeral(&ctx.session);
        let mut ephemeral_names = std::collections::HashSet::new();
        for (name, meta) in ephemeral {
            if !entries.iter().any(|(n, _)| *n == name) {
                ephemeral_names.insert(name.clone());
                entries.push((name, meta));
            }
        }
        if entries.is_empty() {
            return ToolOutput::ok(
                "No vault entries configured yet. Call `vault__request` to ask the user for a credential through the secure store prompt, or ask them to run `/vault` in chat.",
            );
        }
        let mut lines = Vec::with_capacity(entries.len());
        for (name, meta) in entries {
            let mut parts = vec![format!("{name} ({})", meta.kind.as_str())];
            if ephemeral_names.contains(&name) {
                parts.push("[session-only]".into());
            }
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

struct VaultRequestTool {
    vault: Arc<Vault>,
    requester: Arc<dyn SecretRequester>,
}

struct ParsedSecretRequest {
    name: String,
    kind: VaultKind,
    origin: Option<String>,
    username: Option<String>,
    env_var: Option<String>,
    prompt: String,
}

impl VaultRequestTool {
    fn parse_args(&self, args: &Value) -> std::result::Result<ParsedSecretRequest, (String, String)> {
        let name = args.get("name").and_then(Value::as_str).map(str::trim).unwrap_or("");
        let prompt = args.get("prompt").and_then(Value::as_str).map(str::trim).unwrap_or("");
        let summary = if name.is_empty() {
            "vault request".to_string()
        } else {
            format!("vault request [{name}]")
        };
        if name.is_empty() {
            return Err((summary, "missing `name`: choose a short lowercase vault entry name (e.g. `github`)".into()));
        }
        if let Err(e) = check_name(name) {
            return Err((summary, format!("{e:#}")));
        }
        if prompt.is_empty() {
            return Err((summary, "missing `prompt`: explain in one short line what secret is needed".into()));
        }
        let kind_str = args.get("kind").and_then(Value::as_str).map(str::trim).unwrap_or("token");
        let kind = match kind_str {
            "" | "token" => VaultKind::Token,
            "api_key" | "api-key" => VaultKind::ApiKey,
            "login" => VaultKind::Login,
            "totp" => VaultKind::Totp,
            other => return Err((summary, format!("invalid `kind` `{other}`: use `token`, `api_key`, `login`, or `totp`"))),
        };
        let origin = match args.get("origin").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) {
            Some(raw) => match canonicalize_origin(raw, true) {
                Ok(o) => Some(o),
                Err(e) => return Err((summary, format!("{e:#}"))),
            },
            None => None,
        };
        if kind == VaultKind::Login && origin.is_none() {
            return Err((summary, "a `login` secret request requires `origin` (https://<host>)".into()));
        }
        let env_var = match args.get("env_var").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) {
            Some(var) => {
                if let Err(e) = check_env_var(var) {
                    return Err((summary, format!("{e:#}")));
                }
                Some(var.to_string())
            }
            None => None,
        };
        let username = args
            .get("username")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        Ok(ParsedSecretRequest {
            name: name.to_string(),
            kind,
            origin,
            username,
            env_var,
            prompt: compact_one_line(prompt, 140),
        })
    }
}

#[async_trait]
impl Tool for VaultRequestTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "vault__request".into(),
            description: "Ask the user for a missing credential (password, API key, or token) via a masked in-chat Secure Store prompt. The user enters it privately and chooses whether to save it to the vault; the model never sees the secret value.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "name": {
                        "type": "string",
                        "description": "Short lowercase vault entry name (e.g. github, hotmail, openai)"
                    },
                    "prompt": {
                        "type": "string",
                        "description": "One short sentence telling the user what credential is needed (e.g. Sign in to login.live.com)"
                    },
                    "kind": {
                        "type": "string",
                        "enum": ["token", "api_key", "login", "totp"],
                        "description": "Credential kind (default: token)"
                    },
                    "origin": {
                        "type": "string",
                        "description": "Exact canonical origin (https://<host>[:port]); required for login"
                    },
                    "username": {
                        "type": "string",
                        "description": "Optional non-secret username or email to pre-fill"
                    },
                    "env_var": {
                        "type": "string",
                        "description": "Optional environment variable name for vault__exec (e.g. GITHUB_TOKEN)"
                    }
                },
                "required": ["name", "prompt"],
                "additionalProperties": false
            }),
        }
    }

    fn risk(&self, args: &Value) -> RiskDecision {
        match self.parse_args(args) {
            Ok(req) => RiskDecision::read_only(format!("vault request [{}] {}", req.name, req.prompt)),
            Err((summary, why)) => RiskDecision::deny(summary, why),
        }
    }

    fn returns_untrusted(&self) -> Option<bool> {
        Some(false)
    }

    async fn call(&self, args: Value, ctx: &ToolCtx) -> ToolOutput {
        if ctx.unattended {
            return ToolOutput::error(
                "Cannot ask for a secret during an unattended run because nobody is at the terminal.",
            );
        }
        let parsed = match self.parse_args(&args) {
            Ok(p) => p,
            Err((_, why)) => return ToolOutput::error(why),
        };
        if self.vault.has_secret_in_session(&ctx.session, &parsed.name).await {
            return ToolOutput::ok(format!(
                "Vault entry `{}` already has a secret stored. Use `vault__exec` with entry `{}` directly.",
                parsed.name, parsed.name
            ));
        }

        let request_id = format!("sec-{}-{}", ctx.session, NEXT_SECRET_REQ.fetch_add(1, Ordering::Relaxed));
        let request = SecretRequest {
            id: request_id.clone(),
            session: ctx.session.clone(),
            name: parsed.name.clone(),
            kind: parsed.kind.as_str().to_string(),
            origin: parsed.origin.clone(),
            username: parsed.username.clone(),
            env_var: parsed.env_var.clone(),
            prompt: parsed.prompt.clone(),
        };

        if let Some(events) = &ctx.events {
            let _ = events.send(Event::SecretRequested { request: request.clone() }).await;
        }
        let outcome = self.requester.request_secret(request, ctx.cancel.clone()).await;
        let (submitted, saved) = match &outcome {
            SecretOutcome::Submitted { saved, .. } => (true, *saved),
            SecretOutcome::Cancelled => (false, false),
        };
        if let Some(events) = &ctx.events {
            let _ = events.send(Event::SecretResolved { request_id, submitted, saved }).await;
        }

        match outcome {
            SecretOutcome::Submitted { entry_name, saved: true, .. } => {
                let name = if entry_name.is_empty() { parsed.name } else { entry_name };
                ToolOutput::ok(format!(
                    "Secret for `{name}` was saved securely in the vault (never shown to the model). You can now use `vault__exec` with entry `{name}`."
                ))
            }
            SecretOutcome::Submitted { entry_name, saved: false, username, ephemeral_secret } => {
                let name = if entry_name.is_empty() { parsed.name.clone() } else { entry_name };
                let Some(secret) = ephemeral_secret.filter(|s| !s.is_empty()) else {
                    return ToolOutput::error("No secret was provided.");
                };
                let entry = VaultEntry {
                    kind: parsed.kind,
                    origin: parsed.origin,
                    username: username.or(parsed.username),
                    env_var: parsed.env_var,
                    description: parsed.prompt,
                };
                if let Err(e) = self.vault.set_ephemeral(&ctx.session, &name, entry, secret) {
                    return ToolOutput::error(format!("could not stage session secret: {e:#}"));
                }
                ToolOutput::ok(format!(
                    "Secret for `{name}` was provided for this session only (not saved to disk; never shown to the model). You can now use `vault__exec` with entry `{name}`."
                ))
            }
            SecretOutcome::Cancelled => ToolOutput::error(
                "The user cancelled the secure secret prompt. Do not retry automatically; ask how they want to proceed.",
            ),
        }
    }
}

struct VaultExecTool {
    vault: Arc<Vault>,
    config: VaultConfig,
}

struct ValidatedExec {
    entry: String,
    env_var: String,
    origin: Option<String>,
    command: String,
}

impl VaultExecTool {
    fn validate_request(&self, args: &Value) -> std::result::Result<ValidatedExec, (String, String)> {
        let entry = args.get("entry").and_then(Value::as_str).map(str::trim).unwrap_or("");
        let command = args.get("command").and_then(Value::as_str).map(str::trim).unwrap_or("");
        let summary = if entry.is_empty() {
            "vault exec".to_string()
        } else if command.is_empty() {
            format!("vault exec [{entry}]")
        } else {
            format!("vault exec [{entry}] {}", single_line(command))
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
        let meta = match self.vault.get_meta_any(entry) {
            Ok(Some(meta)) => meta,
            Ok(None) => {
                return Err((
                    summary,
                    format!(
                        "no vault entry named `{entry}`. Call `vault__request` to ask the user for it securely, or list entries with `vault__list`."
                    ),
                ));
            }
            Err(e) => return Err((summary, format!("cannot read vault metadata: {e:#}"))),
        };
        if meta.kind == VaultKind::Login {
            let origin = meta.origin.as_deref().unwrap_or("a web origin");
            return Err((
                summary,
                format!(
                    "vault entry `{entry}` is a `login` entry bound to `{origin}` and cannot be injected into shell commands via `vault__exec`"
                ),
            ));
        }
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
        Ok(ValidatedExec {
            entry: entry.to_string(),
            env_var,
            origin: meta.origin,
            command: command.to_string(),
        })
    }
}

#[async_trait]
impl Tool for VaultExecTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "vault__exec".into(),
            description: "Run a shell command with one vault secret (or live 6-digit code for `totp` entries) injected into its configured environment variable. Always asks the user for approval and redacts the secret value from command output.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "entry": {
                        "type": "string",
                        "description": "Vault entry name from vault__list or vault__request"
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
            Ok(ValidatedExec { entry, env_var, origin, command }) => {
                // Show the full command (never truncated) so a padded exfiltration tail cannot hide.
                let shown = single_line(&command);
                let origin_tag = origin.map(|o| format!(", origin {o}")).unwrap_or_default();
                RiskDecision::ask_always(
                    format!("vault exec [{entry} -> ${env_var}{origin_tag}] {shown}"),
                    "it runs a command with a secret injected from your vault (always asks; secret is redacted from output as a safety net)",
                )
            }
            Err((summary, why)) => RiskDecision::deny(summary, why),
        }
    }

    fn returns_untrusted(&self) -> Option<bool> {
        Some(true)
    }

    async fn call(&self, args: Value, ctx: &ToolCtx) -> ToolOutput {
        let ValidatedExec { entry, command, .. } = match self.validate_request(&args) {
            Ok(valid) => valid,
            Err((_, why)) => return ToolOutput::error(why),
        };
        let (env_var, injected, redact_values) = match self.vault.exec_env_in_session(&ctx.session, &entry).await {
            Ok(triple) => triple,
            Err(e) => return ToolOutput::error(format!("{e:#}")),
        };

        let mut cmd = tokio::process::Command::new("bash");
        cmd.args(["-lc", &command]).current_dir(&ctx.cwd).env(&env_var, &injected);

        let timeout = Duration::from_secs(self.config.timeout_secs.clamp(5, 300));
        let output_cap = self.config.output_bytes.max(512);
        // Capture extra bytes before redaction so a secret is scrubbed before final capping.
        let capture_cap = output_cap.saturating_mul(4).clamp(16_384, 262_144);

        let finished = omakai_omarchy::run::run(cmd, timeout, capture_cap, &ctx.cancel).await;
        let (text, is_error) = finished.into_text();
        let mut scrubbed = text;
        for secret in &redact_values {
            scrubbed = redact_secret(&scrubbed, &entry, secret);
        }
        let capped = omakai_omarchy::run::cap_output(&scrubbed, output_cap);
        ToolOutput { content: capped, is_error, untrusted: true }
    }
}

fn single_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn compact_one_line(text: &str, max_chars: usize) -> String {
    let single = single_line(text);
    let mut chars = single.chars();
    let head: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() { format!("{head}...") } else { head }
}
