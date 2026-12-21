//! Loopback-only (`127.0.0.1`) static HTTP server for Space artifacts.
//!
//! Supports two modes:
//! - **Multi-space daemon mode** ([`ArtifactServer::start_spaces`]): hosted automatically by
//!   `omakaid` on `127.0.0.1:0` with a per-daemon secret token (`/t/<token>/...`). It exposes
//!   the Preview Panel viewer shell and JSON API on the primary loopback port, and serves
//!   executable HTML/SVG artifacts from a second loopback port (`/s/<space-token>/<file>`)
//!   inside a cross-origin sandboxed iframe with a strict Content-Security-Policy so sibling
//!   fetches (`fetch("./data.json")`) work within that Space while scripts cannot reach
//!   `/api/*`, other Spaces, or external hosts.
//! - **Single-space mode** ([`ArtifactServer::start`]): serves one Space's `artifacts/`
//!   directory at `/t/<token>/<filename>` with strict `Host` checking and CSP.
//!
//! Security properties:
//! - Binds strictly to `127.0.0.1` (never exposed on LAN).
//! - Rejects DNS rebinding: `Host` must strictly match `127.0.0.1:<port>` or `localhost:<port>`.
//! - Requires a 128-bit per-daemon token in the URL path (`/t/<token>/...`), returned to local
//!   clients over the `0600` per-user daemon socket (`Status.artifacts_url`) and never logged.
//! - Browser launches use a short-lived, single-use `/open/<ticket>` URL bound to one target,
//!   redeemed once via `302 Found` so the long-lived daemon token never appears in browser argv.
//! - Rejects `POST` requests without a matching loopback `Origin` or `X-Omakai-Token`.
//! - Serves HTML/SVG previews on a separate loopback origin scoped per Space (`/s/<space-token>/`)
//!   with `sandbox="allow-scripts allow-same-origin"` and a strict `Content-Security-Policy`.
//! - Rejects `..`, nested paths, dotfiles (`.meta`, `.history`), invalid space slugs, and
//!   symlinks escaping that Space's `artifacts/` directory.

use crate::open::{close_preview_window, open_editor};
use crate::store::{Spaces, check_slug, normalize_format};
use anyhow::{Context, Result, anyhow};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;

const PANEL_HEARTBEAT_TTL: Duration = Duration::from_secs(3);
const TICKET_TTL: Duration = Duration::from_secs(60);
const MAX_TICKETS: usize = 64;
const MAX_REQ_BYTES: usize = 16 * 1024;
/// Larger cap strictly for `POST /t/<token>/api/ask` which may carry base64 image uploads
/// (up to 10 MiB raw -> ~13.4 MiB base64 plus JSON framing).
const MAX_ASK_REQ_BYTES: usize = 15 * 1024 * 1024;

/// Async callback wired by `omakaid` so `POST /t/<token>/api/ask` runs a normal desktop turn
/// (including optional session continuity and image attachments) and returns `(session_id, reply_text)`.
pub type WebAskFuture =
    std::pin::Pin<Box<dyn std::future::Future<Output = std::result::Result<(String, String), String>> + Send>>;
pub type WebAskHandler = Arc<
    dyn Fn(Option<String>, Option<String>, String, Vec<omakai_proto::ImageInput>) -> WebAskFuture
        + Send
        + Sync,
>;

#[derive(Clone)]
struct LaunchTicket {
    target_path: String,
    expires_at: Instant,
}

#[derive(Clone, Default)]
struct TicketStore {
    inner: Arc<Mutex<HashMap<String, LaunchTicket>>>,
}

impl TicketStore {
    fn issue(&self, target_path: String, ttl: Duration) -> Result<String> {
        let ticket = generate_token()?;
        let now = Instant::now();
        let mut map = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        map.retain(|_, entry| entry.expires_at > now);
        while map.len() >= MAX_TICKETS {
            let Some(oldest) = map
                .iter()
                .min_by_key(|(_, entry)| entry.expires_at)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            map.remove(&oldest);
        }
        map.insert(ticket.clone(), LaunchTicket { target_path, expires_at: now + ttl });
        Ok(ticket)
    }

    fn redeem(&self, candidate: &str) -> Option<String> {
        if candidate.is_empty() || candidate.contains('/') || candidate.contains('\\') || candidate.contains('\0') {
            return None;
        }
        let now = Instant::now();
        let mut map = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        map.retain(|_, entry| entry.expires_at > now);
        let mut matched_key = None;
        for key in map.keys() {
            if ct_eq(key, candidate) {
                matched_key = Some(key.clone());
            }
        }
        matched_key.and_then(|k| map.remove(&k)).map(|entry| entry.target_path)
    }
}

fn is_valid_artifact_filename(file: &str) -> bool {
    let Some((stem, ext)) = file.rsplit_once('.') else {
        return false;
    };
    if ext.is_empty() || !ext.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit()) {
        return false;
    }
    check_slug(stem).is_ok() && normalize_format(ext).is_ok()
}

/// How a caller wants to interact with the live right-side Preview Panel.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PanelMode {
    /// Collapse the panel if it is currently open; otherwise open it.
    Toggle,
    /// Navigate the panel in place if it is already open; otherwise open it.
    Focus,
}

/// Outcome returned by `POST /api/panel/toggle`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "lowercase")]
pub enum PanelAction {
    Open { url: String },
    Navigated { url: String },
    Closed,
    None,
}

#[derive(Default)]
struct PanelState {
    active_id: u64,
    space: String,
    file: String,
    nav_seq: u64,
    should_close: bool,
    last_seen: Option<Instant>,
}

impl PanelState {
    fn is_alive(&self) -> bool {
        !self.should_close && self.last_seen.is_some_and(|t| t.elapsed() < PANEL_HEARTBEAT_TTL)
    }
}

#[derive(Clone)]
enum ServerRoot {
    SingleSpace {
        root: PathBuf,
        port: u16,
        token: String,
        tickets: TicketStore,
    },
    AllSpaces {
        root: PathBuf,
        port: u16,
        token: String,
        base_url: String,
        sandbox_addr: SocketAddr,
        space_tokens: Arc<Mutex<HashMap<String, String>>>,
        panel: Arc<Mutex<PanelState>>,
        tickets: TicketStore,
        ask_handler: Arc<Mutex<Option<WebAskHandler>>>,
        transcriber: Option<PathBuf>,
    },
    Sandbox {
        root: PathBuf,
        port: u16,
        api_port: u16,
        space_tokens: Arc<Mutex<HashMap<String, String>>>,
    },
}

impl ServerRoot {
    fn port(&self) -> u16 {
        match self {
            ServerRoot::SingleSpace { port, .. }
            | ServerRoot::AllSpaces { port, .. }
            | ServerRoot::Sandbox { port, .. } => *port,
        }
    }
}

/// A running loopback HTTP server for Space artifacts.
/// Dropping the handle aborts the background accept loop(s).
pub struct ArtifactServer {
    addr: SocketAddr,
    sandbox_addr: Option<SocketAddr>,
    token: String,
    tickets: TicketStore,
    ask_handler: Arc<Mutex<Option<WebAskHandler>>>,
    task: JoinHandle<()>,
    sandbox_task: Option<JoinHandle<()>>,
}

impl ArtifactServer {
    /// Serve one Space's `artifacts/` directory at `http://127.0.0.1:<port>/t/<token>/<filename>`.
    pub async fn start(artifacts_dir: PathBuf, port: u16) -> Result<Self> {
        let root = std::fs::canonicalize(&artifacts_dir)
            .with_context(|| format!("cannot resolve artifacts directory {}", artifacts_dir.display()))?;
        Self::spawn_single(root, port).await
    }

    /// Serve every Space under `spaces_root` with token authentication and a second loopback
    /// sandbox listener for cross-origin HTML/SVG iframe previews.
    /// Creates `spaces_root` if it does not exist yet so `omakaid` can start it unconditionally.
    pub async fn start_spaces(spaces_root: PathBuf, port: u16) -> Result<Self> {
        Self::start_spaces_with_transcriber(spaces_root, port, None).await
    }

    /// Like [`Self::start_spaces`], allowing tests to supply a custom transcriber executable.
    pub async fn start_spaces_with_transcriber(spaces_root: PathBuf, port: u16, transcriber: Option<PathBuf>) -> Result<Self> {
        std::fs::create_dir_all(&spaces_root)
            .with_context(|| format!("cannot create spaces directory {}", spaces_root.display()))?;
        let root = std::fs::canonicalize(&spaces_root)
            .with_context(|| format!("cannot resolve spaces directory {}", spaces_root.display()))?;
        let listener = TcpListener::bind(("127.0.0.1", port))
            .await
            .with_context(|| format!("cannot bind artifact server on 127.0.0.1:{port}"))?;
        let addr = listener.local_addr()?;
        let sandbox_listener = TcpListener::bind(("127.0.0.1", 0))
            .await
            .context("cannot bind sandbox artifact server on 127.0.0.1:0")?;
        let sandbox_addr = sandbox_listener.local_addr()?;
        let token = generate_token()?;
        let base_url = format!("http://{addr}/t/{token}");
        let space_tokens = Arc::new(Mutex::new(HashMap::new()));
        let tickets = TicketStore::default();
        let ask_handler = Arc::new(Mutex::new(None));

        let api_mode = ServerRoot::AllSpaces {
            root: root.clone(),
            port: addr.port(),
            token: token.clone(),
            base_url,
            sandbox_addr,
            space_tokens: space_tokens.clone(),
            panel: Arc::new(Mutex::new(PanelState::default())),
            tickets: tickets.clone(),
            ask_handler: ask_handler.clone(),
            transcriber,
        };
        let sandbox_mode = ServerRoot::Sandbox {
            root,
            port: sandbox_addr.port(),
            api_port: addr.port(),
            space_tokens,
        };
        let task = spawn_accept_loop(listener, api_mode);
        let sandbox_task = spawn_accept_loop(sandbox_listener, sandbox_mode);
        Ok(Self {
            addr,
            sandbox_addr: Some(sandbox_addr),
            token,
            tickets,
            ask_handler,
            task,
            sandbox_task: Some(sandbox_task),
        })
    }

    async fn spawn_single(root: PathBuf, port: u16) -> Result<Self> {
        let listener = TcpListener::bind(("127.0.0.1", port))
            .await
            .with_context(|| format!("cannot bind artifact server on 127.0.0.1:{port}"))?;
        let addr = listener.local_addr()?;
        let token = generate_token()?;
        let tickets = TicketStore::default();
        let ask_handler = Arc::new(Mutex::new(None));
        let mode = ServerRoot::SingleSpace {
            root,
            port: addr.port(),
            token: token.clone(),
            tickets: tickets.clone(),
        };
        let task = spawn_accept_loop(listener, mode);
        Ok(Self { addr, sandbox_addr: None, token, tickets, ask_handler, task, sandbox_task: None })
    }

    /// Attach a handler for `POST /t/<token>/api/ask` (used by `omakaid` so the Preview Panel
    /// can send prompts, voice transcripts, and image uploads directly to the local daemon).
    pub fn set_ask_handler(&self, handler: WebAskHandler) {
        *self.ask_handler.lock().unwrap_or_else(|e| e.into_inner()) = Some(handler);
    }

    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// Loopback address of the cross-origin artifact sandbox listener (multi-space mode only).
    pub fn sandbox_addr(&self) -> Option<SocketAddr> {
        self.sandbox_addr
    }

    /// Per-server secret token required in the `/t/<token>/...` path prefix.
    pub fn token(&self) -> &str {
        &self.token
    }

    /// Authenticated loopback base URL (`http://127.0.0.1:<port>/t/<token>`).
    pub fn base_url(&self) -> String {
        format!("http://{}/t/{}", self.addr, self.token)
    }

    /// URL in single-space mode (`http://127.0.0.1:<port>/t/<token>/<filename>`).
    pub fn artifact_url(&self, filename: &str) -> String {
        format!("{}/{}", self.base_url(), filename.trim_start_matches('/'))
    }

    /// URL in multi-space daemon mode (`http://127.0.0.1:<port>/t/<token>/spaces/<space>/<filename>`).
    pub fn space_artifact_url(&self, space: &str, filename: &str) -> String {
        format!("{}/spaces/{}/{}", self.base_url(), space, filename.trim_start_matches('/'))
    }

