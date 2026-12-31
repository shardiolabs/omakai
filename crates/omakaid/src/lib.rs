//! `omakaid`: the per-user Omakai daemon. It owns no behaviour of its own; it serves the
//! protocol in `omakai-proto` over a unix socket and routes each call to the crate that does the work.

mod hub;
pub mod keeper;
mod local_models;
mod self_tools;
mod server;
mod switch;

pub use hub::{DesktopControlState, Hub};
pub use server::{Daemon, Parts};

use anyhow::{Context, Result};
use omakai_core::{Config, ModelManager, SkillMeta, SkillSource, paths};
use std::sync::Arc;

/// The bundled skill that is only offered while `[browser] enabled = true`.
pub(crate) const BROWSER_SKILL: &str = "browser-navigation";

/// The bundled skill that is only offered while `[computer] enabled = true`.
pub(crate) const COMPUTER_SKILL: &str = "computer-use";

/// The bundled skill that is only offered while `[vault] enabled = true`.
pub(crate) const VAULT_SKILL: &str = "vault";

/// The bundled skill that is only offered while `[spaces] tools = true`.
pub(crate) const SPACES_SKILL: &str = "spaces";

/// The bundled skill that is only offered while `[sudo] enabled = true`.
pub(crate) const ROOT_SKILL: &str = "root-commands";

/// The bundled skill that is only offered while `[subagents] enabled = true`.
pub(crate) const SUBAGENTS_SKILL: &str = "sub-agents";

/// A bundled skill left out because its feature is turned off in the configuration.
pub(crate) struct Hidden {
    pub(crate) name: &'static str,
    /// Whether loading it says it is disabled, rather than that it does not exist.
    says_disabled: bool,
}

impl Hidden {
    /// What anything that is asked for this skill by name answers, so `load_skill` and
    /// the skill tools cannot disagree about whether it exists.
    pub(crate) fn refusal(&self) -> String {
        let name = self.name;
        if self.says_disabled {
            format!("Skill `{name}` is disabled. Enable it in ~/.config/omakai/config.toml and restart omakaid.")
        } else {
            format!("No skill named '{name}'. Run `omakai skill list` to see the installed skills.")
        }
    }
}

/// The skills that belong to a feature this configuration has turned off. The model's
/// skill source and `omakai skill list` both leave these out, so the two cannot disagree.
pub(crate) fn hidden_skills(config: &Config) -> Vec<Hidden> {
    let mut hidden = Vec::new();
    if !config.browser.enabled {
        hidden.push(Hidden { name: BROWSER_SKILL, says_disabled: false });
    }
    if !config.computer.enabled {
        hidden.push(Hidden { name: COMPUTER_SKILL, says_disabled: true });
    }
    if !config.vault.enabled {
        hidden.push(Hidden { name: VAULT_SKILL, says_disabled: true });
    }
    if !config.spaces.tools {
        hidden.push(Hidden { name: SPACES_SKILL, says_disabled: true });
    }
    // With all of root open the skill's "only these three" is untrue; the instructions say
    // what holds there instead. The narrow `omakai-root` helper is also Omarchy-only.
    if !config.sudo.enabled
        || config.sudo.all
        || config.system.profile == omakai_core::SystemProfileSetting::Generic
    {
        // Reads as a skill that does not exist: the model is not told root could be had.
        hidden.push(Hidden { name: ROOT_SKILL, says_disabled: false });
    }
    if !config.subagents.enabled {
        hidden.push(Hidden { name: SUBAGENTS_SKILL, says_disabled: true });
    }
    hidden
}

/// Hides feature-gated skills (`browser-navigation` while `[browser] enabled = false`,
/// `computer-use` while `[computer] enabled = false`, `vault` while `[vault] enabled = false`,
/// `spaces` while `[spaces] tools = false`, `root-commands` while `[sudo] enabled = false`,
/// `sub-agents` while `[subagents] enabled = false`) so a disabled feature adds nothing to the fixed
/// system prompt or skill index and the default prompt cache stays unchanged.
struct FilteredSkills {
    inner: Arc<dyn SkillSource>,
    hidden: Vec<Hidden>,
}

impl FilteredSkills {
    fn hidden(&self, name: &str) -> Option<&Hidden> {
        self.hidden.iter().find(|h| h.name == name)
    }
}

impl SkillSource for FilteredSkills {
    fn index(&self) -> Vec<SkillMeta> {
        self.inner.index().into_iter().filter(|s| self.hidden(&s.name).is_none()).collect()
    }

    fn load(&self, name: &str) -> Result<String> {
        if let Some(hidden) = self.hidden(name) {
            anyhow::bail!(hidden.refusal());
        }
        self.inner.load(name)
    }

    fn reload(&self) -> Result<()> {
        self.inner.reload()
    }

    fn is_disabled(&self, name: &str) -> bool {
        // A hidden skill is reported as missing, not as one the user could enable.
        self.hidden(name).is_none() && self.inner.is_disabled(name)
    }

    fn refresh_if_changed(&self) -> Result<bool> {
        self.inner.refresh_if_changed()
    }

    fn approval_policy(&self, name: &str) -> Option<String> {
        if self.hidden(name).is_some() {
            return None;
        }
        self.inner.approval_policy(name)
    }

    fn untrusted(&self, name: &str) -> bool {
        self.inner.untrusted(name)
    }

    fn refusal(&self, name: &str) -> Option<String> {
        // Only a skill that says it is disabled: one that must read as missing is left
        // to `load_skill`'s answer for an unknown name, so the two cannot be told apart.
        self.hidden(name).filter(|h| h.says_disabled).map(Hidden::refusal)
    }
}

/// Marks compiled-in Rust deferred tools (`browser__*`, `computer__*`, `recall__*`, etc.) as
/// having trusted static schemas (`schema_is_untrusted() == false`), while keeping their runtime
/// `returns_untrusted()` behavior intact when called.
struct TrustedSchemaTool(Arc<dyn omakai_core::Tool>);

#[async_trait::async_trait]
impl omakai_core::Tool for TrustedSchemaTool {
    fn spec(&self) -> omakai_core::ToolSpec {
        self.0.spec()
    }
    fn risk(&self, args: &serde_json::Value) -> omakai_core::RiskDecision {
        self.0.risk(args)
    }
    fn risk_in_session(&self, args: &serde_json::Value, session: &str) -> omakai_core::RiskDecision {
        self.0.risk_in_session(args, session)
    }
    async fn call(&self, args: serde_json::Value, ctx: &omakai_core::ToolCtx) -> omakai_core::ToolOutput {
        self.0.call(args, ctx).await
    }
    fn returns_untrusted(&self) -> Option<bool> {
        self.0.returns_untrusted()
    }
    fn schema_is_untrusted(&self) -> bool {
        false
    }
    fn reports_after_stop(&self) -> bool {
        self.0.reports_after_stop()
    }
}

struct TrustedSchemaProvider(Arc<dyn omakai_core::ToolProvider>);

#[async_trait::async_trait]
impl omakai_core::ToolProvider for TrustedSchemaProvider {
    async fn tools(&self) -> Vec<Arc<dyn omakai_core::Tool>> {
        self.0
            .tools()
            .await
            .into_iter()
            .map(|t| Arc::new(TrustedSchemaTool(t)) as Arc<dyn omakai_core::Tool>)
            .collect()
    }
}

/// The sources of deferred tools, in the order they are searched: the MCP servers, then
/// Omakai's own (`built_in`: the browser, desktop control, the vault, session recall, the
/// self tools; `spaces` when its tools are on). The MCP host goes through `Shadowed` with
/// every built-in source, so no server's tool can take the name of a built-in one, whatever
/// the order here.
fn deferred_tools(
    mcp: Arc<dyn omakai_core::ToolProvider>,
    built_in: Vec<Arc<dyn omakai_core::ToolProvider>>,
    spaces: Option<Arc<dyn omakai_core::ToolProvider>>,
) -> Vec<Arc<dyn omakai_core::ToolProvider>> {
    let own: Vec<Arc<dyn omakai_core::ToolProvider>> = built_in
        .into_iter()
        .chain(spaces)
        .map(|p| Arc::new(TrustedSchemaProvider(p)) as Arc<dyn omakai_core::ToolProvider>)
        .collect();
    let mut deferred: Vec<Arc<dyn omakai_core::ToolProvider>> = vec![Arc::new(self_tools::Shadowed::new(mcp, own.clone()))];
    deferred.extend(own);
    deferred
}

/// After an update from a version that kept no origins, every session reads as the
/// desktop's. A channel's current conversation is still named in its session file, which
/// only the daemon writes: give those sessions their channel, so `omakai -c` does not
/// continue one while the channel is still using it.
fn adopt_channel_sessions(store: &omakai_agent::Store) {
    let Ok(entries) = std::fs::read_dir(paths::state_dir().join("channels")) else { return };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().is_none_or(|e| e != "session") {
            continue;
        }
        let (Some(name), Ok(id)) = (path.file_stem().and_then(|s| s.to_str()), std::fs::read_to_string(&path)) else { continue };
        if let Err(e) = store.adopt_channel_session(id.trim(), name) {
            tracing::warn!("cannot label the session of channel {name}: {e:#}");
        }
    }
}

/// Adapter connecting `omakai-browser`'s origin-checked `browser__fill_login` tool
/// to the daemon's local credential vault without adding a crate dependency between them.
struct VaultLoginProvider(Arc<omakai_vault::Vault>);

struct DaemonLiveShareSender {
    hub: Arc<Hub>,
    browser: Arc<omakai_browser::BrowserHost>,
    daemon: std::sync::Weak<Daemon>,
}

