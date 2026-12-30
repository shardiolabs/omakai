//! Chrome DevTools Protocol client: target discovery, optional local browser launch,
//! and per-command WebSocket RPC.

use crate::ws::{WsStream, is_loopback_host};
use anyhow::{Context, Result, anyhow, bail};
use omakai_core::config::{BrowserConfig, BrowserShareMode};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::{BTreeSet, HashMap};
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::{Arc, Weak};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;
use tokio::sync::{Mutex, Notify};
use tokio_util::sync::CancellationToken;

/// Returned when another conversation currently holds active ownership or control of Omakai's managed browser.
pub(crate) const BROWSER_BUSY_MSG: &str =
    "The managed browser is currently in use by another conversation. Wait for that task to finish before using browser tools here.";

pub(crate) fn is_non_channel_owner(owner: &str) -> bool {
    matches!(
        owner,
        crate::DESKTOP_BROWSER_OWNER | crate::TRIGGER_BROWSER_OWNER | crate::DEFAULT_BROWSER_OWNER
    )
}

struct RunningOwner {
    /// `(registration_seq, cancel_token, from_channel_turn_started)`
    tokens: Vec<(u64, CancellationToken, bool)>,
    may_control: bool,
}

#[derive(Default)]
struct CdpOwnership {
    running_turns: HashMap<String, RunningOwner>,
    next_turn_seq: u64,
    cdp_owner: Option<String>,
    last_cdp_owner: Option<String>,
    viewer_owner: Option<String>,
    in_flight_tools: HashMap<String, usize>,
    claim_gen: u64,
}

impl CdpOwnership {
    fn has_alive_turn(&self, owner: &str) -> bool {
        self.running_turns
            .get(owner)
            .is_some_and(|r| r.tokens.iter().any(|(_, c, _)| !c.is_cancelled()))
    }

    fn active_turn_for(&self, owner: &str) -> Option<(CancellationToken, bool)> {
        let entry = self.running_turns.get(owner)?;
        let preferred = entry
            .tokens
            .iter()
            .rev()
            .find(|(_, c, from_turn_started)| *from_turn_started && !c.is_cancelled())
            .or_else(|| entry.tokens.iter().rev().find(|(_, c, _)| !c.is_cancelled()))?;
        Some((preferred.1.clone(), entry.may_control))
    }

    fn is_busy_for_inner(&self, owner: &str) -> bool {
        self.in_flight_tools.iter().any(|(k, &n)| k != owner && n > 0)
            || self
                .cdp_owner
                .as_deref()
                .is_some_and(|other| other != owner && self.has_alive_turn(other))
            || self
                .viewer_owner
                .as_deref()
                .is_some_and(|other| other != owner && self.has_alive_turn(other))
    }
}

/// RAII guard unregistering an active running turn from [`CdpClient`] when dropped.
pub struct BrowserTurnGuard {
    cdp: Arc<CdpClient>,
    owner: String,
    seq: u64,
}

impl Drop for BrowserTurnGuard {
    fn drop(&mut self) {
        self.cdp.unregister_turn_seq(&self.owner, self.seq);
    }
}

struct InFlightToolGuard<'a> {
    cdp: &'a CdpClient,
    owner: String,
}

impl Drop for InFlightToolGuard<'_> {
    fn drop(&mut self) {
        let mut ownership = self.cdp.ownership.lock().unwrap_or_else(|p| p.into_inner());
        let remove = match ownership.in_flight_tools.get_mut(&self.owner) {
            Some(count) => {
                *count = count.saturating_sub(1);
                *count == 0
            }
            None => false,
        };
        if remove {
            ownership.in_flight_tools.remove(&self.owner);
        }
    }
}

/// Exclusive per-tool-call lease proving the calling conversation owns the managed browser
/// and holding the shared `driving` lock against concurrent viewer takeover.
pub struct BrowserToolLease<'a> {
    _in_flight: InFlightToolGuard<'a>,
    _driving: tokio::sync::RwLockReadGuard<'a, ()>,
}

const LAUNCH_WAIT: Duration = Duration::from_secs(8);
const BROWSER_CANDIDATES: &[&str] = &[
    "chromium",
    "google-chrome-stable",
    "google-chrome",
    "brave",
    "brave-browser",
    "vivaldi",
    "microsoft-edge",
];

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct TargetInfo {
    pub(crate) id: String,
    #[serde(default, rename = "type")]
    pub(crate) kind: String,
    #[serde(default)]
    pub(crate) title: String,
    #[serde(default)]
    pub(crate) url: String,
    #[serde(default, rename = "webSocketDebuggerUrl")]
    pub(crate) ws_url: Option<String>,
}

/// Validate a URL that the model wants to open in the browser.
/// Only `https://`, `http://`, and `about:blank` are allowed; `file://`, `javascript:`,
/// `data:`, `chrome://`, embedded credentials (`user@host`), etc. are refused.
pub fn validate_navigation_url(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        bail!("the URL is empty");
    }
    if trimmed.eq_ignore_ascii_case("about:blank") {
        return Ok("about:blank".into());
    }
    let parsed = reqwest::Url::parse(trimmed).with_context(|| format!("`{trimmed}` is not a valid URL"))?;
    match parsed.scheme() {
        "https" | "http" => {
            if parsed.host_str().is_none() {
                bail!("`{trimmed}` has no host");
            }
            if !parsed.username().is_empty() || parsed.password().is_some() {
                bail!("blocked: URLs with embedded credentials (user@host) are not allowed in browser navigation");
            }
            Ok(parsed.to_string())
        }
        scheme => bail!(
            "blocked: `{scheme}://` URLs are not allowed in browser navigation. Only http://, https://, and about:blank are allowed"
        ),
    }
}

/// Said when a page was opened, redirected or moved onto the DevTools endpoint after the
/// check before navigating had passed.
pub(crate) const DEVTOOLS_PAGE_BLOCKED: &str =
    "Blocked: the page is on the browser's own DevTools address, which Omakai does not read or control.";

/// Said when a page is on an origin listed in `[browser] blocked_origins` or any channel's
/// `mini_app_origins`.
pub(crate) const BLOCKED_ORIGIN_PAGE_MSG: &str =
    "Blocked: the page is on a protected origin in [browser] blocked_origins (or channel mini_app_origins), which Omakai does not read or control.";

/// Parse and canonicalize an exact `http://` or `https://` origin (`scheme://lowercase_host[:port]`,
/// omitting default ports 80/443 and trailing DNS dots), rejecting wildcards, credentials, paths, queries, and fragments.
pub fn parse_blocked_origin(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        bail!("blocked origin cannot be empty");
    }
    if trimmed.contains('*')
        || trimmed.contains('\\')
        || trimmed.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        bail!("blocked origin `{trimmed}` must be an exact origin without wildcards, backslashes, or whitespace");
    }
    let Some((_, rest)) = trimmed.split_once("://") else {
        bail!("blocked origin `{trimmed}` must start with https:// or http://");
    };
    if rest.is_empty() || rest.contains(['/', '?', '#', '@']) {
        bail!(
            "blocked origin `{trimmed}` must be scheme + host (+ optional port) only, without a path, query, fragment, or credentials"
        );
    }
    let parsed = reqwest::Url::parse(trimmed).with_context(|| format!("`{trimmed}` is not a valid URL"))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        bail!("blocked origin `{trimmed}` must use https:// or http://");
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        bail!("blocked origin `{trimmed}` must not contain embedded credentials");
    }
    let Some(host) = parsed.host_str() else {
        bail!("blocked origin `{trimmed}` has no host");
    };
    let host_lower = host.trim_end_matches('.').to_ascii_lowercase();
    if host_lower.is_empty() {
        bail!("blocked origin `{trimmed}` has no host");
    }
    let default_port = if parsed.scheme() == "https" { 443 } else { 80 };
    Ok(match parsed.port() {
        Some(port) if port != default_port => format!("{}://{host_lower}:{port}", parsed.scheme()),
        _ => format!("{}://{host_lower}", parsed.scheme()),
    })
}

/// Canonical `http(s)://lowercase_host[:non_default_port]` origin of any web URL,
/// normalizing trailing DNS dots on hostnames (`admin.example.com.` -> `admin.example.com`).
pub(crate) fn canonical_web_origin(url: &str) -> Option<String> {
    let parsed = reqwest::Url::parse(url.trim()).ok()?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return None;
    }
    let host = parsed.host_str()?.trim_end_matches('.').to_ascii_lowercase();
    if host.is_empty() {
        return None;
    }
    let default_port = if parsed.scheme() == "https" { 443 } else { 80 };
    Some(match parsed.port() {
        Some(port) if port != default_port => format!("{}://{host}:{port}", parsed.scheme()),
        _ => format!("{}://{host}", parsed.scheme()),
    })
}

/// True for every host spelling a browser resolves to this machine without asking DNS:
/// loopback and unspecified addresses (also IPv4-mapped IPv6) and the `localhost` names.
/// The URL parser has already turned decimal, hex, octal and short IPv4 forms into dotted quads.
fn is_this_machine_host(host: &str) -> bool {
    let bare = host.strip_prefix('[').and_then(|s| s.strip_suffix(']')).unwrap_or(host);
    match bare.parse::<std::net::IpAddr>() {
        Ok(std::net::IpAddr::V4(ip)) => ip.is_loopback() || ip.is_unspecified(),
        Ok(std::net::IpAddr::V6(ip)) => {
            ip.is_loopback()
                || ip.is_unspecified()
                || ip.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback() || v4.is_unspecified())
        }
        Err(_) => {
            // Browsers resolve `localhost` and every name under it to loopback, with or
            // without the trailing root dot.
            let name = bare.trim_end_matches('.').to_ascii_lowercase();
            name == "localhost" || name.ends_with(".localhost")
        }
    }
}

