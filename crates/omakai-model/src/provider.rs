//! What a model source has to do for the manager to list its models and switch between
//! them. There are three: Keystone recipes, Omarchy's local models, and endpoints. A fourth
//! is one more implementation of [`Provider`], added to the list in `manager_with`.

use anyhow::{Context, Result, anyhow, bail};
use async_trait::async_trait;
use omakai_core::{Agreement, SwitchProgress};
use omakai_proto::RecipeInfo;
use serde_json::Value;
use std::path::{Path, PathBuf};
use tokio::sync::mpsc;

/// Context assumed when nothing states one.
pub(crate) const FALLBACK_CONTEXT: u32 = 32768;

/// Where the API key of a model comes from. The key itself is read only when a client is
/// built, so it never sits in state, logs or listings.
#[derive(Debug, Clone, PartialEq)]
pub enum KeySource {
    None,
    /// An environment variable of the daemon.
    Env(String),
    /// A file: the bare key, or JSON with an `api_key` field.
    File(PathBuf),
}

impl KeySource {
    pub fn read(&self) -> Result<Option<String>> {
        match self {
            KeySource::None => Ok(None),
            KeySource::Env(name) => {
                let key = std::env::var(name).ok().filter(|k| !k.is_empty());
                if key.is_none() {
                    tracing::warn!("the environment variable {name} holds no API key; calling the model without one");
                }
                Ok(key)
            }
            KeySource::File(path) => read_key_file(path).map(Some),
        }
    }

    /// Resolve a configured credential strictly, failing if a named environment variable
    /// or key file is missing or empty. Used across multi-endpoint fallback chains so an
    /// unset credential never sends an unauthenticated prompt to a remote server.
    pub fn read_strict(&self) -> Result<Option<String>> {
        match self {
            KeySource::None => Ok(None),
            KeySource::Env(name) => {
                let key = std::env::var(name).ok().filter(|k| !k.is_empty()).ok_or_else(|| {
                    anyhow!("the environment variable {name} holds no API key")
                })?;
                Ok(Some(key))
            }
            KeySource::File(path) => read_key_file(path).map(Some),
        }
    }
}

/// An API key file: the bare key, JSON with an `api_key` field, or a `key: value` file
/// (such as Keystone's `~/.local/state/keystone/identity/credentials` containing `api_key: ...`).
pub fn read_key_file(path: &Path) -> Result<String> {
    read_key_file_in(path, &omakai_proto::paths::home_dir())
}

fn read_key_file_in(path: &Path, home: &Path) -> Result<String> {
    let path = omakai_proto::paths::expand_tilde_in(path, home);
    let text = std::fs::read_to_string(&path).with_context(|| format!("cannot read the API key file {}", path.display()))?;
    let text = text.trim();
    let key = if text.starts_with('{') {
        let v: Value = serde_json::from_str(text).with_context(|| format!("{} looks like JSON but does not parse", path.display()))?;
        v.get("api_key")
            .and_then(Value::as_str)
            .map(str::to_string)
            .ok_or_else(|| anyhow!("{} is JSON without an `api_key` field", path.display()))?
    } else if let Some(found) = text.lines().find_map(|line| {
        let rest = line.trim().strip_prefix("api_key:")?;
        let val = rest.trim().trim_matches(|c| c == '"' || c == '\'');
        (!val.is_empty()).then(|| val.to_string())
    }) {
        found
    } else {
        text.to_string()
    };
    if key.is_empty() {
        bail!("the API key file {} is empty", path.display());
    }
    Ok(key)
}

/// One resolved fallback leg for an endpoint.
#[derive(Debug, Clone, PartialEq)]
pub struct FallbackTarget {
    pub name: String,
    pub base_url: String,
    pub key: KeySource,
    pub model: String,
    pub context_tokens: u32,
    pub prefer_models: Vec<String>,
    pub is_local: bool,
}

/// How to reach a model that is serving.
#[derive(Debug, Clone, PartialEq)]
pub struct Serving {
    pub name: String,
    pub base_url: String,
    pub key: KeySource,
    /// Sent as `model` in chat requests, or `"auto"` for dynamic `/models` discovery.
    pub model: String,
    pub context_tokens: u32,
    pub prefer_models: Vec<String>,
    /// `local` or `cloud`.
    pub location: String,
    pub fallbacks: Vec<FallbackTarget>,
    pub skipped_fallbacks: Vec<String>,
    pub first_token_timeout_secs: Option<u64>,
    pub breaker_failures: Option<u32>,
}

/// A model that holds memory now.
#[derive(Debug, Clone, PartialEq)]
pub struct Up {
    pub name: String,
    /// Serving requests (as opposed to loading, stopping or failed but still loaded).
    pub ready: bool,
}

/// The provider's program is not on this machine: it offers nothing, and that is not an error.
#[derive(Debug)]
pub struct NotInstalled(pub String);

impl std::fmt::Display for NotInstalled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for NotInstalled {}

pub fn is_not_installed(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| cause.downcast_ref::<NotInstalled>().is_some())
}