#[async_trait::async_trait]
impl omakai_browser::LiveShareSender for DaemonLiveShareSender {
    async fn share_live_for_session(&self, session: &str) -> std::result::Result<(), String> {
        let Some(daemon) = self.daemon.upgrade() else {
            return Err("Omakai is shutting down.".into());
        };
        let Some(channel) = self.hub.active_channel_for_session(session) else {
            return Err("Refused: browser__share_live is only available in a channel conversation, not a desktop or trigger session.".into());
        };
        let Some(channels) = daemon.channels() else {
            return Err("Channels are unavailable.".into());
        };
        if channels.channel_approvals(&channel).as_deref() == Some("read-only") {
            return Err(
                "Not run: this channel is read-only, so it cannot share an interactive live browser link. Send /browser in the chat for a watch-only view."
                    .into(),
            );
        }
        let watch_only = self.browser.share_mode() == omakai_core::config::BrowserShareMode::View;
        let url = match self.browser.ensure_live_url_outcome(&channel, !watch_only).await {
            omakai_browser::EnsureViewerOutcome::Ready(url) => url,
            omakai_browser::EnsureViewerOutcome::Busy => {
                return Err("Live browser view is busy in another conversation right now.".into());
            }
            omakai_browser::EnsureViewerOutcome::Off => {
                return Err(
                    "Live browser view is off. Enable [browser] in config.toml (with share_mode = \"view\" or \"takeover\") and start `omakaid --tailscale` (or set `live_public_url`)."
                        .into(),
                );
            }
        };
        channels.send_live_browser_card(&channel, &url, watch_only).await
    }
}

#[async_trait::async_trait]
impl omakai_browser::LoginProvider for VaultLoginProvider {
    fn check_login(
        &self,
        session: Option<&str>,
        entry: &str,
        target_url: &str,
    ) -> std::result::Result<omakai_browser::LoginMeta, String> {
        let (origin, username, revision) = self
            .0
            .check_login_for_origin(session, entry, target_url)
            .map_err(|e| format!("{e:#}"))?;
        Ok(omakai_browser::LoginMeta { origin, username, revision })
    }

    async fn resolve_login(
        &self,
        session: &str,
        entry: &str,
        target_url: &str,
    ) -> std::result::Result<omakai_browser::ResolvedLogin, String> {
        let (meta, password, revision) = self
            .0
            .login_for_origin_in_session(session, entry, target_url)
            .await
            .map_err(|e| format!("{e:#}"))?;
        let origin = meta
            .origin
            .ok_or_else(|| format!("vault login `{entry}` has no bound origin"))?;
        Ok(omakai_browser::ResolvedLogin { origin, username: meta.username, password, revision })
    }
}

pub struct Built {
    pub daemon: Arc<Daemon>,
    pub mcp: Arc<omakai_mcp::McpHost>,
    pub hub: Arc<Hub>,
    pub browser: Arc<omakai_browser::BrowserHost>,
    pub computer: Arc<omakai_computer::ComputerHost>,
    pub vault: Arc<omakai_vault::Vault>,
    models: Arc<dyn ModelManager>,
    config: Config,
    agent: Arc<omakai_agent::Agent>,
    keeper: Arc<keeper::Keeper>,
    _artifact_server: Option<omakai_spaces::ArtifactServer>,
}

/// Wire every crate together from the directories in `paths`.
pub async fn build(mut config: Config) -> Result<Built> {
    for dir in [paths::config_dir(), paths::data_dir(), paths::state_dir()] {
        std::fs::create_dir_all(&dir).with_context(|| format!("cannot create {}", dir.display()))?;
    }

    let profile = omakai_omarchy::resolve_profile(config.system.profile);
    config.system.profile = profile.into_setting();
    tracing::info!(profile = profile.as_str(), "resolved system profile");

    let hub = Hub::new_for_profile(&config, profile);
    let models = omakai_model::manager(&config).await?;
    let mcp = omakai_mcp::McpHost::start(&config).await?;
    let vault_store = Arc::new(omakai_vault::Vault::default_paths());
    let login_provider = config
        .vault
        .enabled
        .then(|| Arc::new(VaultLoginProvider(vault_store.clone())) as Arc<dyn omakai_browser::LoginProvider>);
    let browser = omakai_browser::BrowserHost::new_with_logins(&config, login_provider);
    browser.set_extra_blocked_origins(omakai_channels::store::collect_all_mini_app_origins_with(
        &omakai_channels::store::dir(),
        &config.channels.telegram.mini_app_origins,
    ));
    browser.remove_stale_tailscale_rule();
    let skills = omakai_skills::Skills::from_config_for_profile(&config, profile)?;
    // What the model sees. The daemon keeps the unfiltered source for `omakai skill`.
    let hidden = hidden_skills(&config);
    let model_skills: Arc<dyn SkillSource> =
        if hidden.is_empty() { skills.clone() } else { Arc::new(FilteredSkills { inner: skills.clone(), hidden }) };

    type ContextFn =
        Arc<dyn Fn() -> std::pin::Pin<Box<dyn std::future::Future<Output = String> + Send>> + Send + Sync>;
    let (mut core_tools, hints, context): (
        Vec<Arc<dyn omakai_core::Tool>>,
        Option<omakai_agent::HintsFn>,
        ContextFn,
    ) = match profile {
        omakai_core::SystemProfile::Omarchy => {
            let (tools, hints) = omakai_omarchy::core_tools_and_hints(&config).await;
            if config.sudo.enabled && config.sudo.full_update {
                // A daemon killed during a full update never closed root again. In a task of its
                // own: starting must not wait for `sudo`.
                let config = config.clone();
                tokio::spawn(async move { omakai_omarchy::close_stale_update_window(&config).await });
            }
            let ctx_fn: ContextFn = Arc::new(|| Box::pin(omakai_omarchy::desktop_context()));
            (tools, Some(hints), ctx_fn)
        }
        omakai_core::SystemProfile::Generic => {
            let shell = omakai_shell::ShellTool::new(
                Arc::new(omakai_shell::Env::default()),
                config.agent.tool_output_bytes,
                config.sandbox.clone(),
                config.sudo.clone(),
            )
            .with_untrusted_prefixes(config.approvals.untrusted_shell_prefixes.clone())
            .with_read_only_prefixes(config.approvals.read_only_shell_prefixes.clone());
            let tools: Vec<Arc<dyn omakai_core::Tool>> = vec![Arc::new(shell)];
            let ctx_fn: ContextFn = Arc::new(|| Box::pin(omakai_shell::date_context()));
            (tools, None, ctx_fn)
        }
    };
    core_tools.push(omakai_skills::load_skill_tool(model_skills.clone()));

    let store = Arc::new(omakai_agent::Store::open(&paths::state_dir().join("omakai.db"))?);
    if store.origin_was_added() {
        adopt_channel_sessions(&store);
    }
    let vault = omakai_vault::VaultHost::with_vault_requester_and_sandbox(
        &config,
        vault_store.clone(),
        Some(hub.clone()),
        config.sandbox.clone(),
    );
    if config.vault.enabled {
        let hub_for_secret = hub.clone();
        let vault_for_secret = vault_store.clone();
        browser.set_secret_handler(Arc::new(move |sub| {
            let hub = hub_for_secret.clone();
            let vault = vault_for_secret.clone();
            Box::pin(async move {
                if sub.cancelled {
                    hub.resolve_secret(&sub.request.id, omakai_core::SecretOutcome::Cancelled);
                    return Ok(());
                }
                if sub.secret.is_empty() {
                    return Err("Enter a secret before continuing.".into());
                }
                if !hub.has_pending_secret(&sub.request.id) {
                    return Err("This credential request is no longer active.".into());
                }
                let username = sub
                    .username
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .or_else(|| sub.request.username.clone());
                if sub.save {
                    omakai_vault::check_name(&sub.request.name).map_err(|e| format!("{e:#}"))?;
                    let kind = match sub.request.kind.as_str() {
                        "login" => omakai_vault::VaultKind::Login,
                        "api_key" | "api-key" => omakai_vault::VaultKind::ApiKey,
                        "totp" => omakai_vault::VaultKind::Totp,
                        "token" | "" => omakai_vault::VaultKind::Token,
                        other => return Err(format!("Unsupported vault kind `{other}`.")),
                    };
                    let origin = match sub.request.origin.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                        Some(raw) => Some(omakai_vault::canonicalize_origin(raw, true).map_err(|e| format!("{e:#}"))?),
                        None => None,
                    };
                    if kind == omakai_vault::VaultKind::Login && origin.is_none() {
                        return Err("A login vault entry requires a canonical origin.".into());
                    }
                    let env_var = sub.request.env_var.as_deref().map(str::trim).filter(|s| !s.is_empty()).map(str::to_string);
                    if let Some(ref var) = env_var {
                        omakai_vault::check_env_var(var).map_err(|e| format!("{e:#}"))?;
                    }
                    let entry = omakai_vault::VaultEntry {
                        kind,
                        origin,
                        username: username.clone(),
                        env_var,
                        description: sub.request.prompt.clone(),
                    };
                    vault.add(&sub.request.name, entry, &sub.secret).await.map_err(|e| format!("Could not save secret: {e:#}"))?;
                    if !hub.resolve_secret(
                        &sub.request.id,
                        omakai_core::SecretOutcome::Submitted {
                            entry_name: sub.request.name,
                            saved: true,
                            username,
                            ephemeral_secret: None,
                        },
                    ) {
                        return Err("This credential request is no longer active.".into());
                    }
                } else if !hub.resolve_secret(
                    &sub.request.id,
                    omakai_core::SecretOutcome::Submitted {
                        entry_name: sub.request.name,
                        saved: false,
                        username,
                        ephemeral_secret: Some(sub.secret),
                    },
                ) {
                    return Err("This credential request is no longer active.".into());
                }
                Ok(())
            })
        }));
    }
    let spaces = Arc::new(omakai_spaces::Spaces::default_dir());
    // Only with `[spaces] remote_view`: without a provider the live server has no `/a/` route.
    if config.spaces.remote_view {
        browser.set_artifact_provider(Arc::new(SpacesArtifactProvider(spaces.clone())));
    }
    let artifact_server = if config.spaces.artifact_server {
        match omakai_spaces::ArtifactServer::start_spaces(spaces.root().to_path_buf(), 0).await {
            Ok(srv) => {
                tracing::info!(addr = %srv.addr(), "serving Space artifacts on loopback");
                Some(srv)
            }
            Err(e) => {
                tracing::warn!("could not start loopback artifact server: {e:#}");
                None
            }
        }
    } else {
        None
    };
    let artifacts_url = artifact_server.as_ref().map(|s| s.base_url());
    hub.set_artifacts_url(artifacts_url.clone());
    let spaces_host = {
        // The Space a session is bound to, so a question about an artifact names it.
        let store = store.clone();
        omakai_spaces::SpacesHost::new_for_sessions(
            spaces.clone(),
            artifacts_url,
            Arc::new(move |session: &str| store.session(session).ok().flatten().and_then(|s| s.space)),
        )
    };
    let keeper = {
        let model_config = config.model.clone();
        let config = config.clone();
        let preferred = Box::new(move || omakai_model::preferred_recipe(&config, &omakai_model::Dirs::from_env()));
        keeper::Keeper::new(models.clone(), hub.clone(), model_config, preferred, paths::state_dir().join("keep"))
    };
    let switches = Arc::new(switch::Switches::default());
    let self_tools = self_tools::SelfTools::new(
        config.clone(),
        hub.clone(),
        models.clone(),
        mcp.clone(),
        skills.clone(),
        store.clone(),
        keeper.clone(),
        switches.clone(),
    );
    let computer = omakai_computer::ComputerHost::new(&config);
    hub.attach_computer(computer.clone());
    let session_recall = Arc::new(omakai_agent::SessionRecallProvider::new(store.clone()));
    // With the Space tools off, the model is offered nothing about Spaces: the answers of
    // `find_tools` stay what they were.
    let deferred = deferred_tools(
        mcp.clone(),
        vec![browser.clone(), computer.clone(), vault, session_recall, Arc::new(self_tools.clone())],
        config.spaces.tools.then_some(spaces_host as Arc<dyn omakai_core::ToolProvider>),
    );
    let spaces_for_ctx = spaces.clone();
    let spaces_for_taint = spaces.clone();
    let judge = Arc::new(omakai_model::KeystoneDecisionJudge::from_config(&config.approvals.decision, &config.keystone));
    let agent = Arc::new(
        omakai_agent::Agent::new(omakai_agent::AgentDeps {
            config: config.clone(),
            store: store.clone(),
            models: models.clone(),
            core_tools,
            deferred,
            skills: model_skills,
            approver: hub.clone(),
            hints,
            context,
            space_context: Some(Arc::new(move |name: &str| {
                spaces_for_ctx.context_block(name).unwrap_or_default()
            })),
        })
        .with_judge(judge)
        // Instructions a tool wrote into a Space are text the model worded: a turn that
        // is given them starts as one that read untrusted content.
        .with_space_untrusted(Arc::new(move |name: &str| spaces_for_taint.instructions_from_tool(name))),
    );

    let daemon = Daemon::new(Parts {
        config: config.clone(),
        hub: hub.clone(),
        agent: agent.clone(),
        models: models.clone(),
        mcp: mcp.clone(),
        browser: browser.clone(),
        computer: computer.clone(),
        spaces: spaces.clone(),
        skills,
        vault: vault_store.clone(),
        keeper: keeper.clone(),
        switches,
    });
    if let Some(channels) = daemon.channels() {
        self_tools.set_channels(channels);
    }
    browser.set_live_share_sender(Arc::new(DaemonLiveShareSender {
        hub: hub.clone(),
        browser: browser.clone(),
        daemon: Arc::downgrade(&daemon),
    }));
    if config.computer.enabled && config.computer.remote_view {
        browser.set_desktop_provider(Arc::new(ComputerDesktopProvider {
            computer: computer.clone(),
            hub: hub.clone(),
            daemon: Arc::downgrade(&daemon),
        }));
    }
    if let Some(ref srv) = artifact_server {
        let daemon_weak = Arc::downgrade(&daemon);
        srv.set_ask_handler(Arc::new(move |space, session, text, images| {
            let daemon_weak = daemon_weak.clone();
            Box::pin(async move {
                let Some(daemon) = daemon_weak.upgrade() else {
                    return Err("daemon is shutting down".into());
                };
                daemon.prompt_from_web(space, session, text, images).await
            })
        }));
    }
    browser.set_mode_provider(Arc::new(DaemonModeProvider(Arc::downgrade(&daemon))));
    browser.set_approval_provider(Arc::new(DaemonApprovalProvider(hub.clone())));
    Ok(Built { daemon, mcp, hub, browser, computer, vault: vault_store, models, config, agent, keeper, _artifact_server: artifact_server })
}

