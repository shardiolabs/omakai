//! Which model is running: every provider's models side by side, switching between
//! them, and the client for the active one.

use crate::keystone_recipes::KeystoneRecipes;
use crate::client::{FallbackClient, FallbackLeg, OpenAiClient, RetryPolicy};
use crate::endpoint::{Endpoints, legacy_name};
use crate::omarchy::OmarchyModels;
use crate::provider::{Provider, Serving, is_not_installed, say};
use crate::recipe::{Dirs, Hardware};
use anyhow::{Context, Result, anyhow, bail};
use async_trait::async_trait;
use omakai_core::config::EndpointEntry;
use omakai_core::{Agreement, CancellationToken, ChatRequest, Config, Message, ModelClient, ModelManager, SwitchProgress, ToolSpec};
use omakai_proto::{ActiveModel, RecipeInfo};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::mpsc;

/// How long the tool-call check after a switch may take (the first call runs on a cold cache).
const CHECK_TIMEOUT: Duration = Duration::from_secs(180);

/// The model manager: Keystone recipes, Omarchy's local models and endpoints, all at once.
/// Reads the recorded choice but never starts a model: the daemon decides when (see
/// [`preferred_recipe`]).
pub async fn manager(config: &Config) -> Result<Arc<dyn ModelManager>> {
    manager_with(config, Dirs::from_env(), Hardware::detect().await).await
}

/// [`manager`] with explicit directories and hardware (tests, other front ends).
pub async fn manager_with(config: &Config, dirs: Dirs, hardware: Hardware) -> Result<Arc<dyn ModelManager>> {
    if !matches!(config.model.provider.as_str(), "keystone" | "endpoint" | "cloud") {
        tracing::warn!("[model] provider = \"{}\" in config.toml is not known and is ignored; every model source is listed anyway", config.model.provider);
    } else {
        tracing::debug!("[model] provider no longer selects one backend: every model source is listed");
    }
    let endpoints = Arc::new(Endpoints::new(config, &dirs));
    let providers: Vec<Arc<dyn Provider>> = vec![
        Arc::new(KeystoneRecipes::new(config, dirs.clone(), hardware)),
        Arc::new(OmarchyModels::new(&config.omarchy_models)),
        endpoints.clone(),
    ];
    let manager = Manager { config: config.clone(), dirs, providers, endpoints, state: Mutex::new(State::default()), switching: tokio::sync::Mutex::new(()), checked: Mutex::default() };
    // The model may already be up (the daemon restarted, the model did not). A provider
    // being absent or down is not an error here: the daemon must still start.
    manager.probe().await;
    Ok(Arc::new(manager))
}

/// The model to run, as `use_recipe` takes it: the one recorded in `model.toml`
/// (`provider:name` when the provider was recorded), else `config.model.default_recipe`,
/// else the old `[model.endpoint]` or `[cloud]` entry when `model.provider` names it.
pub fn preferred_recipe(config: &Config, dirs: &Dirs) -> Option<String> {
    let recorded = std::fs::read_to_string(dirs.model_toml()).ok().and_then(|text| {
        let table: toml::Table = toml::from_str(&text)
            .map_err(|e| tracing::warn!("ignoring {}: {e}", dirs.model_toml().display()))
            .ok()?;
        let recipe = table.get("recipe")?.as_str().filter(|r| !r.is_empty())?;
        Some(match table.get("provider").and_then(|p| p.as_str()).filter(|p| !p.is_empty()) {
            Some(provider @ ("keystone" | "omarchy" | "endpoint")) => format!("{provider}:{recipe}"),
            Some(unknown) => {
                tracing::warn!(
                    "ignoring unknown provider `{unknown}` in {}; resolving `{recipe}` by name",
                    dirs.model_toml().display()
                );
                recipe.to_string()
            }
            None => recipe.to_string(),
        })
    });
    recorded.or_else(|| config.model.default_recipe.clone()).or_else(|| legacy_name(config).map(|name| format!("endpoint:{name}")))
}

