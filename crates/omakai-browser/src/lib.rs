//! Native Chrome DevTools Protocol browser navigation for Omakai.
//!
//! Implements [`omakai_core::ToolProvider`] so browser tools (`browser__*`) stay deferred
//! behind `find_tools` and `call_tool`, preserving the fixed 6-tool prompt and cache.

mod cdp;
mod live;
mod preview;
mod scripts;
mod tailscale;
mod tools;
mod ws;

pub use cdp::{BrowserToolLease, BrowserTurnGuard, find_browser_binary, parse_blocked_origin, validate_navigation_url};
pub use live::{
    ApprovalProvider, ArtifactFile, ArtifactProvider, DesktopApproval, DesktopProvider,
    DesktopVoiceReply, EnsureViewerOutcome, LiveApproval, ModeProvider, SecretHandler,
    SecretSubmission,
};
pub use preview::Preview;

/// Browser owner key used for interactive desktop / TUI turns.
pub const DESKTOP_BROWSER_OWNER: &str = "__desktop__";

/// Browser owner key used for unattended scheduled trigger turns.
pub const TRIGGER_BROWSER_OWNER: &str = "__trigger__";

/// Fallback browser owner key used when browser tools run directly in standalone unit tests.
pub(crate) const DEFAULT_BROWSER_OWNER: &str = "__default__";

tokio::task_local! {
    static TURN_BROWSER_OWNER: String;
}

/// Return the conversation owner key bound to the current async task (`"<channel>"`,
/// [`DESKTOP_BROWSER_OWNER`], [`TRIGGER_BROWSER_OWNER`], or `"__default__"` outside a turn scope).
pub fn current_turn_owner() -> String {
    TURN_BROWSER_OWNER
        .try_with(Clone::clone)
        .unwrap_or_else(|_| DEFAULT_BROWSER_OWNER.to_string())
}

use async_trait::async_trait;
use cdp::CdpClient;
use live::LiveServer;
use omakai_core::{Config, Tool, ToolProvider};
use std::path::PathBuf;
use std::sync::{Arc, RwLock};

/// Delivers an on-demand interactive `"Open live browser"` card directly to the channel
/// owning `session` without ever returning the single-conversation `<token>` URL to the model.
#[async_trait]
pub trait LiveShareSender: Send + Sync {
    async fn share_live_for_session(&self, session: &str) -> Result<(), String>;
}

/// Metadata returned when checking whether a vault `login` entry may be filled on a page
/// (used at approval time without ever reading the secret).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoginMeta {
    pub origin: String,
    pub username: Option<String>,
    pub revision: u64,
}

/// Resolved login credentials returned only after live origin verification inside `call()`.
/// Never logged, returned to the model, or stored in session history.
#[derive(Clone)]
pub struct ResolvedLogin {
    pub origin: String,
    pub username: Option<String>,
    pub password: String,
    pub revision: u64,
}

/// Bridge from `omakai-browser` to an origin-bound credential vault without adding a crate cycle.
///
/// `target_url` is the address of a web page. An error from either method is shown to the
/// model, so it names the entry and the origin it is bound to and never repeats `target_url`.
#[async_trait]
pub trait LoginProvider: Send + Sync {
    /// Verify `entry` exists, is a `login` entry, and its bound origin exactly matches
    /// `target_url`'s canonical origin (`scheme://host[:port]`). Never reads the secret.
    fn check_login(&self, session: Option<&str>, entry: &str, target_url: &str) -> Result<LoginMeta, String>;

    /// Load username and password ONLY when `entry` is a `login` entry still bound to
    /// `target_url`'s exact canonical origin.
    async fn resolve_login(&self, session: &str, entry: &str, target_url: &str) -> Result<ResolvedLogin, String>;
}

pub struct BrowserHost {
    enabled: bool,
    vault_enabled: bool,
    /// `[spaces] remote_view`: the owner turned on serving artifacts to channels.
    remote_view: bool,
    /// `[computer] enabled && remote_view`: the owner turned on serving the live desktop to channels.
    desktop_remote_view: bool,
    cdp: Arc<CdpClient>,
    tools: Vec<Arc<dyn Tool>>,
    live: Option<Arc<LiveServer>>,
    live_share: Arc<RwLock<Option<Arc<dyn LiveShareSender>>>>,
    tailscale_marker: PathBuf,
}

impl BrowserHost {
    pub fn new(config: &Config) -> Arc<Self> {
        Self::new_with_logins(config, None)
    }