impl Built {
    /// Take a model that is already serving as it is. Otherwise, with `model.autostart`:
    /// load the last used (or default) recipe now in always-on mode, or leave it asleep
    /// until it is first needed in smart mode. When none was ever chosen and the
    /// configuration names none, that is the recommended model for this machine, if it is
    /// already downloaded. Then keep watch for the rest of the run.
    pub fn autostart_model(&self) {
        let autostart = self.config.model.autostart;
        let recipe = if autostart { omakai_model::preferred_recipe(&self.config, &omakai_model::Dirs::from_env()) } else { None };
        let models = self.models.clone();
        let agent = self.agent.clone();
        let keeper = self.keeper.clone();
        let hub = self.hub.clone();
        let shutdown = self.daemon.shutdown_token();
        tokio::spawn(async move {
            // Starting a serving model again would only run the tool check, which makes
            // the model forget what it has read.
            let _ = models.client().await;
            if models.active().await.is_some() {
                keeper.started().await;
                prime(agent, hub, None, std::time::Duration::ZERO).await;
            } else if let Some(recipe) = match recipe {
                Some(recipe) => Some(recipe),
                None if autostart => models.list().await.ok().and_then(|rows| omakai_model::built_in_default(&rows)),
                None => None,
            } {
                keeper.sleep_until_needed(recipe);
                if keeper.mode() == omakai_proto::KeepMode::AlwaysOn {
                    match keeper.ensure_awake(false, None).await {
                        Ok(_) => prime(agent, hub, None, std::time::Duration::ZERO).await,
                        Err(e) => tracing::warn!("could not start the model: {e:#}"),
                    }
                }
            }
            keeper.run(shutdown).await;
        });
    }
}

/// Have the model read ahead for the next question; a failure only costs that question its speed.
pub(crate) async fn prime(
    agent: Arc<omakai_agent::Agent>,
    hub: Arc<Hub>,
    session: Option<String>,
    wait: std::time::Duration,
) {
    let _work = hub.track_work();
    if let Err(e) = agent.prime(session.as_deref(), wait).await {
        tracing::warn!("could not prime the model: {e:#}");
    }
}

/// Read-only adapter exposing Space artifacts to `omakai-browser`'s authenticated `/a/<token>`
/// remote viewer without coupling `omakai-browser` to `omakai-spaces`.
struct SpacesArtifactProvider(Arc<omakai_spaces::Spaces>);

impl SpacesArtifactProvider {
    /// Resolve `space`'s `artifacts/` directory and verify neither the Space folder nor its
    /// `artifacts/` folder is a symlink pointing outside `spaces_root/<space>/artifacts`.
    fn contained_artifacts_dir(&self, space: &str) -> Option<(std::path::PathBuf, std::path::PathBuf)> {
        omakai_spaces::check_slug(space).ok()?;
        let canonical_root = std::fs::canonicalize(self.0.root()).ok()?;
        let expected_space = canonical_root.join(space);
        let canonical_space = std::fs::canonicalize(self.0.root().join(space)).ok()?;
        if canonical_space != expected_space {
            return None;
        }
        let expected_artifacts = canonical_space.join("artifacts");
        let canonical_artifacts = std::fs::canonicalize(&expected_artifacts).ok()?;
        if canonical_artifacts != expected_artifacts {
            return None;
        }
        Some((canonical_space, canonical_artifacts))
    }

    fn contained_file(&self, space: &str, file: &str) -> Option<(std::path::PathBuf, std::path::PathBuf)> {
        if file.is_empty() || file.contains('/') || file.contains('\\') || file.starts_with('.') || file.contains('\0') {
            return None;
        }
        let (canonical_space, canonical_dir) = self.contained_artifacts_dir(space)?;
        let canonical_file = std::fs::canonicalize(canonical_dir.join(file)).ok()?;
        if !canonical_file.starts_with(&canonical_dir) || !canonical_file.is_file() {
            return None;
        }
        Some((canonical_space, canonical_file))
    }
}

impl omakai_browser::ArtifactProvider for SpacesArtifactProvider {
    fn space_json(&self, space: &str) -> Option<serde_json::Value> {
        omakai_spaces::check_slug(space).ok()?;
        let detail = self.0.get_space(space).ok()??;
        // The viewer is outside this machine. It gets what it shows and nothing else: the
        // stored records also hold absolute paths (the home directory, the user name) and
        // the Space's working directory.
        let artifacts: Vec<serde_json::Value> = detail
            .artifacts
            .iter()
            .map(|a| {
                serde_json::json!({
                    "name": a.name,
                    "format": a.format,
                    "version": a.version,
                    "updated_at": a.updated_at,
                    "bytes": a.bytes,
                })
            })
            .collect();
        Some(serde_json::json!({
            "space": { "name": detail.info.name },
            "artifacts": artifacts,
        }))
    }

    fn read_file(&self, space: &str, file: &str) -> Option<omakai_browser::ArtifactFile> {
        let (_space_dir, canonical_file) = self.contained_file(space, file)?;
        let bytes = std::fs::read(&canonical_file).ok()?;
        let content_type = match canonical_file.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase().as_str() {
            "html" | "htm" => "text/html; charset=utf-8",
            "json" => "application/json; charset=utf-8",
            "js" | "mjs" => "application/javascript; charset=utf-8",
            "css" => "text/css; charset=utf-8",
            "svg" => "image/svg+xml",
            "csv" => "text/csv; charset=utf-8",
            "md" | "markdown" => "text/markdown; charset=utf-8",
            "yaml" | "yml" => "text/yaml; charset=utf-8",
            _ => "text/plain; charset=utf-8",
        };
        Some(omakai_browser::ArtifactFile { content_type, bytes })
    }

    fn diff_file(&self, space: &str, file: &str) -> Option<String> {
        let (_canonical_space, canonical_file) = self.contained_file(space, file)?;
        let canonical_artifacts = canonical_file.parent()?;
        // Also ensure `artifacts/.history/` and every revision file for this artifact stay strictly inside this Space.
        let history_dir = canonical_artifacts.join(".history");
        if history_dir.exists() {
            let canonical_history = std::fs::canonicalize(&history_dir).ok()?;
            if canonical_history != history_dir {
                return None;
            }
            let stem = file.rsplit_once('.').map(|(s, _)| s).unwrap_or(file);
            let prefix = format!("{stem}.v");
            let rd = std::fs::read_dir(&canonical_history).ok()?;
            for entry in rd.flatten() {
                if entry.file_name().to_str().is_some_and(|n| n.starts_with(&prefix)) {
                    let target = std::fs::canonicalize(entry.path()).ok()?;
                    if !target.starts_with(&canonical_history) || !target.is_file() {
                        return None;
                    }
                }
            }
        }
        self.0.diff_artifact(space, file, None, None).ok()
    }
}

