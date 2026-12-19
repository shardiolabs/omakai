//! Drives the `keystone` command line: list, start, stop and create deployments.
//! Commands and JSON as verified against Keystone 0.1.12 and 0.2.2.

use crate::provider::{ServerDown, is_not_installed, is_server_down, read_key_file, run_command};
use crate::recipe::Recipe;
use anyhow::{Context, Result, anyhow, bail};
use omakai_core::config::KeystoneConfig;
use serde_json::Value;
use std::path::PathBuf;
use std::time::Duration;

#[derive(Debug, Clone, PartialEq)]
pub struct Deployment {
    pub name: String,
    pub observed_state: String,
    pub ready_instances: u32,
    pub context_tokens: Option<u32>,
}

impl Deployment {
    /// Serving requests now.
    pub fn is_ready(&self) -> bool {
        self.ready_instances > 0
    }
    /// Anything but stopped holds memory (starting, running, stopping, failed-but-retained).
    pub fn is_up(&self) -> bool {
        self.ready_instances > 0 || self.observed_state != "stopped"
    }
}

/// What a recipe waits for before Keystone can run it. The hardware is not in question.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Missing {
    /// The `keystone` program is not on this machine.
    Program,
    /// It is installed, and its server role is not running.
    Server,
}

impl Missing {
    /// For a listing, after the model's name.
    pub fn needs(self) -> &'static str {
        match self {
            Missing::Program => "needs Keystone, which is not installed",
            Missing::Server => "needs Keystone's server, which is not running",
        }
    }

    /// What to run about it.
    pub fn fix(self) -> &'static str {
        match self {
            Missing::Program => "Set it up with: omakai model setup",
            Missing::Server => "Start it with: omakai model setup (or, if you set Keystone up by hand: systemctl --user enable --now keystone-standalone)",
        }
    }
}

/// How long a listing waits to learn whether Keystone is there. A list is shown to
/// someone who is waiting, so a Keystone that hangs must not hold it.
const LOOK_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug)]
struct Output {
    code: Option<i32>,
    stdout: String,
    stderr: String,
}

impl Output {
    fn ok(&self) -> bool {
        self.code == Some(0)
    }
    fn mentions(&self, needle: &str) -> bool {
        self.stdout.contains(needle) || self.stderr.contains(needle)
    }
    /// What Keystone said, for an error message.
    fn said(&self) -> String {
        let text = if self.stderr.trim().is_empty() { self.stdout.trim() } else { self.stderr.trim() };
        if text.is_empty() {
            return "it printed nothing".into();
        }
        let tail: Vec<&str> = text.lines().rev().take(6).collect();
        tail.into_iter().rev().collect::<Vec<_>>().join("\n")
    }
}

#[derive(Debug, Clone)]
pub struct Keystone {
    binary: String,
    server_config: Option<PathBuf>,
    start_timeout: Duration,
    stop_timeout: Duration,
}

/// How often a stopping deployment is looked at.
const STOP_POLL: Duration = Duration::from_millis(250);

impl Keystone {
    pub fn new(config: &KeystoneConfig) -> Self {
        Self {
            binary: config.binary.clone(),
            server_config: config.server_config.clone(),
            start_timeout: Duration::from_secs(config.start_timeout_secs.max(1)),
            stop_timeout: Duration::from_secs(config.stop_timeout_secs),
        }
    }

    /// Run `keystone <args> [--config <server_config>]`.
    async fn run(&self, args: &[&str], timeout: Duration) -> Result<Output> {
        let mut extra: Vec<&std::ffi::OsStr> = vec![];
        if let Some(config) = &self.server_config {
            extra.push("--config".as_ref());
            extra.push(config.as_os_str());
        }
        let missing = format!(
            "Keystone was not found (looked for `{}`). Set it up with `omakai model setup`, or set [keystone] binary in config.toml to its path.",
            self.binary
        );
        let hint = " Raise [keystone] start_timeout_secs in config.toml if the model needs longer to load.";
        let (code, stdout, stderr) = run_command(&self.binary, args, &extra, timeout, &missing, hint).await?;
        let out = Output { code, stdout, stderr };
        if !out.ok() && out.mentions("management_unavailable") {
            return Err(anyhow::Error::new(ServerDown(
                "Keystone's server is not running (management_unavailable), so its models cannot be started. Start it with `omakai model setup`, or, if you set Keystone up by hand, with `systemctl --user enable --now keystone-standalone`. Then try again.".into(),
            )));
        }
        Ok(out)
    }

    fn fail(&self, what: &str, out: &Output) -> anyhow::Error {
        let code = out.code.map(|c| format!("exit code {c}")).unwrap_or_else(|| "killed by a signal".into());
        anyhow!("{what} failed ({code}). Keystone said:\n{}", out.said())
    }

