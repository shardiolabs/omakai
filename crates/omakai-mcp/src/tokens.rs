//! Where OAuth tokens live. One small trait so the host does not care, and tests use memory.
//!
//! On Linux the Secret Service keyring is used through `secret-tool` (libsecret) when it is
//! installed; anything it cannot store falls back to a `0600` file in `state_dir()/mcp-tokens/`.

use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use std::collections::HashMap;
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
            command.arg(format!("--label=Omakai MCP login: {key}"));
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
}