struct DaemonModeProvider(std::sync::Weak<Daemon>);

impl omakai_browser::ModeProvider for DaemonModeProvider {
    fn approval_mode(&self, channel: &str, may_control: bool) -> String {
        let Some(daemon) = self.0.upgrade() else {
            return if may_control { "ask".into() } else { "read-only".into() };
        };
        daemon.web_approval_mode(channel, may_control)
    }

    fn set_approval_mode(&self, channel: &str, may_control: bool, mode: &str) -> std::result::Result<String, String> {
        let Some(daemon) = self.0.upgrade() else {
            return Err("Daemon is shutting down.".into());
        };
        daemon
            .set_web_approval_mode(Some(channel), may_control, mode)
            .map(|m| m.as_str().to_string())
    }
}

struct DaemonApprovalProvider(Arc<Hub>);

impl omakai_browser::ApprovalProvider for DaemonApprovalProvider {
    fn pending_approvals(&self, owner: &str) -> Vec<omakai_browser::LiveApproval> {
        self.0
            .pending_approvals_for_channel(owner)
            .into_iter()
            .map(|a| {
                let allow_always = a.allows_always();
                omakai_browser::LiveApproval {
                    id: a.id,
                    tool: a.tool,
                    summary: a.summary,
                    reason: a.reason,
                    always_ask: a.always_ask,
                    allow_always,
                    site: a.site,
                }
            })
            .collect()
    }

    fn resolve_approval(
        &self,
        owner: &str,
        id: &str,
        decision: omakai_proto::Decision,
    ) -> std::result::Result<(), String> {
        self.0.resolve_for_channel(owner, id, decision)
    }
}

/// Adapter connecting `omakai-browser`'s authenticated `/d/<token>` live desktop + voice
/// viewer to `ComputerHost`, `Hub`, and `Daemon` without adding a crate cycle.
struct ComputerDesktopProvider {
    computer: Arc<omakai_computer::ComputerHost>,
    hub: Arc<Hub>,
    daemon: std::sync::Weak<Daemon>,
}

impl ComputerDesktopProvider {
    fn viewer_input_token(&self, owner: &str) -> std::result::Result<omakai_core::CancellationToken, String> {
        if self.computer.dry_run() {
            return Err("Desktop input is disabled while computer.dry_run is enabled.".into());
        }
        let lease = self.hub.viewer_input_token(owner)?;
        if self.hub.has_other_pending_approval_or_secret(owner) {
            return Err("Desktop input is locked while another session has a pending approval or secret prompt.".into());
        }
        Ok(lease)
    }
}

#[async_trait::async_trait]
impl omakai_browser::DesktopProvider for ComputerDesktopProvider {
    async fn capture_jpeg(&self) -> std::result::Result<Vec<u8>, String> {
        self.computer.capture_jpeg(None, 72).await.map(|s| s.bytes).map_err(|e| format!("{e:#}"))
    }

    fn active_window(&self) -> String {
        self.computer.last_window_label().unwrap_or_else(|| "Wayland desktop".into())
    }

    fn is_paused(&self) -> bool {
        self.hub.is_desktop_paused() || self.computer.is_paused()
    }

    fn is_emergency_stopped(&self) -> bool {
        self.hub.is_desktop_emergency_stopped()
    }

    fn can_viewer_inject(&self, owner: &str) -> bool {
        self.hub.can_viewer_inject(owner)
    }

    fn take_viewer_control(&self, owner: &str) -> std::result::Result<(), String> {
        self.hub.take_viewer_control(owner).map(|_| ())
    }

    fn release_viewer_control(&self, owner: &str) -> std::result::Result<(), String> {
        self.hub.release_viewer_control(owner).map(|_| ())
    }

    fn emergency_stop(&self) {
        if let Some(daemon) = self.daemon.upgrade() {
            daemon.emergency_stop();
        } else {
            self.hub.enter_emergency_stop();
            self.computer.pause();
        }
    }

    fn resume_emergency_stop(&self) {
        if let Some(daemon) = self.daemon.upgrade() {
            daemon.desktop_resume();
        } else {
            self.hub.resume_desktop();
            self.computer.resume();
        }
    }

    async fn dispatch_click(&self, owner: &str, nx: f64, ny: f64, button: &str, double: bool) -> std::result::Result<(), String> {
        let lease = self.viewer_input_token(owner)?;
        let btn = omakai_computer::MouseButton::parse(button).map_err(|e| format!("{e:#}"))?;
        let x = (nx.clamp(0.0, 1.0) * 1000.0).clamp(0.0, 1000.0);
        let y = (ny.clamp(0.0, 1.0) * 1000.0).clamp(0.0, 1000.0);
        self.computer
            .dispatch_click(x, y, btn, double, None, lease)
            .await
            .map_err(|e| format!("{e:#}"))
    }

    async fn dispatch_scroll(&self, owner: &str, nx: f64, ny: f64, dx: f64, dy: f64) -> std::result::Result<(), String> {
        let lease = self.viewer_input_token(owner)?;
        let x = (nx.clamp(0.0, 1.0) * 1000.0).clamp(0.0, 1000.0);
        let y = (ny.clamp(0.0, 1.0) * 1000.0).clamp(0.0, 1000.0);
        self.computer
            .dispatch_scroll(x, y, dx, dy, None, lease)
            .await
            .map_err(|e| format!("{e:#}"))
    }

    async fn dispatch_text(&self, owner: &str, text: &str) -> std::result::Result<(), String> {
        let lease = self.viewer_input_token(owner)?;
        self.computer.dispatch_type(text, lease).await.map_err(|e| format!("{e:#}"))
    }

    async fn dispatch_key(&self, owner: &str, combo: &str) -> std::result::Result<(), String> {
        let lease = self.viewer_input_token(owner)?;
        self.computer.dispatch_key(combo, lease).await.map_err(|e| format!("{e:#}"))
    }

    fn pending_approvals(&self, owner: Option<&str>) -> Vec<omakai_browser::DesktopApproval> {
        let Some(owner) = owner.map(str::trim).filter(|s| !s.is_empty()) else {
            return Vec::new();
        };
        self.hub
            .pending_approvals_for_channel(owner)
            .into_iter()
            .map(|a| {
                let allow_always = a.allows_always();
                omakai_browser::DesktopApproval {
                    id: a.id,
                    tool: a.tool,
                    summary: a.summary,
                    always_ask: a.always_ask,
                    allow_always,
                    site: a.site,
                }
            })
            .collect()
    }

    fn resolve_approval(
        &self,
        owner: Option<&str>,
        id: &str,
        decision: omakai_proto::Decision,
    ) -> std::result::Result<(), String> {
        let Some(owner) = owner.map(str::trim).filter(|s| !s.is_empty()) else {
            return Err(format!("Approval `{id}` is not pending for this session."));
        };
        self.hub.resolve_for_channel(owner, id, decision)
    }

    async fn submit_voice(
        &self,
        channel: &str,
        may_control: bool,
        audio: Option<(Vec<u8>, String)>,
        text: Option<String>,
        want_tts: bool,
        cancel: omakai_core::CancellationToken,
    ) -> std::result::Result<omakai_browser::DesktopVoiceReply, String> {
        let transcript = match (text, audio) {
            (Some(t), _) => t,
            (None, Some((bytes, mime))) => transcribe_voice_bytes(&bytes, &mime).await?,
            (None, None) => return Err("No voice audio or text provided.".into()),
        };
        if cancel.is_cancelled() {
            return Err("The request was cancelled.".into());
        }
        let Some(daemon) = self.daemon.upgrade() else {
            return Err("Daemon is shutting down.".into());
        };
        let (reply, steered) = daemon
            .prompt_from_desktop_view(channel, may_control, transcript.clone(), cancel)
            .await?;
        let (audio_base64, audio_mime, tts_source, tts_error) = if !steered && want_tts {
            match synthesize_desktop_tts(self.computer.config(), daemon.voice_tts_config(), &reply).await {
                DesktopTtsOutcome::Audio { base64, mime, source } => {
                    (Some(base64), Some(mime), Some(source), None)
                }
                DesktopTtsOutcome::Unconfigured => (None, None, Some("browser".into()), None),
                DesktopTtsOutcome::Failed(err) => (None, None, Some("browser".into()), Some(err)),
            }
        } else {
            (None, None, None, None)
        };
        Ok(omakai_browser::DesktopVoiceReply {
            transcript,
            reply,
            steered,
            audio_base64,
            audio_mime,
            tts_source,
            tts_error,
        })
    }

    fn stop_channel(&self, _channel: &str) {
        if !self.is_emergency_stopped() {
            self.emergency_stop();
        }
    }
}

/// Transcribe raw browser-recorded audio locally via `superwhisper transcribe` on PATH
/// (normalizing WebM/MP4/OGG to 16 kHz mono WAV via `ffmpeg` when available, and polling
/// `superwhisper read` when `transcribe` returns an async `session_id`).
async fn transcribe_voice_bytes(bytes: &[u8], mime: &str) -> std::result::Result<String, String> {
    if bytes.is_empty() {
        return Err("Recorded audio is empty.".into());
    }
    let ext = match mime.to_ascii_lowercase().as_str() {
        "audio/ogg" | "application/ogg" => "ogg",
        "audio/wav" | "audio/x-wav" => "wav",
        "audio/mp4" | "audio/m4a" | "audio/x-m4a" => "m4a",
        _ => "webm",
    };
    let dir = omakai_proto::paths::state_dir().join("tmp");
    std::fs::create_dir_all(&dir).map_err(|e| format!("Cannot create temp directory: {e}"))?;
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let stamp = format!("{}-{nanos}-{n}", std::process::id());
    let path = dir.join(format!("desktop-voice-{stamp}.{ext}"));
    let wav_path = dir.join(format!("desktop-voice-{stamp}.wav"));

    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
            .map_err(|e| format!("Cannot write voice temp file: {e}"))?;
        f.write_all(bytes).map_err(|e| format!("Cannot write voice audio: {e}"))?;
    }
    #[cfg(not(unix))]
    {
        std::fs::write(&path, bytes).map_err(|e| format!("Cannot write voice audio: {e}"))?;
    }

    struct Cleanup(Vec<std::path::PathBuf>);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            for p in &self.0 {
                let _ = std::fs::remove_file(p);
            }
        }
    }
    let mut cleanup = Cleanup(vec![path.clone()]);

    // Convert browser WebM/MP4/OGG recordings to 16 kHz mono WAV when ffmpeg is available
    // so `superwhisper transcribe` handles every mobile browser codec reliably.
    let target = if ext != "wav" {
        cleanup.0.push(wav_path.clone());
        let converted = tokio::process::Command::new("ffmpeg")
            .args(["-hide_banner", "-loglevel", "error", "-y", "-i"])
            .arg(&path)
            .args(["-ar", "16000", "-ac", "1", "-c:a", "pcm_s16le"])
            .arg(&wav_path)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .await
            .is_ok_and(|s| s.success() && wav_path.exists());
        if converted { wav_path } else { path }
    } else {
        path
    };

    static LOCK: std::sync::OnceLock<tokio::sync::Mutex<()>> = std::sync::OnceLock::new();
    let _guard = LOCK.get_or_init(|| tokio::sync::Mutex::new(())).lock().await;
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30);

    let out = run_superwhisper_until(&[std::ffi::OsStr::new("transcribe"), target.as_os_str()], deadline).await?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(if err.is_empty() {
            "Voice transcription failed. Try again or send text instead.".into()
        } else {
            format!("Voice transcription failed: {err}")
        });
    }
    let raw = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let text = match parse_superwhisper_transcribe(&raw)? {
        SuperwhisperReply::Text(t) => t,
        SuperwhisperReply::Session(sid) => poll_superwhisper_read(sid, deadline).await?,
    };
    if text.is_empty() {
        return Err("No speech was detected in the recording.".into());
    }
    Ok(text)
}

