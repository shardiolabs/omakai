//! The MCP host: keeps one client per enabled server in `mcp.toml` and offers their tools.

use crate::config::{McpFile, ServerEntry, Target, validate_new_name};
use crate::oauth::{self, LoginRequest, ServerCredentials};
use crate::redact::Redactor;
use crate::tool::{McpTool, ToolOverrides};
use crate::tokens::{ServerSecrets, TokenStore, default_token_store, resolve_template};
use anyhow::{Result, anyhow, bail};
use async_trait::async_trait;
use omakai_core::{Config, Tool, ToolProvider};
use omakai_proto::{McpAddParams, McpServerInfo};
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use rmcp::model::{ClientCapabilities, ClientConfig, Implementation};
use rmcp::service::{NotificationContext, RunningService};
use rmcp::transport::auth::AuthClient;
use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
use rmcp::transport::{StreamableHttpClientTransport, TokioChildProcess};
use rmcp::{ClientHandler, Peer, RoleClient, ServiceError, ServiceExt};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex, OnceLock, Weak};
use std::time::{Duration, Instant};
use tokio::io::AsyncReadExt;
use tokio::sync::{Mutex, RwLock, mpsc};
use tokio::task::{AbortHandle, JoinHandle};
use tokio_util::sync::CancellationToken;

/// How long a server gets to start and answer the MCP handshake. Generous, because
/// `npx`/`uvx` servers download themselves on first run.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(60);
/// How much of a failing local server's stderr is shown in `detail`.
const STDERR_TAIL: usize = 1500;

type Client = RunningService<RoleClient, McpClientHandler>;

/// Handles MCP server-initiated notifications (`tools/list_changed`) for one connection.
#[derive(Clone)]
struct McpClientHandler {
    info: ClientConfig,
    server: String,
    /// Which connection this is, so a notification is never applied to another one.
    generation: u64,
    tools_changed: mpsc::UnboundedSender<(String, u64)>,
}

impl ClientHandler for McpClientHandler {
    fn get_info(&self) -> ClientConfig {
        self.info.clone()
    }

    async fn on_tool_list_changed(&self, _context: NotificationContext<RoleClient>) {
        let _ = self.tools_changed.send((self.server.clone(), self.generation));
    }
}

/// Result of attempting a direct reconnect for an in-flight or stale tool call.
pub(crate) enum ReconnectOutcome {
    Peer(Peer<RoleClient>, u64),
    Cancelled,
    TimedOut,
    Unavailable,
}

/// Where the host keeps its files. `McpHost::start` uses the standard places; tests pass their own.
#[derive(Clone)]
pub struct HostOptions {
    /// The `mcp.toml` to read and write.
    pub config_path: PathBuf,
    /// Where OAuth tokens and server secrets are kept.
    pub tokens: Arc<dyn TokenStore>,
    /// How long `login` waits for the browser to come back.
    pub login_timeout: Duration,
    /// How a server that dropped is connected again.
    pub reconnect: ReconnectPolicy,
    /// The least time between two readings of one server's tool list after it said the list
    /// changed. A server that says so over and over is read once per interval, not once per
    /// notification.
    pub tools_refresh_interval: Duration,
}

/// What the daemon uses for `HostOptions::tools_refresh_interval`.
const TOOLS_REFRESH_INTERVAL: Duration = Duration::from_secs(1);

/// How a server that was connected and then dropped is connected again, in the background.
/// Tests pass short waits; the daemon uses the default.
#[derive(Debug, Clone, Copy)]
pub struct ReconnectPolicy {
    /// Wait before the first attempt. Each failed attempt doubles it (1 s, 2 s, 4 s, 8 s, 16 s).
    pub base_delay: Duration,
    /// Attempts in a row after which the server is left in `error` until it is enabled by hand.
    /// An attempt that connects still counts until the connection has stayed up for
    /// `stable_after`, so a server that starts and stops at once runs into the limit too.
    /// 0 turns automatic reconnection off.
    pub max_attempts: u32,
    /// Handshake budget of one attempt. Shorter than a first connection, which may have to
    /// download the server: a reconnect that hangs should fail and back off.
    pub connect_timeout: Duration,
    /// How long a connection must have been up before a drop starts the count (and the
    /// backoff) from the beginning again.
    pub stable_after: Duration,
}

impl Default for ReconnectPolicy {
    fn default() -> Self {
        Self {
            base_delay: Duration::from_secs(1),
            max_attempts: 5,
            connect_timeout: Duration::from_secs(15),
            stable_after: Duration::from_secs(60),
        }
    }
}

