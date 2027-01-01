//! Endpoints as a model provider: OpenAI-compatible servers Omakai does not start or stop,
//! on this machine or anywhere else. They come from `[[model.endpoints]]` in config.toml,
//! from `endpoints.toml` (written by `omakai model endpoint add`), and from the older
//! `[model.endpoint]` and `[cloud]` sections. None exists unless the user adds one.

use crate::provider::{FallbackTarget, KeySource, Provider, Serving, Up};
use crate::recipe::Dirs;
use anyhow::{Context, Result, anyhow, bail};
use async_trait::async_trait;
use omakai_core::config::EndpointEntry;
use omakai_core::{Config, SwitchProgress};
use omakai_proto::RecipeInfo;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use tokio::sync::mpsc;

/// `endpoints.toml`.
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Added {
    endpoints: Vec<EndpointEntry>,
}

/// An endpoint with where it comes from.
struct Known {
    entry: EndpointEntry,
    /// Set for the `[cloud]` section: `cloud` whatever the address.
    cloud: bool,
}

pub(crate) struct Endpoints {
    config: Config,
    file: PathBuf,
}

/// The name the old `[model.endpoint]` or `[cloud]` section is listed under: its model, as before.
pub(crate) fn legacy_name(config: &Config) -> Option<String> {
    match config.model.provider.as_str() {
        "endpoint" => Some(config.model.endpoint.model.clone()),
        "cloud" if config.cloud.enabled => Some(config.cloud.model.clone()),
        _ => None,
    }
}

impl Endpoints {
    pub fn new(config: &Config, dirs: &Dirs) -> Self {
        Self { config: config.clone(), file: dirs.config.join("endpoints.toml") }
    }

    /// The entries in `endpoints.toml`. A broken file is reported and counts as empty.
    fn added(&self) -> Vec<EndpointEntry> {
        match std::fs::read_to_string(&self.file) {
            Ok(text) => toml::from_str::<Added>(&text).map(|a| a.endpoints).unwrap_or_else(|e| {
                tracing::warn!("ignoring {}: {e}", self.file.display());
                vec![]
            }),
            Err(_) => vec![],
        }
    }

    /// Every endpoint, sorted by name. First name wins: config.toml, endpoints.toml, then
    /// the old sections.
    fn known(&self) -> Vec<Known> {
        let model = &self.config.model;
        let mut all: Vec<Known> = model.endpoints.iter().cloned().chain(self.added()).map(|entry| Known { entry, cloud: false }).collect();
        let old = &model.endpoint;
        if model.provider == "endpoint" || *old != Default::default() {
            let entry = EndpointEntry {
                name: old.model.clone(),
                base_url: old.base_url.clone(),
                model: old.model.clone(),
                api_key_env: old.api_key_env.clone(),
                api_key_file: None,
                context_tokens: old.context_tokens,
                ..Default::default()
            };
            all.push(Known { entry, cloud: false });
        }
        let cloud = &self.config.cloud;
        if cloud.enabled && !cloud.base_url.is_empty() && !cloud.model.is_empty() {
            let entry = EndpointEntry {
                name: cloud.model.clone(),
                base_url: cloud.base_url.clone(),
                model: cloud.model.clone(),
                api_key_env: cloud.api_key_env.clone(),
                api_key_file: None,
                context_tokens: cloud.context_tokens,
                ..Default::default()
            };
            all.push(Known { entry, cloud: true });
        } else if model.provider == "cloud" {
            tracing::warn!(
                "[model] provider is `cloud`, but [cloud] is not enabled or lacks base_url and model, so no cloud model is listed. Nothing is sent off this machine."
            );
        }
        let mut seen = std::collections::BTreeSet::new();
        all.retain(|k| !k.entry.name.is_empty() && seen.insert(k.entry.name.clone()));
        all.sort_by(|a, b| a.entry.name.cmp(&b.entry.name));
        all
    }

    /// Read `endpoints.toml`, failing on syntax errors so `add`/`remove` never wipe a broken file.
    fn added_strict(&self) -> Result<Vec<EndpointEntry>> {
        match std::fs::read_to_string(&self.file) {
            Ok(text) => toml::from_str::<Added>(&text)
                .map(|a| a.endpoints)
                .with_context(|| {
                    format!(
                        "{} could not be parsed; fix or move it before modifying endpoints, then run `omakai model`",
                        self.file.display()
                    )
                }),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(vec![]),
            Err(e) => Err(e).with_context(|| format!("cannot read {}", self.file.display())),
        }
    }

