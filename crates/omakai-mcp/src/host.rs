//! The MCP host: keeps one client per enabled server in `mcp.toml` and offers their tools.

use crate::config::{McpFile, ServerEntry, Target, validate_new_name};
use crate::oauth::{self, LoginRequest, ServerCredentials};
use crate::tool::{McpTool, ToolOverrides};
use crate::tokens::{ServerSecrets, TokenStore, default_token_store, resolve_template};
use anyhow::{Result, anyhow, bail};
use async_trait::async_trait;
use omakai_core::{Config, Tool, ToolProvider};
use omakai_proto::{McpAddParams, McpServerInfo};
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use rmcp::model::{ClientCapabilities, ClientConfig, Implementation};
use rmcp::service::RunningService;
use rmcp::transport::auth::AuthClient;
use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
use rmcp::transport::{StreamableHttpClientTransport, TokioChildProcess};
use rmcp::{RoleClient, ServiceExt};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;
use tokio::io::AsyncReadExt;
use tokio::sync::{Mutex, RwLock};

/// How long a server gets to start and answer the MCP handshake. Generous, because
/// `npx`/`uvx` servers download themselves on first run.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(60);
/// How much of a failing local server's stderr is shown in `detail`.
const STDERR_TAIL: usize = 1500;

type Client = RunningService<RoleClient, ClientConfig>;

/// Where the host keeps its files. `McpHost::start` uses the standard places; tests pass their own.
#[derive(Clone)]
pub struct HostOptions {
    /// The `mcp.toml` to read and write.
    pub config_path: PathBuf,
    /// Where OAuth tokens and server secrets are kept.
    pub tokens: Arc<dyn TokenStore>,
    /// How long `login` waits for the browser to come back.
    pub login_timeout: Duration,
}

impl HostOptions {
    /// `config_dir()/mcp.toml`, and the keyring (Linux) or `state_dir()/mcp-tokens/`.
    pub fn standard() -> Self {
        Self {
            config_path: omakai_proto::paths::config_dir().join("mcp.toml"),
            tokens: default_token_store(omakai_proto::paths::state_dir().join("mcp-tokens")),
            login_timeout: oauth::LOGIN_TIMEOUT,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    Connected,
    Disabled,
    NeedsLogin,
    Error,
}

impl State {
    fn as_str(self) -> &'static str {
        match self {
            State::Connected => "connected",
            State::Disabled => "disabled",
            State::NeedsLogin => "needs_login",
            State::Error => "error",
        }
    }
}

struct Slot {
    entry: ServerEntry,
    state: State,
    detail: Option<String>,
    /// `WWW-Authenticate` from the server's 401, used to seed the login.
    challenge: Option<String>,
    tools: Vec<Arc<McpTool>>,
    client: Option<Client>,
}

impl Slot {
    fn idle(entry: ServerEntry, state: State, detail: Option<String>) -> Self {
        Self { entry, state, detail, challenge: None, tools: vec![], client: None }
    }

    fn alive(&self) -> bool {
        self.state == State::Connected
            && self.client.as_ref().is_some_and(|c| !c.is_closed() && !c.peer().is_transport_closed())
    }

    async fn close(mut self) {
        if let Some(client) = self.client.take() {
            // Closing also ends a local server's process. Do not let a stuck server hold us up.
            let _ = tokio::time::timeout(Duration::from_secs(5), client.cancel()).await;
        }
    }
}

/// Connects to the MCP servers in `mcp.toml` and exposes their tools as deferred tools.
pub struct McpHost {
    options: HostOptions,
    call_timeout: Duration,
    output_bytes: usize,
    bwrap_binary: Option<PathBuf>,
    /// One change (add, remove, enable, reload, the end of a login) at a time.
    changes: Mutex<()>,
    servers: RwLock<BTreeMap<String, Slot>>,
}

impl McpHost {
    /// Read `config_dir()/mcp.toml` and connect every enabled server, all at once. A server
    /// that fails does not fail the host: it is listed with state `error` or `needs_login`.
    /// Only an unreadable `mcp.toml` is an error.
    pub async fn start(config: &Config) -> Result<Arc<Self>> {
        Self::start_with(config, HostOptions::standard()).await
    }

