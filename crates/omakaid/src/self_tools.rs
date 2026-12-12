//! Deferred tools for inspecting and managing Omakai itself without shelling out to `omakai`.
//!
//! Exposed through `find_tools` / `call_tool` (leaving the fixed 6-tool prompt untouched):
//! - Read-only introspection (`Risk::ReadOnly`): `omakai__status`, `omakai__sessions`,
//!   `model__list`, `mcp__list`, `mcp__catalog`, `channel__list`, `site__list`,
//!   `skill__list`, `skill__show`, `skill__reload`, `trigger__list`, `trigger__show`, `trigger__log`.
//! - Validated mutations (`Risk::Ask` / `ask_always`): `model__keep`, `mcp__enable`,
//!   `mcp__disable`, `mcp__remove`, `channel__send_image`, `channel__send_file`, `site__remove`,
//!   `skill__write`, `skill__enable`, `skill__disable`, `skill__remove`, `trigger__add`,
//!   `trigger__enable`, `trigger__disable`, `trigger__remove`, `trigger__run`.
//!
//! Intentionally NOT exposed as model tools: `yolo`, `approve`, `daemon`, `model use/stop`,
//! `channel add/remove/approvals`, `mcp add/login/secret`, and `vault add/remove/totp`.

use crate::hub::Hub;
use crate::keeper::Keeper;
use async_trait::async_trait;
use omakai_agent::Store;
use omakai_core::{
    CancellationToken, Config, ModelManager, RiskDecision, SkillSource, Tool, ToolCtx, ToolOutput,
    ToolProvider, ToolSpec, paths,
};
use omakai_mcp::McpHost;
use omakai_proto::KeepMode;
use serde::Deserialize;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

const OUTPUT_CAP_BYTES: usize = 16_000;
const TRIGGER_CMD_TIMEOUT: Duration = Duration::from_secs(60);

/// Shared daemon handles used by the `omakai__*` / `model__*` / `mcp__*` / `skill__*` /
/// `trigger__*` / `channel__*` / `site__*` deferred tools.
#[derive(Clone)]
pub struct SelfTools {
    inner: Arc<SelfDeps>,
}

struct SelfDeps {
    config: Config,
    hub: Arc<Hub>,
    models: Arc<dyn ModelManager>,
    mcp: Arc<McpHost>,
    skills: Arc<omakai_skills::Skills>,
    store: Arc<Store>,
    keeper: Arc<Keeper>,
    channels: OnceLock<Arc<omakai_channels::Manager>>,
    triggers_dir: PathBuf,
    triggers_state_dir: PathBuf,
    omakai_bin: Option<PathBuf>,
}

impl SelfTools {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        config: Config,
        hub: Arc<Hub>,
        models: Arc<dyn ModelManager>,
        mcp: Arc<McpHost>,
        skills: Arc<omakai_skills::Skills>,
        store: Arc<Store>,
        keeper: Arc<Keeper>,
    ) -> Self {
        Self {
            inner: Arc::new(SelfDeps {
                config,
                hub,
                models,
                mcp,
                skills,
                store,
                keeper,
                channels: OnceLock::new(),
                triggers_dir: paths::config_dir().join("triggers"),
                triggers_state_dir: paths::state_dir().join("triggers"),
                omakai_bin: None,
            }),
        }
    }

    /// Test constructor overriding trigger directories and the `omakai` binary path.
    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn for_test(
        config: Config,
        hub: Arc<Hub>,
        models: Arc<dyn ModelManager>,
        mcp: Arc<McpHost>,
        skills: Arc<omakai_skills::Skills>,
        store: Arc<Store>,
        keeper: Arc<Keeper>,
        triggers_dir: PathBuf,
        triggers_state_dir: PathBuf,
        omakai_bin: Option<PathBuf>,
    ) -> Self {
        Self {
            inner: Arc::new(SelfDeps {
                config,
                hub,
                models,
                mcp,
                skills,
                store,
                keeper,
                channels: OnceLock::new(),
                triggers_dir,
                triggers_state_dir,
                omakai_bin,
            }),
        }
    }

    pub fn set_channels(&self, channels: Arc<omakai_channels::Manager>) {
        let _ = self.inner.channels.set(channels);
    }
}

#[async_trait]
impl ToolProvider for SelfTools {
    async fn tools(&self) -> Vec<Arc<dyn Tool>> {
        let d = self.inner.clone();
        vec![
            Arc::new(StatusTool(d.clone())),
            Arc::new(SessionsTool(d.clone())),
            Arc::new(ModelListTool(d.clone())),
            Arc::new(ModelKeepTool(d.clone())),
            Arc::new(McpListTool(d.clone())),
            Arc::new(McpCatalogTool),
            Arc::new(McpSetEnabledTool { deps: d.clone(), enable: true }),
            Arc::new(McpSetEnabledTool { deps: d.clone(), enable: false }),
            Arc::new(McpRemoveTool(d.clone())),
            Arc::new(ChannelListTool(d.clone())),
            Arc::new(ChannelSendImageTool(d.clone())),
            Arc::new(ChannelSendFileTool(d.clone())),
            Arc::new(SiteListTool(d.clone())),
            Arc::new(SiteRemoveTool(d.clone())),
            Arc::new(SkillListTool(d.clone())),
            Arc::new(SkillShowTool(d.clone())),
            Arc::new(SkillWriteTool(d.clone())),
            Arc::new(SkillSetEnabledTool { deps: d.clone(), enable: true }),
            Arc::new(SkillSetEnabledTool { deps: d.clone(), enable: false }),
            Arc::new(SkillRemoveTool(d.clone())),
            Arc::new(SkillReloadTool(d.clone())),
            Arc::new(TriggerListTool(d.clone())),
            Arc::new(TriggerShowTool(d.clone())),
            Arc::new(TriggerLogTool(d.clone())),
            Arc::new(TriggerAddTool(d.clone())),
            Arc::new(TriggerToggleTool { deps: d.clone(), enable: true }),
            Arc::new(TriggerToggleTool { deps: d.clone(), enable: false }),
            Arc::new(TriggerRemoveTool(d.clone())),
            Arc::new(TriggerRunTool(d)),
        ]
    }
}

fn cap_text(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_string();
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}\n\n[Truncated at {} bytes of {}]", &text[..end], end, text.len())
}

fn valid_trigger_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 48
        && name
            .split('-')
            .all(|w| !w.is_empty() && w.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit()))
}

fn valid_server_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

fn resolve_omakai_bin(override_bin: Option<&Path>) -> PathBuf {
    if let Some(p) = override_bin {
        return p.to_path_buf();
    }
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        let sibling = dir.join("omakai");
        if sibling.is_file() {
            return sibling;
        }
    }
    PathBuf::from("omakai")
}

async fn run_omakai_cli(
    override_bin: Option<&Path>,
    args: &[String],
    cancel: &CancellationToken,
) -> std::result::Result<String, String> {
    let bin = resolve_omakai_bin(override_bin);
    let mut cmd = tokio::process::Command::new(&bin);
    cmd.args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    let child = cmd
        .spawn()
        .map_err(|e| format!("could not run `{}`: {e}", bin.display()))?;
    let output = tokio::select! {
        res = tokio::time::timeout(TRIGGER_CMD_TIMEOUT, child.wait_with_output()) => match res {
            Ok(Ok(out)) => out,
            Ok(Err(e)) => return Err(format!("`omakai` failed: {e}")),
            Err(_) => return Err(format!("`omakai {}` timed out after {}s", args.join(" "), TRIGGER_CMD_TIMEOUT.as_secs())),
        },
        _ = cancel.cancelled() => return Err("cancelled".into()),
    };
    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
    if output.status.success() {
        let text = if stdout.is_empty() { stderr } else { stdout };
        Ok(if text.is_empty() { "Done.".into() } else { cap_text(&text, OUTPUT_CAP_BYTES) })
    } else {
        let detail = if !stderr.is_empty() {
            stderr
        } else if !stdout.is_empty() {
            stdout
        } else {
            format!("exited with {}", output.status)
        };
        Err(cap_text(&detail, OUTPUT_CAP_BYTES))
    }
}

// ---------------------------------------------------------------------------------------
// omakai__status & omakai__sessions
// ---------------------------------------------------------------------------------------

struct StatusTool(Arc<SelfDeps>);

#[async_trait]
impl Tool for StatusTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "omakai__status".into(),
            description: "Read Omakai daemon status: state, active model, context window, keep mode, yolo flag, and pending approvals. Read-only.".into(),
            parameters: json!({ "type": "object", "properties": {}, "additionalProperties": false }),
        }
    }

    fn risk(&self, _args: &Value) -> RiskDecision {
        RiskDecision::read_only("omakai status")
    }

    fn returns_untrusted(&self) -> Option<bool> {
        Some(false)
    }

    async fn call(&self, _args: Value, _ctx: &ToolCtx) -> ToolOutput {
        let st = self.0.hub.status(self.0.models.as_ref()).await;
        let model = match st.model {
            Some(m) => format!("{} ({}k context, {})", m.recipe, m.context_tokens / 1000, m.location),
            None => "none running".into(),
        };
        let keep = match st.keep {
            KeepMode::AlwaysOn => "always",
            KeepMode::Smart => "smart",
        };
        let mut lines = vec![
            format!("omakaid {} · {:?}", st.version, st.state),
            format!("model: {model}"),
            format!("keep: {keep}"),
            format!("yolo: {}", if st.yolo { "on" } else { "off" }),
            format!("pending approvals: {}", st.pending_approvals.len()),
        ];
        if let Some(asleep) = st.asleep {
            lines.push(format!("asleep: {asleep}"));
        }
        ToolOutput::ok(lines.join("\n"))
    }
}

struct SessionsTool(Arc<SelfDeps>);