/// The row to suggest on this machine when nothing was chosen: a recipe shipped with
/// Omakai that fits it, else one of Omarchy's local models that is already set up.
/// Among several, one that is downloaded comes first, then the first by name. A recipe
/// marked `optional` is never suggested: it is there for whoever asks for it by name.
/// A recipe that only waits for Keystone (`needs_setup`) is still the one to suggest: it
/// is what the machine should run once that is set up.
pub fn recommended(rows: &[RecipeInfo]) -> Option<usize> {
    let fits = |r: &RecipeInfo| r.unfit_reason.is_none();
    let pick = |wanted: &dyn Fn(&RecipeInfo) -> bool| {
        let mut found: Vec<usize> = (0..rows.len()).filter(|&i| wanted(&rows[i])).collect();
        found.sort_by(|&a, &b| rows[b].downloaded.cmp(&rows[a].downloaded).then_with(|| rows[a].name.cmp(&rows[b].name)));
        found.first().copied()
    };
    pick(&|r| r.provider == "keystone" && r.source == "shipped" && !r.optional && fits(r)).or_else(|| pick(&|r| r.provider == "omarchy" && r.downloaded && fits(r)))
}

/// The model to start when none was chosen and the configuration names none: the
/// recommended one, or failing that one of Omarchy's models that is set up. Only ever a
/// model that is already downloaded: nothing is fetched without being asked for. And
/// never one whose program is missing or down (`needs_setup`): it could not start.
pub fn built_in_default(rows: &[RecipeInfo]) -> Option<String> {
    let ready = |r: &&RecipeInfo| r.downloaded && r.unfit_reason.is_none() && r.needs_setup.is_none();
    let row = recommended(rows).map(|i| &rows[i]).filter(ready).or_else(|| {
        let mut omarchy: Vec<&RecipeInfo> = rows.iter().filter(|r| r.provider == "omarchy").filter(ready).collect();
        omarchy.sort_by(|a, b| a.name.cmp(&b.name));
        omarchy.first().copied()
    })?;
    // A name two providers share already carries its provider.
    Some(if row.name.contains(':') || row.provider.is_empty() { row.name.clone() } else { format!("{}:{}", row.provider, row.name) })
}

fn record_choice(dirs: &Dirs, provider: &str, name: &str) -> Result<()> {
    let path = dirs.model_toml();
    let mut table = toml::Table::new();
    table.insert("provider".into(), toml::Value::String(provider.to_string()));
    table.insert("recipe".into(), toml::Value::String(name.to_string()));
    let text = format!("# Written by Omakai: the model in use. Change it with `omakai model use <name>`.\n{table}");
    std::fs::create_dir_all(&dirs.config).with_context(|| format!("cannot create {}", dirs.config.display()))?;
    let tmp = path.with_extension("toml.tmp");
    std::fs::write(&tmp, text).and_then(|_| std::fs::rename(&tmp, &path)).with_context(|| format!("cannot write {}", path.display()))
}

/// One model of one provider.
#[derive(Debug, Clone, PartialEq)]
struct Choice {
    /// Index into `Manager::providers`.
    provider: usize,
    /// The provider's own name for it.
    name: String,
    /// What people see and type: the name, or `provider:name` when two providers share it.
    shown: String,
}

struct Active {
    choice: Choice,
    serving: Serving,
    model: ActiveModel,
}

#[derive(Default)]
struct State {
    active: Option<Active>,
    client: Option<Arc<dyn ModelClient>>,
    /// Cancelled when the active model is stopped, switched, or reported down so an
    /// in-flight `OpenAiClient` fails fast instead of retrying against a stopped server.
    client_stop: Option<CancellationToken>,
    /// The user stopped the model: an endpoint is not picked up again until one is chosen.
    stopped: bool,
    /// When a model Omakai does not start itself was last asked whether it answers.
    asked: Option<std::time::Instant>,
}

/// How often the status may ask an endpoint whether it is still there, or back.
const ASK_EVERY: std::time::Duration = std::time::Duration::from_secs(20);

struct Manager {
    config: Config,
    dirs: Dirs,
    providers: Vec<Arc<dyn Provider>>,
    endpoints: Arc<Endpoints>,
    state: Mutex<State>,
    /// One switch (or stop) at a time.
    switching: tokio::sync::Mutex<()>,
    /// Local models that passed the tool-call check since the daemon started. Loading one
    /// of them again (it was asleep) skips the check: it only costs time.
    checked: Mutex<std::collections::HashSet<(usize, String)>>,
}

