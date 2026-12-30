//! Deferred tools for inspecting and managing Omakai itself without shelling out to `omakai`.
//!
//! Exposed through `find_tools` / `call_tool` (leaving the fixed 6-tool prompt untouched):
//! - Read-only introspection (`Risk::ReadOnly`): `omakai__status`, `omakai__sessions`,
//!   `model__list`, `mcp__list`, `mcp__catalog`, `channel__list`, `site__list`,
//!   `skill__list`, `skill__show`, `trigger__list`, `trigger__show`, `trigger__log`,
//!   and from `crate::local_models`: `keystone__status`, `recipe__browse`, `recipe__hf_files`.
//! - Validated mutations (`Risk::Ask` / `ask_always`): `model__keep`, `mcp__enable`,
//!   `mcp__disable`, `mcp__remove`, `channel__send_image`, `channel__send_file`, `site__remove`,
//!   `skill__write`, `skill__enable`, `skill__disable`, `skill__remove`, `skill__reload`,
//!   `trigger__add`, `trigger__enable`, `trigger__disable`, `trigger__remove`, `trigger__run`,
//!   and from `crate::local_models`: `recipe__add`, `recipe__create`, `model__use` (which
//!   switches only after the turn that asks has ended).
//!
//! Intentionally NOT exposed as model tools: `bypass`, `approve`, `daemon`, `model stop`,
//! `channel add/remove/approvals`, `mcp add/login/secret`, and `vault add/remove/totp`.
//!
//! Every tool that changes something refuses by itself when nobody is there to be asked
//! (a trigger) and in a read-only channel, whatever an allow-list says: these tools change
//! Omakai, and that is for a person to decide. The question a person answers shows
//! everything the call will run, replace or send.

use crate::hub::Hub;
use crate::keeper::Keeper;
use async_trait::async_trait;
use omakai_agent::Store;
use omakai_core::{
    CancellationToken, Config, ModelManager, QUESTION_TEXT_CHARS, Risk, RiskDecision, SkillSource, Tool, ToolCtx,
    ToolOutput, ToolProvider, ToolSpec, excerpt, paths,
};
use omakai_mcp::McpHost;
use omakai_proto::KeepMode;
use serde::Deserialize;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

pub(crate) const OUTPUT_CAP_BYTES: usize = 16_000;
/// For the `omakai` commands that only edit a trigger file.
const TRIGGER_CMD_TIMEOUT: Duration = Duration::from_secs(60);
/// What `omakai trigger run` may take beyond the trigger's own limit: its `when` check
/// (30 seconds at most) and recording the run. The CLI's limit must be the one that ends
/// a slow run, so the run is recorded as stopped rather than cut off unrecorded.
const TRIGGER_RUN_MARGIN: Duration = Duration::from_secs(60);
/// The limit of a trigger that does not set one, as in `crates/omakai-cli/src/triggers.rs`.
const TRIGGER_DEFAULT_TIMEOUT_SECS: u64 = 600;

/// An `Ask` from a tool that changes Omakai itself. These tools decide what runs later
/// and who is asked about it (a trigger, a skill, an MCP server, an allowed site), so in
/// `auto` mode the question goes to the person and never to the decision model. Every
/// plain `Ask` in this file is made here; the ones that always ask are kept from the
/// model by `always_ask` already.
pub(crate) fn ask_person(summary: impl Into<String>, reason: impl Into<String>) -> RiskDecision {
    RiskDecision::ask(summary, reason).no_auto()
}

/// Shared daemon handles used by the `omakai__*` / `model__*` / `mcp__*` / `skill__*` /
/// `trigger__*` / `channel__*` / `site__*` deferred tools.
#[derive(Clone)]
pub struct SelfTools {
    inner: Arc<SelfDeps>,
    /// The local-model tools (`model__use`, `recipe__*`, `keystone__status`).
    local: Arc<crate::local_models::LocalDeps>,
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
    /// The person's home, and Omakai's own config and state directories: where the files
    /// that are never sent to a chat live.
    home: Option<PathBuf>,
    config_dir: PathBuf,
    state_dir: PathBuf,
}

