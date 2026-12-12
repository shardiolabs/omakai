//! Origin-bound vault metadata (`vault.toml`) and private secret storage (`secret-tool`
//! keyring on Linux, `security` Keychain on macOS, with an atomic `0600` file fallback).

use anyhow::{Context, Result, anyhow, bail};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use tokio::io::AsyncWriteExt;

const SERVICE: &str = "omakai-vault";

/// Blocked environment variable names/prefixes that can alter dynamic linking, shell startup,
/// proxy routing, or Omakai's own paths.
const BLOCKED_ENV_EXACT: &[&str] = &[
    "PATH",
    "HOME",
    "USER",
    "SHELL",
    "IFS",
    "ENV",
    "BASH_ENV",
    "CDPATH",
    "PROMPT_COMMAND",
    "SHELLOPTS",
    "BASHOPTS",
    "GLOBIGNORE",
    "PYTHONPATH",
    "PYTHONSTARTUP",
    "NODE_OPTIONS",
    "PERL5OPT",
    "RUBYOPT",
    "RUSTC_WRAPPER",
    "RUSTFLAGS",
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "ALL_PROXY",
    "NO_PROXY",
];

const BLOCKED_ENV_PREFIXES: &[&str] = &["LD_", "DYLD_", "XDG_", "OMAKAI_", "BASH_FUNC_"];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VaultKind {
    Login,
    ApiKey,
    Token,
    Totp,
}

impl VaultKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Login => "login",
            Self::ApiKey => "api_key",
            Self::Token => "token",
            Self::Totp => "totp",
        }
    }
}

/// Non-secret metadata stored in `vault.toml`. Secret values are never stored here.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VaultEntry {
    pub kind: VaultKind,
    /// Exact canonical origin (`scheme://host[:port]`) this credential is bound to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<String>,
    /// Optional non-secret username or account identifier.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub username: Option<String>,
    /// Optional environment variable name used by `vault__exec`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env_var: Option<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct VaultFile {
    entries: BTreeMap<String, VaultEntry>,
    /// Monotonic revision per name, matched against the envelope stored with the secret so
    /// concurrent metadata/secret updates can never pair an old origin with a new password.
    /// A name keeps its number after `remove` (a revision with no entry): a secret that
    /// could not be cleared from a keyring must never match an entry added later.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    revisions: BTreeMap<String, u64>,
}

/// Marks a stored value as an envelope. What follows is lowercase hex of a JSON object, so the
/// whole value is printable ASCII: macOS `security find-generic-password -w` prints a value
/// with any other byte as hex instead of the value, and a keyring may end it with a newline.
const SECRET_ENVELOPE_PREFIX: &str = "omakai-vault-v1:";

/// What is stored in place of the bare secret: the secret with the revision and origin of the
/// `vault.toml` entry it was saved for.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SecretEnvelope {
    rev: u64,
    #[serde(default)]
    origin: String,
    secret: String,
}

fn wrap_secret(rev: u64, origin: Option<&str>, secret: &str) -> Result<String> {
    let envelope = SecretEnvelope { rev, origin: origin.unwrap_or("").to_string(), secret: secret.to_string() };
    let json = serde_json::to_vec(&envelope).context("cannot encode the vault secret for storage")?;
    let mut out = String::with_capacity(SECRET_ENVELOPE_PREFIX.len() + json.len() * 2);
    out.push_str(SECRET_ENVELOPE_PREFIX);
    for byte in json {
        out.push_str(&format!("{byte:02x}"));
    }
    Ok(out)
}

/// The envelope in `raw`, or `None` when `raw` is not one (a bare secret).
fn parse_envelope(raw: &str) -> Option<SecretEnvelope> {
    let hex = raw.strip_prefix(SECRET_ENVELOPE_PREFIX)?.trim_end();
    if hex.len() % 2 != 0 || !hex.is_ascii() {
        return None;
    }
    let bytes: Option<Vec<u8>> =
        (0..hex.len()).step_by(2).map(|i| u8::from_str_radix(&hex[i..i + 2], 16).ok()).collect();
    serde_json::from_slice(&bytes?).ok()
}

/// The secret in a stored value. An entry with no revision in `vault.toml` was written before
/// envelopes existed and its value is the bare secret, so a vault from an older version keeps
/// working; it gets an envelope the next time the entry is saved.
fn unwrap_secret(name: &str, expected_rev: u64, expected_origin: Option<&str>, raw: String) -> Result<String> {
    match parse_envelope(&raw) {
        Some(envelope) => {
            if envelope.rev != expected_rev || envelope.origin != expected_origin.unwrap_or("") {
                bail!(
                    "the stored secret for vault entry `{name}` was saved for another revision or origin than vault.toml has (an update did not finish, or the keyring was unavailable during one); save it again with: omakai vault add {name}"
                );
            }
            Ok(envelope.secret)
        }
        None if expected_rev == 0 => Ok(raw),
        None => {
            bail!("the stored secret for vault entry `{name}` does not match its metadata; re-add it with: omakai vault add {name}")
        }
    }
}

