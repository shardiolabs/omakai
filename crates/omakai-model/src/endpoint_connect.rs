//! Helpers for connecting to any OpenAI-compatible endpoint: URL normalization,
//! `/models` discovery, default naming, and private (`0600`) key-file management.

use anyhow::{Context, Result, anyhow, bail};
use serde_json::Value;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Timeout for interactive endpoint discovery (`GET <base>/models`).
const PROBE_TIMEOUT: Duration = Duration::from_secs(10);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// Cap the response body read from `/models` so a misconfigured server cannot exhaust memory.
const MAX_MODELS_BYTES: usize = 8 * 1024 * 1024;
/// Subdirectory under the Omakai config dir where keys entered interactively are stored.
const MANAGED_KEYS_DIR: &str = "endpoint-keys";

/// A model advertised by an OpenAI-compatible `/models` endpoint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredModel {
    pub id: String,
    pub context_tokens: Option<u32>,
}

/// Result of probing an OpenAI-compatible server for its canonical base URL and models.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProbeOutcome {
    pub base_url: String,
    pub models: Vec<DiscoveredModel>,
    /// Set when the server answered without a usable `/models` list so the caller can
    /// prompt for a model ID manually.
    pub note: Option<String>,
}

/// Failure category returned by [`probe_endpoint`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProbeErrorKind {
    InvalidUrl,
    Unauthorized,
    Unreachable,
    HttpStatus(u16),
}

/// Typed error from probing an OpenAI-compatible server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProbeError {
    pub kind: ProbeErrorKind,
    pub message: String,
}

impl ProbeError {
    fn new(kind: ProbeErrorKind, message: impl Into<String>) -> Self {
        Self { kind, message: message.into() }
    }
}

impl std::fmt::Display for ProbeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ProbeError {}

/// Strip terminal control characters from untrusted server text before displaying it.
pub fn sanitize_display(text: &str) -> String {
    text.chars()
        .filter_map(|c| {
            if c == '\t' {
                Some(' ')
            } else if c.is_control() {
                None
            } else {
                Some(c)
            }
        })
        .collect()
}

/// True when `url` uses plain `http://` to a non-loopback host (so a Bearer key would
/// cross the network unencrypted).
pub fn is_cleartext_remote(url: &str) -> bool {
    let Ok(parsed) = reqwest::Url::parse(url) else { return false };
    if parsed.scheme() != "http" {
        return false;
    }
    let Some(host) = parsed.host_str() else { return false };
    let bare = host.trim_matches(['[', ']']);
    !(bare.eq_ignore_ascii_case("localhost") || bare.parse::<std::net::IpAddr>().is_ok_and(|ip| ip.is_loopback()))
}

/// Check that `name` is safe as an endpoint name and as a key filename.
pub fn validate_endpoint_name(name: &str) -> Result<()> {
    if name.is_empty()
        || name.starts_with(['.', '-'])
        || !name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    {
        bail!(
            "`{name}` cannot be used as an endpoint name: use letters, digits, `-`, `_` and `.` only (no leading `-` or `.`)."
        );
    }
    Ok(())
}

/// Normalize a user-supplied endpoint URL:
/// - adds `http://` for loopback or IP literals and `https://` for domain names when no scheme is given,
/// - rejects credentials, query strings, fragments and non-HTTP(S) schemes,
/// - strips trailing slashes and accidental `/chat/completions` or `/models` suffixes.
pub fn normalize_base_url(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        bail!("Enter an endpoint URL, for example http://127.0.0.1:8080/v1 or https://api.openai.com/v1.");
    }
    let with_scheme = if trimmed.contains("://") {
        trimmed.to_string()
    } else {
        let authority = trimmed.split(['/', '?', '#']).next().unwrap_or_default();
        if looks_local_or_ip(authority) {
            format!("http://{trimmed}")
        } else {
            format!("https://{trimmed}")
        }
    };
    let mut parsed = reqwest::Url::parse(&with_scheme).map_err(|_| {
        anyhow!(
            "`{trimmed}` is not a URL. Give the base URL of an OpenAI-compatible API, for example http://127.0.0.1:8080/v1."
        )
    })?;
    if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
        bail!(
            "`{trimmed}` is not a URL (expected http:// or https://). Give the base URL of an OpenAI-compatible API, for example http://127.0.0.1:8080/v1."
        );
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        bail!("Do not put credentials in the endpoint URL; enter the API key separately or use `--key-env` / `--key-file`.");
    }
    if parsed.query().is_some() || parsed.fragment().is_some() {
        bail!("The endpoint base URL must not contain a query string or fragment.");
    }

    let mut path = parsed.path().trim_end_matches('/').to_string();
    let lower = path.to_ascii_lowercase();
    if lower.ends_with("/chat/completions") {
        let keep = path.len() - "/chat/completions".len();
        path.truncate(keep);
    } else if lower.ends_with("/models") {
        let keep = path.len() - "/models".len();
        path.truncate(keep);
    }
    let path = path.trim_end_matches('/').to_string();
    parsed.set_path(&path);
    Ok(parsed.as_str().trim_end_matches('/').to_string())
}