    fn write(&self, endpoints: Vec<EndpointEntry>) -> Result<()> {
        use std::io::Write;
        static TMP_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

        let body = toml::to_string(&Added { endpoints }).context("cannot write endpoints.toml")?;
        let text = format!("# Written by Omakai: endpoints added with `omakai model endpoint add`. Keys are never stored here.\n{body}");
        let dir = self.file.parent().unwrap_or(std::path::Path::new("."));
        std::fs::create_dir_all(dir).with_context(|| format!("cannot create {}", dir.display()))?;
        let n = TMP_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let tmp = self.file.with_file_name(format!(".endpoints.toml.{}.{n}.tmp", std::process::id()));
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut f = opts.open(&tmp).with_context(|| format!("cannot write {}", tmp.display()))?;
        if let Err(e) = f.write_all(text.as_bytes()).and_then(|()| f.sync_all()) {
            drop(f);
            let _ = std::fs::remove_file(&tmp);
            return Err(e).with_context(|| format!("cannot write {}", self.file.display()));
        }
        drop(f);
        if let Err(e) = std::fs::rename(&tmp, &self.file) {
            let _ = std::fs::remove_file(&tmp);
            return Err(e).with_context(|| format!("cannot write {}", self.file.display()));
        }
        Ok(())
    }

    pub fn add(&self, entry: EndpointEntry) -> Result<()> {
        let name = entry.name.as_str();
        crate::endpoint_connect::validate_endpoint_name(name)?;
        let parsed = reqwest::Url::parse(&entry.base_url).map_err(|_| {
            anyhow!(
                "`{}` is not a URL. Give the base URL of an OpenAI-compatible API, for example http://127.0.0.1:8080/v1.",
                entry.base_url
            )
        })?;
        if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
            bail!(
                "`{}` is not a URL (expected http:// or https://). Give the base URL of an OpenAI-compatible API, for example http://127.0.0.1:8080/v1.",
                entry.base_url
            );
        }
        if !parsed.username().is_empty() || parsed.password().is_some() {
            bail!("Do not put credentials in the endpoint URL; use `--key-env` or `--key-file` instead.");
        }
        if parsed.query().is_some() || parsed.fragment().is_some() {
            bail!("The endpoint base URL must not contain a query string or fragment.");
        }
        if entry.model.trim().is_empty() {
            bail!("The endpoint needs a model: pass `--model <id>`, the name the server knows the model by.");
        }
        if entry.model.chars().any(char::is_control) {
            bail!("The endpoint model id must not contain control characters.");
        }
        if !entry.api_key_env.is_empty() && entry.api_key_file.is_some() {
            bail!("Give the key as an environment variable (--key-env) or as a file (--key-file), not both.");
        }
        if entry.context_tokens == 0 {
            bail!("The context size must be more than 0 tokens.");
        }
        if entry.first_token_timeout_secs == Some(0) {
            bail!("first_token_timeout_secs must be greater than 0 seconds.");
        }
        if entry.breaker_failures == Some(0) {
            bail!("breaker_failures must be at least 1.");
        }
        validate_prefer_models(name, &entry.prefer_models)?;
        let known = self.known();
        if known.iter().any(|k| k.entry.name == name) {
            bail!("An endpoint named {name} already exists. Remove it first with `omakai model endpoint remove {name}`, or pick another name.");
        }
        let candidate = Known { entry: entry.clone(), cloud: false };
        let _ = resolve_fallbacks(&candidate, &known, true)?;
        let mut added = self.added_strict()?;
        added.push(entry);
        self.write(added)
    }

    pub fn remove(&self, name: &str) -> Result<()> {
        let known = self.known();
        let dependents: Vec<&str> = known
            .iter()
            .filter(|k| k.entry.name != name && k.entry.fallbacks.iter().any(|fb| fb.trim() == name))
            .map(|k| k.entry.name.as_str())
            .collect();
        if !dependents.is_empty() {
            let list = dependents.join(", ");
            bail!(
                "Cannot remove endpoint `{name}` because it is listed in `fallbacks` on `{list}`. Update or remove `{list}` first."
            );
        }
        let mut added = self.added_strict()?;
        let mut removed_keys = Vec::new();
        let before = added.len();
        added.retain(|e| {
            if e.name == name {
                if let Some(key_file) = &e.api_key_file {
                    removed_keys.push(key_file.clone());
                }
                false
            } else {
                true
            }
        });
        if added.len() == before {
            if known.iter().any(|k| k.entry.name == name) {
                bail!("The endpoint {name} is defined in config.toml, not added from the command line. Remove it there.");
            }
            bail!("There is no endpoint named `{name}`. `omakai model list` shows them.");
        }
        let still_used = |key_file: &std::path::Path| {
            added
                .iter()
                .chain(self.config.model.endpoints.iter())
                .any(|e| e.api_key_file.as_deref() == Some(key_file))
        };
        self.write(added.clone())?;
        if let Some(config_dir) = self.file.parent() {
            for key_file in removed_keys {
                if !still_used(&key_file) {
                    crate::endpoint_connect::remove_managed_key(config_dir, &key_file);
                }
            }
        }
        Ok(())
    }
}