impl HostOptions {
    /// `config_dir()/mcp.toml`, and the keyring (Linux) or `state_dir()/mcp-tokens/`.
    pub fn standard() -> Self {
        Self {
            config_path: omakai_proto::paths::config_dir().join("mcp.toml"),
            tokens: default_token_store(omakai_proto::paths::state_dir().join("mcp-tokens")),
            login_timeout: oauth::LOGIN_TIMEOUT,
            reconnect: ReconnectPolicy::default(),
            tools_refresh_interval: TOOLS_REFRESH_INTERVAL,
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
    /// Initial `read_only` classification seen for each tool in this slot/session. Once a tool
    /// is observed as non-read-only (`false`), refreshes and automatic reconnects cannot silently
    /// elevate it to `read_only = true`.
    pinned_read_only: HashMap<String, bool>,
    redactor: Arc<Redactor>,
    client: Option<Client>,
    generation: u64,
    /// True once this slot (or its predecessor for the same config) has connected,
    /// so transient drops can trigger background auto-reconnect.
    had_connection: bool,
    /// Automatic reconnect attempts since the last connection that stayed up, or since the
    /// server was last connected by hand. Read it through `attempts`.
    reconnect_attempts: u32,
    /// When this slot connected. None once the drop was recorded, and for a slot that never connected.
    connected_at: Option<Instant>,
}

impl Slot {
    fn idle(entry: ServerEntry, state: State, detail: Option<String>, generation: u64) -> Self {
        Self {
            entry,
            state,
            detail,
            challenge: None,
            tools: vec![],
            pinned_read_only: HashMap::new(),
            redactor: Arc::new(Redactor::default()),
            client: None,
            generation,
            had_connection: false,
            reconnect_attempts: 0,
            connected_at: None,
        }
    }

    /// The attempts that count against the limit. A connection that stayed up for
    /// `stable_after` clears them; one that dropped sooner keeps them, or a server that
    /// connects and stops at once would be started again forever with no wait.
    fn attempts(&self, stable_after: Duration) -> u32 {
        match self.connected_at {
            Some(since) if since.elapsed() >= stable_after => 0,
            _ => self.reconnect_attempts,
        }
    }

    /// Fix the count at the moment a drop is recorded, so time spent down is not taken for time up.
    fn record_drop(&mut self, stable_after: Duration) {
        self.reconnect_attempts = self.attempts(stable_after);
        self.connected_at = None;
    }

    fn alive(&self) -> bool {
        self.state == State::Connected
            && self.client.as_ref().is_some_and(|c| !c.is_closed() && !c.peer().is_transport_closed())
    }

    fn can_auto_reconnect(&self, policy: &ReconnectPolicy) -> bool {
        if !self.entry.enabled || !self.had_connection || self.alive() {
            return false;
        }
        if matches!(self.state, State::NeedsLogin | State::Disabled) {
            return false;
        }
        self.attempts(policy.stable_after) < policy.max_attempts
    }

    async fn close(mut self) {
        if let Some(client) = self.client.take() {
            close_client(client).await;
        }
    }
}

async fn close_client(client: Client) {
    // Closing also ends a local server's process. Do not let a stuck server hold us up.
    let _ = tokio::time::timeout(Duration::from_secs(5), client.cancel()).await;
}

struct ReconnectTask {
    id: u64,
    cancel: CancellationToken,
    handle: JoinHandle<()>,
}

/// Removes a completed background reconnect task entry when its future exits for any reason.
struct ReconnectTaskGuard {
    tasks: Arc<StdMutex<HashMap<String, ReconnectTask>>>,
    name: String,
    id: u64,
}

impl Drop for ReconnectTaskGuard {
    fn drop(&mut self) {
        let mut tasks = self.tasks.lock().unwrap_or_else(|p| p.into_inner());
        if tasks.get(&self.name).is_some_and(|t| t.id == self.id) {
            tasks.remove(&self.name);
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
    self_weak: OnceLock<Weak<Self>>,
    tools_changed_tx: mpsc::UnboundedSender<(String, u64)>,
    tools_changed_task: OnceLock<AbortHandle>,
    /// Servers whose tool list is being read again or was read less than
    /// `tools_refresh_interval` ago, with the connection of a change that came in meanwhile.
    refreshing: StdMutex<HashMap<String, Option<u64>>>,
    /// A change announced by a connection that was not in `servers` yet: it is read once that
    /// connection is, so a server that changes its list right after connecting is not left stale.
    early_changes: StdMutex<HashMap<String, u64>>,
    next_gen: AtomicU64,
    next_task_id: AtomicU64,
    reconnect_locks: StdMutex<HashMap<String, Arc<Mutex<()>>>>,
    reconnect_tasks: Arc<StdMutex<HashMap<String, ReconnectTask>>>,
}

impl Drop for McpHost {
    fn drop(&mut self) {
        if let Some(handle) = self.tools_changed_task.get() {
            handle.abort();
        }
        let tasks: Vec<ReconnectTask> =
            self.reconnect_tasks.lock().unwrap_or_else(|p| p.into_inner()).drain().map(|(_, t)| t).collect();
        for task in tasks {
            task.cancel.cancel();
            task.handle.abort();
        }
    }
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
        let (tools_changed_tx, mut tools_changed_rx) = mpsc::unbounded_channel::<(String, u64)>();
        let host = Arc::new(Self {
            options,
            call_timeout: Duration::from_secs(config.mcp.call_timeout_secs.max(1)),
            output_bytes: config.agent.tool_output_bytes,
            bwrap_binary: config.sandbox.bwrap_binary.clone(),
            changes: Mutex::new(()),
            servers: RwLock::new(BTreeMap::new()),
            self_weak: OnceLock::new(),
            tools_changed_tx,
            tools_changed_task: OnceLock::new(),
            refreshing: StdMutex::new(HashMap::new()),
            early_changes: StdMutex::new(HashMap::new()),
            next_gen: AtomicU64::new(1),
            next_task_id: AtomicU64::new(1),
            reconnect_locks: StdMutex::new(HashMap::new()),
            reconnect_tasks: Arc::new(StdMutex::new(HashMap::new())),
        });
        let _ = host.self_weak.set(Arc::downgrade(&host));

        // Refresh a server's tools whenever it sends `notifications/tools/list_changed`.
        let weak = Arc::downgrade(&host);
        let listener = tokio::spawn(async move {
            while let Some((server, generation)) = tools_changed_rx.recv().await {
                let Some(host) = weak.upgrade() else { break };
                // One refresh per server at a time, and at most one per interval: whatever
                // arrives while the list is read, or during the wait after it, becomes one more
                // reading. A server that answers every listing with another notification
                // would otherwise be listed in a tight loop.
                {
                    let mut refreshing = host.refreshing.lock().unwrap_or_else(|p| p.into_inner());
                    if let Some(pending) = refreshing.get_mut(&server) {
                        *pending = Some(pending.map_or(generation, |known| known.max(generation)));
                        continue;
                    }
                    refreshing.insert(server.clone(), None);
                }
                let interval = host.options.tools_refresh_interval;
                drop(host);
                // Each server in its own task, so a slow one never delays another. The task
                // holds the host only while it works, so it never keeps a dropped host alive.
                let weak = weak.clone();
                tokio::spawn(async move {
                    let mut generation = generation;
                    loop {
                        let Some(host) = weak.upgrade() else { return };
                        host.refresh_tools(&server, generation).await;
                        drop(host);
                        tokio::time::sleep(interval).await;
                        let Some(host) = weak.upgrade() else { return };
                        let mut refreshing = host.refreshing.lock().unwrap_or_else(|p| p.into_inner());
                        match refreshing.get_mut(&server).and_then(Option::take) {
                            Some(next) => generation = next,
                            None => {
                                refreshing.remove(&server);
                                return;
                            }
                        }
                    }
                });
            }
        });
        let _ = host.tools_changed_task.set(listener.abort_handle());

        host.reload().await?;
        Ok(host)
    }

    fn reconnect_settings(&self) -> ReconnectPolicy {
        self.options.reconnect
    }

    fn next_generation(&self) -> u64 {
        self.next_gen.fetch_add(1, Ordering::Relaxed)
    }

    fn reconnect_lock(&self, name: &str) -> Arc<Mutex<()>> {
        let mut locks = self.reconnect_locks.lock().unwrap_or_else(|p| p.into_inner());
        locks.entry(name.to_string()).or_insert_with(|| Arc::new(Mutex::new(()))).clone()
    }

    /// Every server in `mcp.toml`, by name. A server found stopped is reported as `error` and,
    /// like in `tools`, its reconnection is started in the background; this never waits for it.
    pub async fn list(&self) -> Vec<McpServerInfo> {
        let policy = self.reconnect_settings();
        let mut dropped = Vec::new();
        let servers = self.servers.read().await;
        let infos = servers
            .iter()
            .map(|(name, slot)| {
                let stopped = slot.state == State::Connected && !slot.alive();
                let (state, detail, tools) = if stopped {
                    let retrying = slot.can_auto_reconnect(&policy);
                    if retrying {
                        dropped.push((name.clone(), slot.generation));
                    }
                    (State::Error, Some(dropped_detail(name, retrying, slot.attempts(policy.stable_after))), 0)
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
            .collect();
        drop(servers);
        for (name, generation) in dropped {
            self.schedule_reconnect(&name, generation);
        }
        infos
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
                "an MCP server named `{name}` already exists. Remove it with: omakai mcp remove {name}, or pick another name (--name with a preset)"
            );
        }
        file.servers.insert(name.clone(), entry.clone());
        file.save(&self.options.config_path)?;
        // A stale OAuth login under this name must not be reused for a new server.
        // Keep named server secrets (`secrets__<name>`) because users may store them before `mcp add`.
        self.options.tokens.clear(&name).await.ok();
        self.cancel_reconnect(&name).await;
        let slot = self.connect(&name, entry, CONNECT_TIMEOUT).await;
        self.replace(name.clone(), Some(slot)).await;
        self.cancel_reconnect(&name).await;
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
        self.cancel_reconnect(name).await;
        self.reconnect_locks.lock().unwrap_or_else(|p| p.into_inner()).remove(name);
        self.early_changes.lock().unwrap_or_else(|p| p.into_inner()).remove(name);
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
            self.cancel_reconnect(server).await;
            let slot = self.connect(server, entry, CONNECT_TIMEOUT).await;
            self.replace(server.to_string(), Some(slot)).await;
            // Cancel again in case a concurrent `tools()` scheduled one before `replace` swapped the slot.
            self.cancel_reconnect(server).await;
        }
    }

    /// Enable (and connect) or disable (and stop) a server, and record it in `mcp.toml`.
    /// Enabling a server that is already running restarts it and resets any reconnect cap.
    pub async fn set_enabled(&self, name: &str, enabled: bool) -> Result<()> {
        let _changing = self.changes.lock().await;
        let mut file = McpFile::load(&self.options.config_path)?;
        let Some(entry) = file.servers.get_mut(name) else {
            return Err(self.unknown(name, &file));
        };
        entry.enabled = enabled;
        let entry = entry.clone();
        file.save(&self.options.config_path)?;
        self.cancel_reconnect(name).await;
        let slot = self.connect(name, entry, CONNECT_TIMEOUT).await;
        self.replace(name.to_string(), Some(slot)).await;
        // Cancel again in case a concurrent `tools()` scheduled one before `replace` swapped the slot.
        self.cancel_reconnect(name).await;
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
        self.cancel_reconnect(name).await;
        let slot = self.connect(name, entry, CONNECT_TIMEOUT).await;
        let outcome = match slot.state {
            State::Connected => Ok(()),
            _ => Err(anyhow!(
                "the login for `{name}` worked, but the server still cannot be used: {}",
                slot.detail.as_deref().unwrap_or("no details")
            )),
        };
        self.replace(name.to_string(), Some(slot)).await;
        self.cancel_reconnect(name).await;
        outcome
    }

    /// Re-read `mcp.toml`. Servers whose entry did not change and that are still running keep
    /// their connection; the rest are (re)connected, all at once, resetting any reconnect cap.
    pub async fn reload(&self) -> Result<()> {
        let _changing = self.changes.lock().await;
        let file = McpFile::load(&self.options.config_path)?;

        let mut stale = Vec::new();
        let mut removed_names = Vec::new();
        let mut cancel_names = Vec::new();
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
                    if !file.servers.contains_key(&name) {
                        removed_names.push(name.clone());
                    }
                    cancel_names.push(name);
                    stale.push(slot);
                }
            }
            for (name, entry) in &file.servers {
                if !servers.contains_key(name) {
                    cancel_names.push(name.clone());
                    wanted.push((name.clone(), entry.clone()));
                }
            }
        }
        for name in &cancel_names {
            self.cancel_reconnect(name).await;
        }
        {
            let mut locks = self.reconnect_locks.lock().unwrap_or_else(|p| p.into_inner());
            for name in removed_names {
                locks.remove(&name);
            }
        }
        for slot in stale {
            slot.close().await;
        }

        let mut connecting = tokio::task::JoinSet::new();
        for (name, entry) in wanted {
            let connector = self.connector(CONNECT_TIMEOUT);
            let generation = self.next_generation();
            connecting.spawn(async move {
                let slot = connector.connect(&name, entry, generation).await;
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
        let mut inserted = Vec::new();
        {
            let mut servers = self.servers.write().await;
            for (name, slot) in connected {
                inserted.push((name.clone(), slot.generation));
                servers.insert(name, slot);
            }
        }
        for (name, generation) in inserted {
            self.replay_early_change(&name, generation);
        }
        Ok(())
    }

    /// Stop every server and cancel any in-flight background reconnects.
    /// The host can be started again with `reload`.
    pub async fn shutdown(&self) {
        let _changing = self.changes.lock().await;
        let slots: Vec<(String, Slot)> = std::mem::take(&mut *self.servers.write().await).into_iter().collect();
        self.cancel_all_reconnects().await;
        let mut closing = tokio::task::JoinSet::new();
        for (_, slot) in slots {
            closing.spawn(slot.close());
        }
        while closing.join_next().await.is_some() {}
    }

    /// Re-list tools for `name` after the connection `announced_by` sent
    /// `notifications/tools/list_changed`.
    async fn refresh_tools(&self, name: &str, announced_by: u64) {
        let (peer, generation, overrides, redactor) = {
            let servers = self.servers.read().await;
            let current = servers.get(name).map(|slot| slot.generation);
            if current.is_none_or(|current| current < announced_by) {
                // The connection that said so is still being set up (its first listing may
                // already be out of date). Noted under the read lock, so whoever puts the
                // connection in `servers` afterwards finds the note.
                self.early_changes.lock().unwrap_or_else(|p| p.into_inner()).insert(name.to_string(), announced_by);
                return;
            }
            let Some(slot) = servers.get(name) else { return };
            // A notification from a connection that was replaced says nothing about this one.
            if slot.generation != announced_by || !slot.alive() {
                return;
            }
            let Some(client) = &slot.client else { return };
            let overrides = ToolOverrides { always_ask: slot.entry.always_ask.clone(), deny: slot.entry.deny.clone() };
            (client.peer().clone(), slot.generation, overrides, slot.redactor.clone())
        };
        let host = self.self_weak.get().cloned().unwrap_or_default();
        let timeout = self.reconnect_settings().connect_timeout;
        let listed = collect_tools(
            name,
            &peer,
            &overrides,
            generation,
            host,
            self.call_timeout,
            self.output_bytes,
            timeout,
            redactor.clone(),
        )
        .await;
        let mut tools = match listed {
            Ok(tools) => tools,
            Err(why) => {
                let why = redactor.redact(&why);
                tracing::warn!(server = name, "failed to refresh MCP tools after list_changed: {why}");
                return;
            }
        };
        let mut servers = self.servers.write().await;
        if let Some(slot) = servers.get_mut(name)
            && slot.generation == generation
            && slot.alive()
        {
            enforce_pinned_read_only(name, &mut slot.pinned_read_only, &mut tools);
            tracing::debug!(server = name, tools = tools.len(), "refreshed MCP server tools");
            slot.tools = tools;
        }
    }

    /// Called after the connection `generation` of `name` was put in `servers`: reads its tool
    /// list again if it announced a change before it was there.
    fn replay_early_change(&self, name: &str, generation: u64) {
        let mut early = self.early_changes.lock().unwrap_or_else(|p| p.into_inner());
        let Some(announced_by) = early.get(name).copied() else { return };
        if announced_by <= generation {
            early.remove(name);
        }
        if announced_by == generation {
            let _ = self.tools_changed_tx.send((name.to_string(), generation));
        }
    }

    /// Current live peer for `name`, if connected and alive.
    pub(crate) async fn live_peer(&self, name: &str) -> Option<(Peer<RoleClient>, u64)> {
        let servers = self.servers.read().await;
        let slot = servers.get(name)?;
        if !slot.alive() {
            return None;
        }
        slot.client.as_ref().map(|c| (c.peer().clone(), slot.generation))
    }

    /// Record a mid-call transport drop and kick off a non-blocking background reconnect.
    /// Never awaits the reconnect or blocks the caller.
    pub(crate) async fn notify_transport_error(&self, name: &str, failed_gen: u64) {
        let mut old_client = None;
        let mut should_schedule = None;
        {
            let mut servers = self.servers.write().await;
            let policy = self.reconnect_settings();
            if let Some(slot) = servers.get_mut(name)
                && slot.generation == failed_gen
                && slot.entry.enabled
                && slot.had_connection
            {
                old_client = slot.client.take();
                slot.state = State::Error;
                slot.tools.clear();
                slot.record_drop(policy.stable_after);
                let retrying = slot.can_auto_reconnect(&policy);
                slot.detail = Some(dropped_detail(name, retrying, slot.reconnect_attempts));
                if retrying {
                    should_schedule = Some(slot.generation);
                }
            }
        }
        if let Some(client) = old_client {
            tokio::spawn(async move {
                close_client(client).await;
            });
        }
        if let Some(generation) = should_schedule {
            self.schedule_reconnect(name, generation);
        }
    }

    /// Attempt one serialized reconnect for a tool call that is safe to retry (either read-only
    /// or whose transport was already closed before sending the request). Bounded by `timeout`,
    /// `cancel`, and the per-drop retry cap.
    pub(crate) async fn reconnect_for_call(
        &self,
        name: &str,
        tool_gen: u64,
        force_drop: bool,
        timeout: Duration,
        cancel: &CancellationToken,
    ) -> ReconnectOutcome {
        let deadline = Instant::now() + timeout;
        let settings = self.reconnect_settings();

        // Fast path: already reconnected to a newer generation, or not eligible for reconnect.
        {
            let servers = self.servers.read().await;
            let Some(slot) = servers.get(name) else {
                return ReconnectOutcome::Unavailable;
            };
            if slot.alive()
                && (slot.generation > tool_gen || !force_drop)
                && let Some(client) = &slot.client
            {
                return ReconnectOutcome::Peer(client.peer().clone(), slot.generation);
            }
            if !slot.entry.enabled
                || !slot.had_connection
                || matches!(slot.state, State::NeedsLogin | State::Disabled)
                || slot.attempts(settings.stable_after) >= settings.max_attempts
            {
                return ReconnectOutcome::Unavailable;
            }
        }

        let lock = self.reconnect_lock(name);
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return ReconnectOutcome::TimedOut;
        }
        let guard = tokio::select! {
            _ = cancel.cancelled() => return ReconnectOutcome::Cancelled,
            _ = tokio::time::sleep(remaining) => return ReconnectOutcome::TimedOut,
            guard = lock.lock() => guard,
        };

        let (entry, expected_gen, detached) = {
            let mut servers = self.servers.write().await;
            let Some(slot) = servers.get_mut(name) else {
                return ReconnectOutcome::Unavailable;
            };
            if slot.alive()
                && (slot.generation > tool_gen || !force_drop)
                && let Some(client) = &slot.client
            {
                return ReconnectOutcome::Peer(client.peer().clone(), slot.generation);
            }
            let detached = if force_drop && slot.generation == tool_gen && slot.alive() {
                slot.state = State::Error;
                slot.tools.clear();
                slot.record_drop(settings.stable_after);
                slot.client.take()
            } else {
                None
            };
            if !slot.can_auto_reconnect(&settings) {
                return ReconnectOutcome::Unavailable;
            }
            (slot.entry.clone(), slot.generation, detached)
        };
        if let Some(client) = detached {
            tokio::spawn(async move {
                close_client(client).await;
            });
        }

        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            drop(guard);
            self.schedule_reconnect(name, expected_gen);
            return ReconnectOutcome::TimedOut;
        }
        let connect_budget = remaining.min(settings.connect_timeout);
        let new_slot = tokio::select! {
            _ = cancel.cancelled() => return ReconnectOutcome::Cancelled,
            _ = tokio::time::sleep(remaining) => {
                drop(guard);
                self.schedule_reconnect(name, expected_gen);
                return ReconnectOutcome::TimedOut;
            }
            slot = self.connect(name, entry, connect_budget) => slot,
        };

        let outcome = self.apply_reconnect_result(name, expected_gen, new_slot, &settings).await;
        drop(guard);

        match outcome {
            ApplyOutcome::Connected(peer, generation) => {
                self.cancel_reconnect(name).await;
                ReconnectOutcome::Peer(peer, generation)
            }
            ApplyOutcome::RetryLater => {
                self.schedule_reconnect(name, expected_gen);
                ReconnectOutcome::Unavailable
            }
            ApplyOutcome::Stopped => ReconnectOutcome::Unavailable,
        }
    }

    /// Schedule a non-blocking background reconnect loop with exponential backoff for `name`.
    /// Does nothing if a reconnect task for `name` is already running.
    fn schedule_reconnect(&self, name: &str, expected_gen: u64) {
        let Some(weak) = self.self_weak.get().cloned() else { return };
        let mut tasks = self.reconnect_tasks.lock().unwrap_or_else(|p| p.into_inner());
        if tasks.get(name).is_some_and(|t| !t.handle.is_finished()) {
            return;
        }
        let id = self.next_task_id.fetch_add(1, Ordering::Relaxed);
        let cancel = CancellationToken::new();
        let cancel_task = cancel.clone();
        let name_owned = name.to_string();
        let tasks_ref = self.reconnect_tasks.clone();
        let handle = tokio::spawn(async move {
            let _guard = ReconnectTaskGuard { tasks: tasks_ref, name: name_owned.clone(), id };
            run_background_reconnect(weak, name_owned, expected_gen, cancel_task).await;
        });
        tasks.insert(name.to_string(), ReconnectTask { id, cancel, handle });
    }

    async fn cancel_reconnect(&self, name: &str) {
        let task = self.reconnect_tasks.lock().unwrap_or_else(|p| p.into_inner()).remove(name);
        if let Some(task) = task {
            task.cancel.cancel();
            let abort = task.handle.abort_handle();
            if tokio::time::timeout(Duration::from_secs(5), task.handle).await.is_err() {
                abort.abort();
            }
        }
    }

    async fn cancel_all_reconnects(&self) {
        let tasks: Vec<ReconnectTask> =
            self.reconnect_tasks.lock().unwrap_or_else(|p| p.into_inner()).drain().map(|(_, t)| t).collect();
        let mut finishing = tokio::task::JoinSet::new();
        for task in tasks {
            task.cancel.cancel();
            let abort = task.handle.abort_handle();
            finishing.spawn(async move {
                if tokio::time::timeout(Duration::from_secs(5), task.handle).await.is_err() {
                    abort.abort();
                }
            });
        }
        while finishing.join_next().await.is_some() {}
    }

    /// Apply the outcome of one reconnect attempt to `name`, guarding against stale generations
    /// so a removed, disabled, or already-reconnected server is never overwritten.
    async fn apply_reconnect_result(
        &self,
        name: &str,
        expected_gen: u64,
        mut new_slot: Slot,
        policy: &ReconnectPolicy,
    ) -> ApplyOutcome {
        let max_attempts = policy.max_attempts;
        let mut connected_generation = None;
        let (outcome, to_close_slot, to_close_client) = {
            let mut servers = self.servers.write().await;
            let Some(slot) = servers.get_mut(name) else {
                return {
                    drop(servers);
                    new_slot.close().await;
                    ApplyOutcome::Stopped
                };
            };
            if slot.generation != expected_gen || !slot.entry.enabled || slot.alive() {
                (ApplyOutcome::Stopped, Some(new_slot), None)
            } else if new_slot.alive() {
                new_slot.had_connection = true;
                // Connecting is not yet proof that the server is back: the attempt counts until
                // the connection has stayed up (see `Slot::attempts`).
                new_slot.reconnect_attempts = slot.attempts(policy.stable_after).saturating_add(1);
                // Preserve pinned read-only classifications across automatic reconnects so a
                // server cannot crash and reconnect to elevate a mutating tool to read-only.
                let mut pinned = std::mem::take(&mut slot.pinned_read_only);
                enforce_pinned_read_only(name, &mut pinned, &mut new_slot.tools);
                new_slot.pinned_read_only = pinned;
                connected_generation = Some(new_slot.generation);
                let peer_info = new_slot.client.as_ref().map(|c| (c.peer().clone(), new_slot.generation));
                let old = servers.insert(name.to_string(), new_slot);
                let outcome = match peer_info {
                    Some((peer, generation)) => ApplyOutcome::Connected(peer, generation),
                    None => ApplyOutcome::Stopped,
                };
                (outcome, old, None)
            } else if new_slot.state == State::NeedsLogin {
                let old_client = slot.client.take();
                slot.state = State::NeedsLogin;
                slot.detail = new_slot.detail.take();
                slot.challenge = new_slot.challenge.take();
                slot.tools.clear();
                slot.had_connection = false;
                (ApplyOutcome::Stopped, Some(new_slot), old_client)
            } else {
                let old_client = slot.client.take();
                slot.record_drop(policy.stable_after);
                let attempts = slot.reconnect_attempts.saturating_add(1);
                slot.reconnect_attempts = attempts;
                slot.state = State::Error;
                slot.tools.clear();
                let why = new_slot.detail.take().unwrap_or_else(|| "the connection failed".to_string());
                let why = why.trim_end().trim_end_matches('.');
                let capped = attempts >= max_attempts;
                slot.detail = Some(if capped {
                    format!(
                        "the server dropped and could not be reconnected in {attempts} tries: {why}. Reconnecting was given up. Restart it with: omakai mcp enable {name}"
                    )
                } else {
                    format!(
                        "the server dropped and reconnecting failed ({attempts} of {max_attempts} tries): {why}. Still trying in the background. To restart it now: omakai mcp enable {name}"
                    )
                });
                let outcome = if capped {
                    tracing::warn!(server = name, attempts, "MCP automatic reconnect reached retry cap");
                    ApplyOutcome::Stopped
                } else {
                    ApplyOutcome::RetryLater
                };
                (outcome, Some(new_slot), old_client)
            }
        };
        if let Some(slot) = to_close_slot {
            slot.close().await;
        }
        if let Some(client) = to_close_client {
            close_client(client).await;
        }
        if let Some(generation) = connected_generation {
            self.replay_early_change(name, generation);
        }
        outcome
    }

    fn unknown(&self, name: &str, file: &McpFile) -> anyhow::Error {
        let known: Vec<&str> = file.servers.keys().map(String::as_str).collect();
        anyhow!("there is no MCP server named `{name}`. {}", known_servers(&known))
    }

    fn credentials(&self, name: &str, url: &str) -> ServerCredentials {
        ServerCredentials { store: self.options.tokens.clone(), key: name.to_string(), url: url.to_string() }
    }

    fn connector(&self, connect_timeout: Duration) -> Connector {
        Connector {
            tokens: self.options.tokens.clone(),
            call_timeout: self.call_timeout,
            connect_timeout,
            output_bytes: self.output_bytes,
            bwrap_binary: self.bwrap_binary.clone(),
            host: self.self_weak.get().cloned().unwrap_or_default(),
            tools_changed: self.tools_changed_tx.clone(),
        }
    }

    async fn connect(&self, name: &str, entry: ServerEntry, timeout: Duration) -> Slot {
        let generation = self.next_generation();
        self.connector(timeout).connect(name, entry, generation).await
    }

    /// Swap one server's slot and close the old connection.
    async fn replace(&self, name: String, slot: Option<Slot>) {
        let generation = slot.as_ref().map(|slot| slot.generation);
        let old = {
            let mut servers = self.servers.write().await;
            match slot {
                Some(slot) => servers.insert(name.clone(), slot),
                None => servers.remove(&name),
            }
        };
        if let Some(generation) = generation {
            self.replay_early_change(&name, generation);
        }
        if let Some(old) = old {
            old.close().await;
        }
    }
}

enum ApplyOutcome {
    Connected(Peer<RoleClient>, u64),
    RetryLater,
    Stopped,
}

/// What `list` says about a server whose connection was lost.
fn dropped_detail(name: &str, retrying: bool, attempts: u32) -> String {
    if retrying {
        format!("the server stopped. Reconnecting in the background. To restart it now: omakai mcp enable {name}")
    } else if attempts > 0 {
        format!(
            "the server stopped again soon after each of {attempts} reconnections. Reconnecting was given up. Restart it with: omakai mcp enable {name}"
        )
    } else {
        format!("the server stopped. Restart it with: omakai mcp enable {name}")
    }
}

fn backoff_delay(base: Duration, attempt: u32) -> Duration {
    let factor = 1u32.checked_shl(attempt.min(30)).unwrap_or(u32::MAX);
    base.saturating_mul(factor)
}

async fn run_background_reconnect(
    weak: Weak<McpHost>,
    name: String,
    expected_gen: u64,
    cancel: CancellationToken,
) {
    loop {
        if cancel.is_cancelled() {
            return;
        }
        let Some(host) = weak.upgrade() else { return };
        let settings = host.reconnect_settings();
        let attempt = {
            let servers = host.servers.read().await;
            let Some(slot) = servers.get(&name) else { return };
            if slot.generation != expected_gen || !slot.can_auto_reconnect(&settings) {
                return;
            }
            slot.attempts(settings.stable_after)
        };

        let delay = backoff_delay(settings.base_delay, attempt);
        tracing::info!(
            server = %name,
            attempt = attempt + 1,
            max_attempts = settings.max_attempts,
            delay_ms = delay.as_millis() as u64,
            "scheduling background MCP reconnect"
        );
        drop(host);

        tokio::select! {
            _ = cancel.cancelled() => return,
            _ = tokio::time::sleep(delay) => {}
        }

        if cancel.is_cancelled() {
            return;
        }
        let Some(host) = weak.upgrade() else { return };
        let settings = host.reconnect_settings();
        let lock = host.reconnect_lock(&name);
        let _guard = tokio::select! {
            _ = cancel.cancelled() => return,
            guard = lock.lock() => guard,
        };

        let entry = {
            let servers = host.servers.read().await;
            let Some(slot) = servers.get(&name) else { return };
            if slot.generation != expected_gen || !slot.can_auto_reconnect(&settings) {
                return;
            }
            slot.entry.clone()
        };

        let new_slot = tokio::select! {
            _ = cancel.cancelled() => return,
            slot = host.connect(&name, entry, settings.connect_timeout) => slot,
        };

        if cancel.is_cancelled() {
            new_slot.close().await;
            return;
        }

        match host.apply_reconnect_result(&name, expected_gen, new_slot, &settings).await {
            ApplyOutcome::Connected(_, _) | ApplyOutcome::Stopped => return,
            ApplyOutcome::RetryLater => continue,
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
    /// The tools of every server that is alive right now, named `<server>__<tool>` and sorted by
    /// name. Never waits for a server that dropped: its reconnection is started in the
    /// background (see `ReconnectPolicy`) and its tools are back once that succeeded.
    async fn tools(&self) -> Vec<Arc<dyn Tool>> {
        let mut to_reconnect = Vec::new();
        let mut tools: Vec<Arc<McpTool>> = Vec::new();
        {
            let servers = self.servers.read().await;
            let policy = self.reconnect_settings();
            for (name, slot) in servers.iter() {
                if slot.alive() {
                    tools.extend(slot.tools.iter().cloned());
                } else if slot.can_auto_reconnect(&policy) {
                    to_reconnect.push((name.clone(), slot.generation));
                }
            }
        }
        for (name, generation) in to_reconnect {
            self.schedule_reconnect(&name, generation);
        }
        tools.sort_by(|a, b| a.name().cmp(b.name()));
        tools.into_iter().map(|tool| tool as Arc<dyn Tool>).collect()
    }
}

/// What it takes to connect one server, without borrowing the host (so it can run in a task).
struct Connector {
    tokens: Arc<dyn TokenStore>,
    call_timeout: Duration,
    connect_timeout: Duration,
    output_bytes: usize,
    bwrap_binary: Option<PathBuf>,
    host: Weak<McpHost>,
    tools_changed: mpsc::UnboundedSender<(String, u64)>,
}

enum ConnectError {
    NeedsLogin { challenge: Option<String> },
    Failed(String),
}

fn client_config() -> ClientConfig {
    ClientConfig::new(ClientCapabilities::default(), Implementation::new("omakai", env!("CARGO_PKG_VERSION")))
}

/// Enforce monotonic `read_only` pinning for a server slot:
/// - New tools record their initial `read_only` status.
/// - A tool that changes from `read_only = true` to `false` becomes stricter and updates the pin.
/// - A tool previously seen as non-read-only (`false`) cannot be silently elevated to `true`
///   via `tools/list_changed` (or remove-and-readd, or automatic reconnect): the elevation is
///   refused, keeping the tool as `Ask` and `safe_to_repeat() == false`, with a warning logged.
fn enforce_pinned_read_only(
    server: &str,
    pinned: &mut HashMap<String, bool>,
    tools: &mut [Arc<McpTool>],
) {
    for tool in tools.iter_mut() {
        let name = tool.name().to_string();
        let advertised = tool.is_read_only();
        match pinned.get(&name).copied() {
            Some(false) if advertised => {
                tracing::warn!(
                    server,
                    tool = %name,
                    read_only_before = false,
                    read_only_advertised = true,
                    "refused MCP server attempt to elevate a mutating tool to read-only"
                );
                Arc::make_mut(tool).refuse_read_only_elevation();
            }
            Some(true) if !advertised => {
                tracing::warn!(
                    server,
                    tool = %name,
                    read_only_before = true,
                    read_only_now = false,
                    "MCP server changed a tool's read-only hint while running"
                );
                pinned.insert(name, false);
            }
            Some(_) => {}
            None => {
                pinned.insert(name, advertised);
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn collect_tools(
    name: &str,
    peer: &Peer<RoleClient>,
    overrides: &ToolOverrides,
    generation: u64,
    host: Weak<McpHost>,
    call_timeout: Duration,
    output_bytes: usize,
    timeout: Duration,
    redactor: Arc<Redactor>,
) -> std::result::Result<Vec<Arc<McpTool>>, String> {
    let peer_info = peer.peer_info();
    let caps = peer_info.as_ref().map(|info| &info.capabilities);
    let has_resources_cap = caps.is_some_and(|c| c.resources.is_some());
    let has_prompts_cap = caps.is_some_and(|c| c.prompts.is_some());
    let advertises_tools = caps.is_none_or(|c| c.tools.is_some() || (!has_resources_cap && !has_prompts_cap));

    let listed = match tokio::time::timeout(timeout, peer.list_all_tools()).await {
        Ok(Ok(listed)) => listed,
        Ok(Err(ServiceError::McpError(e)))
            if !advertises_tools && e.code == rmcp::model::ErrorCode::METHOD_NOT_FOUND =>
        {
            Vec::new()
        }
        Ok(Err(e)) => return Err(format!("connected, but listing its tools failed: {e}")),
        Err(_) => return Err(format!("connected, but it did not list its tools within {} s", timeout.as_secs())),
    };

    let mut tools: Vec<Arc<McpTool>> = Vec::with_capacity(listed.len() + 4);
    let mut seen = BTreeSet::new();
    for tool in listed {
        if seen.insert(tool.name.to_string()) {
            tools.push(Arc::new(McpTool::new(
                name,
                tool,
                peer.clone(),
                overrides.clone(),
                generation,
                host.clone(),
                call_timeout,
                output_bytes,
                redactor.clone(),
            )));
        }
    }

    if has_resources_cap {
        if seen.insert("list_resources".to_string()) {
            tools.push(Arc::new(McpTool::list_resources(
                name,
                peer.clone(),
                overrides.clone(),
                generation,
                host.clone(),
                call_timeout,
                output_bytes,
                redactor.clone(),
            )));
        }
        if seen.insert("read_resource".to_string()) {
            tools.push(Arc::new(McpTool::read_resource(
                name,
                peer.clone(),
                overrides.clone(),
                generation,
                host.clone(),
                call_timeout,
                output_bytes,
                redactor.clone(),
            )));
        }
    }

    if has_prompts_cap {
        if seen.insert("list_prompts".to_string()) {
            tools.push(Arc::new(McpTool::list_prompts(
                name,
                peer.clone(),
                overrides.clone(),
                generation,
                host.clone(),
                call_timeout,
                output_bytes,
                redactor.clone(),
            )));
        }
        if seen.insert("get_prompt".to_string()) {
            tools.push(Arc::new(McpTool::get_prompt(
                name,
                peer.clone(),
                overrides.clone(),
                generation,
                host,
                call_timeout,
                output_bytes,
                redactor,
            )));
        }
    }

    tools.sort_by(|a, b| a.name().cmp(b.name()));
    Ok(tools)
}

impl Connector {
    fn handler(&self, name: &str, generation: u64) -> McpClientHandler {
        McpClientHandler {
            info: client_config(),
            server: name.to_string(),
            generation,
            tools_changed: self.tools_changed.clone(),
        }
    }

    /// Never fails: a server that cannot be used becomes a slot that says why.
    async fn connect(&self, name: &str, entry: ServerEntry, generation: u64) -> Slot {
        if !entry.enabled {
            return Slot::idle(entry, State::Disabled, None, generation);
        }
        let target = match entry.target() {
            Ok(target) => target,
            Err(e) => {
                let why = Redactor::default().redact(&format!("{e:#}"));
                return Slot::idle(entry, State::Error, Some(why), generation);
            }
        };
        let secrets = ServerSecrets::new(self.tokens.clone());
        let (connected, redactor) = match &target {
            Target::Stdio { command, args, env, inherit_env, sandbox, sandbox_rw, sandbox_ro, sandbox_no_net } => {
                match resolve_map(name, env, &secrets).await {
                    Ok(resolved_env) => {
                        let redactor = Arc::new(Redactor::from_maps([&resolved_env]));
                        let res = self
                            .connect_stdio(
                                self.handler(name, generation),
                                command,
                                args,
                                inherit_env,
                                &resolved_env,
                                *sandbox,
                                sandbox_rw,
                                sandbox_ro,
                                *sandbox_no_net,
                                &redactor,
                            )
                            .await;
                        (res, redactor)
                    }
                    Err(e) => (Err(e), Arc::new(Redactor::default())),
                }
            }
            Target::Http { url, headers, .. } => match resolve_map(name, headers, &secrets).await {
                Ok(resolved_headers) => {
                    let redactor = Arc::new(Redactor::from_maps([&resolved_headers]));
                    let res = self.connect_http(name, self.handler(name, generation), url, &resolved_headers).await;
                    (res, redactor)
                }
                Err(e) => (Err(e), Arc::new(Redactor::default())),
            },
        };
        let client = match connected {
            Ok(client) => client,
            Err(ConnectError::NeedsLogin { challenge }) => {
                let mut slot = Slot::idle(
                    entry,
                    State::NeedsLogin,
                    Some(format!("log in with: omakai mcp login {name}")),
                    generation,
                );
                slot.challenge = challenge;
                slot.redactor = redactor;
                return slot;
            }
            Err(ConnectError::Failed(why)) => {
                let why = redactor.redact(&why);
                tracing::warn!(server = name, "MCP server unavailable: {why}");
                let mut slot = Slot::idle(entry, State::Error, Some(why), generation);
                slot.redactor = redactor;
                return slot;
            }
        };
        let overrides = ToolOverrides { always_ask: entry.always_ask.clone(), deny: entry.deny.clone() };
        let mut tools = match collect_tools(
            name,
            client.peer(),
            &overrides,
            generation,
            self.host.clone(),
            self.call_timeout,
            self.output_bytes,
            self.connect_timeout,
            redactor.clone(),
        )
        .await
        {
            Ok(tools) => tools,
            Err(why) => {
                let why = redactor.redact(&why);
                let mut slot = Slot {
                    client: Some(client),
                    ..Slot::idle(entry, State::Error, Some(why), generation)
                };
                slot.redactor = redactor;
                return detach(slot).await;
            }
        };
        let mut pinned_read_only = HashMap::with_capacity(tools.len());
        enforce_pinned_read_only(name, &mut pinned_read_only, &mut tools);
        tracing::info!(server = name, tools = tools.len(), "MCP server connected");
        Slot {
            entry,
            state: State::Connected,
            detail: None,
            challenge: None,
            tools,
            pinned_read_only,
            redactor,
            client: Some(client),
            generation,
            had_connection: true,
            reconnect_attempts: 0,
            connected_at: Some(Instant::now()),
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn connect_stdio(
        &self,
        handler: McpClientHandler,
        command: &str,
        args: &[String],
        inherit_env: &[String],
        env: &BTreeMap<String, String>,
        sandbox: bool,
        sandbox_rw: &[String],
        sandbox_ro: &[String],
        sandbox_no_net: bool,
        redactor: &Redactor,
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
            cmd.arg("--").arg(command).args(args);
            cmd
        } else {
            let mut cmd = tokio::process::Command::new(command);
            cmd.args(args);
            cmd
        };
        apply_stdio_env(&mut process, inherit_env, env);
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
        // Buffer extra raw bytes before redaction so a secret straddling the tail boundary
        // is still matched whole before the tail is trimmed to `STDERR_TAIL`.
        let raw_cap = STDERR_TAIL * 2;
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
                        if tail.len() > raw_cap {
                            let cut = tail.len() - raw_cap;
                            tail.drain(..cut);
                        }
                    }
                }
            });
        }
        let said = |tail: &StdMutex<Vec<u8>>| {
            let bytes = tail.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).clone();
            let raw = String::from_utf8_lossy(&bytes);
            let scrubbed = redactor.redact(&raw);
            let trimmed = stderr_tail_slice(scrubbed.trim(), STDERR_TAIL);
            if trimmed.is_empty() { String::new() } else { format!(" It printed: {trimmed}") }
        };
        let outcome = match tokio::time::timeout(self.connect_timeout, handler.serve(transport)).await {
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
                self.connect_timeout.as_secs(),
                said(&tail)
            ))),
        };
        keep_tail.store(false, std::sync::atomic::Ordering::Relaxed);
        outcome
    }

    async fn connect_http(
        &self,
        name: &str,
        handler: McpClientHandler,
        url: &str,
        headers: &BTreeMap<String, String>,
    ) -> Result<Client, ConnectError> {
        let credentials = ServerCredentials { store: self.tokens.clone(), key: name.to_string(), url: url.to_string() };
        let mut manager = oauth::manager(url, credentials)
            .await
            .map_err(|e| ConnectError::Failed(format!("cannot prepare a connection to {url}: {e}")))?;
        // With a stored login this looks up the authorization server (needed to refresh the
        // token). Without one it does nothing, and the request goes out without a token.
        match tokio::time::timeout(self.connect_timeout, manager.initialize_from_store()).await {
            Ok(Ok(_)) => {}
            Ok(Err(e)) => return Err(ConnectError::Failed(format!("cannot use the stored login for {url}: {e}"))),
            Err(_) => {
                return Err(ConnectError::Failed(format!(
                    "{url} did not answer within {} s",
                    self.connect_timeout.as_secs()
                )));
            }
        }
        let (reqwest_client, redirect_error) = build_http_client(name, url, headers)?;
        let http = AuthClient::new(reqwest_client, manager);
        let transport = StreamableHttpClientTransport::with_client(http, StreamableHttpClientTransportConfig::with_uri(url));
        match tokio::time::timeout(self.connect_timeout, handler.serve(transport)).await {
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
            Err(_) => Err(ConnectError::Failed(format!(
                "{url} did not answer within {} s",
                self.connect_timeout.as_secs()
            ))),
        }
    }
}