#[async_trait]
impl Tool for SessionsTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "omakai__sessions".into(),
            description: "List recent Omakai conversations (id, origin, message count, title). Read-only.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "limit": { "type": "integer", "description": "Maximum sessions to return (default 20, max 100)" },
                    "all": { "type": "boolean", "description": "Include channel and trigger sessions too (default false)" }
                },
                "additionalProperties": false
            }),
        }
    }

    fn risk(&self, _args: &Value) -> RiskDecision {
        RiskDecision::read_only("omakai sessions")
    }

    fn returns_untrusted(&self) -> Option<bool> {
        Some(false)
    }

    async fn call(&self, args: Value, _ctx: &ToolCtx) -> ToolOutput {
        let limit = args.get("limit").and_then(Value::as_u64).unwrap_or(20).clamp(1, 100) as u32;
        let all = args.get("all").and_then(Value::as_bool).unwrap_or(false);
        let list = match self.0.store.list(limit, all) {
            Ok(list) => list,
            Err(e) => return ToolOutput::error(format!("cannot list sessions: {e:#}")),
        };
        if list.is_empty() {
            return ToolOutput::ok("No sessions found.");
        }
        let lines: Vec<String> = list
            .into_iter()
            .map(|s| {
                let origin = if s.origin.is_empty() { "desktop" } else { s.origin.as_str() };
                let title = if s.title.is_empty() { "(untitled)" } else { s.title.as_str() };
                format!("{}  [{}] ({} turns)  {}", s.id, origin, s.turns, title)
            })
            .collect();
        ToolOutput::ok(cap_text(&lines.join("\n"), OUTPUT_CAP_BYTES)).with_untrusted(true)
    }
}

// ---------------------------------------------------------------------------------------
// model__list & model__keep
// ---------------------------------------------------------------------------------------

struct ModelListTool(Arc<SelfDeps>);

#[async_trait]
impl Tool for ModelListTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "model__list".into(),
            description: "List available Omakai models (recipes and configured endpoints), showing which is active, context size, location, and whether each fits this machine. Read-only. Note: switching (`omakai model use <name>`) or stopping (`omakai model stop`) must be run by the user.".into(),
            parameters: json!({ "type": "object", "properties": {}, "additionalProperties": false }),
        }
    }

    fn risk(&self, _args: &Value) -> RiskDecision {
        RiskDecision::read_only("model list")
    }

    fn returns_untrusted(&self) -> Option<bool> {
        Some(false)
    }

    async fn call(&self, _args: Value, _ctx: &ToolCtx) -> ToolOutput {
        let rows = match self.0.models.list().await {
            Ok(rows) => rows,
            Err(e) => return ToolOutput::error(format!("cannot list models: {e:#}")),
        };
        if rows.is_empty() {
            return ToolOutput::ok("No models found. Add a recipe with `omakai model add <source>` or an endpoint with `omakai model endpoint add`.");
        }
        let lines: Vec<String> = rows
            .into_iter()
            .map(|r| {
                let mark = if r.active { "*" } else { " " };
                let fit = match &r.unfit_reason {
                    None => "fits".to_string(),
                    Some(why) => format!("does not fit: {why}"),
                };
                let ctx = match r.context_tokens {
                    Some(n) => format!("{}k ctx", n / 1000),
                    None => "ctx unknown".into(),
                };
                let dl = if r.downloaded { "ready" } else { "download" };
                format!("{mark} {} [{}] ({ctx}, {dl}, {fit})", r.name, r.provider)
            })
            .collect();
        ToolOutput::ok(cap_text(&lines.join("\n"), OUTPUT_CAP_BYTES))
    }
}

struct ModelKeepTool(Arc<SelfDeps>);

#[async_trait]
impl Tool for ModelKeepTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "model__keep".into(),
            description: "Show or change whether Omakai keeps the local model loaded (`always`) or lets it sleep when idle (`smart`). Omit `mode` to inspect.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "mode": {
                        "type": "string",
                        "enum": ["always", "smart"],
                        "description": "Optional target keep mode: `always` or `smart`"
                    }
                },
                "additionalProperties": false
            }),
        }
    }

    fn risk(&self, args: &Value) -> RiskDecision {
        match args.get("mode").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) {
            None => RiskDecision::read_only("model keep"),
            Some("always" | "smart") => {
                let mode = args.get("mode").and_then(Value::as_str).unwrap_or("");
                RiskDecision::ask(
                    format!("model keep {mode}"),
                    "it changes whether the local model stays loaded or sleeps while unused",
                )
            }
            Some(other) => RiskDecision::deny(
                format!("model keep {other}"),
                format!("`{other}` is not a keep mode. Use `always` or `smart`."),
            ),
        }
    }

    fn returns_untrusted(&self) -> Option<bool> {
        Some(false)
    }

    async fn call(&self, args: Value, _ctx: &ToolCtx) -> ToolOutput {
        let Some(raw) = args.get("mode").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) else {
            let mode = match self.0.keeper.mode() {
                KeepMode::AlwaysOn => "always (local model stays loaded)",
                KeepMode::Smart => "smart (local model sleeps while unused)",
            };
            return ToolOutput::ok(format!("Model keep mode: {mode}"));
        };
        let mode = match raw {
            "always" => KeepMode::AlwaysOn,
            "smart" => KeepMode::Smart,
            _ => return ToolOutput::error(format!("`{raw}` is not a keep mode. Use `always` or `smart`.")),
        };
        match self.0.keeper.set_mode(mode).await {
            Ok(()) => ToolOutput::ok(format!("Model keep mode set to `{raw}`.")),
            Err(e) => ToolOutput::error(format!("cannot change keep mode: {e:#}")),
        }
    }
}

// ---------------------------------------------------------------------------------------
// mcp__list, mcp__catalog, mcp__enable, mcp__disable, mcp__remove
// ---------------------------------------------------------------------------------------

struct McpListTool(Arc<SelfDeps>);

#[async_trait]
impl Tool for McpListTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "mcp__list".into(),
            description: "List configured MCP servers, their transport, enabled state, connection status, and tool counts. Read-only.".into(),
            parameters: json!({ "type": "object", "properties": {}, "additionalProperties": false }),
        }
    }

    fn risk(&self, _args: &Value) -> RiskDecision {
        RiskDecision::read_only("mcp list")
    }

    fn returns_untrusted(&self) -> Option<bool> {
        Some(false)
    }

    async fn call(&self, _args: Value, _ctx: &ToolCtx) -> ToolOutput {
        let servers = self.0.mcp.list().await;
        if servers.is_empty() {
            return ToolOutput::ok("No MCP servers configured. See ready-made connectors with `mcp__catalog`, or ask the user to run `omakai mcp add`.");
        }
        let lines: Vec<String> = servers
            .into_iter()
            .map(|s| {
                let state = if !s.enabled { "disabled" } else { s.state.as_str() };
                let detail = s.detail.map(|e| format!(" — {e}")).unwrap_or_default();
                format!("{} [{}] {state} ({} tools){detail}", s.name, s.transport, s.tools)
            })
            .collect();
        ToolOutput::ok(cap_text(&lines.join("\n"), OUTPUT_CAP_BYTES))
    }
}

struct McpCatalogTool;

#[async_trait]
impl Tool for McpCatalogTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "mcp__catalog".into(),
            description: "List ready-made MCP connector presets that the user can install with `omakai mcp add --preset <id>`. Read-only.".into(),
            parameters: json!({ "type": "object", "properties": {}, "additionalProperties": false }),
        }
    }

    fn risk(&self, _args: &Value) -> RiskDecision {
        RiskDecision::read_only("mcp catalog")
    }

    fn returns_untrusted(&self) -> Option<bool> {
        Some(false)
    }

    async fn call(&self, _args: Value, _ctx: &ToolCtx) -> ToolOutput {
        let lines: Vec<String> = omakai_mcp::catalog()
            .iter()
            .map(|p| {
                format!(
                    "{} [{}] (auth: {}) — {}  |  {}",
                    p.id,
                    p.transport(),
                    p.auth_label(),
                    p.description,
                    p.setup_hint()
                )
            })
            .collect();
        ToolOutput::ok(cap_text(&lines.join("\n"), OUTPUT_CAP_BYTES))
    }
}

struct McpSetEnabledTool {
    deps: Arc<SelfDeps>,
    enable: bool,
}

#[async_trait]
impl Tool for McpSetEnabledTool {
    fn spec(&self) -> ToolSpec {
        let (name, verb) = if self.enable { ("mcp__enable", "Enable") } else { ("mcp__disable", "Disable") };
        ToolSpec {
            name: name.into(),
            description: format!("{verb} a configured MCP server by name."),
            parameters: json!({
                "type": "object",
                "properties": {
                    "name": { "type": "string", "description": "MCP server name from `mcp__list`" }
                },
                "required": ["name"],
                "additionalProperties": false
            }),
        }
    }

    fn risk(&self, args: &Value) -> RiskDecision {
        let verb = if self.enable { "enable" } else { "disable" };
        let name = args.get("name").and_then(Value::as_str).map(str::trim).unwrap_or("");
        if !valid_server_name(name) {
            return RiskDecision::deny(format!("mcp {verb}"), "missing or invalid MCP server `name`");
        }
        RiskDecision::ask(
            format!("mcp {verb} {name}"),
            if self.enable {
                "it connects the MCP server and exposes its tools"
            } else {
                "it disconnects the MCP server"
            },
        )
    }

    fn returns_untrusted(&self) -> Option<bool> {
        Some(false)
    }

    async fn call(&self, args: Value, _ctx: &ToolCtx) -> ToolOutput {
        let name = args.get("name").and_then(Value::as_str).map(str::trim).unwrap_or("");
        if !valid_server_name(name) {
            return ToolOutput::error("missing or invalid MCP server `name`");
        }
        match self.deps.mcp.set_enabled(name, self.enable).await {
            Ok(()) => {
                let verb = if self.enable { "Enabled" } else { "Disabled" };
                ToolOutput::ok(format!("{verb} MCP server `{name}`."))
            }
            Err(e) => ToolOutput::error(format!("{e:#}")),
        }
    }
}

