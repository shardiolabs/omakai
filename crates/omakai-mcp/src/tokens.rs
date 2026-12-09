//! Where OAuth tokens live. One small trait so the host does not care, and tests use memory.
//!
//! On Linux the Secret Service keyring is used through `secret-tool` (libsecret) when it is
//! installed; anything it cannot store falls back to a `0600` file in `state_dir()/mcp-tokens/`.

use crate::config::validate_name;
use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use tokio::io::AsyncWriteExt;

/// A key/value secret store. Keys are MCP server names; values are opaque text.
#[async_trait]
pub trait TokenStore: Send + Sync {
    async fn load(&self, key: &str) -> Result<Option<String>>;
    async fn save(&self, key: &str, value: &str) -> Result<()>;
    /// Removing a key that does not exist is fine.
    async fn clear(&self, key: &str) -> Result<()>;
}

/// Forgets everything when the process ends. For tests.
#[derive(Debug, Default)]
pub struct MemoryTokenStore {
    values: Mutex<HashMap<String, String>>,
}

impl MemoryTokenStore {
    pub fn new() -> Self {
        Self::default()
    }

    fn values(&self) -> std::sync::MutexGuard<'_, HashMap<String, String>> {
        self.values.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

#[async_trait]
impl TokenStore for MemoryTokenStore {
    async fn load(&self, key: &str) -> Result<Option<String>> {
        Ok(self.values().get(key).cloned())
    }
    async fn save(&self, key: &str, value: &str) -> Result<()> {
        self.values().insert(key.to_string(), value.to_string());
        Ok(())
    }
    async fn clear(&self, key: &str) -> Result<()> {
        self.values().remove(key);
        Ok(())
    }
}

/// One `0600` file per key inside a `0700` directory.
#[derive(Debug, Clone)]
pub struct FileTokenStore {
    dir: PathBuf,
}

impl FileTokenStore {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    fn path(&self, key: &str) -> PathBuf {
        let safe: String =
            key.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' }).collect();
        self.dir.join(format!("{safe}.json"))
    }
}

fn write_private(dir: &Path, path: &Path, value: &str) -> Result<()> {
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
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
            .with_context(|| format!("cannot restrict {}", dir.display()))?;
    }
    #[cfg(not(unix))]
    {
        std::fs::create_dir_all(dir).with_context(|| format!("cannot create {}", dir.display()))?;
    }
    let n = TMP_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let stem = path.file_name().and_then(|s| s.to_str()).unwrap_or("token");
    let tmp = dir.join(format!(".{stem}.{}.{n}.tmp", std::process::id()));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&tmp).with_context(|| format!("cannot write {}", tmp.display()))?;
    if let Err(e) = file.write_all(value.as_bytes()).and_then(|()| file.sync_all()) {
        drop(file);
        let _ = std::fs::remove_file(&tmp);
        return Err(e).with_context(|| format!("cannot write {}", tmp.display()));
    }
    drop(file);
    if let Err(e) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e).with_context(|| format!("cannot replace {}", path.display()));
    }
    Ok(())
}

#[async_trait]
impl TokenStore for FileTokenStore {
    async fn load(&self, key: &str) -> Result<Option<String>> {
        let path = self.path(key);
        match tokio::fs::read_to_string(&path).await {
            Ok(text) => Ok(Some(text)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e).with_context(|| format!("cannot read {}", path.display())),
        }
    }
    async fn save(&self, key: &str, value: &str) -> Result<()> {
        let (dir, path, value) = (self.dir.clone(), self.path(key), value.to_string());
        tokio::task::spawn_blocking(move || write_private(&dir, &path, &value)).await.context("token write task failed")?
    }
    async fn clear(&self, key: &str) -> Result<()> {
        let path = self.path(key);
        match tokio::fs::remove_file(&path).await {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e).with_context(|| format!("cannot remove {}", path.display())),
        }
    }
}

/// The Secret Service keyring (GNOME Keyring, KWallet), through libsecret's `secret-tool`.
#[derive(Debug, Clone)]
pub struct SecretToolStore {
    binary: PathBuf,
}

const SERVICE: &str = "omakai-mcp";