    /// `start` with explicit file locations and token store.
    pub async fn start_with(config: &Config, options: HostOptions) -> Result<Arc<Self>> {
        if config.mcp.dpop {
            tracing::debug!("mcp.dpop is set, but DPoP is not part of MCP yet and is not implemented; ignoring it");
        }
        let host = Arc::new(Self {
            options,
            call_timeout: Duration::from_secs(config.mcp.call_timeout_secs.max(1)),
            output_bytes: config.agent.tool_output_bytes,
            bwrap_binary: config.sandbox.bwrap_binary.clone(),
            changes: Mutex::new(()),
            servers: RwLock::new(BTreeMap::new()),
        });
        host.reload().await?;
        Ok(host)
    }

    /// Every server in `mcp.toml`, by name.
    pub async fn list(&self) -> Vec<McpServerInfo> {
        let servers = self.servers.read().await;
        servers
            .iter()
            .map(|(name, slot)| {
                let stopped = slot.state == State::Connected && !slot.alive();
                let (state, detail, tools) = if stopped {
                    let detail = format!("the server stopped. Restart it with: omakai mcp enable {name}");
                    (State::Error, Some(detail), 0)
                } else {
                    (slot.state, slot.detail.clone(), slot.tools.len() as u32)
                };
                McpServerInfo {
                    name: name.clone(),
                    target: slot.entry.display_target(),
                    transport: slot.entry.transport().to_string(),
                    enabled: slot.entry.enabled,
                    state: state.as_str().to_string(),
                    detail,
                    tools,
                }
            })
            .collect()
    }

    /// Add a server to `mcp.toml` and connect it. `http(s)://...` is a remote server, anything
    /// else is a command line. A server that cannot connect is still added (see `list`).
    pub async fn add(&self, params: McpAddParams) -> Result<()> {
        let name = params.name.trim().to_string();
        validate_new_name(&name)?;
        let mut entry = ServerEntry::from_target_with_headers(&params.target, &params.env, &params.headers)?;
        if params.sandbox || !params.sandbox_rw.is_empty() || !params.sandbox_ro.is_empty() || params.sandbox_no_net {
            if entry.transport() != "stdio" {
                bail!("sandbox options only apply to a local command, and `{}` is a remote URL", params.target);
            }
            for p in &params.sandbox_rw {
                validate_sandbox_path(p, true)?;
            }
            for p in &params.sandbox_ro {
                validate_sandbox_path(p, false)?;
            }
            entry.sandbox = true;
            entry.sandbox_rw = params.sandbox_rw;
            entry.sandbox_ro = params.sandbox_ro;
            entry.sandbox_no_net = params.sandbox_no_net;
        }
        let _changing = self.changes.lock().await;
        let mut file = McpFile::load(&self.options.config_path)?;
        if file.servers.contains_key(&name) {
            bail!(
                "an MCP server named `{name}` already exists. Remove it first with: omakai mcp remove {name}, or add this one under another name (with a preset: --name <other>)"
            );
        }
        file.servers.insert(name.clone(), entry.clone());
        file.save(&self.options.config_path)?;
        // A stale OAuth login under this name must not be reused for a new server.
        // Keep named server secrets (`secrets__<name>`) because users may store them before `mcp add`.
        self.options.tokens.clear(&name).await.ok();
        let slot = self.connect(&name, entry).await;
        self.replace(name, Some(slot)).await;
        Ok(())
    }

    /// Remove a server from `mcp.toml`, stop it and forget its login and stored secrets.
    pub async fn remove(&self, name: &str) -> Result<()> {
        let _changing = self.changes.lock().await;
        let mut file = McpFile::load(&self.options.config_path)?;
        if file.servers.remove(name).is_none() {
            return Err(self.unknown(name, &file));
        }
        file.save(&self.options.config_path)?;
        self.replace(name.to_string(), None).await;
        if let Err(e) = self.options.tokens.clear(name).await {
            tracing::warn!("could not forget the login of `{name}`: {e:#}");
        }
        if let Err(e) = ServerSecrets::new(self.options.tokens.clone()).clear_all(name).await {
            tracing::warn!("could not forget the secrets of `{name}`: {e:#}");
        }
        Ok(())
    }

    /// Store a named secret for `server` and reconnect it if it is configured and enabled.
    pub async fn secret_set(&self, server: &str, key: &str, value: &str) -> Result<()> {
        let _changing = self.changes.lock().await;
        ServerSecrets::new(self.options.tokens.clone()).set(server, key, value).await?;
        self.reconnect_if_enabled(server).await;
        Ok(())
    }

    /// List stored secret key names (never values) for `server`.
    pub async fn secret_list(&self, server: &str) -> Result<Vec<String>> {
        ServerSecrets::new(self.options.tokens.clone()).list_keys(server).await
    }