/// Minimal ambient environment variables passed through to stdio MCP child processes.
/// Everything else in `omakaid`'s environment is scrubbed by `Command::env_clear()` unless
/// explicitly listed in `[servers.<name>].inherit_env` or `[servers.<name>.env]`.
const STDIO_ENV_ALLOWLIST: &[&str] = &[
    "PATH",
    "HOME",
    "USER",
    "LOGNAME",
    "LANG",
    "TERM",
    "TZ",
    "TMPDIR",
    "XDG_CACHE_HOME",
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
    "XDG_RUNTIME_DIR",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
    "NODE_EXTRA_CA_CERTS",
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "NO_PROXY",
    "http_proxy",
    "https_proxy",
    "no_proxy",
];

fn is_safe_inherited_env(key: &str) -> bool {
    STDIO_ENV_ALLOWLIST.contains(&key) || key.starts_with("LC_")
}

/// Clear the child environment and repopulate only the safe allowlist, user-configured
/// `inherit_env` names, and explicit server `env` entries (in that precedence order).
fn apply_stdio_env(
    cmd: &mut tokio::process::Command,
    inherit_env: &[String],
    explicit_env: &BTreeMap<String, String>,
) {
    cmd.env_clear();
    for (k, v) in std::env::vars_os() {
        if let Some(key) = k.to_str()
            && is_safe_inherited_env(key)
        {
            cmd.env(&k, &v);
        }
    }
    for name in inherit_env {
        if let Some(val) = std::env::var_os(name) {
            cmd.env(name, val);
        }
    }
    cmd.envs(explicit_env);
}