/// `local` when the address is this machine, else `cloud` (anything off the machine).
fn location(base_url: &str) -> &'static str {
    let rest = base_url.split_once("://").map_or(base_url, |(_, rest)| rest);
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    let authority = authority.rsplit_once('@').map_or(authority, |(_, host)| host);
    let host = match authority.strip_prefix('[') {
        Some(v6) => v6.split(']').next().unwrap_or_default(),
        None => authority.split(':').next().unwrap_or_default(),
    };
    let local = host.eq_ignore_ascii_case("localhost") || host.parse::<std::net::IpAddr>().is_ok_and(|ip| ip.is_loopback());
    if local { "local" } else { "cloud" }
}

/// Maximum number of fallback endpoints one endpoint entry may chain.
pub(crate) const MAX_FALLBACKS: usize = 3;

fn canonical_origin(base_url: &str) -> Option<(String, String, u16)> {
    let url = reqwest::Url::parse(base_url).ok()?;
    if !matches!(url.scheme(), "http" | "https") {
        return None;
    }
    let host = url.host_str()?.to_ascii_lowercase();
    let port = url.port_or_known_default()?;
    Some((url.scheme().to_ascii_lowercase(), host, port))
}

fn key_source(e: &EndpointEntry) -> KeySource {
    match (&e.api_key_file, e.api_key_env.is_empty()) {
        (Some(file), _) => KeySource::File(file.clone()),
        (None, false) => KeySource::Env(e.api_key_env.clone()),
        (None, true) => KeySource::None,
    }
}

fn validate_prefer_models(endpoint_name: &str, prefer_models: &[String]) -> Result<()> {
    for raw in prefer_models {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            bail!("Endpoint `{endpoint_name}` lists an empty model id in `prefer_models`.");
        }
        if raw.chars().any(char::is_control) {
            bail!("Endpoint `{endpoint_name}` has control characters in `prefer_models`.");
        }
        if omakai_core::is_auto_model(trimmed) {
            bail!(
                "Endpoint `{endpoint_name}` cannot list `auto` inside `prefer_models`; name concrete model IDs instead."
            );
        }
    }
    Ok(())
}