    pub fn new_with_logins(config: &Config, logins: Option<Arc<dyn LoginProvider>>) -> Arc<Self> {
        let profile = omakai_proto::paths::state_dir().join("browser-profile");
        Self::with_profile_and_logins(config, profile, logins)
    }

    pub fn with_profile(config: &Config, profile_dir: PathBuf) -> Arc<Self> {
        Self::with_profile_and_logins(config, profile_dir, None)
    }

    pub fn with_profile_and_logins(
        config: &Config,
        profile_dir: PathBuf,
        logins: Option<Arc<dyn LoginProvider>>,
    ) -> Arc<Self> {
        let marker = tailscale::marker_path(&profile_dir);
        let cdp = Arc::new(CdpClient::new(config.browser.clone(), profile_dir));
        let live_share: Arc<RwLock<Option<Arc<dyn LiveShareSender>>>> = Arc::new(RwLock::new(None));
        let tools = if config.browser.enabled {
            tools::all_tools(cdp.clone(), logins, live_share.clone())
        } else {
            vec![]
        };
        let desktop_remote_view = config.computer.enabled && config.computer.remote_view;
        let live = if config.browser.enabled || config.vault.enabled || config.spaces.remote_view || desktop_remote_view {
            LiveServer::maybe_start(&config.browser, cdp.clone(), marker.clone())
        } else {
            None
        };
        Arc::new(Self {
            enabled: config.browser.enabled,
            vault_enabled: config.vault.enabled,
            remote_view: config.spaces.remote_view,
            desktop_remote_view,
            cdp,
            tools,
            live,
            live_share,
            tailscale_marker: marker,
        })
    }

    /// If a previous run crashed with Tailscale Serve on and the live view is off now, remove
    /// the rule that run recorded. Only the daemon calls this, once, at start: anything else
    /// that builds a host (a test, a second process) must not turn off the rule of a daemon
    /// that is running. It works beside the caller and does nothing without a recorded rule.
    pub fn remove_stale_tailscale_rule(&self) {
        if self.live.is_none() && tokio::runtime::Handle::try_current().is_ok() {
            tokio::spawn(tailscale::cleanup_stale(self.tailscale_marker.clone(), None));
        }
    }

    /// A picture of the page the agent is on, for a client that cannot show the browser
    /// window (a chat on a phone). `None` when there is nothing to show, when a conversation
    /// handoff tab reset is pending, or when `owner` is `Some` and another conversation owns
    /// (or claimed during capture) the managed browser; see `preview.rs`.
    pub async fn browser_preview(
        &self,
        owner: Option<&str>,
        cancel: &omakai_core::CancellationToken,
    ) -> Option<Preview> {
        if !self.enabled || self.cdp.has_pending_owner_reset() {
            return None;
        }
        let (before_owner, before_gen) = self.cdp.current_owner_and_gen();
        if let Some(expected) = owner
            && before_owner.as_deref() != Some(expected)
        {
            return None;
        }
        let shot = preview::capture(&self.cdp, cancel).await?;
        if self.cdp.has_pending_owner_reset() {
            return None;
        }
        let (after_owner, after_gen) = self.cdp.current_owner_and_gen();
        if after_gen != before_gen || after_owner != before_owner {
            return None;
        }
        if let Some(expected) = owner
            && after_owner.as_deref() != Some(expected)
        {
            return None;
        }
        Some(shot)
    }

    /// Unscoped preview capture (used when no channel owner check is requested).
    pub async fn preview(&self, cancel: &omakai_core::CancellationToken) -> Option<Preview> {
        self.browser_preview(None, cancel).await
    }

    /// True while a conversation handoff tab reset is pending (or failed closed).
    pub fn has_pending_owner_reset(&self) -> bool {
        self.cdp.has_pending_owner_reset()
    }

    /// Scope `fut` so every `browser__*` tool executed inside it knows the calling turn's
    /// conversation owner (`"<channel>"`, [`DESKTOP_BROWSER_OWNER`], or [`TRIGGER_BROWSER_OWNER`]).
    pub async fn with_turn_owner<F, T>(&self, owner: impl Into<String>, fut: F) -> T
    where
        F: std::future::Future<Output = T>,
    {
        TURN_BROWSER_OWNER.scope(owner.into(), fut).await
    }

    /// Register an active running turn (channel, desktop, or trigger) in the browser ownership
    /// registry for the lifetime of the returned [`BrowserTurnGuard`].
    pub fn register_turn(&self, owner: &str, cancel: omakai_core::CancellationToken) -> BrowserTurnGuard {
        self.cdp.register_turn(owner, cancel)
    }