    /// Remove a stored secret for `server` and reconnect it if it is configured and enabled.
    pub async fn secret_clear(&self, server: &str, key: &str) -> Result<bool> {
        let _changing = self.changes.lock().await;
        let removed = ServerSecrets::new(self.options.tokens.clone()).clear(server, key).await?;
        if removed {
            self.reconnect_if_enabled(server).await;
        }
        Ok(removed)
    }

    /// Reconnect `server` when it is present and enabled in `mcp.toml`. Caller holds `self.changes`.
    async fn reconnect_if_enabled(&self, server: &str) {
        let Ok(file) = McpFile::load(&self.options.config_path) else { return };
        let Some(entry) = file.servers.get(server).cloned() else { return };
        if entry.enabled {
            let slot = self.connect(server, entry).await;
            self.replace(server.to_string(), Some(slot)).await;
        }
    }

    /// Enable (and connect) or disable (and stop) a server, and record it in `mcp.toml`.
    /// Enabling a server that is already running restarts it.
    pub async fn set_enabled(&self, name: &str, enabled: bool) -> Result<()> {
        let _changing = self.changes.lock().await;
        let mut file = McpFile::load(&self.options.config_path)?;
        let Some(entry) = file.servers.get_mut(name) else {
            return Err(self.unknown(name, &file));
        };
        entry.enabled = enabled;
        let entry = entry.clone();
        file.save(&self.options.config_path)?;
        let slot = self.connect(name, entry).await;
        self.replace(name.to_string(), Some(slot)).await;
        Ok(())
    }

    /// Run the OAuth login of a remote server. The address to open in the browser is sent on
    /// `auth_url`; this returns once the browser came back and the server is connected.
    pub async fn login(&self, name: &str, auth_url: tokio::sync::mpsc::Sender<String>) -> Result<()> {
        let (entry, challenge) = {
            let servers = self.servers.read().await;
            let Some(slot) = servers.get(name) else {
                let known: Vec<&str> = servers.keys().map(String::as_str).collect();
                bail!("there is no MCP server named `{name}`. {}", known_servers(&known));
            };
            (slot.entry.clone(), slot.challenge.clone())
        };
        let (url, client_id) = match entry.target() {
            Ok(Target::Http { url, client_id, .. }) => (url, client_id),
            Ok(Target::Stdio { .. }) => {
                bail!("`{name}` is a local command, so there is nothing to log in to. Only remote (https) servers use a login.")
            }
            Err(e) => bail!("`{name}` is not set up correctly: {e}"),
        };
        if !entry.enabled {
            bail!("`{name}` is disabled. Enable it first with: omakai mcp enable {name}");
        }
        let request = LoginRequest {
            server: name,
            url: &url,
            client_id: client_id.as_deref(),
            challenge: challenge.as_deref(),
            timeout: self.options.login_timeout,
        };
        oauth::login(request, self.credentials(name, &url), auth_url).await?;

        let _changing = self.changes.lock().await;
        // The server may have been removed or changed while the browser was open.
        let current = McpFile::load(&self.options.config_path)?.servers.remove(name);
        if current.as_ref() != Some(&entry) {
            let _ = self.options.tokens.clear(name).await;
            bail!("`{name}` changed in mcp.toml during the login. Run `omakai mcp login {name}` again.");
        }
        let slot = self.connect(name, entry).await;
        let outcome = match slot.state {
            State::Connected => Ok(()),
            _ => Err(anyhow!(
                "the login for `{name}` worked, but the server still cannot be used: {}",
                slot.detail.as_deref().unwrap_or("no details")
            )),
        };
        self.replace(name.to_string(), Some(slot)).await;
        outcome
    }

    /// Re-read `mcp.toml`. Servers whose entry did not change and that are still running keep
    /// their connection; the rest are (re)connected, all at once.
    pub async fn reload(&self) -> Result<()> {
        let _changing = self.changes.lock().await;
        let file = McpFile::load(&self.options.config_path)?;

        let mut stale = Vec::new();
        let mut wanted = Vec::new();
        {
            let mut servers = self.servers.write().await;
            let names: Vec<String> = servers.keys().cloned().collect();
            for name in names {
                let keep = match (servers.get(&name), file.servers.get(&name)) {
                    (Some(slot), Some(entry)) => slot.entry == *entry && (slot.alive() || slot.state == State::Disabled),
                    _ => false,
                };
                if !keep && let Some(slot) = servers.remove(&name) {
                    stale.push(slot);
                }
            }
            for (name, entry) in &file.servers {
                if !servers.contains_key(name) {
                    wanted.push((name.clone(), entry.clone()));
                }
            }
        }
        for slot in stale {
            slot.close().await;
        }

        let mut connecting = tokio::task::JoinSet::new();
        for (name, entry) in wanted {
            let connector = self.connector();
            connecting.spawn(async move {
                let slot = connector.connect(&name, entry).await;
                (name, slot)
            });
        }
        let mut connected = Vec::new();
        while let Some(joined) = connecting.join_next().await {
            match joined {
                Ok(pair) => connected.push(pair),
                Err(e) => tracing::error!("connecting an MCP server crashed: {e}"),
            }
        }
        let mut servers = self.servers.write().await;
        for (name, slot) in connected {
            servers.insert(name, slot);
        }
        Ok(())
    }