/// The origin `meta` is bound to, when it is a `login` entry bound to the exact origin of
/// `target_url`. `target_url` is the address of a web page and the refusal reaches the model,
/// so no message here repeats any part of it: a page could name itself to read as an instruction.
fn login_bound_to(name: &str, meta: &VaultEntry, target_url: &str) -> Result<String> {
    if meta.kind != VaultKind::Login {
        bail!(
            "vault entry `{name}` has kind `{}` — `browser__fill_login` only accepts `login` entries",
            meta.kind.as_str()
        );
    }
    let bound = meta.origin.as_deref().ok_or_else(|| {
        anyhow!("vault entry `{name}` has no bound origin; re-add it with `--origin https://<host>`")
    })?;
    let on_page = canonicalize_origin(target_url, false).ok();
    if on_page.as_deref() != Some(bound) {
        bail!(
            "refused: vault login `{name}` is bound to `{bound}`, and the current page is on another origin. Do not sign in on this page; tell the user."
        );
    }
    Ok(bound.to_string())
}

/// Validate a vault entry name (`[a-z0-9][a-z0-9_-]{0,47}`).
pub fn check_name(name: &str) -> Result<()> {
    let ok = !name.is_empty()
        && name.len() <= 48
        && name.chars().next().is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        && name.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '-' | '_'));
    if !ok {
        bail!("`{name}` is not a valid vault entry name. Use lowercase letters, digits, hyphens, or underscores (e.g. `github`).");
    }
    Ok(())
}

/// Canonicalize a URL to its strict origin (`scheme://host[:port]`).
/// Requires `https://` (or loopback `http://`), refuses embedded credentials (`user@host`),
/// and rejects non-origin components when `strict_origin` is true.
pub fn canonicalize_origin(raw: &str, strict_origin: bool) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        bail!("origin is empty");
    }
    let parsed = reqwest::Url::parse(trimmed).with_context(|| format!("`{trimmed}` is not a valid URL"))?;
    if !parsed.username().is_empty() || parsed.password().is_some() {
        bail!("origin must not contain embedded credentials (user@host)");
    }
    let host = parsed.host_str().ok_or_else(|| anyhow!("`{trimmed}` has no host"))?;
    let is_loopback = is_loopback_host(host);
    match parsed.scheme() {
        "https" => {}
        "http" if is_loopback => {}
        scheme => bail!("origin must use https:// (or http:// on loopback), not `{scheme}://`"),
    }
    if strict_origin && ((parsed.path() != "/" && !parsed.path().is_empty()) || parsed.query().is_some() || parsed.fragment().is_some()) {
        bail!("origin must be scheme + host (+ optional port) only, without a path or query: `{trimmed}`");
    }
    let host_lower = host.to_ascii_lowercase();
    let default_port = if parsed.scheme() == "https" { 443 } else { 80 };
    let origin = match parsed.port() {
        Some(p) if p != default_port => format!("{}://{host_lower}:{p}", parsed.scheme()),
        _ => format!("{}://{host_lower}", parsed.scheme()),
    };
    Ok(origin)
}

fn is_loopback_host(host: &str) -> bool {
    let bare = host.strip_prefix('[').and_then(|s| s.strip_suffix(']')).unwrap_or(host);
    if bare.eq_ignore_ascii_case("localhost") || bare.eq_ignore_ascii_case("localhost.") {
        return true;
    }
    match bare.parse::<std::net::IpAddr>() {
        Ok(std::net::IpAddr::V4(ip)) => ip.is_loopback(),
        Ok(std::net::IpAddr::V6(ip)) => ip.is_loopback() || ip.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback()),
        Err(_) => false,
    }
}

/// Validate a POSIX environment variable name and reject dangerous loader/shell/proxy vars.
pub fn check_env_var(name: &str) -> Result<()> {
    let valid = !name.is_empty()
        && name.len() <= 64
        && name.chars().next().is_some_and(|c| c.is_ascii_uppercase() || c == '_')
        && name.chars().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_');
    if !valid {
        bail!("`{name}` is not a valid environment variable name (use uppercase letters, digits, and underscores, e.g. `GITHUB_TOKEN`).");
    }
    if BLOCKED_ENV_EXACT.contains(&name) || BLOCKED_ENV_PREFIXES.iter().any(|p| name.starts_with(p)) {
        bail!("refusing to bind a vault secret to protected environment variable `{name}`.");
    }
    Ok(())
}

/// Key/value secret backend (system keyring or private `0600` files).
#[async_trait]
pub trait SecretStore: Send + Sync {
    async fn load(&self, key: &str) -> Result<Option<String>>;
    async fn save(&self, key: &str, value: &str) -> Result<()>;
    async fn clear(&self, key: &str) -> Result<()>;
    /// Every value held for `key`, the preferred one first. A store made of two (keyring and
    /// file) can hold one in each after the keyring was unavailable; the caller picks the one
    /// whose envelope matches the metadata.
    async fn load_all(&self, key: &str) -> Result<Vec<String>> {
        Ok(self.load(key).await?.into_iter().collect())
    }
}

#[derive(Debug, Default)]
pub struct MemorySecretStore {
    values: Mutex<HashMap<String, String>>,
}

impl MemorySecretStore {
    pub fn new() -> Self {
        Self::default()
    }
}

#[async_trait]
impl SecretStore for MemorySecretStore {
    async fn load(&self, key: &str) -> Result<Option<String>> {
        Ok(self.values.lock().unwrap_or_else(|p| p.into_inner()).get(key).cloned())
    }
    async fn save(&self, key: &str, value: &str) -> Result<()> {
        self.values.lock().unwrap_or_else(|p| p.into_inner()).insert(key.to_string(), value.to_string());
        Ok(())
    }
    async fn clear(&self, key: &str) -> Result<()> {
        self.values.lock().unwrap_or_else(|p| p.into_inner()).remove(key);
        Ok(())
    }
}

/// One `0600` file per entry inside a `0700` directory, written atomically.
#[derive(Debug, Clone)]
pub struct FileSecretStore {
    dir: PathBuf,
}

