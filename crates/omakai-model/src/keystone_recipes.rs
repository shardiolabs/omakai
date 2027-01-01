//! Keystone recipes as a model provider: a recipe is a deployment Keystone starts and stops.

use crate::keystone::{Deployment, Keystone};
use crate::provider::{FALLBACK_CONTEXT, KeySource, Provider, Serving, Up, is_timed_out, say};
use crate::recipe::{Dirs, Hardware, Recipe, Weights, discover};
use anyhow::{Context, Result, anyhow, bail};
use async_trait::async_trait;
use omakai_core::{Agreement, Config, SwitchProgress};
use omakai_proto::RecipeInfo;
use tokio::sync::mpsc;

pub(crate) struct KeystoneRecipes {
    pub config: Config,
    pub dirs: Dirs,
    pub hardware: Hardware,
    pub keystone: Keystone,
    /// The custom engine digest each recipe's switch was agreed to with, set by `prepare`
    /// and read by `start`, which registers the engine. `start` reads the manifest again,
    /// so one changed in between is refused there too.
    engines_agreed: std::sync::Mutex<std::collections::HashMap<String, String>>,
}

impl KeystoneRecipes {
    pub fn new(config: &Config, dirs: Dirs, hardware: Hardware) -> Self {
        Self { keystone: Keystone::new(&config.keystone), config: config.clone(), dirs, hardware, engines_agreed: Default::default() }
    }

    fn recipes(&self) -> Vec<Recipe> {
        discover(&self.dirs, &self.config.model.recipe_dirs)
    }

    fn recipe(&self, name: &str) -> Result<Recipe> {
        self.recipes().into_iter().find(|r| r.name == name).ok_or_else(|| anyhow!("There is no Keystone recipe named `{name}`."))
    }

    fn reach(&self, recipe: &Recipe, deployments: &[Deployment]) -> Serving {
        let from_keystone = deployments.iter().find(|d| d.name == recipe.name).and_then(|d| d.context_tokens);
        let context_tokens = recipe.context_tokens.or(from_keystone).unwrap_or_else(|| {
            tracing::warn!("recipe {} states no context size; assuming {FALLBACK_CONTEXT} tokens", recipe.name);
            FALLBACK_CONTEXT
        });
        Serving {
            name: recipe.name.clone(),
            base_url: self.config.keystone.base_url.clone(),
            key: self.config.keystone.api_key_file.clone().map_or(KeySource::None, KeySource::File),
            model: recipe.name.clone(),
            context_tokens,
            prefer_models: Vec::new(),
            location: "local".into(),
            fallbacks: Vec::new(),
            skipped_fallbacks: Vec::new(),
            first_token_timeout_secs: None,
            breaker_failures: None,
        }
    }

    /// Refuse a switch that would register a custom engine nobody agreed to: one from a
    /// recipe that did not ship with Omakai, whose deployment Keystone does not have yet.
    /// Settled here, before the running model is stopped.
    async fn agree_engine(&self, recipe: &Recipe, engine_ok: Option<&str>) -> Result<()> {
        let Some(engine) = recipe.unread_engine()? else { return Ok(()) };
        // A deployment that exists registers nothing. When Keystone cannot say, it might.
        let deployed = self.keystone.list().await.is_ok_and(|known| known.iter().any(|d| d.name == recipe.name));
        if deployed {
            return Ok(());
        }
        if engine_ok != Some(engine.digest.as_str()) {
            bail!("{}", recipe.engine_refusal(&engine));
        }
        self.engines_agreed.lock().unwrap_or_else(|e| e.into_inner()).insert(recipe.name.clone(), engine.digest);
        Ok(())
    }