/// Every model of every provider, in provider order, with the name people use for it.
struct Catalog {
    rows: Vec<(Choice, RecipeInfo)>,
}

impl Catalog {
    fn choice(&self, provider: usize, name: &str) -> Option<&Choice> {
        self.rows.iter().map(|(c, _)| c).find(|c| c.provider == provider && c.name == name)
    }
}

impl Manager {
    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn resolved_active_model(base: &ActiveModel, client: Option<&Arc<dyn ModelClient>>) -> ActiveModel {
        let mut model = base.clone();
        if let Some((resolved_id, resolved_ctx)) = client.and_then(|c| c.resolved_model()) {
            model.model = resolved_id;
            if let Some(ctx) = resolved_ctx.filter(|&c| c > 0) {
                model.context_tokens = ctx;
            }
        }
        model
    }

    fn set_active(&self, active: Option<(Choice, Serving)>) -> Option<ActiveModel> {
        self.set_active_with_client(active, None)
    }

    fn set_active_with_client(
        &self,
        active: Option<(Choice, Serving)>,
        warmed: Option<(Arc<dyn ModelClient>, CancellationToken)>,
    ) -> Option<ActiveModel> {
        let active = active.map(|(choice, serving)| {
            let model = ActiveModel {
                recipe: choice.shown.clone(),
                model: serving.model.clone(),
                context_tokens: serving.context_tokens,
                location: serving.location.clone(),
            };
            Active { choice, serving, model }
        });
        let mut state = self.state();
        if let Some(stop) = state.client_stop.take() {
            stop.cancel();
        }
        let (new_client, new_stop) = match (&active, warmed) {
            (Some(_), Some((c, s))) => (Some(c), Some(s)),
            (_, Some((_, s))) => {
                s.cancel();
                (None, None)
            }
            _ => (None, None),
        };
        state.active = active;
        state.client = new_client;
        state.client_stop = new_stop;
        state
            .active
            .as_ref()
            .map(|a| Self::resolved_active_model(&a.model, state.client.as_ref()))
    }

    fn was_active(&self) -> Option<Choice> {
        self.state().active.as_ref().map(|a| a.choice.clone())
    }

    async fn catalog(&self) -> Catalog {
        let mut rows = vec![];
        for (index, provider) in self.providers.iter().enumerate() {
            for info in provider.list().await {
                rows.push((Choice { provider: index, name: info.name.clone(), shown: info.name.clone() }, info));
            }
        }
        // A name two providers share is shown with its provider in both places.
        let names: Vec<String> = rows.iter().map(|(c, _)| c.name.clone()).collect();
        for (choice, info) in &mut rows {
            if names.iter().filter(|n| **n == choice.name).count() > 1 {
                choice.shown = format!("{}:{}", self.providers[choice.provider].id(), choice.name);
                info.name = choice.shown.clone();
            }
        }
        Catalog { rows }
    }

    /// The model `wanted` names: a plain name when one provider has it, or `provider:name`.
    fn resolve(&self, catalog: &Catalog, wanted: &str) -> Result<Choice> {
        let qualified = wanted
            .split_once(':')
            .and_then(|(id, name)| Some((self.providers.iter().position(|p| p.id() == id)?, name)))
            .and_then(|(provider, name)| catalog.choice(provider, name));
        if let Some(choice) = qualified {
            return Ok(choice.clone());
        }
        let plain: Vec<&Choice> = catalog.rows.iter().map(|(c, _)| c).filter(|c| c.name == wanted).collect();
        match plain.as_slice() {
            [one] => Ok((*one).clone()),
            [] if catalog.rows.is_empty() => bail!(
                "There is no model named `{wanted}`: no models are available. Find recipes with `omakai model browse`, or add an endpoint with `omakai model endpoint add`."
            ),
            [] => {
                let names: Vec<&str> = catalog.rows.iter().map(|(c, _)| c.shown.as_str()).collect();
                bail!("There is no model named `{wanted}`. Available: {}.", names.join(", "))
            }
            several => {
                let names: Vec<&str> = several.iter().map(|c| c.shown.as_str()).collect();
                bail!("More than one model is named `{wanted}`. Say which: {}.", names.join(" or "))
            }
        }
    }