fn looks_local_or_ip(authority: &str) -> bool {
    let host = match authority.strip_prefix('[') {
        Some(rest) => rest.split(']').next().unwrap_or_default(),
        None => authority.split(':').next().unwrap_or_default(),
    };
    host.eq_ignore_ascii_case("localhost") || host.parse::<std::net::IpAddr>().is_ok()
}

/// Candidate OpenAI base URLs to try for `GET <base>/models`, in preference order.
pub fn candidate_base_urls(normalized: &str) -> Vec<String> {
    let Ok(parsed) = reqwest::Url::parse(normalized) else {
        return vec![normalized.to_string()];
    };
    let path = parsed.path().trim_matches('/');
    if path.is_empty() {
        // Most OpenAI-compatible servers (Keystone, Ollama, LM Studio, vLLM, llama.cpp, OpenAI)
        // serve `/v1/models` and `/v1/chat/completions`, so try `/v1` before bare root.
        vec![format!("{normalized}/v1"), normalized.to_string()]
    } else if path.eq_ignore_ascii_case("v1")
        || path.to_ascii_lowercase().ends_with("/v1")
        || path.to_ascii_lowercase().ends_with("/openai")
    {
        vec![normalized.to_string()]
    } else {
        vec![normalized.to_string(), format!("{normalized}/v1")]
    }
}

/// Probe `raw_url` to detect the working OpenAI base URL and discover advertised models.
pub async fn probe_endpoint(raw_url: &str, api_key: Option<&str>) -> std::result::Result<ProbeOutcome, ProbeError> {
    let normalized = normalize_base_url(raw_url).map_err(|e| ProbeError::new(ProbeErrorKind::InvalidUrl, format!("{e:#}")))?;
    let candidates = candidate_base_urls(&normalized);
    let client = reqwest::Client::builder()
        .connect_timeout(CONNECT_TIMEOUT)
        .timeout(PROBE_TIMEOUT)
        .build()
        .map_err(|e| ProbeError::new(ProbeErrorKind::Unreachable, format!("cannot set up the HTTP client: {e}")))?;
    let key = api_key.map(str::trim).filter(|k| !k.is_empty());

    let mut saw_non_json = false;
    let mut saw_not_found = false;
    let mut last_http_err: Option<ProbeError> = None;

    for base in &candidates {
        let url = format!("{base}/models");
        let mut req = client.get(&url).header("Accept", "application/json");
        if let Some(k) = key {
            req = req.bearer_auth(k);
        }
        let resp = match req.send().await {
            Ok(resp) => resp,
            Err(e) => {
                return Err(ProbeError::new(
                    ProbeErrorKind::Unreachable,
                    format!(
                        "Cannot reach {base} ({}). Check the URL and that the server is running.",
                        sanitize_display(&root_cause(&e))
                    ),
                ));
            }
        };
        let status = resp.status();
        if status.as_u16() == 401 || status.as_u16() == 403 {
            return Err(ProbeError::new(
                ProbeErrorKind::Unauthorized,
                format!("The server at {base} returned HTTP {} — check the API key.", status.as_u16()),
            ));
        }
        if status.is_success() {
            let body = read_bounded(resp)
                .await
                .map_err(|e| ProbeError::new(ProbeErrorKind::Unreachable, format!("{e:#}")))?;
            if let Some(models) = parse_models_json(&body) {
                let note = models
                    .is_empty()
                    .then(|| "The server answered, but reported no models. Enter a model ID manually.".to_string());
                return Ok(ProbeOutcome { base_url: base.clone(), models, note });
            }
            saw_non_json = true;
            continue;
        }
        if matches!(status.as_u16(), 404 | 405 | 501) {
            saw_not_found = true;
            continue;
        }
        let detail = read_bounded(resp).await.unwrap_or_default();
        let summary = short_error(&detail);
        let msg = if summary.is_empty() {
            format!("The server at {url} returned HTTP {}.", status.as_u16())
        } else {
            format!("The server at {url} returned HTTP {}: {summary}", status.as_u16())
        };
        last_http_err = Some(ProbeError::new(ProbeErrorKind::HttpStatus(status.as_u16()), msg));
    }

    if let Some(err) = last_http_err
        && !saw_not_found
        && !saw_non_json
    {
        return Err(err);
    }

    let preferred = candidates.into_iter().next().unwrap_or(normalized);
    let note = if saw_non_json {
        "The server answered, but /models did not return a model list. Enter a model ID manually."
    } else if saw_not_found {
        "The server is reachable, but does not expose /models. Enter a model ID manually."
    } else {
        "No models were discovered. Enter a model ID manually."
    };
    Ok(ProbeOutcome { base_url: preferred, models: vec![], note: Some(note.into()) })
}