struct McpRemoveTool(Arc<SelfDeps>);

#[async_trait]
impl Tool for McpRemoveTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "mcp__remove".into(),
            description: "Remove a configured MCP server from Omakai.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "name": { "type": "string", "description": "MCP server name from `mcp__list`" }
                },
                "required": ["name"],
                "additionalProperties": false
            }),
        }
    }

    fn risk(&self, args: &Value) -> RiskDecision {
        let name = args.get("name").and_then(Value::as_str).map(str::trim).unwrap_or("");
        if !valid_server_name(name) {
            return RiskDecision::deny("mcp remove", "missing or invalid MCP server `name`");
        }
        RiskDecision::ask_always(
            format!("mcp remove {name}"),
            "it removes the MCP server configuration from Omakai",
        )
    }

    fn returns_untrusted(&self) -> Option<bool> {
        Some(false)
    }

    async fn call(&self, args: Value, _ctx: &ToolCtx) -> ToolOutput {
        let name = args.get("name").and_then(Value::as_str).map(str::trim).unwrap_or("");
        if !valid_server_name(name) {
            return ToolOutput::error("missing or invalid MCP server `name`");
        }
        match self.0.mcp.remove(name).await {
            Ok(()) => ToolOutput::ok(format!("Removed MCP server `{name}`.")),
            Err(e) => ToolOutput::error(format!("{e:#}")),
        }
    }
}

// ---------------------------------------------------------------------------------------
// channel__list, site__list, site__remove
// ---------------------------------------------------------------------------------------

struct ChannelListTool(Arc<SelfDeps>);

#[async_trait]
impl Tool for ChannelListTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "channel__list".into(),
            description: "List configured external chat channels (Telegram, WhatsApp), their approval policy, and connection status. Read-only.".into(),
            parameters: json!({ "type": "object", "properties": {}, "additionalProperties": false }),
        }
    }

    fn risk(&self, _args: &Value) -> RiskDecision {
        RiskDecision::read_only("channel list")
    }

    fn returns_untrusted(&self) -> Option<bool> {
        Some(false)
    }

    async fn call(&self, _args: Value, _ctx: &ToolCtx) -> ToolOutput {
        let list = self.0.channels.get().map(|m| m.list()).unwrap_or_default();
        if list.is_empty() {
            return ToolOutput::ok("No channels configured. Add one in a terminal with: omakai channel add <whatsapp|telegram>");
        }
        let lines: Vec<String> = list
            .into_iter()
            .map(|c| {
                let state = if !c.enabled { "disabled" } else { c.state.as_str() };
                format!("{} [{}] ({}) — {state} ({} msgs)", c.name, c.kind, c.approvals, c.messages)
            })
            .collect();
        ToolOutput::ok(lines.join("\n"))
    }
}

const MAX_BATCH_IMAGES: usize = 10;

fn expand_user_path(raw: &str) -> PathBuf {
    let trimmed = raw.trim();
    if trimmed == "~" {
        if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
            return home;
        }
    } else if let Some(rest) = trimmed.strip_prefix("~/")
        && let Some(home) = std::env::var_os("HOME").map(PathBuf::from)
    {
        return home.join(rest);
    }
    PathBuf::from(trimmed)
}

fn lexically_clean(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn private_secret_roots() -> Vec<PathBuf> {
    let mut roots = vec![
        PathBuf::from("/etc/shadow"),
        PathBuf::from("/etc/gshadow"),
        PathBuf::from("/etc/sudoers"),
        PathBuf::from("/etc/sudoers.d"),
        PathBuf::from("/proc"),
        PathBuf::from("/sys"),
        paths::config_dir().join("channels"),
        paths::config_dir().join("vault"),
        paths::state_dir().join("channels"),
    ];
    if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
        roots.push(home.join(".ssh"));
        roots.push(home.join(".gnupg"));
        roots.push(home.join(".aws"));
        roots.push(home.join(".kube"));
        roots.push(home.join(".config/omakai/channels"));
        roots.push(home.join(".config/omakai/vault"));
        roots.push(home.join(".local/state/omakai/channels"));
    }
    roots
}

fn is_private_secret_path(path: &Path) -> bool {
    let roots = private_secret_roots();
    let cleaned = lexically_clean(path);
    let canonical = std::fs::canonicalize(path).ok();
    for root in &roots {
        let root_clean = lexically_clean(root);
        if cleaned.starts_with(&root_clean) {
            return true;
        }
        if let Some(ref c) = canonical {
            let root_canon = std::fs::canonicalize(root).unwrap_or_else(|_| root_clean.clone());
            if c.starts_with(&root_canon) {
                return true;
            }
        }
    }
    false
}

fn is_supported_image_ext(path: &Path) -> bool {
    matches!(
        path.extension().and_then(|e| e.to_str()).map(|s| s.to_ascii_lowercase()).as_deref(),
        Some("png" | "jpg" | "jpeg" | "webp")
    )
}

fn has_supported_image_magic(head: &[u8]) -> bool {
    // PNG: 89 50 4E 47 0D 0A 1A 0A
    if head.len() >= 8 && head[..8] == [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A] {
        return true;
    }
    // JPEG: FF D8 FF
    if head.len() >= 3 && head[..3] == [0xFF, 0xD8, 0xFF] {
        return true;
    }
    // WebP: RIFF....WEBP
    if head.len() >= 12 && &head[..4] == b"RIFF" && &head[8..12] == b"WEBP" {
        return true;
    }
    false
}

fn validate_image_file(path: &Path) -> std::result::Result<(), String> {
    if is_private_secret_path(path) {
        return Err(format!("refusing to send private credential path `{}`", path.display()));
    }
    if !is_supported_image_ext(path) {
        return Err(format!(
            "`{}` is not a supported image (expected .png, .jpg, .jpeg, or .webp)",
            path.display()
        ));
    }
    let meta = std::fs::metadata(path)
        .map_err(|e| format!("cannot read `{}`: {e}", path.display()))?;
    if !meta.is_file() {
        return Err(format!("`{}` is not a regular file", path.display()));
    }
    use std::io::Read;
    let mut f = std::fs::File::open(path)
        .map_err(|e| format!("cannot open `{}`: {e}", path.display()))?;
    let mut head = [0u8; 16];
    let n = f
        .read(&mut head)
        .map_err(|e| format!("cannot read `{}`: {e}", path.display()))?;
    if !has_supported_image_magic(&head[..n]) {
        return Err(format!(
            "`{}` does not have a valid PNG, JPEG, or WebP header",
            path.display()
        ));
    }
    Ok(())
}

fn collect_image_paths(args: &Value) -> std::result::Result<Vec<PathBuf>, String> {
    let mut out = Vec::new();
    if let Some(p) = args.get("path").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) {
        out.push(expand_user_path(p));
    }
    if let Some(arr) = args.get("paths").and_then(Value::as_array) {
        for v in arr {
            let Some(s) = v.as_str().map(str::trim).filter(|s| !s.is_empty()) else {
                return Err("each entry in `paths` must be a non-empty file path string".into());
            };
            out.push(expand_user_path(s));
        }
    }
    if out.is_empty() {
        return Err("provide `path` or `paths` with at least one local image file".into());
    }
    if out.len() > MAX_BATCH_IMAGES {
        return Err(format!(
            "at most {MAX_BATCH_IMAGES} images can be sent in one call (got {})",
            out.len()
        ));
    }
    Ok(out)
}

fn resolve_target_channel(
    deps: &SelfDeps,
    explicit: Option<&str>,
    session_id: &str,
) -> std::result::Result<String, String> {
    if let Some(name) = explicit.map(str::trim).filter(|s| !s.is_empty()) {
        if !valid_server_name(name) {
            return Err(format!("invalid channel name `{name}`"));
        }
        return Ok(name.to_string());
    }
    if let Ok(Some(rec)) = deps.store.session(session_id)
        && let Some(ch) = rec.origin.strip_prefix("channel:")
        && !ch.is_empty()
    {
        return Ok(ch.to_string());
    }
    let available: Vec<String> = deps
        .channels
        .get()
        .map(|m| m.list().into_iter().filter(|c| c.enabled).map(|c| c.name).collect())
        .unwrap_or_default();
    if available.is_empty() {
        Err("This conversation is not on a chat channel and no channels are configured. Add one with `omakai channel add <whatsapp|telegram>`.".into())
    } else {
        Err(format!(
            "This conversation is not on a chat channel. Pass `channel` explicitly (available: {}).",
            available.join(", ")
        ))
    }
}

struct ChannelSendImageTool(Arc<SelfDeps>);