fn is_executable(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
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
    /// `None` when `secret-tool` is not on `PATH`.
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
            let label = match key.strip_prefix("secrets__") {
                Some(server) => format!("Omakai MCP secrets: {server}"),
                None => format!("Omakai MCP login: {key}"),
            };
            command.arg(format!("--label={label}"));
        }
        command.args(["--", "service", SERVICE, "server", key]);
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
                stdin.write_all(input.as_bytes()).await.context("cannot send the secret to secret-tool")?;
            }
            drop(stdin);
        }
        let wait = tokio::time::timeout(std::time::Duration::from_secs(20), child.wait_with_output());
        match wait.await {
            Ok(output) => output.context("secret-tool did not finish"),
            Err(_) => bail!("the keyring did not answer within 20 s (is it locked?)"),
        }
    }
}

#[async_trait]
impl TokenStore for SecretToolStore {
    async fn load(&self, key: &str) -> Result<Option<String>> {
        let output = self.run("lookup", key, None).await?;
        let text = String::from_utf8_lossy(&output.stdout).into_owned();
        if output.status.success() && !text.is_empty() {
            return Ok(Some(text));
        }
        let stderr = String::from_utf8_lossy(&output.stderr);
        if stderr.trim().is_empty() {
            // `secret-tool lookup` prints nothing and exits 1 when there is no such item.
            return Ok(None);
        }
        bail!("the keyring could not be read: {}", stderr.trim())
    }
    async fn save(&self, key: &str, value: &str) -> Result<()> {
        let output = self.run("store", key, Some(value)).await?;
        if !output.status.success() {
            bail!("the keyring refused to store the login: {}", String::from_utf8_lossy(&output.stderr).trim());
        }
        Ok(())
    }
    async fn clear(&self, key: &str) -> Result<()> {
        let output = self.run("clear", key, None).await?;
        if !output.status.success() {
            bail!("the keyring could not forget the login: {}", String::from_utf8_lossy(&output.stderr).trim());
        }
        Ok(())
    }
}

/// Try the keyring first; whatever it cannot do goes to the file store.
pub struct KeyringOrFile {
    keyring: Arc<dyn TokenStore>,
    file: Arc<dyn TokenStore>,
}

impl KeyringOrFile {
    pub fn new(keyring: Arc<dyn TokenStore>, file: Arc<dyn TokenStore>) -> Self {
        Self { keyring, file }
    }
}

#[async_trait]
impl TokenStore for KeyringOrFile {
    async fn load(&self, key: &str) -> Result<Option<String>> {
        match self.keyring.load(key).await {
            Ok(Some(value)) => return Ok(Some(value)),
            Ok(None) => {}
            Err(e) => tracing::debug!("keyring unavailable, reading the token file instead: {e:#}"),
        }
        self.file.load(key).await
    }
    async fn save(&self, key: &str, value: &str) -> Result<()> {
        match self.keyring.save(key, value).await {
            Ok(()) => {
                // Do not leave an older copy on disk next to the keyring one.
                self.file.clear(key).await.ok();
                Ok(())
            }
            Err(e) => {
                tracing::warn!("keyring unavailable, storing the MCP login in a private file instead: {e:#}");
                self.file.save(key, value).await
            }
        }
    }
    async fn clear(&self, key: &str) -> Result<()> {
        if let Err(e) = self.keyring.clear(key).await {
            tracing::debug!("keyring unavailable while forgetting a login: {e:#}");
        }
        self.file.clear(key).await
    }
}

/// The store the daemon uses: keyring on Linux when `secret-tool` exists, else files in `dir`.
pub fn default_token_store(dir: impl Into<PathBuf>) -> Arc<dyn TokenStore> {
    let file: Arc<dyn TokenStore> = Arc::new(FileTokenStore::new(dir));
    if cfg!(target_os = "linux")
        && let Some(keyring) = SecretToolStore::find()
    {
        return Arc::new(KeyringOrFile::new(Arc::new(keyring), file));
    }
    file
}

/// Validate a secret key name used inside `${secret:<key>}`.
pub fn validate_secret_key(key: &str) -> Result<()> {
    let valid = !key.is_empty()
        && key.len() <= 64
        && key.as_bytes()[0].is_ascii_alphanumeric()
        && key.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        && !key.contains("__");
    if !valid {
        bail!(
            "`{key}` is not a valid secret key: start with a letter or digit, then use 1-64 letters, digits, `-` or `_`, without a double underscore. Retry with a plain key name, for example: omakai mcp secret set <server> api_key"
        );
    }
    Ok(())
}