impl FileSecretStore {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    fn path(&self, key: &str) -> Result<PathBuf> {
        check_name(key)?;
        Ok(self.dir.join(format!("{key}.secret")))
    }
}

#[async_trait]
impl SecretStore for FileSecretStore {
    async fn load(&self, key: &str) -> Result<Option<String>> {
        let path = self.path(key)?;
        match tokio::fs::read_to_string(&path).await {
            Ok(text) => Ok(Some(text)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e).with_context(|| format!("cannot read vault secret {}", path.display())),
        }
    }
    async fn save(&self, key: &str, value: &str) -> Result<()> {
        let (dir, path, value) = (self.dir.clone(), self.path(key)?, value.to_string());
        tokio::task::spawn_blocking(move || write_private_atomic(&dir, &path, &value))
            .await
            .context("vault secret write task failed")?
    }
    async fn clear(&self, key: &str) -> Result<()> {
        let path = self.path(key)?;
        match tokio::fs::remove_file(&path).await {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e).with_context(|| format!("cannot remove vault secret {}", path.display())),
        }
    }
}

/// Linux Secret Service keyring via `secret-tool`.
#[derive(Debug, Clone)]
pub struct SecretToolStore {
    binary: PathBuf,
}

fn is_executable(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else { return false };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

impl SecretToolStore {
    pub fn find() -> Option<Self> {
        let path = std::env::var_os("PATH")?;
        std::env::split_paths(&path)
            .map(|dir| dir.join("secret-tool"))
            .find(|p| is_executable(p))
            .map(Self::with_binary)
    }

    pub fn with_binary(binary: impl Into<PathBuf>) -> Self {
        Self { binary: binary.into() }
    }

    fn command(&self, action: &str, key: &str) -> tokio::process::Command {
        let mut command = tokio::process::Command::new(&self.binary);
        command.arg(action);
        if action == "store" {
            command.arg(format!("--label=Omakai vault: {key}"));
        }
        command.args(["--", "service", SERVICE, "entry", key]);
        command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true);
        command
    }

    async fn run(&self, action: &str, key: &str, input: Option<&str>) -> Result<std::process::Output> {
        let mut child = self
            .command(action, key)
            .spawn()
            .with_context(|| format!("cannot run {}", self.binary.display()))?;
        if let Some(mut stdin) = child.stdin.take() {
            if let Some(input) = input {
                stdin.write_all(input.as_bytes()).await.context("cannot send secret to secret-tool")?;
            }
            drop(stdin);
        }
        match tokio::time::timeout(std::time::Duration::from_secs(20), child.wait_with_output()).await {
            Ok(out) => out.context("secret-tool did not finish"),
            Err(_) => bail!("the keyring did not answer within 20 s (is it locked?)"),
        }
    }
}

#[async_trait]
impl SecretStore for SecretToolStore {
    async fn load(&self, key: &str) -> Result<Option<String>> {
        check_name(key)?;
        let out = self.run("lookup", key, None).await?;
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        if out.status.success() && !text.is_empty() {
            return Ok(Some(text));
        }
        let stderr = String::from_utf8_lossy(&out.stderr);
        if stderr.trim().is_empty() {
            return Ok(None);
        }
        bail!("the keyring could not be read: {}", stderr.trim())
    }
    async fn save(&self, key: &str, value: &str) -> Result<()> {
        check_name(key)?;
        let out = self.run("store", key, Some(value)).await?;
        if !out.status.success() {
            bail!("the keyring refused to store the secret: {}", String::from_utf8_lossy(&out.stderr).trim());
        }
        Ok(())
    }
    async fn clear(&self, key: &str) -> Result<()> {
        check_name(key)?;
        let out = self.run("clear", key, None).await?;
        if !out.status.success() {
            bail!("the keyring could not clear the secret: {}", String::from_utf8_lossy(&out.stderr).trim());
        }
        Ok(())
    }
}

/// macOS Keychain via `/usr/bin/security`.
///
/// Uses `security -i` (stdin command mode) with `-X <hex>` for writes so secret bytes never
/// appear in `argv` or process listings (`ps`).
#[derive(Debug, Clone)]
pub struct SecurityKeychainStore {
    binary: PathBuf,
}

impl SecurityKeychainStore {
    pub fn find() -> Option<Self> {
        let standard = PathBuf::from("/usr/bin/security");
        if is_executable(&standard) {
            return Some(Self::with_binary(standard));
        }
        let path = std::env::var_os("PATH")?;
        std::env::split_paths(&path)
            .map(|dir| dir.join("security"))
            .find(|p| is_executable(p))
            .map(Self::with_binary)
    }

    pub fn with_binary(binary: impl Into<PathBuf>) -> Self {
        Self { binary: binary.into() }
    }

    async fn run(&self, args: &[&str], stdin_data: Option<&str>) -> Result<std::process::Output> {
        let mut command = tokio::process::Command::new(&self.binary);
        command
            .args(args)
            .stdin(if stdin_data.is_some() { Stdio::piped() } else { Stdio::null() })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let mut child = command.spawn().with_context(|| format!("cannot run {}", self.binary.display()))?;
        if let Some(input) = stdin_data
            && let Some(mut stdin) = child.stdin.take()
        {
            stdin.write_all(input.as_bytes()).await.context("cannot send command to security")?;
            drop(stdin);
        }
        match tokio::time::timeout(std::time::Duration::from_secs(20), child.wait_with_output()).await {
            Ok(out) => out.context("security did not finish"),
            Err(_) => bail!("macOS Keychain did not answer within 20 s (is it locked?)"),
        }
    }
}