enum SuperwhisperReply {
    Text(String),
    Session(u64),
}

async fn run_superwhisper_until(
    args: &[&std::ffi::OsStr],
    deadline: tokio::time::Instant,
) -> std::result::Result<std::process::Output, String> {
    let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
    if remaining.is_zero() {
        return Err("Voice transcription timed out. Send a shorter clip or text instead.".into());
    }
    let child = tokio::process::Command::new("superwhisper")
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|_| {
            "Local voice transcription requires `superwhisper` on PATH. Use the text box or install superwhisper.".to_string()
        })?;
    tokio::time::timeout(remaining, child.wait_with_output())
        .await
        .map_err(|_| "Voice transcription timed out. Send a shorter clip or text instead.".to_string())?
        .map_err(|e| format!("Voice transcription failed: {e}"))
}

fn parse_superwhisper_transcribe(raw: &str) -> std::result::Result<SuperwhisperReply, String> {
    if raw.starts_with('{')
        && let Ok(v) = serde_json::from_str::<serde_json::Value>(raw)
    {
        if v.get("error").and_then(|e| e.as_str()).is_some_and(|e| !e.trim().is_empty()) {
            return Err("Voice transcription failed. Try again or send text instead.".into());
        }
        if let Some(t) = v.get("text").or_else(|| v.get("transcript")).and_then(|s| s.as_str()) {
            return Ok(SuperwhisperReply::Text(t.trim().to_string()));
        }
        if v.get("ok").and_then(|b| b.as_bool()) == Some(true)
            && let Some(sid) = v.get("session_id").and_then(|n| n.as_u64())
        {
            return Ok(SuperwhisperReply::Session(sid));
        }
        return Ok(SuperwhisperReply::Text(String::new()));
    }
    Ok(SuperwhisperReply::Text(raw.trim().to_string()))
}

fn parse_superwhisper_read(
    raw: &str,
    expected_session_id: u64,
) -> Option<std::result::Result<String, String>> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == "null" {
        return None;
    }
    let v = serde_json::from_str::<serde_json::Value>(trimmed).ok()?;
    if v.get("session_id").and_then(|n| n.as_u64()) != Some(expected_session_id) {
        return None;
    }
    if v.get("error").and_then(|e| e.as_str()).is_some_and(|e| !e.trim().is_empty()) {
        return Some(Err("Voice transcription failed. Try again or send text instead.".into()));
    }
    let text = v
        .get("text")
        .or_else(|| v.get("raw"))
        .or_else(|| v.get("transcript"))
        .and_then(|s| s.as_str())?;
    Some(Ok(text.trim().to_string()))
}

async fn poll_superwhisper_read(
    expected_session_id: u64,
    deadline: tokio::time::Instant,
) -> std::result::Result<String, String> {
    loop {
        let out = run_superwhisper_until(&[std::ffi::OsStr::new("read")], deadline).await?;
        if out.status.success() {
            let raw = String::from_utf8_lossy(&out.stdout);
            if let Some(done) = parse_superwhisper_read(&raw, expected_session_id) {
                return done;
            }
        }
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return Err("Voice transcription timed out. Send a shorter clip or text instead.".into());
        }
        tokio::time::sleep(std::time::Duration::from_millis(150).min(remaining)).await;
    }
}

#[derive(Debug, PartialEq, Eq)]
enum DesktopTtsOutcome {
    Audio { base64: String, mime: String, source: String },
    Unconfigured,
    Failed(String),
}

/// Optional neural TTS synthesis for `/d/<token>/voice` replies (e.g. Fish Audio `s2-pro`
/// via an OpenAI-compatible `/v1/audio/speech` endpoint). Uses `[computer] tts_*` when
/// `[computer] tts_url` is set, otherwise falls back cleanly to `[voice.tts]` when enabled.
/// Returns detailed error diagnostics when configured TTS fails so the viewer can show why
/// it fell back to browser speech.
async fn synthesize_desktop_tts(
    cfg: &omakai_core::config::ComputerConfig,
    voice_tts: &omakai_core::config::TtsConfig,
    reply: &str,
) -> DesktopTtsOutcome {
    synthesize_desktop_tts_in(cfg, voice_tts, reply, &omakai_proto::paths::home_dir()).await
}

async fn synthesize_desktop_tts_in(
    cfg: &omakai_core::config::ComputerConfig,
    voice_tts: &omakai_core::config::TtsConfig,
    reply: &str,
    home: &std::path::Path,
) -> DesktopTtsOutcome {
    let base = cfg.tts_url.trim().trim_end_matches('/');
    if base.is_empty() {
        if !voice_tts.enabled {
            return DesktopTtsOutcome::Unconfigured;
        }
        if omakai_model::tts::clean_for_speech(reply).is_empty() {
            return DesktopTtsOutcome::Unconfigured;
        }
        let client = match omakai_model::TtsClient::from_config_in_async(voice_tts, home).await {
            Ok(Some(c)) => c,
            Ok(None) => return DesktopTtsOutcome::Unconfigured,
            Err(e) => {
                let msg = format!("{e:#}");
                tracing::warn!("Cannot initialize [voice.tts] for desktop TTS: {msg}");
                return DesktopTtsOutcome::Failed(msg);
            }
        };
        return match client.synthesize_wav(reply).await {
            Ok(wav) => DesktopTtsOutcome::Audio {
                base64: omakai_core::image::encode_base64(&wav),
                mime: "audio/wav".to_string(),
                source: client.model().to_string(),
            },
            Err(e) => {
                let msg = format!("{e:#}");
                tracing::warn!("Desktop TTS fallback via [voice.tts] failed: {msg}; falling back to browser speech");
                DesktopTtsOutcome::Failed(msg)
            }
        };
    }
    let clean = strip_markdown_for_tts(reply);
    if clean.is_empty() {
        return DesktopTtsOutcome::Unconfigured;
    }
    let url = if base.ends_with("/audio/speech") {
        base.to_string()
    } else {
        format!("{base}/audio/speech")
    };
    let model = if cfg.tts_model.trim().is_empty() { "fishaudio/s2-pro" } else { cfg.tts_model.trim() };
    let mut body = serde_json::json!({
        "model": model,
        "input": clean,
        "response_format": "pcm",
        "stream": true,
        "stream_format": "audio",
    });
    if !cfg.tts_voice.trim().is_empty() {
        body["voice"] = serde_json::json!(cfg.tts_voice.trim());
    }
    let ref_audio_cfg = cfg.tts_ref_audio.trim();
    if !ref_audio_cfg.is_empty() {
        match omakai_model::tts::load_ref_audio_in_async(ref_audio_cfg, home).await {
            Ok(data_uri) => {
                body["ref_audio"] = serde_json::json!(data_uri);
                if !cfg.tts_ref_text.trim().is_empty() {
                    body["ref_text"] = serde_json::json!(cfg.tts_ref_text.trim());
                }
            }
            Err(e) => {
                let msg = format!("Cannot load computer.tts_ref_audio `{ref_audio_cfg}`: {e:#}");
                tracing::warn!("{msg}");
                return DesktopTtsOutcome::Failed(msg);
            }
        }
    }
    let client = match reqwest::Client::builder()
        .connect_timeout(std::time::Duration::from_secs(10))
        .timeout(std::time::Duration::from_secs(90))
        .build()
    {
        Ok(c) => c,
        Err(e) => return DesktopTtsOutcome::Failed(format!("TTS HTTP client init failed: {e}")),
    };
    let mut req = client.post(&url).json(&body);
    let key_file = cfg.tts_api_key_file.trim();
    if !key_file.is_empty() {
        let key_path = omakai_proto::paths::expand_tilde_in(std::path::Path::new(key_file), home);
        match tokio::fs::read_to_string(&key_path).await {
            Ok(raw) => match omakai_model::tts::parse_api_key_contents(&raw) {
                Some(key) => {
                    req = req.bearer_auth(key);
                }
                None => {
                    let msg = format!(
                        "computer.tts_api_key_file `{key_file}` is empty or missing an `api_key` field"
                    );
                    tracing::warn!("{msg}");
                    return DesktopTtsOutcome::Failed(msg);
                }
            },
            Err(e) => {
                let msg = format!("Cannot read computer.tts_api_key_file `{key_file}`: {e}");
                tracing::warn!("{msg}");
                return DesktopTtsOutcome::Failed(msg);
            }
        }
    } else {
        let key_env = cfg.tts_api_key_env.trim();
        if !key_env.is_empty() {
            match std::env::var(key_env) {
                Ok(key) if !key.trim().is_empty() => {
                    req = req.bearer_auth(key.trim());
                }
                _ => {
                    let msg = format!("TTS API key env var `{key_env}` is not set");
                    tracing::warn!("{msg}");
                    return DesktopTtsOutcome::Failed(msg);
                }
            }
        }
    }
    let resp = match req.send().await {
        Ok(r) if r.status().is_success() => r,
        Ok(r) => {
            let status = r.status();
            let detail = r.text().await.unwrap_or_default();
            // Char-based truncation stays on UTF-8 boundaries on MSRV 1.90.
            let snippet: String = detail.trim().chars().take(240).collect();
            let msg = if snippet.is_empty() {
                format!("TTS {url} ({model}) returned HTTP {status}")
            } else {
                format!("TTS {url} ({model}) returned HTTP {status}: {snippet}")
            };
            tracing::warn!("{msg}; falling back to browser speech");
            return DesktopTtsOutcome::Failed(msg);
        }
        Err(e) => {
            let msg = format!("TTS {url} ({model}) unreachable: {e}");
            tracing::warn!("{msg}; falling back to browser speech");
            return DesktopTtsOutcome::Failed(msg);
        }
    };
    let content_type = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let raw = match resp.bytes().await {
        Ok(b) => b,
        Err(e) => {
            let msg = format!("Failed reading TTS audio stream from {url}: {e}");
            tracing::warn!("{msg}");
            return DesktopTtsOutcome::Failed(msg);
        }
    };
    if raw.is_empty() {
        return DesktopTtsOutcome::Failed(format!("TTS {url} ({model}) returned 0 bytes of audio"));
    }
    if raw.len() > 16 * 1024 * 1024 {
        return DesktopTtsOutcome::Failed(format!(
            "TTS {url} ({model}) audio exceeded 16 MiB limit ({} bytes)",
            raw.len()
        ));
    }
    let first_non_ws = raw.iter().copied().find(|b| !b.is_ascii_whitespace());
    if content_type.contains("text/event-stream")
        || content_type.starts_with("application/json")
        || content_type.starts_with("text/")
        || raw.starts_with(b"event:")
        || raw.starts_with(b"data:")
        || matches!(first_non_ws, Some(b'{' | b'[' | b'<'))
    {
        let body_text = String::from_utf8_lossy(&raw);
        let snippet: String = body_text.trim().chars().take(240).collect();
        let label = if content_type.is_empty() { "non-audio body" } else { &content_type };
        let msg = format!("TTS {url} ({model}) returned {label} instead of audio: {snippet}");
        tracing::warn!("{msg}; falling back to browser speech");
        return DesktopTtsOutcome::Failed(msg);
    }
    let (bytes, mime) = if raw.starts_with(b"RIFF") && raw.len() >= 12 && &raw[8..12] == b"WAVE" {
        (raw.to_vec(), "audio/wav")
    } else if raw.starts_with(b"OggS") {
        (raw.to_vec(), "audio/ogg")
    } else if raw.starts_with(b"ID3") || (raw.len() >= 2 && raw[0] == 0xFF && (raw[1] & 0xE0) == 0xE0) {
        (raw.to_vec(), "audio/mpeg")
    } else {
        // Fish Audio S2-Pro streams raw 44.1 kHz mono 16-bit signed PCM.
        (omakai_core::audio::pcm16_to_wav(&raw, 44_100, 1), "audio/wav")
    };
    DesktopTtsOutcome::Audio {
        base64: omakai_core::image::encode_base64(&bytes),
        mime: mime.to_string(),
        source: model.to_string(),
    }
}