async fn read_bounded(mut resp: reqwest::Response) -> Result<String> {
    let mut buf = Vec::new();
    while let Some(chunk) = resp.chunk().await.context("reading response from endpoint failed")? {
        let take = (MAX_MODELS_BYTES.saturating_sub(buf.len())).min(chunk.len());
        buf.extend_from_slice(&chunk[..take]);
        if buf.len() >= MAX_MODELS_BYTES {
            break;
        }
    }
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

fn root_cause(e: &reqwest::Error) -> String {
    let mut cur: &dyn std::error::Error = e;
    while let Some(src) = cur.source() {
        cur = src;
    }
    cur.to_string()
}

fn short_error(text: &str) -> String {
    let raw = if let Ok(v) = serde_json::from_str::<Value>(text)
        && let Some(msg) = v
            .get("error")
            .and_then(|e| e.get("message").or(Some(e)))
            .or_else(|| v.get("message"))
            .and_then(Value::as_str)
    {
        msg.trim().to_string()
    } else {
        text.trim().lines().next().unwrap_or_default().to_string()
    };
    sanitize_display(&raw).chars().take(160).collect()
}

/// Parse an OpenAI-compatible `/models` response (`{data: [...]}`, `{models: [...]}`, or `[...]`).
pub fn parse_models_json(text: &str) -> Option<Vec<DiscoveredModel>> {
    let value: Value = serde_json::from_str(text).ok()?;
    let items = value
        .get("data")
        .and_then(Value::as_array)
        .or_else(|| value.get("models").and_then(Value::as_array))
        .or_else(|| value.as_array())?;

    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for item in items {
        let id = match item {
            Value::String(s) => s.trim(),
            Value::Object(map) => map
                .get("id")
                .or_else(|| map.get("name"))
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or_default(),
            _ => continue,
        };
        if id.is_empty() || id.chars().any(char::is_control) || !seen.insert(id.to_string()) {
            continue;
        }
        let context_tokens = extract_context_tokens(item);
        out.push(DiscoveredModel { id: id.to_string(), context_tokens });
    }
    Some(out)
}

fn extract_context_tokens(item: &Value) -> Option<u32> {
    let candidate = item
        .get("context_length")
        .or_else(|| item.get("max_model_len"))
        .or_else(|| item.get("context_window"))
        .or_else(|| item.get("max_context_length"))
        .or_else(|| item.get("input_token_limit"))
        .or_else(|| item.get("meta").and_then(|m| m.get("n_ctx_train")))
        .and_then(Value::as_u64)?;
    if candidate == 0 {
        return None;
    }
    u32::try_from(candidate).ok()
}

/// Suggest a valid, unique endpoint name derived from `model` (falling back to the host of `base_url`).
pub fn suggest_name(base_url: &str, model: &str, existing: &[String]) -> String {
    let from_model = model.trim().rsplit('/').next().unwrap_or_default();
    let mut slug = sanitize_name(from_model);
    if slug.is_empty()
        && let Ok(parsed) = reqwest::Url::parse(base_url)
        && let Some(host) = parsed.host_str()
    {
        slug = sanitize_name(host);
    }
    if slug.is_empty() {
        slug = "endpoint".to_string();
    }
    if !existing.iter().any(|e| e == &slug) {
        return slug;
    }
    for n in 2u32.. {
        let candidate = format!("{slug}-{n}");
        if !existing.iter().any(|e| e == &candidate) {
            return candidate;
        }
    }
    slug
}

fn sanitize_name(raw: &str) -> String {
    let mut out = String::new();
    let mut prev_dash = false;
    for c in raw.chars() {
        if c.is_ascii_alphanumeric() || matches!(c, '_' | '.') {
            out.push(c);
            prev_dash = false;
        } else if !prev_dash {
            out.push('-');
            prev_dash = true;
        }
    }
    let trimmed = out.trim_matches(['.', '-']);
    trimmed.chars().take(48).collect::<String>().trim_end_matches(['.', '-']).to_string()
}

/// Directory for API key files managed by Omakai (`<config_dir>/endpoint-keys`).
pub fn managed_keys_dir(config_dir: &Path) -> PathBuf {
    config_dir.join(MANAGED_KEYS_DIR)
}

/// Path for a named endpoint's managed key file (`<config_dir>/endpoint-keys/<name>.key`).
pub fn managed_key_path(config_dir: &Path, name: &str) -> Result<PathBuf> {
    validate_endpoint_name(name)?;
    Ok(managed_keys_dir(config_dir).join(format!("{name}.key")))
}

/// Atomically write an endpoint's API key to a private `0600` file under `<config_dir>/endpoint-keys/`.
pub fn write_managed_key(config_dir: &Path, name: &str, api_key: &str) -> Result<PathBuf> {
    use std::io::Write;
    static TMP_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

    let key = api_key.trim();
    if key.is_empty() {
        bail!("API key cannot be empty.");
    }
    if key.chars().any(|c| c == '\n' || c == '\r' || c == '\0') {
        bail!("API key must be a single line with no control characters.");
    }
    let path = managed_key_path(config_dir, name)?;
    let dir = managed_keys_dir(config_dir);
    std::fs::create_dir_all(&dir).with_context(|| format!("cannot create {}", dir.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))
            .with_context(|| format!("cannot restrict permissions on {}", dir.display()))?;
    }

    let n = TMP_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp = dir.join(format!(".{name}.{}.{n}.tmp", std::process::id()));
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut f = opts.open(&tmp).with_context(|| format!("cannot write {}", tmp.display()))?;
    if let Err(e) = f.write_all(format!("{key}\n").as_bytes()).and_then(|()| f.sync_all()) {
        drop(f);
        let _ = std::fs::remove_file(&tmp);
        return Err(e).with_context(|| format!("cannot write {}", path.display()));
    }
    drop(f);
    // Atomic create-without-overwrite so a duplicate endpoint name can never clobber an
    // existing endpoint's key file.
    match std::fs::hard_link(&tmp, &path) {
        Ok(()) => {
            let _ = std::fs::remove_file(&tmp);
            Ok(path)
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            let _ = std::fs::remove_file(&tmp);
            bail!(
                "A managed API key for `{name}` already exists. Remove the existing endpoint with `omakai model endpoint remove {name}` or pick another name."
            );
        }
        Err(e) if e.kind() == std::io::ErrorKind::Unsupported => {
            let _ = std::fs::remove_file(&tmp);
            let mut direct = std::fs::OpenOptions::new();
            direct.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                direct.mode(0o600);
            }
            let mut df = match direct.open(&path) {
                Ok(df) => df,
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                    bail!(
                        "A managed API key for `{name}` already exists. Remove the existing endpoint with `omakai model endpoint remove {name}` or pick another name."
                    );
                }
                Err(err) => return Err(err).with_context(|| format!("cannot write {}", path.display())),
            };
            if let Err(err) = df.write_all(format!("{key}\n").as_bytes()).and_then(|()| df.sync_all()) {
                drop(df);
                let _ = std::fs::remove_file(&path);
                return Err(err).with_context(|| format!("cannot write {}", path.display()));
            }
            Ok(path)
        }
        Err(e) => {
            let _ = std::fs::remove_file(&tmp);
            Err(e).with_context(|| format!("cannot write {}", path.display()))
        }
    }
}