    /// Every model that holds memory now, with whether it serves. `strict` is the provider
    /// whose failure matters (the one about to be used); the others' are only logged.
    async fn up(&self, catalog: &Catalog, strict: Option<usize>) -> Result<Vec<(Choice, bool)>> {
        let mut all = vec![];
        for (index, provider) in self.providers.iter().enumerate() {
            match provider.up().await {
                Ok(ups) => all.extend(ups.into_iter().map(|u| {
                    let shown = catalog.choice(index, &u.name).map_or_else(|| u.name.clone(), |c| c.shown.clone());
                    (Choice { provider: index, name: u.name, shown }, u.ready)
                })),
                Err(e) if strict == Some(index) => return Err(e),
                Err(e) => tracing::debug!("cannot tell what {} is running: {e:#}", provider.id()),
            }
        }
        Ok(all)
    }

    /// Look at what is serving and adopt it: the preferred model if it is up (an endpoint
    /// always is), else any other model that is.
    async fn probe(&self) -> Option<ActiveModel> {
        let catalog = self.catalog().await;
        let preferred = preferred_recipe(&self.config, &self.dirs).and_then(|p| self.resolve(&catalog, &p).ok());
        let ready: Vec<Choice> = self.up(&catalog, None).await.unwrap_or_default().into_iter().filter(|(_, ready)| *ready).map(|(c, _)| c).collect();
        let stopped = self.state().stopped;
        // A model Omakai runs is up because it was seen running. An endpoint was only ever
        // written down: its server may be off, as after a restart of the machine, and then
        // it is not the running model. Whatever else is up is used instead.
        let preferred = match preferred {
            Some(p) if ready.contains(&p) => Some(p),
            Some(p) if !self.providers[p.provider].holds_memory() && !stopped => {
                if self.providers[p.provider].answers(&p.name).await {
                    Some(p)
                } else {
                    tracing::info!("{} is the chosen model, and its server does not answer", p.shown);
                    None
                }
            }
            _ => None,
        };
        let found = preferred.or_else(|| ready.into_iter().next());
        let mut adopted = None;
        if let Some(choice) = found {
            match self.providers[choice.provider].serving(&choice.name).await {
                Ok(serving) => adopted = Some((choice, serving)),
                Err(e) => tracing::debug!("{} looks ready but cannot be reached: {e:#}", choice.shown),
            }
        }
        self.state().asked = Some(std::time::Instant::now());
        self.set_active(adopted)
    }

    /// Keep what `active` says true for a model Omakai does not start itself: an endpoint
    /// that stopped answering is no longer the running model, and one that is back is
    /// taken up again. Asked at most every `ASK_EVERY`, since every status request comes
    /// through here, and never while a model is being switched.
    async fn ask_the_endpoint(&self) {
        let (running, due) = {
            let state = self.state();
            let running = state.active.as_ref().map(|a| a.choice.clone());
            (running, state.asked.is_none_or(|at| at.elapsed() >= ASK_EVERY))
        };
        if !due {
            return;
        }
        let Ok(_switching) = self.switching.try_lock() else { return };
        match running {
            Some(choice) if !self.providers[choice.provider].holds_memory() => {
                let there = self.providers[choice.provider].answers(&choice.name).await;
                self.state().asked = Some(std::time::Instant::now());
                if !there {
                    tracing::warn!("{} stopped answering: no model is running until it is back", choice.shown);
                    self.set_active(None);
                }
            }
            // One that Omakai runs: nothing to ask.
            Some(_) => {}
            None => {
                self.probe().await;
            }
        }
    }

