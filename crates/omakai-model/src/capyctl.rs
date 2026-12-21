//! Drives the program that runs model servers: list, start, stop and create deployments.
//! Commands and JSON as verified against CapyCTL 0.1.12 and 0.2.2, and as Keystone 0.5.0
//! documents them.
//!
//! CapyCTL was renamed Shardio Keystone in 0.5.0: the binary is `keystone`, its units
//! `keystone-*.service`, its state `~/.local/state/keystone`. The commands, their JSON and
//! their exit codes did not change. Both names are supported, Keystone first: a machine
//! set up with CapyCTL keeps working, and Keystone does not read CapyCTL's state, so one
//! is never put in place of the other unasked. The module, the types and the `[capyctl]`
//! settings keep the old name so that existing config files go on loading.

use crate::provider::{ServerDown, is_not_installed, is_server_down, read_key_file, run_command};
use crate::recipe::Recipe;
use anyhow::{Context, Result, anyhow, bail};
use omakai_core::config::CapyctlConfig;
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// The names the program has had, the current one first.
pub const NAMES: [&str; 2] = ["keystone", "capyctl"];

/// Which of the two the program on this machine is. The binary's name says it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Program {
    #[default]
    Keystone,
    Capyctl,
}

impl Program {
    pub fn of(binary: &Path) -> Program {
        let file = binary.file_name().map(|name| name.to_string_lossy().to_ascii_lowercase()).unwrap_or_default();
        if file.contains("capyctl") { Program::Capyctl } else { Program::Keystone }
    }

    /// As prose names it.
    pub fn name(self) -> &'static str {
        match self {
            Program::Keystone => "Keystone",
            Program::Capyctl => "CapyCTL",
        }
    }

    /// As a command line names it.
    pub fn command(self) -> &'static str {
        match self {
            Program::Keystone => "keystone",
            Program::Capyctl => "capyctl",
        }
    }

    /// The user unit its installer writes for the server and one host together.
    pub fn unit(self) -> &'static str {
        match self {
            Program::Keystone => "keystone-standalone",
            Program::Capyctl => "capyctl-standalone",
        }
    }

    /// Where a standalone role writes its inference API key on its first start.
    pub fn credentials(self, home: &Path) -> PathBuf {
        home.join(".local/state").join(self.command()).join("identity/credentials")
    }
}

/// Where to look for the program, in order. A path is used as it is (with a leading `~/`
/// expanded against `home`). A bare name is looked up on `PATH` and then in `~/.local/bin`,
/// where the installer puts it and which a user service often lacks on its `PATH`; when
/// that name is one of [`NAMES`], the other one is looked for after it, so the default
/// (`keystone`) also finds a CapyCTL and a `capyctl` someone wrote still finds a Keystone.
pub fn candidates(configured: &str, home: &Path, find: impl Fn(&str) -> Option<PathBuf>) -> Vec<PathBuf> {
    if Path::new(configured).components().count() > 1 {
        return vec![omakai_proto::paths::expand_tilde_in(Path::new(configured), home)];
    }
    let mut names = vec![configured];
    if NAMES.contains(&configured) {
        names.extend(NAMES.iter().filter(|name| **name != configured));
    }
    let mut found: Vec<PathBuf> = vec![];
    for name in names {
        for path in [find(name), Some(home.join(".local/bin").join(name))].into_iter().flatten() {
            if !found.contains(&path) {
                found.push(path);
            }
        }
    }
    found
}

/// The program `configured` leads to on this machine, if there is one.
pub fn locate(configured: &str, home: &Path) -> Option<PathBuf> {
    candidates(configured, home, find_in_path).into_iter().find(|path| is_executable(path))
}

fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    path.metadata().is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

fn find_in_path(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path).map(|dir| dir.join(name)).find(|p| is_executable(p))
}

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
    /// Neither `keystone` nor `capyctl` is on this machine.
    Program,
    /// It is installed, and its server role is not running.
    Server(Program),
}