#[async_trait]
impl Tool for ChannelSendImageTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "channel__send_image".into(),
            description: "Send one or more local images (.png, .jpg, .jpeg, .webp; up to 10) directly into a chat channel (Telegram or WhatsApp). Omit `channel` to send to the current chat.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Path to a single local image file" },
                    "paths": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Up to 10 local image file paths to send in order"
                    },
                    "caption": { "type": "string", "description": "Optional caption (applied to the image, or to the first image when sending multiple)" },
                    "channel": { "type": "string", "description": "Target channel name from `channel__list`; omit to send to the active chat" }
                },
                "additionalProperties": false
            }),
        }
    }

    fn risk(&self, args: &Value) -> RiskDecision {
        if let Some(ch) = args.get("channel").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty())
            && !valid_server_name(ch)
        {
            return RiskDecision::deny("channel send image", format!("invalid channel name `{ch}`"));
        }
        let paths = match collect_image_paths(args) {
            Ok(p) => p,
            Err(e) => return RiskDecision::deny("channel send image", e),
        };
        for p in &paths {
            if is_private_secret_path(p) {
                return RiskDecision::deny(
                    "channel send image",
                    format!("refusing to send private credential path `{}`", p.display()),
                );
            }
            if !is_supported_image_ext(p) {
                return RiskDecision::deny(
                    "channel send image",
                    format!(
                        "`{}` is not a supported image (.png, .jpg, .jpeg, .webp)",
                        p.display()
                    ),
                );
            }
        }
        let target = args
            .get("channel")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("current chat");
        let summary = if paths.len() == 1 {
            format!("send image `{}` to {target}", paths[0].display())
        } else {
            format!("send {} images to {target}", paths.len())
        };
        RiskDecision::ask(summary, "it uploads local image(s) to the external chat channel")
    }

    fn returns_untrusted(&self) -> Option<bool> {
        Some(false)
    }

    async fn call(&self, args: Value, ctx: &ToolCtx) -> ToolOutput {
        let paths = match collect_image_paths(&args) {
            Ok(p) => p,
            Err(e) => return ToolOutput::error(e),
        };
        let channel = match resolve_target_channel(
            &self.0,
            args.get("channel").and_then(Value::as_str),
            &ctx.session,
        ) {
            Ok(c) => c,
            Err(e) => return ToolOutput::error(e),
        };
        for p in &paths {
            if let Err(e) = validate_image_file(p) {
                return ToolOutput::error(e);
            }
        }
        let caption = args
            .get("caption")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        let mut sent = Vec::with_capacity(paths.len());
        for (i, p) in paths.iter().enumerate() {
            if ctx.cancel.is_cancelled() {
                return ToolOutput::error("cancelled");
            }
            let cap = if paths.len() == 1 || (i == 0 && !caption.is_empty()) {
                caption.to_string()
            } else {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("")
                    .to_string()
            };
            if let Err(e) = omakai_channels::send_image_to(&channel, p, &cap).await {
                return ToolOutput::error(format!(
                    "failed to send `{}` to `{channel}`: {e:#}",
                    p.display()
                ));
            }
            sent.push(p.display().to_string());
        }
        if sent.len() == 1 {
            ToolOutput::ok(format!("Sent image `{}` to channel `{channel}`.", sent[0]))
        } else {
            ToolOutput::ok(format!(
                "Sent {} images to channel `{channel}`:\n{}",
                sent.len(),
                sent.join("\n")
            ))
        }
    }
}

struct ChannelSendFileTool(Arc<SelfDeps>);

#[async_trait]
impl Tool for ChannelSendFileTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "channel__send_file".into(),
            description: "Send a local file or document directly into a chat channel (Telegram or WhatsApp). Omit `channel` to send to the current chat.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Path to the local file to send" },
                    "caption": { "type": "string", "description": "Optional caption shown with the file" },
                    "channel": { "type": "string", "description": "Target channel name from `channel__list`; omit to send to the active chat" }
                },
                "required": ["path"],
                "additionalProperties": false
            }),
        }
    }

    fn risk(&self, args: &Value) -> RiskDecision {
        if let Some(ch) = args.get("channel").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty())
            && !valid_server_name(ch)
        {
            return RiskDecision::deny("channel send file", format!("invalid channel name `{ch}`"));
        }
        let Some(raw) = args.get("path").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) else {
            return RiskDecision::deny("channel send file", "missing `path`");
        };
        let path = expand_user_path(raw);
        if is_private_secret_path(&path) {
            return RiskDecision::deny(
                "channel send file",
                format!("refusing to send private credential path `{}`", path.display()),
            );
        }
        let target = args
            .get("channel")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("current chat");
        RiskDecision::ask_always(
            format!("send file `{}` to {target}", path.display()),
            "it uploads a local file to the external chat channel",
        )
    }

    fn returns_untrusted(&self) -> Option<bool> {
        Some(false)
    }

    async fn call(&self, args: Value, ctx: &ToolCtx) -> ToolOutput {
        let Some(raw) = args.get("path").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) else {
            return ToolOutput::error("missing `path`");
        };
        let path = expand_user_path(raw);
        if is_private_secret_path(&path) {
            return ToolOutput::error(format!(
                "refusing to send private credential path `{}`",
                path.display()
            ));
        }
        let meta = match std::fs::metadata(&path) {
            Ok(m) => m,
            Err(e) => return ToolOutput::error(format!("cannot read `{}`: {e}", path.display())),
        };
        if !meta.is_file() {
            return ToolOutput::error(format!("`{}` is not a regular file", path.display()));
        }
        let channel = match resolve_target_channel(
            &self.0,
            args.get("channel").and_then(Value::as_str),
            &ctx.session,
        ) {
            Ok(c) => c,
            Err(e) => return ToolOutput::error(e),
        };
        let caption = args
            .get("caption")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        match omakai_channels::send_file_to(&channel, &path, caption).await {
            Ok(()) => ToolOutput::ok(format!("Sent file `{}` to channel `{channel}`.", path.display())),
            Err(e) => ToolOutput::error(format!(
                "failed to send `{}` to `{channel}`: {e:#}",
                path.display()
            )),
        }
    }
}

struct SiteListTool(Arc<SelfDeps>);

#[async_trait]
impl Tool for SiteListTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "site__list".into(),
            description: "List web sites remembered with an `always` browser permission. Read-only.".into(),
            parameters: json!({ "type": "object", "properties": {}, "additionalProperties": false }),
        }
    }

    fn risk(&self, _args: &Value) -> RiskDecision {
        RiskDecision::read_only("site list")
    }

    fn returns_untrusted(&self) -> Option<bool> {
        Some(false)
    }

    async fn call(&self, _args: Value, _ctx: &ToolCtx) -> ToolOutput {
        let sites = match self.0.store.list_allowed_sites() {
            Ok(sites) => sites,
            Err(e) => return ToolOutput::error(format!("cannot list sites: {e:#}")),
        };
        if sites.is_empty() {
            return ToolOutput::ok("No web sites are currently remembered with `always` permission.");
        }
        let lines: Vec<String> = sites.into_iter().map(|s| s.site).collect();
        ToolOutput::ok(lines.join("\n"))
    }
}

struct SiteRemoveTool(Arc<SelfDeps>);

#[async_trait]
impl Tool for SiteRemoveTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "site__remove".into(),
            description: "Revoke a remembered `always` browser permission for a web site so Omakai asks again there.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "site": { "type": "string", "description": "Site host from `site__list` (e.g. `example.com`)" }
                },
                "required": ["site"],
                "additionalProperties": false
            }),
        }
    }

    fn risk(&self, args: &Value) -> RiskDecision {
        let site = args.get("site").and_then(Value::as_str).map(str::trim).unwrap_or("");
        if site.is_empty() || site.len() > 255 || site.chars().any(char::is_whitespace) {
            return RiskDecision::deny("site remove", "missing or invalid `site` host");
        }
        RiskDecision::ask(
            format!("site remove {site}"),
            "it revokes the remembered browser permission for this site",
        )
    }

    fn returns_untrusted(&self) -> Option<bool> {
        Some(false)
    }

    async fn call(&self, args: Value, _ctx: &ToolCtx) -> ToolOutput {
        let site = args.get("site").and_then(Value::as_str).map(str::trim).unwrap_or("");
        if site.is_empty() {
            return ToolOutput::error("missing `site`");
        }
        match self.0.store.revoke_site(site) {
            Ok(true) => ToolOutput::ok(format!("Revoked remembered permission for `{site}`.")),
            Ok(false) => ToolOutput::error(format!("`{site}` is not in the allowed sites list. Check `site__list`.")),
            Err(e) => ToolOutput::error(format!("{e:#}")),
        }
    }
}

// ---------------------------------------------------------------------------------------
// skill__list, skill__show, skill__write, skill__enable, skill__disable, skill__remove, skill__reload
// ---------------------------------------------------------------------------------------

struct SkillListTool(Arc<SelfDeps>);

#[async_trait]
impl Tool for SkillListTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "skill__list".into(),
            description: "List installed Omakai skills, their source (user, bundled, omarchy, agents), enabled state, and description. Read-only.".into(),
            parameters: json!({ "type": "object", "properties": {}, "additionalProperties": false }),
        }
    }

    fn risk(&self, _args: &Value) -> RiskDecision {
        RiskDecision::read_only("skill list")
    }

    fn returns_untrusted(&self) -> Option<bool> {
        Some(false)
    }

    async fn call(&self, _args: Value, _ctx: &ToolCtx) -> ToolOutput {
        let hidden = crate::hidden_skills(&self.0.config);
        let list: Vec<_> = self
            .0
            .skills
            .list_all()
            .into_iter()
            .filter(|s| !hidden.iter().any(|h| h.name == s.name))
            .collect();
        if list.is_empty() {
            return ToolOutput::ok("No skills installed.");
        }
        let has_non_bundled = list.iter().any(|s| s.source != "bundled");
        let lines: Vec<String> = list
            .into_iter()
            .map(|s| {
                let state = if s.enabled { "enabled" } else { "disabled" };
                format!("{} [{} · {state}] — {}", s.name, s.source, s.description)
            })
            .collect();
        let out = ToolOutput::ok(cap_text(&lines.join("\n"), OUTPUT_CAP_BYTES));
        if has_non_bundled { out.with_untrusted(true) } else { out }
    }
}

struct SkillShowTool(Arc<SelfDeps>);