    fn build_client(serving: &Serving, retry_stop: CancellationToken) -> Result<Arc<dyn ModelClient>> {
        if serving.fallbacks.is_empty() && serving.skipped_fallbacks.is_empty() {
            return Ok(Arc::new(
                OpenAiClient::new(&serving.base_url, serving.key.read()?, &serving.model)
                    .with_prefer_models(serving.prefer_models.clone())
                    .with_default_context_tokens(serving.context_tokens)
                    .with_retry_stop(retry_stop),
            ));
        }
        let mut skipped = serving.skipped_fallbacks.clone();
        let mut usable_fallbacks = Vec::with_capacity(serving.fallbacks.len());
        for fb in &serving.fallbacks {
            match fb.key.read_strict() {
                Ok(api_key) => usable_fallbacks.push((fb, api_key)),
                Err(err) => {
                    tracing::warn!(
                        primary = %serving.name,
                        fallback = %fb.name,
                        error = %format!("{err:#}"),
                        "skipping fallback endpoint `{}` because its API key is unavailable",
                        fb.name
                    );
                    skipped.push(format!("{} ({err:#})", fb.name));
                }
            }
        }
        let primary_key = if serving.location == "local" {
            serving.key.read()?
        } else {
            serving.key.read_strict()?
        };
        if usable_fallbacks.is_empty() {
            let primary = FallbackLeg {
                name: serving.name.clone(),
                context_tokens: serving.context_tokens,
                is_local: serving.location == "local",
                client: OpenAiClient::new(&serving.base_url, primary_key, &serving.model)
                    .with_prefer_models(serving.prefer_models.clone())
                    .with_default_context_tokens(serving.context_tokens)
                    .with_retry_stop(retry_stop.clone()),
            };
            let chain = FallbackClient::new(vec![primary])
                .with_cooldown(Duration::ZERO)
                .with_retry_stop(retry_stop)
                .with_skipped_fallbacks(skipped);
            return Ok(Arc::new(chain));
        }
        let ttft_timeout = Duration::from_secs(serving.first_token_timeout_secs.unwrap_or(45).max(1));
        let fast_retry = RetryPolicy {
            max_retries: 1,
            initial_backoff: Duration::from_millis(250),
            max_backoff: Duration::from_secs(1),
            total_budget: Duration::from_secs(3),
        };
        let mut legs = Vec::with_capacity(1 + usable_fallbacks.len());
        legs.push(FallbackLeg {
            name: serving.name.clone(),
            context_tokens: serving.context_tokens,
            is_local: serving.location == "local",
            client: OpenAiClient::new(&serving.base_url, primary_key, &serving.model)
                .with_prefer_models(serving.prefer_models.clone())
                .with_default_context_tokens(serving.context_tokens)
                .with_retry_policy(fast_retry)
                .with_first_token_timeout(ttft_timeout)
                .with_retry_stop(retry_stop.clone()),
        });
        let total_fallbacks = usable_fallbacks.len();
        for (idx, (fb, api_key)) in usable_fallbacks.into_iter().enumerate() {
            let is_last = idx + 1 == total_fallbacks;
            let mut client = OpenAiClient::new(&fb.base_url, api_key, &fb.model)
                .with_prefer_models(fb.prefer_models.clone())
                .with_default_context_tokens(fb.context_tokens)
                .with_first_token_timeout(ttft_timeout)
                .with_retry_stop(retry_stop.clone());
            if !is_last {
                client = client.with_retry_policy(fast_retry);
            }
            legs.push(FallbackLeg {
                name: fb.name.clone(),
                context_tokens: fb.context_tokens,
                is_local: fb.is_local,
                client,
            });
        }
        let mut chain = FallbackClient::new(legs)
            .with_retry_stop(retry_stop)
            .with_skipped_fallbacks(skipped);
        if let Some(n) = serving.breaker_failures {
            chain = chain.with_failure_threshold(n);
        }
        Ok(Arc::new(chain))
    }

    /// One chat call with a single tool; the model must call it.
    async fn check(&self, serving: &Serving) -> Result<()> {
        let client = Self::build_client(serving, CancellationToken::new())?;
        self.check_client(client.as_ref()).await
    }