fn is_keychain_not_found(out: &std::process::Output) -> bool {
    if out.status.code() == Some(44) {
        return true;
    }
    let stderr = String::from_utf8_lossy(&out.stderr).to_ascii_lowercase();
    stderr.contains("could not be found")
}

#[async_trait]
impl SecretStore for SecurityKeychainStore {
    async fn load(&self, key: &str) -> Result<Option<String>> {
        check_name(key)?;
        let out = self.run(&["find-generic-password", "-a", key, "-s", SERVICE, "-w"], None).await?;
        if out.status.success() {
            let raw = String::from_utf8_lossy(&out.stdout);
            let text = raw.strip_suffix("\r\n").or_else(|| raw.strip_suffix('\n')).unwrap_or(&raw);
            if text.is_empty() {
                return Ok(None);
            }
            return Ok(Some(text.to_string()));
        }
        if is_keychain_not_found(&out) {
            return Ok(None);
        }
        bail!("macOS Keychain could not be read: {}", String::from_utf8_lossy(&out.stderr).trim())
    }

    async fn save(&self, key: &str, value: &str) -> Result<()> {
        check_name(key)?;
        // Hex-encode the secret for `-X` inside `security -i` stdin so arbitrary characters
        // need no shell escaping and the secret never appears in `argv`.
        let hex: String = value.as_bytes().iter().map(|b| format!("{b:02x}")).collect();
        let line = format!("add-generic-password -U -a {key} -s {SERVICE} -l \"Omakai vault: {key}\" -X {hex}\n");
        let out = self.run(&["-i"], Some(&line)).await?;
        if !out.status.success() {
            bail!(
                "macOS Keychain refused to store the secret: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        Ok(())
    }

    async fn clear(&self, key: &str) -> Result<()> {
        check_name(key)?;
        let out = self.run(&["delete-generic-password", "-a", key, "-s", SERVICE], None).await?;
        if out.status.success() || is_keychain_not_found(&out) {
            return Ok(());
        }
        bail!(
            "macOS Keychain could not clear the secret: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        )
    }
}

pub struct KeyringOrFile {
    keyring: Arc<dyn SecretStore>,
    file: Arc<dyn SecretStore>,
}

impl KeyringOrFile {
    pub fn new(keyring: Arc<dyn SecretStore>, file: Arc<dyn SecretStore>) -> Self {
        Self { keyring, file }
    }
}

#[async_trait]
impl SecretStore for KeyringOrFile {
    async fn load(&self, key: &str) -> Result<Option<String>> {
        match self.keyring.load(key).await {
            Ok(Some(v)) => return Ok(Some(v)),
            Ok(None) => {}
            Err(e) => tracing::debug!("keyring unavailable, reading private vault file instead: {e:#}"),
        }
        self.file.load(key).await
    }
    async fn save(&self, key: &str, value: &str) -> Result<()> {
        match self.keyring.save(key, value).await {
            Ok(()) => {
                let _ = self.file.clear(key).await;
                Ok(())
            }
            Err(e) => {
                tracing::warn!("keyring unavailable, storing vault secret in a private 0600 file instead: {e:#}");
                self.file.save(key, value).await
            }
        }
    }
    async fn clear(&self, key: &str) -> Result<()> {
        // A save that reached the keyring clears the file, so a value in the file means the
        // latest save could not reach the keyring: the keyring then holds at most an older
        // value, which no entry can match again (revisions are never reused).
        let latest_in_file = matches!(self.file.load(key).await, Ok(Some(_)));
        let keyring = self.keyring.clear(key).await;
        self.file.clear(key).await?;
        match keyring {
            Ok(()) => Ok(()),
            Err(e) if latest_in_file => {
                tracing::warn!("keyring unavailable while clearing a vault secret; the private file was cleared: {e:#}");
                Ok(())
            }
            // The secret may still be in the keyring: saying "removed" would be false.
            Err(e) => Err(e.context(format!(
                "the keyring could not be reached, so the secret for `{key}` may still be in it. Unlock the keyring and try again"
            ))),
        }
    }
    async fn load_all(&self, key: &str) -> Result<Vec<String>> {
        let mut out = Vec::new();
        match self.keyring.load(key).await {
            Ok(value) => out.extend(value),
            Err(e) => tracing::debug!("keyring unavailable, reading private vault file instead: {e:#}"),
        }
        out.extend(self.file.load(key).await?);
        Ok(out)
    }
}

pub fn default_secret_store(dir: impl Into<PathBuf>) -> Arc<dyn SecretStore> {
    let file: Arc<dyn SecretStore> = Arc::new(FileSecretStore::new(dir));
    if cfg!(target_os = "linux")
        && let Some(keyring) = SecretToolStore::find()
    {
        return Arc::new(KeyringOrFile::new(Arc::new(keyring), file));
    }
    if cfg!(target_os = "macos")
        && let Some(keyring) = SecurityKeychainStore::find()
    {
        return Arc::new(KeyringOrFile::new(Arc::new(keyring), file));
    }
    file
}

/// A session-only entry: its metadata, its secret, its revision and when it was last used.
struct SessionSecret {
    meta: VaultEntry,
    secret: String,
    rev: u64,
    used: std::time::Instant,
}

/// Session-only secrets held at once. Past this the one unused for longest is dropped.
pub const MAX_SESSION_SECRETS: usize = 256;

/// A session-only secret unused for this long is dropped: a session has no end the daemon
/// is always told about (a desktop chat is simply not continued), and a secret "for this
/// session" must not stay in memory until the daemon restarts.
pub const SESSION_SECRET_IDLE: std::time::Duration = std::time::Duration::from_secs(8 * 60 * 60);

type SessionSecrets = HashMap<(String, String), SessionSecret>;

/// Resolved metadata, environment variable, secret value, and redaction list for `vault__exec`.
#[derive(Clone)]
pub struct ResolvedExecEnv {
    pub meta: VaultEntry,
    pub env_var: String,
    pub injected: String,
    pub redact: Vec<String>,
}

/// High-level vault combining non-secret metadata (`vault.toml`), private secret storage,
/// and optional session-scoped in-memory ephemeral secrets (never written to disk).
pub struct Vault {
    meta_path: PathBuf,
    secrets: Arc<dyn SecretStore>,
    ephemeral: Mutex<SessionSecrets>,
    next_ephemeral_rev: std::sync::atomic::AtomicU64,
}

impl Vault {
    pub fn default_paths() -> Self {
        let meta_path = omakai_proto::paths::config_dir().join("vault.toml");
        let secrets = default_secret_store(omakai_proto::paths::state_dir().join("vault-secrets"));
        Self::new(meta_path, secrets)
    }

    pub fn new(meta_path: PathBuf, secrets: Arc<dyn SecretStore>) -> Self {
        Self {
            meta_path,
            secrets,
            ephemeral: Mutex::new(HashMap::new()),
            // High bit distinguishes in-memory session revisions from persistent revisions.
            next_ephemeral_rev: std::sync::atomic::AtomicU64::new(1 << 63),
        }
    }

    /// The session-only secrets, without the ones idle for too long as of `now`.
    fn session_secrets_at(&self, now: std::time::Instant) -> std::sync::MutexGuard<'_, SessionSecrets> {
        let mut map = self.ephemeral.lock().unwrap_or_else(|p| p.into_inner());
        map.retain(|_, held| now.saturating_duration_since(held.used) < SESSION_SECRET_IDLE);
        map
    }

    fn session_secrets(&self) -> std::sync::MutexGuard<'_, SessionSecrets> {
        self.session_secrets_at(std::time::Instant::now())
    }

    /// This session's entry `name`, marked as used now.
    fn session_secret(&self, session: &str, name: &str) -> Option<(VaultEntry, String, u64)> {
        let mut map = self.session_secrets();
        let held = map.get_mut(&(session.to_string(), name.to_string()))?;
        held.used = std::time::Instant::now();
        Some((held.meta.clone(), held.secret.clone(), held.rev))
    }

    /// Drop every session-only secret of `session` (its conversation ended).
    pub fn end_session(&self, session: &str) {
        self.session_secrets().retain(|(s, _), _| s != session);
    }

    /// The stored secret for `name` that was saved for this revision and origin. With a
    /// keyring and a file, the first one read may be a value an update could not replace
    /// while the keyring was unavailable, so each is tried before failing.
    async fn load_secret(&self, name: &str, rev: u64, origin: Option<&str>) -> Result<String> {
        let mut mismatch = None;
        for raw in self.secrets.load_all(name).await? {
            match unwrap_secret(name, rev, origin, raw) {
                Ok(secret) => return Ok(secret),
                Err(e) => mismatch = mismatch.or(Some(e)),
            }
        }
        Err(mismatch.unwrap_or_else(|| {
            anyhow!("no secret stored for vault entry `{name}`. Re-add it with: omakai vault add {name}")
        }))
    }

    fn read_file(&self) -> Result<VaultFile> {
        match std::fs::read_to_string(&self.meta_path) {
            Ok(text) => toml::from_str(&text).with_context(|| {
                format!(
                    "{} could not be parsed; fix or move it before modifying the vault",
                    self.meta_path.display()
                )
            }),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(VaultFile::default()),
            Err(e) => Err(e).with_context(|| format!("cannot read {}", self.meta_path.display())),
        }
    }

    fn write_file(&self, file: &VaultFile) -> Result<()> {
        let dir = self.meta_path.parent().unwrap_or_else(|| Path::new("."));
        let body = toml::to_string_pretty(file).context("cannot serialize vault.toml")?;
        let text = format!("# Written by Omakai: vault metadata only. Secret values are stored separately.\n{body}");
        write_private_atomic(dir, &self.meta_path, &text)
    }

    /// Add or update a vault entry and store its secret value outside `vault.toml`.
    pub async fn add(&self, name: &str, mut entry: VaultEntry, secret: &str) -> Result<()> {
        check_name(name)?;
        if secret.is_empty() {
            bail!("secret value is empty; nothing was stored");
        }
        if let Some(raw_origin) = entry.origin.take() {
            entry.origin = Some(canonicalize_origin(&raw_origin, true)?);
        }
        if entry.kind == VaultKind::Login && entry.origin.is_none() {
            bail!("a `login` vault entry requires `--origin https://<host>` so it can never be filled on another site");
        }
        if entry.kind == VaultKind::Totp {
            crate::totp::validate_totp_seed(secret)?;
        }
        if let Some(ref var) = entry.env_var {
            check_env_var(var)?;
        }
        let mut file = self.read_file()?;
        let next_rev = file.revisions.get(name).copied().unwrap_or(0).saturating_add(1);
        let wrapped = wrap_secret(next_rev, entry.origin.as_deref(), secret)?;
        self.secrets.save(name, &wrapped).await?;
        file.entries.insert(name.to_string(), entry);
        file.revisions.insert(name.to_string(), next_rev);
        self.write_file(&file)
    }

    /// List all vault entries (metadata only; never reads or returns secret values).
    pub fn list(&self) -> Result<Vec<(String, VaultEntry)>> {
        let file = self.read_file()?;
        Ok(file.entries.into_iter().collect())
    }

    pub fn get_meta(&self, name: &str) -> Result<Option<VaultEntry>> {
        check_name(name)?;
        let file = self.read_file()?;
        Ok(file.entries.get(name).cloned())
    }

    /// Remove an entry's metadata and clear its stored secret. Returns `true` if it existed.
    /// When the secret cannot be cleared the entry stays listed, so the removal can be tried
    /// again; the name keeps its revision either way.
    pub async fn remove(&self, name: &str) -> Result<bool> {
        check_name(name)?;
        let mut file = self.read_file()?;
        let existed = file.entries.remove(name).is_some();
        let cleared = self.secrets.clear(name).await;
        if !existed {
            // Nothing to keep listed; a leftover that could not be cleared is not this call's.
            return Ok(false);
        }
        cleared.with_context(|| format!("vault entry `{name}` was not removed. Run again: omakai vault remove {name}"))?;
        self.write_file(&file)?;
        self.session_secrets().retain(|(_, n), _| n != name);
        Ok(true)
    }

    /// Verify whether `name` is bound to the exact origin of `target_url` (without loading the secret).
    pub fn check_origin(&self, name: &str, target_url: &str) -> Result<bool> {
        let entry = self
            .get_meta(name)?
            .ok_or_else(|| anyhow!("no vault entry named `{name}`. List entries with: omakai vault list"))?;
        let Some(bound) = entry.origin.as_deref() else {
            return Ok(false);
        };
        let target_origin = canonicalize_origin(target_url, false)?;
        Ok(bound == target_origin)
    }

    fn get_meta_with_rev(&self, name: &str) -> Result<Option<(VaultEntry, u64)>> {
        check_name(name)?;
        let file = self.read_file()?;
        Ok(file.entries.get(name).cloned().map(|entry| {
            let rev = file.revisions.get(name).copied().unwrap_or(0);
            (entry, rev)
        }))
    }

    /// Retrieve a secret ONLY when the entry's bound origin matches `target_url`'s exact origin
    /// (`scheme://host[:port]`). Intended for out-of-band autofill (e.g., browser CDP) where
    /// the model never sees the returned value.
    pub async fn secret_for_origin(&self, name: &str, target_url: &str) -> Result<(VaultEntry, String)> {
        let (entry, rev) = self
            .get_meta_with_rev(name)?
            .ok_or_else(|| anyhow!("no vault entry named `{name}`. List entries with: omakai vault list"))?;
        let bound = entry.origin.as_deref().ok_or_else(|| {
            anyhow!("vault entry `{name}` has no bound origin; re-add it with `--origin https://<host>`")
        })?;
        let target_origin = canonicalize_origin(target_url, false)?;
        if bound != target_origin {
            bail!(
                "refused: vault entry `{name}` is bound to `{bound}`, not `{target_origin}`"
            );
        }
        let secret = self.load_secret(name, rev, Some(bound)).await?;
        Ok((entry, secret))
    }

    /// Verify a `login` entry exists and is bound to `target_url`'s exact canonical origin
    /// without loading the secret (used during approval classification).
    /// Returns `(bound_origin, username, revision)`.
    pub fn check_login_for_origin(
        &self,
        session: Option<&str>,
        name: &str,
        target_url: &str,
    ) -> Result<(String, Option<String>, u64)> {
        check_name(name)?;
        let (meta, rev) = match session {
            Some(s) => {
                if let Some((meta, _, rev)) = self.session_secret(s, name) {
                    Some((meta, rev))
                } else {
                    self.get_meta_with_rev(name)?
                }
            }
            None => {
                let meta = self.get_meta_unambiguous(name)?;
                match meta {
                    Some(m) => {
                        let rev = self.get_meta_with_rev(name)?.map(|(_, r)| r).unwrap_or(0);
                        Some((m, rev))
                    }
                    None => None,
                }
            }
        }
        .ok_or_else(|| anyhow!("no vault entry named `{name}`. List entries with: vault__list or omakai vault list"))?;
        let bound = login_bound_to(name, &meta, target_url)?;
        Ok((bound, meta.username, rev))
    }

    /// Load a `login` entry's metadata, password, and revision for `session` ONLY when it is
    /// `VaultKind::Login` and its bound origin exactly matches `target_url`'s canonical origin.
    pub async fn login_for_origin_in_session(
        &self,
        session: &str,
        name: &str,
        target_url: &str,
    ) -> Result<(VaultEntry, String, u64)> {
        check_name(name)?;
        if let Some((meta, secret, rev)) = self.session_secret(session, name) {
            login_bound_to(name, &meta, target_url)?;
            return Ok((meta, secret, rev));
        }
        let (meta, rev) = self
            .get_meta_with_rev(name)?
            .ok_or_else(|| anyhow!("no vault entry named `{name}`. List entries with: vault__list or omakai vault list"))?;
        // Kind and origin are settled before the keyring is read, so a refusal never loads the password.
        let bound = login_bound_to(name, &meta, target_url)?;
        let secret = self.load_secret(name, rev, Some(&bound)).await?;
        Ok((meta, secret, rev))
    }

    /// Store a session-only secret in memory (never written to disk).
    pub fn set_ephemeral(&self, session: &str, name: &str, mut entry: VaultEntry, secret: String) -> Result<()> {
        check_name(name)?;
        if secret.is_empty() {
            bail!("secret value is empty; nothing was stored");
        }
        if let Some(raw_origin) = entry.origin.take() {
            entry.origin = Some(canonicalize_origin(&raw_origin, true)?);
        }
        if entry.kind == VaultKind::Login && entry.origin.is_none() {
            bail!("a `login` vault entry requires `--origin https://<host>` so it can never be filled on another site");
        }
        if entry.kind == VaultKind::Totp {
            crate::totp::validate_totp_seed(&secret)?;
        }
        if let Some(ref var) = entry.env_var {
            check_env_var(var)?;
        }
        let rev = self.next_ephemeral_rev.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let key = (session.to_string(), name.to_string());
        let mut map = self.session_secrets();
        if !map.contains_key(&key) && map.len() >= MAX_SESSION_SECRETS {
            let oldest = map.iter().min_by_key(|(_, held)| held.used).map(|(key, _)| key.clone());
            if let Some(oldest) = oldest {
                map.remove(&oldest);
            }
        }
        map.insert(key, SessionSecret { meta: entry, secret, rev, used: std::time::Instant::now() });
        Ok(())
    }

    /// List ephemeral entries for a session (metadata only; never returns secrets).
    pub fn list_ephemeral(&self, session: &str) -> Vec<(String, VaultEntry)> {
        let mut out: Vec<(String, VaultEntry)> = self
            .session_secrets()
            .iter()
            .filter(|((s, _), _)| s == session)
            .map(|((_, name), held)| (name.clone(), held.meta.clone()))
            .collect();
        out.sort_by(|a, b| a.0.cmp(&b.0));
        out
    }

    /// Look up metadata for `session`: checks this session's in-memory entry first,
    /// then falls back to persistent `vault.toml`. Never reads another session's entry.
    pub fn get_meta_in_session(&self, session: &str, name: &str) -> Result<Option<VaultEntry>> {
        check_name(name)?;
        if let Some((meta, _, _)) = self.session_secret(session, name) {
            return Ok(Some(meta));
        }
        self.get_meta(name)
    }

    /// Look up metadata without a session context. Succeeds only when persistent `vault.toml`
    /// and all active session-only entries for `name` agree on `(kind, env_var, origin)`.
    pub fn get_meta_unambiguous(&self, name: &str) -> Result<Option<VaultEntry>> {
        check_name(name)?;
        let mut candidates = Vec::new();
        if let Some(meta) = self.get_meta(name)? {
            candidates.push(meta);
        }
        {
            let guard = self.session_secrets();
            for ((_, entry_name), held) in guard.iter() {
                if entry_name == name {
                    candidates.push(held.meta.clone());
                }
            }
        }
        let Some(first) = candidates.first().cloned() else {
            return Ok(None);
        };
        let conflicts = candidates.iter().skip(1).any(|other| {
            other.kind != first.kind || other.env_var != first.env_var || other.origin != first.origin
        });
        if conflicts {
            bail!(
                "vault entry `{name}` has conflicting definitions across sessions or vault.toml; run inside the target session or remove the duplicate entry"
            );
        }
        Ok(Some(first))
    }

    /// Look up metadata from persistent `vault.toml`, falling back to any in-memory session entry.
    pub fn get_meta_any(&self, name: &str) -> Result<Option<VaultEntry>> {
        if let Some(meta) = self.get_meta(name)? {
            return Ok(Some(meta));
        }
        Ok(self.session_secrets().iter().find(|((_, n), _)| n == name).map(|(_, held)| held.meta.clone()))
    }

    /// True when `name` already has a stored or session-only secret available.
    pub async fn has_secret_in_session(&self, session: &str, name: &str) -> bool {
        if check_name(name).is_err() {
            return false;
        }
        if self.session_secret(session, name).is_some() {
            return true;
        }
        if let Ok(Some((meta, rev))) = self.get_meta_with_rev(name)
            && let Ok(val) = self.load_secret(name, rev, meta.origin.as_deref()).await
        {
            return !val.is_empty();
        }
        false
    }

    /// Retrieve `(env_var, secret)` for `session`, checking persistent storage then session-only memory.
    pub async fn secret_for_env_in_session(&self, session: &str, name: &str) -> Result<(String, String)> {
        check_name(name)?;
        if let Some((meta, secret, _)) = self.session_secret(session, name) {
            let env_var = meta.env_var.ok_or_else(|| {
                anyhow!("vault entry `{name}` has no `env_var` configured; re-add it with `--env <VAR>`")
            })?;
            check_env_var(&env_var)?;
            return Ok((env_var, secret));
        }
        self.secret_for_env(name).await
    }

    /// Retrieve `(env_var, secret)` for an entry that has an `env_var` configured.
    pub async fn secret_for_env(&self, name: &str) -> Result<(String, String)> {
        let (entry, rev) = self
            .get_meta_with_rev(name)?
            .ok_or_else(|| anyhow!("no vault entry named `{name}`. List entries with: omakai vault list"))?;
        let env_var = entry.env_var.ok_or_else(|| {
            anyhow!("vault entry `{name}` has no `env_var` configured; re-add it with `--env <VAR>`")
        })?;
        check_env_var(&env_var)?;
        let secret = self.load_secret(name, rev, entry.origin.as_deref()).await?;
        Ok((env_var, secret))
    }

    /// Generate the current 6-digit RFC 6238 TOTP code (and seconds remaining) for a `totp` entry.
    /// Never exposes the raw base32 seed.
    pub async fn totp_code(&self, name: &str) -> Result<(String, u64)> {
        let (entry, rev) = self
            .get_meta_with_rev(name)?
            .ok_or_else(|| anyhow!("no vault entry named `{name}`. List entries with: omakai vault list"))?;
        if entry.kind != VaultKind::Totp {
            bail!(
                "vault entry `{name}` has kind `{}`, not `totp`",
                entry.kind.as_str()
            );
        }
        let seed = self.load_secret(name, rev, entry.origin.as_deref()).await?;
        crate::totp::totp_now(&seed)
    }

    /// Generate the current 6-digit TOTP code ONLY when the `totp` entry's bound origin matches
    /// `target_url`'s exact canonical origin (`scheme://host[:port]`).
    pub async fn totp_code_for_origin(&self, name: &str, target_url: &str) -> Result<(VaultEntry, String, u64)> {
        let (entry, seed) = self.secret_for_origin(name, target_url).await?;
        if entry.kind != VaultKind::Totp {
            bail!(
                "vault entry `{name}` has kind `{}`, not `totp`",
                entry.kind.as_str()
            );
        }
        let (code, remaining) = crate::totp::totp_now(&seed)?;
        Ok((entry, code, remaining))
    }

    /// Resolve the exact entry metadata, environment variable, injected value, and redaction
    /// list for `vault__exec` in `session`. Always refuses `VaultKind::Login` entries.
    pub async fn resolve_exec_env_in_session(&self, session: &str, name: &str) -> Result<ResolvedExecEnv> {
        check_name(name)?;
        let (meta, raw_secret) = if let Some((meta, secret, _)) = self.session_secret(session, name) {
            (meta, secret)
        } else {
            let (entry, rev) = self
                .get_meta_with_rev(name)?
                .ok_or_else(|| anyhow!("no vault entry named `{name}`. List entries with: omakai vault list"))?;
            let secret = self.load_secret(name, rev, entry.origin.as_deref()).await?;
            (entry, secret)
        };
        if meta.kind == VaultKind::Login {
            let origin = meta.origin.as_deref().unwrap_or("a web origin");
            bail!(
                "vault entry `{name}` is a `login` entry bound to `{origin}` and cannot be injected into shell commands via `vault__exec`"
            );
        }
        let env_var = meta.env_var.clone().ok_or_else(|| {
            anyhow!("vault entry `{name}` has no `env_var` configured; re-add it with `--env <VAR>`")
        })?;
        check_env_var(&env_var)?;
        if meta.kind == VaultKind::Totp {
            let (code, _) = crate::totp::totp_now(&raw_secret)?;
            return Ok(ResolvedExecEnv {
                meta,
                env_var,
                injected: code.clone(),
                redact: vec![code, raw_secret],
            });
        }
        Ok(ResolvedExecEnv {
            meta,
            env_var,
            injected: raw_secret.clone(),
            redact: vec![raw_secret],
        })
    }

    /// Resolve `(env_var, value_to_inject, values_to_redact)` for `vault__exec`.
    /// For `totp` entries, injects the live 6-digit TOTP code (not the raw base32 seed) and
    /// redacts both the live code and the raw seed from command output.
    pub async fn exec_env_in_session(&self, session: &str, name: &str) -> Result<(String, String, Vec<String>)> {
        let resolved = self.resolve_exec_env_in_session(session, name).await?;
        Ok((resolved.env_var, resolved.injected, resolved.redact))
    }
}

fn write_private_atomic(dir: &Path, path: &Path, content: &str) -> Result<()> {
    use std::io::Write;
    static TMP_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)
            .with_context(|| format!("cannot create {}", dir.display()))?;
        let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
    }
    #[cfg(not(unix))]
    std::fs::create_dir_all(dir).with_context(|| format!("cannot create {}", dir.display()))?;

    let n = TMP_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let stem = path.file_name().and_then(|s| s.to_str()).unwrap_or("vault");
    let tmp = dir.join(format!(".{stem}.{}.{n}.tmp", std::process::id()));
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts.open(&tmp).with_context(|| format!("cannot write {}", tmp.display()))?;
    if let Err(e) = file.write_all(content.as_bytes()).and_then(|()| file.sync_all()) {
        drop(file);
        let _ = std::fs::remove_file(&tmp);
        return Err(e).with_context(|| format!("cannot write {}", path.display()));
    }
    drop(file);
    if let Err(e) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e).with_context(|| format!("cannot replace {}", path.display()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_session_only_secret_left_unused_is_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let vault = Vault::new(dir.path().join("vault.toml"), Arc::new(MemorySecretStore::new()));
        let entry = VaultEntry {
            kind: VaultKind::Token,
            origin: None,
            username: None,
            env_var: Some("TOK".into()),
            description: String::new(),
        };
        vault.set_ephemeral("s", "tok", entry, "session-secret".into()).unwrap();
        let now = std::time::Instant::now();
        assert_eq!(vault.session_secrets_at(now + SESSION_SECRET_IDLE / 2).len(), 1);
        // Using it starts the time again; left alone past the limit it is gone, from every
        // way of reading it.
        assert!(vault.session_secret("s", "tok").is_some());
        assert!(vault.session_secrets_at(now + SESSION_SECRET_IDLE + std::time::Duration::from_secs(1)).is_empty());
        assert!(vault.session_secret("s", "tok").is_none());
        assert!(vault.list_ephemeral("s").is_empty());
    }
}
