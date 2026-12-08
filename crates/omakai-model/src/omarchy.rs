//! Omarchy's own local models as a model provider. Newer Omarchy ships `omarchy models`
//! (`omarchy-models`, a wrapper over the `omarchy-local-ai` engine, which runs models in
//! Podman). A machine without the command offers nothing, silently.
//!
//! Everything Omakai assumes about that command is in [`contract`], and nowhere else.

use crate::provider::{FALLBACK_CONTEXT, KeySource, Provider, Serving, Up, is_not_installed, run_command, say};
use anyhow::{Result, anyhow, bail};
use async_trait::async_trait;
use omakai_core::SwitchProgress;
use omakai_core::config::OmarchyModelsConfig;
use omakai_proto::RecipeInfo;
use std::time::Duration;
use tokio::sync::mpsc;

/// The contract with `omarchy-models`. READ means Omakai's reading matches Omarchy's own
/// callers (file given, paths in the Omarchy repository); INFERRED means the engine
/// (`omarchy-local-ai`, a separate package) was not read and this is the most likely
/// behaviour. Correct this module, and only it, when a real machine disagrees.
pub mod contract {
    use serde_json::Value;

    /// The outer shape is VERIFIED against real output with nothing set up (the fixture
    /// `omarchy-models-status-empty.json`): `{models: {}, last, best, ram_total_gib, ...}`.
    /// What one entry of `models` holds is READ from Omarchy's own callers
    /// (`bin/omarchy-agent`, `bin/omarchy-models-warmup`, `bin/omarchy-models-launchers`,
    /// `shell/plugins/local-models/Models.qml`), not yet seen from a running model.
    pub const STATUS: &[&str] = &["status", "--json"];
    /// VERIFIED against real output (Omarchy 4.6.0, omarchy-local-ai 0.22.0; the fixture
    /// `omarchy-models-list.json`): a list of every catalog recipe as this machine sees it.
    pub const LIST: &[&str] = &["list", "--json"];
    /// READ (`bin/omarchy-models`: "Set up and run a model"): `use <recipe>` downloads a
    /// model that is not set up yet and starts it. INFERRED: it prints its progress as
    /// lines and stays in the foreground until the model is set up; it may need packages
    /// (Podman) that it cannot install without a terminal, and then fails saying so.
    pub fn set_up(recipe: &str) -> [&str; 2] {
        ["use", recipe]
    }
    /// READ (`bin/omarchy-models-warmup`, agents `Panel.qml`): `start <recipe>` starts a
    /// model that is set up. INFERRED: it may return before the model serves, so Omakai
    /// also waits for [`Model::ready`].
    pub fn start(recipe: &str) -> [&str; 2] {
        ["start", recipe]
    }
    /// READ (`bin/omarchy-models`, `test/shell.d/local-models-test.sh`): `stop <recipe>`.
    /// INFERRED: it may return before the memory is free, so Omakai waits until the model
    /// no longer [`Model::holds_memory`].
    pub fn stop(recipe: &str) -> [&str; 2] {
        ["stop", recipe]
    }

    /// One entry of `status --json`'s `models`.
    #[derive(Debug, Clone, PartialEq)]
    pub struct Model {
        /// The recipe id: the key in `models` and its `recipe` field.
        pub recipe: String,
        /// `name`: what the agents panel shows.
        pub name: String,
        pub vendor: String,
        pub unit: String,
        pub sub_state: String,
        /// `endpoint`, e.g. `http://127.0.0.1:11435/v1`.
        pub endpoint: Option<String>,
        /// `ctx`: the context the model runs with.
        pub context_tokens: Option<u32>,
        /// `error`: why it failed.
        pub error: String,
    }

    impl Model {
        /// READ (`bin/omarchy-agent`, agents `Panel.qml`): serving is `active/running`.
        /// A status without `sub_state` counts on `unit` alone.
        pub fn ready(&self) -> bool {
            self.unit == "active" && (self.sub_state == "running" || self.sub_state.is_empty())
        }
        /// READ (`shell/plugins/local-models/Models.qml`, the memory reading): a model in
        /// one of these units is "running" and may hold memory.
        pub fn holds_memory(&self) -> bool {
            matches!(self.unit.as_str(), "active" | "activating" | "deactivating")
        }
        /// On its way up.
        pub fn loading(&self) -> bool {
            matches!(self.unit.as_str(), "activating" | "installing")
        }
    }