    /// Chromeless integrated viewer URL (`http://127.0.0.1:<port>/t/<token>/view/<space>/<filename>`).
    pub fn viewer_url(&self, space: &str, filename: &str) -> String {
        format!("{}/view/{}/{}", self.base_url(), space, filename.trim_start_matches('/'))
    }

    /// Issue a single-use, short-lived `/open/<ticket>` launch URL bound to one viewer target
    /// (`/t/<token>/view/<space>/<filename>`). Use this whenever passing a URL to a browser.
    pub fn issue_viewer_ticket(&self, space: &str, filename: &str) -> Result<String> {
        self.issue_viewer_ticket_with_ttl(space, filename, TICKET_TTL)
    }

    /// Issue a single-use viewer launch ticket with a custom TTL (useful for expiry testing).
    pub fn issue_viewer_ticket_with_ttl(&self, space: &str, filename: &str, ttl: Duration) -> Result<String> {
        check_slug(space)?;
        let file = filename.trim_start_matches('/');
        if !is_valid_artifact_filename(file) {
            return Err(anyhow!("invalid artifact filename `{filename}`"));
        }
        let target_path = format!("/t/{}/view/{space}/{file}", self.token);
        let ticket = self.tickets.issue(target_path, ttl)?;
        Ok(format!("http://{}/open/{ticket}", self.addr))
    }

    /// Issue a single-use, short-lived `/open/<ticket>` launch URL bound to one artifact in
    /// single-space mode (`/t/<token>/<filename>`).
    pub fn issue_artifact_ticket(&self, filename: &str) -> Result<String> {
        self.issue_artifact_ticket_with_ttl(filename, TICKET_TTL)
    }

    /// Issue a single-use single-space launch ticket with a custom TTL.
    pub fn issue_artifact_ticket_with_ttl(&self, filename: &str, ttl: Duration) -> Result<String> {
        let file = filename.trim_start_matches('/');
        if !is_valid_artifact_filename(file) {
            return Err(anyhow!("invalid artifact filename `{filename}`"));
        }
        let target_path = format!("/t/{}/{file}", self.token);
        let ticket = self.tickets.issue(target_path, ttl)?;
        Ok(format!("http://{}/open/{ticket}", self.addr))
    }
}

impl Drop for ArtifactServer {
    fn drop(&mut self) {
        self.task.abort();
        if let Some(task) = &self.sandbox_task {
            task.abort();
        }
    }
}

fn spawn_accept_loop(listener: TcpListener, mode: ServerRoot) -> JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else { break };
            let mode = mode.clone();
            tokio::spawn(async move {
                let _ = handle_connection(stream, &mode).await;
            });
        }
    })
}

fn generate_token() -> Result<String> {
    let mut bytes = [0u8; 16];
    #[cfg(unix)]
    {
        use std::io::Read;
        let mut f = std::fs::File::open("/dev/urandom").context("cannot open /dev/urandom")?;
        f.read_exact(&mut bytes).context("cannot read random bytes from /dev/urandom")?;
    }
    #[cfg(not(unix))]
    {
        return Err(anyhow!("cryptographic random source is required for artifact server tokens on this platform"));
    }
    let mut hex = String::with_capacity(32);
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(&mut hex, "{b:02x}");
    }
    Ok(hex)
}

fn ct_eq(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn is_allowed_host(raw_req: &str, port: u16) -> bool {
    let headers = raw_req.split_once("\r\n\r\n").map(|(h, _)| h).unwrap_or(raw_req);
    let expected_ip = format!("127.0.0.1:{port}");
    let expected_localhost = format!("localhost:{port}");
    let mut found = false;
    for line in headers.lines().skip(1) {
        if line.is_empty() {
            break;
        }
        if let Some((k, v)) = line.split_once(':')
            && k.trim().eq_ignore_ascii_case("host")
        {
            if found {
                return false;
            }
            let val = v.trim();
            if !val.eq_ignore_ascii_case(&expected_ip) && !val.eq_ignore_ascii_case(&expected_localhost) {
                return false;
            }
            found = true;
        }
    }
    found
}

fn header_value(raw_req: &str, name: &str) -> Option<String> {
    for line in raw_req.lines().skip(1) {
        if line.is_empty() {
            break;
        }
        if let Some((k, v)) = line.split_once(':')
            && k.trim().eq_ignore_ascii_case(name)
        {
            return Some(v.trim().to_string());
        }
    }
    None
}

fn is_allowed_post_origin(raw_req: &str, port: u16, expected_token: &str) -> bool {
    let headers = raw_req.split_once("\r\n\r\n").map(|(h, _)| h).unwrap_or(raw_req);
    let expected_ip = format!("http://127.0.0.1:{port}");
    let expected_localhost = format!("http://localhost:{port}");
    let mut saw_origin = false;
    let mut origin_ok = false;
    let mut token_header_ok = false;
    for line in headers.lines().skip(1) {
        if line.is_empty() {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            let key = k.trim();
            let val = v.trim();
            if key.eq_ignore_ascii_case("origin") {
                if saw_origin {
                    return false;
                }
                saw_origin = true;
                origin_ok = val.eq_ignore_ascii_case(&expected_ip) || val.eq_ignore_ascii_case(&expected_localhost);
            } else if key.eq_ignore_ascii_case("x-omakai-token") {
                token_header_ok = ct_eq(val, expected_token);
            }
        }
    }
    if saw_origin { origin_ok } else { token_header_ok }
}

fn strip_token_prefix<'a>(rel: &'a str, expected_token: &str) -> Option<&'a str> {
    let after_t = rel.strip_prefix("t/")?;
    let (tok, rest) = match after_t.split_once('/') {
        Some((t, r)) => (t, r),
        None => (after_t, ""),
    };
    if ct_eq(tok, expected_token) { Some(rest) } else { None }
}

fn space_token_for(space_tokens: &Arc<Mutex<HashMap<String, String>>>, space: &str) -> Result<String> {
    let mut map = space_tokens.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(tok) = map.get(space) {
        return Ok(tok.clone());
    }
    let tok = generate_token()?;
    map.insert(space.to_string(), tok.clone());
    Ok(tok)
}

fn resolve_space_by_token(space_tokens: &Arc<Mutex<HashMap<String, String>>>, candidate: &str) -> Option<String> {
    let map = space_tokens.lock().unwrap_or_else(|e| e.into_inner());
    let mut matched = None;
    for (space, tok) in map.iter() {
        if ct_eq(tok, candidate) {
            matched = Some(space.clone());
        }
    }
    matched
}

fn parse_loopback_base_url(base_url: &str) -> Result<(SocketAddr, String, String)> {
    let rest = base_url
        .trim()
        .trim_end_matches('/')
        .strip_prefix("http://")
        .ok_or_else(|| anyhow!("invalid loopback artifact URL `{base_url}`"))?;
    let (host_port, path_prefix) = match rest.split_once('/') {
        Some((hp, p)) => (hp, format!("/{p}")),
        None => (rest, String::new()),
    };
    let addr: SocketAddr = host_port
        .parse()
        .with_context(|| format!("invalid loopback address `{host_port}`"))?;
    if !addr.ip().is_loopback() {
        return Err(anyhow!("refusing to send panel control to non-loopback address {addr}"));
    }
    let token = path_prefix.strip_prefix("/t/").unwrap_or("").to_string();
    Ok((addr, path_prefix, token))
}

async fn post_loopback_json(base_url: &str, endpoint: &str, payload: &[u8]) -> Result<String> {
    let (addr, path_prefix, token) = parse_loopback_base_url(base_url)?;
    let mut stream = tokio::time::timeout(Duration::from_secs(2), TcpStream::connect(addr))
        .await
        .context("timed out connecting to artifact panel server")?
        .context("cannot connect to artifact panel server")?;
    let token_hdr = if token.is_empty() {
        String::new()
    } else {
        format!("X-Omakai-Token: {token}\r\n")
    };
    let req = format!(
        "POST {path_prefix}{endpoint} HTTP/1.1\r\nHost: {addr}\r\n{token_hdr}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        payload.len()
    );
    stream.write_all(req.as_bytes()).await?;
    stream.write_all(payload).await?;
    stream.flush().await?;
    let mut resp = Vec::new();
    let _ = tokio::time::timeout(Duration::from_secs(2), stream.read_to_end(&mut resp)).await;
    let text = String::from_utf8_lossy(&resp);
    let (head, body) = text
        .split_once("\r\n\r\n")
        .ok_or_else(|| anyhow!("malformed HTTP response from artifact panel server"))?;
    let status_line = head.lines().next().unwrap_or("");
    if !status_line.contains(" 200 ") {
        return Err(anyhow!("artifact panel server rejected request: {status_line}"));
    }
    Ok(body.trim().to_string())
}

/// Ask the running daemon's loopback artifact server to toggle, collapse, or focus the
/// right-side Preview Panel without spawning duplicate windows.
pub async fn request_panel_action(base_url: &str, space: &str, file: &str, mode: PanelMode) -> Result<PanelAction> {
    let payload = serde_json::to_vec(&serde_json::json!({
        "space": space,
        "file": file,
        "mode": mode,
    }))?;
    let body = post_loopback_json(base_url, "/api/panel/toggle", &payload).await?;
    let action: PanelAction = serde_json::from_str(&body)
        .with_context(|| format!("unexpected panel response: {body}"))?;
    Ok(action)
}

#[derive(Deserialize)]
struct TicketResponse {
    url: String,
}

/// Request a short-lived, single-use `/open/<ticket>` launch URL from the running daemon's
/// loopback artifact server so browser command-line arguments never contain the daemon token.
pub async fn request_launch_ticket(base_url: &str, space: &str, file: &str) -> Result<String> {
    let payload = serde_json::to_vec(&serde_json::json!({
        "space": space,
        "file": file,
    }))?;
    let body = post_loopback_json(base_url, "/api/ticket", &payload).await?;
    let resp: TicketResponse = serde_json::from_str(&body)
        .with_context(|| format!("unexpected ticket response: {body}"))?;
    Ok(resp.url)
}

enum HeaderReadOutcome {
    Empty,
    Ok { head: String, initial_body: Vec<u8> },
    TooLarge,
    Malformed,
    Timeout,
}

enum BodyReadOutcome {
    Ok(Vec<u8>),
    Incomplete,
    Timeout,
}

/// Read only the HTTP request line and headers (bounded strictly to `MAX_REQ_BYTES`)
/// so Host, token, and Origin checks run BEFORE buffering any request body.
async fn read_http_headers(stream: &mut TcpStream) -> HeaderReadOutcome {
    let mut buf = Vec::with_capacity(1024);
    let mut chunk = [0u8; 4096];
    let deadline = Instant::now() + Duration::from_secs(3);

    loop {
        if let Some(hdr_end) = find_header_end(&buf) {
            let head = String::from_utf8_lossy(&buf[..hdr_end]).into_owned();
            let initial_body = buf.split_off(hdr_end);
            return HeaderReadOutcome::Ok { head, initial_body };
        }
        if buf.len() >= MAX_REQ_BYTES {
            return HeaderReadOutcome::TooLarge;
        }
        let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
            return if buf.is_empty() { HeaderReadOutcome::Empty } else { HeaderReadOutcome::Timeout };
        };
        let to_read = (MAX_REQ_BYTES - buf.len()).min(chunk.len());
        match tokio::time::timeout(rem, stream.read(&mut chunk[..to_read])).await {
            Ok(Ok(0)) => {
                return if buf.is_empty() { HeaderReadOutcome::Empty } else { HeaderReadOutcome::Malformed };
            }
            Ok(Ok(n)) => buf.extend_from_slice(&chunk[..n]),
            Ok(Err(_)) => {
                return if buf.is_empty() { HeaderReadOutcome::Empty } else { HeaderReadOutcome::Malformed };
            }
            Err(_) => {
                return if buf.is_empty() { HeaderReadOutcome::Empty } else { HeaderReadOutcome::Timeout };
            }
        }
    }
}

