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
    // what holds there instead.
    if !config.sudo.enabled || config.sudo.all {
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

/// The sources of deferred tools, in the order they are searched: the MCP servers, then
/// Omakai's own (`built_in`: the browser, the vault, the self tools; `spaces` when its
/// tools are on). The MCP host goes through `Shadowed` with every built-in source, so no
/// server's tool can take the name of a built-in one, whatever the order here.
fn deferred_tools(
    mcp: Arc<dyn omakai_core::ToolProvider>,
    built_in: Vec<Arc<dyn omakai_core::ToolProvider>>,
    spaces: Option<Arc<dyn omakai_core::ToolProvider>>,
) -> Vec<Arc<dyn omakai_core::ToolProvider>> {
    let mut own = built_in;
    own.extend(spaces);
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
    models: Arc<dyn ModelManager>,
    config: Config,
    agent: Arc<omakai_agent::Agent>,
    keeper: Arc<keeper::Keeper>,
    _artifact_server: Option<omakai_spaces::ArtifactServer>,
}

/// Wire every crate together from the directories in `paths`.
pub async fn build(config: Config) -> Result<Built> {
    for dir in [paths::config_dir(), paths::data_dir(), paths::state_dir()] {
        std::fs::create_dir_all(&dir).with_context(|| format!("cannot create {}", dir.display()))?;
    }

    let hub = Hub::new(&config);
    let models = omakai_model::manager(&config).await?;
    let mcp = omakai_mcp::McpHost::start(&config).await?;
    let vault_store = Arc::new(omakai_vault::Vault::default_paths());
    let login_provider = config
        .vault
        .enabled
        .then(|| Arc::new(VaultLoginProvider(vault_store.clone())) as Arc<dyn omakai_browser::LoginProvider>);
    let browser = omakai_browser::BrowserHost::new_with_logins(&config, login_provider);
    browser.remove_stale_tailscale_rule();
    let skills = omakai_skills::Skills::from_config(&config)?;
    // What the model sees. The daemon keeps the unfiltered source for `omakai skill`.
    let hidden = hidden_skills(&config);
    let model_skills: Arc<dyn SkillSource> =
        if hidden.is_empty() { skills.clone() } else { Arc::new(FilteredSkills { inner: skills.clone(), hidden }) };

    let (mut core_tools, hints) = omakai_omarchy::core_tools_and_hints(&config).await;
    if config.sudo.enabled && config.sudo.full_update {
        // A daemon killed during a full update never closed root again. In a task of its
        // own: starting must not wait for `sudo`.
        let config = config.clone();
        tokio::spawn(async move { omakai_omarchy::close_stale_update_window(&config).await });
    }
    core_tools.push(omakai_skills::load_skill_tool(model_skills.clone()));

    let store = Arc::new(omakai_agent::Store::open(&paths::state_dir().join("omakai.db"))?);
    if store.origin_was_added() {
        adopt_channel_sessions(&store);
    }
    let vault = omakai_vault::VaultHost::with_vault_and_requester(&config, vault_store.clone(), Some(hub.clone()));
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
    // With the Space tools off, the model is offered nothing about Spaces: the answers of
    // `find_tools` stay what they were.
    let deferred = deferred_tools(
        mcp.clone(),
        vec![browser.clone(), computer.clone(), vault, Arc::new(self_tools.clone())],
        config.spaces.tools.then_some(spaces_host as Arc<dyn omakai_core::ToolProvider>),
    );
    let spaces_for_ctx = spaces.clone();
    let spaces_for_taint = spaces.clone();
    let judge = Arc::new(omakai_model::CapyctlDecisionJudge::from_config(&config.approvals.decision, &config.capyctl));
    let agent = Arc::new(
        omakai_agent::Agent::new(omakai_agent::AgentDeps {
            config: config.clone(),
            store,
            models: models.clone(),
            core_tools,
            deferred,
            skills: model_skills,
            approver: hub.clone(),
            hints: Some(hints),
            context: Arc::new(|| Box::pin(omakai_omarchy::desktop_context())),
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
        vault: vault_store,
        keeper: keeper.clone(),
        switches,
    });
    if let Some(channels) = daemon.channels() {
        self_tools.set_channels(channels);
    }
    if let Some(ref srv) = artifact_server {
        let daemon_weak = Arc::downgrade(&daemon);
        srv.set_ask_handler(Arc::new(move |space, text, images| {
            let daemon_weak = daemon_weak.clone();
            Box::pin(async move {
                let Some(daemon) = daemon_weak.upgrade() else {
                    return Err("daemon is shutting down".into());
                };
                daemon.prompt_from_web(space, text, images).await
            })
        }));
    }
    browser.set_mode_provider(Arc::new(DaemonModeProvider(Arc::downgrade(&daemon))));
    browser.set_approval_provider(Arc::new(DaemonApprovalProvider(hub.clone())));
    Ok(Built { daemon, mcp, hub, browser, computer, models, config, agent, keeper, _artifact_server: artifact_server })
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

#[cfg(test)]
mod tests {
    use super::*;

    struct Two;

    impl SkillSource for Two {
        fn index(&self) -> Vec<SkillMeta> {
            [BROWSER_SKILL, VAULT_SKILL, ROOT_SKILL, "other"]
                .into_iter()
                .map(|name| SkillMeta { name: name.into(), description: String::new(), path: Default::default() })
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
}