fn strip_markdown_for_tts(text: &str) -> String {
    let cleaned: String = text
        .replace("**", "")
        .replace('`', "")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    cleaned.chars().take(600).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Two;

    impl SkillSource for Two {
        fn index(&self) -> Vec<SkillMeta> {
            [BROWSER_SKILL, VAULT_SKILL, ROOT_SKILL, "other"]
                .into_iter()
                .map(|name| SkillMeta {
                    name: name.into(),
                    description: String::new(),
                    path: Default::default(),
                    requires: vec![],
                })
                .collect()
        }
        fn load(&self, name: &str) -> Result<String> {
            Ok(format!("body of {name}"))
        }
        fn reload(&self) -> Result<()> {
            Ok(())
        }
        fn approval_policy(&self, name: &str) -> Option<String> {
            Some(format!("policy for {name}"))
        }
    }

    fn names(config: &Config) -> Vec<String> {
        FilteredSkills { inner: Arc::new(Two), hidden: hidden_skills(config) }.index().into_iter().map(|s| s.name).collect()
    }

    #[test]
    fn a_feature_that_is_off_hides_its_skill_from_the_model() {
        let mut config = Config::default();
        config.browser.enabled = false;
        config.vault.enabled = false;
        assert_eq!(names(&config), ["other"]);

        let filtered = FilteredSkills { inner: Arc::new(Two), hidden: hidden_skills(&config) };
        // The vault says how to turn it on; the browser skill reads as one that does not exist.
        let vault = filtered.load(VAULT_SKILL).unwrap_err().to_string();
        assert!(vault.contains("is disabled") && vault.contains("config.toml"), "{vault}");
        let browser = filtered.load(BROWSER_SKILL).unwrap_err().to_string();
        assert!(browser.contains("No skill named"), "{browser}");
        assert_eq!(filtered.load("other").unwrap(), "body of other");
        assert_eq!(filtered.approval_policy("other").as_deref(), Some("policy for other"));
        assert_eq!(filtered.approval_policy(BROWSER_SKILL), None);
        assert_eq!(filtered.approval_policy(VAULT_SKILL), None);

        config.vault.enabled = true;
        assert_eq!(names(&config), [VAULT_SKILL, "other"]);
        config.browser.enabled = true;
        // The Space tools are off until asked for, and their skill says how to turn them on.
        assert!(!config.spaces.tools);
        let filtered = FilteredSkills { inner: Arc::new(Two), hidden: hidden_skills(&config) };
        assert!(filtered.load(SPACES_SKILL).unwrap_err().to_string().contains("is disabled"));
        config.spaces.tools = true;
        // Root is off until its owner turns it on, and its skill then reads as not there.
        assert!(!config.sudo.enabled);
        assert_eq!(names(&config), [BROWSER_SKILL, VAULT_SKILL, "other"]);
        let filtered = FilteredSkills { inner: Arc::new(Two), hidden: hidden_skills(&config) };
        assert!(filtered.load(ROOT_SKILL).unwrap_err().to_string().contains("No skill named"));
        config.sudo.enabled = true;
        // Sub-agents are off until asked for, and their skill says how to turn them on.
        let filtered = FilteredSkills { inner: Arc::new(Two), hidden: hidden_skills(&config) };
        assert!(filtered.load(SUBAGENTS_SKILL).unwrap_err().to_string().contains("is disabled"));
        config.subagents.enabled = true;
        config.computer.enabled = true;
        assert!(hidden_skills(&config).is_empty());
    }

    #[tokio::test]
    async fn load_skill_says_about_a_hidden_skill_what_the_skill_tools_say() {
        use omakai_core::{CancellationToken, ToolCtx};
        // The vault, Spaces and sub-agents are off and say so; root is off and reads as not there.
        let config = Config::default();
        let hidden = hidden_skills(&config);
        let refusal = |name: &str| hidden.iter().find(|h| h.name == name).map(Hidden::refusal).unwrap();
        let tool = omakai_skills::load_skill_tool(Arc::new(FilteredSkills { inner: Arc::new(Two), hidden: hidden_skills(&config) }));
        let ctx = ToolCtx::new("s", std::path::PathBuf::from("/"), CancellationToken::new());
        let load = |name: &'static str| {
            let (tool, ctx) = (tool.clone(), ctx.clone());
            async move { tool.call(serde_json::json!({ "name": name }), &ctx).await }
        };

        for name in [COMPUTER_SKILL, VAULT_SKILL, SPACES_SKILL, SUBAGENTS_SKILL] {
            let out = load(name).await;
            assert!(out.is_error);
            assert_eq!(out.content, refusal(name), "{name}");
            assert!(out.content.contains("is disabled"), "{}", out.content);
        }

        // Word for word what a name that was never a skill gets, apart from the name.
        let root = load(ROOT_SKILL).await;
        let never = load("never-installed").await;
        assert!(root.is_error && never.is_error);
        assert_eq!(root.content.replace(ROOT_SKILL, "never-installed"), never.content);
        assert!(root.content.starts_with(&format!("No skill named '{ROOT_SKILL}'.")), "{}", root.content);
        assert!(!root.content.contains("disabled") && !root.content.contains("sudo"), "{}", root.content);
    }

    #[cfg(unix)]
    #[test]
    fn spaces_artifact_provider_blocks_symlink_escapes_across_files_spaces_and_history() {
        use omakai_browser::ArtifactProvider;
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let spaces_root = dir.path().join("spaces");
        let outside = dir.path().join("outside.txt");
        std::fs::write(&outside, "top-secret").unwrap();

        let spaces = Arc::new(omakai_spaces::Spaces::new(spaces_root.clone()));
        spaces.create_space("alpha", "Alpha", None, None).unwrap();
        spaces.create_space("beta", "Beta", None, None).unwrap();
        spaces.write_artifact("alpha", "note", "md", None, "v1\n", None).unwrap();
        spaces.write_artifact("alpha", "note", "md", None, "v2\n", None).unwrap();
        spaces.write_artifact("beta", "secret", "txt", None, "beta-only", None).unwrap();

        let provider = SpacesArtifactProvider(spaces.clone());
        assert_eq!(provider.read_file("alpha", "note.md").unwrap().bytes, b"v2\n");
        assert!(provider.diff_file("alpha", "note.md").unwrap().contains("+ v2"));

        // 1. Symlinked file inside alpha/artifacts pointing outside spaces root.
        let escape_file = spaces_root.join("alpha/artifacts/leak.txt");
        symlink(&outside, &escape_file).unwrap();
        assert!(provider.read_file("alpha", "leak.txt").is_none());
        assert!(provider.diff_file("alpha", "leak.txt").is_none());

        // 2. Symlinked artifacts/.history revision file pointing outside alpha/artifacts/.history.
        let hist_v1 = spaces_root.join("alpha/artifacts/.history/note.v1.md");
        std::fs::remove_file(&hist_v1).unwrap();
        symlink(&outside, &hist_v1).unwrap();
        assert!(provider.diff_file("alpha", "note.md").is_none());

        // 3. Symlinked artifacts/ directory pointing to another Space's artifacts/.
        spaces.create_space("gamma", "Gamma", None, None).unwrap();
        let gamma_art = spaces_root.join("gamma/artifacts");
        std::fs::remove_dir_all(&gamma_art).unwrap();
        symlink(spaces_root.join("beta/artifacts"), &gamma_art).unwrap();
        assert!(provider.read_file("gamma", "secret.txt").is_none());
    }

    #[test]
    fn the_remote_viewer_is_told_no_path_on_this_machine() {
        use omakai_browser::ArtifactProvider;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("spaces");
        let spaces = Arc::new(omakai_spaces::Spaces::new(root.clone()));
        let cwd = dir.path().join("project");
        std::fs::create_dir_all(&cwd).unwrap();
        spaces.create_space("alpha", "Alpha", Some(cwd.to_string_lossy().into_owned()), None).unwrap();
        spaces.write_artifact("alpha", "note", "md", Some("A title"), "hello\n", Some("a summary")).unwrap();

        let json = SpacesArtifactProvider(spaces).space_json("alpha").unwrap();
        let text = json.to_string();
        let tmp = dir.path().to_string_lossy().into_owned();
        assert!(!text.contains(&tmp), "an absolute path reached the viewer: {text}");
        assert!(!text.contains("path") && !text.contains("cwd"), "{text}");
        assert_eq!(json["space"], serde_json::json!({ "name": "alpha" }));
        let art = &json["artifacts"][0];
        let mut keys: Vec<&str> = art.as_object().unwrap().keys().map(String::as_str).collect();
        keys.sort_unstable();
        assert_eq!(keys, ["bytes", "format", "name", "updated_at", "version"]);
        assert_eq!((art["name"].as_str(), art["format"].as_str(), art["version"].as_u64(), art["bytes"].as_u64()), (Some("note"), Some("md"), Some(1), Some(6)));
    }

    #[tokio::test]
    async fn computer_desktop_provider_enforces_emergency_stop_pending_locks_and_owner_scoped_approvals() {
        use omakai_browser::DesktopProvider;
        use omakai_core::{Approver, SecretRequester};
        use omakai_proto::{Approval, Decision, SecretRequest};

        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(omakai_agent::Store::open(&dir.path().join("omakai.db")).unwrap());
        let mut config = Config::default();
        config.approvals.timeout_secs = 0;
        config.approvals.channel_timeout_secs = 0;
        config.approvals.notify = false;
        let hub = Hub::new_in(&config, dir.path());
        let computer = omakai_computer::ComputerHost::new(&config);
        hub.attach_computer(computer.clone());

        let provider = ComputerDesktopProvider {
            computer: computer.clone(),
            hub: hub.clone(),
            daemon: std::sync::Weak::new(),
        };

        // 1. Emergency stop blocks agent input AND remote viewer input; releasing takeover cannot clear it.
        provider.take_viewer_control("telegram").unwrap();
        assert!(provider.is_paused());
        assert!(computer.is_paused());
        assert!(provider.can_viewer_inject("telegram"));
        assert!(!provider.can_viewer_inject("whatsapp"));
        // Another viewer cannot pass the provider-side owner check (no TOCTOU window).
        assert!(provider.viewer_input_token("whatsapp").is_err());
        assert!(provider.viewer_input_token("telegram").is_ok());

        // dry_run refuses remote input inside the provider too.
        let mut dry_cfg = config.clone();
        dry_cfg.computer.dry_run = true;
        let dry_provider = ComputerDesktopProvider {
            computer: omakai_computer::ComputerHost::new(&dry_cfg),
            hub: hub.clone(),
            daemon: std::sync::Weak::new(),
        };
        assert!(dry_provider.viewer_input_token("telegram").is_err());

        provider.emergency_stop();
        assert!(provider.is_paused());
        assert!(computer.is_paused());
        assert!(provider.is_emergency_stopped());
        assert!(!provider.can_viewer_inject("telegram"));
        assert!(provider.dispatch_click("telegram", 0.5, 0.5, "left", false).await.is_err());
        assert!(provider.dispatch_text("telegram", "hello").await.is_err());

        assert!(provider.release_viewer_control("telegram").is_err());
        assert!(provider.is_emergency_stopped());
        assert!(computer.is_paused());

        provider.resume_emergency_stop();
        assert!(!provider.is_emergency_stopped());
        assert!(!computer.is_paused());

        // 2. Owner-scoped approvals + cross-session pending approval/secret lock on remote input.
        let tg_sess = store.create_session("sys", &[], &omakai_agent::Origin::Channel("telegram".into())).unwrap().id;
        let wa_sess = store.create_session("sys", &[], &omakai_agent::Origin::Channel("whatsapp".into())).unwrap().id;
        let desk_sess = store.create_session("sys", &[], &omakai_agent::Origin::Desktop).unwrap().id;

        assert!(hub.begin_channel(&tg_sess, "telegram"));
        assert!(hub.begin_channel(&wa_sess, "whatsapp"));
        assert!(hub.begin(&desk_sess));

        let tg_wait = {
            let h = hub.clone();
            let s = tg_sess.clone();
            tokio::spawn(async move {
                h.request(Approval {
                    id: "ap-tg".into(),
                    session: s,
                    tool: "computer__click".into(),
                    summary: "click button".into(),
                    reason: "desktop click".into(),
                    always_ask: false,
                    once_only: false,
                    site: None,
                    channel: None,
                })
                .await
            })
        };
        let wa_wait = {
            let h = hub.clone();
            let s = wa_sess.clone();
            tokio::spawn(async move {
                h.request(Approval {
                    id: "ap-wa".into(),
                    session: s,
                    tool: "computer__key".into(),
                    summary: "key Enter".into(),
                    reason: "terminal".into(),
                    always_ask: true,
                    once_only: true,
                    site: None,
                    channel: None,
                })
                .await
            })
        };
        let desk_wait = {
            let h = hub.clone();
            let s = desk_sess.clone();
            tokio::spawn(async move {
                h.request(Approval {
                    id: "ap-desk".into(),
                    session: s,
                    tool: "shell".into(),
                    summary: "echo hi".into(),
                    reason: "shell".into(),
                    always_ask: false,
                    once_only: false,
                    site: None,
                    channel: None,
                })
                .await
            })
        };

        // Wait until all three pending approvals are registered in the hub.
        for _ in 0..50 {
            if provider.pending_approvals(Some("telegram")).len() == 1
                && provider.pending_approvals(Some("whatsapp")).len() == 1
                && hub.has_other_pending_approval_or_secret("telegram")
            {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }

        // While desktop or whatsapp has a pending approval, telegram takeover input is locked out!
        provider.take_viewer_control("telegram").unwrap();
        assert!(hub.has_other_pending_approval_or_secret("telegram"));
        assert!(
            provider.viewer_input_token("telegram").is_err(),
            "remote input must be refused while another session has a pending approval"
        );

        // Unscoped call fails closed.
        assert!(provider.pending_approvals(None).is_empty());
        assert!(provider.resolve_approval(None, "ap-tg", Decision::Allow).is_err());

        // Telegram sees only ap-tg (with allow_always=true because once_only=false).
        let tg_list = provider.pending_approvals(Some("telegram"));
        assert_eq!(tg_list.len(), 1);
        assert_eq!(tg_list[0].id, "ap-tg");
        assert!(tg_list[0].allow_always);

        // WhatsApp sees only ap-wa (with allow_always=false because once_only=true and site=None).
        let wa_list = provider.pending_approvals(Some("whatsapp"));
        assert_eq!(wa_list.len(), 1);
        assert_eq!(wa_list[0].id, "ap-wa");
        assert!(!wa_list[0].allow_always);

        // Telegram cannot resolve WhatsApp's or Desktop's approvals.
        assert!(provider.resolve_approval(Some("telegram"), "ap-wa", Decision::Allow).is_err());
        assert!(provider.resolve_approval(Some("telegram"), "ap-desk", Decision::Allow).is_err());

        // WhatsApp cannot use AllowSession on a once_only keyboard approval.
        assert!(provider.resolve_approval(Some("whatsapp"), "ap-wa", Decision::AllowSession).is_err());

        // Resolve whatsapp and desktop approvals; now only telegram's own approval remains,
        // so telegram is no longer blocked by another session's approval.
        assert!(provider.resolve_approval(Some("whatsapp"), "ap-wa", Decision::Deny).is_ok());
        assert_eq!(wa_wait.await.unwrap(), Decision::Deny);
        assert!(hub.resolve("ap-desk", Decision::Allow));
        assert_eq!(desk_wait.await.unwrap(), Decision::Allow);
        assert!(!hub.has_other_pending_approval_or_secret("telegram"));
        assert!(provider.viewer_input_token("telegram").is_ok());

        // A pending desktop secret ALSO locks out telegram remote input until resolved.
        let sec_wait = {
            let h = hub.clone();
            let s = desk_sess.clone();
            tokio::spawn(async move {
                h.request_secret(
                    SecretRequest {
                        id: "sec-desk".into(),
                        session: s,
                        name: "gh".into(),
                        kind: "token".into(),
                        origin: None,
                        username: None,
                        env_var: None,
                        prompt: "Enter token".into(),
                    },
                    omakai_core::CancellationToken::new(),
                )
                .await
            })
        };
        for _ in 0..50 {
            if hub.has_pending_secret("sec-desk") {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        assert!(hub.has_other_pending_approval_or_secret("telegram"));
        assert!(provider.viewer_input_token("telegram").is_err());
        assert!(hub.resolve_secret("sec-desk", omakai_core::SecretOutcome::Cancelled));
        let _ = sec_wait.await.unwrap();
        assert!(!hub.has_other_pending_approval_or_secret("telegram"));

        assert!(provider.resolve_approval(Some("telegram"), "ap-tg", Decision::AllowSession).is_ok());
        assert_eq!(tg_wait.await.unwrap(), Decision::AllowSession);
        provider.release_viewer_control("telegram").unwrap();

        hub.end(&tg_sess);
        hub.end(&wa_sess);
        hub.end(&desk_sess);
    }

    #[test]
    fn parse_superwhisper_read_keeps_polling_when_session_matches_without_text_yet() {
        // In-progress JSON matching session_id without a string text/raw/transcript must return None (keep polling).
        assert_eq!(parse_superwhisper_read(r#"{"session_id":42,"status":"processing"}"#, 42), None);
        assert_eq!(parse_superwhisper_read(r#"{"session_id":42,"text":null}"#, 42), None);
        assert_eq!(parse_superwhisper_read("null", 42), None);
        assert_eq!(parse_superwhisper_read(r#"{"session_id":99,"text":"other"}"#, 42), None);

        // Once text/raw/transcript string arrives, return Ok.
        assert_eq!(
            parse_superwhisper_read(r#"{"session_id":42,"text":"  open firefox  "}"#, 42),
            Some(Ok("open firefox".into()))
        );
        assert_eq!(
            parse_superwhisper_read(r#"{"session_id":42,"raw":"hello"}"#, 42),
            Some(Ok("hello".into()))
        );
        assert_eq!(
            parse_superwhisper_read(r#"{"session_id":42,"transcript":"hi"}"#, 42),
            Some(Ok("hi".into()))
        );
        // Non-empty error returns Err.
        assert!(matches!(
            parse_superwhisper_read(r#"{"session_id":42,"error":"boom"}"#, 42),
            Some(Err(_))
        ));
    }

    async fn read_http_request(stream: &mut tokio::net::TcpStream) -> String {
        use tokio::io::AsyncReadExt;
        let mut req_bytes = Vec::new();
        let mut buf = [0u8; 4096];
        let mut content_len: Option<usize> = None;
        let mut header_end: Option<usize> = None;
        loop {
            let n = stream.read(&mut buf).await.unwrap();
            if n == 0 {
                break;
            }
            req_bytes.extend_from_slice(&buf[..n]);
            if header_end.is_none()
                && let Some(pos) = req_bytes.windows(4).position(|w| w == b"\r\n\r\n")
            {
                header_end = Some(pos + 4);
                let hdr = String::from_utf8_lossy(&req_bytes[..pos]);
                for line in hdr.lines() {
                    if let Some((k, v)) = line.split_once(':')
                        && k.eq_ignore_ascii_case("content-length")
                    {
                        content_len = v.trim().parse().ok();
                    }
                }
            }
            if let (Some(end), Some(len)) = (header_end, content_len)
                && req_bytes.len() >= end + len
            {
                break;
            }
        }
        String::from_utf8_lossy(&req_bytes).into_owned()
    }

    #[tokio::test]
    async fn synthesize_desktop_tts_parses_keystone_json_and_yaml_keys_and_ref_audio() {
        use tokio::io::AsyncWriteExt;

        let home = tempfile::tempdir().unwrap();
        let cred_dir = home.path().join(".local/state/keystone/identity");
        std::fs::create_dir_all(&cred_dir).unwrap();
        std::fs::write(cred_dir.join("credentials"), r#"{"api_key": "ks-desktop-json"}"#).unwrap();
        std::fs::write(cred_dir.join("yaml.key"), "api_key: 'ks-desktop-yaml'\n").unwrap();

        let voices_dir = home.path().join("voices");
        std::fs::create_dir_all(&voices_dir).unwrap();
        let ref_wav = omakai_core::audio::pcm16_to_wav(&[1, 2, 3, 4], 16000, 1);
        std::fs::write(voices_dir.join("desk.wav"), &ref_wav).unwrap();
        let expected_ref = format!("data:audio/wav;base64,{}", omakai_core::image::encode_base64(&ref_wav));

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let seen_srv = seen.clone();
        let srv = tokio::spawn(async move {
            // 1 & 2: succeed with raw PCM16; 3: fail with HTTP 500 + >240 multi-byte UTF-8 chars.
            for idx in 0..3 {
                let (mut stream, _) = listener.accept().await.unwrap();
                let raw = read_http_request(&mut stream).await;
                seen_srv.lock().unwrap().push(raw);
                if idx < 2 {
                    let pcm = [0u8; 16];
                    let head = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: audio/pcm\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        pcm.len()
                    );
                    stream.write_all(head.as_bytes()).await.unwrap();
                    stream.write_all(&pcm).await.unwrap();
                } else {
                    let body = "é".repeat(300);
                    let head = format!(
                        "HTTP/1.1 500 Internal Server Error\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    stream.write_all(head.as_bytes()).await.unwrap();
                    stream.write_all(body.as_bytes()).await.unwrap();
                }
            }
        });

        let voice_off = omakai_core::config::TtsConfig::default();

        // 1. Keystone JSON key file + ~/ ref_audio + ref_text
        let cfg_json = omakai_core::config::ComputerConfig {
            tts_url: format!("http://{addr}/v1"),
            tts_model: "fishaudio/s2-pro".into(),
            tts_api_key_file: "~/.local/state/keystone/identity/credentials".into(),
            tts_ref_audio: "~/voices/desk.wav".into(),
            tts_ref_text: "Desktop clone prompt.".into(),
            ..Default::default()
        };
        let out = synthesize_desktop_tts_in(&cfg_json, &voice_off, "Opened Firefox.", home.path()).await;
        match out {
            DesktopTtsOutcome::Audio { base64, mime, source } => {
                assert_eq!(mime, "audio/wav");
                assert_eq!(source, "fishaudio/s2-pro");
                assert!(!base64.is_empty());
            }
            other => panic!("expected audio, got {other:?}"),
        }

        // 2. YAML key file
        let cfg_yaml = omakai_core::config::ComputerConfig {
            tts_url: format!("http://{addr}/v1/audio/speech"),
            tts_model: "fishaudio/s2-pro".into(),
            tts_api_key_file: "~/.local/state/keystone/identity/yaml.key".into(),
            ..Default::default()
        };
        let out_yaml = synthesize_desktop_tts_in(&cfg_yaml, &voice_off, "Done.", home.path()).await;
        assert!(matches!(out_yaml, DesktopTtsOutcome::Audio { .. }), "{out_yaml:?}");

        // 3. Multi-byte UTF-8 error snippet truncation (MSRV 1.90 char-boundary safe)
        let out_err = synthesize_desktop_tts_in(&cfg_yaml, &voice_off, "Boom.", home.path()).await;
        match out_err {
            DesktopTtsOutcome::Failed(msg) => {
                assert!(msg.contains("500"), "{msg}");
                assert_eq!(msg.matches('é').count(), 240, "{msg}");
            }
            other => panic!("expected failed outcome, got {other:?}"),
        }

        srv.await.unwrap();
        let reqs = seen.lock().unwrap();
        assert_eq!(reqs.len(), 3);

        let (hdr1, body1) = reqs[0].split_once("\r\n\r\n").unwrap();
        assert!(hdr1.starts_with("POST /v1/audio/speech HTTP/1.1"), "{hdr1}");
        assert!(
            hdr1.lines().any(|l| l.eq_ignore_ascii_case("authorization: Bearer ks-desktop-json")),
            "{hdr1}"
        );
        let j1: serde_json::Value = serde_json::from_str(body1).unwrap();
        assert_eq!(j1["ref_audio"], expected_ref);
        assert_eq!(j1["ref_text"], "Desktop clone prompt.");

        let (hdr2, _) = reqs[1].split_once("\r\n\r\n").unwrap();
        assert!(hdr2.starts_with("POST /v1/audio/speech HTTP/1.1"), "{hdr2}");
        assert!(
            hdr2.lines().any(|l| l.eq_ignore_ascii_case("authorization: Bearer ks-desktop-yaml")),
            "{hdr2}"
        );
    }

    #[tokio::test]
    async fn synthesize_desktop_tts_falls_back_to_voice_tts_when_computer_tts_url_is_empty() {
        use std::path::PathBuf;
        use tokio::io::AsyncWriteExt;

        let home = tempfile::tempdir().unwrap();
        let cred_dir = home.path().join(".local/state/keystone/identity");
        std::fs::create_dir_all(&cred_dir).unwrap();
        std::fs::write(cred_dir.join("credentials"), r#"{"api_key":"ks-voice-fallback"}"#).unwrap();

        let voices_dir = home.path().join("voices");
        std::fs::create_dir_all(&voices_dir).unwrap();
        let ref_wav = omakai_core::audio::pcm16_to_wav(&[5, 6, 7, 8], 16000, 1);
        std::fs::write(voices_dir.join("fallback.wav"), &ref_wav).unwrap();
        let expected_ref = format!("data:audio/wav;base64,{}", omakai_core::image::encode_base64(&ref_wav));

        // When both [computer] tts_url is empty and [voice.tts] enabled = false -> Unconfigured.
        let comp_empty = omakai_core::config::ComputerConfig::default();
        let voice_off = omakai_core::config::TtsConfig::default();
        assert_eq!(
            synthesize_desktop_tts_in(&comp_empty, &voice_off, "Hello.", home.path()).await,
            DesktopTtsOutcome::Unconfigured
        );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let seen = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
        let seen_srv = seen.clone();
        let srv = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            *seen_srv.lock().unwrap() = read_http_request(&mut stream).await;
            let pcm = [0u8; 16];
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: audio/pcm\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                pcm.len()
            );
            stream.write_all(head.as_bytes()).await.unwrap();
            stream.write_all(&pcm).await.unwrap();
        });

        let voice_on = omakai_core::config::TtsConfig {
            enabled: true,
            base_url: format!("http://{addr}/v1/audio/speech"),
            model: "fishaudio/s2-pro".into(),
            api_key_file: Some(PathBuf::from("~/.local/state/keystone/identity/credentials")),
            ref_audio: "~/voices/fallback.wav".into(),
            ref_text: "Fallback reference transcript.".into(),
            ..Default::default()
        };

        let out = synthesize_desktop_tts_in(&comp_empty, &voice_on, "Spoken via voice.tts fallback.", home.path()).await;
        match out {
            DesktopTtsOutcome::Audio { base64, mime, source } => {
                assert_eq!(mime, "audio/wav");
                assert_eq!(source, "fishaudio/s2-pro");
                assert!(!base64.is_empty());
            }
            other => panic!("expected fallback audio, got {other:?}"),
        }

        srv.await.unwrap();
        let req = seen.lock().unwrap();
        let (hdr, body) = req.split_once("\r\n\r\n").unwrap();
        assert!(hdr.starts_with("POST /v1/audio/speech HTTP/1.1"), "{hdr}");
        assert!(
            hdr.lines().any(|l| l.eq_ignore_ascii_case("authorization: Bearer ks-voice-fallback")),
            "{hdr}"
        );
        let j: serde_json::Value = serde_json::from_str(body).unwrap();
        assert_eq!(j["model"], "fishaudio/s2-pro");
        assert_eq!(j["ref_audio"], expected_ref);
        assert_eq!(j["ref_text"], "Fallback reference transcript.");
    }
}