/// The one place that decides whether `url` is the browser's own DevTools (CDP) endpoint.
/// A page there lists every tab's debugger address and can open or close tabs, outside
/// the approval path. Used before navigating and again on the URL a tab really ends up on.
///
/// The port must be the CDP port; the host must be this machine under any spelling, or
/// the host `cdp_url` names (which matters for a remote endpoint).
pub(crate) fn is_devtools_endpoint(url: &str, cdp_url: &str) -> bool {
    let (Ok(page), Ok(cdp)) = (reqwest::Url::parse(url.trim()), reqwest::Url::parse(cdp_url.trim())) else {
        return false;
    };
    // Only these schemes get their host normalised by the parser and can reach an HTTP endpoint.
    if !matches!(page.scheme(), "http" | "https" | "ws" | "wss") {
        return false;
    }
    let cdp_port = cdp.port_or_known_default().unwrap_or(9222);
    if page.port_or_known_default() != Some(cdp_port) {
        return false;
    }
    let Some(host) = page.host_str() else { return false };
    is_this_machine_host(host) || cdp.host_str().is_some_and(|cdp_host| host.eq_ignore_ascii_case(cdp_host))
}

/// Validate a navigation URL and also block navigating to the browser's own DevTools endpoint.
pub(crate) fn validate_navigation_url_for_cdp(raw: &str, cdp_url: &str) -> Result<String> {
    let valid = validate_navigation_url(raw)?;
    if is_devtools_endpoint(&valid, cdp_url) {
        bail!(
            "blocked: that address is the browser's own DevTools endpoint, which Omakai does not open. Use a different address."
        );
    }
    Ok(valid)
}

/// Validate the configured CDP HTTP URL. Loopback-only unless `allow_remote` is true.
pub(crate) fn validate_cdp_url(raw: &str, allow_remote: bool) -> Result<reqwest::Url> {
    let parsed = reqwest::Url::parse(raw.trim()).with_context(|| format!("invalid [browser] cdp_url `{raw}`"))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        bail!("[browser] cdp_url must use http:// or https://, got `{raw}`");
    }
    let host = parsed.host_str().ok_or_else(|| anyhow!("[browser] cdp_url `{raw}` has no host"))?;
    if !allow_remote && !is_loopback_host(host) {
        bail!(
            "[browser] cdp_url `{raw}` points off this machine; set `allow_remote = true` under [browser] in config.toml if you really want a remote DevTools endpoint"
        );
    }
    Ok(parsed)
}

/// Snapshot metadata cached per tab and element ref so approval summaries describe the exact
/// control, `site_of_element` authorizes against the full security fingerprint, and click/type
/// calls verify the live DOM still matches every security-relevant property before acting.
#[derive(Debug, Clone)]
pub(crate) struct CachedRef {
    pub(crate) tag: String,
    /// Normalized lowercase input type when `tag == "input"`, empty otherwise.
    pub(crate) input_type: String,
    pub(crate) kind: String,
    pub(crate) label: String,
    pub(crate) href: String,
    /// A field that takes a secret, or anything in a form that has one.
    pub(crate) guarded: bool,
    /// Where the element's form is sent (`formaction` on submitters, else `form.action`);
    /// empty when it has no form or the form names no address.
    pub(crate) action: String,
}

#[derive(Debug, Clone)]
pub(crate) struct CachedSnapshot {
    pub(crate) url: String,
    pub(crate) refs: HashMap<u64, CachedRef>,
}

pub(crate) struct CdpClient {
    config: BrowserConfig,
    http: Result<reqwest::Client, String>,
    profile_dir: PathBuf,
    configured_blocked_origins: BTreeSet<String>,
    blocked_origins_error: Option<String>,
    extra_blocked_origins: std::sync::RwLock<BTreeSet<String>>,
    active_target: std::sync::Mutex<Option<String>>,
    /// Snapshot cache keyed per tab id so inspecting another tab never clobbers the active tab.
    snapshot_cache: std::sync::Mutex<HashMap<String, CachedSnapshot>>,
    /// Managed browser child held in a synchronous mutex (never held across `.await`) so
    /// synchronous `Tool::risk` calls can immediately poll `try_wait()` for process liveness.
    managed_child: std::sync::Mutex<Option<tokio::process::Child>>,
    launch_lock: Mutex<()>,
    next_id: AtomicU64,
    /// The number of the takeover that has the browser for the person in the live viewer,
    /// or 0 while the agent has it; tool calls wait while it is not 0. A number, not a flag:
    /// a takeover that gives up or ends must not give back one that began after it.
    takeover: AtomicU64,
    next_takeover: AtomicU64,
    takeover_notify: Notify,
    /// Held (shared) by every running tool call, so a takeover can wait for them.
    driving: tokio::sync::RwLock<()>,
    /// Unified conversation ownership and running-turn registry shared across `browser__*`
    /// tools and `LiveServer` (leaf mutex — never held across `.await` or nested locks).
    ownership: std::sync::Mutex<CdpOwnership>,
    /// Set whenever ownership transitions from `Some(prev)` to a different conversation (or a
    /// session ends), forcing `flush_pending_owner_reset` to reset managed tabs to `about:blank`
    /// before the next tool runs or `frame_pump` captures a frame.
    needs_owner_reset: AtomicBool,
    reset_lock: Mutex<()>,
    live_observer: std::sync::Mutex<Option<Weak<crate::live::Shared>>>,
}

impl CdpClient {
    pub(crate) fn new(config: BrowserConfig, profile_dir: PathBuf) -> Self {
        let http = reqwest::Client::builder()
            .no_proxy()
            .connect_timeout(Duration::from_secs(3))
            .timeout(Duration::from_secs(config.timeout_secs.clamp(5, 120)))
            .build()
            .map_err(|e| e.to_string());
        let mut configured_blocked_origins = BTreeSet::new();
        let mut blocked_origins_error = None;
        for raw in &config.blocked_origins {
            match parse_blocked_origin(raw) {
                Ok(canonical) => {
                    configured_blocked_origins.insert(canonical);
                }
                Err(e) => {
                    blocked_origins_error = Some(format!("invalid [browser] blocked_origins entry `{raw}`: {e:#}"));
                    break;
                }
            }
        }
        Self {
            config,
            http,
            profile_dir,
            configured_blocked_origins,
            blocked_origins_error,
            extra_blocked_origins: std::sync::RwLock::new(BTreeSet::new()),
            active_target: std::sync::Mutex::new(None),
            snapshot_cache: std::sync::Mutex::new(HashMap::new()),
            managed_child: std::sync::Mutex::new(None),
            launch_lock: Mutex::new(()),
            next_id: AtomicU64::new(1),
            takeover: AtomicU64::new(0),
            next_takeover: AtomicU64::new(1),
            takeover_notify: Notify::new(),
            driving: tokio::sync::RwLock::new(()),
            ownership: std::sync::Mutex::new(CdpOwnership::default()),
            needs_owner_reset: AtomicBool::new(false),
            reset_lock: Mutex::new(()),
            live_observer: std::sync::Mutex::new(None),
        }
    }

    pub(crate) fn attach_live(&self, live: Weak<crate::live::Shared>) {
        *self.live_observer.lock().unwrap_or_else(|p| p.into_inner()) = Some(live);
    }

    fn live_shared(&self) -> Option<Arc<crate::live::Shared>> {
        self.live_observer
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
            .and_then(Weak::upgrade)
    }

    pub(crate) fn register_turn(self: &Arc<Self>, owner: &str, cancel: CancellationToken) -> BrowserTurnGuard {
        let mut ownership = self.ownership.lock().unwrap_or_else(|p| p.into_inner());
        ownership.next_turn_seq = ownership.next_turn_seq.saturating_add(1);
        let seq = ownership.next_turn_seq;
        let entry = ownership
            .running_turns
            .entry(owner.to_string())
            .or_insert_with(|| RunningOwner { tokens: Vec::new(), may_control: true });
        entry.tokens.retain(|(_, c, _)| !c.is_cancelled());
        entry.tokens.push((seq, cancel, false));
        BrowserTurnGuard { cdp: self.clone(), owner: owner.to_string(), seq }
    }

    fn unregister_turn_seq(&self, owner: &str, seq: u64) {
        let mut ownership = self.ownership.lock().unwrap_or_else(|p| p.into_inner());
        let empty = match ownership.running_turns.get_mut(owner) {
            Some(entry) => {
                entry.tokens.retain(|(s, c, _)| *s != seq && !c.is_cancelled());
                entry.tokens.is_empty()
            }
            None => false,
        };
        if empty {
            ownership.running_turns.remove(owner);
        }
    }

    pub(crate) fn record_turn_started(&self, owner: &str, cancel: CancellationToken, may_control: bool) {
        let mut ownership = self.ownership.lock().unwrap_or_else(|p| p.into_inner());
        ownership.next_turn_seq = ownership.next_turn_seq.saturating_add(1);
        let seq = ownership.next_turn_seq;
        let entry = ownership
            .running_turns
            .entry(owner.to_string())
            .or_insert_with(|| RunningOwner { tokens: Vec::new(), may_control });
        entry.may_control = may_control;
        entry.tokens.retain(|(_, c, from_turn_started)| !*from_turn_started && !c.is_cancelled());
        entry.tokens.push((seq, cancel, true));
    }

    /// Remove `from_turn_started` token(s) for `owner`, returning `true` if any removed token
    /// had been cancelled before finishing.
    pub(crate) fn record_turn_ended(&self, owner: &str) -> bool {
        let mut ownership = self.ownership.lock().unwrap_or_else(|p| p.into_inner());
        let mut was_cancelled = false;
        let empty = match ownership.running_turns.get_mut(owner) {
            Some(entry) => {
                entry.tokens.retain(|(_, c, from_turn_started)| {
                    if *from_turn_started {
                        if c.is_cancelled() {
                            was_cancelled = true;
                        }
                        false
                    } else {
                        !c.is_cancelled()
                    }
                });
                entry.tokens.is_empty()
            }
            None => false,
        };
        if empty {
            ownership.running_turns.remove(owner);
        }
        was_cancelled
    }