    async fn download(&self, recipe: &Recipe, download_ok: Option<&str>, progress: &mpsc::Sender<SwitchProgress>) -> Result<()> {
        if recipe.downloaded() {
            return Ok(());
        }
        // A recipe from anywhere but Omakai's own package brings a command nobody here
        // has read. It runs only when the person was shown exactly this command and
        // agreed, which the CLI does in a terminal; a picker, the bar or a wake cannot.
        if let Some(command) = recipe.unread_download()
            && download_ok != Some(command)
        {
            bail!("{}", recipe.download_refusal(command));
        }
        let missing = recipe.check_path.as_ref().map(|p| p.display().to_string()).unwrap_or_default();
        let Some(command) = &recipe.download_command else {
            bail!(
                "The model for {} is not downloaded ({missing} is missing) and the recipe has no download command. Download it by hand, or add a [download] command to {}.",
                recipe.name,
                recipe.dir.join("omakai.toml").display()
            );
        };
        let size = recipe.download_mib.map(|m| format!(" ({m} MiB)")).unwrap_or_default();
        say(progress, "download", format!("Downloading the model for {}{size}. This can take a while.", recipe.name)).await;
        let out = tokio::process::Command::new("bash")
            .arg("-c")
            .arg(command)
            .current_dir(&recipe.dir)
            .stdin(std::process::Stdio::null())
            .kill_on_drop(true)
            .output()
            .await
            .with_context(|| format!("cannot run the download command of recipe {}", recipe.name))?;
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr);
            let tail: Vec<&str> = stderr.trim().lines().rev().take(6).collect();
            bail!(
                "Downloading the model for {} failed. The command was `{command}`. It said:\n{}",
                recipe.name,
                tail.into_iter().rev().collect::<Vec<_>>().join("\n")
            );
        }
        if !recipe.downloaded() {
            bail!(
                "The download command of {} finished, but {missing} is still missing. Check `command` and `check_path` in {}.",
                recipe.name,
                recipe.dir.join("omakai.toml").display()
            );
        }
        Ok(())
    }
}

#[async_trait]
impl Provider for KeystoneRecipes {
    fn id(&self) -> &'static str {
        "keystone"
    }

    /// Recipes are files on disk, so they are listed whether or not Keystone is there:
    /// a new user must see the models Omakai ships before anything is installed.
    async fn list(&self) -> Vec<RecipeInfo> {
        self.recipes().iter().map(|r| r.info(&self.hardware, false)).collect()
    }

    async fn needs_setup(&self) -> Option<String> {
        self.keystone.missing().await.map(|m| m.needs().to_string())
    }

    /// Only our recipes: other people's deployments are left alone.
    async fn up(&self) -> Result<Vec<Up>> {
        let deployments = self.keystone.list().await?;
        Ok(self
            .recipes()
            .iter()
            .filter_map(|r| deployments.iter().find(|d| d.name == r.name && d.is_up()))
            .map(|d| Up { name: d.name.clone(), ready: d.is_ready() })
            .collect())
    }

    async fn serving(&self, name: &str) -> Result<Serving> {
        Ok(self.reach(&self.recipe(name)?, &self.keystone.list().await?))
    }

    async fn prepare(&self, name: &str, agreed: &Agreement, progress: &mpsc::Sender<SwitchProgress>) -> Result<()> {
        let recipe = self.recipe(name)?;
        if let Some(reason) = recipe.unfit_reason(&self.hardware) {
            bail!("The recipe {name} does not fit this machine: it {reason}.");
        }
        // Before the download: twenty gigabytes fetched for a model nothing can run yet
        // would be the wrong first thing to happen to a new user.
        if let Some(missing) = self.keystone.missing().await {
            bail!("{name} {}. {}. Then run `omakai model use {name}` again.", missing.needs(), missing.fix());
        }
        self.agree_engine(&recipe, agreed.engine.as_deref()).await?;
        self.download(&recipe, agreed.download.as_deref(), progress).await
    }

    async fn start(&self, name: &str, progress: &mpsc::Sender<SwitchProgress>) -> Result<Serving> {
        let recipe = self.recipe(name)?;
        let deployments = self.keystone.list().await?;
        let engine_ok = self.engines_agreed.lock().unwrap_or_else(|e| e.into_inner()).get(name).cloned();
        if self.keystone.ensure_deployed(&recipe, &deployments, engine_ok.as_deref()).await? {
            say(progress, "start", format!("Registered {name} with Keystone.")).await;
        }
        if !deployments.iter().any(|d| d.name == name && d.is_ready()) {
            let fetching = if recipe.weights == Weights::Keystone {
                " Keystone downloads the model first if it is not there yet, which can take much longer."
            } else {
                ""
            };
            say(progress, "start", format!("Starting {name}. Loading a model can take a minute.{fetching}")).await;
            if let Err(e) = self.keystone.start(name).await {
                // The first start of such a recipe is a download of many gigabytes, which
                // the time given to a start is not meant to cover.
                if recipe.weights == Weights::Keystone && is_timed_out(&e) {
                    return Err(e.context(format!(
                        "Keystone may still be downloading the model for {name}, as it does the first time. Run `omakai model use {name}` again later; `keystone status deployment {name}` shows how far it is"
                    )));
                }
                return Err(e);
            }
        }
        Ok(self.reach(&recipe, &deployments))
    }

    async fn stop(&self, name: &str) -> Result<()> {
        self.keystone.stop(name).await
    }
}