/// Read the exact `content_len` bytes of an already-authenticated POST body.
/// Rejects premature client EOF (`Incomplete`) and stalled uploads (`Timeout`) — never
/// returns `Ok` with truncated bytes.
async fn read_http_body(
    stream: &mut TcpStream,
    mut body: Vec<u8>,
    content_len: usize,
    timeout: Duration,
) -> BodyReadOutcome {
    if content_len == 0 {
        body.clear();
        return BodyReadOutcome::Ok(body);
    }
    if body.len() >= content_len {
        body.truncate(content_len);
        return BodyReadOutcome::Ok(body);
    }
    body.reserve(content_len - body.len());
    let deadline = Instant::now() + timeout;
    let mut chunk = [0u8; 16 * 1024];
    while body.len() < content_len {
        let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
            return BodyReadOutcome::Timeout;
        };
        let need = (content_len - body.len()).min(chunk.len());
        match tokio::time::timeout(rem, stream.read(&mut chunk[..need])).await {
            Ok(Ok(0)) | Ok(Err(_)) => return BodyReadOutcome::Incomplete,
            Ok(Ok(n)) => body.extend_from_slice(&chunk[..n]),
            Err(_) => return BodyReadOutcome::Timeout,
        }
    }
    BodyReadOutcome::Ok(body)
}

/// Wait until the HTTP peer closes the connection (e.g. browser tab closed mid-`/api/ask`).
async fn wait_client_disconnect(stream: &mut TcpStream) {
    let mut probe = [0u8; 64];
    loop {
        match stream.read(&mut probe).await {
            Ok(0) | Err(_) => return,
            Ok(_) => {}
        }
    }
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n").map(|i| i + 4)
}

/// Parse `Content-Length` strictly: rejects non-numeric values or conflicting duplicate headers.
fn parse_content_length(headers: &[u8]) -> std::result::Result<usize, ()> {
    let text = String::from_utf8_lossy(headers);
    let mut found: Option<usize> = None;
    for line in text.lines().skip(1) {
        if let Some((k, v)) = line.split_once(':')
            && k.trim().eq_ignore_ascii_case("content-length")
        {
            let trimmed = v.trim();
            let parsed = trimmed.parse::<usize>().map_err(|_| ())?;
            if let Some(prev) = found
                && prev != parsed
            {
                return Err(());
            }
            found = Some(parsed);
        }
    }
    Ok(found.unwrap_or(0))
}

fn has_transfer_encoding(headers: &[u8]) -> bool {
    let text = String::from_utf8_lossy(headers);
    text.lines().skip(1).any(|line| {
        line.split_once(':')
            .is_some_and(|(k, v)| k.trim().eq_ignore_ascii_case("transfer-encoding") && !v.trim().is_empty())
    })
}

fn post_body_limit(rel: &str) -> Option<(usize, Duration)> {
    match rel {
        "api/transcribe" => Some((omakai_core::voice::MAX_AUDIO_BYTES, Duration::from_secs(15))),
        "api/ask" => Some((MAX_ASK_REQ_BYTES, Duration::from_secs(15))),
        "api/ticket" | "api/panel/toggle" | "api/panel/close" | "api/panel/closed" => {
            Some((MAX_REQ_BYTES, Duration::from_secs(3)))
        }
        _ if rel.starts_with("api/edit/") => Some((MAX_REQ_BYTES, Duration::from_secs(3))),
        _ => None,
    }
}

fn query_param(query: &str, key: &str) -> Option<String> {
    for pair in query.split('&') {
        if let Some((k, v)) = pair.split_once('=')
            && k == key
        {
            return Some(percent_decode(v));
        }
    }
    None
}

async fn handle_connection(mut stream: TcpStream, mode: &ServerRoot) -> Result<()> {
    let (req, initial_body) = match read_http_headers(&mut stream).await {
        HeaderReadOutcome::Empty => return Ok(()),
        HeaderReadOutcome::TooLarge => {
            write_response(
                &mut stream,
                "413 Payload Too Large",
                "application/json; charset=utf-8",
                br#"{"error":"payload too large"}"#,
                false,
            )
            .await?;
            return Ok(());
        }
        HeaderReadOutcome::Malformed => {
            write_response(
                &mut stream,
                "400 Bad Request",
                "application/json; charset=utf-8",
                br#"{"error":"malformed HTTP request"}"#,
                false,
            )
            .await?;
            return Ok(());
        }
        HeaderReadOutcome::Timeout => {
            write_response(
                &mut stream,
                "408 Request Timeout",
                "application/json; charset=utf-8",
                br#"{"error":"request timed out"}"#,
                false,
            )
            .await?;
            return Ok(());
        }
        HeaderReadOutcome::Ok { head, initial_body } => (head, initial_body),
    };
    let Some(first_line) = req.lines().next() else {
        write_response(&mut stream, "400 Bad Request", "text/plain; charset=utf-8", b"bad request", false).await?;
        return Ok(());
    };
    let mut parts = first_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let raw_target = parts.next().unwrap_or("/");
    let head_only = match method {
        "GET" => false,
        "HEAD" => true,
        "POST" => false,
        _ => {
            write_response(&mut stream, "405 Method Not Allowed", "text/plain; charset=utf-8", b"method not allowed", false)
                .await?;
            return Ok(());
        }
    };

    // Reject DNS rebinding: Host must strictly match this listener's loopback host and port.
    if !is_allowed_host(&req, mode.port()) {
        write_response(&mut stream, "403 Forbidden", "text/plain; charset=utf-8", b"forbidden host", head_only).await?;
        return Ok(());
    }

    let without_frag = raw_target.split('#').next().unwrap_or("/");
    let (path_only, query) = match without_frag.split_once('?') {
        Some((p, q)) => (p, q),
        None => (without_frag, ""),
    };
    let rel = percent_decode(path_only.trim_start_matches('/'));
    if rel.contains('\\') || rel.contains('\0') {
        write_response(&mut stream, "403 Forbidden", "text/plain; charset=utf-8", b"forbidden", head_only).await?;
        return Ok(());
    }

    match mode {
        ServerRoot::Sandbox { root, api_port, space_tokens, .. } => {
            if method == "POST" {
                write_response(&mut stream, "405 Method Not Allowed", "text/plain; charset=utf-8", b"method not allowed", false)
                    .await?;
                return Ok(());
            }
            serve_sandbox_artifact(&mut stream, root, *api_port, space_tokens, &rel, head_only).await
        }
        ServerRoot::SingleSpace { root, token, tickets, .. } => {
            if let Some(ticket) = rel.strip_prefix("open/") {
                return handle_open_ticket(&mut stream, method, tickets, ticket).await;
            }
            let Some(inner) = strip_token_prefix(&rel, token) else {
                write_response(&mut stream, "403 Forbidden", "text/plain; charset=utf-8", b"forbidden", head_only).await?;
                return Ok(());
            };
            if method == "POST" {
                write_response(&mut stream, "405 Method Not Allowed", "text/plain; charset=utf-8", b"method not allowed", false)
                    .await?;
                return Ok(());
            }
            let csp = "default-src 'self' 'unsafe-inline' data: blob:; connect-src 'self'; form-action 'none'; base-uri 'none'; frame-ancestors 'self'";
            serve_from_artifacts_dir(&mut stream, root, inner, None, Some(token), Some(csp), head_only).await
        }
        ServerRoot::AllSpaces { root, port, token, base_url, sandbox_addr, space_tokens, panel, tickets, ask_handler, transcriber } => {
            if let Some(ticket) = rel.strip_prefix("open/") {
                return handle_open_ticket(&mut stream, method, tickets, ticket).await;
            }
            let Some(inner) = strip_token_prefix(&rel, token) else {
                write_response(&mut stream, "403 Forbidden", "text/plain; charset=utf-8", b"forbidden", head_only).await?;
                return Ok(());
            };
            if method == "POST" {
                return handle_post(
                    &mut stream,
                    root,
                    *port,
                    token,
                    base_url,
                    panel,
                    tickets,
                    ask_handler,
                    transcriber.as_deref(),
                    inner,
                    query,
                    &req,
                    initial_body,
                )
                .await;
            }
            serve_all_spaces(&mut stream, root, token, *sandbox_addr, space_tokens, panel, inner, query, head_only).await
        }
    }
}

async fn serve_sandbox_artifact(
    stream: &mut TcpStream,
    spaces_root: &Path,
    api_port: u16,
    space_tokens: &Arc<Mutex<HashMap<String, String>>>,
    rel: &str,
    head_only: bool,
) -> Result<()> {
    let Some(after_s) = rel.strip_prefix("s/") else {
        return write_response(stream, "403 Forbidden", "text/plain; charset=utf-8", b"forbidden", head_only).await;
    };
    let Some((tok, file_rel)) = after_s.split_once('/') else {
        return write_response(stream, "403 Forbidden", "text/plain; charset=utf-8", b"forbidden", head_only).await;
    };
    if file_rel.is_empty() || file_rel.contains('/') || file_rel.starts_with('.') {
        return write_response(stream, "403 Forbidden", "text/plain; charset=utf-8", b"forbidden", head_only).await;
    }
    let Some(space) = resolve_space_by_token(space_tokens, tok) else {
        return write_response(stream, "403 Forbidden", "text/plain; charset=utf-8", b"forbidden", head_only).await;
    };
    if check_slug(&space).is_err() {
        return write_response(stream, "403 Forbidden", "text/plain; charset=utf-8", b"forbidden", head_only).await;
    }
    let artifacts_dir = spaces_root.join(&space).join("artifacts");
    let Ok(canonical_dir) = std::fs::canonicalize(&artifacts_dir) else {
        return write_response(stream, "404 Not Found", "text/plain; charset=utf-8", b"not found", head_only).await;
    };
    if !canonical_dir.starts_with(spaces_root) {
        return write_response(stream, "403 Forbidden", "text/plain; charset=utf-8", b"forbidden", head_only).await;
    }
    let csp = format!(
        "default-src 'self' 'unsafe-inline' data: blob:; connect-src 'self'; form-action 'none'; base-uri 'none'; frame-ancestors http://127.0.0.1:{api_port} http://localhost:{api_port}"
    );
    serve_from_artifacts_dir(stream, &canonical_dir, file_rel, Some(&space), None, Some(&csp), head_only).await
}

async fn handle_open_ticket(
    stream: &mut TcpStream,
    method: &str,
    tickets: &TicketStore,
    ticket: &str,
) -> Result<()> {
    if method != "GET" {
        return write_response(stream, "405 Method Not Allowed", "text/plain; charset=utf-8", b"method not allowed", false).await;
    }
    let Some(location) = tickets.redeem(ticket) else {
        return write_response(stream, "403 Forbidden", "text/plain; charset=utf-8", b"invalid or expired launch ticket", false).await;
    };
    write_redirect(stream, &location).await
}

#[derive(Deserialize)]
struct TicketBody {
    space: String,
    file: String,
}

#[derive(Deserialize)]
struct PanelToggleBody {
    #[serde(default)]
    space: String,
    #[serde(default)]
    file: String,
    #[serde(default = "default_toggle_mode")]
    mode: PanelMode,
}

fn default_toggle_mode() -> PanelMode {
    PanelMode::Toggle
}

#[derive(Deserialize)]
struct WebAskBody {
    #[serde(default)]
    text: String,
    #[serde(default)]
    session: Option<String>,
    #[serde(default)]
    space: Option<String>,
    #[serde(default)]
    images: Vec<omakai_proto::ImageInput>,
}