    /// Stop every server. The host can be started again with `reload`.
    pub async fn shutdown(&self) {
        let _changing = self.changes.lock().await;
        let slots: Vec<(String, Slot)> = std::mem::take(&mut *self.servers.write().await).into_iter().collect();
        let mut closing = tokio::task::JoinSet::new();
        for (_, slot) in slots {
            closing.spawn(slot.close());
        }
        while closing.join_next().await.is_some() {}
    }

    fn unknown(&self, name: &str, file: &McpFile) -> anyhow::Error {
        let known: Vec<&str> = file.servers.keys().map(String::as_str).collect();
        anyhow!("there is no MCP server named `{name}`. {}", known_servers(&known))
    }

    fn credentials(&self, name: &str, url: &str) -> ServerCredentials {
        ServerCredentials { store: self.options.tokens.clone(), key: name.to_string(), url: url.to_string() }
    }

    fn connector(&self) -> Connector {
        Connector {
            tokens: self.options.tokens.clone(),
            call_timeout: self.call_timeout,
            output_bytes: self.output_bytes,
            bwrap_binary: self.bwrap_binary.clone(),
        }
    }

    async fn connect(&self, name: &str, entry: ServerEntry) -> Slot {
        self.connector().connect(name, entry).await
    }

    /// Swap one server's slot and close the old connection.
    async fn replace(&self, name: String, slot: Option<Slot>) {
        let old = {
            let mut servers = self.servers.write().await;
            match slot {
                Some(slot) => servers.insert(name, slot),
                None => servers.remove(&name),
            }
        };
        if let Some(old) = old {
            old.close().await;
        }
    }
}

fn known_servers(known: &[&str]) -> String {
    if known.is_empty() {
        "No servers are set up yet; add one with: omakai mcp add <name> <command-or-url>".to_string()
    } else {
        format!("Known servers: {}.", known.join(", "))
    }
}

#[async_trait]
impl ToolProvider for McpHost {
    /// The tools of every connected server, named `<server>__<tool>` and sorted by name.
    async fn tools(&self) -> Vec<Arc<dyn Tool>> {
        let servers = self.servers.read().await;
        let mut tools: Vec<Arc<McpTool>> =
            servers.values().filter(|slot| slot.alive()).flat_map(|slot| slot.tools.iter().cloned()).collect();
        tools.sort_by(|a, b| a.name().cmp(b.name()));
        tools.into_iter().map(|tool| tool as Arc<dyn Tool>).collect()
    }
}

/// What it takes to connect one server, without borrowing the host (so it can run in a task).
struct Connector {
    tokens: Arc<dyn TokenStore>,
    call_timeout: Duration,
    output_bytes: usize,
    bwrap_binary: Option<PathBuf>,
}

enum ConnectError {
    NeedsLogin { challenge: Option<String> },
    Failed(String),
}

fn client_config() -> ClientConfig {
    ClientConfig::new(ClientCapabilities::default(), Implementation::new("omakai", env!("CARGO_PKG_VERSION")))
}

impl Connector {
    /// Never fails: a server that cannot be used becomes a slot that says why.
    async fn connect(&self, name: &str, entry: ServerEntry) -> Slot {
        if !entry.enabled {
            return Slot::idle(entry, State::Disabled, None);
        }
        let target = match entry.target() {
            Ok(target) => target,
            Err(e) => return Slot::idle(entry, State::Error, Some(format!("{e:#}"))),
        };
        let secrets = ServerSecrets::new(self.tokens.clone());
        let connected = match &target {
            Target::Stdio { command, args, env, sandbox, sandbox_rw, sandbox_ro, sandbox_no_net } => {
                match resolve_map(name, env, &secrets).await {
                    Ok(resolved_env) => {
                        self.connect_stdio(command, args, &resolved_env, *sandbox, sandbox_rw, sandbox_ro, *sandbox_no_net)
                            .await
                    }
                    Err(e) => Err(e),
                }
            }
            Target::Http { url, headers, .. } => match resolve_map(name, headers, &secrets).await {
                Ok(resolved_headers) => self.connect_http(name, url, &resolved_headers).await,
                Err(e) => Err(e),
            },
        };
        let client = match connected {
            Ok(client) => client,
            Err(ConnectError::NeedsLogin { challenge }) => {
                let mut slot = Slot::idle(entry, State::NeedsLogin, Some(format!("log in with: omakai mcp login {name}")));
                slot.challenge = challenge;
                return slot;
            }
            Err(ConnectError::Failed(why)) => {
                tracing::warn!(server = name, "MCP server unavailable: {why}");
                return Slot::idle(entry, State::Error, Some(why));
            }
        };
        let listed = match tokio::time::timeout(CONNECT_TIMEOUT, client.peer().list_all_tools()).await {
            Ok(Ok(listed)) => listed,
            Ok(Err(e)) => {
                let slot = Slot { client: Some(client), ..Slot::idle(entry, State::Error, Some(format!("connected, but listing its tools failed: {e}"))) };
                return detach(slot).await;
            }
            Err(_) => {
                let why = format!("connected, but it did not list its tools within {} s", CONNECT_TIMEOUT.as_secs());
                let slot = Slot { client: Some(client), ..Slot::idle(entry, State::Error, Some(why)) };
                return detach(slot).await;
            }
        };
        let overrides = ToolOverrides { always_ask: entry.always_ask.clone(), deny: entry.deny.clone() };
        let mut tools: Vec<Arc<McpTool>> = Vec::with_capacity(listed.len());
        let mut seen = std::collections::BTreeSet::new();
        for tool in listed {
            if seen.insert(tool.name.to_string()) {
                tools.push(Arc::new(McpTool::new(
                    name,
                    tool,
                    client.peer().clone(),
                    overrides.clone(),
                    self.call_timeout,
                    self.output_bytes,
                )));
            }
        }
        tools.sort_by(|a, b| a.name().cmp(b.name()));
        tracing::info!(server = name, tools = tools.len(), "MCP server connected");
        Slot { entry, state: State::Connected, detail: None, challenge: None, tools, client: Some(client) }
    }