    async fn check_client(&self, client: &dyn ModelClient) -> Result<()> {
        let request = ChatRequest {
            messages: vec![
                Message::system("You are being tested. Call the tool you are given."),
                Message::user("Call the `ping` tool with the message \"ok\"."),
            ],
            tools: vec![ToolSpec {
                name: "ping".into(),
                description: "Reply to a connectivity test.".into(),
                parameters: serde_json::json!({"type":"object","properties":{"message":{"type":"string"}},"required":["message"]}),
            }],
            max_tokens: Some(512),
            temperature: Some(0.0),
            reasoning_effort: None,
            session_key: None,
            prime_only: false,
        };
        let (events, receiver) = mpsc::channel(1);
        drop(receiver); // nobody watches the check; sends fail at once and are ignored
        let outcome = tokio::time::timeout(CHECK_TIMEOUT, client.chat(request, events, CancellationToken::new()))
            .await
            .map_err(|_| anyhow!("the model did not answer within {} s", CHECK_TIMEOUT.as_secs()))??;
        if outcome.message.tool_calls.iter().any(|c| c.name == "ping") {
            return Ok(());
        }
        let said: String = outcome.message.content.chars().take(120).collect();
        bail!("the model was asked to call a tool and did not (it answered: \"{}\"). Omakai needs tool calls to do anything", said.trim())
    }

    /// Stop `failed`, bring `previous` back whichever provider it came from, and say what happened.
    async fn rollback(&self, failed: &Choice, previous: Option<&Choice>, progress: &mpsc::Sender<SwitchProgress>, why: anyhow::Error) -> anyhow::Error {
        self.set_active(None);
        say(progress, "rollback", format!("{} did not work; stopping it.", failed.shown)).await;
        if let Err(e) = self.providers[failed.provider].stop(&failed.name).await {
            tracing::warn!("could not stop {} during rollback: {e:#}", failed.shown);
        }
        let after = match previous {
            None => "No model is running now.".to_string(),
            Some(prev) => {
                say(progress, "rollback", format!("Going back to {}.", prev.shown)).await;
                // The steps of the way back are not news; only its outcome is.
                let (quiet, _) = mpsc::channel(1);
                match self.providers[prev.provider].start(&prev.name, &quiet).await {
                    Ok(serving) => {
                        self.set_active(Some((prev.clone(), serving)));
                        format!("Went back to {}.", prev.shown)
                    }
                    Err(e) => format!("Going back to {} failed too ({e:#}). No model is running now.", prev.shown),
                }
            }
        };
        anyhow!("Could not switch to {}: {why:#}. {after}", failed.shown)
    }

    /// Stop every model in `others` and wait for each to be gone: the GPU holds one model.
    async fn stop_others(&self, others: &[Choice], why: &str, progress: &mpsc::Sender<SwitchProgress>) -> Result<()> {
        let was_active = self.was_active();
        for other in others {
            say(progress, "stop", format!("Stopping {}{why}.", other.shown)).await;
            let stopped = self.providers[other.provider].stop(&other.name).await;
            if was_active.as_ref() == Some(other) {
                self.set_active(None);
            }
            stopped?;
        }
        Ok(())
    }
}

#[async_trait]
impl ModelManager for Manager {
    async fn list(&self) -> Result<Vec<RecipeInfo>> {
        let (active, active_is_auto, resolved) = {
            let state = self.state();
            let active = state.active.as_ref().map(|a| a.choice.clone());
            let active_is_auto = state
                .active
                .as_ref()
                .is_some_and(|a| omakai_core::is_auto_model(&a.serving.model));
            let resolved = state.client.as_ref().and_then(|c| c.resolved_model());
            (active, active_is_auto, resolved)
        };
        let catalog = self.catalog().await;
        // Asked only of a provider that has models to show.
        let mut waits_for: Vec<Option<String>> = vec![None; self.providers.len()];
        for (index, provider) in self.providers.iter().enumerate() {
            if catalog.rows.iter().any(|(c, _)| c.provider == index) {
                waits_for[index] = provider.needs_setup().await;
            }
        }
        let notice = self.health_notice();
        let mut rows: Vec<RecipeInfo> = catalog
            .rows
            .into_iter()
            .map(|(choice, mut info)| {
                let is_active = active.as_ref().is_some_and(|a| a.provider == choice.provider && a.name == choice.name);
                if is_active
                    && active_is_auto
                    && let Some((ref resolved_id, resolved_ctx)) = resolved
                {
                    if let Some(pos) = info.description.rfind("(auto)") {
                        info.description
                            .replace_range(pos..pos + "(auto)".len(), &format!("(auto -> {resolved_id})"));
                    }
                    if let Some(ctx) = resolved_ctx.filter(|&c| c > 0) {
                        info.context_tokens = Some(ctx);
                    }
                }
                if is_active && let Some(ref note) = notice {
                    info.description = format!("{} — {note}", info.description);
                }
                // A model that is serving waits for nothing, whatever a slow answer suggested.
                let needs_setup = waits_for[choice.provider]
                    .clone()
                    .or_else(|| info.needs_setup.clone())
                    .filter(|_| !is_active);
                RecipeInfo { active: is_active, needs_setup, ..info }
            })
            .collect();
        if let Some(index) = recommended(&rows) {
            rows[index].recommended = true;
        }
        Ok(rows)
    }