/// Remove a key file only if it is a regular file inside `<config_dir>/endpoint-keys/`.
/// Never touches external user-supplied key files or follows symlinks.
pub fn remove_managed_key(config_dir: &Path, key_file: &Path) {
    let dir = managed_keys_dir(config_dir);
    let Some(parent) = key_file.parent() else { return };
    let same_dir = parent == dir.as_path()
        || (std::fs::canonicalize(parent).ok().is_some()
            && std::fs::canonicalize(parent).ok() == std::fs::canonicalize(&dir).ok());
    if !same_dir {
        return;
    }
    if let Ok(meta) = std::fs::symlink_metadata(key_file)
        && meta.file_type().is_file()
    {
        let _ = std::fs::remove_file(key_file);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    async fn serve_once(responses: Vec<(String, String)>) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            for (expected_prefix, raw_response) in responses {
                let Ok((mut sock, _)) = listener.accept().await else { break };
                let mut buf = [0u8; 4096];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                assert!(
                    req.to_ascii_lowercase().contains(&expected_prefix.to_ascii_lowercase()),
                    "expected `{expected_prefix}` in:\n{req}"
                );
                let _ = sock.write_all(raw_response.as_bytes()).await;
            }
        });
        format!("http://127.0.0.1:{}", addr.port())
    }

    #[test]
    fn normalizes_urls_and_strips_common_suffixes() {
        assert_eq!(normalize_base_url("127.0.0.1:8080").unwrap(), "http://127.0.0.1:8080");
        assert_eq!(normalize_base_url("localhost:11434/").unwrap(), "http://localhost:11434");
        assert_eq!(normalize_base_url("192.168.1.50:8000/v1/chat/completions").unwrap(), "http://192.168.1.50:8000/v1");
        assert_eq!(normalize_base_url("api.openai.com/v1/models").unwrap(), "https://api.openai.com/v1");
        assert_eq!(normalize_base_url("https://openrouter.ai/api/v1/").unwrap(), "https://openrouter.ai/api/v1");
        assert!(normalize_base_url("http://user:pass@127.0.0.1:8080/v1").is_err());
        assert!(normalize_base_url("https://api.example.com/v1?x=1").is_err());
        assert!(normalize_base_url("ftp://example.com").is_err());
        assert!(normalize_base_url("   ").is_err());
    }

    #[test]
    fn candidates_try_v1_first_for_bare_hosts() {
        assert_eq!(candidate_base_urls("http://127.0.0.1:11434"), vec!["http://127.0.0.1:11434/v1", "http://127.0.0.1:11434"]);
        assert_eq!(candidate_base_urls("https://api.openai.com/v1"), vec!["https://api.openai.com/v1"]);
        assert_eq!(candidate_base_urls("https://example.com/api"), vec!["https://example.com/api", "https://example.com/api/v1"]);
    }

    #[test]
    fn parses_openai_and_context_fields() {
        let body = r#"{
            "data": [
                {"id": "qwen4-35b", "max_model_len": 32768},
                {"id": "openai/gpt-4o", "context_length": 128000},
                {"id": "local.gguf", "meta": {"n_ctx_train": 65536}},
                {"id": "qwen4-35b"}
            ]
        }"#;
        let models = parse_models_json(body).unwrap();
        assert_eq!(
            models,
            vec![
                DiscoveredModel { id: "qwen4-35b".into(), context_tokens: Some(32768) },
                DiscoveredModel { id: "openai/gpt-4o".into(), context_tokens: Some(128000) },
                DiscoveredModel { id: "local.gguf".into(), context_tokens: Some(65536) },
            ]
        );
    }

    #[test]
    fn suggests_unique_valid_names() {
        assert_eq!(suggest_name("https://openrouter.ai/api/v1", "anthropic/claude-sonnet-4", &[]), "claude-sonnet-4");
        assert_eq!(suggest_name("http://localhost:11434/v1", "llama3.2:latest", &[]), "llama3.2-latest");
        assert_eq!(
            suggest_name("http://localhost:11434/v1", "qwen", &["qwen".into(), "qwen-2".into()]),
            "qwen-3"
        );
        assert_eq!(suggest_name("http://192.168.1.5:8080/v1", "", &[]), "192.168.1.5");
    }

    #[tokio::test]
    async fn probes_v1_models_and_sends_bearer_token() {
        let body = r#"{"data":[{"id":"qwen4","context_length":65536}]}"#;
        let resp = format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}", body.len());
        let base = serve_once(vec![("GET /v1/models".into(), resp)]).await;
        let out = probe_endpoint(&base, Some("sk-secret")).await.unwrap();
        assert_eq!(out.base_url, format!("{base}/v1"));
        assert_eq!(out.models, vec![DiscoveredModel { id: "qwen4".into(), context_tokens: Some(65536) }]);
        assert!(out.note.is_none());
    }

    #[tokio::test]
    async fn falls_back_to_root_when_v1_is_404_and_allows_manual_model_when_models_missing() {
        let not_found = "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n".to_string();
        let ok_body = r#"{"data":[{"id":"m1"}]}"#;
        let ok = format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{ok_body}", ok_body.len());
        let base = serve_once(vec![("GET /v1/models".into(), not_found.clone()), ("GET /models".into(), ok)]).await;
        let out = probe_endpoint(&base, None).await.unwrap();
        assert_eq!(out.base_url, base);
        assert_eq!(out.models, vec![DiscoveredModel { id: "m1".into(), context_tokens: None }]);

        let base2 = serve_once(vec![("GET /v1/models".into(), not_found.clone()), ("GET /models".into(), not_found)]).await;
        let out2 = probe_endpoint(&base2, None).await.unwrap();
        assert_eq!(out2.base_url, format!("{base2}/v1"));
        assert!(out2.models.is_empty());
        assert!(out2.note.is_some());
    }

    #[tokio::test]
    async fn reports_401_without_leaking_key() {
        let unauth = "HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\n\r\n".to_string();
        let base = serve_once(vec![("Authorization: Bearer super-secret-key".into(), unauth)]).await;
        let err = probe_endpoint(&base, Some("super-secret-key")).await.unwrap_err().to_string();
        assert!(err.contains("401"), "{err}");
        assert!(!err.contains("super-secret-key"), "key leaked in error: {err}");
    }

    #[test]
    fn managed_key_file_is_0600_and_only_managed_keys_are_removed() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_managed_key(dir.path(), "my-api", "sk-test-123").unwrap();
        assert_eq!(crate::provider::read_key_file(&path).unwrap(), "sk-test-123");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
            assert_eq!(std::fs::metadata(managed_keys_dir(dir.path())).unwrap().permissions().mode() & 0o777, 0o700);
        }
        // Refuses to overwrite an existing managed key (H1).
        let err = write_managed_key(dir.path(), "my-api", "sk-different").unwrap_err().to_string();
        assert!(err.contains("already exists"), "{err}");
        assert_eq!(crate::provider::read_key_file(&path).unwrap(), "sk-test-123");

        // External file outside endpoint-keys/ is untouched by remove_managed_key.
        let external = dir.path().join("external.key");
        std::fs::write(&external, "keep-me\n").unwrap();
        remove_managed_key(dir.path(), &external);
        assert!(external.exists());

        remove_managed_key(dir.path(), &path);
        assert!(!path.exists());
    }

    #[test]
    fn cleartext_remote_and_control_char_sanitization() {
        assert!(!is_cleartext_remote("http://127.0.0.1:8080/v1"));
        assert!(!is_cleartext_remote("http://localhost:11434/v1"));
        assert!(!is_cleartext_remote("http://[::1]:8080/v1"));
        assert!(!is_cleartext_remote("https://api.openai.com/v1"));
        assert!(is_cleartext_remote("http://192.168.1.50:8080/v1"));
        assert!(is_cleartext_remote("http://example.com/v1"));

        let evil = r#"{"data":[{"id":"bad\u001b[31mmodel"},{"id":"good-model"}]}"#;
        let models = parse_models_json(evil).unwrap();
        assert_eq!(models, vec![DiscoveredModel { id: "good-model".into(), context_tokens: None }]);
    }
}