#[async_trait]
impl Tool for SkillShowTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "skill__show".into(),
            description: "Show full metadata, file path, companion files, and SKILL.md body of an installed skill (including disabled skills). Read-only.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "name": { "type": "string", "description": "Skill name from `skill__list`" }
                },
                "required": ["name"],
                "additionalProperties": false
            }),
        }
    }

    fn risk(&self, args: &Value) -> RiskDecision {
        let name = args.get("name").and_then(Value::as_str).unwrap_or("");
        RiskDecision::read_only(format!("skill show {name}"))
    }

    fn returns_untrusted(&self) -> Option<bool> {
        Some(false)
    }

    async fn call(&self, args: Value, _ctx: &ToolCtx) -> ToolOutput {
        let name = args.get("name").and_then(Value::as_str).map(str::trim).unwrap_or("");
        if name.is_empty() {
            return ToolOutput::error("missing `name`");
        }
        if crate::hidden_skills(&self.0.config).iter().any(|h| h.name == name) {
            return ToolOutput::error(format!("Skill `{name}` is hidden because its feature is disabled in config.toml."));
        }
        match self.0.skills.show(name) {
            Ok(detail) => {
                let state = if detail.info.enabled { "enabled" } else { "disabled" };
                let mut text = format!(
                    "Skill: {} [{} · {state}]\nPath: {}\nDescription: {}\n",
                    detail.info.name, detail.info.source, detail.info.path, detail.info.description
                );
                if !detail.files.is_empty() {
                    text.push_str(&format!("Companion files: {}\n", detail.files.join(", ")));
                }
                text.push('\n');
                text.push_str(&detail.body);
                let out = ToolOutput::ok(cap_text(&text, OUTPUT_CAP_BYTES));
                if detail.info.source != "bundled" { out.with_untrusted(true) } else { out }
            }
            Err(e) => ToolOutput::error(format!("{e:#}")),
        }
    }
}

struct SkillWriteTool(Arc<SelfDeps>);

#[async_trait]
impl Tool for SkillWriteTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "skill__write".into(),
            description: "Create or update a custom user skill in ~/.config/omakai/skills/<name>/SKILL.md, validate front matter and size limits, and reload skills automatically. Use this instead of `shell` heredocs.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "name": { "type": "string", "description": "Lowercase hyphenated skill slug (e.g. `deploy-blog`)" },
                    "description": { "type": "string", "description": "Single-line description (<= 160 chars) stating when to load this skill" },
                    "body": { "type": "string", "description": "Markdown body without front matter (<= 6000 bytes)" },
                    "force": { "type": "boolean", "description": "Set true to override a bundled/omarchy skill of the same name (updating an existing user skill always works)" }
                },
                "required": ["name", "description", "body"],
                "additionalProperties": false
            }),
        }
    }

    fn risk(&self, args: &Value) -> RiskDecision {
        let name = args.get("name").and_then(Value::as_str).map(str::trim).unwrap_or("");
        if !omakai_skills::valid_name(name) {
            return RiskDecision::deny(
                format!("skill write {name}"),
                format!("`{name}` cannot be a skill name: {}", omakai_skills::NAME_RULE),
            );
        }
        let desc = args.get("description").and_then(Value::as_str).unwrap_or("").trim();
        if desc.is_empty() || desc.chars().count() > omakai_skills::MAX_DESCRIPTION_CHARS {
            return RiskDecision::deny(
                format!("skill write {name}"),
                format!("`description` must be 1..={} characters", omakai_skills::MAX_DESCRIPTION_CHARS),
            );
        }
        let body = args.get("body").and_then(Value::as_str).unwrap_or("").trim();
        if body.is_empty() || body.len() > omakai_skills::MAX_SKILL_BYTES {
            return RiskDecision::deny(
                format!("skill write {name}"),
                format!("`body` must be 1..={} bytes", omakai_skills::MAX_SKILL_BYTES),
            );
        }
        RiskDecision::ask(
            format!("skill write {name} ({} bytes)", body.len()),
            "it writes a custom skill file under ~/.config/omakai/skills/ and reloads skills",
        )
    }

    fn returns_untrusted(&self) -> Option<bool> {
        Some(false)
    }

    async fn call(&self, args: Value, _ctx: &ToolCtx) -> ToolOutput {
        let name = args.get("name").and_then(Value::as_str).unwrap_or("");
        let description = args.get("description").and_then(Value::as_str).unwrap_or("");
        let body = args.get("body").and_then(Value::as_str).unwrap_or("");
        let force = args.get("force").and_then(Value::as_bool).unwrap_or(false);
        match self.0.skills.write_user(name, description, body, force) {
            Ok(detail) => ToolOutput::ok(format!(
                "Saved and reloaded skill `{}` at {}.\nNew chats will see it in their skill list.",
                detail.info.name, detail.info.path
            )),
            Err(e) => ToolOutput::error(format!("{e:#}")),
        }
    }
}

struct SkillSetEnabledTool {
    deps: Arc<SelfDeps>,
    enable: bool,
}

#[async_trait]
impl Tool for SkillSetEnabledTool {
    fn spec(&self) -> ToolSpec {
        let (name, verb) = if self.enable { ("skill__enable", "Enable") } else { ("skill__disable", "Disable") };
        ToolSpec {
            name: name.into(),
            description: format!("{verb} an installed skill by name."),
            parameters: json!({
                "type": "object",
                "properties": {
                    "name": { "type": "string", "description": "Skill name from `skill__list`" }
                },
                "required": ["name"],
                "additionalProperties": false
            }),
        }
    }

    fn risk(&self, args: &Value) -> RiskDecision {
        let verb = if self.enable { "enable" } else { "disable" };
        let name = args.get("name").and_then(Value::as_str).map(str::trim).unwrap_or("");
        if !omakai_skills::valid_name(name) {
            return RiskDecision::deny(format!("skill {verb}"), "missing or invalid skill `name`");
        }
        RiskDecision::ask(
            format!("skill {verb} {name}"),
            if self.enable {
                "it re-enables this skill for future conversations"
            } else {
                "it disables this skill for future conversations"
            },
        )
    }

    fn returns_untrusted(&self) -> Option<bool> {
        Some(false)
    }

    async fn call(&self, args: Value, _ctx: &ToolCtx) -> ToolOutput {
        let name = args.get("name").and_then(Value::as_str).map(str::trim).unwrap_or("");
        match self.deps.skills.set_enabled(name, self.enable) {
            Ok(_) => {
                let verb = if self.enable { "Enabled" } else { "Disabled" };
                ToolOutput::ok(format!("{verb} skill `{name}`."))
            }
            Err(e) => ToolOutput::error(format!("{e:#}")),
        }
    }
}

struct SkillRemoveTool(Arc<SelfDeps>);

#[async_trait]
impl Tool for SkillRemoveTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "skill__remove".into(),
            description: "Remove a user skill from ~/.config/omakai/skills/ and reload skills. Bundled skills cannot be removed (use `skill__disable`).".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "name": { "type": "string", "description": "User skill name to remove" }
                },
                "required": ["name"],
                "additionalProperties": false
            }),
        }
    }

    fn risk(&self, args: &Value) -> RiskDecision {
        let name = args.get("name").and_then(Value::as_str).map(str::trim).unwrap_or("");
        if !omakai_skills::valid_name(name) {
            return RiskDecision::deny("skill remove", "missing or invalid skill `name`");
        }
        RiskDecision::ask_always(
            format!("skill remove {name}"),
            "it deletes this user skill from ~/.config/omakai/skills/",
        )
    }

    fn returns_untrusted(&self) -> Option<bool> {
        Some(false)
    }

    async fn call(&self, args: Value, _ctx: &ToolCtx) -> ToolOutput {
        let name = args.get("name").and_then(Value::as_str).map(str::trim).unwrap_or("");
        match self.0.skills.remove(name) {
            Ok(_) => ToolOutput::ok(format!("Removed user skill `{name}` and reloaded skills.")),
            Err(e) => ToolOutput::error(format!("{e:#}")),
        }
    }
}

struct SkillReloadTool(Arc<SelfDeps>);

#[async_trait]
impl Tool for SkillReloadTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "skill__reload".into(),
            description: "Reload installed skill files from disk into the daemon. Read-only.".into(),
            parameters: json!({ "type": "object", "properties": {}, "additionalProperties": false }),
        }
    }

    fn risk(&self, _args: &Value) -> RiskDecision {
        RiskDecision::read_only("skill reload")
    }

    fn returns_untrusted(&self) -> Option<bool> {
        Some(false)
    }

    async fn call(&self, _args: Value, _ctx: &ToolCtx) -> ToolOutput {
        match self.0.skills.reload() {
            Ok(()) => ToolOutput::ok("Reloaded skills."),
            Err(e) => ToolOutput::error(format!("{e:#}")),
        }
    }
}

// ---------------------------------------------------------------------------------------
// trigger__list, trigger__show, trigger__log, trigger__add, trigger__enable/disable/remove/run
// ---------------------------------------------------------------------------------------

#[derive(Debug, Default, Deserialize)]
struct TriggerFile {
    #[serde(default)]
    description: String,
    #[serde(default)]
    every: Option<String>,
    #[serde(default)]
    at: Option<String>,
    #[serde(default)]
    days: Option<String>,
    #[serde(default)]
    once: bool,
    #[serde(default)]
    watch: Option<String>,
    #[serde(default)]
    when: Option<String>,
    #[serde(default)]
    condition: Option<String>,
    #[serde(default)]
    cooldown: Option<String>,
    #[serde(default)]
    command: Option<String>,
    #[serde(default)]
    prompt: Option<String>,
    #[serde(default)]
    remind: Option<String>,
    #[serde(default)]
    allow: Vec<String>,
    #[serde(default)]
    space: Option<String>,
    #[serde(default)]
    channel: Option<String>,
    #[serde(default = "default_true")]
    enabled: bool,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Default, Deserialize)]
struct TriggerStateFile {
    #[serde(default)]
    runs: u64,
    #[serde(default)]
    ok: bool,
    #[serde(default)]
    summary: String,
}

fn schedule_brief(t: &TriggerFile) -> String {
    if let Some(w) = &t.watch {
        return match &t.every {
            Some(ev) => format!("watch {w} (every {ev})"),
            None => format!("watch {w}"),
        };
    }
    if t.once {
        return match &t.at {
            Some(at) => format!("once at {at}"),
            None => "once".into(),
        };
    }
    if let Some(at) = &t.at {
        return match &t.days {
            Some(days) => format!("at {at} ({days})"),
            None => format!("daily at {at}"),
        };
    }
    t.every.as_deref().map(|e| format!("every {e}")).unwrap_or_else(|| "scheduled".into())
}