    pub(crate) fn record_session_ended(&self, owner: &str) {
        let mut ownership = self.ownership.lock().unwrap_or_else(|p| p.into_inner());
        if ownership.viewer_owner.as_deref() == Some(owner) {
            ownership.viewer_owner = None;
        }
        if ownership.cdp_owner.as_deref() == Some(owner) {
            ownership.cdp_owner = None;
        }
        let empty = match ownership.running_turns.get_mut(owner) {
            Some(entry) => {
                entry.tokens.retain(|(_, c, from_turn_started)| !*from_turn_started && !c.is_cancelled());
                entry.tokens.is_empty()
            }
            None => false,
        };
        if empty {
            ownership.running_turns.remove(owner);
        }
        if ownership.last_cdp_owner.as_deref() == Some(owner) {
            self.needs_owner_reset.store(true, Ordering::SeqCst);
        }
    }

    pub(crate) fn clear_ownership(&self) {
        let mut ownership = self.ownership.lock().unwrap_or_else(|p| p.into_inner());
        *ownership = CdpOwnership::default();
    }

    pub(crate) fn active_cancel_for(&self, owner: &str) -> Option<CancellationToken> {
        self.ownership
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .active_turn_for(owner)
            .map(|(c, _)| c)
    }

    pub(crate) fn is_controlled_by_other(&self, owner: &str) -> bool {
        self.live_shared().is_some_and(|live| live.is_controlled_by_other(owner))
    }

    fn has_other_running_live_turn(&self, owner: &str) -> bool {
        self.live_shared().is_some_and(|live| live.has_other_running_live_turn(owner))
    }

    pub(crate) fn is_busy_for_owner(&self, owner: &str) -> bool {
        if self.is_controlled_by_other(owner) || self.has_other_running_live_turn(owner) {
            return true;
        }
        self.ownership.lock().unwrap_or_else(|p| p.into_inner()).is_busy_for_inner(owner)
    }

    pub(crate) fn check_not_busy_for_current_turn(&self) -> Result<()> {
        if self.is_busy_for_owner(&crate::current_turn_owner()) {
            bail!("{BROWSER_BUSY_MSG}");
        }
        Ok(())
    }

    pub(crate) fn try_claim_for_viewer(&self, owner: &str) -> std::result::Result<(u64, Option<(CancellationToken, bool)>), ()> {
        if self.is_controlled_by_other(owner) || self.has_other_running_live_turn(owner) {
            return Err(());
        }
        let (claim_gen, active_turn, switched) = {
            let mut ownership = self.ownership.lock().unwrap_or_else(|p| p.into_inner());
            if ownership.is_busy_for_inner(owner) {
                return Err(());
            }
            let switched = ownership.last_cdp_owner.as_deref().is_some_and(|prev| prev != owner);
            let changed = ownership.cdp_owner.as_deref() != Some(owner)
                || ownership.viewer_owner.as_deref() != Some(owner)
                || switched;
            ownership.cdp_owner = Some(owner.to_string());
            ownership.last_cdp_owner = Some(owner.to_string());
            ownership.viewer_owner = Some(owner.to_string());
            if changed {
                ownership.claim_gen = ownership.claim_gen.saturating_add(1);
            }
            if switched {
                self.needs_owner_reset.store(true, Ordering::SeqCst);
            }
            (ownership.claim_gen, ownership.active_turn_for(owner), switched)
        };
        if switched {
            self.clear_snapshots();
            self.set_active_id(None);
        }
        Ok((claim_gen, active_turn))
    }

    pub(crate) fn try_claim_for_running_viewer(&self, owner: &str) -> std::result::Result<(u64, (CancellationToken, bool)), ()> {
        if self.is_controlled_by_other(owner) || self.has_other_running_live_turn(owner) {
            return Err(());
        }
        let (claim_gen, active_turn, switched) = {
            let mut ownership = self.ownership.lock().unwrap_or_else(|p| p.into_inner());
            let Some(active_turn) = ownership.active_turn_for(owner) else {
                return Err(());
            };
            if ownership.is_busy_for_inner(owner) {
                return Err(());
            }
            let switched = ownership.last_cdp_owner.as_deref().is_some_and(|prev| prev != owner);
            let changed = ownership.cdp_owner.as_deref() != Some(owner)
                || ownership.viewer_owner.as_deref() != Some(owner)
                || switched;
            ownership.cdp_owner = Some(owner.to_string());
            ownership.last_cdp_owner = Some(owner.to_string());
            ownership.viewer_owner = Some(owner.to_string());
            if changed {
                ownership.claim_gen = ownership.claim_gen.saturating_add(1);
            }
            if switched {
                self.needs_owner_reset.store(true, Ordering::SeqCst);
            }
            (ownership.claim_gen, active_turn, switched)
        };
        if switched {
            self.clear_snapshots();
            self.set_active_id(None);
        }
        Ok((claim_gen, active_turn))
    }

    pub(crate) fn try_claim_for_non_channel(&self, owner: &str) -> std::result::Result<u64, ()> {
        if self.is_controlled_by_other(owner) || self.has_other_running_live_turn(owner) {
            return Err(());
        }
        let (claim_gen, switched) = {
            let mut ownership = self.ownership.lock().unwrap_or_else(|p| p.into_inner());
            if ownership.is_busy_for_inner(owner) {
                return Err(());
            }
            let switched = ownership.last_cdp_owner.as_deref().is_some_and(|prev| prev != owner);
            let changed = ownership.cdp_owner.as_deref() != Some(owner)
                || ownership.viewer_owner.is_some()
                || switched;
            ownership.cdp_owner = Some(owner.to_string());
            ownership.last_cdp_owner = Some(owner.to_string());
            ownership.viewer_owner = None;
            if changed {
                ownership.claim_gen = ownership.claim_gen.saturating_add(1);
            }
            if switched {
                self.needs_owner_reset.store(true, Ordering::SeqCst);
            }
            (ownership.claim_gen, switched)
        };
        if switched {
            self.clear_snapshots();
            self.set_active_id(None);
        }
        Ok(claim_gen)
    }

    pub(crate) fn has_pending_owner_reset(&self) -> bool {
        self.needs_owner_reset.load(Ordering::Acquire)
    }

    pub(crate) fn current_owner_and_gen(&self) -> (Option<String>, u64) {
        let ownership = self.ownership.lock().unwrap_or_else(|p| p.into_inner());
        (ownership.cdp_owner.clone(), ownership.claim_gen)
    }

    pub(crate) fn undisturbed_viewer_owner(
        &self,
        owner: &str,
    ) -> Option<(u64, Option<(CancellationToken, bool)>)> {
        if is_non_channel_owner(owner)
            || self.has_pending_owner_reset()
            || self.is_controlled_by_other(owner)
            || self.has_other_running_live_turn(owner)
        {
            return None;
        }
        let ownership = self.ownership.lock().unwrap_or_else(|p| p.into_inner());
        if ownership.is_busy_for_inner(owner) {
            return None;
        }
        if ownership.cdp_owner.as_deref() != Some(owner)
            || ownership.last_cdp_owner.as_deref() != Some(owner)
            || ownership.viewer_owner.as_deref() != Some(owner)
        {
            return None;
        }
        Some((ownership.claim_gen, ownership.active_turn_for(owner)))
    }

    pub(crate) async fn flush_pending_owner_reset(&self, cancel: &CancellationToken) -> Result<()> {
        if !self.needs_owner_reset.load(Ordering::Acquire) {
            return Ok(());
        }
        let _guard = tokio::select! {
            _ = cancel.cancelled() => bail!("Stopped: the user cancelled."),
            g = self.reset_lock.lock() => g,
        };
        if !self.needs_owner_reset.load(Ordering::Acquire) {
            return Ok(());
        }
        self.clear_snapshots();
        self.set_active_id(None);
        if self.uses_external_browser() {
            self.needs_owner_reset.store(false, Ordering::Release);
            return Ok(());
        }
        let base = self.base_url()?;
        if !self.is_managed_alive()
            && !self.is_cdp_reachable(&base).await
            && !self.has_reachable_pages(&base).await
        {
            self.needs_owner_reset.store(false, Ordering::Release);
            return Ok(());
        }
        self.reset_managed_tabs_to_blank(cancel).await?;
        self.needs_owner_reset.store(false, Ordering::Release);
        Ok(())
    }