/// Per-server named secrets stored via `TokenStore` (OS keyring or `0600` atomic file fallback).
/// Stored under `secrets__<server>` so they never collide with OAuth tokens (`<server>`), since
/// `validate_name` forbids `__` in server names.
#[derive(Clone)]
pub struct ServerSecrets {
    store: Arc<dyn TokenStore>,
}

impl ServerSecrets {
    pub fn new(store: Arc<dyn TokenStore>) -> Self {
        Self { store }
    }

    fn storage_key(server: &str) -> String {
        format!("secrets__{server}")
    }

    async fn load_map(&self, server: &str) -> Result<BTreeMap<String, String>> {
        validate_name(server)?;
        let Some(text) = self
            .store
            .load(&Self::storage_key(server))
            .await
            .with_context(|| {
                format!(
                    "cannot read stored secrets for MCP server `{server}`. Check keyring access or permissions in the Omakai state directory."
                )
            })?
        else {
            return Ok(BTreeMap::new());
        };
        serde_json::from_str(&text).with_context(|| {
            format!(
                "stored secrets for MCP server `{server}` could not be read. Re-set them with `omakai mcp secret set {server} <key>` or remove and re-add the server with `omakai mcp remove {server}`."
            )
        })
    }

    /// Fetch a named secret for `server`.
    pub async fn get(&self, server: &str, key: &str) -> Result<Option<String>> {
        validate_secret_key(key)?;
        Ok(self.load_map(server).await?.remove(key))
    }

    /// Store or overwrite a named secret for `server`.
    pub async fn set(&self, server: &str, key: &str, value: &str) -> Result<()> {
        validate_name(server)?;
        validate_secret_key(key)?;
        if value.is_empty() {
            bail!(
                "secret `{key}` for MCP server `{server}` cannot be empty. Provide a non-empty value with: omakai mcp secret set {server} {key}"
            );
        }
        let mut map = self.load_map(server).await?;
        map.insert(key.to_string(), value.to_string());
        let text = serde_json::to_string(&map).context("cannot serialize server secrets")?;
        self.store.save(&Self::storage_key(server), &text).await.with_context(|| {
            format!(
                "cannot save secret `{key}` for MCP server `{server}`. Check keyring access or permissions in the Omakai state directory, then retry: omakai mcp secret set {server} {key}"
            )
        })
    }

    /// Remove one named secret for `server`. Returns `true` if a secret existed.
    pub async fn clear(&self, server: &str, key: &str) -> Result<bool> {
        validate_name(server)?;
        validate_secret_key(key)?;
        let mut map = self.load_map(server).await?;
        let removed = map.remove(key).is_some();
        if !removed {
            return Ok(false);
        }
        if map.is_empty() {
            self.store.clear(&Self::storage_key(server)).await.with_context(|| {
                format!(
                    "cannot remove stored secrets for MCP server `{server}`. Check keyring access or permissions in the Omakai state directory, then retry: omakai mcp secret clear {server} {key}"
                )
            })?;
        } else {
            let text = serde_json::to_string(&map).context("cannot serialize server secrets")?;
            self.store.save(&Self::storage_key(server), &text).await.with_context(|| {
                format!(
                    "cannot update stored secrets for MCP server `{server}`. Check keyring access or permissions in the Omakai state directory, then retry: omakai mcp secret clear {server} {key}"
                )
            })?;
        }
        Ok(true)
    }

    /// Return the stored secret key names for `server` (sorted, never values).
    pub async fn list_keys(&self, server: &str) -> Result<Vec<String>> {
        Ok(self.load_map(server).await?.into_keys().collect())
    }

    /// Remove all stored secrets for `server`.
    pub async fn clear_all(&self, server: &str) -> Result<()> {
        validate_name(server)?;
        self.store.clear(&Self::storage_key(server)).await.with_context(|| {
            format!(
                "cannot clear stored secrets for MCP server `{server}`. Check keyring access or permissions in the Omakai state directory."
            )
        })
    }
}