fn read_trigger_state(state_dir: &Path, name: &str) -> TriggerStateFile {
    std::fs::read_to_string(state_dir.join(format!("{name}.json")))
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

struct TriggerListTool(Arc<SelfDeps>);

#[async_trait]
impl Tool for TriggerListTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "trigger__list".into(),
            description: "List scheduled triggers with their schedule, status, target channel/space, and last run result. Read-only.".into(),
            parameters: json!({ "type": "object", "properties": {}, "additionalProperties": false }),
        }
    }

    fn risk(&self, _args: &Value) -> RiskDecision {
        RiskDecision::read_only("trigger list")
    }

    fn returns_untrusted(&self) -> Option<bool> {
        Some(false)
    }

    async fn call(&self, _args: Value, _ctx: &ToolCtx) -> ToolOutput {
        let Ok(rd) = std::fs::read_dir(&self.0.triggers_dir) else {
            return ToolOutput::ok("No triggers scheduled yet.");
        };
        let mut names: Vec<String> = rd
            .flatten()
            .filter_map(|e| e.file_name().to_str()?.strip_suffix(".toml").map(str::to_string))
            .filter(|n| valid_trigger_name(n))
            .collect();
        names.sort();
        if names.is_empty() {
            return ToolOutput::ok("No triggers scheduled yet.");
        }
        let mut lines = Vec::new();
        let mut has_untrusted = false;
        for name in names {
            let path = self.0.triggers_dir.join(format!("{name}.toml"));
            let Ok(raw) = std::fs::read_to_string(&path) else { continue };
            let Ok(t) = toml::from_str::<TriggerFile>(&raw) else {
                lines.push(format!("{name} [invalid TOML]"));
                continue;
            };
            let st = read_trigger_state(&self.0.triggers_state_dir, &name);
            let status = if t.enabled { "enabled" } else { "paused" };
            let kind = if t.command.is_some() {
                "command"
            } else if t.prompt.is_some() {
                "prompt"
            } else if t.remind.is_some() {
                "remind"
            } else {
                "unknown"
            };
            let mut extras = Vec::new();
            if let Some(sp) = &t.space {
                extras.push(format!("space={sp}"));
            }
            if let Some(ch) = &t.channel {
                extras.push(format!("channel={ch}"));
            }
            let extra = if extras.is_empty() { String::new() } else { format!(" [{}]", extras.join(", ")) };
            let last = if st.runs == 0 {
                "never run".into()
            } else {
                has_untrusted = true;
                let verdict = if st.ok { "ok" } else { "failed" };
                format!("{} runs, last {verdict}: {}", st.runs, st.summary)
            };
            if !t.description.is_empty() {
                has_untrusted = true;
            }
            lines.push(format!(
                "{name} ({}, {kind}, {status}){extra} — {} ({last})",
                schedule_brief(&t),
                if t.description.is_empty() { "-" } else { t.description.as_str() }
            ));
        }
        let out = ToolOutput::ok(cap_text(&lines.join("\n"), OUTPUT_CAP_BYTES));
        if has_untrusted { out.with_untrusted(true) } else { out }
    }
}

struct TriggerShowTool(Arc<SelfDeps>);

#[async_trait]
impl Tool for TriggerShowTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "trigger__show".into(),
            description: "Show full configuration and run state for one scheduled trigger. Read-only.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "name": { "type": "string", "description": "Trigger name from `trigger__list`" }
                },
                "required": ["name"],
                "additionalProperties": false
            }),
        }
    }

    fn risk(&self, args: &Value) -> RiskDecision {
        let name = args.get("name").and_then(Value::as_str).unwrap_or("");
        RiskDecision::read_only(format!("trigger show {name}"))
    }

    fn returns_untrusted(&self) -> Option<bool> {
        Some(false)
    }

    async fn call(&self, args: Value, _ctx: &ToolCtx) -> ToolOutput {
        let name = args.get("name").and_then(Value::as_str).map(str::trim).unwrap_or("");
        if !valid_trigger_name(name) {
            return ToolOutput::error(format!("`{name}` is not a valid trigger name."));
        }
        let path = self.0.triggers_dir.join(format!("{name}.toml"));
        let raw = match std::fs::read_to_string(&path) {
            Ok(raw) => raw,
            Err(_) => return ToolOutput::error(format!("No trigger named `{name}`. Check `trigger__list`.")),
        };
        let t: TriggerFile = match toml::from_str(&raw) {
            Ok(t) => t,
            Err(e) => return ToolOutput::error(format!("Trigger `{name}` TOML is invalid: {e}")),
        };
        let st = read_trigger_state(&self.0.triggers_state_dir, name);
        let mut lines = vec![
            format!("Trigger: {name} ({})", if t.enabled { "enabled" } else { "paused" }),
            format!("Schedule: {}", schedule_brief(&t)),
        ];
        if !t.description.is_empty() {
            lines.push(format!("Description: {}", t.description));
        }
        if let Some(cmd) = &t.command {
            lines.push(format!("Command: {cmd}"));
        }
        if let Some(prompt) = &t.prompt {
            lines.push(format!("Prompt: {prompt}"));
        }
        if let Some(remind) = &t.remind {
            lines.push(format!("Remind: {remind}"));
        }
        if !t.allow.is_empty() {
            lines.push(format!("Allow: {}", t.allow.join(", ")));
        }
        if let Some(when) = &t.when {
            lines.push(format!("When: {when}"));
        }
        if let Some(cond) = &t.condition {
            lines.push(format!("If: {cond}"));
        }
        if let Some(cd) = &t.cooldown {
            lines.push(format!("Cooldown: {cd}"));
        }
        if let Some(sp) = &t.space {
            lines.push(format!("Space: {sp}"));
        }
        if let Some(ch) = &t.channel {
            lines.push(format!("Channel: {ch}"));
        }
        lines.push(format!(
            "Runs: {} (last ok={}, summary: {})",
            st.runs,
            st.ok,
            if st.summary.is_empty() { "-" } else { st.summary.as_str() }
        ));
        ToolOutput::ok(cap_text(&lines.join("\n"), OUTPUT_CAP_BYTES)).with_untrusted(true)
    }
}

struct TriggerLogTool(Arc<SelfDeps>);

#[async_trait]
impl Tool for TriggerLogTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "trigger__log".into(),
            description: "Read the last N lines of a trigger's run log. Read-only.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "name": { "type": "string", "description": "Trigger name from `trigger__list`" },
                    "lines": { "type": "integer", "description": "Number of tail lines to read (default 40, max 200)" }
                },
                "required": ["name"],
                "additionalProperties": false
            }),
        }
    }

    fn risk(&self, args: &Value) -> RiskDecision {
        let name = args.get("name").and_then(Value::as_str).unwrap_or("");
        RiskDecision::read_only(format!("trigger log {name}"))
    }

    fn returns_untrusted(&self) -> Option<bool> {
        Some(false)
    }

    async fn call(&self, args: Value, _ctx: &ToolCtx) -> ToolOutput {
        let name = args.get("name").and_then(Value::as_str).map(str::trim).unwrap_or("");
        if !valid_trigger_name(name) {
            return ToolOutput::error(format!("`{name}` is not a valid trigger name."));
        }
        let n = args.get("lines").and_then(Value::as_u64).unwrap_or(40).clamp(1, 200) as usize;
        let path = self.0.triggers_state_dir.join(format!("{name}.log"));
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(_) => return ToolOutput::ok(format!("No log output for trigger `{name}` yet.")),
        };
        let all: Vec<&str> = text.lines().collect();
        let start = all.len().saturating_sub(n);
        ToolOutput::ok(cap_text(&all[start..].join("\n"), OUTPUT_CAP_BYTES)).with_untrusted(true)
    }
}

struct TriggerAddTool(Arc<SelfDeps>);