    /// The text (coding) models that are set up, sorted by recipe id.
    ///
    /// READ: `kind` tells text from image, video and music models, and a model without it
    /// is a text one (`bin/omarchy-models-launchers`: `(.value.kind // "text") == "text"`);
    /// models still `installing` or `removing` cannot be started (same file).
    pub fn parse_status(json: &str) -> Option<Vec<Model>> {
        let v: Value = serde_json::from_str(json).ok()?;
        let models = v.get("models")?.as_object()?;
        let text = |m: &Value, key: &str| m.get(key).and_then(Value::as_str).unwrap_or_default().to_string();
        let mut out: Vec<Model> = models
            .iter()
            .filter(|(_, m)| m.get("kind").and_then(Value::as_str).unwrap_or("text") == "text")
            .filter(|(_, m)| !matches!(m.get("unit").and_then(Value::as_str), Some("installing" | "removing")))
            .map(|(recipe, m)| Model {
                recipe: recipe.clone(),
                name: Some(text(m, "name")).filter(|n| !n.is_empty()).unwrap_or_else(|| recipe.clone()),
                vendor: text(m, "vendor"),
                unit: text(m, "unit"),
                sub_state: text(m, "sub_state"),
                endpoint: Some(text(m, "endpoint")).filter(|e| !e.is_empty()),
                context_tokens: m.get("ctx").and_then(Value::as_u64).map(|n| n as u32),
                error: text(m, "error"),
            })
            .collect();
        out.sort_by(|a, b| a.recipe.cmp(&b.recipe));
        Some(out)
    }

    /// One text recipe of `list --json`.
    #[derive(Debug, Clone, Default, PartialEq)]
    pub struct Recipe {
        pub id: String,
        pub name: String,
        /// The engine: `tensorfold`, `gufo`, `llamacpp-...`.
        pub runtime: String,
        pub vendor: String,
        /// Set up on this machine (weights downloaded).
        pub installed: bool,
        /// `None` when it can run here, else Omarchy's `reason`.
        pub unfit_reason: Option<String>,
        pub context_tokens: Option<u32>,
        pub tokens_per_second: Option<f32>,
        pub download_mib: Option<u32>,
        pub gpu_mib: Option<u32>,
        pub ram_mib: Option<u32>,
    }

    /// The text recipes that are not retired, in the order printed. Fields as in the real
    /// output: `id`, `kind`, `name`, `runtime`, `vendor`, `installed`, `retired`,
    /// `available` with `reason`, `context`, `decode_tok_s`, `download_gib`, and
    /// `memory_gib` which `memory_kind` says is RAM (`ram`) or GPU memory (anything else).
    /// A missing field takes the harmless value (text, available, not retired).
    pub fn parse_list(json: &str) -> Vec<Recipe> {
        let Ok(Value::Array(rows)) = serde_json::from_str::<Value>(json) else { return vec![] };
        let text = |r: &Value, key: &str| r.get(key).and_then(Value::as_str).unwrap_or_default().to_string();
        let mib = |r: &Value, key: &str| r.get(key).and_then(Value::as_f64).map(|g| (g * 1024.0).round() as u32);
        rows.iter()
            .filter(|r| r.get("kind").and_then(Value::as_str).unwrap_or("text") == "text")
            .filter(|r| r.get("retired").and_then(Value::as_bool) != Some(true))
            .filter_map(|r| {
                let id = r.get("id")?.as_str()?.to_string();
                let available = r.get("available").and_then(Value::as_bool).unwrap_or(true);
                let reason = Some(text(r, "reason")).filter(|t| !t.is_empty()).unwrap_or_else(|| "cannot run on this machine".into());
                let in_ram = r.get("memory_kind").and_then(Value::as_str) == Some("ram");
                Some(Recipe {
                    name: Some(text(r, "name")).filter(|n| !n.is_empty()).unwrap_or_else(|| id.clone()),
                    runtime: text(r, "runtime"),
                    vendor: text(r, "vendor"),
                    installed: r.get("installed").and_then(Value::as_bool).unwrap_or(false),
                    unfit_reason: (!available).then_some(reason),
                    context_tokens: r.get("context").and_then(Value::as_u64).map(|n| n as u32),
                    tokens_per_second: r.get("decode_tok_s").and_then(Value::as_f64).map(|n| n as f32),
                    download_mib: mib(r, "download_gib"),
                    gpu_mib: mib(r, "memory_gib").filter(|_| !in_ram),
                    ram_mib: mib(r, "memory_gib").filter(|_| in_ram),
                    id,
                })
            })
            .collect()
    }