fn resolve_fallbacks(primary: &Known, all: &[Known], strict_missing: bool) -> Result<(Vec<FallbackTarget>, Vec<String>)> {
    let entry = &primary.entry;
    validate_prefer_models(&entry.name, &entry.prefer_models)?;
    if entry.first_token_timeout_secs == Some(0) {
        bail!(
            "Endpoint `{}` sets `first_token_timeout_secs = 0`; use a value of at least 1 second.",
            entry.name
        );
    }
    if entry.breaker_failures == Some(0) {
        bail!(
            "Endpoint `{}` sets `breaker_failures = 0`; use a value of at least 1.",
            entry.name
        );
    }
    if entry.fallbacks.is_empty() {
        return Ok((Vec::new(), Vec::new()));
    }
    let primary_origin = canonical_origin(&entry.base_url).ok_or_else(|| {
        anyhow!("Endpoint `{}` has an invalid base_url `{}`.", entry.name, entry.base_url)
    })?;
    let mut seen = std::collections::BTreeSet::new();
    seen.insert(entry.name.clone());
    let mut targets = Vec::new();
    let mut skipped = Vec::new();
    let mut total_unique = 0usize;
    for raw_name in &entry.fallbacks {
        let fb_name = raw_name.trim();
        if fb_name.is_empty() {
            bail!("Endpoint `{}` lists an empty fallback endpoint name.", entry.name);
        }
        if !seen.insert(fb_name.to_string()) {
            tracing::warn!(
                endpoint = %entry.name,
                fallback = %fb_name,
                "skipping duplicate or self-referential fallback endpoint"
            );
            continue;
        }
        total_unique += 1;
        if total_unique > MAX_FALLBACKS {
            bail!(
                "Endpoint `{}` configures more than {MAX_FALLBACKS} fallbacks.",
                entry.name
            );
        }
        let Some(fb) = all.iter().find(|k| k.entry.name == fb_name) else {
            if strict_missing {
                bail!("Endpoint `{}` names unknown fallback endpoint `{fb_name}`.", entry.name);
            }
            tracing::warn!(
                endpoint = %entry.name,
                fallback = %fb_name,
                "skipping missing fallback endpoint configured on `{}`",
                entry.name
            );
            skipped.push(format!("{fb_name} (endpoint not found)"));
            continue;
        };
        let Some(fb_origin) = canonical_origin(&fb.entry.base_url) else {
            if strict_missing {
                bail!("Fallback endpoint `{fb_name}` has an invalid base_url `{}`.", fb.entry.base_url);
            }
            tracing::warn!(
                endpoint = %entry.name,
                fallback = %fb_name,
                base_url = %fb.entry.base_url,
                "skipping fallback endpoint with invalid base_url"
            );
            skipped.push(format!("{fb_name} (invalid base_url `{}`)", fb.entry.base_url));
            continue;
        };
        if fb_origin != primary_origin && !entry.allow_cross_origin_fallback {
            bail!(
                "Endpoint `{}` configures cross-origin fallback `{fb_name}` ({}), which sends conversation history to another host. Set `allow_cross_origin_fallback = true` on `{}` to allow this.",
                entry.name,
                fb.entry.base_url,
                entry.name
            );
        }
        validate_prefer_models(&fb.entry.name, &fb.entry.prefer_models)?;
        let fb_is_local = !fb.cloud && location(&fb.entry.base_url) == "local";
        targets.push(FallbackTarget {
            name: fb.entry.name.clone(),
            base_url: fb.entry.base_url.clone(),
            key: key_source(&fb.entry),
            model: fb.entry.model.clone(),
            context_tokens: fb.entry.context_tokens,
            prefer_models: fb.entry.prefer_models.clone(),
            is_local: fb_is_local,
        });
    }
    Ok((targets, skipped))
}

fn reach(known: &Known, fallbacks: Vec<FallbackTarget>, skipped_fallbacks: Vec<String>) -> Serving {
    let e = &known.entry;
    let key = key_source(e);
    let location = if known.cloud { "cloud" } else { location(&e.base_url) };
    let first_token_timeout_secs = if fallbacks.is_empty() {
        None
    } else {
        Some(e.first_token_timeout_secs.unwrap_or(45))
    };
    Serving {
        name: e.name.clone(),
        base_url: e.base_url.clone(),
        key,
        model: e.model.clone(),
        context_tokens: e.context_tokens,
        prefer_models: e.prefer_models.clone(),
        location: location.into(),
        fallbacks,
        skipped_fallbacks,
        first_token_timeout_secs,
        breaker_failures: e.breaker_failures,
    }
}

/// How long an endpoint gets to answer before it counts as not there. Short: the status
/// of the daemon waits on it.
const ANSWER_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

async fn url_answers(client: &reqwest::Client, base_url: &str) -> bool {
    let url = format!("{}/models", base_url.trim_end_matches('/'));
    client.get(url).send().await.is_ok()
}