    async fn active(&self) -> Option<ActiveModel> {
        self.ask_the_endpoint().await;
        let state = self.state();
        state
            .active
            .as_ref()
            .map(|a| Self::resolved_active_model(&a.model, state.client.as_ref()))
    }

    async fn client(&self) -> Result<Arc<dyn ModelClient>> {
        let existing = self.state().client.clone();
        if let Some(client) = existing {
            client.warm_auto().await;
            return Ok(client);
        }
        if self.state().active.is_none() {
            // Someone may have started the model outside Omakai since we last looked.
            self.probe().await;
        }
        let Some(serving) = self.state().active.as_ref().map(|a| a.serving.clone()) else {
            bail!("No model is running. Start one with `omakai model use <name>`; `omakai model list` shows the models.");
        };
        let stop = CancellationToken::new();
        let client = Self::build_client(&serving, stop.clone())?;
        let client = {
            let mut state = self.state();
            if state.active.is_none() {
                stop.cancel();
                bail!("No model is running. Start one with `omakai model use <name>`; `omakai model list` shows the models.");
            }
            if let Some(existing) = state.client.clone() {
                stop.cancel();
                existing
            } else {
                state.client = Some(client.clone());
                state.client_stop = Some(stop);
                client
            }
        };
        client.warm_auto().await;
        Ok(client)
    }

    async fn use_recipe(&self, recipe: &str, progress: mpsc::Sender<SwitchProgress>) -> Result<ActiveModel> {
        self.use_recipe_allowing(recipe, &Agreement::default(), progress).await
    }