impl Missing {
    /// For a listing, after the model's name. A missing program is introduced by its new
    /// name, with the old one beside it for those who know that.
    pub fn needs(self) -> &'static str {
        match self {
            Missing::Program => "needs Keystone (formerly CapyCTL), which is not installed",
            Missing::Server(Program::Keystone) => "needs Keystone's server, which is not running",
            Missing::Server(Program::Capyctl) => "needs CapyCTL's server, which is not running",
        }
    }

    /// What to run about it.
    pub fn fix(self) -> &'static str {
        match self {
            Missing::Program => "Set it up with: omakai model setup",
            Missing::Server(Program::Keystone) => {
                "Start it with: omakai model setup (or, if you set Keystone up by hand: systemctl --user enable --now keystone-standalone)"
            }
            Missing::Server(Program::Capyctl) => {
                "Start it with: omakai model setup (or, if you set CapyCTL up by hand: systemctl --user enable --now capyctl-standalone)"
            }
        }
    }
}

/// How long a listing waits to learn whether Keystone is there. A list is shown to
/// someone who is waiting, so a program that hangs must not hold it.
const LOOK_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug)]
struct Output {
    program: Program,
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
    /// What the program said, for an error message.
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
pub struct Capyctl {
    /// As the settings name it; [`Capyctl::binary`] is what it leads to now.
    binary: String,
    home: PathBuf,
    server_config: Option<PathBuf>,
    start_timeout: Duration,
    stop_timeout: Duration,
}

/// How often a stopping deployment is looked at.
const STOP_POLL: Duration = Duration::from_millis(250);

impl Capyctl {
    pub fn new(config: &CapyctlConfig) -> Self {
        Self {
            binary: config.binary.clone(),
            home: omakai_proto::paths::home_dir(),
            server_config: config.server_config.clone(),
            start_timeout: Duration::from_secs(config.start_timeout_secs.max(1)),
            stop_timeout: Duration::from_secs(config.stop_timeout_secs),
        }
    }

    /// The program the settings lead to on this machine now, or the name as written when
    /// there is none. Looked up on every call: one installed while the daemon runs is found.
    pub fn binary(&self) -> String {
        locate(&self.binary, &self.home).map_or_else(|| self.binary.clone(), |path| path.display().to_string())
    }

    /// Which program that is, for the words of a message.
    pub fn program(&self) -> Program {
        Program::of(Path::new(&self.binary()))
    }

    /// Run `<program> <args> [--config <server_config>]`.
    async fn run(&self, args: &[&str], timeout: Duration) -> Result<Output> {
        let mut extra: Vec<&std::ffi::OsStr> = vec![];
        if let Some(config) = &self.server_config {
            extra.push("--config".as_ref());
            extra.push(config.as_os_str());
        }
        let binary = self.binary();
        let program = Program::of(Path::new(&binary));
        let looked = if Path::new(&self.binary).components().count() > 1 {
            format!("`{}`", self.binary)
        } else {
            let names = candidates(&self.binary, Path::new(""), |_| None);
            let names: Vec<String> = names.iter().filter_map(|p| p.file_name()).map(|n| format!("`{}`", n.to_string_lossy())).collect();
            format!("{}, on PATH and in ~/.local/bin", names.join(" and "))
        };
        let missing = format!(
            "Keystone (formerly CapyCTL) was not found (looked for {looked}). Set it up with `omakai model setup`, or set [capyctl] binary in config.toml to its path."
        );
        let hint = " Raise [capyctl] start_timeout_secs in config.toml if the model needs longer to load.";
        let (code, stdout, stderr) = run_command(&binary, args, &extra, timeout, &missing, hint).await?;
        let out = Output { program, code, stdout, stderr };
        if !out.ok() && out.mentions("management_unavailable") {
            let name = program.name();
            return Err(anyhow::Error::new(ServerDown(format!(
                "{name}'s server is not running (management_unavailable), so its models cannot be started. Start it with `omakai model setup`, or, if you set {name} up by hand, with `systemctl --user enable --now {}`. Then try again.",
                program.unit()
            ))));
        }
        Ok(out)
    }