#[async_trait]
impl Provider for Endpoints {
    fn id(&self) -> &'static str {
        "endpoint"
    }

    fn holds_memory(&self) -> bool {
        false
    }

    async fn list(&self) -> Vec<RecipeInfo> {
        let all = self.known();
        all.iter()
            .map(|k| {
                let loc = if k.cloud { "cloud" } else { location(&k.entry.base_url) };
                let what = if loc == "cloud" { "Model off this machine" } else { "OpenAI-compatible server" };
                let needs_setup = resolve_fallbacks(k, &all, false).err().map(|e| format!("{e:#}"));
                let shown_model = if omakai_core::is_auto_model(&k.entry.model) {
                    "auto"
                } else {
                    k.entry.model.as_str()
                };
                RecipeInfo {
                    name: k.entry.name.clone(),
                    description: format!("{what} at {} ({shown_model})", k.entry.base_url),
                    context_tokens: Some(k.entry.context_tokens),
                    downloaded: true,
                    source: "user".into(),
                    provider: self.id().into(),
                    recommended: false,
                    optional: false,
                    needs_setup,
                    ..Default::default()
                }
            })
            .collect()
    }

    async fn up(&self) -> Result<Vec<Up>> {
        Ok(vec![])
    }

    async fn serving(&self, name: &str) -> Result<Serving> {
        let all = self.known();
        let known = all
            .iter()
            .find(|k| k.entry.name == name)
            .ok_or_else(|| anyhow!("There is no endpoint named `{name}`."))?;
        let (fallbacks, skipped_fallbacks) = resolve_fallbacks(known, &all, false)?;
        Ok(reach(known, fallbacks, skipped_fallbacks))
    }

    /// Any answer at all counts, also a refusal for want of a key: the server is there.
    /// When fallbacks are configured, valid, and have readable credentials, an answering
    /// fallback keeps the endpoint usable while the primary is unreachable.
    async fn answers(&self, name: &str) -> bool {
        let all = self.known();
        let Some(known) = all.iter().find(|k| k.entry.name == name) else { return false };
        let Ok(client) = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(ANSWER_TIMEOUT)
            .build()
        else {
            return false;
        };
        if url_answers(&client, &known.entry.base_url).await {
            return true;
        }
        let Ok((fallbacks, _)) = resolve_fallbacks(known, &all, false) else {
            return false;
        };
        for fb in &fallbacks {
            if fb.key.read_strict().is_ok() && url_answers(&client, &fb.base_url).await {
                return true;
            }
        }
        false
    }

    async fn prepare(&self, name: &str, _agreed: &omakai_core::Agreement, _progress: &mpsc::Sender<SwitchProgress>) -> Result<()> {
        let _ = self.serving(name).await?;
        Ok(())
    }

    async fn start(&self, name: &str, _progress: &mpsc::Sender<SwitchProgress>) -> Result<Serving> {
        self.serving(name).await
    }

    async fn stop(&self, _name: &str) -> Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::location;

    #[test]
    fn only_this_machine_is_local() {
        for url in ["http://127.0.0.1:8080/v1", "http://localhost/v1", "http://[::1]:9/v1", "http://LOCALHOST:1", "http://user@127.0.0.2/v1"] {
            assert_eq!(location(url), "local", "{url}");
        }
        for url in ["https://api.example.invalid/v1", "http://192.168.1.20:8080/v1", "http://127.example.invalid/v1", "http://localhost@example.invalid/v1", "http://[2001:db8::1]/v1"] {
            assert_eq!(location(url), "cloud", "{url}");
        }
    }

    #[test]
    fn atomic_write_uses_private_permissions_and_preserves_corrupted_file() {
        use super::{EndpointEntry, Endpoints};
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("endpoints.toml");
        let eps = Endpoints { config: super::Config::default(), file: file.clone() };

        // Rejects embedded credentials and leading dash names.
        let mut bad = EndpointEntry {
            name: "ok".into(),
            base_url: "http://user:pass@127.0.0.1:8080/v1".into(),
            model: "m".into(),
            api_key_env: String::new(),
            api_key_file: None,
            context_tokens: 4096,
            ..Default::default()
        };
        assert!(eps.add(bad.clone()).is_err());
        bad.base_url = "http://127.0.0.1:8080/v1".into();
        bad.name = "-flag".into();
        assert!(eps.add(bad.clone()).is_err());

        // Valid add writes atomically with 0600 permissions.
        bad.name = "local".into();
        eps.add(bad).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&file).unwrap().permissions().mode() & 0o777, 0o600);
        }

        // Corrupted file is not silently wiped by add().
        std::fs::write(&file, "not = [valid toml").unwrap();
        let second = EndpointEntry {
            name: "other".into(),
            base_url: "http://127.0.0.1:9090/v1".into(),
            model: "m2".into(),
            api_key_env: String::new(),
            api_key_file: None,
            context_tokens: 4096,
            ..Default::default()
        };
        assert!(eps.add(second).is_err());
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "not = [valid toml");

        // Validates prefer_models entries (non-empty, no control chars, not "auto").
        let clean_dir = tempfile::tempdir().unwrap();
        let clean_eps = Endpoints {
            config: super::Config::default(),
            file: clean_dir.path().join("endpoints.toml"),
        };
        for bad_pref in ["", "   ", "bad\x07id", "auto", " AUTO "] {
            let entry = EndpointEntry {
                name: "auto-ep".into(),
                base_url: "http://127.0.0.1:8080/v1".into(),
                model: "auto".into(),
                prefer_models: vec![bad_pref.into()],
                ..Default::default()
            };
            assert!(clean_eps.add(entry).is_err(), "must reject prefer_models entry `{bad_pref:?}`");
        }
        let valid_auto = EndpointEntry {
            name: "auto-ep".into(),
            base_url: "http://127.0.0.1:8080/v1".into(),
            model: "auto".into(),
            prefer_models: vec!["qwen4-35b-a3b".into()],
            ..Default::default()
        };
        clean_eps.add(valid_auto).unwrap();
    }
}