impl TriggerAddTool {
    fn build_args(args: &Value) -> std::result::Result<(String, Vec<String>), String> {
        let name = args.get("name").and_then(Value::as_str).map(str::trim).unwrap_or("");
        if !valid_trigger_name(name) {
            return Err(format!(
                "`{name}` cannot be a trigger name: use lowercase words joined by hyphens (e.g. `clean-downloads`)."
            ));
        }
        let str_opt = |k: &str| {
            args.get(k)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        };
        let every = str_opt("every");
        let at = str_opt("at");
        let days = str_opt("days");
        let in_dur = str_opt("in_duration").or_else(|| str_opt("in"));
        let once = args.get("once").and_then(Value::as_bool).unwrap_or(false);
        let watch = str_opt("watch");
        let when = str_opt("when");
        let condition = str_opt("condition");
        let cooldown = str_opt("cooldown");
        let command = str_opt("command");
        let prompt = str_opt("prompt");
        let remind = str_opt("remind");
        let description = str_opt("description");
        let space = str_opt("space");
        let channel = str_opt("channel");
        let notify_on = str_opt("notify_on");
        let timeout = args.get("timeout").and_then(Value::as_u64);
        let replace = args.get("replace").and_then(Value::as_bool).unwrap_or(false);
        let allow: Vec<String> = args
            .get("allow")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(str::trim).filter(|s| !s.is_empty()).map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();

        if every.is_none() && at.is_none() && in_dur.is_none() && watch.is_none() {
            return Err("missing schedule: provide one of `every`, `at`, `in_duration`, or `watch`.".into());
        }
        let action_count = [command.is_some(), prompt.is_some(), remind.is_some()].into_iter().filter(|&b| b).count();
        if action_count != 1 {
            return Err("provide exactly one of `command`, `prompt`, or `remind`.".into());
        }

        let mut argv = vec!["trigger".into(), "add".into(), name.to_string(), "--yes".into()];
        let mut sched_desc = Vec::new();
        if let Some(v) = every {
            sched_desc.push(format!("every {v}"));
            argv.extend(["--every".into(), v]);
        }
        if let Some(v) = at {
            sched_desc.push(format!("at {v}"));
            argv.extend(["--at".into(), v]);
        }
        if let Some(v) = days {
            sched_desc.push(v.clone());
            argv.extend(["--days".into(), v]);
        }
        if let Some(v) = in_dur {
            sched_desc.push(format!("in {v}"));
            argv.extend(["--in".into(), v]);
        }
        if once {
            sched_desc.push("once".into());
            argv.push("--once".into());
        }
        if let Some(v) = watch {
            sched_desc.push(format!("watch {v}"));
            argv.extend(["--watch".into(), v]);
        }
        if let Some(v) = when {
            argv.extend(["--when".into(), v]);
        }
        if let Some(v) = condition {
            argv.extend(["--if".into(), v]);
        }
        if let Some(v) = cooldown {
            argv.extend(["--cooldown".into(), v]);
        }
        let action_desc = if let Some(v) = command {
            let s = format!("command: {v}");
            argv.extend(["--command".into(), v]);
            s
        } else if let Some(v) = prompt {
            let s = format!("prompt: {v}");
            argv.extend(["--prompt".into(), v]);
            s
        } else if let Some(v) = remind {
            let s = format!("remind: {v}");
            argv.extend(["--remind".into(), v]);
            s
        } else {
            String::new()
        };
        for pat in &allow {
            argv.extend(["--allow".into(), pat.clone()]);
        }
        if let Some(v) = description {
            argv.extend(["--description".into(), v]);
        }
        if let Some(v) = space {
            argv.extend(["--space".into(), v]);
        }
        if let Some(v) = channel {
            argv.extend(["--channel".into(), v]);
        }
        if let Some(v) = notify_on {
            argv.extend(["--notify-on".into(), v]);
        }
        if let Some(v) = timeout {
            argv.extend(["--timeout".into(), v.to_string()]);
        }
        if replace {
            argv.push("--replace".into());
        }
        let allow_note = if allow.is_empty() {
            String::new()
        } else {
            format!(" [allow: {}]", allow.join(", "))
        };
        let summary = format!("trigger add {name} ({}) {action_desc}{allow_note}", sched_desc.join(" "));
        Ok((summary, argv))
    }
}

#[async_trait]
impl Tool for TriggerAddTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "trigger__add".into(),
            description: "Create or replace a scheduled, wall-clock, one-shot, or file-watch Omakai trigger. Use this instead of running `omakai trigger add` in the shell.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "name": { "type": "string", "description": "Lowercase hyphenated trigger name (e.g. `clean-downloads`)" },
                    "every": { "type": "string", "description": "Fixed interval: 1m, 30m, 12h, 3d, 1w" },
                    "at": { "type": "string", "description": "Local 24-hour wall-clock time HH:MM (e.g. `09:00`)" },
                    "days": { "type": "string", "description": "With `at`: daily, weekdays, weekends, or mon,wed,fri" },
                    "in_duration": { "type": "string", "description": "One-shot delay from now (e.g. `45m`, `2h`)" },
                    "once": { "type": "boolean", "description": "Run once then disable automatically (pair with `at`)" },
                    "watch": { "type": "string", "description": "Full or ~/ path of a file or directory to watch for changes" },
                    "when": { "type": "string", "description": "Optional shell pre-check command; exit 0 proceeds, non-zero skips silently" },
                    "condition": { "type": "string", "description": "Optional condition for `prompt` triggers; if unmet, replies NONE without notifying" },
                    "cooldown": { "type": "string", "description": "Minimum time between non-skipped fires (e.g. `15m`, `1h`)" },
                    "command": { "type": "string", "description": "Fixed bash command to run (no model); mutually exclusive with `prompt`/`remind`" },
                    "prompt": { "type": "string", "description": "Unattended prompt for Omakai; mutually exclusive with `command`/`remind`" },
                    "remind": { "type": "string", "description": "Plain reminder notification text (no shell/model)" },
                    "allow": { "type": "array", "items": { "type": "string" }, "description": "With `prompt`: command patterns allowed unattended (smallest needed set)" },
                    "description": { "type": "string", "description": "Short summary of what this trigger does" },
                    "space": { "type": "string", "description": "With `prompt`: bind the trigger session to a Space slug" },
                    "channel": { "type": "string", "description": "Optional channel name (e.g. `telegram` or `whatsapp`) to notify" },
                    "notify_on": { "type": "string", "enum": ["always", "failure"], "description": "With `channel`: `always` (default) or `failure`" },
                    "timeout": { "type": "integer", "description": "Maximum seconds per run (default 600)" },
                    "replace": { "type": "boolean", "description": "Replace an existing trigger of the same name" }
                },
                "required": ["name"],
                "additionalProperties": false
            }),
        }
    }

    fn risk(&self, args: &Value) -> RiskDecision {
        match Self::build_args(args) {
            Ok((summary, _)) => RiskDecision::ask_always(
                summary,
                "it schedules an unattended trigger that runs automatically in the background",
            ),
            Err(why) => RiskDecision::deny("trigger add", why),
        }
    }

    fn returns_untrusted(&self) -> Option<bool> {
        Some(false)
    }

    async fn call(&self, args: Value, ctx: &ToolCtx) -> ToolOutput {
        let (_, argv) = match Self::build_args(&args) {
            Ok(v) => v,
            Err(why) => return ToolOutput::error(why),
        };
        match run_omakai_cli(self.0.omakai_bin.as_deref(), &argv, &ctx.cancel).await {
            Ok(out) => ToolOutput::ok(out),
            Err(e) => ToolOutput::error(e),
        }
    }
}

struct TriggerToggleTool {
    deps: Arc<SelfDeps>,
    enable: bool,
}

#[async_trait]
impl Tool for TriggerToggleTool {
    fn spec(&self) -> ToolSpec {
        let (name, verb) = if self.enable { ("trigger__enable", "Resume (enable)") } else { ("trigger__disable", "Pause (disable)") };
        ToolSpec {
            name: name.into(),
            description: format!("{verb} a scheduled trigger by name."),
            parameters: json!({
                "type": "object",
                "properties": {
                    "name": { "type": "string", "description": "Trigger name from `trigger__list`" }
                },
                "required": ["name"],
                "additionalProperties": false
            }),
        }
    }

    fn risk(&self, args: &Value) -> RiskDecision {
        let verb = if self.enable { "enable" } else { "disable" };
        let name = args.get("name").and_then(Value::as_str).map(str::trim).unwrap_or("");
        if !valid_trigger_name(name) {
            return RiskDecision::deny(format!("trigger {verb}"), "missing or invalid trigger `name`");
        }
        RiskDecision::ask(
            format!("trigger {verb} {name}"),
            if self.enable { "it resumes this scheduled trigger" } else { "it pauses this scheduled trigger" },
        )
    }

    fn returns_untrusted(&self) -> Option<bool> {
        Some(false)
    }

    async fn call(&self, args: Value, ctx: &ToolCtx) -> ToolOutput {
        let name = args.get("name").and_then(Value::as_str).map(str::trim).unwrap_or("");
        if !valid_trigger_name(name) {
            return ToolOutput::error("missing or invalid trigger `name`");
        }
        let sub = if self.enable { "enable" } else { "disable" };
        let argv = vec!["trigger".into(), sub.into(), name.to_string()];
        match run_omakai_cli(self.deps.omakai_bin.as_deref(), &argv, &ctx.cancel).await {
            Ok(out) => ToolOutput::ok(out),
            Err(e) => ToolOutput::error(e),
        }
    }
}

struct TriggerRemoveTool(Arc<SelfDeps>);

#[async_trait]
impl Tool for TriggerRemoveTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "trigger__remove".into(),
            description: "Delete a scheduled trigger permanently.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "name": { "type": "string", "description": "Trigger name from `trigger__list`" }
                },
                "required": ["name"],
                "additionalProperties": false
            }),
        }
    }

    fn risk(&self, args: &Value) -> RiskDecision {
        let name = args.get("name").and_then(Value::as_str).map(str::trim).unwrap_or("");
        if !valid_trigger_name(name) {
            return RiskDecision::deny("trigger remove", "missing or invalid trigger `name`");
        }
        RiskDecision::ask_always(
            format!("trigger remove {name}"),
            "it deletes this scheduled trigger permanently",
        )
    }

    fn returns_untrusted(&self) -> Option<bool> {
        Some(false)
    }

    async fn call(&self, args: Value, ctx: &ToolCtx) -> ToolOutput {
        let name = args.get("name").and_then(Value::as_str).map(str::trim).unwrap_or("");
        if !valid_trigger_name(name) {
            return ToolOutput::error("missing or invalid trigger `name`");
        }
        let argv = vec!["trigger".into(), "remove".into(), name.to_string()];
        match run_omakai_cli(self.0.omakai_bin.as_deref(), &argv, &ctx.cancel).await {
            Ok(out) => ToolOutput::ok(out),
            Err(e) => ToolOutput::error(e),
        }
    }
}

struct TriggerRunTool(Arc<SelfDeps>);