    /// Whether Keystone can be asked to run a model at all, and if not, what is missing.
    /// Anything else that goes wrong (a slow answer, an odd one) is not a known lack:
    /// like unknown hardware, it never rules a recipe out.
    pub async fn missing(&self) -> Option<Missing> {
        match self.run(&["list", "deployments", "--json"], LOOK_TIMEOUT).await {
            Err(e) if is_not_installed(&e) => Some(Missing::Program),
            Err(e) if is_server_down(&e) => Some(Missing::Server),
            _ => None,
        }
    }

    /// The engine profiles registered with Keystone (`llamacpp`, `vllm`, a custom name),
    /// or `None` when that cannot be told: Keystone is missing or down, too old to list
    /// engines, or answered something unexpected. Not knowing never rules a recipe out.
    pub async fn engines(&self) -> Option<Vec<String>> {
        let out = self.run(&["list", "engines", "--json"], LOOK_TIMEOUT).await.ok()?;
        if !out.ok() {
            return None;
        }
        parse_engines(&out.stdout)
    }

    /// The first line `keystone --version` prints, or `None` when it cannot be run or says
    /// nothing. Asked without `--config`: the version is not a question for the server.
    pub async fn version(&self) -> Option<String> {
        let (code, stdout, _) = run_command(&self.binary, &["--version"], &[], LOOK_TIMEOUT, "", "").await.ok()?;
        let line = stdout.lines().map(str::trim).find(|l| !l.is_empty())?;
        (code == Some(0)).then(|| crate::recipe::printable(line))
    }

    /// Check a deployment file offline (`keystone validate config --file`), before it is
    /// written where recipes are found. `Ok(None)` when it is valid or this Keystone has no
    /// such check (an older or missing one): not knowing rules nothing out. `Ok(Some(why))`
    /// when Keystone read the file and refused it.
    pub async fn validate(&self, file: &std::path::Path) -> Result<Option<String>> {
        let file = file.to_string_lossy();
        let out = match self.run(&["validate", "config", "--file", &file], LOOK_TIMEOUT).await {
            Ok(out) => out,
            Err(_) => return Ok(None),
        };
        if out.ok() {
            return Ok(None);
        }
        // A command line parser's words for a subcommand it does not have.
        let unknown = ["unrecognized subcommand", "unexpected argument", "unknown command", "invalid subcommand"];
        if unknown.iter().any(|u| out.mentions(u)) {
            return Ok(None);
        }
        Ok(Some(out.said()))
    }

    pub async fn list(&self) -> Result<Vec<Deployment>> {
        let out = self.run(&["list", "deployments", "--json"], Duration::from_secs(30)).await?;
        if !out.ok() {
            return Err(self.fail("`keystone list deployments`", &out));
        }
        parse_deployments(&out.stdout)
    }

    /// `keystone start deployment <name> --wait`. A `runtime_retained` failure is cleared
    /// with one stop and one more start.
    pub async fn start(&self, name: &str) -> Result<()> {
        let out = self.start_once(name).await?;
        if out.ok() {
            return Ok(());
        }
        // Keystone fetches a model its deployment names on Hugging Face, and gives up
        // waiting before a large one is there. That is not a failure of the model.
        if out.mentions("model_source_pending") {
            bail!("Keystone is still downloading the model for {name}. Run `omakai model use {name}` again when it is done; `keystone status deployment {name}` shows how far it is");
        }
        let why = match out.code {
            Some(4) => "there is no room for it: another model is holding the GPU or RAM. Stop it with `omakai model stop` and try again",
            Some(13) => "the model server failed to launch. See `keystone list deployments` and the Keystone logs",
            Some(10) => "it did not become ready in time",
            Some(15) => "no Keystone host can run it. Start one with `keystone start host`",
            _ => "Keystone reported an error",
        };
        Err(anyhow!("starting {name} failed: {why}. Keystone said:\n{}", out.said()))
    }

    async fn start_once(&self, name: &str) -> Result<Output> {
        let mut out = self.run(&["start", "deployment", name, "--wait"], self.start_timeout).await?;
        if !out.ok() && out.mentions("runtime_retained") {
            tracing::info!("{name}: runtime retained, stopping and starting once more");
            self.stop(name).await?;
            out = self.run(&["start", "deployment", name, "--wait"], self.start_timeout).await?;
        }
        Ok(out)
    }