    #[allow(clippy::too_many_arguments)]
    async fn connect_stdio(
        &self,
        command: &str,
        args: &[String],
        env: &BTreeMap<String, String>,
        sandbox: bool,
        sandbox_rw: &[String],
        sandbox_ro: &[String],
        sandbox_no_net: bool,
    ) -> Result<Client, ConnectError> {
        let mut process = if sandbox {
            let bwrap = find_bwrap(self.bwrap_binary.as_deref()).map_err(ConnectError::Failed)?;
            let mut cmd = tokio::process::Command::new(&bwrap);
            cmd.args([
                "--die-with-parent",
                "--unshare-pid",
                "--new-session",
                "--ro-bind",
                "/",
                "/",
                "--dev",
                "/dev",
                "--proc",
                "/proc",
                "--tmpfs",
                "/tmp",
            ]);
            if sandbox_no_net {
                cmd.arg("--unshare-net");
            }
            for path in sandbox_ro {
                let p = validate_sandbox_path(path, false).map_err(|e| ConnectError::Failed(format!("{e:#}")))?;
                cmd.arg("--ro-bind").arg(&p).arg(&p);
            }
            for path in sandbox_rw {
                let p = validate_sandbox_path(path, true).map_err(|e| ConnectError::Failed(format!("{e:#}")))?;
                cmd.arg("--bind").arg(&p).arg(&p);
            }
            // Apply masks AFTER all binds so a parent `--bind` (e.g. `--sandbox-rw ~`) never uncovers them.
            for mask in sensitive_sandbox_masks() {
                cmd.arg("--tmpfs").arg(&mask);
            }
            cmd.arg("--").arg(command).args(args).envs(env);
            cmd
        } else {
            let mut cmd = tokio::process::Command::new(command);
            cmd.args(args).envs(env);
            cmd
        };
        #[cfg(unix)]
        process.process_group(0);
        #[cfg(target_os = "linux")]
        // SAFETY: `prctl(PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0)` is async-signal-safe and takes no pointers.
        unsafe {
            process.pre_exec(|| {
                if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let (transport, stderr) = TokioChildProcess::builder(process).stderr(Stdio::piped()).spawn().map_err(|e| {
            ConnectError::Failed(format!("cannot start `{command}`: {e}. Check that it is installed and on PATH."))
        })?;
        // Keep draining stderr for the life of the process (a full pipe would block the
        // server), remembering the last lines only while the handshake is still running.
        let tail = Arc::new(StdMutex::new(Vec::<u8>::new()));
        let keep_tail = Arc::new(std::sync::atomic::AtomicBool::new(true));
        if let Some(mut stderr) = stderr {
            let tail = tail.clone();
            let keep_tail = keep_tail.clone();
            tokio::spawn(async move {
                let mut chunk = [0u8; 1024];
                while let Ok(n) = stderr.read(&mut chunk).await {
                    if n == 0 {
                        break;
                    }
                    if keep_tail.load(std::sync::atomic::Ordering::Relaxed) {
                        let mut tail = tail.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                        tail.extend_from_slice(&chunk[..n]);
                        if tail.len() > STDERR_TAIL {
                            let cut = tail.len() - STDERR_TAIL;
                            tail.drain(..cut);
                        }
                    }
                }
            });
        }
        let said = |tail: &StdMutex<Vec<u8>>| {
            let bytes = tail.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).clone();
            let text = String::from_utf8_lossy(&bytes).trim().to_string();
            if text.is_empty() { String::new() } else { format!(" It printed: {text}") }
        };
        let outcome = match tokio::time::timeout(CONNECT_TIMEOUT, client_config().serve(transport)).await {
            Ok(Ok(client)) => Ok(client),
            Ok(Err(e)) => {
                // Give the stderr reader a moment to catch the last words.
                tokio::time::sleep(Duration::from_millis(50)).await;
                Err(ConnectError::Failed(format!(
                    "`{command}` started but did not speak MCP on stdin/stdout: {e}.{}",
                    said(&tail)
                )))
            }
            Err(_) => Err(ConnectError::Failed(format!(
                "`{command}` did not finish the MCP handshake within {} s.{}",
                CONNECT_TIMEOUT.as_secs(),
                said(&tail)
            ))),
        };
        keep_tail.store(false, std::sync::atomic::Ordering::Relaxed);
        outcome
    }

    async fn connect_http(
        &self,
        name: &str,
        url: &str,
        headers: &BTreeMap<String, String>,
    ) -> Result<Client, ConnectError> {
        let credentials = ServerCredentials { store: self.tokens.clone(), key: name.to_string(), url: url.to_string() };
        let mut manager = oauth::manager(url, credentials)
            .await
            .map_err(|e| ConnectError::Failed(format!("cannot prepare a connection to {url}: {e}")))?;
        // With a stored login this looks up the authorization server (needed to refresh the
        // token). Without one it does nothing, and the request goes out without a token.
        match tokio::time::timeout(CONNECT_TIMEOUT, manager.initialize_from_store()).await {
            Ok(Ok(_)) => {}
            Ok(Err(e)) => return Err(ConnectError::Failed(format!("cannot use the stored login for {url}: {e}"))),
            Err(_) => return Err(ConnectError::Failed(format!("{url} did not answer within {} s", CONNECT_TIMEOUT.as_secs()))),
        }
        let (reqwest_client, redirect_error) = build_http_client(name, url, headers)?;
        let http = AuthClient::new(reqwest_client, manager);
        let transport = StreamableHttpClientTransport::with_client(http, StreamableHttpClientTransportConfig::with_uri(url));
        match tokio::time::timeout(CONNECT_TIMEOUT, client_config().serve(transport)).await {
            Ok(Ok(client)) => Ok(client),
            Ok(Err(e)) if e.is_authorization_required() => {
                Err(ConnectError::NeedsLogin { challenge: e.auth_challenge().map(str::to_string) })
            }
            Ok(Err(e)) => {
                if let Some(reason) = redirect_error.lock().unwrap_or_else(|p| p.into_inner()).take() {
                    return Err(ConnectError::Failed(format!("cannot connect to {url}: {reason}")));
                }
                Err(ConnectError::Failed(format!("cannot connect to {url}: {}", plain_connect_error(&error_chain(&e)))))
            }
            Err(_) => Err(ConnectError::Failed(format!("{url} did not answer within {} s", CONNECT_TIMEOUT.as_secs()))),
        }
    }
}

async fn resolve_map(
    server: &str,
    map: &BTreeMap<String, String>,
    secrets: &ServerSecrets,
) -> std::result::Result<BTreeMap<String, String>, ConnectError> {
    let mut resolved = BTreeMap::new();
    for (k, v) in map {
        let expanded = resolve_template(server, k, v, secrets)
            .await
            .map_err(|e| ConnectError::Failed(format!("{e:#}")))?;
        resolved.insert(k.clone(), expanded);
    }
    Ok(resolved)
}

/// Why a redirect was refused, kept so the connect error can say it in plain words.
type RedirectRefusal = Arc<StdMutex<Option<String>>>;

/// Only follow redirects within the initial origin (scheme + host + port) so custom headers
/// such as `X-Api-Key` and credentials can never be sent to another host or port.
fn same_origin_redirect_policy(
    server: &str,
    initial_url: &str,
) -> Result<(reqwest::redirect::Policy, RedirectRefusal), ConnectError> {
    let parsed = reqwest::Url::parse(initial_url).map_err(|e| {
        ConnectError::Failed(format!(
            "`{initial_url}` is not a valid URL for MCP server `{server}`: {e}. Fix `url` in mcp.toml and run `omakai daemon restart`."
        ))
    })?;
    let expected_origin = parsed.origin();
    let server = server.to_string();
    let recorded = Arc::new(StdMutex::new(None));
    let recorded_in_policy = recorded.clone();
    let policy = reqwest::redirect::Policy::custom(move |attempt| {
        if attempt.previous().len() >= 10 {
            let msg = format!("too many redirects while connecting to MCP server `{server}`. Check `url` in mcp.toml.");
            *recorded_in_policy.lock().unwrap_or_else(|p| p.into_inner()) = Some(msg.clone());
            attempt.error(msg)
        } else if attempt.url().origin() != expected_origin {
            let target_origin = attempt.url().origin().ascii_serialization();
            let msg = format!(
                "refused cross-origin redirect from `{}` to `{target_origin}` so custom headers and credentials are not leaked. Update `url` for `{server}` in mcp.toml or re-add it with: omakai mcp add {server} <new-url>",
                expected_origin.ascii_serialization(),
            );
            *recorded_in_policy.lock().unwrap_or_else(|p| p.into_inner()) = Some(msg.clone());
            attempt.error(msg)
        } else {
            attempt.follow()
        }
    });
    Ok((policy, recorded))
}

/// Build a `reqwest::Client` that refuses cross-origin redirects and carries custom headers
/// marked sensitive so their values never leak into debug output or logs.
fn build_http_client(
    server: &str,
    url: &str,
    headers: &BTreeMap<String, String>,
) -> Result<(reqwest::Client, RedirectRefusal), ConnectError> {
    let (policy, redirect_error) = same_origin_redirect_policy(server, url)?;
    let mut builder = reqwest::Client::builder().redirect(policy);
    if !headers.is_empty() {
        let mut header_map = HeaderMap::new();
        for (k, v) in headers {
            let name = HeaderName::from_bytes(k.as_bytes()).map_err(|_| {
                ConnectError::Failed(format!(
                    "invalid HTTP header name `{k}` for MCP server `{server}`. Fix it in mcp.toml and run `omakai daemon restart`."
                ))
            })?;
            let mut value = HeaderValue::from_str(v).map_err(|_| {
                ConnectError::Failed(format!(
                    "resolved value for HTTP header `{k}` on MCP server `{server}` is not a valid HTTP header value (contains line breaks or unsupported characters). Update the secret with `omakai mcp secret set {server} <key>` or fix the header in mcp.toml."
                ))
            })?;
            value.set_sensitive(true);
            header_map.insert(name, value);
        }
        builder = builder.default_headers(header_map);
    }
    let client = builder.build().map_err(|e| {
        ConnectError::Failed(format!(
            "cannot build HTTP client for MCP server `{server}`: {e}. Check your server settings in mcp.toml and run `omakai daemon restart`."
        ))
    })?;
    Ok((client, redirect_error))
}

/// Close the connection of a slot that ended up unusable, keeping its explanation.
async fn detach(mut slot: Slot) -> Slot {
    if let Some(client) = slot.client.take() {
        let _ = tokio::time::timeout(Duration::from_secs(5), client.cancel()).await;
    }
    slot
}

/// An error and its causes on one line; transport errors hide the useful part in `source`.
fn error_chain(error: &dyn std::error::Error) -> String {
    let mut text = error.to_string();
    let mut source = error.source();
    while let Some(cause) = source {
        let cause_text = cause.to_string();
        if !text.contains(&cause_text) {
            text.push_str(": ");
            text.push_str(&cause_text);
        }
        source = cause.source();
    }
    text
}

/// A connection error without the transport's own wording: the client library names its
/// Rust types and the step it was in, which says nothing to the person reading the list.
fn plain_connect_error(text: &str) -> String {
    if text.contains("error sending request") {
        return "the server did not answer. Check the address and that the server is running".into();
    }
    let mut out = String::new();
    let mut rest = text;
    // Drop `[some::rust::Type<...>]`.
    while let Some(start) = rest.find('[') {
        let Some(len) = rest[start..].find(']') else { break };
        let inner = &rest[start + 1..start + len];
        out.push_str(&rest[..start]);
        if !inner.contains("::") {
            out.push_str(&rest[start..=start + len]);
        }
        rest = &rest[start + len + 1..];
    }
    out.push_str(rest);
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

impl std::fmt::Debug for McpHost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("McpHost").field("config_path", &self.options.config_path).finish_non_exhaustive()
    }
}

fn is_executable(path: &std::path::Path) -> bool {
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

fn find_bwrap(override_bin: Option<&std::path::Path>) -> std::result::Result<PathBuf, String> {
    if let Some(path) = override_bin {
        if is_executable(path) {
            return Ok(path.to_path_buf());
        }
        return Err(format!(
            "sandbox enabled, but configured bwrap binary `{}` is missing or not executable",
            path.display()
        ));
    }
    if let Some(path_var) = std::env::var_os("PATH")
        && let Some(found) = std::env::split_paths(&path_var).map(|d| d.join("bwrap")).find(|p| is_executable(p))
    {
        return Ok(found);
    }
    Err("sandbox enabled, but `bwrap` (bubblewrap) was not found on PATH. Install bubblewrap (`sudo pacman -S bubblewrap`) or disable `sandbox = true` in mcp.toml.".into())
}

fn validate_sandbox_path(raw: &str, writable: bool) -> Result<PathBuf> {
    let p = PathBuf::from(raw);
    if !p.is_absolute() {
        bail!("sandbox path `{raw}` must be an absolute path");
    }
    if !p.exists() {
        bail!("sandbox path `{raw}` does not exist");
    }
    if writable {
        let canon = std::fs::canonicalize(&p).unwrap_or_else(|_| p.clone());
        if p == std::path::Path::new("/") || canon == std::path::Path::new("/") {
            bail!("sandbox read-write path cannot be `/`");
        }
    }
    Ok(p)
}

fn push_mask_if_dir(masks: &mut Vec<PathBuf>, p: PathBuf) {
    if !p.is_absolute() || !p.is_dir() {
        return;
    }
    if !masks.contains(&p) {
        masks.push(p.clone());
    }
    if let Ok(canon) = std::fs::canonicalize(&p)
        && canon != p
        && canon.is_dir()
        && !masks.contains(&canon)
    {
        masks.push(canon);
    }
}

fn sensitive_sandbox_masks() -> Vec<PathBuf> {
    let mut masks = Vec::new();
    let run_user = PathBuf::from("/run/user");
    push_mask_if_dir(&mut masks, run_user.clone());
    if let Some(xdg_rt) = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from)
        && !xdg_rt.starts_with(&run_user)
    {
        push_mask_if_dir(&mut masks, xdg_rt);
    }
    push_mask_if_dir(&mut masks, omakai_core::paths::config_dir());
    push_mask_if_dir(&mut masks, omakai_core::paths::state_dir());
    if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
        for rel in [".ssh", ".gnupg", ".aws", ".config/omakai", ".local/state/omakai"] {
            push_mask_if_dir(&mut masks, home.join(rel));
        }
    }
    masks
}

#[cfg(test)]
mod tests {
    use super::plain_connect_error;

    #[test]
    fn a_connection_error_names_no_rust_types() {
        let raw = "Send message error Transport [rmcp::transport::worker::WorkerTransport<rmcp::transport::streamable_http_client::StreamableHttpClientWorker<reqwest::Client>>] error: Client error: error sending request for url (http://127.0.0.1:9/mcp), when send initialize request";
        let plain = plain_connect_error(raw);
        assert_eq!(plain, "the server did not answer. Check the address and that the server is running");

        let other = plain_connect_error("Transport [a::b::C<d::E>] error: unexpected status 500 [retry later]");
        assert_eq!(other, "Transport error: unexpected status 500 [retry later]");
        assert_eq!(plain_connect_error("plain words"), "plain words");
        assert_eq!(plain_connect_error("an [unclosed bracket"), "an [unclosed bracket");
    }
}