    async fn use_recipe_allowing(&self, recipe: &str, agreed: &Agreement, progress: mpsc::Sender<SwitchProgress>) -> Result<ActiveModel> {
        let _one_at_a_time = self.switching.lock().await;
        let catalog = self.catalog().await;
        let wanted = self.resolve(&catalog, recipe)?;
        let provider = &self.providers[wanted.provider];
        provider.prepare(&wanted.name, agreed, &progress).await?;

        let up = self.up(&catalog, Some(wanted.provider)).await?;
        // What to go back to: the model that was serving before, when it is another one.
        let was_active = self.was_active().filter(|was| *was != wanted);
        let serves = |c: &Choice| up.iter().any(|(u, ready)| u == c && *ready) || !self.providers[c.provider].holds_memory();
        let previous = was_active
            .filter(|was| serves(was) && catalog.choice(was.provider, &was.name).is_some())
            .or_else(|| up.iter().find(|(u, ready)| *ready && *u != wanted).map(|(u, _)| u.clone()));
        let others: Vec<Choice> = up.iter().map(|(u, _)| u.clone()).filter(|u| *u != wanted).collect();

        let (serving, warmed_client) = if provider.holds_memory() {
            // One model fits at a time: stop every other one that holds memory, whichever
            // provider runs it, and only then load the new one.
            if let Some(stop) = self.state().client_stop.as_ref() {
                stop.cancel();
            }
            self.stop_others(&others, "", &progress).await?;
            let serving = match provider.start(&wanted.name, &progress).await {
                Ok(serving) => serving,
                Err(e) => return Err(self.rollback(&wanted, previous.as_ref(), &progress, e).await),
            };
            let key = (wanted.provider, wanted.name.clone());
            let passed_before = self.checked.lock().unwrap_or_else(|p| p.into_inner()).contains(&key);
            if !passed_before {
                say(&progress, "check", format!("Checking that {} can call tools.", wanted.shown)).await;
                if let Err(e) = self.check(&serving).await {
                    let why = anyhow!("it failed the tool-call check: {e:#}");
                    return Err(self.rollback(&wanted, previous.as_ref(), &progress, why).await);
                }
                self.checked.lock().unwrap_or_else(|p| p.into_inner()).insert(key);
            }
            (serving, None)
        } else {
            // An endpoint is already running somewhere, so it is checked first: when it
            // does not work, the local model was never touched. Reuse the checked client so
            // `model = "auto"` endpoints immediately expose their discovered model & context.
            let serving = provider.start(&wanted.name, &progress).await?;
            say(&progress, "check", format!("Checking that {} can call tools.", wanted.shown)).await;
            let check_stop = CancellationToken::new();
            let checked_client = match Self::build_client(&serving, check_stop.clone()) {
                Ok(client) => client,
                Err(e) => {
                    check_stop.cancel();
                    let still = previous.as_ref().map_or("No model is running.".to_string(), |p| format!("{} is still in use.", p.shown));
                    bail!("Could not switch to {}: it failed the tool-call check: {e:#}. {still}", wanted.shown);
                }
            };
            if let Err(e) = self.check_client(checked_client.as_ref()).await {
                check_stop.cancel();
                let still = previous.as_ref().map_or("No model is running.".to_string(), |p| format!("{} is still in use.", p.shown));
                bail!("Could not switch to {}: it failed the tool-call check: {e:#}. {still}", wanted.shown);
            }
            let why = format!(" to free the GPU: {} runs at {}, not on it", wanted.shown, serving.base_url);
            if let Err(e) = self.stop_others(&others, &why, &progress).await {
                check_stop.cancel();
                return Err(e);
            }
            (serving, Some((checked_client, check_stop)))
        };

        let active = self.set_active_with_client(Some((wanted.clone(), serving)), warmed_client);
        self.state().stopped = false;
        record_choice(&self.dirs, provider.id(), &wanted.name)?;
        active.ok_or_else(|| anyhow!("the model was started but is not recorded as active"))
    }

    async fn stop(&self) -> Result<()> {
        let _one_at_a_time = self.switching.lock().await;
        if let Some(stop) = self.state().client_stop.as_ref() {
            stop.cancel();
        }
        let catalog = self.catalog().await;
        let mut failures = vec![];
        for (index, provider) in self.providers.iter().enumerate() {
            let ups = match provider.up().await {
                Ok(ups) => ups,
                Err(e) if is_not_installed(&e) => continue,
                Err(e) => {
                    failures.push(format!("{e:#}"));
                    continue;
                }
            };
            for up in ups {
                if let Err(e) = provider.stop(&up.name).await {
                    let shown = catalog.choice(index, &up.name).map_or(up.name.as_str(), |c| c.shown.as_str());
                    failures.push(format!("{shown}: {e:#}"));
                }
            }
        }
        self.set_active(None);
        self.state().stopped = true;
        if failures.is_empty() { Ok(()) } else { Err(anyhow!("The model may not be stopped. {}", failures.join(" "))) }
    }

    async fn add(&self, source: &str) -> Result<()> {
        crate::browse::add_recipes(&self.dirs, source).await.map(|_| ())
    }

    async fn add_endpoint(&self, endpoint: EndpointEntry) -> Result<()> {
        self.endpoints.add(endpoint)
    }

    async fn remove_endpoint(&self, name: &str) -> Result<()> {
        let _one_at_a_time = self.switching.lock().await;
        let name = name.strip_prefix("endpoint:").unwrap_or(name);
        self.endpoints.remove(name)?;
        let in_use = self.was_active().is_some_and(|a| self.providers[a.provider].id() == "endpoint" && a.name == name);
        if in_use {
            self.set_active(None);
        }
        Ok(())
    }

    fn health_notice(&self) -> Option<String> {
        self.state().client.as_ref().and_then(|c| c.health_notice())
    }
}