    /// VERIFIED (Omarchy 4.6, omarchy-local-ai 0.22): the endpoint is an OpenAI-compatible
    /// base URL ending in `/v1`, and it wants a key although it listens on this machine
    /// only. Omarchy keeps one key for all its models in this file, readable by the user
    /// alone (`engine.md`: "`.config/omarchy/agent-local/key`: private API key").
    pub fn key_file() -> std::path::PathBuf {
        std::env::var_os("XDG_CONFIG_HOME")
            .filter(|v| !v.is_empty())
            .map(std::path::PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|home| std::path::PathBuf::from(home).join(".config")))
            .unwrap_or_default()
            .join("omarchy/agent-local/key")
    }

    /// INFERRED: the name the server knows the model by is whatever its own
    /// `GET <endpoint>/models` lists first (`data[0].id`); when that cannot be read, the
    /// recipe id is sent, which servers with one model accept or ignore.
    pub fn parse_served_model(json: &str) -> Option<String> {
        let v: Value = serde_json::from_str(json).ok()?;
        Some(v.get("data")?.as_array()?.first()?.get("id")?.as_str()?.to_string()).filter(|id| !id.is_empty())
    }
}

use contract::Model;

/// The least time between two progress lines passed on from a setup.
const SETUP_NEWS: Duration = Duration::from_secs(2);
/// How often a starting or stopping model is looked at.
const POLL: Duration = Duration::from_millis(250);

pub(crate) struct OmarchyModels {
    binary: String,
    enabled: bool,
    start_timeout: Duration,
    stop_timeout: Duration,
}

impl OmarchyModels {
    pub fn new(config: &OmarchyModelsConfig) -> Self {
        Self {
            binary: config.binary.clone(),
            enabled: config.enabled,
            start_timeout: Duration::from_secs(config.start_timeout_secs.max(1)),
            stop_timeout: Duration::from_secs(config.stop_timeout_secs),
        }
    }

    async fn run(&self, args: &[&str], timeout: Duration) -> Result<(Option<i32>, String, String)> {
        if !self.enabled {
            return Err(anyhow::Error::new(crate::provider::NotInstalled("Omarchy's local models are turned off ([omarchy_models] enabled in config.toml).".into())));
        }
        let missing = format!("`{}` was not found: this Omarchy has no local models (or set [omarchy_models] binary in config.toml).", self.binary);
        run_command(&self.binary, args, &[], timeout, &missing, "").await
    }

    /// The text models that are set up.
    async fn status(&self) -> Result<Vec<Model>> {
        let (code, stdout, stderr) = self.run(contract::STATUS, Duration::from_secs(20)).await?;
        if code != Some(0) {
            bail!("`omarchy models status --json` failed. It said:\n{}", last_lines(&stderr, &stdout));
        }
        contract::parse_status(&stdout).ok_or_else(|| anyhow!("`omarchy models status --json` did not print the expected JSON (an object with `models`)."))
    }

    async fn model(&self, name: &str) -> Result<Model> {
        self.status().await?.into_iter().find(|m| m.recipe == name).ok_or_else(|| {
            anyhow!("Omarchy does not report a local model named `{name}` as set up. See `omarchy models status`; set it up with `omarchy models use {name}`.")
        })
    }

    async fn reach(&self, model: &Model) -> Result<Serving> {
        let Some(base_url) = model.endpoint.clone() else {
            bail!("Omarchy reports {} as running but gives no endpoint for it. See `omarchy models status --json`.", model.recipe);
        };
        let context_tokens = match model.context_tokens {
            Some(n) => n,
            None => self.catalog().await.into_iter().find(|r| r.id == model.recipe).and_then(|r| r.context_tokens).unwrap_or_else(|| {
                tracing::warn!("Omarchy states no context size for {}; assuming {FALLBACK_CONTEXT} tokens", model.recipe);
                FALLBACK_CONTEXT
            }),
        };
        // Without the file the call is made with no key, and the server's refusal says why.
        let key_file = contract::key_file();
        let key = if key_file.is_file() { KeySource::File(key_file) } else { KeySource::None };
        let served = served_model(&base_url, key.read().ok().flatten()).await.unwrap_or_else(|| model.recipe.clone());
        Ok(Serving { base_url, key, model: served, context_tokens, location: "local".into() })
    }

    /// The catalog's text recipes; empty when the listing cannot be read.
    async fn catalog(&self) -> Vec<contract::Recipe> {
        match self.run(contract::LIST, Duration::from_secs(20)).await {
            Ok((Some(0), stdout, _)) => contract::parse_list(&stdout),
            _ => vec![],
        }
    }