    /// Synchronously check and acquire exclusive managed-browser ownership for `owner` before
    /// touching CDP, resetting managed browser tabs to `about:blank` across conversation handoffs.
    pub async fn acquire_browser_for_turn(
        &self,
        owner: &str,
        cancel: &omakai_core::CancellationToken,
    ) -> anyhow::Result<BrowserToolLease<'_>> {
        self.cdp.enter_tool_for_owner(owner, cancel).await
    }

    /// A channel turn began: record its cancellation token and `may_control` preference so
    /// `/browser`, `browser__share_live`, or `browser__*` tools can bind it to the viewer's
    /// Stop button without revoking another channel's idle viewer link on text-only turns.
    pub fn live_turn_started(&self, channel: &str, cancel: omakai_core::CancellationToken, may_control: bool) {
        self.cdp.record_turn_started(channel, cancel.clone(), may_control);
        if let Some(live) = &self.live {
            live.turn_started(channel, cancel, may_control);
        }
    }

    /// The channel's turn finished. Keeps the live-view link open across turns in the same
    /// conversation unless the turn was cancelled.
    pub fn live_turn_ended(&self, channel: &str) {
        if let Some(live) = &self.live {
            live.turn_ended(channel);
        } else {
            let _ = self.cdp.record_turn_ended(channel);
        }
    }

    /// The channel's conversation ended (e.g. `/new`, stop, or channel shutdown): its link
    /// stops working immediately and control taken through it goes back to the agent.
    pub fn live_session_ended(&self, channel: &str) {
        if let Some(live) = &self.live {
            live.session_ended(channel);
        } else {
            self.cdp.record_session_ended(channel);
        }
    }

    /// Update extra dynamically blocked origins (such as the union of all channels'
    /// `mini_app_origins`) so `browser__*` tools never operate on them.
    pub fn set_extra_blocked_origins(&self, origins: Vec<String>) {
        self.cdp.set_extra_blocked_origins(origins);
    }

    /// Register the channel delivery callback used by `browser__share_live`.
    pub fn set_live_share_sender(&self, sender: Arc<dyn LiveShareSender>) {
        *self.live_share.write().unwrap_or_else(|p| p.into_inner()) = Some(sender);
    }

    /// Canonical `https://host[:port]` origin of the live viewer server when active.
    pub fn live_public_origin(&self) -> Option<String> {
        self.live.as_ref()?.public_origin()
    }

    /// Configured `/s/<token>` browser sharing mode (`off`, `view`, or `takeover`).
    pub fn share_mode(&self) -> omakai_core::config::BrowserShareMode {
        self.cdp.share_mode()
    }

    /// True when `/s/<token>` browser viewer links are enabled and active.
    pub fn live_browser_share_enabled(&self) -> bool {
        self.enabled
            && self.cdp.share_mode() != omakai_core::config::BrowserShareMode::Off
            && !self.cdp.uses_external_browser()
            && self.live_public_origin().is_some()
    }

    /// True when another conversation currently holds a running turn or active control of the browser.
    pub fn is_live_busy_for(&self, channel: &str) -> bool {
        self.enabled && self.live.as_ref().is_some_and(|live| live.is_busy_for(channel))
    }

    /// Mint or reuse a `/s/<token>` viewer URL for `channel` on demand (`/browser` or
    /// `browser__share_live`), returning a typed [`EnsureViewerOutcome`] distinguishing
    /// `Busy` (another conversation owns the browser) from `Off`.
    pub async fn ensure_live_url_outcome(&self, channel: &str, may_control: bool) -> EnsureViewerOutcome {
        if !self.enabled {
            return EnsureViewerOutcome::Off;
        }
        let Some(live) = &self.live else {
            return EnsureViewerOutcome::Off;
        };
        live.ensure_viewer_url_outcome(channel, may_control).await
    }

    /// Mint or reuse a `/s/<token>` viewer URL for `channel` on demand (`/browser` or
    /// `browser__share_live`), even when continuous `previews` screenshots are off.
    pub async fn ensure_live_url(&self, channel: &str, may_control: bool) -> Option<String> {
        match self.ensure_live_url_outcome(channel, may_control).await {
            EnsureViewerOutcome::Ready(url) => Some(url),
            EnsureViewerOutcome::Busy | EnsureViewerOutcome::Off => None,
        }
    }

    /// The link to the live view for the channel's running turn, when the live view is on
    /// and reachable. Whoever opens it can watch the browser, so it goes only into the
    /// chat the turn came from.
    pub fn live_url(&self, channel: &str) -> Option<String> {
        if !self.enabled {
            return None;
        }
        self.live.as_ref()?.viewer_url(channel)
    }

    /// True when the person on `channel` currently has the live browser viewer open.
    pub fn has_live_viewer(&self, channel: &str) -> bool {
        self.enabled && self.live.as_ref().is_some_and(|live| live.has_active_viewer(channel))
    }

    /// Close any live-view sessions belonging to other conversations when `owner` (a channel
    /// name, or `None` for desktop/trigger) starts using the browser.
    pub fn live_browser_used_by(&self, owner: Option<&str>) {
        if let Some(live) = &self.live {
            live.close_other_sessions(owner);
        }
    }

    /// Register the callback invoked when a user submits or cancels a mobile Secure Store
    /// form (`/v/<token>`).
    pub fn set_secret_handler(&self, handler: SecretHandler) {
        if let Some(live) = &self.live {
            live.set_secret_handler(handler);
        }
    }

    /// Mint a single-use HTTPS link (`/v/<token>`) for a pending `vault__request` during a
    /// channel turn. Returns `None` when remote HTTPS serving is off or no handler is wired.
    pub fn secret_entry_url(&self, channel: &str, request: &omakai_proto::SecretRequest) -> Option<String> {
        if !self.vault_enabled {
            return None;
        }
        self.live.as_ref()?.secret_entry_url(channel, request)
    }

    /// Invalidate any pending mobile Secure Store link for `request_id`.
    pub fn revoke_secret_url(&self, request_id: &str) {
        if let Some(live) = &self.live {
            live.revoke_secret(request_id);
        }
    }

    /// Register the read-only Spaces/Artifacts provider for `/a/<token>`.
    pub fn set_artifact_provider(&self, provider: Arc<dyn ArtifactProvider>) {
        if let Some(live) = &self.live {
            live.set_artifact_provider(provider);
        }
    }

    /// Mint (or reuse) a scoped HTTPS viewer link (`/a/<token>`) for `channel` to one Space,
    /// with an optional artifact file to open first (e.g. `dashboard.html`). Nothing unless
    /// `[spaces] remote_view` is on.
    pub fn artifact_view_url(&self, channel: &str, space: &str, file: Option<&str>) -> Option<String> {
        if !self.remote_view {
            return None;
        }
        self.live.as_ref()?.artifact_view_url(channel, space, file)
    }

    /// End every artifact viewer link made for `channel`.
    pub fn revoke_artifact_links(&self, channel: &str) {
        if let Some(live) = &self.live {
            live.revoke_artifact_links(channel);
        }
    }

    /// Register the Wayland desktop provider for `/d/<token>`.
    pub fn set_desktop_provider(&self, provider: Arc<dyn DesktopProvider>) {
        if let Some(live) = &self.live {
            live.set_desktop_provider(provider);
        }
    }

    /// Mint (or reuse) a scoped HTTPS live desktop + voice link (`/d/<token>`) for `channel`.
    /// Returns `None` unless `[computer] enabled = true` and `remote_view = true`.
    pub fn desktop_view_url(&self, channel: &str, may_control: bool) -> Option<String> {
        if !self.desktop_remote_view {
            return None;
        }
        self.live.as_ref()?.desktop_view_url(channel, may_control)
    }

    /// End every live desktop viewer link made for `channel`.
    pub fn revoke_desktop_links(&self, channel: &str) {
        if let Some(live) = &self.live {
            live.revoke_desktop_links(channel);
        }
    }

    /// Update the live viewer's activity line (e.g. "Opening example.org...", "Reading page...").
    pub fn set_live_activity(&self, status: &str) {
        if let Some(live) = &self.live {
            live.set_activity(status);
        }
    }

    /// Register the approval-mode provider for `/s/<token>`.
    pub fn set_mode_provider(&self, provider: Arc<dyn ModeProvider>) {
        if let Some(live) = &self.live {
            live.set_mode_provider(provider);
        }
    }

    /// Register the owner-scoped approval provider for `/s/<token>`.
    pub fn set_approval_provider(&self, provider: Arc<dyn ApprovalProvider>) {
        if let Some(live) = &self.live {
            live.set_approval_provider(provider);
        }
    }

    /// Stop any managed Chromium process launched by Omakai itself and tear down live streaming.
    pub async fn shutdown(&self) {
        if let Some(live) = &self.live {
            live.shutdown().await;
        }
        self.cdp.shutdown().await;
    }
}

#[async_trait]
impl ToolProvider for BrowserHost {
    async fn tools(&self) -> Vec<Arc<dyn Tool>> {
        if !self.enabled {
            return vec![];
        }
        self.tools.clone()
    }
}