    /// `keystone stop deployment <name>`, then wait until the deployment is seen stopped.
    /// Keystone answers as soon as it accepts the request, while the model is still loaded;
    /// only `observed_state == "stopped"` means the GPU is free and Keystone may be shut down.
    pub async fn stop(&self, name: &str) -> Result<()> {
        let out = self.run(&["stop", "deployment", name], Duration::from_secs(120)).await?;
        if !out.ok() {
            return Err(self.fail(&format!("stopping {name}"), &out));
        }
        let deadline = tokio::time::Instant::now() + self.stop_timeout;
        loop {
            // A deployment that is gone from the list holds nothing either.
            let seen = self.list().await?.into_iter().find(|d| d.name == name);
            let Some(still) = seen.filter(Deployment::is_up) else { return Ok(()) };
            if tokio::time::Instant::now() >= deadline {
                bail!(
                    "Keystone accepted the stop of {name}, but {} s later it is still `{}` ({} ready). It may still hold the GPU. Look with `keystone list deployments`, and do not shut Keystone down before it shows `stopped`. If it only needs longer, raise [keystone] stop_timeout_secs in config.toml.",
                    self.stop_timeout.as_secs(),
                    still.observed_state,
                    still.ready_instances
                );
            }
            tokio::time::sleep(STOP_POLL).await;
        }
    }

    /// Create the recipe's deployment when Keystone does not have it yet: register the
    /// custom engine first when the recipe has a `manifest.yaml`, then deploy.
    /// `known` is the current deployment list. `engine_ok` is the digest of the custom
    /// engine the person agreed to: an engine from a recipe that did not ship with Omakai
    /// is registered only when it is the one about to be registered. Returns whether
    /// anything was created.
    pub async fn ensure_deployed(&self, recipe: &Recipe, known: &[Deployment], engine_ok: Option<&str>) -> Result<bool> {
        if known.iter().any(|d| d.name == recipe.name) {
            return Ok(false);
        }
        if let Some(engine) = recipe.custom_engine()? {
            if recipe.source != "shipped" && engine_ok != Some(engine.digest.as_str()) {
                bail!("{}", recipe.engine_refusal(&engine));
            }
            let manifest = engine.manifest.to_string_lossy();
            let out = self
                .run(&["engine", "add", "--custom", &engine.executable, "--name", &engine.name, "--manifest", &manifest, "--yes"], Duration::from_secs(120))
                .await?;
            // An engine left from an earlier attempt is fine.
            if !out.ok() && !out.mentions("already") {
                return Err(self.fail(&format!("registering the engine {} for recipe {}", engine.name, recipe.name), &out));
            }
        }
        let file = recipe.deployment_file.to_string_lossy();
        let out = self.run(&["deploy", "model", "--file", &file], Duration::from_secs(300)).await?;
        if !out.ok() && out.mentions("profile_not_published") {
            let engine = recipe.engine.as_deref().unwrap_or("it names");
            bail!(
                "{} needs the engine `{engine}`, which is not registered with Keystone. Register it with `keystone engine add <path-to-the-engine> --name {engine}` (the recipe's README says which engine and version), then run `omakai model use {}` again. Keystone said:\n{}",
                recipe.name,
                recipe.name,
                out.said()
            );
        }
        if !out.ok() {
            return Err(self.fail(&format!("creating the deployment for recipe {}", recipe.name), &out));
        }
        Ok(true)
    }
}

/// Parse `keystone list deployments --json`.
pub fn parse_deployments(json: &str) -> Result<Vec<Deployment>> {
    let v: Value = serde_json::from_str(json).context("`keystone list deployments --json` did not print JSON; is this Keystone 0.1.12 or later?")?;
    let rows = v.as_array().ok_or_else(|| anyhow!("`keystone list deployments --json` printed JSON that is not a list"))?;
    Ok(rows
        .iter()
        .filter_map(|d| {
            Some(Deployment {
                name: d.get("name")?.as_str()?.to_string(),
                observed_state: d.get("observed_state").and_then(Value::as_str).unwrap_or("unknown").to_string(),
                ready_instances: d.get("ready_instances").and_then(Value::as_u64).unwrap_or(0) as u32,
                context_tokens: d.get("context").and_then(|c| c.get("tokens")).and_then(Value::as_u64).map(|n| n as u32),
            })
        })
        .collect())
}

/// Parse `keystone list engines --json`: `{"engines": [{"engine": "llamacpp", ...}]}` in
/// Keystone 0.2.3; `profile` and `name` are read too, for a listing that names it so, and
/// so is a bare list. `None` when it is not
/// JSON of that kind, which is "cannot tell", not "no engines".
pub fn parse_engines(json: &str) -> Option<Vec<String>> {
    let v: Value = serde_json::from_str(json).ok()?;
    let rows = v.get("engines").unwrap_or(&v).as_array()?;
    let mut names: Vec<String> =
        rows.iter().filter_map(|e| e.get("profile").or_else(|| e.get("name")).or_else(|| e.get("engine"))?.as_str().map(str::to_string)).collect();
    names.sort();
    names.dedup();
    Some(names)
}

/// The inference API key from `[keystone] api_key_file`: the bare key, or JSON with `api_key`.
pub fn read_api_key(config: &KeystoneConfig) -> Result<Option<String>> {
    let Some(path) = &config.api_key_file else { return Ok(None) };
    read_key_file(path).context("([keystone] api_key_file in config.toml)").map(Some)
}