    async fn reset_managed_tabs_to_blank(&self, cancel: &CancellationToken) -> Result<()> {
        let base = self.base_url()?;
        if !self.is_cdp_reachable(&base).await {
            self.clear_snapshots();
            self.set_active_id(None);
            if self.is_managed_alive()
                && (self.terminate_managed_browser().await.is_err() || self.is_managed_alive())
            {
                bail!("managed browser did not respond to reset during conversation handoff");
            }
            if self.is_cdp_reachable(&base).await || self.has_reachable_pages(&base).await {
                bail!("managed browser did not respond to reset during conversation handoff");
            }
            return Ok(());
        }
        let pages = self.fetch_pages(false, cancel).await?;
        if pages.is_empty() {
            self.clear_snapshots();
            self.set_active_id(None);
            return Ok(());
        }
        let endpoint = format!("{base}/json/new?{}", percent_encode("about:blank"));
        let http = self.http()?;
        let opened = match http.put(&endpoint).send().await {
            Ok(r) if r.status().is_success() => Some(r),
            _ => http.get(&endpoint).send().await.ok().filter(|r| r.status().is_success()),
        };
        let is_blank_url = |url: &str| {
            let trimmed = url.trim();
            trimmed.is_empty() || trimmed.eq_ignore_ascii_case("about:blank")
        };
        let mut opened_fresh_id: Option<String> = None;
        let mut all_closes_accepted = true;
        let (old_ids, candidate_active_id, nav_ok) = if let Some(resp) = opened
            && let Ok(fresh) = resp.json::<TargetInfo>().await
            && !pages.iter().any(|old| old.id == fresh.id)
        {
            opened_fresh_id = Some(fresh.id.clone());
            let mut closed_ids = Vec::with_capacity(pages.len());
            for old in &pages {
                closed_ids.push(old.id.clone());
                if let Err(err) = self.close_tab(&old.id, cancel).await {
                    all_closes_accepted = false;
                    tracing::debug!(tab_id = %old.id, "failed closing tab during handoff reset: {err:#}");
                }
            }
            (closed_ids, Some(fresh.id), true)
        } else {
            let keep = &pages[0];
            let mut closed_ids = Vec::with_capacity(pages.len().saturating_sub(1));
            for extra in pages.iter().skip(1) {
                closed_ids.push(extra.id.clone());
                if let Err(err) = self.close_tab(&extra.id, cancel).await {
                    all_closes_accepted = false;
                    tracing::debug!(tab_id = %extra.id, "failed closing extra tab during handoff reset: {err:#}");
                }
            }
            let mut nav_ok = self
                .send_cdp(keep, "Page.navigate", json!({ "url": "about:blank" }), cancel)
                .await
                .is_ok();
            if nav_ok {
                nav_ok = self
                    .send_cdp(keep, "Page.resetNavigationHistory", json!({}), cancel)
                    .await
                    .is_ok();
            }
            if nav_ok {
                nav_ok = self
                    .send_cdp(keep, "Page.getNavigationHistory", json!({}), cancel)
                    .await
                    .ok()
                    .and_then(|res| res.get("entries").and_then(Value::as_array).cloned())
                    .is_some_and(|entries| {
                        !entries.is_empty()
                            && entries.len() <= 1
                            && entries.iter().all(|e| {
                                e.get("url")
                                    .and_then(Value::as_str)
                                    .is_some_and(is_blank_url)
                            })
                    });
            }
            (closed_ids, Some(keep.id.clone()), nav_ok)
        };

        // Chromium's `/json/close/<id>` returns `200 "Target is closing"` asynchronously while
        // running `unload` handlers (typically 4–300 ms). Poll briefly when every close call was
        // accepted so normal handoffs never terminate a healthy managed browser prematurely.
        let poll_deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        let remaining = loop {
            let rem = match self.fetch_pages(false, cancel).await {
                Ok(rem) => rem,
                Err(err) => {
                    if let Some(ref fresh_id) = opened_fresh_id {
                        let _ = self.close_tab(fresh_id, cancel).await;
                    }
                    self.clear_snapshots();
                    self.set_active_id(None);
                    let terminated = self.terminate_managed_browser().await.unwrap_or(false);
                    if !terminated
                        || self.is_managed_alive()
                        || self.is_cdp_reachable(&base).await
                        || self.has_reachable_pages(&base).await
                    {
                        return Err(err.context(
                            "failed to close previous conversation's browser tab during handoff",
                        ));
                    }
                    return Ok(());
                }
            };
            let reset_verified = nav_ok
                && !rem.iter().any(|t| old_ids.iter().any(|old_id| old_id == &t.id))
                && rem.len() <= 1
                && rem.first().is_none_or(|t| is_blank_url(&t.url));
            if reset_verified {
                self.clear_snapshots();
                let active = rem.first().map(|t| t.id.clone()).or(candidate_active_id);
                if let Some(ref id) = active {
                    self.replace_tab_url(id, "about:blank");
                }
                self.set_active_id(active);
                return Ok(());
            }
            if !nav_ok || !all_closes_accepted || tokio::time::Instant::now() >= poll_deadline {
                break rem;
            }
            tokio::select! {
                _ = cancel.cancelled() => bail!("Stopped: the user cancelled."),
                _ = tokio::time::sleep(Duration::from_millis(25)) => {}
            }
        };

        if let Some(ref fresh_id) = opened_fresh_id
            && remaining.len() > 1
        {
            let _ = self.close_tab(fresh_id, cancel).await;
        }
        self.clear_snapshots();
        self.set_active_id(None);
        let terminated = self.terminate_managed_browser().await.unwrap_or(false);
        if !terminated
            || self.is_managed_alive()
            || self.is_cdp_reachable(&base).await
            || self.has_reachable_pages(&base).await
        {
            return Err(anyhow!("failed to close previous conversation's browser tab during handoff"));
        }
        Ok(())
    }

    pub(crate) fn is_taken_over(&self) -> bool {
        self.takeover.load(Ordering::Acquire) != 0
    }

    /// True when the configured CDP endpoint is on loopback (`127.0.0.1`, `[::1]`, or `localhost`).
    /// `browser__fill_login` refuses non-loopback CDP endpoints because `ws://` is unencrypted.
    pub(crate) fn is_loopback_cdp(&self) -> bool {
        reqwest::Url::parse(self.config.cdp_url.trim())
            .ok()
            .and_then(|u| u.host_str().map(is_loopback_host))
            .unwrap_or(false)
    }

    pub(crate) fn active_tab_id(&self) -> Option<String> {
        self.active_target.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }

    /// Hand the browser to the person in the live viewer. Returns once no tool call is in
    /// the middle of acting on the page, so the agent and the person never drive it at the
    /// same time. Gives the takeover's number, to give the browser back with; nothing (and
    /// nothing changed) when a call does not finish within `wait`, when another takeover
    /// holds the browser or is waiting for it, or when this is dropped while it waits.
    pub(crate) async fn take_over(&self, wait: Duration) -> Option<u64> {
        let id = self.next_takeover.fetch_add(1, Ordering::Relaxed);
        self.takeover.compare_exchange(0, id, Ordering::AcqRel, Ordering::Acquire).ok()?;
        // Until the browser is idle this takeover holds the agent back; whatever ends the
        // wait without success must let the agent go on.
        struct Waiting<'a>(&'a CdpClient, u64, bool);
        impl Drop for Waiting<'_> {
            fn drop(&mut self) {
                if !self.2 {
                    self.0.release_takeover(self.1);
                }
            }
        }
        let mut waiting = Waiting(self, id, false);
        let idle = tokio::time::timeout(wait, self.driving.write()).await.is_ok();
        waiting.2 = idle;
        idle.then_some(id)
    }

    /// Give the browser back to the agent, if takeover `id` is the one that has it.
    pub(crate) fn release_takeover(&self, id: u64) {
        if id != 0 && self.takeover.compare_exchange(id, 0, Ordering::AcqRel, Ordering::Acquire).is_ok() {
            self.takeover_notify.notify_waiters();
        }
    }

    /// Give the browser back to the agent whoever has it: the live view is shutting down.
    pub(crate) fn release_any_takeover(&self) {
        if self.takeover.swap(0, Ordering::AcqRel) != 0 {
            self.takeover_notify.notify_waiters();
        }
    }

    /// Every browser tool call holds this while it runs: synchronously verifies no other
    /// conversation owns or is driving the managed browser, resets managed tabs to `about:blank`
    /// on conversation handoff, waits while the owning user has viewer takeover control, and
    /// holds `driving` so a new takeover waits for in-flight tool steps.
    pub(crate) async fn enter_tool(&self, cancel: &CancellationToken) -> Result<BrowserToolLease<'_>> {
        let owner = crate::current_turn_owner();
        self.enter_tool_for_owner(&owner, cancel).await
    }

    pub(crate) async fn enter_tool_for_owner(
        &self,
        owner: &str,
        cancel: &CancellationToken,
    ) -> Result<BrowserToolLease<'_>> {
        if self.is_controlled_by_other(owner) || self.has_other_running_live_turn(owner) {
            bail!("{BROWSER_BUSY_MSG}");
        }
        let (claim_gen, active_turn, switched) = {
            let mut ownership = self.ownership.lock().unwrap_or_else(|p| p.into_inner());
            if ownership.is_busy_for_inner(owner) {
                bail!("{BROWSER_BUSY_MSG}");
            }
            let switched = ownership.last_cdp_owner.as_deref().is_some_and(|prev| prev != owner);
            let next_viewer = (!is_non_channel_owner(owner)).then(|| owner.to_string());
            let changed = ownership.cdp_owner.as_deref() != Some(owner)
                || ownership.viewer_owner != next_viewer
                || switched;
            ownership.cdp_owner = Some(owner.to_string());
            ownership.last_cdp_owner = Some(owner.to_string());
            ownership.viewer_owner = next_viewer;
            if changed {
                ownership.claim_gen = ownership.claim_gen.saturating_add(1);
            }
            *ownership.in_flight_tools.entry(owner.to_string()).or_insert(0) += 1;
            if switched {
                self.needs_owner_reset.store(true, Ordering::SeqCst);
            }
            (ownership.claim_gen, ownership.active_turn_for(owner), switched)
        };
        let in_flight = InFlightToolGuard { cdp: self, owner: owner.to_string() };
        if switched {
            self.clear_snapshots();
            self.set_active_id(None);
        }
        if let Some(live) = self.live_shared() {
            if is_non_channel_owner(owner) {
                live.apply_non_channel_claim(claim_gen);
            } else {
                live.apply_channel_tool_claim(owner, claim_gen, active_turn);
            }
        }
        let driving = loop {
            while self.is_taken_over() {
                if self.is_controlled_by_other(owner) {
                    bail!("{BROWSER_BUSY_MSG}");
                }
                let notified = self.takeover_notify.notified();
                if !self.is_taken_over() {
                    break;
                }
                tokio::select! {
                    _ = cancel.cancelled() => bail!("Stopped: the user cancelled."),
                    _ = notified => {}
                }
            }
            let driving = tokio::select! {
                _ = cancel.cancelled() => bail!("Stopped: the user cancelled."),
                guard = self.driving.read() => guard,
            };
            // A takeover that began while this call waited for the lock goes first.
            if !self.is_taken_over() {
                break driving;
            }
        };
        self.flush_pending_owner_reset(cancel).await?;
        Ok(BrowserToolLease { _in_flight: in_flight, _driving: driving })
    }

    /// The page the person in the live viewer acts on: the tab the agent is on, in the
    /// browser Omakai launched, and only a web page. Looking it up changes nothing the
    /// agent remembers.
    async fn managed_active_page(&self, cancel: &CancellationToken) -> Result<TargetInfo> {
        if self.uses_external_browser() {
            bail!("remote control is only available for Omakai's managed browser");
        }
        self.flush_pending_owner_reset(cancel).await?;
        let page = self.peek_active_page(cancel).await?;
        self.person_may_act_on(&page.url)?;
        Ok(page)
    }

    /// The person acts only where the agent may be and the picture shows something: a web
    /// page, never the DevTools endpoint, a file or a browser page.
    pub(crate) fn person_may_act_on(&self, url: &str) -> Result<()> {
        if self.is_devtools_url(url) {
            bail!("{DEVTOOLS_PAGE_BLOCKED}");
        }
        if self.is_blocked_origin_url(url) {
            bail!("{BLOCKED_ORIGIN_PAGE_MSG}");
        }
        if crate::preview::host_of(url).is_none() {
            bail!("there is no web page to act on");
        }
        Ok(())
    }

    /// After the person's input may have moved the page: the agent's refs for the tab are
    /// stale, and a tab that landed on the DevTools endpoint is moved away, as after the
    /// agent's own click.
    async fn after_person_input(&self, page: &TargetInfo, cancel: &CancellationToken) {
        let _ = self.refresh_tab_url(page, cancel).await;
    }

    async fn viewport_size(&self, page: &TargetInfo, cancel: &CancellationToken) -> (f64, f64) {
        if let Ok(v) = self.send_cdp(page, "Page.getLayoutMetrics", json!({}), cancel).await {
            let vp = v.get("cssLayoutViewport").or_else(|| v.get("layoutViewport"));
            if let Some(vp) = vp {
                let w = vp.get("clientWidth").and_then(Value::as_f64).unwrap_or(0.0);
                let h = vp.get("clientHeight").and_then(Value::as_f64).unwrap_or(0.0);
                if w > 10.0 && h > 10.0 {
                    return (w, h);
                }
            }
        }
        (1280.0, 800.0)
    }

    /// Forward a normalized (0..1, 0..1) tap/click from the live viewer to the managed browser.
    pub(crate) async fn dispatch_click(&self, nx: f64, ny: f64, cancel: &CancellationToken) -> Result<()> {
        let page = self.managed_active_page(cancel).await?;
        let (w, h) = self.viewport_size(&page, cancel).await;
        let x = (nx.clamp(0.0, 1.0) * w).round();
        let y = (ny.clamp(0.0, 1.0) * h).round();
        let _ = self
            .send_cdp(&page, "Input.dispatchMouseEvent", json!({ "type": "mouseMoved", "x": x, "y": y }), cancel)
            .await;
        self.send_cdp(
            &page,
            "Input.dispatchMouseEvent",
            json!({ "type": "mousePressed", "x": x, "y": y, "button": "left", "clickCount": 1 }),
            cancel,
        )
        .await?;
        self.send_cdp(
            &page,
            "Input.dispatchMouseEvent",
            json!({ "type": "mouseReleased", "x": x, "y": y, "button": "left", "clickCount": 1 }),
            cancel,
        )
        .await?;
        self.after_person_input(&page, cancel).await;
        Ok(())
    }

    /// Forward a vertical scroll delta from the live viewer to the managed browser.
    pub(crate) async fn dispatch_scroll(
        &self,
        nx: f64,
        ny: f64,
        delta_y: f64,
        cancel: &CancellationToken,
    ) -> Result<()> {
        let page = self.managed_active_page(cancel).await?;
        let (w, h) = self.viewport_size(&page, cancel).await;
        let x = (nx.clamp(0.0, 1.0) * w).round();
        let y = (ny.clamp(0.0, 1.0) * h).round();
        let dy = delta_y.clamp(-1200.0, 1200.0);
        self.send_cdp(
            &page,
            "Input.dispatchMouseEvent",
            json!({ "type": "mouseWheel", "x": x, "y": y, "deltaX": 0, "deltaY": dy }),
            cancel,
        )
        .await?;
        Ok(())
    }

    /// Insert text into the currently focused element in the managed browser.
    pub(crate) async fn dispatch_text(&self, text: &str, cancel: &CancellationToken) -> Result<()> {
        if text.is_empty() {
            return Ok(());
        }
        let page = self.managed_active_page(cancel).await?;
        self.send_cdp(&page, "Input.insertText", json!({ "text": text }), cancel).await?;
        Ok(())
    }

    /// Dispatch a special key (Enter, Backspace, Tab, Escape, arrows) in the managed browser.
    pub(crate) async fn dispatch_key(&self, key: &str, cancel: &CancellationToken) -> Result<()> {
        let page = self.managed_active_page(cancel).await?;
        let (code, vk, text) = match key {
            "Enter" => ("Enter", 13, Some("\r")),
            "Backspace" => ("Backspace", 8, None),
            "Tab" => ("Tab", 9, None),
            "Escape" => ("Escape", 27, None),
            "ArrowLeft" => ("ArrowLeft", 37, None),
            "ArrowUp" => ("ArrowUp", 38, None),
            "ArrowRight" => ("ArrowRight", 39, None),
            "ArrowDown" => ("ArrowDown", 40, None),
            _ => bail!("unsupported key `{key}`"),
        };
        for event_type in ["keyDown", "keyUp"] {
            let mut params = json!({
                "type": event_type,
                "key": key,
                "code": code,
                "windowsVirtualKeyCode": vk,
                "nativeVirtualKeyCode": vk,
            });
            if let Some(t) = text
                && event_type == "keyDown"
            {
                params["text"] = json!(t);
            }
            self.send_cdp(&page, "Input.dispatchKeyEvent", params, cancel).await?;
        }
        if key == "Enter" {
            self.after_person_input(&page, cancel).await;
        }
        Ok(())
    }

    /// Navigate back one entry in the managed browser tab's history.
    pub(crate) async fn dispatch_back(&self, cancel: &CancellationToken) -> Result<()> {
        let page = self.managed_active_page(cancel).await?;
        let hist = self.send_cdp(&page, "Page.getNavigationHistory", json!({}), cancel).await?;
        let current = hist.get("currentIndex").and_then(Value::as_i64).unwrap_or(0);
        let entries = hist.get("entries").and_then(Value::as_array).cloned().unwrap_or_default();
        let prev_idx = current - 1;
        let Some(entry) = usize::try_from(prev_idx).ok().and_then(|i| entries.get(i)) else {
            return Ok(());
        };
        if entry.get("url").and_then(Value::as_str).is_some_and(|u| self.is_devtools_url(u)) {
            bail!("{DEVTOOLS_PAGE_BLOCKED}");
        }
        if entry.get("url").and_then(Value::as_str).is_some_and(|u| self.is_blocked_origin_url(u)) {
            bail!("{BLOCKED_ORIGIN_PAGE_MSG}");
        }
        if let Some(entry_id) = entry.get("id").and_then(Value::as_i64) {
            self.send_cdp(&page, "Page.navigateToHistoryEntry", json!({ "entryId": entry_id }), cancel).await?;
            self.after_person_input(&page, cancel).await;
        }
        Ok(())
    }

    /// Reload the active page in the managed browser.
    pub(crate) async fn dispatch_reload(&self, cancel: &CancellationToken) -> Result<()> {
        let page = self.managed_active_page(cancel).await?;
        self.send_cdp(&page, "Page.reload", json!({}), cancel).await?;
        self.after_person_input(&page, cancel).await;
        Ok(())
    }

    pub(crate) fn share_mode(&self) -> BrowserShareMode {
        self.config.share_mode
    }

    pub(crate) fn set_extra_blocked_origins(&self, origins: Vec<String>) {
        let mut set = BTreeSet::new();
        for raw in origins {
            if let Ok(canonical) = parse_blocked_origin(&raw) {
                set.insert(canonical);
            }
        }
        *self.extra_blocked_origins.write().unwrap_or_else(|p| p.into_inner()) = set;
    }

    pub(crate) fn is_blocked_origin_url(&self, url: &str) -> bool {
        if self.blocked_origins_error.is_some() {
            return true;
        }
        let Some(origin) = canonical_web_origin(url) else {
            return false;
        };
        let extra = self.extra_blocked_origins.read().unwrap_or_else(|p| p.into_inner());
        let matches_blocked = |candidate: &str| {
            self.configured_blocked_origins.contains(candidate) || extra.contains(candidate)
        };
        if matches_blocked(&origin) {
            return true;
        }
        // Also block `http://` on the same host when `https://host` (or `https://host:port`)
        // is in `blocked_origins` so scheme downgrade cannot bypass origin isolation.
        if let Some(authority) = origin.strip_prefix("http://") {
            let https_same = format!("https://{authority}");
            if matches_blocked(&https_same) {
                return true;
            }
            let host_only = if let Some(bracketed) = authority.strip_prefix('[') {
                bracketed.split_once(']').map(|(v6, _)| format!("[{v6}]")).unwrap_or_else(|| authority.to_string())
            } else {
                authority.split(':').next().unwrap_or(authority).to_string()
            };
            let https_host = format!("https://{host_only}");
            if https_host != https_same && matches_blocked(&https_host) {
                return true;
            }
        }
        false
    }

    pub(crate) fn validate_nav_url(&self, raw: &str) -> Result<String> {
        if let Some(ref err) = self.blocked_origins_error {
            bail!("blocked: {err}");
        }
        let valid = validate_navigation_url_for_cdp(raw, &self.config.cdp_url)?;
        if self.is_blocked_origin_url(&valid) {
            bail!(
                "blocked: that address is on a protected origin in [browser] blocked_origins (or channel mini_app_origins), which Omakai does not open."
            );
        }
        Ok(valid)
    }

    /// Whether `url` (a live page URL or a history entry) is this browser's DevTools endpoint.
    pub(crate) fn is_devtools_url(&self, url: &str) -> bool {
        is_devtools_endpoint(url, &self.config.cdp_url)
    }

    /// Move a tab that ended up on the DevTools endpoint to `about:blank` and return the
    /// error to give the model. Nothing from that page is included.
    pub(crate) async fn leave_devtools_page(&self, target: &TargetInfo, cancel: &CancellationToken) -> String {
        self.leave_forbidden_page(target, DEVTOOLS_PAGE_BLOCKED, cancel).await
    }

    /// Move a tab that ended up on a `blocked_origins` / `mini_app_origins` page to
    /// `about:blank` and return the error to give the model.
    pub(crate) async fn leave_blocked_origin_page(&self, target: &TargetInfo, cancel: &CancellationToken) -> String {
        self.leave_forbidden_page(target, BLOCKED_ORIGIN_PAGE_MSG, cancel).await
    }

    async fn leave_forbidden_page(&self, target: &TargetInfo, prefix: &str, cancel: &CancellationToken) -> String {
        let moved = self.send_cdp(target, "Page.navigate", json!({ "url": "about:blank" }), cancel).await.is_ok();
        if moved {
            self.replace_tab_url(&target.id, "about:blank");
            format!("{prefix} The tab was moved to about:blank. Open a different page with browser__navigate.")
        } else {
            // Forget the tab so nothing acts on it until browser__tabs lists it again.
            self.remove_tab_snapshot(&target.id);
            format!(
                "{prefix} The tab could not be moved away. Run browser__tabs, then close it with browser__history close."
            )
        }
    }

    /// Check synchronously whether a browser process launched by Omakai is still alive.
    pub(crate) fn is_managed_alive(&self) -> bool {
        let mut guard = self.managed_child.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(child) = guard.as_mut() {
            match child.try_wait() {
                Ok(None) | Err(_) => true,
                Ok(Some(_)) => {
                    *guard = None;
                    false
                }
            }
        } else {
            false
        }
    }

    /// True when attaching to an already-running browser that Omakai did not launch.
    /// Read-only tools switch from `ReadOnly` to `Ask` in this mode so external logged-in
    /// profiles are never read unasked (including from triggers and channels).
    pub(crate) fn uses_external_browser(&self) -> bool {
        self.config.attach_existing && !self.is_managed_alive()
    }

    pub(crate) fn cache_snapshot(&self, tab_id: &str, snap: CachedSnapshot) {
        if let Ok(mut guard) = self.snapshot_cache.lock() {
            guard.insert(tab_id.to_string(), snap);
        }
    }

    pub(crate) fn remove_tab_snapshot(&self, tab_id: &str) {
        if let Ok(mut guard) = self.snapshot_cache.lock() {
            guard.remove(tab_id);
        }
    }

    /// Replace the cached URL for `tab_id` and drop any previously cached element refs.
    /// If `url` is empty, the tab's cache entry is removed so follow-up calls fail closed.
    pub(crate) fn replace_tab_url(&self, tab_id: &str, url: &str) {
        let trimmed = url.trim();
        if let Ok(mut guard) = self.snapshot_cache.lock() {
            if trimmed.is_empty() {
                guard.remove(tab_id);
            } else {
                guard.insert(tab_id.to_string(), CachedSnapshot { url: trimmed.to_string(), refs: HashMap::new() });
            }
        }
    }

    pub(crate) fn clear_snapshots(&self) {
        if let Ok(mut guard) = self.snapshot_cache.lock() {
            guard.clear();
        }
    }

    pub(crate) fn active_id_sync(&self) -> Option<String> {
        self.active_target.lock().ok().and_then(|g| g.clone())
    }

    fn set_active_id(&self, id: Option<String>) {
        if let Ok(mut guard) = self.active_target.lock() {
            *guard = id;
        }
    }

    fn cache_readable_by_current_turn(&self) -> bool {
        let owner = crate::current_turn_owner();
        self.ownership
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .last_cdp_owner
            .as_deref()
            == Some(owner.as_str())
    }

    pub(crate) fn cached_ref_for_tab(&self, tab_id: &str, ref_id: u64) -> Option<(String, CachedRef)> {
        if !self.cache_readable_by_current_turn() {
            return None;
        }
        let guard = self.snapshot_cache.lock().ok()?;
        let snap = guard.get(tab_id)?;
        let item = snap.refs.get(&ref_id)?.clone();
        Some((snap.url.clone(), item))
    }

    pub(crate) fn cached_ref_for_active(&self, ref_id: u64) -> Option<(String, CachedRef)> {
        let tab_id = self.active_id_sync()?;
        self.cached_ref_for_tab(&tab_id, ref_id)
    }

    pub(crate) fn cached_url_for_tab(&self, tab_id: &str) -> Option<String> {
        if !self.cache_readable_by_current_turn() {
            return None;
        }
        let guard = self.snapshot_cache.lock().ok()?;
        guard.get(tab_id).map(|s| s.url.clone())
    }

    pub(crate) fn cached_url_for_active(&self) -> Option<String> {
        let tab_id = self.active_id_sync()?;
        self.cached_url_for_tab(&tab_id)
    }

    pub(crate) fn timeout(&self) -> Duration {
        Duration::from_secs(self.config.timeout_secs.clamp(5, 120))
    }

    pub(crate) fn humanized(&self) -> bool {
        self.config.humanized
    }

    pub(crate) fn output_bytes(&self) -> usize {
        self.config.output_bytes.max(1024)
    }

    fn http(&self) -> Result<&reqwest::Client> {
        self.http.as_ref().map_err(|e| anyhow!("cannot set up browser HTTP client: {e}"))
    }

    fn base_url(&self) -> Result<String> {
        let parsed = validate_cdp_url(&self.config.cdp_url, self.config.allow_remote)?;
        Ok(parsed.as_str().trim_end_matches('/').to_string())
    }

    async fn is_cdp_reachable(&self, base: &str) -> bool {
        let Ok(http) = self.http() else { return false };
        let Ok(resp) = http.get(format!("{base}/json/version")).timeout(Duration::from_secs(2)).send().await else {
            return false;
        };
        if !resp.status().is_success() {
            return false;
        }
        let Ok(v) = resp.json::<Value>().await else { return false };
        v.get("Browser").is_some() || v.get("Protocol-Version").is_some() || v.get("webSocketDebuggerUrl").is_some()
    }

    async fn has_reachable_pages(&self, base: &str) -> bool {
        let Ok(http) = self.http() else { return false };
        let Ok(resp) = http
            .get(format!("{base}/json/list"))
            .timeout(Duration::from_secs(2))
            .send()
            .await
        else {
            return false;
        };
        resp.status().is_success()
    }

    async fn is_port_occupied(&self, host: &str, port: u16) -> bool {
        matches!(
            tokio::time::timeout(Duration::from_millis(300), tokio::net::TcpStream::connect((host, port))).await,
            Ok(Ok(_))
        )
    }

    /// Ensure a CDP browser is reachable, launching a dedicated local Chromium if configured.
    /// Never silently attaches to an unmanaged browser unless `attach_existing = true`.
    pub(crate) async fn ensure_browser(&self, allow_launch: bool, cancel: &CancellationToken) -> Result<String> {
        let base = self.base_url()?;
        let managed = self.is_managed_alive();
        if self.is_cdp_reachable(&base).await {
            if managed || self.config.attach_existing {
                return Ok(base);
            }
            bail!(
                "A browser with remote debugging is already listening at {base}, but Omakai did not launch it. Set `attach_existing = true` under [browser] in config.toml if you want Omakai to attach to an existing browser, or pick a different `cdp_url` port for Omakai's isolated profile."
            );
        }
        if !allow_launch || !self.config.auto_launch {
            bail!(
                "No managed browser with remote debugging is listening at {base}. Enable `auto_launch = true` under [browser] in config.toml to let Omakai launch an isolated browser, or start Chromium with `--remote-debugging-port=9222` and set `attach_existing = true`."
            );
        }
        let parsed = validate_cdp_url(&base, self.config.allow_remote)?;
        let host = parsed.host_str().unwrap_or("");
        if !is_loopback_host(host) {
            bail!("Cannot auto-launch a browser for non-loopback cdp_url `{base}`.");
        }
        let port = parsed.port().unwrap_or(9222);

        let _guard = self.launch_lock.lock().await;
        let managed = self.is_managed_alive();
        if self.is_cdp_reachable(&base).await {
            if managed || self.config.attach_existing {
                return Ok(base);
            }
            bail!(
                "A browser with remote debugging is already listening at {base}, but Omakai did not launch it. Set `attach_existing = true` under [browser] in config.toml if you want Omakai to attach to an existing browser, or pick a different `cdp_url` port for Omakai's isolated profile."
            );
        }
        // Fail fast if a non-CDP service is already listening on the configured port so we
        // do not spawn orphan browser windows that can never bind the port.
        if self.is_port_occupied("127.0.0.1", port).await {
            bail!(
                "Port {port} on 127.0.0.1 is already in use by another program that is not Chrome DevTools. Free port {port} or set a different `cdp_url` port under [browser] in config.toml."
            );
        }

        let binary = find_browser_binary(&self.config.binary).ok_or_else(|| {
            anyhow!(
                "No Chromium-compatible browser was found on PATH (looked for {}). Install Chromium (`omarchy pkg add chromium`) or set `binary` under [browser] in config.toml.",
                BROWSER_CANDIDATES.join(", ")
            )
        })?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            let _ = std::fs::DirBuilder::new().recursive(true).mode(0o700).create(&self.profile_dir);
        }
        #[cfg(not(unix))]
        let _ = std::fs::create_dir_all(&self.profile_dir);

        let mut cmd = tokio::process::Command::new(&binary);
        cmd.arg(format!("--remote-debugging-port={port}"))
            .arg("--remote-debugging-address=127.0.0.1")
            .arg(format!("--user-data-dir={}", self.profile_dir.display()))
            .args([
                "--no-first-run",
                "--no-default-browser-check",
                "--disable-background-networking",
                "--disable-sync",
            ]);
        if self.config.headless {
            cmd.args(["--headless=new", "--disable-gpu"]);
        }
        cmd.arg("about:blank")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        #[cfg(unix)]
        cmd.process_group(0);

        // Reap any previously managed browser process that exited/crashed before relaunching.
        self.shutdown().await;

        let child = cmd
            .spawn()
            .with_context(|| format!("could not launch browser `{}`", binary.display()))?;
        if let Ok(mut slot) = self.managed_child.lock() {
            *slot = Some(child);
        }

        let deadline = tokio::time::Instant::now() + LAUNCH_WAIT;
        while tokio::time::Instant::now() < deadline {
            if cancel.is_cancelled() {
                self.shutdown().await;
                bail!("cancelled by the user while launching `{}`", binary.display());
            }
            if !self.is_managed_alive() {
                bail!(
                    "Browser `{}` exited before DevTools became ready on port {port}. Check that the binary works or pick another `cdp_url` port under [browser] in config.toml.",
                    binary.display()
                );
            }
            if self.is_cdp_reachable(&base).await {
                self.clear_snapshots();
                self.set_active_id(None);
                tracing::info!(binary = %binary.display(), port, "launched managed CDP browser");
                return Ok(base);
            }
            tokio::select! {
                _ = cancel.cancelled() => {
                    self.shutdown().await;
                    bail!("cancelled by the user while launching `{}`", binary.display());
                }
                _ = tokio::time::sleep(Duration::from_millis(150)) => {}
            }
        }
        self.shutdown().await;
        bail!(
            "Launched `{}` on port {port}, but DevTools did not respond within {} s; stopped the launched browser.",
            binary.display(),
            LAUNCH_WAIT.as_secs()
        );
    }

    /// List open page targets.
    pub(crate) async fn list_pages(&self, allow_launch: bool, cancel: &CancellationToken) -> Result<Vec<TargetInfo>> {
        let pages = self.fetch_pages(allow_launch, cancel).await?;
        if let Ok(mut guard) = self.snapshot_cache.lock() {
            guard.retain(|id, _| pages.iter().any(|p| &p.id == id));
            for p in &pages {
                if p.url.trim().is_empty() {
                    continue;
                }
                match guard.get_mut(&p.id) {
                    Some(snap) => {
                        if snap.url != p.url {
                            snap.url = p.url.clone();
                            snap.refs.clear();
                        }
                    }
                    None => {
                        guard.insert(p.id.clone(), CachedSnapshot { url: p.url.clone(), refs: HashMap::new() });
                    }
                }
            }
        }
        Ok(pages)
    }

    /// The tab the agent is on, for a look that must change nothing: the refs the agent
    /// holds and its choice of tab stay as they are. Never launches a browser.
    pub(crate) async fn peek_active_page(&self, cancel: &CancellationToken) -> Result<TargetInfo> {
        let pages = self.fetch_pages(false, cancel).await?;
        let wanted = self.active_id_sync();
        let found = pages.iter().find(|p| Some(&p.id) == wanted.as_ref()).or(pages.first());
        found.cloned().ok_or_else(|| anyhow!("no browser tabs are open"))
    }

    /// The open tabs as the browser reports them, with nothing remembered.
    async fn fetch_pages(&self, allow_launch: bool, cancel: &CancellationToken) -> Result<Vec<TargetInfo>> {
        let base = self.ensure_browser(allow_launch, cancel).await?;
        let resp = self
            .http()?
            .get(format!("{base}/json/list"))
            .send()
            .await
            .with_context(|| format!("cannot list browser tabs from {base}"))?;
        if !resp.status().is_success() {
            bail!("browser DevTools returned HTTP {} when listing tabs", resp.status().as_u16());
        }
        let targets: Vec<TargetInfo> = resp.json().await.with_context(|| {
            format!(
                "browser DevTools at {base} returned unreadable tab JSON. Check that a Chromium-family browser (not another service) is listening at [browser] cdp_url in config.toml."
            )
        })?;
        Ok(targets.into_iter().filter(|t| t.kind == "page").collect())
    }

    /// Look up one tab by id without activating or switching to it (strictly read-only).
    pub(crate) async fn find_page(&self, tab_id: &str, cancel: &CancellationToken) -> Result<TargetInfo> {
        let pages = self.list_pages(false, cancel).await?;
        pages
            .into_iter()
            .find(|p| p.id == tab_id)
            .ok_or_else(|| anyhow!("no browser tab `{tab_id}` found. Run browser__tabs to list open tabs."))
    }

    /// Return the currently selected page target, or fall back to the first open page.
    /// Creates `about:blank` only when `allow_launch` is true so read-only calls never open tabs.
    pub(crate) async fn active_page(&self, allow_launch: bool, cancel: &CancellationToken) -> Result<TargetInfo> {
        let pages = self.list_pages(allow_launch, cancel).await?;
        let wanted = self.active_id_sync();
        if let Some(ref id) = wanted
            && let Some(found) = pages.iter().find(|p| &p.id == id)
        {
            return Ok(found.clone());
        }
        if let Some(first) = pages.into_iter().next() {
            self.set_active_id(Some(first.id.clone()));
            return Ok(first);
        }
        if allow_launch {
            self.new_tab("about:blank", cancel).await
        } else {
            bail!("No browser tabs are open. Call browser__navigate to open a page.")
        }
    }

    /// Open a new tab pointing at `url` and make it the active target.
    pub(crate) async fn new_tab(&self, url: &str, cancel: &CancellationToken) -> Result<TargetInfo> {
        let base = self.ensure_browser(true, cancel).await?;
        let endpoint = format!("{base}/json/new?{}", percent_encode(url));
        let http = self.http()?;
        // Newer Chromium requires PUT on /json/new; older builds accept GET.
        let resp = match http.put(&endpoint).send().await {
            Ok(r) if r.status().is_success() => r,
            _ => http
                .get(&endpoint)
                .send()
                .await
                .with_context(|| format!("cannot open a new browser tab at {base}"))?,
        };
        if !resp.status().is_success() {
            bail!("browser DevTools refused to open a new tab (HTTP {})", resp.status().as_u16());
        }
        let target: TargetInfo = resp.json().await.with_context(|| {
            format!(
                "browser DevTools at {base} returned unreadable response from /json/new. Check that a Chromium-family browser is listening at [browser] cdp_url."
            )
        })?;
        self.replace_tab_url(&target.id, url);
        self.set_active_id(Some(target.id.clone()));
        Ok(target)
    }

    pub(crate) async fn activate_tab(&self, tab_id: &str, cancel: &CancellationToken) -> Result<()> {
        let base = self.ensure_browser(false, cancel).await?;
        let resp = self
            .http()?
            .get(format!("{base}/json/activate/{}", percent_encode(tab_id)))
            .send()
            .await
            .context("cannot switch browser tab")?;
        if !resp.status().is_success() {
            bail!("no browser tab `{tab_id}` found (HTTP {})", resp.status().as_u16());
        }
        self.set_active_id(Some(tab_id.to_string()));
        Ok(())
    }

    pub(crate) async fn close_tab(&self, tab_id: &str, cancel: &CancellationToken) -> Result<()> {
        let base = self.ensure_browser(false, cancel).await?;
        let resp = self
            .http()?
            .get(format!("{base}/json/close/{}", percent_encode(tab_id)))
            .send()
            .await
            .context("cannot close browser tab")?;
        if !resp.status().is_success() {
            bail!("no browser tab `{tab_id}` found (HTTP {})", resp.status().as_u16());
        }
        self.remove_tab_snapshot(tab_id);
        if self.active_id_sync().as_deref() == Some(tab_id) {
            self.set_active_id(None);
        }
        Ok(())
    }

    /// Execute one CDP command on `target`'s WebSocket debugger URL and return its `result`.
    pub(crate) async fn send_cdp(
        &self,
        target: &TargetInfo,
        method: &str,
        params: Value,
        cancel: &CancellationToken,
    ) -> Result<Value> {
        let ws_url = target
            .ws_url
            .as_deref()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| anyhow!("tab `{}` has no DevTools WebSocket URL (is DevTools already attached?)", target.id))?;
        let timeout = self.timeout();
        let fut = async {
            let mut ws = WsStream::connect(ws_url, self.config.allow_remote).await?;
            let id = self.next_id.fetch_add(1, Ordering::Relaxed);
            let req = json!({ "id": id, "method": method, "params": params });
            ws.send_text(&req.to_string()).await?;
            loop {
                let raw = ws.recv_text().await?;
                let Ok(v) = serde_json::from_str::<Value>(&raw) else { continue };
                if v.get("id").and_then(Value::as_u64) != Some(id) {
                    continue; // ignore async CDP events
                }
                ws.close().await;
                if let Some(err) = v.get("error") {
                    let msg = err.get("message").and_then(Value::as_str).unwrap_or("unknown CDP error");
                    bail!("browser command `{method}` failed: {msg}");
                }
                return Ok(v.get("result").cloned().unwrap_or(Value::Null));
            }
        };
        tokio::select! {
            _ = cancel.cancelled() => bail!("cancelled by the user"),
            res = tokio::time::timeout(timeout, fut) => match res {
                Ok(inner) => inner,
                Err(_) => bail!("browser command `{method}` timed out after {} s", timeout.as_secs()),
            }
        }
    }

    /// Evaluate a JS expression in an isolated world on the active page and return its JSON value.
    /// Fails closed if `Page.createIsolatedWorld` is rejected or returns no executionContextId so
    /// page scripts never run in the page's untrusted main world. Page-controlled exception details
    /// are never forwarded raw to the model.
    pub(crate) async fn eval_json(
        &self,
        target: &TargetInfo,
        expression: &str,
        cancel: &CancellationToken,
    ) -> Result<Value> {
        self.eval_json_inner(target, expression, false, cancel).await
    }

    /// Evaluate an async JS expression (awaiting its returned Promise) in an isolated world.
    pub(crate) async fn eval_json_async(
        &self,
        target: &TargetInfo,
        expression: &str,
        cancel: &CancellationToken,
    ) -> Result<Value> {
        self.eval_json_inner(target, expression, true, cancel).await
    }

    async fn eval_json_inner(
        &self,
        target: &TargetInfo,
        expression: &str,
        await_promise: bool,
        cancel: &CancellationToken,
    ) -> Result<Value> {
        let ws_url = target
            .ws_url
            .as_deref()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| anyhow!("tab `{}` has no DevTools WebSocket URL (is DevTools already attached?)", target.id))?;
        let timeout = self.timeout();
        let fut = async {
            let mut ws = WsStream::connect(ws_url, self.config.allow_remote).await?;
            let iso_id = self.next_id.fetch_add(1, Ordering::Relaxed);
            let iso_req = json!({
                "id": iso_id,
                "method": "Page.createIsolatedWorld",
                "params": { "frameId": target.id, "worldName": "omakai" }
            });
            ws.send_text(&iso_req.to_string()).await?;
            let context_id = loop {
                let raw = ws.recv_text().await?;
                let Ok(v) = serde_json::from_str::<Value>(&raw) else { continue };
                if v.get("id").and_then(Value::as_u64) != Some(iso_id) {
                    continue;
                }
                if v.get("error").is_some() {
                    break None;
                }
                break v.get("result").and_then(|r| r.get("executionContextId")).and_then(Value::as_i64);
            };
            let Some(cid) = context_id else {
                ws.close().await;
                bail!("browser refused to create an isolated script world for this tab");
            };

            let eval_id = self.next_id.fetch_add(1, Ordering::Relaxed);
            let params = json!({
                "expression": expression,
                "returnByValue": true,
                "awaitPromise": await_promise,
                "userGesture": true,
                "contextId": cid,
            });
            let eval_req = json!({ "id": eval_id, "method": "Runtime.evaluate", "params": params });
            ws.send_text(&eval_req.to_string()).await?;
            let res = loop {
                let raw = ws.recv_text().await?;
                let Ok(v) = serde_json::from_str::<Value>(&raw) else { continue };
                if v.get("id").and_then(Value::as_u64) != Some(eval_id) {
                    continue;
                }
                ws.close().await;
                if let Some(err) = v.get("error") {
                    let msg = err.get("message").and_then(Value::as_str).unwrap_or("unknown CDP error");
                    bail!("browser command `Runtime.evaluate` failed: {msg}");
                }
                break v.get("result").cloned().unwrap_or(Value::Null);
            };
            if res.get("exceptionDetails").is_some() {
                // Never forward page-chosen exception text unframed to the model.
                bail!("page script threw an exception");
            }
            Ok(res.get("result").and_then(|r| r.get("value")).cloned().unwrap_or(Value::Null))
        };
        tokio::select! {
            _ = cancel.cancelled() => bail!("cancelled by the user"),
            res = tokio::time::timeout(timeout, fut) => match res {
                Ok(inner) => inner,
                Err(_) => bail!("browser command `Runtime.evaluate` timed out after {} s", timeout.as_secs()),
            }
        }
    }

    /// Read the tab's live `location.href` inside an isolated world so `call()` can verify
    /// the page has not navigated or redirected since `risk()` formatted the approval summary.
    pub(crate) async fn read_live_url(&self, target: &TargetInfo, cancel: &CancellationToken) -> Result<String> {
        let v = self
            .eval_json(target, "({ url: String(location.href || '') })", cancel)
            .await?;
        let url = v
            .get("url")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| anyhow!("could not determine the current page URL for tab `{}`", target.id))?;
        Ok(url.to_string())
    }

    /// Refresh a tab's cached URL from the live page (clearing stale refs), or drop the cache
    /// entry if the live URL cannot be read so subsequent calls never rely on a stale host.
    /// Fails, after moving the tab away, when the action left the tab on the DevTools endpoint.
    pub(crate) async fn refresh_tab_url(&self, target: &TargetInfo, cancel: &CancellationToken) -> Result<(), String> {
        match self.read_live_url(target, cancel).await {
            Ok(url) if self.is_devtools_url(&url) => return Err(self.leave_devtools_page(target, cancel).await),
            Ok(url) if self.is_blocked_origin_url(&url) => return Err(self.leave_blocked_origin_page(target, cancel).await),
            Ok(url) => self.replace_tab_url(&target.id, &url),
            Err(_) => self.remove_tab_snapshot(&target.id),
        }
        Ok(())
    }

    /// Terminate and reap any Chromium process launched by Omakai, returning `Ok(true)` if a
    /// managed child existed and was verified stopped, `Ok(false)` if none existed, or `Err`
    /// if termination could not be verified (leaving the handle tracked as alive).
    async fn terminate_managed_browser(&self) -> Result<bool> {
        let child = {
            let mut guard = self.managed_child.lock().unwrap_or_else(|p| p.into_inner());
            guard.take()
        };
        let Some(mut child) = child else {
            return Ok(false);
        };
        if let Ok(Some(_)) = child.try_wait() {
            return Ok(true);
        }
        let kill_ok = child.start_kill().is_ok();
        let reaped = if kill_ok {
            matches!(
                tokio::time::timeout(Duration::from_secs(3), child.wait()).await,
                Ok(Ok(_))
            )
        } else {
            false
        };
        if !reaped {
            let mut guard = self.managed_child.lock().unwrap_or_else(|p| p.into_inner());
            if guard.is_none() {
                *guard = Some(child);
            }
            bail!("managed browser did not respond to reset during conversation handoff");
        }
        if self.is_managed_alive() {
            bail!("managed browser did not respond to reset during conversation handoff");
        }
        Ok(true)
    }

    /// Stop any Chromium process launched by Omakai itself. Never touches an external browser.
    pub(crate) async fn shutdown(&self) {
        let _ = self.terminate_managed_browser().await;
    }
}