    fn fail(&self, what: &str, out: &Output) -> anyhow::Error {
        let code = out.code.map(|c| format!("exit code {c}")).unwrap_or_else(|| "killed by a signal".into());
        anyhow!("{what} failed ({code}). {} said:\n{}", out.program.name(), out.said())
    }

    /// Whether Keystone can be asked to run a model at all, and if not, what is missing.
    /// Anything else that goes wrong (a slow answer, an odd one) is not a known lack:
    /// like unknown hardware, it never rules a recipe out.
    pub async fn missing(&self) -> Option<Missing> {
        match self.run(&["list", "deployments", "--json"], LOOK_TIMEOUT).await {
            Err(e) if is_not_installed(&e) => Some(Missing::Program),
            Err(e) if is_server_down(&e) => Some(Missing::Server(self.program())),
            _ => None,
        }
    }

    /// The engine profiles registered with Keystone (`llamacpp`, `vllm`, a custom name),
    /// or `None` when that cannot be told: the program is missing or down, too old to list
    /// engines, or answered something unexpected. Not knowing never rules a recipe out.
    pub async fn engines(&self) -> Option<Vec<String>> {
        let out = self.run(&["list", "engines", "--json"], LOOK_TIMEOUT).await.ok()?;
        if !out.ok() {
            return None;
        }
        parse_engines(&out.stdout)
    }

    /// The first line `keystone --version` (or `capyctl --version`) prints, or `None` when
    /// it cannot be run or says nothing. Asked without `--config`: the version is not a
    /// question for the server.
    pub async fn version(&self) -> Option<String> {
        let binary = self.binary();
        let (code, stdout, _) = run_command(&binary, &["--version"], &[], LOOK_TIMEOUT, "", "").await.ok()?;
        let line = stdout.lines().map(str::trim).find(|l| !l.is_empty())?;
        (code == Some(0)).then(|| crate::recipe::printable(line))
    }