/// The provider's program is installed, but the server it runs models through is not up.
#[derive(Debug)]
pub struct ServerDown(pub String);

impl std::fmt::Display for ServerDown {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ServerDown {}

pub fn is_server_down(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| cause.downcast_ref::<ServerDown>().is_some())
}

/// The provider's program was given its time and did not finish.
#[derive(Debug)]
pub struct TimedOut(pub String);

impl std::fmt::Display for TimedOut {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for TimedOut {}

pub fn is_timed_out(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| cause.downcast_ref::<TimedOut>().is_some())
}

#[async_trait]
pub(crate) trait Provider: Send + Sync {
    /// `keystone`, `omarchy` or `endpoint`: shown in listings and used in `provider:name`.
    fn id(&self) -> &'static str;

    /// False for models Omakai neither starts nor stops (endpoints): they are checked
    /// before anything else is stopped, and there is nothing of theirs to roll back.
    fn holds_memory(&self) -> bool {
        true
    }

    /// Whether the model's server answers right now. Asked only of a model Omakai does
    /// not start itself: nothing else tells whether its server is there. A provider that
    /// runs its models knows from running them.
    async fn answers(&self, _name: &str) -> bool {
        true
    }

    /// Every model on offer, sorted by name, with plain names and `active` unset. A
    /// provider whose models are files on disk lists them whether or not its program is
    /// installed; one that learns its models from its program lists nothing without it.
    async fn list(&self) -> Vec<RecipeInfo>;

    /// What every model of this provider waits for before it can be used, in plain words
    /// for a listing, or `None` when nothing is known to be missing. Asked once for a
    /// listing people read, not for the catalog a switch resolves names in: it may have
    /// to run the provider's program.
    async fn needs_setup(&self) -> Option<String> {
        None
    }

    /// The models of this provider that hold memory now.
    async fn up(&self) -> Result<Vec<Up>>;

    /// How to reach `name`, which is serving. Changes nothing.
    async fn serving(&self, name: &str) -> Result<Serving>;

    /// Everything that can be settled before the running model is touched: does it fit,
    /// is it downloaded, would it run anything nobody agreed to. `agreed` is what the person
    /// read and agreed to, when the model comes from a recipe that did not ship with Omakai.
    async fn prepare(&self, name: &str, agreed: &Agreement, progress: &mpsc::Sender<SwitchProgress>) -> Result<()>;

    /// Start `name` and wait until it serves.
    async fn start(&self, name: &str, progress: &mpsc::Sender<SwitchProgress>) -> Result<Serving>;

    /// Stop `name` and wait until it is seen stopped. An error means it may still be loaded.
    async fn stop(&self, name: &str) -> Result<()>;
}

pub(crate) async fn say(progress: &mpsc::Sender<SwitchProgress>, stage: &str, message: String) {
    let _ = progress.send(SwitchProgress { stage: stage.into(), message }).await;
}

/// Run `binary args extra`, bounded by `timeout` (`timeout_hint` is added to the message
/// when it runs out). A missing binary is [`NotInstalled`] saying `missing`. Returns
/// the exit code (`None`: killed by a signal), stdout and stderr.
pub(crate) async fn run_command(
    binary: &str,
    args: &[&str],
    extra: &[&std::ffi::OsStr],
    timeout: std::time::Duration,
    missing: &str,
    timeout_hint: &str,
) -> Result<(Option<i32>, String, String)> {
    let mut command = tokio::process::Command::new(binary);
    command.args(args).args(extra).stdin(std::process::Stdio::null()).kill_on_drop(true);
    let shown = format!("{binary} {}", args.join(" "));
    // A freshly written executable can be briefly "busy" on Linux; retry that.
    let mut attempt = 0;
    let output = loop {
        match tokio::time::timeout(timeout, command.output()).await {
            Err(_) => return Err(anyhow::Error::new(TimedOut(format!("`{shown}` did not finish within {} s.{timeout_hint}", timeout.as_secs())))),
            Ok(Ok(out)) => break out,
            Ok(Err(e)) if e.kind() == std::io::ErrorKind::NotFound => return Err(anyhow::Error::new(NotInstalled(missing.to_string()))),
            Ok(Err(e)) if e.kind() == std::io::ErrorKind::ExecutableFileBusy && attempt < 5 => {
                attempt += 1;
                tokio::time::sleep(std::time::Duration::from_millis(30)).await;
            }
            Ok(Err(e)) => return Err(e).with_context(|| format!("cannot run `{shown}`")),
        }
    };
    Ok((output.status.code(), String::from_utf8_lossy(&output.stdout).to_string(), String::from_utf8_lossy(&output.stderr).to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_key_file_expands_leading_tilde() {
        let home = tempfile::tempdir().unwrap();
        let cred = home.path().join(".local/state/keystone/identity/credentials");
        std::fs::create_dir_all(cred.parent().unwrap()).unwrap();
        std::fs::write(&cred, "api_key: ks-secret-123\n").unwrap();
        let got = read_key_file_in(Path::new("~/.local/state/keystone/identity/credentials"), home.path()).unwrap();
        assert_eq!(got, "ks-secret-123");
    }
}