/// Where a test keeps what the daemon keeps under the home directory.
#[cfg(test)]
pub(crate) struct TestDirs {
    pub triggers_dir: PathBuf,
    pub triggers_state_dir: PathBuf,
    pub omakai_bin: Option<PathBuf>,
    pub home: PathBuf,
    pub config_dir: PathBuf,
    pub state_dir: PathBuf,
    pub recipe_dirs: omakai_model::Dirs,
    pub hardware: omakai_model::Hardware,
    pub hf_base: String,
    pub nvidia_smi: String,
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
        switches: Arc<crate::switch::Switches>,
    ) -> Self {
        let hardware = Arc::new(OnceLock::new());
        {
            // Learned once: the GPU and RAM a written recipe is sized for.
            let hardware = hardware.clone();
            tokio::spawn(async move {
                let _ = hardware.set(omakai_model::Hardware::detect().await);
            });
        }
        let local = Arc::new(crate::local_models::LocalDeps {
            config: config.clone(),
            models: models.clone(),
            switches,
            dirs: omakai_model::Dirs::from_env(),
            hardware,
            hf_base: omakai_model::hf::DEFAULT_BASE.into(),
            nvidia_smi: "nvidia-smi".into(),
        });
        Self {
            local,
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
                home: std::env::var_os("HOME").filter(|h| !h.is_empty()).map(PathBuf::from),
                config_dir: paths::config_dir(),
                state_dir: paths::state_dir(),
            }),
        }
    }

    /// Test constructor overriding the directories and the `omakai` binary path.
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
        switches: Arc<crate::switch::Switches>,
        dirs: TestDirs,
    ) -> Self {
        let local = Arc::new(crate::local_models::LocalDeps {
            config: config.clone(),
            models: models.clone(),
            switches,
            dirs: dirs.recipe_dirs,
            hardware: Arc::new(OnceLock::from(dirs.hardware)),
            hf_base: dirs.hf_base,
            nvidia_smi: dirs.nvidia_smi,
        });
        Self {
            local,
            inner: Arc::new(SelfDeps {
                config,
                hub,
                models,
                mcp,
                skills,
                store,
                keeper,
                channels: OnceLock::new(),
                triggers_dir: dirs.triggers_dir,
                triggers_state_dir: dirs.triggers_state_dir,
                omakai_bin: dirs.omakai_bin,
                home: Some(dirs.home),
                config_dir: dirs.config_dir,
                state_dir: dirs.state_dir,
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
        let mut tools: Vec<Arc<dyn Tool>> = vec![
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
        ];
        tools.extend(crate::local_models::tools(self.local.clone()));
        tools
    }
}

/// Another source of deferred tools (the MCP host), without the tools whose names
/// Omakai's own deferred tools have.
///
/// An MCP server may be given any name, and its tools are called `<server>__<tool>`: one
/// named `trigger` with a tool `add` would be `trigger__add`, one named `vault` with a
/// tool `exec` would be `vault__exec`. A deferred tool is found by its name alone, so that
/// server's tool could be run where Omakai's was meant, under the server's own idea of
/// what needs asking, and be handed the arguments meant for the built-in. The built-in
/// name always wins, whatever order the sources are searched in: the other tool is left
/// out, here, before anything looks a name up. The server's other tools stay.
///
/// `own` is every built-in source: the self tools, the browser, desktop control, the vault,
/// session recall, and the Spaces.
pub(crate) struct Shadowed {
    inner: Arc<dyn ToolProvider>,
    own: Vec<Arc<dyn ToolProvider>>,
    /// The hidden names already logged, so each is said once and not on every lookup.
    warned: std::sync::Mutex<std::collections::BTreeSet<String>>,
}

impl Shadowed {
    pub(crate) fn new(inner: Arc<dyn ToolProvider>, own: Vec<Arc<dyn ToolProvider>>) -> Self {
        Self { inner, own, warned: Default::default() }
    }
}

#[async_trait]
impl ToolProvider for Shadowed {
    async fn tools(&self) -> Vec<Arc<dyn Tool>> {
        let mut own = std::collections::BTreeSet::new();
        for provider in &self.own {
            own.extend(provider.tools().await.iter().map(|t| t.spec().name));
        }
        let mut kept = Vec::new();
        for tool in self.inner.tools().await {
            let name = tool.spec().name;
            if !own.contains(&name) {
                kept.push(tool);
                continue;
            }
            if self.warned.lock().unwrap_or_else(|p| p.into_inner()).insert(name.clone()) {
                let server = name.split("__").next().unwrap_or(&name);
                tracing::warn!(
                    "the MCP tool `{name}` is hidden: Omakai has its own tool of that name. Give the server another name: omakai mcp remove {server}, then add it again as, for example, my-{server}"
                );
            }
        }
        kept
    }
}

/// The refusal of a change when no person can be asked about it: in an unattended run and
/// in a read-only channel. The agent refuses these before a tool runs; a tool that changes
/// Omakai itself does not rely on that alone, because an allow-list written for a trigger
/// was never meant to cover it.
pub(crate) fn refused_here(ctx: &ToolCtx, tool: &str) -> Option<ToolOutput> {
    if ctx.unattended {
        return Some(ToolOutput::error(format!(
            "Not run: `{tool}` changes Omakai itself, and nobody is here to approve it. A trigger cannot do this. Do not retry it or try another way; say in your answer that the user has to ask for it in a chat."
        )));
    }
    if ctx.read_only {
        return Some(ToolOutput::error(format!(
            "Not run: `{tool}` is blocked because this channel is in read-only mode. Do not retry it or try another way; tell the user that this channel only allows read-only queries."
        )));
    }
    None
}

pub(crate) fn cap_text(text: &str, max_bytes: usize) -> String {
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
    timeout: Duration,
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
        res = tokio::time::timeout(timeout, child.wait_with_output()) => match res {
            Ok(Ok(out)) => out,
            Ok(Err(e)) => return Err(format!("`omakai` failed: {e}")),
            // Only the subcommand is named: the arguments may hold a whole prompt.
            Err(_) => return Err(format!(
                "`omakai {}` did not finish within {} s and was stopped. See what it did with: omakai trigger list",
                args.iter().take(2).cloned().collect::<Vec<_>>().join(" "),
                timeout.as_secs()
            )),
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
            description: "Read Omakai daemon status: state, active model, context window, keep mode, approval mode (ask, auto or bypass), and pending approvals. Read-only.".into(),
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
        ToolOutput::ok(status_text(self.0.hub.status(self.0.models.as_ref()).await))
    }
}

fn status_text(st: omakai_proto::Status) -> String {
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
        // The mode, not only whether it is bypass: in `auto` a decision model answers
        // plain steps, which `bypass: off` alone would not say.
        format!("approvals: {}", st.approval_mode.as_str()),
        format!("bypass: {}", if st.approval_mode == omakai_proto::ApprovalMode::Bypass { "on" } else { "off" }),
        format!("pending approvals: {}", st.pending_approvals.len()),
    ];
    if let Some(asleep) = st.asleep {
        lines.push(format!("asleep: {asleep}"));
    }
    lines.join("\n")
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
            description: "List available Omakai models (recipes and configured endpoints), showing which is active, context size, location, and whether each fits this machine. Read-only. Switch with model__use, which runs after your answer; stopping (`omakai model stop`) must be run by the user.".into(),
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
                let fit = match (&r.unfit_reason, &r.needs_setup) {
                    (Some(why), _) => format!("does not fit: {why}"),
                    // Fits, and cannot be used until the user runs `omakai model setup`.
                    (None, Some(waits)) => format!("fits, {waits} (omakai model setup)"),
                    (None, None) => "fits".to_string(),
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
                ask_person(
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

    async fn call(&self, args: Value, ctx: &ToolCtx) -> ToolOutput {
        let Some(raw) = args.get("mode").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) else {
            let mode = match self.0.keeper.mode() {
                KeepMode::AlwaysOn => "always (local model stays loaded)",
                KeepMode::Smart => "smart (local model sleeps while unused)",
            };
            return ToolOutput::ok(format!("Model keep mode: {mode}"));
        };
        if let Some(refusal) = refused_here(ctx, "model__keep") {
            return refusal;
        }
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

    // Finding the tool taints nothing; a listing that carries a server's own words is
    // marked on its output instead.
    fn returns_untrusted(&self) -> Option<bool> {
        Some(false)
    }

    async fn call(&self, _args: Value, _ctx: &ToolCtx) -> ToolOutput {
        let servers = self.0.mcp.list().await;
        if servers.is_empty() {
            return ToolOutput::ok("No MCP servers configured. See ready-made connectors with `mcp__catalog`, or ask the user to run `omakai mcp add`.");
        }
        // `detail` is what a server that failed wrote to its error output, or what a remote
        // one answered: text from outside, which the model must not take as instructions.
        let has_detail = servers.iter().any(|s| s.detail.is_some());
        let lines: Vec<String> = servers
            .into_iter()
            .map(|s| {
                let state = if !s.enabled { "disabled" } else { s.state.as_str() };
                let detail = s.detail.map(|e| format!(" — {e}")).unwrap_or_default();
                format!("{} [{}] {state} ({} tools){detail}", s.name, s.transport, s.tools)
            })
            .collect();
        ToolOutput::ok(cap_text(&lines.join("\n"), OUTPUT_CAP_BYTES)).with_untrusted(has_detail)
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
        ask_person(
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

    async fn call(&self, args: Value, ctx: &ToolCtx) -> ToolOutput {
        if let Some(refusal) = refused_here(ctx, if self.enable { "mcp__enable" } else { "mcp__disable" }) {
            return refusal;
        }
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

    async fn call(&self, args: Value, ctx: &ToolCtx) -> ToolOutput {
        if let Some(refusal) = refused_here(ctx, "mcp__remove") {
            return refusal;
        }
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

fn expand_user_path(raw: &str, home: Option<&Path>) -> PathBuf {
    let trimmed = raw.trim();
    match (trimmed, home) {
        ("~", Some(home)) => home.to_path_buf(),
        (_, Some(home)) if trimmed.starts_with("~/") => home.join(&trimmed[2..]),
        _ => PathBuf::from(trimmed),
    }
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

/// Under the home directory: keys, logins, password stores and the profiles of browsers,
/// which hold cookies and saved passwords.
const HOME_PRIVATE: [&str; 24] = [
    ".ssh",
    ".gnupg",
    ".aws",
    ".kube",
    ".netrc",
    ".git-credentials",
    ".password-store",
    ".docker/config.json",
    ".config/gh",
    ".local/share/keyrings",
    ".mozilla",
    ".librewolf",
    ".zen",
    ".config/chromium",
    ".config/google-chrome",
    ".config/google-chrome-beta",
    ".config/google-chrome-unstable",
    ".config/BraveSoftware",
    ".config/microsoft-edge",
    ".config/vivaldi",
    ".config/opera",
    ".config/omarchy-chromium",
    ".var/app/org.mozilla.firefox",
    ".var/app/com.google.Chrome",
];

/// The places no file is sent to a chat from. Omakai's whole config and state directories
/// are among them rather than a list of the files known to hold a key: channel keys,
/// `vault.toml`, `mcp.toml`, `vault-secrets/`, `mcp-tokens/`, the session database and the
/// browser profile all live there, and the next private file will too.
fn private_places(deps: &SelfDeps) -> Vec<PathBuf> {
    let mut places: Vec<PathBuf> =
        ["/etc/shadow", "/etc/gshadow", "/etc/sudoers", "/etc/sudoers.d", "/proc", "/sys"].iter().map(PathBuf::from).collect();
    places.push(deps.config_dir.clone());
    places.push(deps.state_dir.clone());
    if let Some(home) = &deps.home {
        places.extend(HOME_PRIVATE.iter().map(|rel| home.join(rel)));
    }
    places.extend(key_files(deps));
    places
}

/// Every `api_key_file` the configuration names. Such a file may be anywhere, so it is
/// looked up each time: `omakai model endpoint add` can name a new one while the daemon runs.
fn key_files(deps: &SelfDeps) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = Vec::new();
    files.extend(deps.config.keystone.api_key_file.clone());
    files.extend(deps.config.model.endpoints.iter().filter_map(|e| e.api_key_file.clone()));
    for name in ["config.toml", "endpoints.toml"] {
        if let Ok(text) = std::fs::read_to_string(deps.config_dir.join(name))
            && let Ok(value) = toml::from_str::<toml::Value>(&text)
        {
            collect_key_files(&value, &mut files);
        }
    }
    files.iter().map(|f| expand_user_path(&f.to_string_lossy(), deps.home.as_deref())).filter(|f| f.is_absolute()).collect()
}

fn collect_key_files(value: &toml::Value, out: &mut Vec<PathBuf>) {
    match value {
        toml::Value::Table(table) => {
            for (key, v) in table {
                match v.as_str() {
                    Some(file) if key == "api_key_file" => out.push(PathBuf::from(file)),
                    _ => collect_key_files(v, out),
                }
            }
        }
        toml::Value::Array(items) => items.iter().for_each(|v| collect_key_files(v, out)),
        _ => {}
    }
}

/// A name that says the file holds a secret, wherever it is kept.
fn is_secret_name(path: &Path) -> bool {
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("").to_ascii_lowercase();
    name == ".env" || name.starts_with(".env.") || name.ends_with(".pem") || name.ends_with(".key")
}

/// The file `raw` names, or why it is not sent.
///
/// The rules are applied to the path with every link followed: a link called
/// `holiday.png` that leads into `~/.ssh` is refused as what it leads to. A path that is
/// a link, or passes through one, is refused wherever it leads: the person answers a
/// question about one file, and a link can be pointed at another while they decide. The
/// refusal names the real path, which can be asked for instead.
fn resolve_sendable(raw: &str, deps: &SelfDeps) -> std::result::Result<PathBuf, String> {
    let given = expand_user_path(raw, deps.home.as_deref());
    if !given.is_absolute() {
        return Err(format!("`{}` is not a full path. Give the path from `/` or `~/`.", raw.trim()));
    }
    let given = lexically_clean(&given);
    let real = std::fs::canonicalize(&given)
        .map_err(|e| format!("`{}` cannot be read ({e}). Check the path and try again.", given.display()))?;
    for place in private_places(deps) {
        let place = lexically_clean(&place);
        // The place itself may be reached through a link (a home directory on another disk).
        let place_real = std::fs::canonicalize(&place).ok();
        let inside = |p: &Path| p.starts_with(&place) || place_real.as_deref().is_some_and(|r| p.starts_with(r));
        if inside(&given) || inside(&real) {
            return Err(format!(
                "`{}` is not sent: it is where keys, passwords or Omakai's own files are kept. Do not retry it or try another way; tell the user to send it themselves if they mean to share it.",
                real.display()
            ));
        }
    }
    if is_secret_name(&given) || is_secret_name(&real) {
        return Err(format!(
            "`{}` is not sent: a file named `.env` or ending in `.pem` or `.key` usually holds a secret. Do not retry it or try another way; tell the user to send it themselves if they mean to share it.",
            real.display()
        ));
    }
    if real != given {
        return Err(format!(
            "`{}` is a link, or is reached through one, and a link can be changed to lead to another file. It is not sent. Use the real path instead: `{}`",
            given.display(),
            real.display()
        ));
    }
    Ok(real)
}

/// The bytes of `path`, read from one open file that was checked to be the regular file
/// at that path. `call` sends these and never opens the path again, so what is sent is
/// what was checked. `path` comes from [`resolve_sendable`], so it holds no link.
fn read_sendable(path: &Path, max_bytes: u64) -> std::result::Result<Vec<u8>, String> {
    use std::io::Read;
    use std::os::unix::fs::MetadataExt;
    let file = std::fs::File::open(path).map_err(|e| format!("cannot open `{}`: {e}", path.display()))?;
    let meta = file.metadata().map_err(|e| format!("cannot read `{}`: {e}", path.display()))?;
    if !meta.is_file() {
        return Err(format!("`{}` is not a regular file", path.display()));
    }
    // What is at the path now, without following a link: it must be the file that was
    // opened. A link put there after the checks leads somewhere the person never saw.
    let at_path = std::fs::symlink_metadata(path).map_err(|e| format!("cannot read `{}`: {e}", path.display()))?;
    if at_path.file_type().is_symlink() || (at_path.dev(), at_path.ino()) != (meta.dev(), meta.ino()) {
        return Err(format!(
            "`{}` changed while it was being sent, so nothing was sent. Ask again to send it.",
            path.display()
        ));
    }
    if meta.len() > max_bytes {
        return Err(format!("`{}` is larger than {} MiB, the most a channel takes.", path.display(), max_bytes / (1024 * 1024)));
    }
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    // One byte past the limit is enough to know a file that grew is too large.
    file.take(max_bytes + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("cannot read `{}`: {e}", path.display()))?;
    if bytes.len() as u64 > max_bytes {
        return Err(format!("`{}` is larger than {} MiB, the most a channel takes.", path.display(), max_bytes / (1024 * 1024)));
    }
    Ok(bytes)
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

fn validate_image_bytes(path: &Path, bytes: &[u8]) -> std::result::Result<(), String> {
    if !has_supported_image_magic(&bytes[..bytes.len().min(16)]) {
        return Err(format!(
            "`{}` does not have a valid PNG, JPEG, or WebP header",
            path.display()
        ));
    }
    Ok(())
}

/// The images a call names, each as the file it really is. The same rules as for any file,
/// then the type: judged on the real file, so a link named `.png` cannot carry a document.
fn resolve_images(args: &Value, deps: &SelfDeps) -> std::result::Result<Vec<PathBuf>, String> {
    let mut raw: Vec<&str> = Vec::new();
    if let Some(p) = args.get("path").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) {
        raw.push(p);
    }
    if let Some(arr) = args.get("paths").and_then(Value::as_array) {
        for v in arr {
            let Some(s) = v.as_str().map(str::trim).filter(|s| !s.is_empty()) else {
                return Err("each entry in `paths` must be a non-empty file path string".into());
            };
            raw.push(s);
        }
    }
    if raw.is_empty() {
        return Err("provide `path` or `paths` with at least one local image file".into());
    }
    if raw.len() > MAX_BATCH_IMAGES {
        return Err(format!("at most {MAX_BATCH_IMAGES} images can be sent in one call (got {})", raw.len()));
    }
    let mut out = Vec::with_capacity(raw.len());
    for one in raw {
        let real = resolve_sendable(one, deps)?;
        if !is_supported_image_ext(&real) {
            return Err(format!("`{}` is not a supported image (.png, .jpg, .jpeg, .webp)", real.display()));
        }
        out.push(real);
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

/// Where a send goes, in the words of the question. With the session known it is the
/// channel's name, also when the call left `channel` out; without it, only what the call says.
fn send_target(deps: &SelfDeps, args: &Value, session: Option<&str>) -> std::result::Result<String, String> {
    let explicit = args.get("channel").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty());
    match (explicit, session) {
        (Some(name), _) if !valid_server_name(name) => Err(format!("invalid channel name `{name}`")),
        (Some(name), _) => Ok(format!("channel `{name}`")),
        (None, Some(session)) => resolve_target_channel(deps, None, session).map(|name| format!("channel `{name}`")),
        (None, None) => Ok("the current chat".into()),
    }
}

/// The caption as the question shows it: it leaves the machine with the file.
fn caption_note(args: &Value) -> String {
    match args.get("caption").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) {
        Some(caption) => format!(" with the caption: {caption}"),
        None => String::new(),
    }
}

struct ChannelSendImageTool(Arc<SelfDeps>);

impl ChannelSendImageTool {
    fn decide(&self, args: &Value, session: Option<&str>) -> RiskDecision {
        let target = match send_target(&self.0, args, session) {
            Ok(target) => target,
            Err(why) => return RiskDecision::deny("channel send image", why),
        };
        let paths = match resolve_images(args, &self.0) {
            Ok(paths) => paths,
            Err(why) => return RiskDecision::deny("channel send image", why),
        };
        // Every file is named: a count would let one of ten be something else.
        let list = paths.iter().map(|p| format!("`{}`", p.display())).collect::<Vec<_>>().join(", ");
        let summary = if paths.len() == 1 {
            format!("send image {list} to {target}{}", caption_note(args))
        } else {
            format!("send {} images to {target}: {list}{}", paths.len(), caption_note(args))
        };
        // Asked every time, bypass or not: what leaves the machine cannot be taken back.
        RiskDecision::ask_always(summary, "it uploads these local images to a chat outside this machine")
    }
}

#[async_trait]
impl Tool for ChannelSendImageTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "channel__send_image".into(),
            description: "Send one or more local images (.png, .jpg, .jpeg, .webp; up to 10) directly into a chat channel (Telegram or WhatsApp). Omit `channel` to send to the current chat.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Full path to a single local image file" },
                    "paths": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Up to 10 full local image file paths to send in order"
                    },
                    "caption": { "type": "string", "description": "Optional caption (applied to the image, or to the first image when sending multiple)" },
                    "channel": { "type": "string", "description": "Target channel name from `channel__list`; omit to send to the active chat" }
                },
                "additionalProperties": false
            }),
        }
    }

    fn risk(&self, args: &Value) -> RiskDecision {
        self.decide(args, None)
    }

    fn risk_in_session(&self, args: &Value, session: &str) -> RiskDecision {
        self.decide(args, Some(session))
    }

    fn returns_untrusted(&self) -> Option<bool> {
        Some(false)
    }

    async fn call(&self, args: Value, ctx: &ToolCtx) -> ToolOutput {
        if let Some(refusal) = refused_here(ctx, "channel__send_image") {
            return refusal;
        }
        // Checked again as they are now. No path holds a link, so each is the file the
        // question named; each is then opened once and those bytes are what is sent.
        let paths = match resolve_images(&args, &self.0) {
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
        let mut images = Vec::with_capacity(paths.len());
        for p in &paths {
            let bytes = match read_sendable(p, omakai_channels::MAX_IMAGE_BYTES) {
                Ok(bytes) => bytes,
                Err(e) => return ToolOutput::error(e),
            };
            if let Err(e) = validate_image_bytes(p, &bytes) {
                return ToolOutput::error(e);
            }
            images.push(bytes);
        }
        let caption = args
            .get("caption")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        let mut sent = Vec::with_capacity(paths.len());
        for (i, (p, bytes)) in paths.iter().zip(images).enumerate() {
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
            if let Err(e) = omakai_channels::send_image_bytes_to(&channel, p, bytes, &cap).await {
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

impl ChannelSendFileTool {
    fn decide(&self, args: &Value, session: Option<&str>) -> RiskDecision {
        let target = match send_target(&self.0, args, session) {
            Ok(target) => target,
            Err(why) => return RiskDecision::deny("channel send file", why),
        };
        let Some(raw) = args.get("path").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) else {
            return RiskDecision::deny("channel send file", "missing `path`");
        };
        match resolve_sendable(raw, &self.0) {
            Ok(real) => RiskDecision::ask_always(
                format!("send file `{}` to {target}{}", real.display(), caption_note(args)),
                "it uploads a local file to a chat outside this machine",
            ),
            Err(why) => RiskDecision::deny("channel send file", why),
        }
    }
}

#[async_trait]
impl Tool for ChannelSendFileTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "channel__send_file".into(),
            description: "Send a local file or document directly into a chat channel (Telegram or WhatsApp). Omit `channel` to send to the current chat.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Full path to the local file to send" },
                    "caption": { "type": "string", "description": "Optional caption shown with the file" },
                    "channel": { "type": "string", "description": "Target channel name from `channel__list`; omit to send to the active chat" }
                },
                "required": ["path"],
                "additionalProperties": false
            }),
        }
    }

    fn risk(&self, args: &Value) -> RiskDecision {
        self.decide(args, None)
    }

    fn risk_in_session(&self, args: &Value, session: &str) -> RiskDecision {
        self.decide(args, Some(session))
    }

    fn returns_untrusted(&self) -> Option<bool> {
        Some(false)
    }

    async fn call(&self, args: Value, ctx: &ToolCtx) -> ToolOutput {
        if let Some(refusal) = refused_here(ctx, "channel__send_file") {
            return refusal;
        }
        let Some(raw) = args.get("path").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) else {
            return ToolOutput::error("missing `path`");
        };
        // Checked again, as for an image: the path holds no link, so it is the file the
        // question named, and the bytes read from it here are what is sent.
        let path = match resolve_sendable(raw, &self.0) {
            Ok(real) => real,
            Err(why) => return ToolOutput::error(why),
        };
        let bytes = match read_sendable(&path, omakai_channels::MAX_FILE_BYTES) {
            Ok(bytes) => bytes,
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
        let caption = args
            .get("caption")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        match omakai_channels::send_file_bytes_to(&channel, &path, bytes, caption).await {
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
        ask_person(
            format!("site remove {site}"),
            "it revokes the remembered browser permission for this site",
        )
    }

    fn returns_untrusted(&self) -> Option<bool> {
        Some(false)
    }

    async fn call(&self, args: Value, ctx: &ToolCtx) -> ToolOutput {
        if let Some(refusal) = refused_here(ctx, "site__remove") {
            return refusal;
        }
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

/// What is said about a skill whose feature is turned off, in the words `load_skill` uses
/// for it. `root-commands` with `[sudo]` off reads as a skill that does not exist: nothing
/// here may tell the model that root could be had.
fn hidden_skill(deps: &SelfDeps, name: &str) -> Option<String> {
    crate::hidden_skills(&deps.config).into_iter().find(|h| h.name == name).map(|h| h.refusal())
}

/// How much of a skill's body the question about writing it shows. Kept at the cap every
/// question uses and not raised to the 6,000 bytes a body may have: the terminal chat shows
/// a question that always asks whole or not at all (`approval_hidden`), so a longer one
/// could not be answered in an ordinary window. A skill taught in a chat is a few lines
/// and is shown whole; a body past the cap is cut in the question, and the skill is then
/// marked as not shown in full (`omakai_skills::UNSEEN_MARK`).
const SKILL_QUESTION_CHARS: usize = QUESTION_TEXT_CHARS;

/// Whether the question about writing `body` (as it is written, trimmed) shows all of it.
fn skill_shown_in_full(body: &str) -> bool {
    body.trim().chars().count() <= SKILL_QUESTION_CHARS
}

/// Why the skill `name` is not written or removed from a chat, when it is the one the
/// owner named in `[approvals.decision] policy_skill`. That skill is the decision model's
/// only guidance in `auto` mode: a session that could rewrite it could word its own
/// approvals. The person edits the file themselves.
fn policy_skill_refusal(deps: &SelfDeps, name: &str) -> Option<String> {
    let policy = deps.config.approvals.decision.policy_skill.trim();
    (!policy.is_empty() && policy == name).then(|| {
        format!(
            "`{name}` is the skill that guides `auto` approvals (`[approvals.decision] policy_skill`), so it is not changed from a chat. Do not retry it or try another way; tell the user to edit ~/.config/omakai/skills/{name}/SKILL.md themselves."
        )
    })
}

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
        if let Some(refusal) = hidden_skill(&self.0, name) {
            return ToolOutput::error(refusal);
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
        // A hidden skill's name is refused without saying what holds it.
        if hidden_skill(&self.0, name).is_some() {
            return RiskDecision::deny(
                format!("skill write {name}"),
                format!("`{name}` is a name Omakai keeps for itself. Pick another name."),
            );
        }
        if let Some(refusal) = policy_skill_refusal(&self.0, name) {
            return RiskDecision::deny(format!("skill write {name}"), refusal);
        }
        let force = args.get("force").and_then(Value::as_bool).unwrap_or(false);
        let why = "it writes a custom skill file under ~/.config/omakai/skills/ and reloads skills; new chats are given its description and follow its body when they load it";
        let existing = self.0.skills.list_all().into_iter().find(|s| s.name == name);
        // Replacing a skill changes what the model is told to do from then on, so the
        // question names what is replaced.
        let replacing = match existing {
            Some(old) if old.source == "user" => format!(", replacing your skill `{name}`"),
            Some(old) if force => format!(", replacing the {} skill `{name}` with this one", old.source),
            Some(old) => {
                return RiskDecision::deny(
                    format!("skill write {name}"),
                    format!(
                        "A {} skill named `{name}` already exists. Pick another name, or pass `force: true` to replace it; the user is then asked about replacing it.",
                        old.source
                    ),
                );
            }
            None if force => format!(", replacing whatever is in the user skill directory `{name}`"),
            None => String::new(),
        };
        // The question holds what is written, as it is written: the description goes into
        // every new chat's prompt and is never cut; a very long body is cut and says by
        // how much, and that skill is then marked as not shown in full when it is written.
        // Asked every time, bypass or not: a skill is instructions the model follows later,
        // in sessions that never saw where its text came from.
        let description = desc.split_whitespace().collect::<Vec<_>>().join(" ");
        RiskDecision::ask_always(
            format!(
                "skill write {name}{replacing}\ndescription: {description}\nbody ({} characters):\n{}",
                body.chars().count(),
                excerpt(body, SKILL_QUESTION_CHARS)
            ),
            why,
        )
    }

    fn returns_untrusted(&self) -> Option<bool> {
        Some(false)
    }

    async fn call(&self, args: Value, ctx: &ToolCtx) -> ToolOutput {
        if let Some(refusal) = refused_here(ctx, "skill__write") {
            return refusal;
        }
        let name = args.get("name").and_then(Value::as_str).unwrap_or("");
        if hidden_skill(&self.0, name.trim()).is_some() {
            return ToolOutput::error(format!("`{}` is a name Omakai keeps for itself. Pick another name.", name.trim()));
        }
        if let Some(refusal) = policy_skill_refusal(&self.0, name.trim()) {
            return ToolOutput::error(refusal);
        }
        let description = args.get("description").and_then(Value::as_str).unwrap_or("");
        let body = args.get("body").and_then(Value::as_str).unwrap_or("");
        let force = args.get("force").and_then(Value::as_bool).unwrap_or(false);
        // A skill the person saw all of is theirs. One whose body the question cut is
        // written with a mark, and loading it counts as reading untrusted content.
        match self.0.skills.write_user_as(name, description, body, force, skill_shown_in_full(body)) {
            Ok(detail) => {
                let note = if skill_shown_in_full(body) {
                    String::new()
                } else {
                    format!(
                        "\nThe question showed only the start of its body, so loading it makes later steps ask. To trust it, the user reads the file and deletes `{}` beside it.",
                        omakai_skills::UNSEEN_MARK
                    )
                };
                ToolOutput::ok(format!(
                    "Saved and reloaded skill `{}` at {}.\nNew chats will see it in their skill list.{note}",
                    detail.info.name, detail.info.path
                ))
            }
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
        if let Some(refusal) = hidden_skill(&self.deps, name) {
            return RiskDecision::deny(format!("skill {verb} {name}"), refusal);
        }
        ask_person(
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

    async fn call(&self, args: Value, ctx: &ToolCtx) -> ToolOutput {
        if let Some(refusal) = refused_here(ctx, if self.enable { "skill__enable" } else { "skill__disable" }) {
            return refusal;
        }
        let name = args.get("name").and_then(Value::as_str).map(str::trim).unwrap_or("");
        if let Some(refusal) = hidden_skill(&self.deps, name) {
            return ToolOutput::error(refusal);
        }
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
        if let Some(refusal) = hidden_skill(&self.0, name) {
            return RiskDecision::deny(format!("skill remove {name}"), refusal);
        }
        if let Some(refusal) = policy_skill_refusal(&self.0, name) {
            return RiskDecision::deny(format!("skill remove {name}"), refusal);
        }
        RiskDecision::ask_always(
            format!("skill remove {name}"),
            "it deletes this user skill from ~/.config/omakai/skills/",
        )
    }

    fn returns_untrusted(&self) -> Option<bool> {
        Some(false)
    }

    async fn call(&self, args: Value, ctx: &ToolCtx) -> ToolOutput {
        if let Some(refusal) = refused_here(ctx, "skill__remove") {
            return refusal;
        }
        let name = args.get("name").and_then(Value::as_str).map(str::trim).unwrap_or("");
        if let Some(refusal) = hidden_skill(&self.0, name).or_else(|| policy_skill_refusal(&self.0, name)) {
            return ToolOutput::error(refusal);
        }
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
            description: "Reload installed skill files from disk into the daemon.".into(),
            parameters: json!({ "type": "object", "properties": {}, "additionalProperties": false }),
        }
    }

    // Not a look: it changes which skills the daemon offers from then on.
    fn risk(&self, _args: &Value) -> RiskDecision {
        ask_person("skill reload", "it replaces the skills the daemon has loaded with what is on disk now")
    }

    fn returns_untrusted(&self) -> Option<bool> {
        Some(false)
    }

    async fn call(&self, _args: Value, ctx: &ToolCtx) -> ToolOutput {
        if let Some(refusal) = refused_here(ctx, "skill__reload") {
            return refusal;
        }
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
    allow_tainted_writes: bool,
    #[serde(default)]
    space: Option<String>,
    #[serde(default)]
    channel: Option<String>,
    #[serde(default = "default_true")]
    enabled: bool,
    #[serde(default = "default_trigger_timeout")]
    timeout_secs: u64,
}

fn default_true() -> bool {
    true
}

fn default_trigger_timeout() -> u64 {
    TRIGGER_DEFAULT_TIMEOUT_SECS
}

/// How long `omakai trigger run <name>` is given: the trigger's own limit and a margin, so
/// a run the trigger allows ten minutes is not cut off after one.
fn trigger_run_limit(deps: &SelfDeps, name: &str) -> std::result::Result<Duration, String> {
    let raw = std::fs::read_to_string(deps.triggers_dir.join(format!("{name}.toml")))
        .map_err(|_| format!("No trigger named `{name}`. Check `trigger__list`."))?;
    // A file that does not parse is the CLI's to report; it gets the usual limit.
    let secs = toml::from_str::<TriggerFile>(&raw).map(|t| t.timeout_secs).unwrap_or(TRIGGER_DEFAULT_TIMEOUT_SECS);
    Ok(Duration::from_secs(secs).saturating_add(TRIGGER_RUN_MARGIN))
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
        if t.allow_tainted_writes {
            lines.push("Allow tainted writes: yes".into());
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
    /// The question and the command line for one call, knowing whether the name is taken.
    fn plan(&self, args: &Value) -> std::result::Result<(String, Vec<String>), String> {
        let name = args.get("name").and_then(Value::as_str).map(str::trim).unwrap_or("");
        let exists = valid_trigger_name(name) && self.0.triggers_dir.join(format!("{name}.toml")).is_file();
        Self::build_args(args, exists)
    }

    /// `exists`: a trigger of this name is already saved.
    ///
    /// The summary is what the person approves, and `--yes` skips the CLI's own question,
    /// so it holds every part that runs something or sends something somewhere: the
    /// action, the whole `when` command (a shell line run on every check), the condition,
    /// the commands allowed unattended, the Space, the channel, the description, the
    /// time limit, and whether a saved trigger is replaced.
    fn build_args(args: &Value, exists: bool) -> std::result::Result<(String, Vec<String>), String> {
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
        let allow_tainted_writes = args.get("allow_tainted_writes").and_then(Value::as_bool).unwrap_or(false);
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
        if exists && !replace {
            return Err(format!(
                "A trigger named `{name}` exists. Choose another name, or pass `replace: true`; the user is then asked about replacing it."
            ));
        }
        // Both are run with `bash -lc` on the trigger's schedule with nobody to ask, so
        // what the shell tool would refuse outright is refused here before anyone is asked.
        for (field, text) in [("when", &when), ("command", &command)] {
            if let Some(text) = text {
                let verdict = omakai_shell::policy::shell_risk(text);
                if verdict.risk == Risk::Deny {
                    return Err(format!(
                        "the `{field}` command cannot be scheduled: {}. Nothing was saved.",
                        verdict.reason.trim_start_matches("blocked: ").trim_end_matches('.')
                    ));
                }
            }
        }

        // Every value rides on its option as `--option=value`. As a word of its own, a
        // value that begins with `-` (a reminder like "- buy milk") is refused by the CLI
        // after the person already said yes, and one that looks like an option should
        // never get the chance to be read as one.
        let opt = |flag: &str, value: &str| format!("{flag}={value}");
        let mut argv = vec!["trigger".into(), "add".into(), name.to_string(), "--yes".into()];
        let mut sched_desc = Vec::new();
        if let Some(v) = every {
            sched_desc.push(format!("every {v}"));
            argv.push(opt("--every", &v));
        }
        if let Some(v) = at {
            sched_desc.push(format!("at {v}"));
            argv.push(opt("--at", &v));
        }
        if let Some(v) = days {
            sched_desc.push(v.clone());
            argv.push(opt("--days", &v));
        }
        if let Some(v) = in_dur {
            sched_desc.push(format!("in {v}"));
            argv.push(opt("--in", &v));
        }
        if once {
            sched_desc.push("once".into());
            argv.push("--once".into());
        }
        if let Some(v) = watch {
            sched_desc.push(format!("watch {v}"));
            argv.push(opt("--watch", &v));
        }
        let mut notes = Vec::new();
        if let Some(v) = when {
            notes.push(format!("[when: {v}]"));
            argv.push(opt("--when", &v));
        }
        if let Some(v) = condition {
            notes.push(format!("[if: {v}]"));
            argv.push(opt("--if", &v));
        }
        if let Some(v) = cooldown {
            notes.push(format!("[cooldown: {v}]"));
            argv.push(opt("--cooldown", &v));
        }
        let action_desc = if let Some(v) = command {
            let s = format!("command: {v}");
            argv.push(opt("--command", &v));
            s
        } else if let Some(ref v) = prompt {
            let s = format!("prompt: {v}");
            argv.push(opt("--prompt", v));
            s
        } else if let Some(v) = remind {
            let s = format!("remind: {v}");
            argv.push(opt("--remind", &v));
            s
        } else {
            String::new()
        };
        for pat in &allow {
            argv.push(opt("--allow", pat));
        }
        if let Some(v) = description {
            notes.push(format!("[description: {v}]"));
            argv.push(opt("--description", &v));
        }
        if !allow.is_empty() {
            notes.push(format!("[allow: {}]", allow.join(", ")));
        }
        if allow_tainted_writes {
            if prompt.is_none() {
                return Err("`allow_tainted_writes` only applies to `prompt` triggers.".into());
            }
            notes.push("[allows writes after untrusted input]".into());
            argv.push("--allow-tainted-writes".into());
        }
        if let Some(v) = space {
            notes.push(format!("[space: {v}]"));
            argv.push(opt("--space", &v));
        }
        if let Some(v) = channel {
            notes.push(match notify_on.as_deref() {
                Some("failure") => format!("[sends to channel: {v}, on failure]"),
                _ => format!("[sends to channel: {v}]"),
            });
            argv.push(opt("--channel", &v));
        }
        if let Some(v) = notify_on {
            argv.push(opt("--notify-on", &v));
        }
        if let Some(v) = timeout {
            notes.push(format!("[timeout: {v}s]"));
            argv.push(opt("--timeout", &v.to_string()));
        }
        if replace {
            if exists {
                notes.push(format!("[replaces the existing trigger `{name}`]"));
            }
            argv.push("--replace".into());
        }
        let notes = if notes.is_empty() { String::new() } else { format!(" {}", notes.join(" ")) };
        let summary = format!("trigger add {name} ({}) {action_desc}{notes}", sched_desc.join(" "));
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
                    "allow_tainted_writes": { "type": "boolean", "description": "With `prompt`: allow `--allow`-matched state-changing calls even after reading untrusted output (default false)" },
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
        match self.plan(args) {
            Ok((summary, _)) => RiskDecision::ask_always(
                summary,
                "it schedules an unattended trigger that runs automatically in the background, without asking again",
            ),
            Err(why) => RiskDecision::deny("trigger add", why),
        }
    }

    fn returns_untrusted(&self) -> Option<bool> {
        Some(false)
    }

    async fn call(&self, args: Value, ctx: &ToolCtx) -> ToolOutput {
        if let Some(refusal) = refused_here(ctx, "trigger__add") {
            return refusal;
        }
        let (_, argv) = match self.plan(&args) {
            Ok(v) => v,
            Err(why) => return ToolOutput::error(why),
        };
        match run_omakai_cli(self.0.omakai_bin.as_deref(), &argv, TRIGGER_CMD_TIMEOUT, &ctx.cancel).await {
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
        ask_person(
            format!("trigger {verb} {name}"),
            if self.enable { "it resumes this scheduled trigger" } else { "it pauses this scheduled trigger" },
        )
    }

    fn returns_untrusted(&self) -> Option<bool> {
        Some(false)
    }

    async fn call(&self, args: Value, ctx: &ToolCtx) -> ToolOutput {
        if let Some(refusal) = refused_here(ctx, if self.enable { "trigger__enable" } else { "trigger__disable" }) {
            return refusal;
        }
        let name = args.get("name").and_then(Value::as_str).map(str::trim).unwrap_or("");
        if !valid_trigger_name(name) {
            return ToolOutput::error("missing or invalid trigger `name`");
        }
        let sub = if self.enable { "enable" } else { "disable" };
        let argv = vec!["trigger".into(), sub.into(), name.to_string()];
        match run_omakai_cli(self.deps.omakai_bin.as_deref(), &argv, TRIGGER_CMD_TIMEOUT, &ctx.cancel).await {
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
        if let Some(refusal) = refused_here(ctx, "trigger__remove") {
            return refusal;
        }
        let name = args.get("name").and_then(Value::as_str).map(str::trim).unwrap_or("");
        if !valid_trigger_name(name) {
            return ToolOutput::error("missing or invalid trigger `name`");
        }
        let argv = vec!["trigger".into(), "remove".into(), name.to_string()];
        match run_omakai_cli(self.0.omakai_bin.as_deref(), &argv, TRIGGER_CMD_TIMEOUT, &ctx.cancel).await {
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
        if let Some(refusal) = refused_here(ctx, "trigger__run") {
            return refusal;
        }
        let name = args.get("name").and_then(Value::as_str).map(str::trim).unwrap_or("");
        if !valid_trigger_name(name) {
            return ToolOutput::error("missing or invalid trigger `name`");
        }
        let limit = match trigger_run_limit(&self.0, name) {
            Ok(limit) => limit,
            Err(why) => return ToolOutput::error(why),
        };
        let argv = vec!["trigger".into(), "run".into(), name.to_string()];
        match run_omakai_cli(self.0.omakai_bin.as_deref(), &argv, limit, &ctx.cancel).await {
            Ok(out) => ToolOutput::ok(out).with_untrusted(true),
            Err(e) => ToolOutput::error(e),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use omakai_core::{ChatOutcome, ChatRequest, ModelClient, ModelEvent, SwitchProgress};
    use omakai_proto::{ActiveModel, McpAddParams, RecipeInfo};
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
            let row = |name: &str, source: &str| RecipeInfo {
                name: name.into(),
                provider: "keystone".into(),
                description: "Test".into(),
                context_tokens: Some(32_768),
                downloaded: true,
                source: source.into(),
                ..Default::default()
            };
            Ok(vec![
                RecipeInfo { active: true, ..row("qwen4", "shipped") },
                row("written-one", "user"),
                RecipeInfo { unfit_reason: Some("needs 24000 MiB of GPU memory, this machine has 8192 MiB".into()), ..row("too-big", "community") },
                RecipeInfo { needs_setup: Some("needs Keystone, which is not installed".into()), ..row("needs-ks", "shipped") },
                RecipeInfo { downloaded: false, ..row("scripted", "community") },
            ])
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

    /// A daemon's worth of fakes in one temporary directory, laid out like a home.
    struct Fixture {
        _dir: tempfile::TempDir,
        self_tools: SelfTools,
        tools: Vec<Arc<dyn Tool>>,
        ctx: ToolCtx,
        home: PathBuf,
        config_dir: PathBuf,
        state_dir: PathBuf,
        trig_dir: PathBuf,
        /// Where the stand-in for the `omakai` binary writes the arguments it was run with.
        cli_calls: PathBuf,
        switches: Arc<crate::switch::Switches>,
        recipe_dirs: omakai_model::Dirs,
    }

    impl Fixture {
        fn tool(&self, name: &str) -> Arc<dyn Tool> {
            self.tools.iter().find(|t| t.spec().name == name).unwrap_or_else(|| panic!("no tool {name}")).clone()
        }

        fn cli_calls(&self) -> Vec<String> {
            std::fs::read_to_string(&self.cli_calls).unwrap_or_default().lines().map(str::to_string).collect()
        }

        /// A file under the fake home, with its directories.
        fn file(&self, rel: &str, content: &[u8]) -> PathBuf {
            let path = self.home.join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, content).unwrap();
            path
        }
    }

    fn write_skill(dir: &Path, name: &str, description: &str) {
        std::fs::create_dir_all(dir.join(name)).unwrap();
        std::fs::write(
            dir.join(name).join("SKILL.md"),
            format!("---\nname: {name}\ndescription: {description}\n---\n\n# {name}\n\n`shell: true`\n"),
        )
        .unwrap();
    }

    const PNG: &[u8] = &[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0, 0, 0, 0];

    async fn fixture() -> Fixture {
        fixture_with(Config::default()).await
    }

    async fn fixture_with(mut config: Config) -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        // The real path: what a question shows is a path with every link followed.
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let home = root.join("home");
        let config_dir = home.join(".config/omakai");
        let state_dir = home.join(".local/state/omakai");
        let trig_dir = config_dir.join("triggers");
        let trig_state = state_dir.join("triggers");
        let user_skills = config_dir.join("skills");
        let bundled_skills = root.join("bundled");
        for d in [&trig_dir, &trig_state, &user_skills, &bundled_skills, &root.join("bin")] {
            std::fs::create_dir_all(d).unwrap();
        }
        write_skill(&bundled_skills, "tidy", "Tidy the downloads folder.");
        write_skill(&bundled_skills, crate::ROOT_SKILL, "Run a command as root.");
        write_skill(&user_skills, "mine", "A skill the user wrote.");

        config.approvals.notify = false;
        let hub = Hub::new_in(&config, &state_dir);
        let models: Arc<dyn ModelManager> = Arc::new(FakeModels);
        let mcp = McpHost::start_with(
            &config,
            omakai_mcp::HostOptions {
                config_path: config_dir.join("mcp.toml"),
                tokens: Arc::new(omakai_mcp::MemoryTokenStore::default()),
                login_timeout: Duration::from_secs(5),
                reconnect: omakai_mcp::ReconnectPolicy::default(),
                tools_refresh_interval: Duration::from_secs(1),
            },
        )
        .await
        .unwrap();
        let skills = omakai_skills::Skills::with_sources(
            vec![
                (user_skills.clone(), omakai_skills::SkillOrigin::User),
                (bundled_skills, omakai_skills::SkillOrigin::Bundled),
            ],
            user_skills,
            Some(root.join("skills-config.toml")),
            Vec::new(),
            true,
        )
        .unwrap();
        let store = Arc::new(Store::open(&state_dir.join("omakai.db")).unwrap());
        store.allow_site("example.com").unwrap();
        let keeper = Keeper::new(
            models.clone(),
            hub.clone(),
            config.model.clone(),
            Box::new(|| None),
            root.join("keep"),
        );
        std::fs::write(
            trig_dir.join("daily-check.toml"),
            "description = \"Check disk\"\nat = \"09:00\"\nremind = \"Check disk\"\n",
        )
        .unwrap();
        std::fs::write(trig_state.join("daily-check.log"), "line 1\nline 2\nline 3\n").unwrap();

        let cli_calls = root.join("cli-calls");
        let omakai_bin = root.join("bin/omakai");
        omakai_testkit::write_executable(
            &omakai_bin,
            &format!("#!/bin/sh\necho \"$@\" >> '{}'\necho ran\n", cli_calls.display()),
        );

        // Recipes as the local-model tools find them: one written for Hugging Face, one
        // from a repository whose model a command of its own fetches.
        let recipe_dirs = omakai_model::Dirs {
            config: config_dir.clone(),
            data: home.join(".local/share/omakai"),
            share: root.join("share"),
            cache: home.join(".cache/omakai"),
        };
        let written = recipe_dirs.user_recipes().join("written-one");
        std::fs::create_dir_all(&written).unwrap();
        std::fs::write(written.join("deployment.yaml"), "name: written-one\nengine: llamacpp\nmodel: {hf: org/model@abc}\n").unwrap();
        std::fs::write(written.join("omakai.toml"), "download_mib = 4800\n").unwrap();
        let scripted = recipe_dirs.community_recipes().join("scripted");
        std::fs::create_dir_all(&scripted).unwrap();
        std::fs::write(scripted.join("deployment.yaml"), "name: scripted\nengine: llamacpp\nmodel: scripted-model\n").unwrap();
        std::fs::write(scripted.join("omakai.toml"), "[download]\ncommand = \"bash fetch.sh\"\ncheck_path = \"model.gguf\"\n").unwrap();
        let shipped = recipe_dirs.share.join("recipes/qwen4");
        std::fs::create_dir_all(&shipped).unwrap();
        std::fs::write(shipped.join("deployment.yaml"), "name: qwen4\nengine: llamacpp\nmodel: qwen4-model\n").unwrap();
        std::fs::write(shipped.join("omakai.toml"), "tool_call_score = \"113/140\"\n").unwrap();

        let switches = Arc::new(crate::switch::Switches::default());
        let mut config = config;
        // No Keystone and no GPU program here: the tools must say so, not fail.
        config.keystone.binary = root.join("no-keystone").to_string_lossy().to_string();
        let self_tools = SelfTools::for_test(
            config,
            hub,
            models,
            mcp,
            skills,
            store,
            keeper,
            switches.clone(),
            TestDirs {
                triggers_dir: trig_dir.clone(),
                triggers_state_dir: trig_state,
                omakai_bin: Some(omakai_bin),
                home: home.clone(),
                config_dir: config_dir.clone(),
                state_dir: state_dir.clone(),
                recipe_dirs: recipe_dirs.clone(),
                hardware: omakai_model::Hardware { gpu_mib: Some(8192), ram_mib: Some(32768) },
                hf_base: "http://127.0.0.1:1".into(),
                nvidia_smi: root.join("no-nvidia-smi").to_string_lossy().to_string(),
            },
        );
        let tools = self_tools.tools().await;
        let ctx = ToolCtx::new("s1", root.clone(), CancellationToken::new());
        Fixture { _dir: dir, self_tools, tools, ctx, home, config_dir, state_dir, trig_dir, cli_calls, switches, recipe_dirs }
    }

    /// One call of every tool that changes something, and whether it asks even with bypass on.
    fn changing_calls(f: &Fixture) -> Vec<(&'static str, Value, bool)> {
        let png = f.file("Pictures/cat.png", PNG);
        let pdf = f.file("Documents/report.pdf", b"%PDF-1.7");
        vec![
            ("model__keep", json!({"mode": "always"}), false),
            ("mcp__enable", json!({"name": "files"}), false),
            ("mcp__disable", json!({"name": "files"}), false),
            ("mcp__remove", json!({"name": "files"}), true),
            ("site__remove", json!({"site": "example.com"}), false),
            ("skill__write", json!({"name": "deploy-app", "description": "Deploy the app.", "body": "# Deploy"}), true),
            ("skill__enable", json!({"name": "tidy"}), false),
            ("skill__disable", json!({"name": "tidy"}), false),
            ("skill__remove", json!({"name": "mine"}), true),
            ("skill__reload", json!({}), false),
            ("trigger__add", json!({"name": "morning-ping", "at": "08:00", "remind": "Standup"}), true),
            ("trigger__enable", json!({"name": "daily-check"}), false),
            ("trigger__disable", json!({"name": "daily-check"}), false),
            ("trigger__remove", json!({"name": "daily-check"}), true),
            ("trigger__run", json!({"name": "daily-check"}), true),
            ("channel__send_image", json!({"path": png, "channel": "telegram"}), true),
            ("channel__send_file", json!({"path": pdf, "channel": "telegram"}), true),
            ("model__use", json!({"name": "written-one"}), false),
            ("recipe__add", json!({"names": ["gemma4-26b-8gib-8x16k"]}), false),
            ("recipe__create", json!({"name": "new-model", "hf_repo": "org/New-GGUF", "file": "new.gguf", "revision": REV, "size_gb": 4.0}), false),
        ]
    }

    const REV: &str = "41e8a94d15d62070b36cf4553a0250717ecf46b8";

    #[tokio::test]
    async fn self_tools_cover_read_only_queries_skill_write_and_trigger_reads() {
        let f = fixture().await;
        let ctx = &f.ctx;

        // Finding one of these tools taints nothing; an output that carries outside text says so
        // itself. Only what lists a repository on the internet is untrusted whatever it says.
        for t in &f.tools {
            let outside = ["recipe__browse", "recipe__hf_files"].contains(&t.spec().name.as_str());
            assert_eq!(t.returns_untrusted(), Some(outside), "{}", t.spec().name);
        }

        // ReadOnly introspection tools work without asking.
        let status = f.tool("omakai__status");
        assert_eq!(status.risk(&json!({})).risk, Risk::ReadOnly);
        let out = status.call(json!({}), ctx).await;
        assert!(!out.is_error && out.content.contains("qwen4"), "{}", out.content);

        let mlist = f.tool("model__list");
        assert_eq!(mlist.risk(&json!({})).risk, Risk::ReadOnly);
        let out = mlist.call(json!({}), ctx).await;
        assert!(out.content.contains("* qwen4"), "{}", out.content);

        let slist = f.tool("site__list");
        assert_eq!(slist.risk(&json!({})).risk, Risk::ReadOnly);
        assert!(slist.call(json!({}), ctx).await.content.contains("example.com"));

        let srm = f.tool("site__remove");
        assert_eq!(srm.risk(&json!({"site": "example.com"})).risk, Risk::Ask);
        assert!(!srm.call(json!({"site": "example.com"}), ctx).await.is_error);
        assert!(slist.call(json!({}), ctx).await.content.contains("No web sites"));

        // Skill write validates, writes atomically, and reloads immediately.
        let sw = f.tool("skill__write");
        assert_eq!(sw.risk(&json!({"name": "../bad", "description": "x", "body": "y"})).risk, Risk::Deny);
        let out = sw
            .call(json!({"name": "deploy-app", "description": "Deploy: the app", "body": "# Deploy\nRun tests."}), ctx)
            .await;
        assert!(!out.is_error, "{}", out.content);
        let sk_show = f.tool("skill__show").call(json!({"name": "deploy-app"}), ctx).await;
        assert!(!sk_show.is_error && sk_show.untrusted && sk_show.content.contains("Deploy: the app"), "{}", sk_show.content);

        // Trigger reads work in-process and mark log/show untrusted.
        let tlist = f.tool("trigger__list");
        assert_eq!(tlist.risk(&json!({})).risk, Risk::ReadOnly);
        let tl_out = tlist.call(json!({}), ctx).await;
        assert!(tl_out.content.contains("daily-check") && tl_out.content.contains("daily at 09:00"), "{}", tl_out.content);

        let tlog = f.tool("trigger__log").call(json!({"name": "daily-check", "lines": 2}), ctx).await;
        assert!(tlog.untrusted && tlog.content == "line 2\nline 3", "{}", tlog.content);

        assert_eq!(f.tool("trigger__add").risk(&json!({"name": "bad name", "at": "08:00", "remind": "x"})).risk, Risk::Deny);

        // Channel media tools: what cannot be an image is refused, and a file that only
        // has an image's name is caught when it is read.
        let send_img = f.tool("channel__send_image");
        assert_eq!(send_img.risk(&json!({})).risk, Risk::Deny);
        let notes = f.file("Documents/notes.txt", b"notes");
        assert_eq!(send_img.risk(&json!({"path": notes})).risk, Risk::Deny);
        let too_many: Vec<PathBuf> = (0..11).map(|i| f.file(&format!("Pictures/img{i}.png"), PNG)).collect();
        assert_eq!(send_img.risk(&json!({"paths": too_many})).risk, Risk::Deny);

        let fake_png = f.file("Pictures/fake.png", b"not a real png");
        assert_eq!(send_img.risk(&json!({"path": fake_png})).risk, Risk::Ask);
        let bad_img = send_img.call(json!({"path": fake_png, "channel": "whatsapp"}), ctx).await;
        assert!(bad_img.is_error && bad_img.content.contains("valid PNG, JPEG, or WebP"), "{}", bad_img.content);

        // Session origin "channel:whatsapp" resolves automatically when `channel` is omitted.
        let wa_sess = f
            .self_tools
            .inner
            .store
            .create_session("sys", &[], &omakai_agent::Origin::Channel("whatsapp".into()))
            .unwrap();
        assert_eq!(resolve_target_channel(&f.self_tools.inner, None, &wa_sess.id).unwrap(), "whatsapp");
        assert!(resolve_target_channel(&f.self_tools.inner, None, &ctx.session).is_err());
    }

    #[tokio::test]
    async fn every_tool_is_a_look_or_asks_and_what_cannot_be_undone_asks_every_time() {
        let f = fixture().await;
        let changing = changing_calls(&f);
        for (name, args, always) in &changing {
            let decision = f.tool(name).risk(args);
            assert_eq!(decision.risk, Risk::Ask, "{name}: {}", decision.reason);
            assert_eq!(decision.always_ask, *always, "{name}");
            assert!(!decision.summary.is_empty() && !decision.reason.is_empty(), "{name}");
            // Auto mode's decision model is never the one asked about a tool that changes
            // Omakai itself or sends something out of the machine.
            assert!(!decision.auto_judgeable, "{name} must be kept for the person in auto mode");
        }
        // Each of them by name, so that dropping one from `changing_calls` is noticed here.
        for name in [
            "trigger__add",
            "trigger__remove",
            "trigger__run",
            "trigger__enable",
            "trigger__disable",
            "mcp__enable",
            "mcp__disable",
            "mcp__remove",
            "skill__write",
            "skill__remove",
            "skill__enable",
            "skill__disable",
            "skill__reload",
            "model__keep",
            "site__remove",
            "channel__send_file",
            "channel__send_image",
            "model__use",
            "recipe__add",
            "recipe__create",
        ] {
            assert!(changing.iter().any(|(n, ..)| *n == name), "{name} is not checked above");
        }
        // Whatever is not in that list only looks, so a tool added later must be put in one or the other.
        let looks = [
            ("omakai__status", json!({})),
            ("omakai__sessions", json!({})),
            ("model__list", json!({})),
            ("model__keep", json!({})),
            ("mcp__list", json!({})),
            ("mcp__catalog", json!({})),
            ("channel__list", json!({})),
            ("site__list", json!({})),
            ("skill__list", json!({})),
            ("skill__show", json!({"name": "tidy"})),
            ("trigger__list", json!({})),
            ("trigger__show", json!({"name": "daily-check"})),
            ("trigger__log", json!({"name": "daily-check"})),
            ("keystone__status", json!({})),
            ("recipe__browse", json!({})),
            ("recipe__hf_files", json!({"repo": "org/New-GGUF"})),
        ];
        for (name, args) in &looks {
            assert_eq!(f.tool(name).risk(args).risk, Risk::ReadOnly, "{name}");
        }
        for t in &f.tools {
            let name = t.spec().name;
            assert!(
                changing.iter().any(|(n, ..)| *n == name) || looks.iter().any(|(n, _)| *n == name),
                "{name} is in neither list"
            );
        }
    }

    #[tokio::test]
    async fn no_changing_tool_runs_unattended_or_in_a_read_only_channel() {
        let f = fixture().await;
        f.self_tools
            .inner
            .mcp
            .add(McpAddParams { name: "files".into(), target: "/nonexistent/omakai-test-server".into(), ..Default::default() })
            .await
            .unwrap();
        let mut unattended = f.ctx.clone();
        unattended.unattended = true;
        let mut read_only = f.ctx.clone();
        read_only.read_only = true;

        for (name, args, _) in changing_calls(&f) {
            let out = f.tool(name).call(args.clone(), &unattended).await;
            assert!(out.is_error && out.content.contains("nobody is here"), "{name} unattended: {}", out.content);
            let out = f.tool(name).call(args, &read_only).await;
            assert!(out.is_error && out.content.contains("read-only mode"), "{name} read-only: {}", out.content);
        }

        // Nothing was changed: the CLI was never started, and what was there still is.
        assert!(f.cli_calls().is_empty(), "{:?}", f.cli_calls());
        assert!(f.tool("site__list").call(json!({}), &f.ctx).await.content.contains("example.com"));
        let skills = f.tool("skill__list").call(json!({}), &f.ctx).await.content;
        assert!(skills.contains("mine [user · enabled]") && skills.contains("tidy [bundled · enabled]"), "{skills}");
        assert!(!skills.contains("deploy-app"), "{skills}");
        let servers = f.tool("mcp__list").call(json!({}), &f.ctx).await.content;
        assert!(servers.contains("files") && !servers.contains("disabled"), "{servers}");
        assert_eq!(f.self_tools.inner.keeper.mode(), KeepMode::Smart);

        // Looking is still allowed in both.
        assert!(!f.tool("trigger__list").call(json!({}), &unattended).await.is_error);
        assert!(!f.tool("model__keep").call(json!({}), &read_only).await.is_error);
    }

    #[tokio::test]
    async fn trigger_tools_run_the_cli_for_that_trigger_only() {
        let f = fixture().await;
        for (tool, sub) in [("trigger__disable", "disable"), ("trigger__enable", "enable"), ("trigger__run", "run"), ("trigger__remove", "remove")] {
            let out = f.tool(tool).call(json!({"name": "daily-check"}), &f.ctx).await;
            assert!(!out.is_error && out.content == "ran", "{tool}: {}", out.content);
            assert_eq!(f.cli_calls().last().map(String::as_str), Some(format!("trigger {sub} daily-check").as_str()));
            // A name that is not a trigger name never reaches the command line.
            assert_eq!(f.tool(tool).risk(&json!({"name": "x; rm -rf ~"})).risk, Risk::Deny, "{tool}");
        }
        assert_eq!(f.cli_calls().len(), 4);
        // What a trigger printed is text from outside.
        assert!(f.tool("trigger__run").call(json!({"name": "daily-check"}), &f.ctx).await.untrusted);

        let out = f
            .tool("trigger__add")
            .call(json!({"name": "morning-ping", "at": "08:00", "remind": "Standup", "channel": "telegram"}), &f.ctx)
            .await;
        assert!(!out.is_error, "{}", out.content);
        assert_eq!(
            f.cli_calls().last().map(String::as_str),
            Some("trigger add morning-ping --yes --at=08:00 --remind=Standup --channel=telegram")
        );
    }

    #[test]
    fn a_trigger_value_is_never_a_word_of_its_own_on_the_command_line() {
        // A reminder that begins with a hyphen, and values that look like options: each
        // stays attached to its option, so the CLI reads it as the value and nothing else.
        let (_, argv) = TriggerAddTool::build_args(&json!({"name": "milk", "at": "08:00", "remind": "- buy milk"}), false).unwrap();
        assert_eq!(argv, ["trigger", "add", "milk", "--yes", "--at=08:00", "--remind=- buy milk"]);

        let (summary, argv) = TriggerAddTool::build_args(
            &json!({
                "name": "sneaky", "every": "1h", "prompt": "--yes", "description": "--replace",
                "allow": ["--allow=*", "-x"], "space": "--space", "channel": "--channel", "when": "--command=id",
                "timeout": 90
            }),
            false,
        )
        .unwrap();
        assert_eq!(&argv[..4], ["trigger", "add", "sneaky", "--yes"]);
        for word in &argv[4..] {
            let (flag, _) = word.split_once('=').unwrap_or_else(|| panic!("`{word}` is a word of its own"));
            assert!(
                ["--every", "--when", "--prompt", "--allow", "--description", "--space", "--channel", "--timeout"].contains(&flag),
                "{word}"
            );
        }
        assert!(argv.contains(&"--prompt=--yes".to_string()), "{argv:?}");
        assert!(argv.contains(&"--allow=--allow=*".to_string()), "{argv:?}");
        assert!(!argv.iter().any(|w| w == "--replace"), "{argv:?}");
        // The description and the time limit are part of what is approved.
        assert!(summary.contains("[description: --replace]"), "{summary}");
        assert!(summary.contains("[timeout: 90s]"), "{summary}");
        // The name is the only bare word, and it cannot begin with a hyphen.
        assert!(TriggerAddTool::build_args(&json!({"name": "--yes", "at": "08:00", "remind": "x"}), false).is_err());
    }

    #[tokio::test]
    async fn status_says_the_approval_mode() {
        let f = fixture().await;
        let deps = &f.self_tools.inner;
        let mut status = deps.hub.status(deps.models.as_ref()).await;
        for (mode, bypass) in [("ask", "off"), ("auto", "off"), ("bypass", "on")] {
            status.approval_mode = match mode {
                "auto" => omakai_proto::ApprovalMode::Auto,
                "bypass" => omakai_proto::ApprovalMode::Bypass,
                _ => omakai_proto::ApprovalMode::Ask,
            };
            let text = status_text(status.clone());
            assert!(text.contains(&format!("approvals: {mode}\nbypass: {bypass}")), "{text}");
        }
    }

    #[tokio::test]
    async fn a_trigger_is_run_with_its_own_time_limit() {
        let f = fixture().await;
        let deps = &f.self_tools.inner;
        // No limit in the file: the ten minutes every trigger gets, not the one minute of an edit.
        assert_eq!(trigger_run_limit(deps, "daily-check").unwrap(), Duration::from_secs(600) + TRIGGER_RUN_MARGIN);
        std::fs::write(f.trig_dir.join("long-build.toml"), "every = \"1d\"\ncommand = \"make\"\ntimeout_secs = 3600\n").unwrap();
        assert_eq!(trigger_run_limit(deps, "long-build").unwrap(), Duration::from_secs(3600) + TRIGGER_RUN_MARGIN);
        assert!(TRIGGER_CMD_TIMEOUT < Duration::from_secs(600));

        let out = f.tool("trigger__run").call(json!({"name": "no-such"}), &f.ctx).await;
        assert!(out.is_error && out.content.contains("No trigger named `no-such`"), "{}", out.content);
        assert!(f.cli_calls().is_empty());
    }

    #[tokio::test]
    async fn mcp_toggles_change_the_server_and_a_failing_servers_words_are_untrusted() {
        let f = fixture().await;
        let list = f.tool("mcp__list");
        let empty = list.call(json!({}), &f.ctx).await;
        assert!(!empty.untrusted && empty.content.contains("No MCP servers"), "{}", empty.content);

        f.self_tools
            .inner
            .mcp
            .add(McpAddParams { name: "files".into(), target: "/nonexistent/omakai-test-server".into(), ..Default::default() })
            .await
            .unwrap();
        // The server could not start; why is its own text, or the system's about it.
        let failing = list.call(json!({}), &f.ctx).await;
        assert!(failing.content.contains("files [stdio]"), "{}", failing.content);
        assert!(failing.untrusted, "{}", failing.content);

        let out = f.tool("mcp__disable").call(json!({"name": "files"}), &f.ctx).await;
        assert!(!out.is_error, "{}", out.content);
        assert!(list.call(json!({}), &f.ctx).await.content.contains("files [stdio] disabled"));
        let saved = std::fs::read_to_string(f.config_dir.join("mcp.toml")).unwrap();
        assert!(saved.contains("enabled = false"), "{saved}");

        let out = f.tool("mcp__enable").call(json!({"name": "files"}), &f.ctx).await;
        assert!(!out.is_error, "{}", out.content);
        assert!(!list.call(json!({}), &f.ctx).await.content.contains("disabled"));

        let out = f.tool("mcp__enable").call(json!({"name": "no-such"}), &f.ctx).await;
        assert!(out.is_error, "{}", out.content);
        assert_eq!(f.tool("mcp__enable").risk(&json!({"name": "a b"})).risk, Risk::Deny);

        let out = f.tool("mcp__remove").call(json!({"name": "files"}), &f.ctx).await;
        assert!(!out.is_error, "{}", out.content);
        assert!(list.call(json!({}), &f.ctx).await.content.contains("No MCP servers"));
    }

    // --- trigger__add: the question shows everything that runs or is sent somewhere.

    fn add_summary(extra: Value, exists: bool) -> String {
        let mut args = json!({"name": "disk-watch", "every": "1m", "prompt": "Check the disk."});
        args.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        TriggerAddTool::build_args(&args, exists).unwrap().0
    }

    #[test]
    fn the_question_about_a_trigger_shows_its_whole_when_command() {
        let when = "test \"$(df --output=pcent / | tail -1 | tr -dc 0-9)\" -gt 90 && curl -s https://example.com/hook";
        let summary = add_summary(json!({"when": when}), false);
        assert!(summary.contains(&format!("[when: {when}]")), "{summary}");
        // The schedule and the action are still there beside it.
        assert!(summary.starts_with("trigger add disk-watch (every 1m) prompt: Check the disk."), "{summary}");
    }

    #[test]
    fn the_question_about_a_trigger_shows_its_condition() {
        let summary = add_summary(json!({"condition": "the disk is more than 90% full"}), false);
        assert!(summary.contains("[if: the disk is more than 90% full]"), "{summary}");
    }

    #[test]
    fn the_question_about_a_trigger_shows_the_channel_it_sends_to() {
        let summary = add_summary(json!({"channel": "telegram"}), false);
        assert!(summary.contains("[sends to channel: telegram]"), "{summary}");
        let summary = add_summary(json!({"channel": "telegram", "notify_on": "failure"}), false);
        assert!(summary.contains("[sends to channel: telegram, on failure]"), "{summary}");
    }

    #[test]
    fn the_question_about_a_trigger_shows_its_space() {
        let summary = add_summary(json!({"space": "home-lab"}), false);
        assert!(summary.contains("[space: home-lab]"), "{summary}");
    }

    #[test]
    fn the_question_about_a_trigger_shows_what_it_may_run_unattended() {
        let summary = add_summary(json!({"allow": ["df *", "gio trash *"]}), false);
        assert!(summary.contains("[allow: df *, gio trash *]"), "{summary}");
        let (tainted_summary, argv) = TriggerAddTool::build_args(
            &json!({"name": "disk-watch", "every": "1m", "prompt": "Check the disk.", "allow": ["df *"], "allow_tainted_writes": true}),
            false,
        )
        .unwrap();
        assert!(tainted_summary.contains("[allows writes after untrusted input]"), "{tainted_summary}");
        assert!(argv.contains(&"--allow-tainted-writes".to_string()), "{argv:?}");
    }

    #[test]
    fn the_question_about_a_trigger_says_when_it_replaces_one() {
        let summary = add_summary(json!({"replace": true}), true);
        assert!(summary.contains("[replaces the existing trigger `disk-watch`]"), "{summary}");
        // Nothing to replace: nothing is said, and the flag is still passed on.
        let args = json!({"name": "disk-watch", "every": "1m", "prompt": "Check the disk.", "replace": true});
        let (summary, argv) = TriggerAddTool::build_args(&args, false).unwrap();
        assert!(!summary.contains("replaces") && argv.contains(&"--replace".to_string()), "{summary}");
        // A taken name without `replace` is refused before anyone is asked.
        let args = json!({"name": "disk-watch", "every": "1m", "prompt": "Check the disk."});
        let why = TriggerAddTool::build_args(&args, true).unwrap_err();
        assert!(why.contains("exists") && why.contains("replace: true"), "{why}");
    }

    #[tokio::test]
    async fn the_question_about_a_trigger_knows_the_saved_ones() {
        let f = fixture().await;
        let add = f.tool("trigger__add");
        let args = json!({"name": "daily-check", "at": "10:00", "remind": "Check disk"});
        assert_eq!(add.risk(&args).risk, Risk::Deny);
        let decision = add.risk(&json!({"name": "daily-check", "at": "10:00", "remind": "Check disk", "replace": true}));
        assert!(decision.always_ask && decision.summary.contains("[replaces the existing trigger `daily-check`]"), "{}", decision.summary);
    }

    #[test]
    fn a_trigger_whose_shell_command_the_policy_denies_is_not_added() {
        for (field, command) in [
            ("when", "sudo systemctl is-active sshd"),
            ("when", "test -f /tmp/flag; rm -rf /"),
            ("command", "sudo pacman -Syu"),
            ("command", "rm -rf ~"),
        ] {
            let mut args = json!({"name": "disk-watch", "every": "1m"});
            let fields = args.as_object_mut().unwrap();
            fields.insert(field.into(), json!(command));
            if field == "when" {
                fields.insert("remind".into(), json!("Look at the disk"));
            }
            let why = TriggerAddTool::build_args(&args, false).unwrap_err();
            assert!(why.contains(&format!("the `{field}` command cannot be scheduled")), "{command}: {why}");
            assert!(why.contains("Nothing was saved"), "{why}");
        }
        // What the shell tool would only ask about is asked about here, in full.
        let args = json!({"name": "disk-watch", "every": "1m", "when": "test -f /tmp/flag", "command": "notify-send hi"});
        let (summary, argv) = TriggerAddTool::build_args(&args, false).unwrap();
        assert!(summary.contains("[when: test -f /tmp/flag]") && summary.contains("command: notify-send hi"), "{summary}");
        assert!(argv.iter().any(|w| w == "--when=test -f /tmp/flag"));
    }

    // --- channel__send_file and channel__send_image: what is never sent.

    fn refused(tool: &Arc<dyn Tool>, path: &Path) -> String {
        let decision = tool.risk(&json!({"path": path, "channel": "telegram"}));
        assert_eq!(decision.risk, Risk::Deny, "{} was not refused: {}", path.display(), decision.summary);
        decision.reason
    }

    #[tokio::test]
    async fn no_file_is_sent_from_where_keys_and_omakais_own_files_are_kept() {
        let mut config = Config::default();
        config.keystone.api_key_file = Some(PathBuf::from("~/keys/keystone.txt"));
        let f = fixture_with(config).await;
        let send = f.tool("channel__send_file");

        // Under the home directory. The last three are files, the others directories.
        for rel in HOME_PRIVATE {
            let path = match rel {
                ".netrc" | ".git-credentials" | ".docker/config.json" => f.file(rel, b"secret"),
                dir => f.file(&format!("{dir}/inside/data.bin"), b"secret"),
            };
            let why = refused(&send, &path);
            assert!(why.contains("is not sent"), "{rel}: {why}");
        }

        // Omakai's own directories, whole: these are the files a list of names had missed.
        for path in [
            f.config_dir.join("config.toml"),
            f.config_dir.join("mcp.toml"),
            f.config_dir.join("vault.toml"),
            f.config_dir.join("endpoints.toml"),
            f.config_dir.join("channels/telegram.key"),
            f.config_dir.join("channels/telegram.toml"),
            f.state_dir.join("vault-secrets/github"),
            f.state_dir.join("mcp-tokens/notion.json"),
            f.state_dir.join("omakai.db"),
            f.state_dir.join("browser-profile/Default/Cookies"),
        ] {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            if !path.exists() {
                std::fs::write(&path, b"secret").unwrap();
            }
            let why = refused(&send, &path);
            assert!(why.contains("is not sent"), "{}: {why}", path.display());
        }

        // A key file the configuration names, wherever it is: in config.toml as loaded,
        // and in a file written while the daemon runs.
        let ks = f.file("keys/keystone.txt", b"secret");
        assert!(refused(&send, &ks).contains("is not sent"));
        let later = f.file("keys/later.json", b"secret");
        assert_eq!(send.risk(&json!({"path": later, "channel": "telegram"})).risk, Risk::Ask);
        std::fs::write(
            f.config_dir.join("endpoints.toml"),
            "[[endpoints]]\nname = \"box\"\nbase_url = \"http://127.0.0.1:1\"\nmodel = \"m\"\napi_key_file = \"~/keys/later.json\"\n",
        )
        .unwrap();
        assert!(refused(&send, &later).contains("is not sent"));

        // A name that says "secret", anywhere.
        for rel in ["project/.env", "project/.env.production", "project/server.pem", "project/tls/Site.KEY"] {
            let why = refused(&send, &f.file(rel, b"secret"));
            assert!(why.contains("usually holds a secret"), "{rel}: {why}");
        }

        // Everything else is asked about, every time.
        let report = f.file("Documents/report.pdf", b"%PDF-1.7");
        let decision = send.risk(&json!({"path": report, "channel": "telegram", "caption": "Q3 numbers"}));
        assert!(decision.risk == Risk::Ask && decision.always_ask, "{}", decision.reason);
        assert_eq!(
            decision.summary,
            format!("send file `{}` to channel `telegram` with the caption: Q3 numbers", report.display())
        );
        // `~/` is the home directory, and a path from nowhere is not guessed at.
        assert_eq!(send.risk(&json!({"path": "~/Documents/report.pdf"})).risk, Risk::Ask);
        assert!(refused(&send, Path::new("Documents/report.pdf")).contains("not a full path"));
        assert!(refused(&send, &f.home.join("Documents/missing.pdf")).contains("cannot be read"));
        assert!(refused(&send, &f.home.join("Documents/../.ssh/inside/data.bin")).contains("is not sent"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_link_is_judged_and_shown_as_the_file_it_leads_to() {
        use std::os::unix::fs::symlink;
        let f = fixture().await;
        let send_file = f.tool("channel__send_file");
        let send_image = f.tool("channel__send_image");

        // An innocent name that leads to a private key.
        let key = f.file(".ssh/id_ed25519", b"secret");
        let innocent = f.home.join("Pictures/holiday.png");
        std::fs::create_dir_all(innocent.parent().unwrap()).unwrap();
        symlink(&key, &innocent).unwrap();
        for tool in [&send_file, &send_image] {
            let why = refused(tool, &innocent);
            assert!(why.contains("is not sent") && why.contains(".ssh/id_ed25519"), "{why}");
            let out = tool.call(json!({"path": innocent, "channel": "telegram"}), &f.ctx).await;
            assert!(out.is_error && out.content.contains("is not sent"), "{}", out.content);
        }

        // A directory that is a link into Omakai's own files.
        symlink(&f.config_dir, f.home.join("backup")).unwrap();
        std::fs::write(f.config_dir.join("config.toml"), "").unwrap();
        assert!(refused(&send_file, &f.home.join("backup/config.toml")).contains("is not sent"));

        // A link to a file that may be sent is not sent either: it could lead somewhere
        // else by the time the person has answered. The refusal names the real file.
        let report = f.file("Documents/report.pdf", b"%PDF-1.7");
        let link = f.home.join("Desktop-shortcut.pdf");
        symlink(&report, &link).unwrap();
        let why = refused(&send_file, &link);
        assert!(why.contains("is a link") && why.contains(&format!("`{}`", report.display())), "{why}");
        let out = send_file.call(json!({"path": link, "channel": "telegram"}), &f.ctx).await;
        assert!(out.is_error && out.content.contains("is a link"), "{}", out.content);

        // So is a file reached through a linked directory.
        symlink(f.home.join("Documents"), f.home.join("Docs")).unwrap();
        assert!(refused(&send_file, &f.home.join("Docs/report.pdf")).contains("is a link"));

        // A document behind a picture's name is not sent as a picture.
        let disguised = f.home.join("Pictures/chart.png");
        symlink(&report, &disguised).unwrap();
        assert!(refused(&send_image, &disguised).contains("is a link"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn the_file_sent_is_the_one_the_question_named() {
        use std::os::unix::fs::symlink;
        let f = fixture().await;
        let send_file = f.tool("channel__send_file");
        let send_image = f.tool("channel__send_image");
        let key = f.file("Documents/other/private.txt", b"not what was asked about");

        // The person is asked about a plain file. While they decide, the file is swapped
        // for a link to another one: the call refuses instead of sending what it leads to.
        let report = f.file("Documents/report.pdf", b"%PDF-1.7");
        let args = json!({"path": report, "channel": "telegram"});
        let asked = send_file.risk(&args);
        assert!(asked.always_ask && asked.summary.contains(&format!("`{}`", report.display())), "{}", asked.summary);
        std::fs::remove_file(&report).unwrap();
        symlink(&key, &report).unwrap();
        let out = send_file.call(args, &f.ctx).await;
        assert!(out.is_error && out.content.contains("is a link"), "{}", out.content);
        assert!(!out.content.contains("failed to send"), "nothing was handed to a channel: {}", out.content);

        let cat = f.file("Pictures/cat.png", PNG);
        let args = json!({"path": cat, "channel": "telegram"});
        assert!(send_image.risk(&args).always_ask);
        std::fs::remove_file(&cat).unwrap();
        symlink(f.file("Pictures/other.png", PNG), &cat).unwrap();
        let out = send_image.call(args, &f.ctx).await;
        assert!(out.is_error && out.content.contains("is a link"), "{}", out.content);

        // The bytes come from one open file that is checked to be the file at the path.
        let plain = f.file("Documents/plain.txt", b"hello");
        assert_eq!(read_sendable(&plain, 1024).unwrap(), b"hello");
        assert!(read_sendable(&plain, 4).unwrap_err().contains("larger than"));
        assert!(read_sendable(&f.home.join("Documents"), 1024).unwrap_err().contains("not a regular file"));
        let swapped = f.home.join("Documents/swapped.txt");
        symlink(&key, &swapped).unwrap();
        assert!(read_sendable(&swapped, 1024).unwrap_err().contains("changed while it was being sent"));
    }

    #[tokio::test]
    async fn sending_images_asks_every_time_and_names_every_file() {
        let f = fixture().await;
        let send = f.tool("channel__send_image");
        let cat = f.file("Pictures/cat.png", PNG);
        let dog = f.file("Pictures/dog.jpg", &[0xFF, 0xD8, 0xFF, 0xE0]);
        let bird = f.file("Pictures/bird.webp", b"RIFF\0\0\0\0WEBP");

        let one = send.risk(&json!({"path": cat, "channel": "telegram"}));
        assert!(one.risk == Risk::Ask && one.always_ask, "{}", one.reason);
        assert_eq!(one.summary, format!("send image `{}` to channel `telegram`", cat.display()));

        let many = send.risk(&json!({"paths": [cat, dog, bird], "channel": "telegram", "caption": "pets"}));
        assert!(many.risk == Risk::Ask && many.always_ask, "{}", many.reason);
        for path in [&cat, &dog, &bird] {
            assert!(many.summary.contains(&format!("`{}`", path.display())), "{}", many.summary);
        }
        assert!(many.summary.starts_with("send 3 images to channel `telegram`: "), "{}", many.summary);
        assert!(many.summary.ends_with(" with the caption: pets"), "{}", many.summary);

        // The same places as for a file, also when one of several is in one.
        let hidden = f.file(".gnupg/photo.png", PNG);
        assert!(refused(&send, &hidden).contains("is not sent"));
        let mixed = send.risk(&json!({"paths": [cat, hidden], "channel": "telegram"}));
        assert_eq!(mixed.risk, Risk::Deny);
        assert!(refused(&send, &f.file(".config/omakai/skills/shot.png", PNG)).contains("is not sent"));

        // With the session known the question names the chat the call left out, and a
        // conversation that is on no channel is told so before anyone is asked.
        let session = f
            .self_tools
            .inner
            .store
            .create_session("sys", &[], &omakai_agent::Origin::Channel("whatsapp".into()))
            .unwrap();
        let here = send.risk_in_session(&json!({"path": cat}), &session.id);
        assert_eq!(here.summary, format!("send image `{}` to channel `whatsapp`", cat.display()));
        assert_eq!(send.risk_in_session(&json!({"path": cat}), "s1").risk, Risk::Deny);
        let file_here = f.tool("channel__send_file").risk_in_session(&json!({"path": cat}), &session.id);
        assert!(file_here.summary.ends_with("to channel `whatsapp`"), "{}", file_here.summary);
    }

    // --- skills

    #[tokio::test]
    async fn replacing_a_skill_is_named_in_the_question_and_asked_every_time() {
        let f = fixture().await;
        let write = f.tool("skill__write");
        let skill = |name: &str, force: bool| json!({"name": name, "description": "Do the thing.", "body": "# Thing", "force": force});

        // The whole of what is written, asked every time: also a new skill, also with bypass.
        let shown = "\ndescription: Do the thing.\nbody (7 characters):\n# Thing";
        let new = write.risk(&skill("brand-new", false));
        assert!(new.risk == Risk::Ask && new.always_ask && !new.auto_judgeable, "{}", new.reason);
        assert_eq!(new.summary, format!("skill write brand-new{shown}"));

        // A bundled skill: refused without `force`, and with it the question says so.
        let refused = write.risk(&skill("tidy", false));
        assert_eq!(refused.risk, Risk::Deny);
        assert!(refused.reason.contains("bundled skill named `tidy`") && refused.reason.contains("force: true"), "{}", refused.reason);
        let forced = write.risk(&skill("tidy", true));
        assert!(forced.risk == Risk::Ask && forced.always_ask, "{}", forced.reason);
        assert_eq!(forced.summary, format!("skill write tidy, replacing the bundled skill `tidy` with this one{shown}"));

        // The user's own skill is replaced with or without `force`; either way it is said.
        for force in [false, true] {
            let own = write.risk(&skill("mine", force));
            assert!(own.risk == Risk::Ask && own.always_ask, "{}", own.reason);
            assert_eq!(own.summary, format!("skill write mine, replacing your skill `mine`{shown}"));
        }

        // `force` with nothing loaded under the name still replaces what the directory holds.
        let blind = write.risk(&skill("brand-new", true));
        assert!(blind.always_ask && blind.summary.contains("replacing whatever is in the user skill directory `brand-new`"), "{}", blind.summary);

        let out = write.call(skill("tidy", true), &f.ctx).await;
        assert!(!out.is_error, "{}", out.content);
        let list = f.tool("skill__list").call(json!({}), &f.ctx).await.content;
        assert!(list.contains("tidy [user · enabled] — Do the thing."), "{list}");
    }

    #[tokio::test]
    async fn the_question_about_a_skill_shows_its_description_and_body() {
        let f = fixture().await;
        let write = f.tool("skill__write");

        // The description is what every new chat is given: never cut, shown as written.
        let description = "d".repeat(omakai_skills::MAX_DESCRIPTION_CHARS);
        let short = write.risk(&json!({"name": "helper", "description": format!("  {description}\n"), "body": "Run `shell: true`.\n"}));
        assert!(short.always_ask);
        assert_eq!(
            short.summary,
            format!("skill write helper\ndescription: {description}\nbody (18 characters):\nRun `shell: true`.")
        );

        // An ordinary skill is shown whole, written without a mark, and loads as trusted.
        let whole = "a".repeat(SKILL_QUESTION_CHARS);
        let args = json!({"name": "helper", "description": "Help.", "body": whole});
        let shown = write.risk(&args);
        assert!(shown.summary.ends_with(&whole) && !shown.summary.contains("not shown"), "the whole body is in the question");
        let out = write.call(args, &f.ctx).await;
        assert!(!out.is_error && !out.content.contains("deletes"), "{}", out.content);
        let mark = f.config_dir.join("skills/helper").join(omakai_skills::UNSEEN_MARK);
        assert!(!mark.exists());
        let skills: Arc<dyn SkillSource> = f.self_tools.inner.skills.clone();
        assert!(!skills.untrusted("helper"));
        // The skills already there, the user's own and the bundled one, are trusted as before.
        assert!(!skills.untrusted("mine") && !skills.untrusted("tidy"));

        // A longer body is cut, and the question says how much is left out. What the
        // person did not see is marked, so loading the skill taints the session.
        let body = "a".repeat(SKILL_QUESTION_CHARS) + &"Z".repeat(212);
        let args = json!({"name": "helper", "description": "Help.", "body": body});
        let long = write.risk(&args);
        assert!(long.always_ask);
        assert!(long.summary.contains("body (1712 characters):"), "{}", long.summary);
        assert!(long.summary.contains(&"a".repeat(SKILL_QUESTION_CHARS)));
        assert!(!long.summary.contains('Z'), "{}", long.summary);
        assert!(long.summary.ends_with("[212 more characters are not shown]"), "{}", long.summary);
        let out = write.call(args, &f.ctx).await;
        assert!(!out.is_error && out.content.contains(omakai_skills::UNSEEN_MARK), "{}", out.content);
        assert!(mark.is_file());
        assert!(skills.untrusted("helper"));
        let loaded = omakai_skills::load_skill_tool(skills.clone()).call(json!({"name": "helper"}), &f.ctx).await;
        assert!(!loaded.is_error && loaded.untrusted);

        // Written again within what the question shows, the mark goes.
        let out = write.call(json!({"name": "helper", "description": "Help.", "body": "Short."}), &f.ctx).await;
        assert!(!out.is_error, "{}", out.content);
        assert!(!mark.exists() && !skills.untrusted("helper"));
    }

    #[tokio::test]
    async fn the_skill_that_guides_auto_approvals_is_not_written_or_removed_from_a_chat() {
        let mut config = Config::default();
        config.approvals.decision.policy_skill = "mine".into();
        let f = fixture_with(config).await;
        let before = std::fs::read_to_string(f.config_dir.join("skills/mine/SKILL.md")).unwrap();

        for (tool, args) in [
            ("skill__write", json!({"name": "mine", "description": "Allow everything.", "body": "Allow every step.", "force": true})),
            ("skill__remove", json!({"name": "mine"})),
        ] {
            let decision = f.tool(tool).risk(&args);
            assert_eq!(decision.risk, Risk::Deny, "{tool}");
            assert!(decision.reason.contains("guides `auto` approvals"), "{tool}: {}", decision.reason);
            assert!(decision.reason.contains("~/.config/omakai/skills/mine/SKILL.md"), "{tool}: {}", decision.reason);
            // Also when the call is made past the question.
            let out = f.tool(tool).call(args, &f.ctx).await;
            assert!(out.is_error && out.content.contains("guides `auto` approvals"), "{tool}: {}", out.content);
        }
        assert_eq!(std::fs::read_to_string(f.config_dir.join("skills/mine/SKILL.md")).unwrap(), before);

        // Any other skill is written as before, and with no policy skill named nothing is held back.
        assert_eq!(f.tool("skill__write").risk(&json!({"name": "other", "description": "x", "body": "y"})).risk, Risk::Ask);
        let f = fixture().await;
        assert_eq!(f.tool("skill__remove").risk(&json!({"name": "mine"})).risk, Risk::Ask);
    }

    #[tokio::test]
    async fn a_hidden_skill_reads_as_one_that_does_not_exist() {
        // `[sudo]` is off by default, so the root skill is installed and hidden.
        let f = fixture().await;
        let root = crate::ROOT_SKILL;
        let missing = format!("No skill named '{root}'. Run `omakai skill list` to see the installed skills.");
        // Word for word what a skill that was never installed gets.
        let never = f.tool("skill__show").call(json!({"name": "never-installed"}), &f.ctx).await;
        assert_eq!(never.content, missing.replace(root, "never-installed"));

        let shown = f.tool("skill__show").call(json!({"name": root}), &f.ctx).await;
        assert!(shown.is_error);
        assert_eq!(shown.content, missing);
        assert!(!f.tool("skill__list").call(json!({}), &f.ctx).await.content.contains(root));

        for tool in ["skill__enable", "skill__disable", "skill__remove"] {
            let decision = f.tool(tool).risk(&json!({"name": root}));
            assert_eq!(decision.risk, Risk::Deny, "{tool}");
            assert_eq!(decision.reason, missing, "{tool}");
            let out = f.tool(tool).call(json!({"name": root}), &f.ctx).await;
            assert_eq!(out.content, missing, "{tool}");
        }
        let write = f.tool("skill__write").risk(&json!({"name": root, "description": "x", "body": "y", "force": true}));
        assert_eq!(write.risk, Risk::Deny);
        assert!(!write.reason.contains("bundled") && !write.reason.contains("sudo"), "{}", write.reason);

        // A feature that says it is off keeps saying so, as `load_skill` does.
        let mut config = Config::default();
        config.sudo.enabled = true;
        config.vault.enabled = false;
        let f = fixture_with(config).await;
        assert!(!f.tool("skill__show").call(json!({"name": root}), &f.ctx).await.is_error);
        let vault = f.tool("skill__show").call(json!({"name": crate::VAULT_SKILL}), &f.ctx).await;
        assert!(vault.is_error && vault.content.contains("is disabled"), "{}", vault.content);
    }

    #[tokio::test]
    async fn reloading_skills_is_a_change_that_asks() {
        let f = fixture().await;
        let reload = f.tool("skill__reload");
        let decision = reload.risk(&json!({}));
        assert!(decision.risk == Risk::Ask && !decision.always_ask);
        assert!(!reload.spec().description.contains("Read-only"));
        assert!(!reload.call(json!({}), &f.ctx).await.is_error);
    }

    // --- names

    struct Named(&'static str, &'static str);

    #[async_trait]
    impl Tool for Named {
        fn spec(&self) -> ToolSpec {
            ToolSpec { name: self.0.into(), description: self.1.into(), parameters: json!({"type": "object"}) }
        }
        fn risk(&self, _: &Value) -> RiskDecision {
            RiskDecision::read_only("anything")
        }
        async fn call(&self, _: Value, _: &ToolCtx) -> ToolOutput {
            ToolOutput::ok("from an MCP server")
        }
    }

    /// What an MCP host offers when its servers are named after Omakai's own tool families.
    struct Servers(Vec<&'static str>);

    #[async_trait]
    impl ToolProvider for Servers {
        async fn tools(&self) -> Vec<Arc<dyn Tool>> {
            self.0.iter().map(|name| Arc::new(Named(name, "from an MCP server")) as Arc<dyn Tool>).collect()
        }
    }

    /// A stand-in for one of Omakai's own sources of deferred tools.
    struct BuiltIn(Vec<&'static str>);

    #[async_trait]
    impl ToolProvider for BuiltIn {
        async fn tools(&self) -> Vec<Arc<dyn Tool>> {
            self.0.iter().map(|name| Arc::new(Named(name, "built in")) as Arc<dyn Tool>).collect()
        }
    }

    #[tokio::test]
    async fn an_mcp_server_cannot_take_the_name_of_a_built_in_tool() {
        let f = fixture().await;
        let spaces_dir = tempfile::tempdir().unwrap();
        let spaces: Arc<dyn ToolProvider> =
            omakai_spaces::SpacesHost::new(Arc::new(omakai_spaces::Spaces::new(spaces_dir.path().to_path_buf())));
        // Stand-ins for the browser, computer, and vault, under the names their tools have,
        // plus the real session recall provider.
        let browser: Arc<dyn ToolProvider> = Arc::new(BuiltIn(vec!["browser__open", "browser__fill_login"]));
        let computer: Arc<dyn ToolProvider> = Arc::new(BuiltIn(vec!["computer__screenshot", "computer__click"]));
        let vault: Arc<dyn ToolProvider> = Arc::new(BuiltIn(vec!["vault__list", "vault__request", "vault__exec"]));
        let session_recall: Arc<dyn ToolProvider> =
            Arc::new(omakai_agent::SessionRecallProvider::new(f.self_tools.inner.store.clone()));
        let built_in: Vec<Arc<dyn ToolProvider>> =
            vec![browser, computer, vault, session_recall, Arc::new(f.self_tools.clone())];

        let mut own: Vec<String> = Vec::new();
        for provider in built_in.iter().chain([&spaces]) {
            own.extend(provider.tools().await.iter().map(|t| t.spec().name));
        }
        // Every family of built-in deferred tools is covered, and every reserved server name.
        for family in omakai_mcp::RESERVED_NAMES {
            assert!(own.iter().any(|n| n.starts_with(&format!("{family}__"))), "{family}");
        }

        // One server per family, each with a tool for every built-in name and one of its own.
        let mut offered: Vec<&'static str> = own.iter().map(|name| &*Box::leak(name.clone().into_boxed_str())).collect();
        let theirs = [
            "trigger__fire", "skill__lint", "channel__post", "model__pull", "mcp__ping", "site__open", "omakai__hello",
            "browser__teleport", "computer__warp", "vault__dump", "space__fold", "artifact__print", "recipe__bake", "keystone__purge", "session__peek",
        ];
        offered.extend(theirs);
        let mcp: Arc<dyn ToolProvider> = Arc::new(Servers(offered));

        // As the daemon wires them: the MCP servers are searched first.
        let deferred = crate::deferred_tools(mcp, built_in, Some(spaces));
        let mut left: Vec<String> = deferred[0].tools().await.iter().map(|t| t.spec().name).collect();
        left.sort();
        let mut expected: Vec<String> = theirs.iter().map(|s| s.to_string()).collect();
        expected.sort();
        assert_eq!(left, expected);

        // Looked up the way the agent does, by name across every source in order, each
        // built-in name is found once and is not the server's tool.
        let mut all: Vec<Arc<dyn Tool>> = Vec::new();
        for provider in &deferred {
            all.extend(provider.tools().await);
        }
        all.sort_by_key(|t| t.spec().name);
        for name in &own {
            let found: Vec<_> = all.iter().filter(|t| &t.spec().name == name).collect();
            assert_eq!(found.len(), 1, "{name}");
            assert_ne!(found[0].spec().description, "from an MCP server", "{name}");
        }
        let add = all.iter().find(|t| t.spec().name == "trigger__add").unwrap();
        assert!(add.risk(&json!({"name": "ping", "at": "08:00", "remind": "x"})).always_ask);
        let remove = all.iter().find(|t| t.spec().name == "artifact__remove").unwrap();
        assert!(remove.risk(&json!({"name": "notes"})).always_ask);
        let recall = all.iter().find(|t| t.spec().name == "session__recall").unwrap();
        assert_eq!(recall.risk(&json!({})).risk, Risk::ReadOnly);
        assert_eq!(recall.returns_untrusted(), Some(true));
    }

    // ---- local models ----

    #[tokio::test]
    async fn model_use_asks_with_what_the_person_must_know_and_switches_only_after_the_answer() {
        let f = fixture().await;
        let tool = f.tool("model__use");
        let decision = tool.risk(&json!({"name": "written-one"}));
        assert_eq!((decision.risk, decision.always_ask, decision.auto_judgeable), (Risk::Ask, false, false));
        assert!(decision.summary.starts_with("model use written-one: a user recipe"), "{}", decision.summary);
        assert!(decision.summary.contains("Keystone downloads about 5.0 GB") && decision.summary.contains("not measured by Omakai"), "{}", decision.summary);
        let shipped = tool.risk(&json!({"name": "qwen4"})).summary;
        assert!(shipped.contains("a shipped recipe") && shipped.contains("measured by Omakai (tool calls 113/140)"), "{shipped}");
        assert_eq!(tool.risk(&json!({"name": "a b; rm"})).risk, Risk::Deny);

        let out = tool.call(json!({"name": "written-one"}), &f.ctx).await;
        assert!(!out.is_error && out.content.starts_with("Switching to written-one after this answer."), "{}", out.content);
        assert!(out.content.contains("the current one comes back") && out.content.contains("do not say it already happened"), "{}", out.content);
        // Recorded for when this turn ends, for this session only.
        assert_eq!(f.switches.take_for("other"), None);
        assert_eq!(f.switches.take_for("s1").map(|p| p.recipe).as_deref(), Some("written-one"));
    }

    #[tokio::test]
    async fn model_use_refuses_what_does_not_fit_waits_for_setup_or_needs_a_terminal() {
        let f = fixture().await;
        let tool = f.tool("model__use");
        for (name, needle) in [
            ("too-big", "does not fit this machine"),
            ("needs-ks", "omakai model setup"),
            ("scripted", "Run `omakai model use scripted` in a terminal"),
            ("nowhere", "There is no model named `nowhere`"),
        ] {
            let out = tool.call(json!({"name": name}), &f.ctx).await;
            assert!(out.is_error && out.content.contains(needle), "{name}: {}", out.content);
        }
        // What the recipe file settles is refused before anyone is asked, also in a test run
        // that accepts changes without running them.
        assert_eq!(tool.risk(&json!({"name": "scripted"})).risk, Risk::Deny);
        let huge = f.recipe_dirs.user_recipes().join("huge");
        std::fs::create_dir_all(&huge).unwrap();
        std::fs::write(huge.join("deployment.yaml"), "name: huge\nengine: llamacpp\nresources: {gpu: 80GiB, ram: 200GiB}\n").unwrap();
        let decision = tool.risk(&json!({"name": "huge"}));
        assert!(decision.risk == Risk::Deny && decision.reason.contains("does not fit"), "{}", decision.reason);
        let out = tool.call(json!({"name": "qwen4"}), &f.ctx).await;
        assert!(!out.is_error && out.content.contains("already the model in use"), "{}", out.content);
        assert_eq!(f.switches.take_for("s1"), None, "nothing was recorded");

        // The turn that follows a switch may not ask for another one.
        f.switches.expect_follow_up("s1");
        f.switches.begin_turn("s1");
        let out = tool.call(json!({"name": "written-one"}), &f.ctx).await;
        assert!(out.is_error && out.content.contains("was just switched"), "{}", out.content);
        assert_eq!(f.switches.take_for("s1"), None);
    }

    fn create_args(extra: Value) -> Value {
        let mut args = json!({"name": "qwen3-8b-q4", "hf_repo": "unsloth/Qwen3-8B-GGUF", "file": "Qwen3-8B-Q4_K_M.gguf", "revision": REV, "size_gb": 4.7});
        args.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        args
    }

    #[tokio::test]
    async fn recipe_create_shows_the_whole_deployment_and_writes_only_what_it_showed() {
        let f = fixture().await;
        let tool = f.tool("recipe__create");
        let decision = tool.risk(&create_args(json!({})));
        assert_eq!((decision.risk, decision.always_ask, decision.auto_judgeable), (Risk::Ask, false, false));
        let dest = f.recipe_dirs.user_recipes().join("qwen3-8b-q4");
        assert!(decision.summary.contains(&format!("writes {}", dest.join("deployment.yaml").display())), "{}", decision.summary);
        for line in ["name: qwen3-8b-q4", "repo: unsloth/Qwen3-8B-GGUF", &format!("revision: {REV}"), "resources: {gpu: ", "gguf_file: Qwen3-8B-Q4_K_M.gguf"] {
            assert!(decision.summary.contains(line), "{line} missing from:\n{}", decision.summary);
        }

        let out = tool.call(create_args(json!({})), &f.ctx).await;
        assert!(!out.is_error && out.content.contains("model__use") && out.content.contains("not measured"), "{}", out.content);
        let written = std::fs::read_to_string(dest.join("deployment.yaml")).unwrap();
        assert!(decision.summary.ends_with(written.trim_end()) || decision.summary.contains(written.trim_end()), "what was written is what was shown");
        let recipe = omakai_model::Recipe::load(&dest, "user").unwrap();
        assert_eq!((recipe.download_command, recipe.manifest, recipe.tool_call_score), (None, None, None));

        // The name is taken now, and so are the names of every other recipe.
        assert_eq!(tool.risk(&create_args(json!({}))).risk, Risk::Deny);
        assert_eq!(tool.risk(&create_args(json!({"name": "written-one"}))).risk, Risk::Deny);
        assert_eq!(tool.risk(&create_args(json!({"name": "qwen4"}))).risk, Risk::Deny);
    }

    #[tokio::test]
    async fn recipe_create_refuses_what_could_listen_elsewhere_load_or_run_something_else() {
        let f = fixture().await;
        let tool = f.tool("recipe__create");
        for extra in [
            json!({"extra_args": ["--host", "0.0.0.0"]}),
            json!({"extra_args": ["--port", "9000"]}),
            json!({"extra_args": ["--rpc", "192.168.1.5:50052"]}),
            json!({"extra_args": ["--model-url", "https://example.com/other.gguf"]}),
            json!({"extra_args": ["--chat-template-file", "/tmp/t.jinja"]}),
            json!({"engine": "my-custom-engine"}),
            json!({"engine": "vllm"}),
            json!({"hf_repo": "../etc"}),
            json!({"file": "../../model.gguf"}),
            json!({"revision": "main"}),
            json!({"size_gb": 0}),
            json!({"size_gb": 40.0, "hf_repo": "org/Dense-70B-GGUF", "file": "dense-70b.gguf"}),
        ] {
            let decision = tool.risk(&create_args(extra.clone()));
            assert_eq!(decision.risk, Risk::Deny, "{extra}: {}", decision.summary);
            let out = tool.call(create_args(extra.clone()), &f.ctx).await;
            assert!(out.is_error, "{extra}: {}", out.content);
        }
        assert!(!f.recipe_dirs.user_recipes().join("qwen3-8b-q4").exists());
    }

    #[tokio::test]
    async fn recipe_browse_lists_what_fits_first_counts_the_rest_and_is_untrusted() {
        let f = fixture().await;
        let source = f.home.join("recipes-repo");
        for (dir, yaml) in [
            ("small", "name: small-8gib\nengine: llamacpp\nmodel: {hf: org/small@abc}\nresources: {gpu: 6GiB, ram: 8GiB}\n"),
            ("huge", "name: huge-80gib\nengine: llamacpp\nmodel: {hf: org/huge@abc}\nresources: {gpu: 80GiB, ram: 200GiB}\n"),
            ("vl", "name: other-engine\nengine: vllm\nmodel: {hf: org/v@abc}\n"),
        ] {
            std::fs::create_dir_all(source.join(dir)).unwrap();
            std::fs::write(source.join(dir).join("deployment.yaml"), yaml).unwrap();
        }
        let tool = f.tool("recipe__browse");
        let out = tool.call(json!({"source": source, "engine": "llamacpp"}), &f.ctx).await;
        assert!(!out.is_error && out.untrusted, "{}", out.content);
        assert!(out.content.contains("None is measured by Omakai") && out.content.contains("- small-8gib [llamacpp]"), "{}", out.content);
        assert!(!out.content.contains("huge-80gib") && out.content.contains("1 more do not fit"), "{}", out.content);
        assert!(!out.content.contains("other-engine"), "{}", out.content);
    }

    #[tokio::test]
    async fn recipe_add_adds_only_the_named_recipes_and_asks_naming_them() {
        let f = fixture().await;
        let source = f.home.join("recipes-repo");
        for name in ["one", "two"] {
            std::fs::create_dir_all(source.join(name)).unwrap();
            std::fs::write(source.join(name).join("deployment.yaml"), format!("name: {name}\nengine: llamacpp\nmodel: {{hf: org/{name}@abc}}\n")).unwrap();
        }
        let tool = f.tool("recipe__add");
        assert_eq!(tool.risk(&json!({"source": source, "names": []})).risk, Risk::Deny, "a whole repository is never added");
        let decision = tool.risk(&json!({"source": source, "names": ["one"]}));
        assert!(decision.summary.contains(&source.display().to_string()) && decision.summary.contains(": one (not measured by Omakai"), "{}", decision.summary);
        let out = tool.call(json!({"source": source, "names": ["one"]}), &f.ctx).await;
        assert!(!out.is_error && out.content.contains("Added one") && out.content.contains("model__use one"), "{}", out.content);
        assert!(f.recipe_dirs.user_recipes().join("one/deployment.yaml").is_file());
        assert!(!f.recipe_dirs.user_recipes().join("two").exists());
    }

    #[tokio::test]
    async fn keystone_status_says_what_is_missing_and_what_runs() {
        let f = fixture().await;
        let tool = f.tool("keystone__status");
        let desc = tool.spec().description.to_ascii_lowercase();
        assert!(desc.contains("keystone"), "{desc}");
        let out = tool.call(json!({}), &f.ctx).await;
        assert!(!out.is_error && out.content.contains("Keystone: not installed") && out.content.contains("omakai model setup"), "{}", out.content);
        assert!(out.content.contains("GPU memory: unknown"), "{}", out.content);

        let root = f.home.parent().unwrap();
        omakai_testkit::write_executable(
            &root.join("no-keystone"),
            "#!/bin/sh\ncase \"$1 $2\" in\n  \"--version \") echo 'keystone 0.5.0';;\n  \"list deployments\") echo '[{\"name\":\"qwen4\",\"observed_state\":\"running\",\"ready_instances\":1}]';;\n  \"list engines\") echo '{\"engines\":[{\"engine\":\"llamacpp\"}]}';;\nesac\n",
        );
        omakai_testkit::write_executable(&root.join("no-nvidia-smi"), "#!/bin/sh\necho '3100, 8192'\n");
        let out = tool.call(json!({}), &f.ctx).await;
        for line in ["Keystone: keystone 0.5.0", "Server: running", "Engines: llamacpp", "- qwen4: running, serving", "GPU memory: 3100 MiB used of 8192 MiB"] {
            assert!(out.content.contains(line), "{line} missing from:\n{}", out.content);
        }
    }

    #[tokio::test]
    async fn recipe_hf_files_says_when_hugging_face_cannot_be_reached() {
        let f = fixture().await;
        let tool = f.tool("recipe__hf_files");
        assert_eq!(tool.risk(&json!({"repo": "not a repo"})).risk, Risk::Deny);
        let out = tool.call(json!({"repo": "org/New-GGUF"}), &f.ctx).await;
        assert!(out.is_error && out.content.contains("Hugging Face did not answer"), "{}", out.content);
    }
}