#[async_trait]
impl Tool for TriggerRunTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "trigger__run".into(),
            description: "Run an existing scheduled trigger immediately, outside its normal schedule.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "name": { "type": "string", "description": "Trigger name from `trigger__list`" }
                },
                "required": ["name"],
                "additionalProperties": false
            }),
        }
    }

    fn risk(&self, args: &Value) -> RiskDecision {
        let name = args.get("name").and_then(Value::as_str).map(str::trim).unwrap_or("");
        if !valid_trigger_name(name) {
            return RiskDecision::deny("trigger run", "missing or invalid trigger `name`");
        }
        RiskDecision::ask_always(
            format!("trigger run {name}"),
            "it executes this trigger immediately",
        )
    }

    fn returns_untrusted(&self) -> Option<bool> {
        Some(false)
    }

    async fn call(&self, args: Value, ctx: &ToolCtx) -> ToolOutput {
        let name = args.get("name").and_then(Value::as_str).map(str::trim).unwrap_or("");
        if !valid_trigger_name(name) {
            return ToolOutput::error("missing or invalid trigger `name`");
        }
        let argv = vec!["trigger".into(), "run".into(), name.to_string()];
        match run_omakai_cli(self.0.omakai_bin.as_deref(), &argv, &ctx.cancel).await {
            Ok(out) => ToolOutput::ok(out).with_untrusted(true),
            Err(e) => ToolOutput::error(e),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use omakai_core::{
        ChatOutcome, ChatRequest, ModelClient, ModelEvent, Risk, SwitchProgress,
    };
    use omakai_proto::{ActiveModel, RecipeInfo};
    use tokio::sync::mpsc;

    struct FakeModels;

    #[async_trait]
    impl ModelManager for FakeModels {
        async fn active(&self) -> Option<ActiveModel> {
            Some(ActiveModel {
                recipe: "qwen4".into(),
                model: "qwen4".into(),
                context_tokens: 32_768,
                location: "local".into(),
            })
        }
        async fn client(&self) -> anyhow::Result<Arc<dyn ModelClient>> {
            anyhow::bail!("unused")
        }
        async fn list(&self) -> anyhow::Result<Vec<RecipeInfo>> {
            Ok(vec![RecipeInfo {
                name: "qwen4".into(),
                provider: "capyctl".into(),
                description: "Test".into(),
                context_tokens: Some(32_768),
                active: true,
                downloaded: true,
                unfit_reason: None,
                source: "shipped".into(),
                ..Default::default()
            }])
        }
        async fn use_recipe(&self, _: &str, _: mpsc::Sender<SwitchProgress>) -> anyhow::Result<ActiveModel> {
            anyhow::bail!("unused")
        }
        async fn stop(&self) -> anyhow::Result<()> {
            Ok(())
        }
        async fn add(&self, _: &str) -> anyhow::Result<()> {
            Ok(())
        }
    }

    #[allow(dead_code)]
    struct DummyClient;
    #[async_trait]
    impl ModelClient for DummyClient {
        async fn chat(&self, _: ChatRequest, _: mpsc::Sender<ModelEvent>, _: CancellationToken) -> anyhow::Result<ChatOutcome> {
            anyhow::bail!("unused")
        }
    }

    #[tokio::test]
    async fn self_tools_cover_read_only_queries_skill_write_and_trigger_reads() {
        let dir = tempfile::tempdir().unwrap();
        let config = Config::default();
        let hub = Hub::new(&config);
        let models: Arc<dyn ModelManager> = Arc::new(FakeModels);
        let mcp = McpHost::start_with(
            &config,
            omakai_mcp::HostOptions {
                config_path: dir.path().join("mcp.toml"),
                tokens: Arc::new(omakai_mcp::MemoryTokenStore::default()),
                login_timeout: Duration::from_secs(5),
                reconnect: omakai_mcp::ReconnectPolicy::default(),
                tools_refresh_interval: Duration::from_secs(1),
            },
        )
        .await
        .unwrap();
        let user_skills_dir = dir.path().join("skills");
        std::fs::create_dir_all(&user_skills_dir).unwrap();
        let skills = omakai_skills::Skills::with_sources(
            vec![(user_skills_dir.clone(), omakai_skills::SkillOrigin::User)],
            user_skills_dir,
            Some(dir.path().join("config.toml")),
            Vec::new(),
            true,
        )
        .unwrap();
        let store = Arc::new(Store::open(&dir.path().join("omakai.db")).unwrap());
        store.allow_site("example.com").unwrap();
        let keeper = Keeper::new(
            models.clone(),
            hub.clone(),
            config.model.clone(),
            Box::new(|| None),
            dir.path().join("keep"),
        );
        let trig_dir = dir.path().join("triggers");
        let trig_state = dir.path().join("triggers-state");
        std::fs::create_dir_all(&trig_dir).unwrap();
        std::fs::create_dir_all(&trig_state).unwrap();
        std::fs::write(
            trig_dir.join("daily-check.toml"),
            "description = \"Check disk\"\nat = \"09:00\"\nremind = \"Check disk\"\n",
        )
        .unwrap();
        std::fs::write(trig_state.join("daily-check.log"), "line 1\nline 2\nline 3\n").unwrap();

        let self_tools = SelfTools::for_test(
            config,
            hub,
            models,
            mcp,
            skills,
            store,
            keeper,
            trig_dir,
            trig_state,
            None,
        );
        let tools = self_tools.tools().await;
        let find = |n: &str| tools.iter().find(|t| t.spec().name == n).unwrap().clone();
        let ctx = ToolCtx::new("s1", dir.path().to_path_buf(), CancellationToken::new());

        // Every tool spec reports returns_untrusted() == Some(false) so find_tools does not taint.
        for t in &tools {
            assert_eq!(t.returns_untrusted(), Some(false), "{}", t.spec().name);
        }

        // ReadOnly introspection tools work without asking.
        let status = find("omakai__status");
        assert_eq!(status.risk(&json!({})).risk, Risk::ReadOnly);
        let out = status.call(json!({}), &ctx).await;
        assert!(!out.is_error && out.content.contains("qwen4"), "{}", out.content);

        let mlist = find("model__list");
        assert_eq!(mlist.risk(&json!({})).risk, Risk::ReadOnly);
        let out = mlist.call(json!({}), &ctx).await;
        assert!(out.content.contains("* qwen4"), "{}", out.content);

        let slist = find("site__list");
        assert_eq!(slist.risk(&json!({})).risk, Risk::ReadOnly);
        assert!(slist.call(json!({}), &ctx).await.content.contains("example.com"));

        let srm = find("site__remove");
        assert_eq!(srm.risk(&json!({"site": "example.com"})).risk, Risk::Ask);
        assert!(!srm.call(json!({"site": "example.com"}), &ctx).await.is_error);
        assert!(slist.call(json!({}), &ctx).await.content.contains("No web sites"));

        // Skill write validates, writes atomically, and reloads immediately.
        let sw = find("skill__write");
        assert_eq!(sw.risk(&json!({"name": "../bad", "description": "x", "body": "y"})).risk, Risk::Deny);
        assert_eq!(
            sw.risk(&json!({"name": "deploy-app", "description": "Deploy the app.", "body": "# Deploy\nRun tests."})).risk,
            Risk::Ask
        );
        let out = sw
            .call(json!({"name": "deploy-app", "description": "Deploy: the app", "body": "# Deploy\nRun tests."}), &ctx)
            .await;
        assert!(!out.is_error, "{}", out.content);
        let sk_show = find("skill__show").call(json!({"name": "deploy-app"}), &ctx).await;
        assert!(!sk_show.is_error && sk_show.untrusted && sk_show.content.contains("Deploy: the app"), "{}", sk_show.content);

        // Trigger reads work in-process and mark log/show untrusted; trigger__add is ask_always.
        let tlist = find("trigger__list");
        assert_eq!(tlist.risk(&json!({})).risk, Risk::ReadOnly);
        let tl_out = tlist.call(json!({}), &ctx).await;
        assert!(tl_out.content.contains("daily-check") && tl_out.content.contains("daily at 09:00"), "{}", tl_out.content);

        let tlog = find("trigger__log").call(json!({"name": "daily-check", "lines": 2}), &ctx).await;
        assert!(tlog.untrusted && tlog.content == "line 2\nline 3", "{}", tlog.content);

        let tadd = find("trigger__add");
        let add_risk = tadd.risk(&json!({"name": "morning-ping", "at": "08:00", "remind": "Standup"}));
        assert_eq!(add_risk.risk, Risk::Ask);
        assert!(add_risk.always_ask);
        assert_eq!(tadd.risk(&json!({"name": "bad name", "at": "08:00", "remind": "x"})).risk, Risk::Deny);

        // Channel media tools: risk classification, private-path block, magic-byte validation,
        // and active-channel default from session origin.
        let send_img = find("channel__send_image");
        assert_eq!(send_img.risk(&json!({})).risk, Risk::Deny);
        assert_eq!(send_img.risk(&json!({"path": "/etc/shadow"})).risk, Risk::Deny);
        assert_eq!(send_img.risk(&json!({"path": "~/.ssh/id_ed25519.png"})).risk, Risk::Deny);
        assert_eq!(send_img.risk(&json!({"path": "/tmp/notes.txt"})).risk, Risk::Deny);
        let too_many: Vec<String> = (0..11).map(|i| format!("/tmp/img{i}.png")).collect();
        assert_eq!(send_img.risk(&json!({"paths": too_many})).risk, Risk::Deny);

        let fake_png = dir.path().join("fake.png");
        std::fs::write(&fake_png, b"not a real png").unwrap();
        assert_eq!(send_img.risk(&json!({"path": fake_png})).risk, Risk::Ask);
        let bad_img = send_img
            .call(json!({"path": fake_png, "channel": "whatsapp"}), &ctx)
            .await;
        assert!(bad_img.is_error && bad_img.content.contains("valid PNG, JPEG, or WebP"), "{}", bad_img.content);

        let send_file = find("channel__send_file");
        assert_eq!(send_file.risk(&json!({"path": "/etc/shadow"})).risk, Risk::Deny);
        let file_risk = send_file.risk(&json!({"path": "/tmp/report.pdf"}));
        assert_eq!(file_risk.risk, Risk::Ask);
        assert!(file_risk.always_ask);

        // Session origin "channel:whatsapp" resolves automatically when `channel` is omitted.
        let wa_sess = self_tools
            .inner
            .store
            .create_session("sys", &[], &omakai_agent::Origin::Channel("whatsapp".into()))
            .unwrap();
        assert_eq!(
            resolve_target_channel(&self_tools.inner, None, &wa_sess.id).unwrap(),
            "whatsapp"
        );
        assert!(resolve_target_channel(&self_tools.inner, None, &ctx.session).is_err());
    }
}