    /// `omarchy models use <recipe>`: download and set up, passing on what it prints.
    async fn set_up(&self, name: &str, progress: &mpsc::Sender<SwitchProgress>) -> Result<()> {
        use tokio::io::AsyncBufReadExt;
        say(progress, "download", format!("Setting up {name} with `omarchy models use {name}`: it is downloaded first, which can take a long time.")).await;
        let mut child = tokio::process::Command::new(&self.binary)
            .args(contract::set_up(name))
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| anyhow!("cannot run `{} use {name}`: {e}", self.binary))?;
        let stderr = child.stderr.take();
        let errors = tokio::spawn(async move {
            let mut text = String::new();
            if let Some(mut stderr) = stderr {
                let _ = tokio::io::AsyncReadExt::read_to_string(&mut stderr, &mut text).await;
            }
            text
        });
        let mut last = String::new();
        let mut told: Option<tokio::time::Instant> = None;
        let setup_deadline = tokio::time::Instant::now() + Duration::from_secs(30 * 60);
        if let Some(stdout) = child.stdout.take() {
            let mut lines = tokio::io::BufReader::new(stdout).lines();
            loop {
                match tokio::time::timeout_at(setup_deadline, lines.next_line()).await {
                    Ok(Ok(Some(line))) => {
                        // A progress bar redraws its line: only the last drawing matters.
                        let line: String = line.rsplit('\r').next().unwrap_or_default().chars().filter(|c| !c.is_control()).take(200).collect();
                        if line.trim().is_empty() {
                            continue;
                        }
                        last = line.trim().to_string();
                        if told.is_none_or(|t| t.elapsed() >= SETUP_NEWS) {
                            told = Some(tokio::time::Instant::now());
                            say(progress, "download", last.clone()).await;
                        }
                    }
                    Ok(Ok(None)) | Ok(Err(_)) => break,
                    Err(_) => {
                        let _ = child.kill().await;
                        bail!("setting up {name} timed out after 30 minutes");
                    }
                }
            }
        }
        let status = tokio::time::timeout_at(setup_deadline, child.wait())
            .await
            .map_err(|_| anyhow!("setting up {name} timed out after 30 minutes"))?
            .map_err(|e| anyhow!("`omarchy models use {name}` could not be waited for: {e}"))?;
        let stderr = errors.await.unwrap_or_default();
        if !status.success() {
            bail!(
                "setting up {name} failed. `omarchy models use {name}` said:\n{}\nRun that command in a terminal to see it all (it may need to install packages), then try again.",
                last_lines(&stderr, &last)
            );
        }
        Ok(())
    }
}

/// Ask the server what it calls its model.
async fn served_model(base_url: &str, key: Option<String>) -> Option<String> {
    let url = format!("{}/models", base_url.trim_end_matches('/'));
    let client = reqwest::Client::builder().timeout(Duration::from_secs(5)).build().ok()?;
    let mut request = client.get(url);
    if let Some(key) = key {
        request = request.bearer_auth(key);
    }
    let text = request.send().await.ok()?.text().await.ok()?;
    contract::parse_served_model(&text)
}

fn last_lines(stderr: &str, stdout: &str) -> String {
    let text = if stderr.trim().is_empty() { stdout.trim() } else { stderr.trim() };
    if text.is_empty() {
        return "it printed nothing".into();
    }
    let tail: Vec<&str> = text.lines().rev().take(6).collect();
    tail.into_iter().rev().collect::<Vec<_>>().join("\n")
}