pub fn find_browser_binary(configured: &str) -> Option<PathBuf> {
    let configured = configured.trim();
    if !configured.is_empty() {
        let p = PathBuf::from(configured);
        if p.components().count() > 1 {
            return p.is_file().then_some(p);
        }
        return find_on_path(configured);
    }
    BROWSER_CANDIDATES.iter().find_map(|name| find_on_path(name))
}

fn find_on_path(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path).map(|dir| dir.join(name)).find(|p| is_executable(p))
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

fn percent_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn navigation_url_allows_http_https_and_blank_only() {
        assert_eq!(validate_navigation_url("https://example.com/a").unwrap(), "https://example.com/a");
        assert_eq!(validate_navigation_url("  HTTPS://example.com/a  ").unwrap(), "https://example.com/a");
        assert_eq!(validate_navigation_url("http://127.0.0.1:8080/test").unwrap(), "http://127.0.0.1:8080/test");
        assert_eq!(validate_navigation_url("about:blank").unwrap(), "about:blank");
        for bad in [
            "",
            "   ",
            "file:///etc/passwd",
            "FILE:///etc/passwd",
            "javascript:alert(1)",
            "JAVASCRIPT:alert(1)",
            "  javascript:alert(1)",
            "java\tscript:alert(1)",
            "data:text/html,<script>alert(1)</script>",
            "chrome://settings",
            "chrome-extension://abc/x.html",
            "view-source:https://example.com",
            "blob:https://example.com/1",
            "filesystem:https://example.com/temporary/a",
            "ws://127.0.0.1:9222/devtools/browser",
            "ftp://example.com",
            "https://mybank.com@evil.com/",
            "https://user:pass@example.com/login",
        ] {
            assert!(validate_navigation_url(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn navigation_url_blocks_cdp_port_on_loopback_and_unspecified() {
        let cdp = "http://127.0.0.1:9222";
        assert!(validate_navigation_url_for_cdp("http://127.0.0.1:9222/json/list", cdp).is_err());
        assert!(validate_navigation_url_for_cdp("http://localhost:9222/", cdp).is_err());
        assert!(validate_navigation_url_for_cdp("http://[::1]:9222/json", cdp).is_err());
        assert!(validate_navigation_url_for_cdp("http://0.0.0.0:9222/json/list", cdp).is_err());
        assert!(validate_navigation_url_for_cdp("http://[::]:9222/json", cdp).is_err());
        assert!(validate_navigation_url_for_cdp("http://127.0.0.1:8080/app", cdp).is_ok());
        assert!(validate_navigation_url_for_cdp("https://example.com:9222/", cdp).is_ok());
    }

    #[test]
    fn devtools_endpoint_check_reads_live_urls_too() {
        let cdp = "http://127.0.0.1:9222";
        assert!(is_devtools_endpoint("http://localhost:9222/json/list", cdp));
        assert!(is_devtools_endpoint("  http://tab.localhost:9222/devtools/inspector.html?ws=x  ", cdp));
        assert!(is_devtools_endpoint("ws://127.0.0.1:9222/devtools/page/1", cdp));
        for other in ["about:blank", "", "not a url", "https://example.com/", "http://localhost:9223/", "chrome://version"] {
            assert!(!is_devtools_endpoint(other, cdp), "{other}");
        }
    }

    #[test]
    fn navigation_url_blocks_every_loopback_spelling_on_cdp_port() {
        let spellings = [
            "http://foo.localhost:9222/json/list",
            "http://a.b.LOCALHOST:9222/json/list",
            "http://LOCALHOST.:9222/json/list",
            "http://foo.localhost.:9222/json/list",
            "http://127.0.0.2:9222/json/list",
            "http://127.1:9222/json/list",
            "http://2130706433:9222/json/list",
            "http://0x7f.0.0.1:9222/json/list",
            "http://0177.0.0.1:9222/json/list",
            "http://0:9222/json/list",
            "http://[::ffff:127.0.0.1]:9222/json/list",
            "http://[::ffff:0.0.0.0]:9222/json/list",
            "http://[0:0:0:0:0:0:0:1]:9222/json/list",
            "http://0.0.0.0:9222/json/list",
            "http://[::]:9222/json/list",
            "https://localhost:9222/",
        ];
        // The spelling of the configured endpoint must not decide what is blocked.
        for cdp in ["http://127.0.0.1:9222", "http://localhost:9222", "http://[::1]:9222", "http://devbox.example:9222"] {
            let missed: Vec<&str> =
                spellings.iter().copied().filter(|nav| validate_navigation_url_for_cdp(nav, cdp).is_ok()).collect();
            assert!(missed.is_empty(), "cdp_url {cdp} let through: {missed:?}");
        }
        let cdp = "http://127.0.0.1:9222";
        for fine in [
            "http://foo.localhost:8080/app",
            "http://localhost.example.com:9222/",
            "https://notlocalhost:9222/",
            "http://192.168.1.10:9222/",
            "http://localhost/",
        ] {
            assert!(validate_navigation_url_for_cdp(fine, cdp).is_ok(), "{fine}");
        }
        // A remote endpoint (allow_remote) is still blocked by its own name.
        assert!(validate_navigation_url_for_cdp("http://DEVBOX.example:9222/json", "http://devbox.example:9222").is_err());
    }

    #[test]
    fn cdp_url_stays_loopback_unless_opted_in() {
        assert!(validate_cdp_url("http://127.0.0.1:9222", false).is_ok());
        assert!(validate_cdp_url("http://localhost:9222", false).is_ok());
        assert!(validate_cdp_url("http://[::1]:9222", false).is_ok());
        assert!(validate_cdp_url("http://192.168.1.10:9222", false).is_err());
        assert!(validate_cdp_url("http://192.168.1.10:9222", true).is_ok());
    }
}