/// Loopback-only POST endpoints (already authenticated via `/t/<token>/...`):
/// - `POST /t/<token>/api/transcribe`: transcribe uploaded/recorded audio via `superwhisper`.
/// - `POST /t/<token>/api/ask`: ask Omakai from the Preview Panel (text, voice transcript, and/or base64 images).
/// - `POST /t/<token>/api/ticket`: issue a single-use `/open/<ticket>` launch URL for one target.
/// - `POST /t/<token>/api/edit/<space>/<file>`: open an artifact in an external editor.
/// - `POST /t/<token>/api/panel/toggle`: open, focus-navigate, or collapse the right-side Preview Panel.
/// - `POST /t/<token>/api/panel/close`: collapse the Preview Panel (used by the panel's `×` / `Esc` / `Ctrl+W`).
/// - `POST /t/<token>/api/panel/closed`: clear live heartbeat on window unload so the next `Ctrl+O` reopens immediately.
#[allow(clippy::too_many_arguments)]
async fn handle_post(
    stream: &mut TcpStream,
    spaces_root: &Path,
    port: u16,
    token: &str,
    base_url: &str,
    panel: &Arc<Mutex<PanelState>>,
    tickets: &TicketStore,
    ask_handler: &Arc<Mutex<Option<WebAskHandler>>>,
    transcriber: Option<&Path>,
    rel: &str,
    query: &str,
    raw_req: &str,
    initial_body: Vec<u8>,
) -> Result<()> {
    // Reject cross-origin POSTs and unauthenticated Origin-less POSTs BEFORE reading any body.
    if !is_allowed_post_origin(raw_req, port, token) {
        return write_response(stream, "403 Forbidden", "text/plain; charset=utf-8", b"forbidden origin", false).await;
    }

    let Some((max_body_bytes, body_timeout)) = post_body_limit(rel) else {
        return write_response(stream, "404 Not Found", "text/plain; charset=utf-8", b"not found", false).await;
    };

    if has_transfer_encoding(raw_req.as_bytes()) {
        return write_response(
            stream,
            "400 Bad Request",
            "application/json; charset=utf-8",
            br#"{"error":"chunked transfer encoding is not supported"}"#,
            false,
        )
        .await;
    }

    let Ok(content_len) = parse_content_length(raw_req.as_bytes()) else {
        return write_response(
            stream,
            "400 Bad Request",
            "application/json; charset=utf-8",
            br#"{"error":"invalid Content-Length header"}"#,
            false,
        )
        .await;
    };

    if content_len > max_body_bytes || initial_body.len() > max_body_bytes {
        return write_response(
            stream,
            "413 Payload Too Large",
            "application/json; charset=utf-8",
            br#"{"error":"payload too large"}"#,
            false,
        )
        .await;
    }

    let body_bytes = match read_http_body(stream, initial_body, content_len, body_timeout).await {
        BodyReadOutcome::Ok(bytes) => bytes,
        BodyReadOutcome::Incomplete => {
            return write_response(
                stream,
                "400 Bad Request",
                "application/json; charset=utf-8",
                br#"{"error":"incomplete request body"}"#,
                false,
            )
            .await;
        }
        BodyReadOutcome::Timeout => {
            return write_response(
                stream,
                "408 Request Timeout",
                "application/json; charset=utf-8",
                br#"{"error":"request body timed out"}"#,
                false,
            )
            .await;
        }
    };

    if rel == "api/transcribe" {
        if body_bytes.is_empty() {
            let err = serde_json::to_vec(&serde_json::json!({ "error": "voice note was empty" }))?;
            return write_response(stream, "400 Bad Request", "application/json; charset=utf-8", &err, false).await;
        }
        let mime = header_value(raw_req, "content-type");
        let filename = query_param(query, "filename");
        let ext = omakai_core::voice::ext_from_mime_or_path(mime.as_deref(), filename.as_deref());
        return match omakai_core::voice::transcribe_bytes(transcriber, &body_bytes, ext).await {
            Ok(text) => {
                let resp = serde_json::to_vec(&serde_json::json!({ "text": text }))?;
                write_response(stream, "200 OK", "application/json; charset=utf-8", &resp, false).await
            }
            Err(error) => {
                let resp = serde_json::to_vec(&serde_json::json!({ "error": error }))?;
                write_response(stream, "422 Unprocessable Entity", "application/json; charset=utf-8", &resp, false).await
            }
        };
    }

    let body = String::from_utf8_lossy(&body_bytes);

    if rel == "api/ask" {
        let req_body: WebAskBody = match serde_json::from_str(body.trim()) {
            Ok(parsed) => parsed,
            Err(_) => {
                return write_response(stream, "400 Bad Request", "application/json; charset=utf-8", br#"{"error":"invalid JSON payload"}"#, false).await;
            }
        };
        let space = match req_body.space.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            Some(sp) => {
                if check_slug(sp).is_err() {
                    return write_response(stream, "400 Bad Request", "application/json; charset=utf-8", br#"{"error":"invalid space name"}"#, false).await;
                }
                Some(sp.to_string())
            }
            None => None,
        };
        // Web uploads must carry inline base64 data, never arbitrary server-side paths.
        if req_body.images.iter().any(|img| img.path.is_some()) {
            return write_response(
                stream,
                "400 Bad Request",
                "application/json; charset=utf-8",
                br#"{"error":"image uploads must use inline base64 data"}"#,
                false,
            )
            .await;
        }
        if req_body.text.trim().is_empty() && req_body.images.is_empty() {
            return write_response(
                stream,
                "400 Bad Request",
                "application/json; charset=utf-8",
                br#"{"error":"enter a question or attach an image"}"#,
                false,
            )
            .await;
        }
        let handler = ask_handler.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let Some(handler) = handler else {
            return write_response(
                stream,
                "503 Service Unavailable",
                "application/json; charset=utf-8",
                br#"{"error":"daemon ask handler is not attached"}"#,
                false,
            )
            .await;
        };
        // Watch the HTTP socket for peer disconnect while the daemon turn runs; dropping
        // `ask_fut` triggers `ActiveTurnGuard`/`TurnCleanup` so a closed browser tab cancels
        // the turn immediately instead of leaking it in the background.
        let ask_fut = handler(space, req_body.session, req_body.text, req_body.images);
        let outcome = tokio::select! {
            res = ask_fut => Some(res),
            _ = wait_client_disconnect(stream) => None,
        };
        let Some(outcome) = outcome else {
            return Ok(());
        };
        match outcome {
            Ok((session, text)) => {
                let resp = serde_json::to_vec(&serde_json::json!({ "session": session, "text": text }))?;
                return write_response(stream, "200 OK", "application/json; charset=utf-8", &resp, false).await;
            }
            Err(err) => {
                let resp = serde_json::to_vec(&serde_json::json!({ "error": err }))?;
                return write_response(stream, "400 Bad Request", "application/json; charset=utf-8", &resp, false).await;
            }
        }
    }

    if rel == "api/ticket" {
        let req_body: TicketBody = match serde_json::from_str(body.trim()) {
            Ok(parsed) => parsed,
            Err(_) => {
                return write_response(stream, "400 Bad Request", "text/plain; charset=utf-8", b"bad json", false).await;
            }
        };
        if check_slug(&req_body.space).is_err() || !is_valid_artifact_filename(&req_body.file) {
            return write_response(stream, "403 Forbidden", "text/plain; charset=utf-8", b"forbidden", false).await;
        }
        let target_path = format!("/t/{token}/view/{}/{}", req_body.space, req_body.file);
        let ticket = tickets.issue(target_path, TICKET_TTL)?;
        let url = format!("http://127.0.0.1:{port}/open/{ticket}");
        let resp = serde_json::to_vec(&serde_json::json!({ "ticket": ticket, "url": url }))?;
        return write_response(stream, "200 OK", "application/json; charset=utf-8", &resp, false).await;
    }

    if rel == "api/panel/toggle" {
        let req_body: PanelToggleBody = if body.trim().is_empty() {
            PanelToggleBody {
                space: query_param(query, "space").unwrap_or_default(),
                file: query_param(query, "file").unwrap_or_default(),
                mode: match query_param(query, "mode").as_deref() {
                    Some("focus") => PanelMode::Focus,
                    _ => PanelMode::Toggle,
                },
            }
        } else {
            match serde_json::from_str(body.trim()) {
                Ok(parsed) => parsed,
                Err(_) => {
                    return write_response(stream, "400 Bad Request", "text/plain; charset=utf-8", b"bad json", false)
                        .await;
                }
            }
        };
        if !req_body.space.is_empty() && check_slug(&req_body.space).is_err() {
            return write_response(stream, "403 Forbidden", "text/plain; charset=utf-8", b"forbidden", false).await;
        }
        if !req_body.file.is_empty() && !is_valid_artifact_filename(&req_body.file) {
            return write_response(stream, "403 Forbidden", "text/plain; charset=utf-8", b"forbidden", false).await;
        }

        let mut trigger_wm_close = false;
        let action = {
            let mut st = panel.lock().unwrap_or_else(|e| e.into_inner());
            if st.is_alive() {
                match req_body.mode {
                    PanelMode::Toggle => {
                        st.should_close = true;
                        st.last_seen = None;
                        trigger_wm_close = true;
                        PanelAction::Closed
                    }
                    PanelMode::Focus => {
                        if req_body.space.is_empty() || req_body.file.is_empty() {
                            PanelAction::None
                        } else {
                            st.space = req_body.space.clone();
                            st.file = req_body.file.clone();
                            st.nav_seq = st.nav_seq.wrapping_add(1);
                            let url = format!("{base_url}/view/{}/{}", req_body.space, req_body.file);
                            PanelAction::Navigated { url }
                        }
                    }
                }
            } else if req_body.space.is_empty() || req_body.file.is_empty() {
                PanelAction::None
            } else {
                st.should_close = false;
                st.space = req_body.space.clone();
                st.file = req_body.file.clone();
                let target_path = format!("/t/{token}/view/{}/{}", req_body.space, req_body.file);
                let ticket = tickets.issue(target_path, TICKET_TTL)?;
                let url = format!("http://127.0.0.1:{port}/open/{ticket}");
                PanelAction::Open { url }
            }
        };
        if trigger_wm_close {
            drop(tokio::task::spawn_blocking(close_preview_window));
        }
        let resp = serde_json::to_vec(&action)?;
        return write_response(stream, "200 OK", "application/json; charset=utf-8", &resp, false).await;
    }

    if rel == "api/panel/close" {
        {
            let mut st = panel.lock().unwrap_or_else(|e| e.into_inner());
            st.should_close = true;
            st.last_seen = None;
        }
        drop(tokio::task::spawn_blocking(close_preview_window));
        return write_response(stream, "200 OK", "application/json; charset=utf-8", b"{\"ok\":true}", false).await;
    }

    if rel == "api/panel/closed" {
        let req_id = query_param(query, "id").and_then(|s| s.parse::<u64>().ok());
        {
            let mut st = panel.lock().unwrap_or_else(|e| e.into_inner());
            if req_id.is_none() || req_id == Some(st.active_id) {
                st.last_seen = None;
            }
        }
        return write_response(stream, "200 OK", "application/json; charset=utf-8", b"{\"ok\":true}", false).await;
    }

    let Some(after) = rel.strip_prefix("api/edit/") else {
        return write_response(stream, "404 Not Found", "text/plain; charset=utf-8", b"not found", false).await;
    };
    let Some((space, file)) = after.split_once('/') else {
        return write_response(stream, "400 Bad Request", "text/plain; charset=utf-8", b"bad request", false).await;
    };
    if check_slug(space).is_err() || file.is_empty() || file.contains('/') || file.starts_with('.') {
        return write_response(stream, "403 Forbidden", "text/plain; charset=utf-8", b"forbidden", false).await;
    }
    let artifacts_dir = spaces_root.join(space).join("artifacts");
    let Ok(canonical_dir) = std::fs::canonicalize(&artifacts_dir) else {
        return write_response(stream, "404 Not Found", "text/plain; charset=utf-8", b"not found", false).await;
    };
    let Ok(canonical_file) = std::fs::canonicalize(canonical_dir.join(file)) else {
        return write_response(stream, "404 Not Found", "text/plain; charset=utf-8", b"not found", false).await;
    };
    if !canonical_dir.starts_with(spaces_root) || !canonical_file.starts_with(&canonical_dir) || !canonical_file.is_file() {
        return write_response(stream, "403 Forbidden", "text/plain; charset=utf-8", b"forbidden", false).await;
    }
    match open_editor(&canonical_file.display().to_string()) {
        Ok(via) => {
            let body = serde_json::to_vec(&serde_json::json!({ "ok": true, "via": via }))?;
            write_response(stream, "200 OK", "application/json; charset=utf-8", &body, false).await
        }
        Err(e) => {
            let body = serde_json::to_vec(&serde_json::json!({ "ok": false, "error": format!("{e:#}") }))?;
            write_response(stream, "500 Internal Server Error", "application/json; charset=utf-8", &body, false).await
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn serve_all_spaces(
    stream: &mut TcpStream,
    spaces_root: &Path,
    token: &str,
    sandbox_addr: SocketAddr,
    space_tokens: &Arc<Mutex<HashMap<String, String>>>,
    panel: &Arc<Mutex<PanelState>>,
    rel: &str,
    query: &str,
    head_only: bool,
) -> Result<()> {
    if rel.is_empty() || rel == "spaces" || rel == "spaces/" {
        let html = render_spaces_index(spaces_root, token);
        return write_response_with_csp(
            stream,
            "200 OK",
            "text/html; charset=utf-8",
            html.as_bytes(),
            Some("default-src 'none'; style-src 'unsafe-inline'; base-uri 'none'; form-action 'none'"),
            head_only,
        )
        .await;
    }
    if rel == "api/panel/state" {
        let id = query_param(query, "id").and_then(|s| s.parse::<u64>().ok()).unwrap_or(0);
        let payload = {
            let mut st = panel.lock().unwrap_or_else(|e| e.into_inner());
            if id > 0 && st.active_id == 0 {
                st.active_id = id;
                st.should_close = false;
            }
            let stale_window = id > 0 && st.active_id > 0 && id != st.active_id;
            let should_close = stale_window || st.should_close;
            if !should_close && (id == 0 || id == st.active_id) {
                st.last_seen = Some(Instant::now());
            }
            serde_json::json!({
                "should_close": should_close,
                "space": st.space,
                "file": st.file,
                "nav_seq": st.nav_seq,
            })
        };
        let body = serde_json::to_vec(&payload)?;
        return write_response(stream, "200 OK", "application/json; charset=utf-8", &body, head_only).await;
    }
    if let Some(after) = rel.strip_prefix("api/diff/") {
        let Some((space, file)) = after.split_once('/') else {
            return write_response(stream, "400 Bad Request", "text/plain; charset=utf-8", b"bad request", head_only).await;
        };
        if check_slug(space).is_err() || file.is_empty() || file.contains('/') || file.starts_with('.') {
            return write_response(stream, "403 Forbidden", "text/plain; charset=utf-8", b"forbidden", head_only).await;
        }
        let store = Spaces::new(spaces_root.to_path_buf());
        match store.diff_artifact(space, file, None, None) {
            Ok(diff) => return write_response(stream, "200 OK", "text/plain; charset=utf-8", diff.as_bytes(), head_only).await,
            Err(_) => return write_response(stream, "404 Not Found", "text/plain; charset=utf-8", b"not found", head_only).await,
        }
    }
    if let Some(after) = rel.strip_prefix("api/spaces/") {
        let space = after.trim_end_matches('/');
        if check_slug(space).is_err() {
            return write_response(stream, "403 Forbidden", "text/plain; charset=utf-8", b"forbidden", head_only).await;
        }
        let store = Spaces::new(spaces_root.to_path_buf());
        let Some(detail) = store.get_space(space)? else {
            return write_response(stream, "404 Not Found", "application/json; charset=utf-8", b"{\"error\":\"not found\"}", head_only).await;
        };
        let sp_tok = space_token_for(space_tokens, space)?;
        let sandbox_url = format!("http://{sandbox_addr}/s/{sp_tok}");
        let body = serde_json::to_vec(&serde_json::json!({
            "space": detail.info,
            "instructions": detail.instructions,
            "artifacts": detail.artifacts,
            "sandbox_url": sandbox_url,
        }))?;
        return write_response(stream, "200 OK", "application/json; charset=utf-8", &body, head_only).await;
    }
    if let Some(after) = rel.strip_prefix("view/") {
        let (space, file_rel) = match after.split_once('/') {
            Some((s, f)) => (s, f),
            None => (after, ""),
        };
        if check_slug(space).is_err() {
            return write_response(stream, "403 Forbidden", "text/plain; charset=utf-8", b"forbidden", head_only).await;
        }
        if !file_rel.is_empty() && (file_rel.contains('/') || file_rel.starts_with('.')) {
            return write_response(stream, "403 Forbidden", "text/plain; charset=utf-8", b"forbidden", head_only).await;
        }
        let panel_id = if head_only {
            0
        } else {
            let mut st = panel.lock().unwrap_or_else(|e| e.into_inner());
            st.active_id = st.active_id.wrapping_add(1).max(1);
            st.should_close = false;
            st.space = space.to_string();
            st.file = file_rel.to_string();
            st.last_seen = Some(Instant::now());
            st.active_id
        };
        let sp_tok = space_token_for(space_tokens, space)?;
        let sandbox_url = format!("http://{sandbox_addr}/s/{sp_tok}");
        let html = render_viewer_shell(space, file_rel, panel_id, token, &sandbox_url);
        let shell_csp = format!(
            "default-src 'self' 'unsafe-inline'; img-src 'self' data:; frame-src http://127.0.0.1:{} http://localhost:{}; connect-src 'self'; form-action 'none'; base-uri 'none'",
            sandbox_addr.port(),
            sandbox_addr.port()
        );
        return write_response_with_csp(stream, "200 OK", "text/html; charset=utf-8", html.as_bytes(), Some(&shell_csp), head_only).await;
    }
    let Some(after) = rel.strip_prefix("spaces/") else {
        return write_response(stream, "404 Not Found", "text/plain; charset=utf-8", b"not found", head_only).await;
    };
    let (space, file_rel) = match after.split_once('/') {
        Some((s, f)) => (s, f),
        None => (after, ""),
    };
    if check_slug(space).is_err() {
        return write_response(stream, "403 Forbidden", "text/plain; charset=utf-8", b"forbidden", head_only).await;
    }
    let artifacts_dir = spaces_root.join(space).join("artifacts");
    let Ok(canonical_dir) = std::fs::canonicalize(&artifacts_dir) else {
        return write_response(stream, "404 Not Found", "text/plain; charset=utf-8", b"not found", head_only).await;
    };
    if !canonical_dir.starts_with(spaces_root) {
        return write_response(stream, "403 Forbidden", "text/plain; charset=utf-8", b"forbidden", head_only).await;
    }
    // Raw files on the API port are for viewer `fetch()` text reads only; block script execution if navigated directly.
    let raw_csp = "default-src 'none'; sandbox";
    serve_from_artifacts_dir(stream, &canonical_dir, file_rel, Some(space), Some(token), Some(raw_csp), head_only).await
}

async fn serve_from_artifacts_dir(
    stream: &mut TcpStream,
    root: &Path,
    rel: &str,
    space_prefix: Option<&str>,
    token: Option<&str>,
    csp: Option<&str>,
    head_only: bool,
) -> Result<()> {
    if rel.is_empty() {
        let Some(tok) = token else {
            return write_response(stream, "403 Forbidden", "text/plain; charset=utf-8", b"forbidden", head_only).await;
        };
        let html = render_index(root, space_prefix, tok);
        return write_response_with_csp(
            stream,
            "200 OK",
            "text/html; charset=utf-8",
            html.as_bytes(),
            Some("default-src 'none'; style-src 'unsafe-inline'; base-uri 'none'; form-action 'none'"),
            head_only,
        )
        .await;
    }
    // Only allow direct, non-dot filenames inside `artifacts/` (blocks `.meta`, `.history`, `..`, subdirs).
    if rel.contains('/') || rel.contains('\\') || rel.starts_with('.') || rel.contains('\0') {
        return write_response(stream, "403 Forbidden", "text/plain; charset=utf-8", b"forbidden", head_only).await;
    }

    let candidate = root.join(rel);
    let Ok(canonical) = std::fs::canonicalize(&candidate) else {
        return write_response(stream, "404 Not Found", "text/plain; charset=utf-8", b"not found", head_only).await;
    };
    // Guard against symlinks pointing outside this Space's artifacts directory.
    if !canonical.starts_with(root) || !canonical.is_file() {
        return write_response(stream, "403 Forbidden", "text/plain; charset=utf-8", b"forbidden", head_only).await;
    }

    let body = tokio::fs::read(&canonical).await?;
    let mime = content_type_for(&canonical);
    write_response_with_csp(stream, "200 OK", mime, &body, csp, head_only).await
}

async fn write_redirect(stream: &mut TcpStream, location: &str) -> Result<()> {
    let header = format!(
        "HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\nCache-Control: no-store\r\nReferrer-Policy: no-referrer\r\nX-Content-Type-Options: nosniff\r\nConnection: close\r\n\r\n"
    );
    stream.write_all(header.as_bytes()).await?;
    stream.flush().await?;
    Ok(())
}

async fn write_response(
    stream: &mut TcpStream,
    status: &str,
    content_type: &str,
    body: &[u8],
    head_only: bool,
) -> Result<()> {
    write_response_with_csp(stream, status, content_type, body, None, head_only).await
}

async fn write_response_with_csp(
    stream: &mut TcpStream,
    status: &str,
    content_type: &str,
    body: &[u8],
    csp: Option<&str>,
    head_only: bool,
) -> Result<()> {
    let csp_hdr = csp.map(|c| format!("Content-Security-Policy: {c}\r\n")).unwrap_or_default();
    let header = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nReferrer-Policy: no-referrer\r\nX-Content-Type-Options: nosniff\r\n{csp_hdr}Connection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(header.as_bytes()).await?;
    if !head_only {
        stream.write_all(body).await?;
    }
    stream.flush().await?;
    Ok(())
}

fn content_type_for(path: &Path) -> &'static str {
    match path.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase().as_str() {
        "html" | "htm" => "text/html; charset=utf-8",
        "json" => "application/json; charset=utf-8",
        "js" | "mjs" => "application/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "svg" => "image/svg+xml",
        "csv" => "text/csv; charset=utf-8",
        "md" | "markdown" => "text/markdown; charset=utf-8",
        "yaml" | "yml" => "text/yaml; charset=utf-8",
        "toml" => "text/plain; charset=utf-8",
        _ => "text/plain; charset=utf-8",
    }
}

const BRAND_MARK_SVG: &str = r##"<svg class="brand-mark" xmlns="http://www.w3.org/2000/svg" viewBox="0 0 120 120" width="20" height="20" aria-hidden="true"><path fill="#295360" d="M13 7 L36 24 L60 13 L84 24 L107 7 L99 34 L95 38 L110 53 L101 58 L112 80 L88 88 L97 101 L77 108 L60 113 L43 108 L23 101 L32 88 L8 80 L19 58 L10 53 L25 38 L21 34Z"/><path fill="#3F7787" d="M23 101 L40 76 L60 97 L43 108Z"/><path fill="#31606E" d="M97 101 L80 76 L60 97 L77 108Z"/><path fill="#5697A8" d="M23 101 L40 76 L43 94Z"/><path fill="#3F7787" d="M97 101 L80 76 L77 94Z"/><path fill="#1D242E" d="M36 78H84L60 113Z"/><path fill="#F3EFE6" d="M36 78 L60 89 L60 104 L43 91Z"/><path fill="#E0D7C6" d="M84 78 L60 89 L60 104 L77 91Z"/><path fill="#DFB459" d="M53 99 L60 92 L67 99 L60 106Z"/><path fill="#B58431" d="M60 92 L67 99 L60 106Z"/><path fill="#31606E" d="M19 58 L35 48 L44 84 L32 88 L8 80Z"/><path fill="#5697A8" d="M19 58 L31 56 L8 80Z"/><path fill="#3F7787" d="M8 80 L31 56 L27 75Z"/><path fill="#295360" d="M101 58 L85 48 L76 84 L88 88 L112 80Z"/><path fill="#3F7787" d="M101 58 L89 56 L112 80Z"/><path fill="#31606E" d="M112 80 L89 56 L93 75Z"/><path fill="#1D242E" d="M24 50 L60 39 L96 50 L89 77 L60 93 L31 77Z"/><path fill="#F3EFE6" d="M28 54 L60 45 L92 54 L84 75 L60 88 L36 75Z"/><path fill="#E0D7C6" d="M60 45 L92 54 L84 75 L60 88Z"/><path fill="#E7E0D1" d="M36 75 L60 79 L60 88Z"/><path fill="#D6CCB9" d="M84 75 L60 79 L60 88Z"/><path fill="#1D242E" d="M40 56H47L52 61V69L47 74H40L35 69V61Z M73 56H80L85 61V69L80 74H73L68 69V61Z"/><path fill="#F3EFE6" d="M41 58 L44.5 61.5 L41 65 L37.5 61.5Z M74 58 L77.5 61.5 L74 65 L70.5 61.5Z"/><path fill="#3F7787" d="M10 53 L25 38 L36 24 L60 13 L84 24 L95 38 L110 53 L60 43Z"/><path fill="#5697A8" d="M25 38 L36 24 L60 13 L60 43Z"/><path fill="#31606E" d="M60 13 L84 24 L95 38 L60 43Z"/><path fill="#1D242E" d="M10 53 L60 36 L110 53 L101 58 L60 49 L19 58Z"/><path fill="#5697A8" d="M10 53 L25 38 L60 36Z"/><path fill="#3F7787" d="M110 53 L95 38 L60 36Z"/><path fill="#3F7787" d="M10 53 L60 36 L60 46Z"/><path fill="#295360" d="M110 53 L60 36 L60 46Z"/><path fill="#B58431" d="M13 7 L49 33 L60 37 L71 33 L107 7 L99 34 L85 43 L60 54 L35 43 L21 34Z"/><path fill="#DFB459" d="M13 7 L49 33 L60 37 L60 47 L30 34Z"/><path fill="#CE9D43" d="M13 7 L30 34 L60 47 L60 54 L35 43 L21 34Z"/><path fill="#CE9D43" d="M107 7 L71 33 L60 37 L60 47 L90 34Z"/><path fill="#DFB459" d="M107 7 L99 34 L90 34Z"/><path fill="#F3EFE6" d="M60 29 L68 38 L60 48 L52 38Z"/><path fill="#DFB459" d="M60 29 L68 38 L60 48Z"/></svg>"##;

fn render_spaces_index(spaces_root: &Path, token: &str) -> String {
    let mut names = Vec::new();
    if let Ok(rd) = std::fs::read_dir(spaces_root) {
        for entry in rd.flatten() {
            if entry.path().is_dir()
                && let Some(name) = entry.file_name().to_str()
                && check_slug(name).is_ok()
            {
                names.push(name.to_string());
            }
        }
    }
    names.sort();
    let tok_esc = html_escape(token);
    let items: String = names
        .iter()
        .map(|s| {
            let e = html_escape(s);
            format!("<li><a href=\"/t/{tok_esc}/spaces/{e}/\">{e}</a></li>")
        })
        .collect();
    format!(
        "<!doctype html><meta charset=\"utf-8\"><title>Omakai Spaces</title>\
         <style>body{{font-family:system-ui,sans-serif;max-width:640px;margin:2rem auto;padding:0 1rem;background:#181825;color:#cdd6f4;}}h1{{display:flex;align-items:center;gap:10px;}}a{{color:#89dceb;}}li{{margin:.4rem 0;}}</style>\
         <h1>{BRAND_MARK_SVG}<span>Omakai Spaces</span></h1><ul>{items}</ul>"
    )
}

fn render_index(root: &Path, space_prefix: Option<&str>, token: &str) -> String {
    let mut files = Vec::new();
    if let Ok(rd) = std::fs::read_dir(root) {
        for entry in rd.flatten() {
            if entry.path().is_file()
                && let Some(name) = entry.file_name().to_str()
                && !name.starts_with('.')
            {
                files.push(name.to_string());
            }
        }
    }
    files.sort();
    let tok_esc = html_escape(token);
    let base = match space_prefix {
        Some(sp) => format!("/t/{tok_esc}/spaces/{}/", html_escape(sp)),
        None => format!("/t/{tok_esc}/"),
    };
    let items: String = files
        .iter()
        .map(|f| {
            let escaped = html_escape(f);
            format!("<li><a href=\"{base}{escaped}\">{escaped}</a></li>")
        })
        .collect();
    let title = space_prefix.map(|s| format!("Space: {}", html_escape(s))).unwrap_or_else(|| "Space Artifacts".into());
    format!(
        "<!doctype html><meta charset=\"utf-8\"><title>{title}</title>\
         <style>body{{font-family:system-ui,sans-serif;max-width:640px;margin:2rem auto;padding:0 1rem;background:#181825;color:#cdd6f4;}}h1{{display:flex;align-items:center;gap:10px;}}a{{color:#89dceb;}}li{{margin:.4rem 0;}}</style>\
         <h1>{BRAND_MARK_SVG}<span>{title}</span></h1><ul>{items}</ul>"
    )
}

fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

/// Unified right-side Preview Panel served at `/t/<token>/view/<space>/<file>`.
///
/// Handles every artifact type natively with a `Preview | Code | Diff` mode toggle and an `Edit`
/// button for external editors — no browser navigation chrome:
/// - HTML / SVG: sandboxed cross-origin iframe scoped to the Space (`/s/<space-token>/`) so
///   sibling fetches (`fetch("./data.json")`) work while scripts stay isolated from `/api/*`,
///   other Spaces, and external hosts
/// - Markdown (`.md`): rendered Markdown preview + Code + Diff
/// - CSV (`.csv`): formatted interactive table preview + Code + Diff
/// - JSON / code / text: syntax-highlighted JSON / code viewer + Diff + external Editor
fn render_viewer_shell(space: &str, initial_file: &str, panel_id: u64, token: &str, initial_sandbox_url: &str) -> String {
    let sp_esc = html_escape(space);
    let sp_json = serde_json::to_string(space).unwrap_or_else(|_| "\"\"".into());
    let file_json = serde_json::to_string(initial_file).unwrap_or_else(|_| "\"\"".into());
    let api_base_json = serde_json::to_string(&format!("/t/{token}")).unwrap_or_else(|_| "\"\"".into());
    let token_json = serde_json::to_string(token).unwrap_or_else(|_| "\"\"".into());
    let sandbox_json = serde_json::to_string(initial_sandbox_url).unwrap_or_else(|_| "\"\"".into());
    format!(
        r#"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8" />
<meta name="referrer" content="no-referrer" />
<title>Omakai · {sp_esc}</title>
<style>
  * {{ box-sizing: border-box; }}
  html, body {{
    margin: 0; padding: 0; width: 100%; height: 100%;
    background: #181825; color: #cdd6f4;
    font-family: system-ui, -apple-system, sans-serif;
    overflow: hidden;
  }}
  .shell {{ display: flex; flex-direction: column; width: 100%; height: 100%; }}
  .topbar {{
    height: 42px; flex-shrink: 0;
    display: flex; align-items: center; justify-content: space-between; gap: 10px;
    padding: 0 12px;
    background: #1e1e2e; border-bottom: 1px solid #313244;
    font-size: 12px;
  }}
  .left {{ display: flex; align-items: center; gap: 7px; overflow-x: auto; scrollbar-width: none; min-width: 0; }}
  .right {{ display: flex; align-items: center; gap: 6px; flex-shrink: 0; }}
  .brand-mark {{ width: 20px; height: 20px; flex-shrink: 0; display: block; }}
  .space-pill {{
    font-family: ui-monospace, monospace; font-weight: 700; color: #89dceb;
    background: rgba(137,220,235,0.1); border: 1px solid rgba(137,220,235,0.35);
    padding: 3px 9px; border-radius: 999px; white-space: nowrap;
  }}
  .tabs {{ display: flex; align-items: center; gap: 5px; }}
  .tab {{
    appearance: none; border: 1px solid #313244; background: #181825; color: #a6adc8;
    font-family: ui-monospace, monospace; font-size: 11.5px;
    padding: 4px 9px; border-radius: 7px; cursor: pointer; white-space: nowrap;
    transition: border-color 120ms, color 120ms, background 120ms;
  }}
  .tab:hover {{ color: #cdd6f4; border-color: #585b70; }}
  .tab.active {{
    color: #cdd6f4; border-color: #89dceb; background: #24273a; font-weight: 600;
  }}
  .tab .ver {{ color: #89b4fa; margin-left: 4px; font-size: 10.5px; }}
  .seg {{
    display: inline-flex; border: 1px solid #313244; border-radius: 7px; overflow: hidden; background: #181825;
  }}
  .seg button {{
    appearance: none; border: 0; background: transparent; color: #a6adc8;
    font-family: inherit; font-size: 11px; padding: 4px 8px; cursor: pointer;
  }}
  .seg button:hover {{ color: #cdd6f4; }}
  .seg button.active {{ background: #313244; color: #cdd6f4; font-weight: 600; }}
  .edit-btn {{
    appearance: none; border: 1px solid #313244; background: #181825; color: #cdd6f4;
    font-family: inherit; font-size: 11px; padding: 4px 9px; border-radius: 7px; cursor: pointer;
  }}
  .edit-btn:hover {{ border-color: #89b4fa; color: #89b4fa; }}
  .edit-btn.active {{ border-color: #89dceb; color: #89dceb; background: #24273a; }}
  .img-bar {{
    display: none; flex-direction: column; gap: 8px;
    padding: 8px 12px; background: #1e1e2e; border-bottom: 1px solid #313244;
    font-size: 12px; flex-shrink: 0;
  }}
  .img-bar.open {{ display: flex; }}
  .img-row {{ display: flex; align-items: center; gap: 8px; flex-wrap: wrap; }}
  .img-thumb {{
    width: 36px; height: 36px; object-fit: cover; border-radius: 6px;
    border: 1px solid #45475a; display: none;
  }}
  .img-name {{ color: #89dceb; font-family: ui-monospace, monospace; font-size: 11px; }}
  .img-input {{
    flex: 1; min-width: 180px; background: #181825; color: #cdd6f4;
    border: 1px solid #313244; border-radius: 7px; padding: 5px 9px; font-size: 12px;
  }}
  .img-input:focus {{ outline: none; border-color: #89dceb; }}
  .img-reply {{
    display: none; max-height: 140px; overflow: auto;
    background: #181825; border: 1px solid #313244; border-radius: 7px;
    padding: 8px 10px; line-height: 1.45; white-space: pre-wrap; color: #cdd6f4;
  }}
  .img-reply.err {{ border-color: #f38ba8; color: #f38ba8; }}
  .close-btn {{
    appearance: none; border: 1px solid #313244; background: #181825; color: #a6adc8;
    font-family: inherit; font-size: 14px; line-height: 1;
    width: 24px; height: 24px; border-radius: 7px; cursor: pointer;
    display: inline-flex; align-items: center; justify-content: center;
  }}
  .close-btn:hover {{ border-color: #f38ba8; color: #f38ba8; background: rgba(243,139,168,0.1); }}
  .dot {{ width: 7px; height: 7px; border-radius: 50%; background: #a6e3a1; }}
  .stage {{ flex: 1; position: relative; width: 100%; overflow: hidden; background: #181825; }}
  iframe {{ width: 100%; height: 100%; border: 0; display: none; background: #181825; }}
  .pane {{
    width: 100%; height: 100%; overflow: auto; padding: 20px 24px; display: none;
  }}
  .code-view {{
    margin: 0; font-family: ui-monospace, SFMono-Regular, Menlo, monospace;
    font-size: 12.5px; line-height: 1.6; white-space: pre-wrap; word-break: break-word;
  }}
  .md h1 {{ font-size: 20px; color: #89dceb; margin: 0 0 12px; border-bottom: 1px solid #313244; padding-bottom: 6px; }}
  .md h2 {{ font-size: 16px; color: #89b4fa; margin: 18px 0 8px; }}
  .md h3 {{ font-size: 14px; color: #cba6f7; margin: 14px 0 6px; }}
  .md p {{ margin: 0 0 10px; line-height: 1.6; }}
  .md ul {{ margin: 0 0 12px; padding-left: 20px; }}
  .md li {{ margin: 4px 0; line-height: 1.5; }}
  .md code {{ background: #1e1e2e; border: 1px solid #313244; padding: 1px 5px; border-radius: 4px; font-family: ui-monospace, monospace; font-size: 12px; }}
  .md pre {{ background: #1e1e2e; border: 1px solid #313244; padding: 12px 14px; border-radius: 8px; overflow-x: auto; font-family: ui-monospace, monospace; font-size: 12px; }}
  .md .chk-done {{ color: #a6e3a1; }}
  .csv-wrap {{ overflow: auto; border: 1px solid #313244; border-radius: 8px; }}
  table.csv {{ width: 100%; border-collapse: collapse; font-size: 12.5px; }}
  table.csv th {{ position: sticky; top: 0; background: #1e1e2e; color: #89dceb; text-align: left; padding: 8px 10px; border-bottom: 1px solid #313244; }}
  table.csv td {{ padding: 7px 10px; border-bottom: 1px solid #24273a; }}
  table.csv tr:nth-child(even) td {{ background: rgba(49,50,68,0.25); }}
  .jk {{ color: #89b4fa; }} .js {{ color: #a6e3a1; }} .jn {{ color: #fab387; }} .jb {{ color: #cba6f7; }}
  .d-add {{ color: #a6e3a1; display: block; }} .d-del {{ color: #f38ba8; display: block; }} .d-hdr {{ color: #7f849c; display: block; }}
  .voice-bar {{
    display: none; flex-direction: column; gap: 8px;
    padding: 10px 14px; background: #141622; border-bottom: 1px solid #313244;
  }}
  .voice-bar.open {{ display: flex; }}
  .voice-row {{ display: flex; align-items: center; gap: 8px; flex-wrap: wrap; }}
  .voice-status {{ font-size: 12px; color: #9399b2; }}
  .voice-status.ok {{ color: #a6e3a1; }}
  .voice-status.err {{ color: #f38ba8; }}
  .voice-input {{
    flex: 1; min-width: 240px; padding: 6px 10px; border-radius: 7px;
    background: #1e1e2e; border: 1px solid #313244; color: #cdd6f4;
    font-family: inherit; font-size: 13px;
  }}
  .voice-reply {{
    display: none; padding: 8px 12px; border-radius: 7px;
    background: #1e1e2e; border: 1px solid #313244; color: #cdd6f4;
    font-size: 13px; line-height: 1.5; white-space: pre-wrap;
  }}
  .voice-reply.show {{ display: block; }}
  .edit-btn.active {{ border-color: #89b4fa; color: #89b4fa; }}
</style>
</head>
<body>
<div class="shell">
  <div class="topbar">
    <div class="left">
      {BRAND_MARK_SVG}
      <span class="space-pill" id="space-pill">◆ {sp_esc}</span>
      <div class="tabs" id="tabs"></div>
    </div>
    <div class="right">
      <div class="seg" id="mode-seg">
        <button data-mode="preview" class="active">Preview</button>
        <button data-mode="code">Code</button>
        <button data-mode="diff">Diff</button>
      </div>
      <button class="edit-btn" id="img-toggle-btn" title="Upload, drop, or paste an image to ask Omakai">Image</button>
      <button class="edit-btn" id="voice-btn" title="Transcribe a voice note or audio file">Voice</button>
      <button class="edit-btn" id="edit-btn" title="Open in external editor">Edit ↗</button>
      <span class="dot" title="Live synced with Omakai"></span>
      <button class="close-btn" id="collapse-btn" title="Collapse panel (Esc / Ctrl+W · Ctrl+O in chat)">×</button>
    </div>
  </div>
  <div class="img-bar" id="img-bar">
    <div class="img-row">
      <input type="file" id="img-file" accept="image/png,image/jpeg,image/webp,image/gif" style="display:none" />
      <button class="edit-btn" id="img-pick-btn">Choose image</button>
      <img class="img-thumb" id="img-thumb" alt="" />
      <span class="img-name" id="img-name">Drop, paste, or choose PNG/JPEG/WebP/GIF</span>
      <input class="img-input" id="img-prompt" type="text" placeholder="Ask Omakai about this image..." />
      <button class="edit-btn" id="img-send-btn">Ask</button>
      <button class="edit-btn" id="img-clear-btn" style="display:none">Clear</button>
    </div>
    <div class="img-reply" id="img-reply"></div>
  </div>
  <div class="voice-bar" id="voice-bar">
    <div class="voice-row">
      <input type="file" id="voice-file" accept="audio/*" style="display:none">
      <button class="edit-btn" id="voice-upload-btn">Upload audio</button>
      <button class="edit-btn" id="voice-rec-btn">Record</button>
      <input type="text" class="voice-input" id="voice-text" placeholder="Drop an audio file here, upload one, or record a voice note...">
      <button class="edit-btn" id="voice-send-btn">Ask Omakai</button>
      <span class="voice-status" id="voice-status"></span>
    </div>
    <div class="voice-reply" id="voice-reply"></div>
  </div>
  <div class="stage">
    <iframe id="frame" title="Omakai Artifact" sandbox="allow-scripts allow-same-origin" referrerpolicy="no-referrer"></iframe>
    <div class="pane" id="rich"></div>
    <div class="pane" id="codepane"><pre class="code-view" id="codeview"></pre></div>
  </div>
</div>
<script>
  const PANEL_ID = {panel_id};
  const API_BASE = {api_base_json};
  const API_TOKEN = {token_json};
  let SPACE = {sp_json};
  let sandboxUrl = {sandbox_json};
  let activeFile = {file_json};
  let viewMode = 'preview'; // 'preview' | 'code' | 'diff'
  let artifacts = [];
  let loadedSig = "";
  let lastNavSeq = null;
  let closing = false;

  function fileOf(a) {{ return `${{a.name}}.${{a.format}}`; }}
  function esc(s) {{ return String(s).replace(/&/g,'&amp;').replace(/</g,'&lt;').replace(/>/g,'&gt;'); }}

  function collapsePanel(notifyServer) {{
    if (closing) return;
    closing = true;
    if (notifyServer) {{
      try {{ fetch(`${{API_BASE}}/api/panel/close`, {{ method: 'POST', headers: {{ 'X-Omakai-Token': API_TOKEN }}, keepalive: true }}); }} catch (_) {{}}
    }}
    try {{ window.close(); }} catch (_) {{}}
  }}

  function renderMarkdown(md) {{
    const lines = md.replace(/\r/g,'').split('\n');
    let html = '', inList = false, inCode = false, codeBuf = [];
    const closeList = () => {{ if (inList) {{ html += '</ul>'; inList = false; }} }};
    const inline = s => esc(s).replace(/`([^`]+)`/g,'<code>$1</code>').replace(/\*\*([^*]+)\*\*/g,'<strong>$1</strong>');
    for (const line of lines) {{
      if (line.startsWith('```')) {{
        closeList();
        if (inCode) {{ html += `<pre>${{esc(codeBuf.join('\n'))}}</pre>`; codeBuf = []; inCode = false; }}
        else {{ inCode = true; }}
        continue;
      }}
      if (inCode) {{ codeBuf.push(line); continue; }}
      if (line.startsWith('### ')) {{ closeList(); html += `<h3>${{inline(line.slice(4))}}</h3>`; }}
      else if (line.startsWith('## ')) {{ closeList(); html += `<h2>${{inline(line.slice(3))}}</h2>`; }}
      else if (line.startsWith('# ')) {{ closeList(); html += `<h1>${{inline(line.slice(2))}}</h1>`; }}
      else if (/^\s*[-*]\s+\[[xX ]\]\s+/.test(line)) {{
        if (!inList) {{ html += '<ul>'; inList = true; }}
        const done = /^\s*[-*]\s+\[[xX]\]/.test(line);
        const body = line.replace(/^\s*[-*]\s+\[[xX ]\]\s+/, '');
        html += `<li class="${{done ? 'chk-done' : ''}}">${{done ? '☑ ' : '☐ '}}${{inline(body)}}</li>`;
      }} else if (/^\s*[-*]\s+/.test(line)) {{
        if (!inList) {{ html += '<ul>'; inList = true; }}
        html += `<li>${{inline(line.replace(/^\s*[-*]\s+/, ''))}}</li>`;
      }} else if (line.trim() === '') {{ closeList(); }}
      else {{ closeList(); html += `<p>${{inline(line)}}</p>`; }}
    }}
    closeList();
    return `<div class="md">${{html}}</div>`;
  }}

  function renderCsv(text) {{
    const rows = text.trim().split(/\r?\n/).map(r => r.split(','));
    if (!rows.length) return '<p>Empty CSV</p>';
    const head = rows[0].map(c => `<th>${{esc(c.trim())}}</th>`).join('');
    const body = rows.slice(1).map(r => `<tr>${{r.map(c => `<td>${{esc(c.trim())}}</td>`).join('')}}</tr>`).join('');
    return `<div class="csv-wrap"><table class="csv"><thead><tr>${{head}}</tr></thead><tbody>${{body}}</tbody></table></div>`;
  }}

  function highlightJson(text) {{
    try {{ text = JSON.stringify(JSON.parse(text), null, 2); }} catch (_) {{}}
    return esc(text).replace(/("(\\u[a-zA-Z0-9]{{4}}|\\[^u]|[^\\"])*"(\s*:)?|\b(true|false|null)\b|-?\d+(?:\.\d+)?(?:[eE][+-]?\d+)?)/g, m => {{
      if (/^"/.test(m)) return /:$/.test(m) ? `<span class="jk">${{m}}</span>` : `<span class="js">${{m}}</span>`;
      if (/true|false|null/.test(m)) return `<span class="jb">${{m}}</span>`;
      return `<span class="jn">${{m}}</span>`;
    }});
  }}

  function renderDiff(text) {{
    return text.split('\n').map(l => {{
      if (l.startsWith('+ ')) return `<span class="d-add">${{esc(l)}}</span>`;
      if (l.startsWith('- ')) return `<span class="d-del">${{esc(l)}}</span>`;
      if (l.startsWith('---') || l.startsWith('+++')) return `<span class="d-hdr">${{esc(l)}}</span>`;
      return `<span>${{esc(l)}}\n</span>`;
    }}).join('');
  }}

  function showOnly(which) {{
    document.getElementById('frame').style.display = which === 'frame' ? 'block' : 'none';
    document.getElementById('rich').style.display = which === 'rich' ? 'block' : 'none';
    document.getElementById('codepane').style.display = which === 'code' ? 'block' : 'none';
  }}

  function selectFile(fname, force) {{
    activeFile = fname;
    renderTabs();
    document.querySelectorAll('#mode-seg button').forEach(b => b.classList.toggle('active', b.dataset.mode === viewMode));
    const art = artifacts.find(a => fileOf(a) === fname);
    const sig = `${{SPACE}}:${{viewMode}}:${{fname}}@${{art ? `${{art.version}}:${{art.updated_at}}:${{art.bytes}}` : ''}}`;
    if (!force && sig === loadedSig) return;
    loadedSig = sig;
    const rawUrl = `${{API_BASE}}/spaces/${{encodeURIComponent(SPACE)}}/${{encodeURIComponent(fname)}}`;
    if (viewMode === 'diff') {{
      showOnly('code');
      fetch(`${{API_BASE}}/api/diff/${{encodeURIComponent(SPACE)}}/${{encodeURIComponent(fname)}}`, {{ cache: 'no-store' }})
        .then(r => r.text())
        .then(txt => {{ document.getElementById('codeview').innerHTML = renderDiff(txt); }});
      return;
    }}
    if (viewMode === 'code') {{
      showOnly('code');
      fetch(rawUrl, {{ cache: 'no-store' }})
        .then(r => r.text())
        .then(txt => {{
          const el = document.getElementById('codeview');
          if (fname.endsWith('.json')) el.innerHTML = highlightJson(txt);
          else el.textContent = txt;
        }});
      return;
    }}
    // Preview mode: HTML/SVG in cross-origin sandboxed iframe scoped to this Space,
    // Markdown rendered, CSV as table, JSON highlighted.
    if (fname.endsWith('.html') || fname.endsWith('.svg')) {{
      showOnly('frame');
      if (sandboxUrl) {{
        document.getElementById('frame').src = `${{sandboxUrl}}/${{encodeURIComponent(fname)}}`;
      }}
    }} else if (fname.endsWith('.md')) {{
      showOnly('rich');
      fetch(rawUrl, {{ cache: 'no-store' }}).then(r => r.text()).then(txt => {{
        document.getElementById('rich').innerHTML = renderMarkdown(txt);
      }});
    }} else if (fname.endsWith('.csv')) {{
      showOnly('rich');
      fetch(rawUrl, {{ cache: 'no-store' }}).then(r => r.text()).then(txt => {{
        document.getElementById('rich').innerHTML = renderCsv(txt);
      }});
    }} else {{
      showOnly('code');
      fetch(rawUrl, {{ cache: 'no-store' }}).then(r => r.text()).then(txt => {{
        const el = document.getElementById('codeview');
        if (fname.endsWith('.json')) el.innerHTML = highlightJson(txt);
        else el.textContent = txt;
      }});
    }}
  }}

  function renderTabs() {{
    const el = document.getElementById('tabs');
    el.innerHTML = artifacts.map(a => {{
      const f = fileOf(a);
      const cls = f === activeFile ? 'tab active' : 'tab';
      return `<button class="${{cls}}" data-f="${{f}}">${{f}}<span class="ver">v${{a.version}}</span></button>`;
    }}).join('');
    el.querySelectorAll('button').forEach(btn => {{
      btn.addEventListener('click', () => selectFile(btn.dataset.f, true));
    }});
  }}

  function handleShortcut(e) {{
    if (e.defaultPrevented) return;
    const tag = (e.target && e.target.tagName) || '';
    if (tag === 'INPUT' || tag === 'TEXTAREA') return;
    if (e.key === 'Escape' || ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === 'w')) {{
      e.preventDefault();
      collapsePanel(true);
    }}
  }}
  window.addEventListener('keydown', handleShortcut);
  window.addEventListener('beforeunload', () => {{
    try {{ navigator.sendBeacon(`${{API_BASE}}/api/panel/closed?id=${{PANEL_ID}}`); }} catch (_) {{}}
  }});

  document.querySelectorAll('#mode-seg button').forEach(btn => {{
    btn.addEventListener('click', () => {{ viewMode = btn.dataset.mode; if (activeFile) selectFile(activeFile, true); }});
  }});
  document.getElementById('edit-btn').addEventListener('click', () => {{
    if (!activeFile) return;
    fetch(`${{API_BASE}}/api/edit/${{encodeURIComponent(SPACE)}}/${{encodeURIComponent(activeFile)}}`, {{ method: 'POST', headers: {{ 'X-Omakai-Token': API_TOKEN }} }});
  }});
  document.getElementById('collapse-btn').addEventListener('click', () => collapsePanel(true));

  let pendingImage = null; // {{ name, data_base64, mime }}
  const imgBar = document.getElementById('img-bar');
  const imgToggleBtn = document.getElementById('img-toggle-btn');
  const imgFileInput = document.getElementById('img-file');
  const imgThumb = document.getElementById('img-thumb');
  const imgName = document.getElementById('img-name');
  const imgPrompt = document.getElementById('img-prompt');
  const imgSendBtn = document.getElementById('img-send-btn');
  const imgClearBtn = document.getElementById('img-clear-btn');
  const imgReply = document.getElementById('img-reply');

  const MAX_IMAGE_BYTES = 10 * 1024 * 1024;
  function openImageBar() {{
    imgBar.classList.add('open');
    imgToggleBtn.classList.add('active');
  }}
  function loadImageFile(file) {{
    if (!file) return;
    if (file.size > MAX_IMAGE_BYTES) {{
      openImageBar();
      imgReply.classList.add('err');
      imgReply.style.display = 'block';
      imgReply.textContent = `Image is too large (${{(file.size / (1024 * 1024)).toFixed(1)}} MiB; limit is 10 MiB).`;
      imgFileInput.value = '';
      return;
    }}
    const reader = new FileReader();
    reader.onload = () => {{
      const dataUrl = String(reader.result || '');
      pendingImage = {{ name: file.name || 'image', data_base64: dataUrl, mime: file.type || '' }};
      imgThumb.src = dataUrl;
      imgThumb.style.display = 'inline-block';
      imgName.textContent = pendingImage.name;
      imgClearBtn.style.display = 'inline-block';
      if (imgReply.classList.contains('err')) {{
        imgReply.classList.remove('err');
        imgReply.style.display = 'none';
        imgReply.textContent = '';
      }}
      openImageBar();
      imgPrompt.focus();
    }};
    reader.readAsDataURL(file);
  }}
  function clearImage() {{
    pendingImage = null;
    imgFileInput.value = '';
    imgThumb.src = '';
    imgThumb.style.display = 'none';
    imgName.textContent = 'Drop, paste, or choose PNG/JPEG/WebP/GIF';
    imgClearBtn.style.display = 'none';
  }}
  async function sendImageAsk() {{
    const text = imgPrompt.value.trim();
    if (!pendingImage && !text) return;
    imgSendBtn.disabled = true;
    imgReply.classList.remove('err');
    imgReply.style.display = 'block';
    imgReply.textContent = 'Thinking...';
    try {{
      const payload = {{
        text,
        space: SPACE || null,
        images: pendingImage ? [{{ data_base64: pendingImage.data_base64, mime: pendingImage.mime || null }}] : [],
      }};
      const res = await fetch(`${{API_BASE}}/api/ask`, {{
        method: 'POST',
        headers: {{ 'Content-Type': 'application/json', 'X-Omakai-Token': API_TOKEN }},
        body: JSON.stringify(payload),
      }});
      const raw = await res.text();
      let data = null;
      try {{
        data = raw ? JSON.parse(raw) : null;
      }} catch (_) {{}}
      if (!res.ok) {{
        imgReply.classList.add('err');
        imgReply.textContent = (data && data.error) || raw.trim() || `Request failed (${{res.status}})`;
      }} else {{
        imgReply.textContent = (data && data.text) || 'Done.';
      }}
    }} catch (e) {{
      imgReply.classList.add('err');
      imgReply.textContent = `Could not reach Omakai: ${{e}}`;
    }} finally {{
      imgSendBtn.disabled = false;
    }}
  }}
  imgToggleBtn.addEventListener('click', () => {{
    imgBar.classList.toggle('open');
    imgToggleBtn.classList.toggle('active', imgBar.classList.contains('open'));
    if (imgBar.classList.contains('open')) imgPrompt.focus();
  }});
  document.getElementById('img-pick-btn').addEventListener('click', () => imgFileInput.click());
  imgFileInput.addEventListener('change', () => {{ if (imgFileInput.files && imgFileInput.files[0]) loadImageFile(imgFileInput.files[0]); }});
  imgClearBtn.addEventListener('click', clearImage);
  imgSendBtn.addEventListener('click', sendImageAsk);
  imgPrompt.addEventListener('keydown', e => {{ if (e.key === 'Enter') {{ e.preventDefault(); sendImageAsk(); }} }});
  window.addEventListener('dragover', e => {{ e.preventDefault(); }});
  window.addEventListener('drop', e => {{
    const f = e.dataTransfer && e.dataTransfer.files && e.dataTransfer.files[0];
    if (f && f.type && f.type.startsWith('image/')) {{ e.preventDefault(); loadImageFile(f); }}
  }});
  window.addEventListener('paste', e => {{
    const items = e.clipboardData && e.clipboardData.items;
    if (!items) return;
    for (const item of items) {{
      if (item.type && item.type.startsWith('image/')) {{
        const f = item.getAsFile();
        if (f) {{ e.preventDefault(); loadImageFile(f); break; }}
      }}
    }}
  }});

  async function syncPanel() {{
    if (closing) return;
    try {{
      const res = await fetch(`${{API_BASE}}/api/panel/state?id=${{PANEL_ID}}`, {{ cache: 'no-store' }});
      if (!res.ok) return;
      const st = await res.json();
      if (st.should_close) {{
        collapsePanel(false);
        return;
      }}
      if (lastNavSeq === null) {{
        lastNavSeq = st.nav_seq;
      }} else if (st.nav_seq !== lastNavSeq) {{
        lastNavSeq = st.nav_seq;
        if (st.space && st.space !== SPACE) {{
          SPACE = st.space;
          sandboxUrl = "";
          document.getElementById('space-pill').textContent = `◆ ${{SPACE}}`;
          document.title = `Omakai · ${{SPACE}}`;
        }}
        if (st.file) {{
          activeFile = st.file;
          loadedSig = "";
        }}
        try {{
          history.replaceState(null, '', `${{API_BASE}}/view/${{encodeURIComponent(SPACE)}}/${{encodeURIComponent(activeFile)}}`);
        }} catch (_) {{}}
        poll();
      }}
    }} catch (_) {{}}
  }}

  async function poll() {{
    if (closing) return;
    try {{
      const res = await fetch(`${{API_BASE}}/api/spaces/${{encodeURIComponent(SPACE)}}`, {{ cache: 'no-store' }});
      if (!res.ok) return;
      const data = await res.json();
      if (data.sandbox_url) sandboxUrl = data.sandbox_url;
      artifacts = data.artifacts || [];
      if (!activeFile && artifacts.length > 0) {{
        const html = artifacts.find(a => a.format === 'html');
        activeFile = fileOf(html || artifacts[0]);
      }}
      renderTabs();
      if (activeFile) selectFile(activeFile, false);
    }} catch (_) {{}}
  }}
  const voiceBtn = document.getElementById('voice-btn');
  const voiceBar = document.getElementById('voice-bar');
  const voiceFile = document.getElementById('voice-file');
  const voiceUploadBtn = document.getElementById('voice-upload-btn');
  const voiceRecBtn = document.getElementById('voice-rec-btn');
  const voiceText = document.getElementById('voice-text');
  const voiceSendBtn = document.getElementById('voice-send-btn');
  const voiceStatus = document.getElementById('voice-status');
  const voiceReply = document.getElementById('voice-reply');
  let voiceSession = null;
  let mediaRec = null;
  let recChunks = [];

  function setVoiceStatus(msg, cls) {{
    voiceStatus.textContent = msg;
    voiceStatus.className = 'voice-status' + (cls ? ' ' + cls : '');
  }}

  async function transcribeBlob(blob, filename) {{
    setVoiceStatus('Transcribing voice note...', '');
    voiceReply.classList.remove('show');
    try {{
      const qs = filename ? `?filename=${{encodeURIComponent(filename)}}` : '';
      const res = await fetch(`${{API_BASE}}/api/transcribe${{qs}}`, {{
        method: 'POST',
        headers: {{
          'X-Omakai-Token': API_TOKEN,
          'Content-Type': blob.type || 'application/octet-stream',
        }},
        body: blob,
      }});
      const data = await res.json();
      if (!res.ok) {{
        setVoiceStatus(data.error || 'Transcription failed', 'err');
        return;
      }}
      voiceText.value = `[Voice note] ${{data.text}}`;
      setVoiceStatus('Transcribed', 'ok');
    }} catch (e) {{
      setVoiceStatus('Could not reach Omakai transcriber', 'err');
    }}
  }}

  async function askFromVoice() {{
    const text = voiceText.value.trim();
    if (!text) return;
    setVoiceStatus('Asking Omakai...', '');
    try {{
      const res = await fetch(`${{API_BASE}}/api/ask`, {{
        method: 'POST',
        headers: {{
          'X-Omakai-Token': API_TOKEN,
          'Content-Type': 'application/json',
        }},
        body: JSON.stringify({{ text, session: voiceSession, space: SPACE || null }}),
      }});
      const data = await res.json();
      if (!res.ok) {{
        setVoiceStatus(data.error || 'Request failed', 'err');
        return;
      }}
      if (data.session) voiceSession = data.session;
      voiceReply.textContent = data.text || '(no reply)';
      voiceReply.classList.add('show');
      setVoiceStatus('Answered', 'ok');
    }} catch (e) {{
      setVoiceStatus('Could not reach Omakai', 'err');
    }}
  }}

  voiceBtn.onclick = () => {{
    const open = voiceBar.classList.toggle('open');
    voiceBtn.classList.toggle('active', open);
    if (open) voiceText.focus();
  }};
  voiceUploadBtn.onclick = () => voiceFile.click();
  voiceFile.onchange = () => {{
    const f = voiceFile.files && voiceFile.files[0];
    if (f) transcribeBlob(f, f.name);
    voiceFile.value = '';
  }};
  voiceSendBtn.onclick = () => askFromVoice();
  voiceText.addEventListener('keydown', e => {{ if (e.key === 'Enter') askFromVoice(); }});
  voiceBar.addEventListener('dragover', e => {{ e.preventDefault(); }});
  voiceBar.addEventListener('drop', e => {{
    e.preventDefault();
    const f = e.dataTransfer && e.dataTransfer.files && e.dataTransfer.files[0];
    if (f) transcribeBlob(f, f.name);
  }});
  voiceRecBtn.onclick = async () => {{
    if (mediaRec && mediaRec.state === 'recording') {{
      mediaRec.stop();
      voiceRecBtn.textContent = 'Record';
      return;
    }}
    if (!navigator.mediaDevices || !navigator.mediaDevices.getUserMedia) {{
      setVoiceStatus('Microphone recording unavailable here; upload an audio file instead.', 'err');
      return;
    }}
    try {{
      const stream = await navigator.mediaDevices.getUserMedia({{ audio: true }});
      recChunks = [];
      mediaRec = new MediaRecorder(stream);
      mediaRec.ondataavailable = e => {{ if (e.data.size > 0) recChunks.push(e.data); }};
      mediaRec.onstop = () => {{
        stream.getTracks().forEach(t => t.stop());
        const blob = new Blob(recChunks, {{ type: mediaRec.mimeType || 'audio/webm' }});
        transcribeBlob(blob, 'recording.webm');
      }};
      mediaRec.start();
      voiceRecBtn.textContent = 'Stop';
      setVoiceStatus('Recording...', '');
    }} catch (e) {{
      setVoiceStatus('Microphone permission denied; upload an audio file instead.', 'err');
    }}
  }};

  syncPanel();
  poll();
  setInterval(syncPanel, 450);
  setInterval(poll, 750);
</script>
</body>
</html>"#
    )
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}