#[async_trait]
impl Provider for OmarchyModels {
    fn id(&self) -> &'static str {
        "omarchy"
    }

    /// The catalog's text recipes, set up or not, plus any model that is set up but no
    /// longer in the catalog. Sorted by name.
    async fn list(&self) -> Vec<RecipeInfo> {
        let models = match self.status().await {
            Ok(models) => models,
            Err(e) => {
                if !is_not_installed(&e) {
                    tracing::debug!("Omarchy's local models are not listed: {e:#}");
                }
                return vec![];
            }
        };
        let mut recipes = self.catalog().await;
        for m in &models {
            if !recipes.iter().any(|r| r.id == m.recipe) {
                recipes.push(contract::Recipe { id: m.recipe.clone(), name: m.name.clone(), vendor: m.vendor.clone(), installed: true, ..Default::default() });
            }
        }
        recipes.sort_by(|a, b| a.id.cmp(&b.id));
        recipes
            .into_iter()
            .map(|r| {
                let set_up = models.iter().find(|m| m.recipe == r.id);
                let engine = if r.runtime.is_empty() { String::new() } else { format!(" on the {} engine", r.runtime) };
                let failed = set_up.filter(|m| m.unit == "failed" && !m.error.is_empty()).map(|m| format!(" Last start failed: {}", m.error)).unwrap_or_default();
                RecipeInfo {
                    description: format!("{}{engine}, an Omarchy local model.{failed}", r.name),
                    context_tokens: set_up.and_then(|m| m.context_tokens).or(r.context_tokens),
                    tokens_per_second: r.tokens_per_second,
                    gpu_mib: r.gpu_mib,
                    ram_mib: r.ram_mib,
                    download_mib: r.download_mib,
                    downloaded: r.installed || set_up.is_some(),
                    // A model that is set up has run here, whatever the catalog now says.
                    unfit_reason: r.unfit_reason.filter(|_| set_up.is_none()),
                    source: "omarchy".into(),
                    provider: self.id().into(),
                    name: r.id,
                    ..Default::default()
                }
            })
            .collect()
    }

    async fn up(&self) -> Result<Vec<Up>> {
        Ok(self.status().await?.iter().filter(|m| m.holds_memory()).map(|m| Up { name: m.recipe.clone(), ready: m.ready() }).collect())
    }

    async fn serving(&self, name: &str) -> Result<Serving> {
        self.reach(&self.model(name).await?).await
    }

    async fn prepare(&self, name: &str, _progress: &mpsc::Sender<SwitchProgress>) -> Result<()> {
        if self.status().await?.iter().any(|m| m.recipe == name) {
            return Ok(());
        }
        match self.catalog().await.into_iter().find(|r| r.id == name) {
            None => bail!("Omarchy has no local model named `{name}`. `omarchy models list` shows them."),
            Some(recipe) => match recipe.unfit_reason {
                Some(reason) => bail!("The Omarchy model {name} does not fit this machine: {reason}."),
                None => Ok(()),
            },
        }
    }

    async fn start(&self, name: &str, progress: &mpsc::Sender<SwitchProgress>) -> Result<Serving> {
        if !self.status().await?.iter().any(|m| m.recipe == name) {
            self.set_up(name, progress).await?;
        }
        let mut model = self.model(name).await?;
        if !model.ready() {
            say(progress, "start", format!("Starting {name} with Omarchy. Loading a model can take a minute.")).await;
            if !model.loading() {
                let (code, stdout, stderr) = self.run(&contract::start(name), self.start_timeout).await?;
                if code != Some(0) {
                    bail!("starting {name} failed. `omarchy models start {name}` said:\n{}", last_lines(&stderr, &stdout));
                }
            }
            let deadline = tokio::time::Instant::now() + self.start_timeout;
            loop {
                model = self.model(name).await?;
                if model.ready() {
                    break;
                }
                if model.unit == "failed" {
                    let why = if model.error.is_empty() { "Omarchy reports it as failed".to_string() } else { model.error.clone() };
                    bail!("starting {name} failed: {why}. See why with `omarchy models logs {name}`.");
                }
                if tokio::time::Instant::now() >= deadline {
                    bail!(
                        "{name} did not become ready within {} s (it is `{}/{}`). See `omarchy models logs {name}`, or raise [omarchy_models] start_timeout_secs in config.toml.",
                        self.start_timeout.as_secs(),
                        model.unit,
                        model.sub_state
                    );
                }
                tokio::time::sleep(POLL).await;
            }
        }
        self.reach(&model).await
    }

    async fn stop(&self, name: &str) -> Result<()> {
        let (code, stdout, stderr) = self.run(&contract::stop(name), Duration::from_secs(120)).await?;
        if code != Some(0) {
            bail!("stopping {name} failed. `omarchy models stop {name}` said:\n{}", last_lines(&stderr, &stdout));
        }
        let deadline = tokio::time::Instant::now() + self.stop_timeout;
        loop {
            let Some(still) = self.status().await?.into_iter().find(|m| m.recipe == name && m.holds_memory()) else { return Ok(()) };
            if tokio::time::Instant::now() >= deadline {
                bail!(
                    "Omarchy accepted the stop of {name}, but {} s later it is still `{}`. It may still hold the GPU. Look with `omarchy models status`; if it only needs longer, raise [omarchy_models] stop_timeout_secs in config.toml.",
                    self.stop_timeout.as_secs(),
                    still.unit
                );
            }
            tokio::time::sleep(POLL).await;
        }
    }
}
