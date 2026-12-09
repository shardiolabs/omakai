//! `omakaid`: the per-user Omakai daemon. It owns no behaviour of its own; it serves the
//! protocol in `omakai-proto` over a unix socket and routes each call to the crate that does the work.

mod hub;
pub mod keeper;
mod server;

pub use hub::Hub;
pub use server::{Daemon, Parts};

use anyhow::{Context, Result};
use omakai_core::{Config, ModelManager, SkillMeta, SkillSource, paths};
use std::sync::Arc;

/// Hides feature-gated skills (such as `browser-navigation` while `[browser] enabled = false`)
/// so disabled features add nothing to the fixed system prompt or skill index.
struct FilteredSkills {
    inner: Arc<dyn SkillSource>,
    hidden: &'static str,
}

impl SkillSource for FilteredSkills {
    fn index(&self) -> Vec<SkillMeta> {
        self.inner.index().into_iter().filter(|s| s.name != self.hidden).collect()
    }

    fn load(&self, name: &str) -> Result<String> {
        if name == self.hidden {
            anyhow::bail!("No skill named '{name}'. Run `omakai skill list` to see the installed skills.");
        }
        self.inner.load(name)
    }

    fn reload(&self) -> Result<()> {
        self.inner.reload()
    }
}

pub struct Built {
    pub daemon: Arc<Daemon>,
    pub mcp: Arc<omakai_mcp::McpHost>,
    pub hub: Arc<Hub>,
    pub browser: Arc<omakai_browser::BrowserHost>,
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
    let browser = omakai_browser::BrowserHost::new(&config);
    let raw_skills: Arc<dyn SkillSource> = if config.skills.include_omarchy {
        omakai_skills::Skills::discover()?
    } else {
        // The user's skills, `~/.agents/skills`, and the ones bundled with Omakai.
        let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
        let mut dirs = vec![paths::config_dir().join("skills")];
        dirs.extend(home.map(|h| h.join(".agents/skills")));
        dirs.push(paths::system_share_dir().join("skills"));
        omakai_skills::Skills::without_omarchy(dirs)?
    };
    let skills: Arc<dyn SkillSource> = if config.browser.enabled {
        raw_skills
    } else {
        Arc::new(FilteredSkills { inner: raw_skills, hidden: "browser-navigation" })
    };

    let (mut core_tools, hints) = omakai_omarchy::core_tools_and_hints(&config).await;
    core_tools.push(omakai_skills::load_skill_tool(skills.clone()));

    let store = Arc::new(omakai_agent::Store::open(&paths::state_dir().join("omakai.db"))?);
    let spaces = Arc::new(omakai_spaces::Spaces::default_dir());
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
    let spaces_host = omakai_spaces::SpacesHost::new_with_base_url(spaces.clone(), artifacts_url);
    let spaces_for_ctx = spaces.clone();
    let agent = Arc::new(omakai_agent::Agent::new(omakai_agent::AgentDeps {
        config: config.clone(),
        store,
        models: models.clone(),
        core_tools,
        deferred: vec![mcp.clone(), browser.clone(), spaces_host],
        skills: skills.clone(),
        approver: hub.clone(),
        hints: Some(hints),
        context: Arc::new(|| Box::pin(omakai_omarchy::desktop_context())),
        space_context: Some(Arc::new(move |name: &str| {
            spaces_for_ctx.context_block(name).unwrap_or_default()
        })),
    }));

    let keeper = {
        let model_config = config.model.clone();
        let config = config.clone();
        let preferred = Box::new(move || omakai_model::preferred_recipe(&config, &omakai_model::Dirs::from_env()));
        keeper::Keeper::new(models.clone(), hub.clone(), model_config, preferred, paths::state_dir().join("keep"))
    };
    let daemon =
        Daemon::new(Parts { config: config.clone(), hub: hub.clone(), agent: agent.clone(), models: models.clone(), mcp: mcp.clone(), skills, keeper: keeper.clone() });
    Ok(Built { daemon, mcp, hub, browser, models, config, agent, keeper, _artifact_server: artifact_server })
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