    /// Check a deployment file offline (`capyctl validate config --file`), before it is
    /// written where recipes are found. `Ok(None)` when it is valid or this CapyCTL has no
    /// such check (an older or missing one): not knowing rules nothing out. `Ok(Some(why))`
    /// when CapyCTL read the file and refused it.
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
            return Err(self.fail(&format!("`{} list deployments`", out.program.command()), &out));
        }
        parse_deployments(&out.stdout)
    }

    /// `<program> start deployment <name> --wait`. A `runtime_retained` failure is cleared
    /// with one stop and one more start.
    pub async fn start(&self, name: &str) -> Result<()> {
        let out = self.start_once(name).await?;
        if out.ok() {
            return Ok(());
        }
        let (program, command) = (out.program.name(), out.program.command());
        // Keystone fetches a model its deployment names on Hugging Face, and gives up
        // waiting before a large one is there. That is not a failure of the model.
        if out.mentions("model_source_pending") {
            bail!("{program} is still downloading the model for {name}. Run `omakai model use {name}` again when it is done; `{command} status deployment {name}` shows how far it is");
        }
        let why = match out.code {
            Some(4) => "there is no room for it: another model is holding the GPU or RAM. Stop it with `omakai model stop` and try again".to_string(),
            Some(13) => format!("the model server failed to launch. See `{command} list deployments` and the {program} logs"),
            Some(10) => "it did not become ready in time".to_string(),
            Some(15) => format!("no {program} host can run it. Start one with `{command} start host`"),
            _ => format!("{program} reported an error"),
        };
        Err(anyhow!("starting {name} failed: {why}. {program} said:\n{}", out.said()))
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

    /// `<program> stop deployment <name>`, then wait until the deployment is seen stopped.
    /// It answers as soon as it accepts the request, while the model is still loaded;
    /// only `observed_state == "stopped"` means the GPU is free and it may be shut down.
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
                let program = self.program();
                bail!(
                    "{} accepted the stop of {name}, but {} s later it is still `{}` ({} ready). It may still hold the GPU. Look with `{} list deployments`, and do not shut {} down before it shows `stopped`. If it only needs longer, raise [capyctl] stop_timeout_secs in config.toml.",
                    program.name(),
                    self.stop_timeout.as_secs(),
                    still.observed_state,
                    still.ready_instances,
                    program.command(),
                    program.name()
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
            let (program, command) = (out.program.name(), out.program.command());
            bail!(
                "{} needs the engine `{engine}`, which is not registered with {program}. Register it with `{command} engine add <path-to-the-engine> --name {engine}` (the recipe's README says which engine and version), then run `omakai model use {}` again. {program} said:\n{}",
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

/// Parse `list deployments --json`.
pub fn parse_deployments(json: &str) -> Result<Vec<Deployment>> {
    let v: Value = serde_json::from_str(json).context("`list deployments --json` did not print JSON; is this Keystone, or CapyCTL 0.1.12 or later?")?;
    let rows = v.as_array().ok_or_else(|| anyhow!("`list deployments --json` printed JSON that is not a list"))?;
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

/// Parse `list engines --json`: `{"engines": [{"engine": "llamacpp", ...}]}` in
/// CapyCTL 0.2.3; `profile` and `name` are read too, for a listing that names it so, and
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

/// The inference API key from `[capyctl] api_key_file`: the bare key, or JSON with `api_key`.
pub fn read_api_key(config: &CapyctlConfig) -> Result<Option<String>> {
    let Some(path) = &config.api_key_file else { return Ok(None) };
    read_key_file(path).context("([capyctl] api_key_file in config.toml)").map(Some)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn version_uses_locate_across_local_bin_and_tilde_paths() {
        let home = tempfile::tempdir().unwrap();
        let bin = home.path().join(".local/bin");
        std::fs::create_dir_all(&bin).unwrap();

        // A bare name not on PATH is found in ~/.local/bin via locate().
        omakai_testkit::write_executable(&bin.join("omakai-keystone-probe"), "#!/bin/sh\necho 'keystone 0.5.0'\n");
        let probed = Capyctl {
            binary: "omakai-keystone-probe".into(),
            home: home.path().to_path_buf(),
            server_config: None,
            start_timeout: Duration::from_secs(5),
            stop_timeout: Duration::from_secs(5),
        };
        assert_eq!(probed.version().await.as_deref(), Some("keystone 0.5.0"));

        // A tilde path in [capyctl] binary is expanded against home before executing.
        let tilde = Capyctl {
            binary: "~/.local/bin/omakai-keystone-probe".into(),
            home: home.path().to_path_buf(),
            server_config: None,
            start_timeout: Duration::from_secs(5),
            stop_timeout: Duration::from_secs(5),
        };
        assert_eq!(tilde.version().await.as_deref(), Some("keystone 0.5.0"));

        // When neither real binary sits on the host PATH, the default `keystone` falls back to
        // ~/.local/bin/capyctl and switches to ~/.local/bin/keystone once present.
        if find_in_path("keystone").is_none() && find_in_path("capyctl").is_none() {
            omakai_testkit::write_executable(&bin.join("capyctl"), "#!/bin/sh\necho 'capyctl 0.3.2'\n");
            let default = Capyctl {
                binary: "keystone".into(),
                home: home.path().to_path_buf(),
                server_config: None,
                start_timeout: Duration::from_secs(5),
                stop_timeout: Duration::from_secs(5),
            };
            assert_eq!(default.version().await.as_deref(), Some("capyctl 0.3.2"));
            omakai_testkit::write_executable(&bin.join("keystone"), "#!/bin/sh\necho 'keystone 0.5.0'\n");
            assert_eq!(default.version().await.as_deref(), Some("keystone 0.5.0"));
        }
    }
}