/// Expand explicit `${secret:<key>}` and `${env:<VAR>}` references in an HTTP header or stdio env value.
///
/// Bare `${...}` text (such as `p${w0rd!}x` or `${FOO}`) passes through untouched as literal text.
/// Use `$${secret:...}` or `$${env:...}` to pass a literal `${secret:...}` or `${env:...}`.
/// Errors never echo raw or surrounding values.
pub async fn resolve_template(
    server: &str,
    field_name: &str,
    raw: &str,
    secrets: &ServerSecrets,
) -> Result<String> {
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(pos) = rest.find('$') {
        out.push_str(&rest[..pos]);
        let tail = &rest[pos..];
        if tail.starts_with("$${secret:") || tail.starts_with("$${env:") {
            out.push_str("${");
            rest = &tail[3..];
        } else if let Some(after) = tail.strip_prefix("${secret:") {
            let Some(end) = after.find('}') else {
                bail!(
                    "unclosed `${{secret:...}}` reference in `{field_name}` for MCP server `{server}`. Close it with `}}` in mcp.toml (or write `$${{secret:...}}` for literal text), then run `omakai daemon restart`."
                );
            };
            let key = &after[..end];
            if validate_secret_key(key).is_err() {
                bail!(
                    "invalid secret key in `${{secret:...}}` reference in `{field_name}` for MCP server `{server}`: start with a letter or digit and use 1-64 letters, digits, `-` or `_` (no `__`). Fix it in mcp.toml and run `omakai daemon restart`."
                );
            }
            let Some(val) = secrets.get(server, key).await? else {
                bail!(
                    "missing secret `{key}` for MCP server `{server}` (referenced in `{field_name}`). Store it with: omakai mcp secret set {server} {key}"
                );
            };
            out.push_str(&val);
            rest = &after[end + 1..];
        } else if let Some(after) = tail.strip_prefix("${env:") {
            let Some(end) = after.find('}') else {
                bail!(
                    "unclosed `${{env:...}}` reference in `{field_name}` for MCP server `{server}`. Close it with `}}` in mcp.toml (or write `$${{env:...}}` for literal text), then run `omakai daemon restart`."
                );
            };
            let var = &after[..end];
            let valid_env = !var.is_empty()
                && (var.as_bytes()[0].is_ascii_alphabetic() || var.as_bytes()[0] == b'_')
                && var.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_');
            if !valid_env {
                bail!(
                    "invalid environment variable name in `${{env:...}}` reference in `{field_name}` for MCP server `{server}`: start with a letter or `_` and use letters, digits or `_`. Fix it in mcp.toml and run `omakai daemon restart`."
                );
            }
            match std::env::var(var) {
                Ok(val) => out.push_str(&val),
                Err(std::env::VarError::NotPresent) => bail!(
                    "environment variable `{var}` for MCP server `{server}` (referenced in `{field_name}`) is not set. Export `{var}` in the daemon environment and run `omakai daemon restart`, or store a secret with: omakai mcp secret set {server} <key>"
                ),
                Err(std::env::VarError::NotUnicode(_)) => bail!(
                    "environment variable `{var}` for MCP server `{server}` (referenced in `{field_name}`) is not valid UTF-8. Fix its value in the daemon environment and run `omakai daemon restart`."
                ),
            }
            rest = &after[end + 1..];
        } else {
            out.push('$');
            rest = &tail[1..];
        }
    }
    out.push_str(rest);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn memory_store_round_trip() {
        let store = MemoryTokenStore::new();
        assert_eq!(store.load("a").await.unwrap(), None);
        store.save("a", "secret").await.unwrap();
        assert_eq!(store.load("a").await.unwrap().as_deref(), Some("secret"));
        store.clear("a").await.unwrap();
        store.clear("a").await.unwrap();
        assert_eq!(store.load("a").await.unwrap(), None);
    }

    #[tokio::test]
    async fn file_store_is_private() {
        let dir = tempfile::tempdir().unwrap();
        let tokens = dir.path().join("mcp-tokens");
        let store = FileTokenStore::new(&tokens);
        assert_eq!(store.load("linear").await.unwrap(), None);
        store.save("linear", "one").await.unwrap();
        store.save("linear", "two").await.unwrap();
        assert_eq!(store.load("linear").await.unwrap().as_deref(), Some("two"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode(&tokens), 0o700);
            assert_eq!(mode(&tokens.join("linear.json")), 0o600);
        }
        // A key cannot escape the directory.
        store.save("../evil", "x").await.unwrap();
        assert!(!dir.path().join("evil.json").exists());
        store.clear("linear").await.unwrap();
        store.clear("linear").await.unwrap();
        assert_eq!(store.load("linear").await.unwrap(), None);
    }

    /// A stand-in `secret-tool` that keeps secrets as files, or fails when told to.
    #[cfg(unix)]
    fn fake_secret_tool(dir: &Path, working: bool) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join("secret-tool");
        let script = if working {
            format!(
                "#!/bin/sh\naction=$1; shift\ncase \"$1\" in --label=*) shift;; esac\ncase \"$1\" in --) shift;; esac\nfile=\"{}/$2-$4\"\ncase $action in\n  store) cat > \"$file\";;\n  lookup) [ -f \"$file\" ] && cat \"$file\" || exit 1;;\n  clear) rm -f \"$file\";;\nesac\n",
                dir.display()
            )
        } else {
            "#!/bin/sh\necho 'Cannot autolaunch D-Bus without X11 $DISPLAY' >&2\nexit 1\n".to_string()
        };
        std::fs::write(&path, script).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn secret_tool_store_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let store = SecretToolStore::with_binary(fake_secret_tool(dir.path(), true));
        assert_eq!(store.load("linear").await.unwrap(), None);
        store.save("linear", "{\"token\":1}").await.unwrap();
        assert_eq!(store.load("linear").await.unwrap().as_deref(), Some("{\"token\":1}"));
        assert!(dir.path().join("omakai-mcp-linear").exists());
        store.clear("linear").await.unwrap();
        assert_eq!(store.load("linear").await.unwrap(), None);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn broken_keyring_falls_back_to_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let keyring = SecretToolStore::with_binary(fake_secret_tool(dir.path(), false));
        assert!(keyring.save("a", "x").await.is_err());
        assert!(keyring.load("a").await.is_err());

        let files = dir.path().join("tokens");
        let store = KeyringOrFile::new(Arc::new(keyring), Arc::new(FileTokenStore::new(&files)));
        store.save("a", "x").await.unwrap();
        assert!(files.join("a.json").exists());
        assert_eq!(store.load("a").await.unwrap().as_deref(), Some("x"));
        store.clear("a").await.unwrap();
        assert_eq!(store.load("a").await.unwrap(), None);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn working_keyring_keeps_nothing_on_disk() {
        let dir = tempfile::tempdir().unwrap();
        let files = dir.path().join("tokens");
        let file_store = Arc::new(FileTokenStore::new(&files));
        file_store.save("a", "old").await.unwrap();
        let keyring = SecretToolStore::with_binary(fake_secret_tool(dir.path(), true));
        let store = KeyringOrFile::new(Arc::new(keyring), file_store);
        assert_eq!(store.load("a").await.unwrap().as_deref(), Some("old"));
        store.save("a", "new").await.unwrap();
        assert!(!files.join("a.json").exists());
        assert_eq!(store.load("a").await.unwrap().as_deref(), Some("new"));
    }

    #[tokio::test]
    async fn server_secrets_store_privately_and_never_collide_with_oauth_tokens() {
        let dir = tempfile::tempdir().unwrap();
        let tokens_dir = dir.path().join("mcp-tokens");
        let store: Arc<dyn TokenStore> = Arc::new(FileTokenStore::new(&tokens_dir));
        let secrets = ServerSecrets::new(store.clone());

        // Store an OAuth token under `docs` alongside named secrets for `docs`.
        store.save("docs", r#"{"url":"https://example.com/mcp"}"#).await.unwrap();
        assert!(secrets.list_keys("docs").await.unwrap().is_empty());

        secrets.set("docs", "api_key", "super-secret-value").await.unwrap();
        secrets.set("docs", "tenant_id", "acme").await.unwrap();
        assert_eq!(secrets.list_keys("docs").await.unwrap(), ["api_key", "tenant_id"]);
        assert_eq!(secrets.get("docs", "api_key").await.unwrap().as_deref(), Some("super-secret-value"));
        // OAuth token is untouched.
        assert!(store.load("docs").await.unwrap().unwrap().contains("https://example.com/mcp"));

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let secret_file = tokens_dir.join("secrets__docs.json");
            assert_eq!(std::fs::metadata(&tokens_dir).unwrap().permissions().mode() & 0o777, 0o700);
            assert_eq!(std::fs::metadata(&secret_file).unwrap().permissions().mode() & 0o777, 0o600);
        }

        // Empty secret value and bad key names are rejected with actionable errors.
        let empty_err = secrets.set("docs", "api_key", "").await.unwrap_err().to_string();
        assert!(empty_err.contains("omakai mcp secret set docs api_key"), "{empty_err}");
        let bad_key_err = secrets.set("docs", "-bad", "x").await.unwrap_err().to_string();
        assert!(bad_key_err.contains("omakai mcp secret set"), "{bad_key_err}");

        assert!(secrets.clear("docs", "tenant_id").await.unwrap());
        assert!(!secrets.clear("docs", "tenant_id").await.unwrap());
        assert_eq!(secrets.list_keys("docs").await.unwrap(), ["api_key"]);

        secrets.clear_all("docs").await.unwrap();
        assert!(secrets.list_keys("docs").await.unwrap().is_empty());
        assert!(!tokens_dir.join("secrets__docs.json").exists());
        // OAuth token is still untouched.
        assert!(store.load("docs").await.unwrap().is_some());
    }

    #[tokio::test]
    async fn resolve_template_leaves_bare_braces_literal_and_never_echoes_values() {
        let store: Arc<dyn TokenStore> = Arc::new(MemoryTokenStore::new());
        let secrets = ServerSecrets::new(store);
        secrets.set("api", "api_key", "tok-999").await.unwrap();

        // Bare `${...}` (including passwords with special chars) passes through untouched!
        assert_eq!(resolve_template("api", "PASSWORD", "p${w0rd!}x", &secrets).await.unwrap(), "p${w0rd!}x");
        assert_eq!(resolve_template("api", "X-Raw", "${BARE_VAR}", &secrets).await.unwrap(), "${BARE_VAR}");
        assert_eq!(resolve_template("api", "X-Raw", "abc${unclosed", &secrets).await.unwrap(), "abc${unclosed");
        assert_eq!(resolve_template("api", "X-Raw", "p$$word", &secrets).await.unwrap(), "p$$word");

        // Escaped `$${secret:...}` and `$${env:...}` unescape to literal text.
        assert_eq!(
            resolve_template("api", "X-Esc", "$${secret:api_key} and $${env:HOME}", &secrets).await.unwrap(),
            "${secret:api_key} and ${env:HOME}"
        );

        // Explicit `${secret:...}` and `${env:...}` expand cleanly.
        // SAFETY: unique test-only env var name.
        unsafe {
            std::env::set_var("OMAKAI_TEST_TEMPLATE_ENV_1", "env-val-42");
        }
        assert_eq!(
            resolve_template("api", "Authorization", "Bearer ${secret:api_key}:${env:OMAKAI_TEST_TEMPLATE_ENV_1}", &secrets)
                .await
                .unwrap(),
            "Bearer tok-999:env-val-42"
        );

        // Missing secret returns actionable error naming key + command, NEVER echoing surrounding value text.
        let err = resolve_template("api", "X-Api-Key", "sensitive-prefix-${secret:missing_key}-suffix", &secrets)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("missing_key"), "{err}");
        assert!(err.contains("X-Api-Key"), "{err}");
        assert!(err.contains("omakai mcp secret set api missing_key"), "{err}");
        assert!(!err.contains("sensitive-prefix"), "error leaked surrounding value: {err}");
        assert!(!err.contains("-suffix"), "error leaked surrounding value: {err}");

        // Missing env var returns actionable error naming var + command, NEVER echoing surrounding value text.
        let err = resolve_template("api", "X-Tenant", "sensitive-prefix-${env:OMAKAI_DEFINITELY_UNSET_VAR_XYZ}", &secrets)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("OMAKAI_DEFINITELY_UNSET_VAR_XYZ"), "{err}");
        assert!(err.contains("X-Tenant"), "{err}");
        assert!(err.contains("omakai daemon restart"), "{err}");
        assert!(!err.contains("sensitive-prefix"), "error leaked surrounding value: {err}");

        // Invalid or unclosed explicit references never echo fragments or surrounding value text.
        let err = resolve_template("api", "X-Api-Key", "secret-prefix-${secret:bad!fragment}", &secrets)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("X-Api-Key") && err.contains("omakai daemon restart"), "{err}");
        assert!(!err.contains("secret-prefix") && !err.contains("bad!fragment"), "{err}");

        let err = resolve_template("api", "X-Api-Key", "secret-prefix-${secret:unclosed", &secrets)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("X-Api-Key") && err.contains("omakai daemon restart"), "{err}");
        assert!(!err.contains("secret-prefix") && !err.contains("unclosed`"), "{err}");

        let err = resolve_template("api", "X-Env", "secret-prefix-${env:123BAD}", &secrets)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("X-Env") && err.contains("omakai daemon restart"), "{err}");
        assert!(!err.contains("secret-prefix") && !err.contains("123BAD"), "{err}");
    }
}