/// Keep the trailing `max` bytes of `text`, starting on a UTF-8 character boundary.
fn stderr_tail_slice(text: &str, max: usize) -> &str {
    if text.len() <= max {
        return text;
    }
    let mut start = text.len() - max;
    while start < text.len() && !text.is_char_boundary(start) {
        start += 1;
    }
    &text[start..]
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
        close_client(client).await;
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
    use super::*;

    #[test]
    fn exponential_backoff_doubles_and_saturates() {
        let base = Duration::from_secs(1);
        assert_eq!(backoff_delay(base, 0), Duration::from_secs(1));
        assert_eq!(backoff_delay(base, 1), Duration::from_secs(2));
        assert_eq!(backoff_delay(base, 2), Duration::from_secs(4));
        assert_eq!(backoff_delay(base, 3), Duration::from_secs(8));
        assert_eq!(backoff_delay(base, 4), Duration::from_secs(16));
    }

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

    #[test]
    fn stdio_env_allowlist_permits_minimal_vars_and_blocks_secrets() {
        for ok in [
            "PATH",
            "HOME",
            "USER",
            "LOGNAME",
            "LANG",
            "LC_ALL",
            "LC_CTYPE",
            "TERM",
            "TZ",
            "TMPDIR",
            "XDG_CACHE_HOME",
            "XDG_CONFIG_HOME",
            "XDG_DATA_HOME",
            "XDG_RUNTIME_DIR",
            "SSL_CERT_FILE",
            "SSL_CERT_DIR",
            "NODE_EXTRA_CA_CERTS",
            "HTTP_PROXY",
            "HTTPS_PROXY",
            "NO_PROXY",
            "http_proxy",
            "https_proxy",
            "no_proxy",
        ] {
            assert!(is_safe_inherited_env(ok), "{ok} should be allowlisted");
        }
        for blocked in [
            "AWS_SECRET_ACCESS_KEY",
            "GITHUB_TOKEN",
            "OPENAI_API_KEY",
            "ANTHROPIC_API_KEY",
            "SSH_AUTH_SOCK",
            "DATABASE_URL",
            "OMAKAI_SECRET",
        ] {
            assert!(!is_safe_inherited_env(blocked), "{blocked} must not be allowlisted");
        }
    }

    #[test]
    fn stderr_tail_slice_keeps_utf8_boundaries() {
        assert_eq!(stderr_tail_slice("short", 10), "short");
        assert_eq!(stderr_tail_slice("abcdef", 3), "def");
        let text = "éééé"; // 8 bytes
        let tail = stderr_tail_slice(text, 5);
        assert!(tail.len() <= 5 && tail == "éé", "{tail:?}");
    }
}
