//! Live browser view and remote takeover for a person in a chat (Telegram, WhatsApp).
//!
//! Serves a viewer page (`/s/<token>`) that long-polls `/s/<token>/frame?seq=N` for JPEG
//! frames of the managed browser, and lets the person "Take control" (the agent waits while
//! they tap, scroll and type on the page) or "Stop task" (cancel the turn).
//!
//! What keeps this safe:
//!
//! - Off by default: on with `omakaid --tailscale` (`[browser] tailscale = true`), which puts
//!   the server behind Tailscale Serve, or with `live_public_url`, the HTTPS address of the
//!   user's own reverse proxy. The server itself listens on loopback only.
//! - A link belongs to one conversation of one channel. It is made when a turn of that
//!   channel first shows the page and stays open between its turns. Each new turn gives it
//!   `TOKEN_TTL` more, but never past `LINK_MAX_AGE` from when it was made; it dies at once
//!   when the turn is stopped, the conversation ends (`/new`, `stop`, the model closing it)
//!   or another conversation starts using the browser. There is no link without a channel
//!   conversation, so none for a trigger or the desktop.
//! - The link is the only credential, and it passes through the chat service. Whoever holds
//!   it and can reach the address can watch, and can take control unless the channel is
//!   read-only. `docs/channels.md` says so; keep it true.
//! - The token is never logged and never written into a page or an error.
//! - With the vault on, `/v/<token>` is a form that takes one secret for one pending
//!   `vault__request` of a channel turn. It passes the same checks as the live view and
//!   stricter ones; see `handle_secret`.
//! - Never shows or controls a browser Omakai did not launch (`attach_existing`).
//! - Frames are captured only while a viewer is connected, and capturing changes nothing the
//!   agent remembers about the page.

use crate::cdp::CdpClient;
use crate::preview::{self, Preview};
use crate::tailscale::{self, TailscaleServe};
use omakai_core::CancellationToken;
use omakai_core::config::{BrowserConfig, BrowserShareMode};
use omakai_proto::SecretRequest;
use serde_json::{Value, json};
use std::future::Future;
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::{Notify, Semaphore, watch};

/// Where the server listens when `live_bind` is empty.
const DEFAULT_BIND: &str = "127.0.0.1:18443";
/// How long a link works after the last turn of its conversation began.
const TOKEN_TTL: Duration = Duration::from_secs(15 * 60);
/// How long a link works at most, counted from when it was made. New turns never move it
/// past this: a link sent in the morning must not still open the browser in the evening
/// because the owner kept chatting.
const LINK_MAX_AGE: Duration = Duration::from_secs(2 * 60 * 60);
/// How long a single-use mobile Secure Store link works before expiring.
const SECRET_TOKEN_TTL: Duration = Duration::from_secs(10 * 60);
/// How long a mobile Space artifact viewer link (`/a/<token>`) works before expiring.
const ARTIFACT_TOKEN_TTL: Duration = Duration::from_secs(30 * 60);
/// How long one opening of the artifact viewer can load raw files, and never past its link.
const ARTIFACT_VIEW_TTL: Duration = Duration::from_secs(30 * 60);
/// Openings of one artifact link that can load raw files at once. Past this the oldest ends.
const MAX_ARTIFACT_VIEWS: usize = 8;
/// Maximum concurrent artifact viewer links kept in memory.
const MAX_ARTIFACT_LINKS: usize = 32;
/// Keep capturing live frames for this long after the last request from a viewer.
const VIEWER_LEASE: Duration = Duration::from_secs(12);
/// Capture cadence while at least one viewer is watching.
const FRAME_INTERVAL: Duration = Duration::from_millis(250);
/// Maximum long-poll wait for a newer frame before returning 204.
const FRAME_POLL_WAIT: Duration = Duration::from_secs(4);
/// Maximum HTTP request head we will read.
const MAX_REQ_BYTES: usize = 8192;
/// Maximum HTTP POST body for control/input commands and for a Secure Store submission.
const MAX_BODY_BYTES: usize = 4096;
/// Maximum HTTP POST body for recorded voice audio on `/d/<token>/voice` (4 MiB).
const MAX_VOICE_BODY_BYTES: usize = 4 * 1024 * 1024;
/// Maximum concurrent live desktop links kept in memory.
const MAX_DESKTOP_LINKS: usize = 16;
/// Maximum finished or running async desktop voice/text jobs kept in memory.
const MAX_DESKTOP_JOBS: usize = 64;
/// How long a finished async desktop voice/text job stays pollable before pruning.
const DESKTOP_JOB_FINISHED_TTL: Duration = Duration::from_secs(120);
/// Read timeout for a voice upload on `/d/<token>/voice`.
const VOICE_BODY_LIMIT: Duration = Duration::from_secs(15);
/// Posts to one Secure Store link that may fail (no secret, not JSON, the vault refused)
/// before the link is withdrawn and its request cancelled.
const MAX_SECRET_ATTEMPTS: u8 = 5;
/// Connections served at once. A viewer uses two or three; the rest are turned away so a
/// peer that opens many cannot pile up tasks.
const MAX_CONNECTIONS: usize = 32;
/// The whole request head, and then the whole body, must arrive within these.
const HEAD_LIMIT: Duration = Duration::from_secs(5);
const BODY_LIMIT: Duration = Duration::from_secs(3);
/// One connection, start to finish (for normal fast routes).
const CONNECTION_LIMIT: Duration = Duration::from_secs(30);
/// Full turn + approval wait + TTS synthesis budget for `/d/<token>/voice`.
const DESKTOP_TURN_LIMIT: Duration = Duration::from_secs(300);
/// A takeover waits this long for a tool call in the middle of acting on the page.
const TAKEOVER_WAIT: Duration = Duration::from_secs(10);
/// Control goes back to the agent when the viewer that took it has been silent this long
/// (the page polls every few seconds while it is open).
const CONTROL_IDLE: Duration = Duration::from_secs(120);

/// Outcome of requesting an on-demand `/s/<token>` browser viewer URL for a conversation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EnsureViewerOutcome {
    /// A scoped viewer URL is ready for `owner`.
    Ready(String),
    /// Another conversation currently has an active running turn or takeover control of the browser.
    Busy,
    /// Live browser sharing is disabled (`share_mode = "off"`, external browser, or no public URL).
    Off,
}

#[derive(Clone)]
struct FrameState {
    seq: u64,
    owner_gen: u64,
    preview: Option<Preview>,
    activity: String,
}

/// One channel's live browser session, shared across turns in the same conversation so the
/// person can inspect and guide the browser between turns without the link expiring.
struct LiveTurn {
    /// The channel the session came from.
    owner: String,
    /// Monotonic ownership generation when `owner` acquired exclusive browser viewer access.
    owner_gen: u64,
    /// Present while a turn of `owner` is actively running; `None` while idle between turns.
    cancel: Option<CancellationToken>,
    /// False for a read-only channel (or when `share_mode = "view"`): its link shows the page
    /// and can stop a running turn, but cannot take control.
    may_control: bool,
    link: Option<Link>,
    /// Set when the person opens or polls this channel's live viewer; used to suppress
    /// redundant chat snapshot images while they are already watching live.
    viewer_until: Option<Instant>,
}

struct Link {
    token: String,
    created_at: Instant,
    expires_at: Instant,
}

#[derive(Default)]
struct TurnTable {
    list: Vec<LiveTurn>,
    active_owner: Option<String>,
    owner_gen: u64,
    applied_claim_gen: u64,
}

impl std::ops::Deref for TurnTable {
    type Target = Vec<LiveTurn>;

    fn deref(&self) -> &Self::Target {
        &self.list
    }
}

impl std::ops::DerefMut for TurnTable {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.list
    }
}

/// When a link made at `created_at` runs out, given a turn of its conversation began at
/// `now`: `TOKEN_TTL` later, but never past `LINK_MAX_AGE` from when it was made.
fn extended_expiry(created_at: Instant, now: Instant) -> Instant {
    (now + TOKEN_TTL).min(created_at + LINK_MAX_AGE)
}

fn extended_share_expiry(created_at: Instant, now: Instant, ttl: Duration) -> Instant {
    (now + ttl).min(created_at + LINK_MAX_AGE)
}

impl LiveTurn {
    fn alive(&self) -> bool {
        self.cancel.as_ref().is_none_or(|c| !c.is_cancelled())
    }

    fn running(&self) -> bool {
        self.cancel.as_ref().is_some_and(|c| !c.is_cancelled())
    }
}

/// Who holds the browser while the agent waits.
struct Control {
    owner: String,
    seen: Instant,
    /// The person did something on the page, so what the agent remembers of it is stale.
    acted: bool,
    /// The takeover this control holds, so giving it back never gives back another's.
    takeover: u64,
}

/// What a request with a valid token may do.
struct Access {
    owner: String,
    owner_gen: u64,
    cancel: Option<CancellationToken>,
    may_control: bool,
}

struct Public {
    url: String,
    origin: String,
}

/// One submission (or cancellation) from the mobile Secure Store form (`/v/<token>`).
/// It holds the secret, so it has no `Debug`: it must not reach a log line by accident.
#[derive(Clone)]
pub struct SecretSubmission {
    pub request: SecretRequest,
    pub cancelled: bool,
    pub username: Option<String>,
    pub secret: String,
    pub save: bool,
}

/// Callback invoked when the user submits or cancels a mobile Secure Store entry.
pub type SecretHandler =
    Arc<dyn Fn(SecretSubmission) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send>> + Send + Sync>;

/// One artifact file returned by [`ArtifactProvider`] for the mobile viewer (`/a/<token>`).
#[derive(Debug, Clone)]
pub struct ArtifactFile {
    pub content_type: &'static str,
    pub bytes: Vec<u8>,
}

/// Callback interface wired by `omakaid` so `/s/<token>` can inspect and switch approval mode
/// (`ask`, `auto`, `bypass`) without coupling `omakai-browser` to `omakaid`. Read-only channels
/// stay `read-only`.
pub trait ModeProvider: Send + Sync {
    fn approval_mode(&self, channel: &str, may_control: bool) -> String;
    fn set_approval_mode(&self, channel: &str, may_control: bool, mode: &str) -> Result<String, String>;
}

/// One pending approval shown in `/s/<token>` for its owning channel.
#[derive(Debug, Clone, serde::Serialize)]
pub struct LiveApproval {
    pub id: String,
    pub tool: String,
    pub summary: String,
    pub reason: String,
    pub always_ask: bool,
    pub allow_always: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub site: Option<String>,
}

/// Callback interface wired by `omakaid` so `/s/<token>` can display and resolve pending
/// approvals belonging strictly to the token's owning channel.
pub trait ApprovalProvider: Send + Sync {
    fn pending_approvals(&self, owner: &str) -> Vec<LiveApproval>;
    fn resolve_approval(
        &self,
        owner: &str,
        id: &str,
        decision: omakai_proto::Decision,
    ) -> Result<(), String>;
}

/// Read-only callback interface wired by `omakaid` so `/a/<token>` can serve one Space's
/// artifacts and diffs without coupling `omakai-browser` to `omakai-spaces`.
pub trait ArtifactProvider: Send + Sync {
    /// JSON payload `{ "space": ..., "artifacts": [...] }` for one Space.
    fn space_json(&self, space: &str) -> Option<Value>;
    /// Read one artifact file inside `space`'s `artifacts/` directory.
    fn read_file(&self, space: &str, file: &str) -> Option<ArtifactFile>;
    /// Unified diff text for one artifact file inside `space`.
    fn diff_file(&self, space: &str, file: &str) -> Option<String>;
}

/// One pending approval surfaced in the `/d/<token>` live desktop viewer.
#[derive(Debug, Clone, serde::Serialize)]
pub struct DesktopApproval {
    pub id: String,
    pub tool: String,
    pub summary: String,
    pub always_ask: bool,
    #[serde(default)]
    pub allow_always: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub site: Option<String>,
}

/// Response returned by [`DesktopProvider::submit_voice`] after transcribing / running a turn.
#[derive(Debug, Clone, serde::Serialize)]
pub struct DesktopVoiceReply {
    pub transcript: String,
    pub reply: String,
    pub steered: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub audio_base64: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub audio_mime: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tts_source: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tts_error: Option<String>,
}

/// Callback interface wired by `omakaid` so `/d/<token>` can stream the Wayland desktop,
/// handle touch-to-takeover input, answer approvals, and accept voice/text commands without
/// coupling `omakai-browser` to `omakai-computer` or `omakaid`.
#[async_trait::async_trait]
pub trait DesktopProvider: Send + Sync {
    async fn capture_jpeg(&self) -> Result<Vec<u8>, String>;
    fn active_window(&self) -> String;
    /// True whenever agent desktop mutations are paused (viewer takeover or emergency stop).
    fn is_paused(&self) -> bool;
    /// True while an explicit emergency stop is active.
    fn is_emergency_stopped(&self) -> bool;
    /// True only when `owner` currently holds an active viewer takeover lease
    /// (never while `EmergencyStopped` or `Idle`).
    fn can_viewer_inject(&self, owner: &str) -> bool;
    /// Acquire viewer takeover for `owner`. Refused while `EmergencyStopped` or held by another viewer.
    fn take_viewer_control(&self, owner: &str) -> Result<(), String>;
    /// Release viewer takeover held by `owner`, returning to `Idle`. Never clears `EmergencyStopped`.
    fn release_viewer_control(&self, owner: &str) -> Result<(), String>;
    /// Enter `EmergencyStopped`: pause desktop automation, cancel active turns, and deny remote input.
    fn emergency_stop(&self);
    /// Clear `EmergencyStopped` and resume desktop automation.
    fn resume_emergency_stop(&self);
    async fn dispatch_click(&self, owner: &str, nx: f64, ny: f64, button: &str, double: bool) -> Result<(), String>;
    async fn dispatch_scroll(&self, owner: &str, nx: f64, ny: f64, dx: f64, dy: f64) -> Result<(), String>;
    async fn dispatch_text(&self, owner: &str, text: &str) -> Result<(), String>;
    async fn dispatch_key(&self, owner: &str, combo: &str) -> Result<(), String>;
    /// Pending approvals scoped to `owner` (the authenticated `/d/<token>` channel).
    /// Returns empty when `owner` is `None`.
    fn pending_approvals(&self, owner: Option<&str>) -> Vec<DesktopApproval>;
    /// Answer a pending approval only when it belongs to `owner`.
    fn resolve_approval(
        &self,
        owner: Option<&str>,
        id: &str,
        decision: omakai_proto::Decision,
    ) -> Result<(), String>;
    async fn submit_voice(
        &self,
        channel: &str,
        may_control: bool,
        audio: Option<(Vec<u8>, String)>,
        text: Option<String>,
        want_tts: bool,
        cancel: CancellationToken,
    ) -> Result<DesktopVoiceReply, String>;
    fn stop_channel(&self, channel: &str);
}

enum DesktopJobState {
    Running,
    Done(DesktopVoiceReply),
    Failed(String),
}

struct DesktopJob {
    token: String,
    owner: String,
    created_at: Instant,
    finished_at: Option<Instant>,
    state: DesktopJobState,
}

struct DesktopInFlight {
    seq: u64,
    cancel: CancellationToken,
}

struct PendingDesktopLink {
    token: String,
    owner: String,
    may_control: bool,
    created_at: Instant,
    expires_at: Instant,
}

struct PendingArtifactLink {
    token: String,
    /// The channel the link was sent to, so starting fresh there or removing it ends the link.
    owner: String,
    space: String,
    expires_at: Instant,
    /// One key per opening of the viewer page, and when it ends. A raw file is served only
    /// under a key (`/a/<token>/raw/<key>/<file>`), and only the page is given one.
    views: Vec<(String, Instant)>,
}

struct PendingSecretLink {
    token: String,
    owner: String,
    request: SecretRequest,
    expires_at: Instant,
    /// A submission is with the vault right now. Set under the lock, so of two posts that
    /// arrive together exactly one goes on; the other is told the link was used.
    busy: bool,
    /// Posts that failed so far; see `MAX_SECRET_ATTEMPTS`.
    failed: u8,
}

pub(crate) struct Shared {
    cdp: Arc<CdpClient>,
    stop: CancellationToken,
    share_mode: BrowserShareMode,
    share_ttl: Duration,
    /// The address links are made with. Unset until Tailscale Serve is up.
    public: Mutex<Option<Public>>,
    /// Whether a request must carry a `Tailscale-User-Login` that is in `allowed_users`:
    /// always under Tailscale Serve, and whenever `live_allowed_users` is set. Only a
    /// `live_public_url` proxy with no `live_allowed_users` goes without.
    identity_required: bool,
    /// Lowercased `Tailscale-User-Login` names allowed to use `/s/<token>` and `/v/<token>`.
    /// While it is empty and `identity_required` is set, every request is refused.
    allowed_users: Mutex<Vec<String>>,
    local_origin: String,
    tailscale: Mutex<Option<TailscaleServe>>,
    /// `turns` and `control` are never held together: read what is needed from one, let
    /// go, then take the other. Two paths that nested them in opposite orders deadlocked.
    turns: Mutex<TurnTable>,
    control: Mutex<Option<Control>>,
    viewer_until: Mutex<Option<Instant>>,
    activity: Mutex<String>,
    wake_pump: Notify,
    frames_tx: watch::Sender<FrameState>,
    frames_rx: watch::Receiver<FrameState>,
    secret_handler: Mutex<Option<SecretHandler>>,
    secrets: Mutex<Vec<PendingSecretLink>>,
    artifact_provider: Mutex<Option<Arc<dyn ArtifactProvider>>>,
    artifacts: Mutex<Vec<PendingArtifactLink>>,
    mode_provider: Mutex<Option<Arc<dyn ModeProvider>>>,
    approval_provider: Mutex<Option<Arc<dyn ApprovalProvider>>>,
    desktop_provider: Mutex<Option<Arc<dyn DesktopProvider>>>,
    desktop_links: Mutex<Vec<PendingDesktopLink>>,
    desktop_control: Mutex<Option<(String, Instant)>>,
    desktop_jobs: Mutex<std::collections::HashMap<String, DesktopJob>>,
    desktop_in_flight: Mutex<std::collections::HashMap<String, DesktopInFlight>>,
    desktop_in_flight_seq: std::sync::atomic::AtomicU64,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

impl Shared {
    fn share_enabled(&self) -> bool {
        self.share_mode != BrowserShareMode::Off
    }

    fn takeover_enabled(&self) -> bool {
        self.share_mode == BrowserShareMode::Takeover
    }

    fn current_owner_gen(&self) -> u64 {
        lock(&self.turns).owner_gen
    }

    pub(crate) fn is_controlled_by_other(&self, owner: &str) -> bool {
        lock(&self.control).as_ref().is_some_and(|c| c.owner != owner)
    }

    pub(crate) fn has_other_running_live_turn(&self, owner: &str) -> bool {
        lock(&self.turns).list.iter().any(|t| t.owner != owner && t.running())
    }

    fn is_busy_for(&self, owner: &str) -> bool {
        self.cdp.is_busy_for_owner(owner)
    }

    fn broadcast_meta(&self) {
        let activity = lock(&self.activity).clone();
        self.frames_tx.send_modify(|f| {
            f.seq = f.seq.saturating_add(1);
            f.activity = activity;
        });
    }

    fn set_activity(&self, label: &str) {
        *lock(&self.activity) = label.to_string();
        self.broadcast_meta();
    }

    /// The turn a token belongs to, when the token is current, sharing is enabled, and
    /// `owner` still holds the current ownership generation.
    fn access(&self, candidate: &str) -> Option<Access> {
        if !self.share_enabled() {
            return None;
        }
        let now = Instant::now();
        let turns = lock(&self.turns);
        let current_gen = turns.owner_gen;
        let active_owner = turns.active_owner.as_deref();
        turns.list.iter().find_map(|turn| {
            let link = turn.link.as_ref()?;
            // Compare first, whatever the state, so timing says nothing about the turn.
            let same = constant_time_eq(link.token.as_bytes(), candidate.as_bytes());
            (same
                && turn.alive()
                && link.expires_at > now
                && turn.owner_gen == current_gen
                && active_owner == Some(turn.owner.as_str()))
            .then(|| Access {
                owner: turn.owner.clone(),
                owner_gen: turn.owner_gen,
                cancel: turn.cancel.clone().or_else(|| self.cdp.active_cancel_for(&turn.owner)),
                may_control: turn.may_control && self.takeover_enabled(),
            })
        })
    }

    fn controlled_by(&self, owner: &str) -> bool {
        self.cdp.is_taken_over() && lock(&self.control).as_ref().is_some_and(|c| c.owner == owner)
    }

    /// Give the browser back to the agent. What the person did may have changed any page,
    /// so the agent's refs and page addresses are dropped first: its next click or key
    /// press fails closed until it looks at the page again.
    fn release_control(&self) {
        let Some(held) = lock(&self.control).take() else {
            return;
        };
        if held.acted {
            self.cdp.clear_snapshots();
        }
        self.cdp.release_takeover(held.takeover);
    }

    /// Take control back when the turn it was taken in is over, its link ran out, or the
    /// viewer went away. Otherwise a closed phone would hold the agent forever.
    fn expire_control(&self, idle: Duration) {
        let Some((owner, silent)) = lock(&self.control).as_ref().map(|c| (c.owner.clone(), c.seen.elapsed() > idle)) else {
            return;
        };
        let now = Instant::now();
        let turn_open = {
            let turns = lock(&self.turns);
            let current_gen = turns.owner_gen;
            turns.active_owner.as_deref() == Some(owner.as_str())
                && turns.list.iter().any(|t| {
                    t.owner == owner
                        && t.owner_gen == current_gen
                        && t.alive()
                        && t.link.as_ref().is_some_and(|l| l.expires_at > now)
                })
        };
        // Whoever held control when this began: a holder that changed in between is left
        // for the next pass.
        let stale = (!turn_open || silent) && lock(&self.control).as_ref().is_some_and(|c| c.owner == owner);
        if stale {
            self.release_control();
            self.broadcast_meta();
        }
    }

    /// End `owner`'s live view: its link stops working at once, waiting frame polls wake,
    /// and control goes back to the agent.
    fn end_session(&self, owner: &str) {
        self.cdp.record_session_ended(owner);
        let (cleared_owner, new_gen) = {
            let mut turns = lock(&self.turns);
            let before = turns.list.len();
            turns.list.retain(|t| t.owner != owner);
            let removed = turns.list.len() != before;
            let was_active = turns.active_owner.as_deref() == Some(owner);
            if was_active || (removed && turns.list.is_empty()) {
                turns.owner_gen = turns.owner_gen.saturating_add(1);
                if was_active {
                    turns.active_owner = None;
                }
            }
            (was_active || removed, turns.owner_gen)
        };
        lock(&self.secrets).retain(|s| s.owner != owner);
        let held = lock(&self.control).as_ref().is_some_and(|c| c.owner == owner);
        if held {
            self.release_control();
        }
        if cleared_owner {
            let activity = lock(&self.activity).clone();
            // Wake any in-flight `/frame` long-polls immediately and drop the previous
            // conversation's last frame so the next conversation never opens on it.
            self.frames_tx.send_modify(|f| {
                f.seq = f.seq.saturating_add(1);
                f.owner_gen = new_gen;
                f.preview = None;
                f.activity = activity;
            });
        }
    }

    pub(crate) fn apply_non_channel_claim(&self, claim_gen: u64) {
        let (changed, new_gen, left) = {
            let mut turns = lock(&self.turns);
            if claim_gen < turns.applied_claim_gen {
                return;
            }
            turns.applied_claim_gen = claim_gen;
            let other_running = turns.list.iter().any(|t| t.running());
            if other_running {
                let before = turns.list.len();
                turns.list.retain(|t| t.running());
                let closed = turns.list.len() != before;
                let left = turns.list.iter().map(|t| t.owner.clone()).collect::<Vec<_>>();
                (closed, turns.owner_gen, left)
            } else {
                let had_any = !turns.list.is_empty() || turns.active_owner.is_some();
                turns.list.clear();
                if had_any {
                    turns.owner_gen = turns.owner_gen.saturating_add(1);
                    turns.active_owner = None;
                }
                (had_any, turns.owner_gen, Vec::new())
            }
        };
        let orphaned = lock(&self.control).as_ref().is_some_and(|c| !left.contains(&c.owner));
        if orphaned {
            self.release_control();
        }
        if changed {
            let activity = lock(&self.activity).clone();
            self.frames_tx.send_modify(|f| {
                f.seq = f.seq.saturating_add(1);
                f.owner_gen = new_gen;
                f.preview = None;
                f.activity = activity;
            });
        }
    }

    pub(crate) fn apply_channel_tool_claim(
        &self,
        owner: &str,
        claim_gen: u64,
        active_turn: Option<(CancellationToken, bool)>,
    ) {
        if !self.share_enabled() {
            return;
        }
        let takeover_enabled = self.takeover_enabled();
        let (changed, new_gen) = {
            let mut turns = lock(&self.turns);
            if claim_gen < turns.applied_claim_gen {
                return;
            }
            turns.applied_claim_gen = claim_gen;
            let before = turns.list.len();
            turns.list.retain(|t| t.owner == owner);
            let closed_other = turns.list.len() != before;
            let switched = turns.active_owner.as_deref() != Some(owner);
            if switched || closed_other {
                turns.owner_gen = turns.owner_gen.saturating_add(1);
                turns.active_owner = Some(owner.to_string());
            }
            let owner_gen = turns.owner_gen;
            if let Some((cancel, may_ctrl)) = active_turn {
                let effective_may_ctrl = may_ctrl && takeover_enabled;
                match turns.list.iter().position(|t| t.owner == owner && t.alive()) {
                    Some(at) => {
                        turns.list[at].owner_gen = owner_gen;
                        turns.list[at].cancel = Some(cancel);
                        turns.list[at].may_control = effective_may_ctrl;
                    }
                    None => {
                        turns.list.retain(|t| t.owner != owner);
                        turns.list.push(LiveTurn {
                            owner: owner.to_string(),
                            owner_gen,
                            cancel: Some(cancel),
                            may_control: effective_may_ctrl,
                            link: None,
                            viewer_until: None,
                        });
                    }
                }
            }
            (switched || closed_other, owner_gen)
        };
        let orphaned = lock(&self.control).as_ref().is_some_and(|c| c.owner != owner);
        if orphaned {
            self.release_control();
        }
        if changed {
            let activity = lock(&self.activity).clone();
            self.frames_tx.send_modify(|f| {
                f.seq = f.seq.saturating_add(1);
                f.owner_gen = new_gen;
                f.preview = None;
                f.activity = activity;
            });
        }
    }

    fn user_allowed(&self, header: Option<&str>) -> bool {
        login_allowed(self.identity_required, &lock(&self.allowed_users), header)
    }

    fn touch(&self, owner: &str) {
        let lease = Instant::now() + VIEWER_LEASE;
        *lock(&self.viewer_until) = Some(lease);
        for turn in lock(&self.turns).iter_mut() {
            if turn.owner == owner {
                turn.viewer_until = Some(lease);
            }
        }
        if let Some(control) = lock(&self.control).as_mut()
            && control.owner == owner
        {
            control.seen = Instant::now();
        }
        self.wake_pump.notify_one();
    }

    fn touch_desktop_control(&self, owner: &str, now: Instant) {
        if let Some((holder, seen)) = lock(&self.desktop_control).as_mut()
            && holder == owner
        {
            *seen = now;
        }
    }

    fn cancel_desktop_channel_jobs(&self, owner: &str) {
        if let Some(in_flight) = lock(&self.desktop_in_flight).remove(owner) {
            in_flight.cancel.cancel();
        }
        lock(&self.desktop_jobs).retain(|_, j| j.owner != owner);
    }

    fn revoke_desktop_owner(&self, owner: &str) {
        let mut links = lock(&self.desktop_links);
        links.retain(|l| l.owner != owner);
        self.cleanup_desktop_owner(owner);
    }

    // Hold desktop_links through cleanup so a replacement link cannot lose its new lease.
    fn cleanup_desktop_owner(&self, owner: &str) {
        {
            let mut ctrl = lock(&self.desktop_control);
            if ctrl.as_ref().is_some_and(|(holder, _)| holder == owner) {
                *ctrl = None;
            }
        }
        self.cancel_desktop_channel_jobs(owner);
        let provider = lock(&self.desktop_provider).clone();
        if let Some(provider) = provider {
            let _ = provider.release_viewer_control(owner);
        }
    }

    fn remove_expired_desktop_links(&self, links: &mut Vec<PendingDesktopLink>, now: Instant) {
        links.retain(|link| {
            if link.expires_at > now {
                return true;
            }
            self.cleanup_desktop_owner(&link.owner);
            false
        });
    }

    /// A silent viewer loses control even if its link is still valid.
    fn expire_desktop(&self, now: Instant, idle: Duration) {
        let mut links = lock(&self.desktop_links);
        self.remove_expired_desktop_links(&mut links, now);
        {
            let mut ctrl = lock(&self.desktop_control);
            if let Some((holder, seen)) = ctrl.as_ref()
                && now.saturating_duration_since(*seen) > idle
            {
                if let Some(provider) = lock(&self.desktop_provider).clone() {
                    let _ = provider.release_viewer_control(holder);
                }
                *ctrl = None;
            }
        }
        let mut jobs = lock(&self.desktop_jobs);
        jobs.retain(|_, j| {
            if !links.iter().any(|l| constant_time_eq(l.token.as_bytes(), j.token.as_bytes())) {
                return false;
            }
            if now.saturating_duration_since(j.created_at) >= TOKEN_TTL {
                return false;
            }
            if let Some(done_at) = j.finished_at
                && now.saturating_duration_since(done_at) >= DESKTOP_JOB_FINISHED_TTL
            {
                return false;
            }
            true
        });
    }
}

/// Removes `owner` from `desktop_in_flight` on drop unless superseded by a newer sequence number.
struct DesktopInFlightGuard {
    shared: Arc<Shared>,
    owner: String,
    seq: u64,
}

impl Drop for DesktopInFlightGuard {
    fn drop(&mut self) {
        let mut map = lock(&self.shared.desktop_in_flight);
        if map.get(&self.owner).is_some_and(|e| e.seq == self.seq) {
            map.remove(&self.owner);
        }
    }
}

pub(crate) struct LiveServer {
    shared: Arc<Shared>,
}

/// Whether a request with this `Tailscale-User-Login` may use the live view. When a login is
/// required, a missing or malformed header and an empty list are refusals: a request that
/// did not come through Tailscale Serve (straight to the loopback port, or through Funnel)
/// carries no login, and a list nobody could fill must not mean "everyone".
fn login_allowed(required: bool, allowed: &[String], header: Option<&str>) -> bool {
    if !required {
        return true;
    }
    let Some(login) = header.and_then(tailscale::normalize_login) else {
        return false;
    };
    allowed.iter().any(|u| u == &login)
}

impl LiveServer {
    /// Start the live view when `tailscale` is on or `live_public_url` is set. A setup that
    /// cannot work is logged with what to change and leaves the live view off; the daemon
    /// still starts. Reaching Tailscale happens beside the caller, never in its way.
    pub(crate) fn maybe_start(config: &BrowserConfig, cdp: Arc<CdpClient>, marker: PathBuf) -> Option<Arc<Self>> {
        let explicit_public = config.live_public_url.trim();
        if !config.tailscale && explicit_public.is_empty() {
            return None;
        }
        let bind = match config.live_bind.trim() {
            "" => DEFAULT_BIND,
            bind => bind,
        };
        let addr = match check_bind(bind) {
            Ok(addr) => addr,
            Err(why) => {
                tracing::warn!("live browser view is off: {why}");
                return None;
            }
        };
        let public = if explicit_public.is_empty() {
            None
        } else {
            match check_public_url(explicit_public) {
                Ok(public) => Some(public),
                Err(why) => {
                    tracing::warn!("live browser view is off: {why}");
                    return None;
                }
            }
        };

        let std_listener = match std::net::TcpListener::bind(addr) {
            Ok(l) => l,
            Err(e) => {
                tracing::warn!("live browser view is off: cannot listen on {addr}: {e}. Set another port in `live_bind` under [browser] in config.toml.");
                return None;
            }
        };
        if let Err(e) = std_listener.set_nonblocking(true) {
            tracing::warn!("live browser view is off: cannot set up the socket on {addr}: {e}");
            return None;
        }
        let bound = std_listener.local_addr().unwrap_or(addr);
        let listener = match TcpListener::from_std(std_listener) {
            Ok(l) => l,
            Err(e) => {
                tracing::warn!("live browser view is off: cannot listen on {bound}: {e}");
                return None;
            }
        };

        let stop = CancellationToken::new();
        let (frames_tx, frames_rx) = watch::channel(FrameState {
            seq: 0,
            owner_gen: 0,
            preview: None,
            activity: "Completed".into(),
        });
        let needs_tailscale = public.is_none();
        let configured_users: Vec<String> = config.live_allowed_users.iter().filter_map(|u| tailscale::normalize_login(u)).collect();
        if configured_users.len() != config.live_allowed_users.len() {
            tracing::warn!(
                "some entries of `live_allowed_users` under [browser] in config.toml are not Tailscale logins and are ignored. Write each as the login Tailscale shows, like `you@example.com`."
            );
        }
        // A list that was written but holds no usable login still asks for one: nobody gets in.
        let identity_required = needs_tailscale || !config.live_allowed_users.is_empty();
        if identity_required && !needs_tailscale {
            tracing::warn!(
                "`live_allowed_users` is checked against the `Tailscale-User-Login` header your proxy sends. It protects the live view only if the proxy sets that header itself and drops the one a client sends, as Tailscale Serve does."
            );
        }
        // Under Tailscale Serve with no list, the owner of this machine is the list.
        let need_owner = configured_users.is_empty();
        let share_ttl = Duration::from_secs(config.share_ttl_secs.clamp(30, 7200));
        let shared = Arc::new(Shared {
            cdp,
            stop: stop.clone(),
            share_mode: config.share_mode,
            share_ttl,
            public: Mutex::new(public),
            identity_required,
            allowed_users: Mutex::new(configured_users),
            local_origin: format!("http://{bound}"),
            tailscale: Mutex::new(None),
            turns: Mutex::new(TurnTable::default()),
            control: Mutex::new(None),
            viewer_until: Mutex::new(None),
            activity: Mutex::new("Completed".into()),
            wake_pump: Notify::new(),
            frames_tx,
            frames_rx,
            secret_handler: Mutex::new(None),
            secrets: Mutex::new(Vec::new()),
            artifact_provider: Mutex::new(None),
            artifacts: Mutex::new(Vec::new()),
            mode_provider: Mutex::new(None),
            approval_provider: Mutex::new(None),
            desktop_provider: Mutex::new(None),
            desktop_links: Mutex::new(Vec::new()),
            desktop_control: Mutex::new(None),
            desktop_jobs: Mutex::new(std::collections::HashMap::new()),
            desktop_in_flight: Mutex::new(std::collections::HashMap::new()),
            desktop_in_flight_seq: std::sync::atomic::AtomicU64::new(1),
        });
        shared.cdp.attach_live(Arc::downgrade(&shared));
        tracing::info!(bind = %bound, tailscale = needs_tailscale, "live browser view listening");

        if needs_tailscale {
            let shared = shared.clone();
            let port = config.tailscale_port;
            tokio::spawn(async move {
                let local = bound.to_string();
                let started = tokio::select! {
                    _ = shared.stop.cancelled() => return,
                    started = TailscaleServe::start(&local, port, marker, need_owner) => started,
                };
                match started.and_then(|ts| check_public_url(ts.public_url()).map(|public| (ts, public)).map_err(anyhow::Error::msg)) {
                    Ok((ts, public)) => {
                        if shared.stop.is_cancelled() {
                            ts.stop().await;
                            return;
                        }
                        // Lock access to the node owner's Tailscale login before publishing
                        // `public`, unless the user explicitly configured `live_allowed_users`.
                        // `start` refuses a machine with no owner when the list is empty, and
                        // an empty list refuses every request, so no link is ever open to all.
                        {
                            let mut allowed = lock(&shared.allowed_users);
                            if allowed.is_empty()
                                && let Some(owner) = ts.owner_login()
                            {
                                allowed.push(owner.to_string());
                                tracing::info!(owner = %owner, "live browser view restricted to Tailscale user");
                            }
                        }
                        tracing::info!(public_url = %public.url, "live browser view is reachable on the tailnet");
                        *lock(&shared.public) = Some(public);
                        *lock(&shared.tailscale) = Some(ts);
                    }
                    Err(e) => tracing::warn!("live browser view is off: {e:#}"),
                }
            });
        } else {
            // Custom `live_public_url` replaced Tailscale Serve: clean up any leftover Serve rule.
            tokio::spawn(tailscale::cleanup_stale(marker, None));
        }

        let conns = Arc::new(Semaphore::new(MAX_CONNECTIONS));
        let accept_shared = shared.clone();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = accept_shared.stop.cancelled() => break,
                    accepted = listener.accept() => {
                        let Ok((stream, _)) = accepted else { continue };
                        // Full: the connection is closed at once instead of queued.
                        let Ok(permit) = conns.clone().try_acquire_owned() else { continue };
                        let shared = accept_shared.clone();
                        tokio::spawn(async move {
                            let _permit = permit;
                            handle_conn(stream, shared).await;
                        });
                    }
                }
            }
        });

        let pump_shared = shared.clone();
        tokio::spawn(async move { frame_pump(pump_shared).await });

        let watch_shared = shared.clone();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = watch_shared.stop.cancelled() => break,
                    _ = tokio::time::sleep(Duration::from_secs(1)) => {
                        let now = Instant::now();
                        watch_shared.expire_control(CONTROL_IDLE);
                        watch_shared.expire_desktop(now, CONTROL_IDLE);
                        expire_secrets(&watch_shared, now).await;
                        expire_artifacts(&watch_shared, now);
                    }
                }
            }
        });

        Some(Arc::new(Self { shared }))
    }

    /// A channel turn began: record its cancellation token in the running-turn registry, and
    /// if `owner` already holds `active_owner`, refresh its `LiveTurn` and link expiry.
    /// Text-only turns on other channels never claim `active_owner` or revoke an idle viewer link.
    pub(crate) fn turn_started(&self, owner: &str, cancel: CancellationToken, may_control: bool) {
        self.turn_started_at(owner, cancel, may_control, Instant::now());
    }

    /// `now` is given so a test can let hours pass.
    fn turn_started_at(&self, owner: &str, cancel: CancellationToken, may_control: bool, now: Instant) {
        self.shared.cdp.record_turn_started(owner, cancel.clone(), may_control);
        lock(&self.shared.secrets).retain(|s| s.owner != owner);
        if !self.shared.share_enabled() {
            return;
        }
        let effective_may_control = may_control && self.shared.takeover_enabled();
        let share_ttl = self.shared.share_ttl;
        let ran_out = {
            let mut turns = lock(&self.shared.turns);
            if turns.active_owner.as_deref() != Some(owner) {
                // Leave any other channel's idle `/browser` viewer link undisturbed until `owner`
                // actually calls `/browser`, `browser__share_live`, `viewer_url`, or a `browser__*` tool.
                return;
            }
            let owner_gen = turns.owner_gen;
            let live = turns
                .list
                .iter()
                .position(|t| t.owner == owner && t.alive() && t.link.as_ref().is_none_or(|l| l.expires_at > now));
            match live {
                Some(at) => {
                    let existing = &mut turns.list[at];
                    existing.owner_gen = owner_gen;
                    existing.cancel = Some(cancel);
                    existing.may_control = effective_may_control;
                    if let Some(link) = existing.link.as_mut() {
                        link.expires_at = extended_share_expiry(link.created_at, now, share_ttl);
                    }
                    false
                }
                None => {
                    let before = turns.list.len();
                    turns.list.retain(|t| t.owner != owner);
                    let ran_out = turns.list.len() != before;
                    turns.list.push(LiveTurn {
                        owner: owner.to_string(),
                        owner_gen,
                        cancel: Some(cancel),
                        may_control: effective_may_control,
                        link: None,
                        viewer_until: None,
                    });
                    ran_out
                }
            }
        };
        // Control taken through the old link does not pass to the new session.
        if ran_out && lock(&self.shared.control).as_ref().is_some_and(|c| c.owner == owner) {
            self.shared.release_control();
        }
        self.shared.broadcast_meta();
    }

    /// Another conversation (`keep_owner`, or the desktop or a trigger when `None`) started
    /// using the browser: close every other idle live view when the browser is not busy.
    pub(crate) fn close_other_sessions(&self, keep_owner: Option<&str>) {
        match keep_owner {
            Some(owner) => {
                if let Ok((claim_gen, active_turn)) = self.shared.cdp.try_claim_for_viewer(owner) {
                    self.shared.apply_channel_tool_claim(owner, claim_gen, active_turn);
                    self.shared.broadcast_meta();
                }
            }
            None => {
                if let Ok(claim_gen) = self.shared.cdp.try_claim_for_non_channel(crate::DESKTOP_BROWSER_OWNER) {
                    self.shared.apply_non_channel_claim(claim_gen);
                    self.shared.broadcast_meta();
                }
            }
        }
    }

    /// A turn finished. Pending Secure Store links for the turn are revoked immediately.
    /// If the turn was cancelled, the live-view session ends immediately too; otherwise the
    /// live-view link stays open across turns in the same conversation until it runs out
    /// (`TOKEN_TTL`, `LINK_MAX_AGE`) or `session_ended` (e.g. `/new` or shutdown) so the user
    /// can watch or guide the browser between turns.
    pub(crate) fn turn_ended(&self, owner: &str) {
        let reg_cancelled = self.shared.cdp.record_turn_ended(owner);
        lock(&self.shared.secrets).retain(|s| s.owner != owner);
        let (had_turn, was_cancelled) = {
            let mut turns = lock(&self.shared.turns);
            let mut found = false;
            let mut cancelled = false;
            for turn in turns.iter_mut().filter(|t| t.owner == owner) {
                found = true;
                if turn.cancel.as_ref().is_some_and(|c| c.is_cancelled()) {
                    cancelled = true;
                } else {
                    turn.cancel = None;
                }
            }
            (found, cancelled || (found && reg_cancelled))
        };
        if was_cancelled {
            self.session_ended(owner);
            return;
        }
        // Release any active takeover from the finished turn so the next turn starts unblocked;
        // the viewer link stays open so the person can still watch or tap Take control again.
        let held = lock(&self.shared.control).as_ref().is_some_and(|c| c.owner == owner);
        if held {
            self.shared.release_control();
        }
        if had_turn || held {
            self.shared.broadcast_meta();
        }
    }

    /// End the channel's conversation live-view session (on `/new`, stop/cancel, or channel
    /// shutdown): its link stops working at once and control goes back to the agent.
    pub(crate) fn session_ended(&self, owner: &str) {
        self.shared.end_session(owner);
        self.shared.broadcast_meta();
    }

    /// Canonical `https://host[:port]` origin of the live viewer server when an HTTPS public
    /// URL is active (`--tailscale` or `live_public_url`).
    pub(crate) fn public_origin(&self) -> Option<String> {
        let base = lock(&self.shared.public).as_ref().map(|p| p.url.clone())?;
        let parsed = reqwest::Url::parse(&base).ok()?;
        if parsed.scheme() != "https" {
            return None;
        }
        let host = parsed.host_str()?.to_ascii_lowercase();
        Some(match parsed.port() {
            Some(port) if port != 443 => format!("https://{host}:{port}"),
            _ => format!("https://{host}"),
        })
    }

    /// True when another conversation currently owns a running turn or active browser control.
    pub(crate) fn is_busy_for(&self, owner: &str) -> bool {
        self.shared.share_enabled()
            && !self.shared.cdp.uses_external_browser()
            && lock(&self.shared.public).is_some()
            && self.shared.is_busy_for(owner)
    }

    /// Mint or reuse a `/s/<token>` viewer URL for `owner` on demand (e.g. `/browser` while
    /// idle or `browser__share_live` when `previews = false`). Refuses with [`EnsureViewerOutcome::Busy`]
    /// if another conversation is actively running a browser turn or holding browser control, and
    /// [`EnsureViewerOutcome::Off`] when `share_mode = "off"`, using an external browser, or
    /// no public URL is active. Resets managed browser tabs to `about:blank` on conversation handoff.
    pub(crate) async fn ensure_viewer_url_outcome(&self, owner: &str, may_control: bool) -> EnsureViewerOutcome {
        if !self.shared.share_enabled() || self.shared.cdp.uses_external_browser() {
            return EnsureViewerOutcome::Off;
        }
        let Some(base) = lock(&self.shared.public).as_ref().map(|p| p.url.clone()) else {
            return EnsureViewerOutcome::Off;
        };
        let Ok((claim_gen, active_turn)) = self.shared.cdp.try_claim_for_viewer(owner) else {
            return EnsureViewerOutcome::Busy;
        };
        let effective_may_control = may_control && self.shared.takeover_enabled();
        let share_ttl = self.shared.share_ttl;
        let now = Instant::now();
        let running_cancel = active_turn.map(|(c, _)| c);
        let (token, expired_old_link, changed_owner, new_gen) = {
            let mut turns = lock(&self.shared.turns);
            if self.shared.stop.is_cancelled() {
                return EnsureViewerOutcome::Off;
            }
            if claim_gen < turns.applied_claim_gen {
                return EnsureViewerOutcome::Busy;
            }
            turns.applied_claim_gen = claim_gen;
            let before = turns.list.len();
            turns.list.retain(|t| t.owner == owner);
            let closed_other = turns.list.len() != before;
            let switched = turns.active_owner.as_deref() != Some(owner);
            if switched || closed_other {
                turns.owner_gen = turns.owner_gen.saturating_add(1);
                turns.active_owner = Some(owner.to_string());
            }
            let owner_gen = turns.owner_gen;
            // Match any alive turn for `owner` (even if its previous link expired mid-turn!)
            // and populate `turn.cancel` from `running_turns` whenever `owner` has a running turn.
            let idx = match turns.list.iter().position(|t| t.owner == owner && t.alive()) {
                Some(at) => {
                    turns.list[at].owner_gen = owner_gen;
                    turns.list[at].may_control = effective_may_control;
                    if running_cancel.is_some() {
                        turns.list[at].cancel = running_cancel;
                    }
                    at
                }
                None => {
                    turns.list.retain(|t| t.owner != owner);
                    turns.list.push(LiveTurn {
                        owner: owner.to_string(),
                        owner_gen,
                        cancel: running_cancel,
                        may_control: effective_may_control,
                        link: None,
                        viewer_until: None,
                    });
                    turns.list.len() - 1
                }
            };
            let turn = &mut turns.list[idx];
            let (token, had_expired) = match &mut turn.link {
                Some(link) if link.expires_at > now => {
                    link.expires_at = extended_share_expiry(link.created_at, now, share_ttl);
                    (link.token.clone(), false)
                }
                slot => {
                    let had_expired = slot.is_some();
                    let Some(token) = new_token() else {
                        return EnsureViewerOutcome::Off;
                    };
                    *slot = Some(Link {
                        token: token.clone(),
                        created_at: now,
                        expires_at: extended_share_expiry(now, now, share_ttl),
                    });
                    (token, had_expired)
                }
            };
            (token, had_expired, switched || closed_other, owner_gen)
        };
        let release_ctrl = lock(&self.shared.control)
            .as_ref()
            .is_some_and(|c| c.owner != owner || expired_old_link);
        if release_ctrl {
            self.shared.release_control();
        }
        if changed_owner {
            let activity = lock(&self.shared.activity).clone();
            self.shared.frames_tx.send_modify(|f| {
                f.seq = f.seq.saturating_add(1);
                f.owner_gen = new_gen;
                f.preview = None;
                f.activity = activity;
            });
        }
        if let Err(err) = self.shared.cdp.flush_pending_owner_reset(&self.shared.stop).await {
            tracing::warn!(owner = %owner, "failed to reset managed browser tabs during live view handoff: {err:#}");
            self.shared.end_session(owner);
            return EnsureViewerOutcome::Off;
        }
        if self.shared.stop.is_cancelled() {
            return EnsureViewerOutcome::Off;
        }
        EnsureViewerOutcome::Ready(format!("{base}/s/{token}"))
    }

    /// Mint or reuse a `/s/<token>` viewer URL for `owner` on demand, returning `None` when
    /// live sharing is off or busy in another conversation.
    #[cfg(test)]
    pub(crate) async fn ensure_viewer_url(&self, owner: &str, may_control: bool) -> Option<String> {
        match self.ensure_viewer_url_outcome(owner, may_control).await {
            EnsureViewerOutcome::Ready(url) => Some(url),
            EnsureViewerOutcome::Busy | EnsureViewerOutcome::Off => None,
        }
    }

    /// The link for the channel's current viewer session or running turn: reuses or mints the
    /// link when `owner` already holds undisturbed `active_owner` viewer ownership (including
    /// the deferred post-turn final picture sent immediately after `turn_ended`), or claims
    /// viewer ownership when `owner` has a running turn and the browser is idle.
    /// Nothing when `owner` neither owns the current viewer session nor has a running turn,
    /// when `share_mode = "off"`, when another conversation owns the browser, when using an
    /// external browser, or when no public URL is active.
    pub(crate) fn viewer_url(&self, owner: &str) -> Option<String> {
        if !self.shared.share_enabled() || self.shared.cdp.uses_external_browser() {
            return None;
        }
        let base = lock(&self.shared.public).as_ref().map(|p| p.url.clone())?;
        let now = Instant::now();
        let share_ttl = self.shared.share_ttl;
        let takeover_enabled = self.shared.takeover_enabled();
        if let Some((claim_gen, active_turn)) = self.shared.cdp.undisturbed_viewer_owner(owner) {
            let existing = {
                let mut turns = lock(&self.shared.turns);
                if claim_gen >= turns.applied_claim_gen
                    && turns.active_owner.as_deref() == Some(owner)
                    && let Some(at) = turns.list.iter().position(|t| t.owner == owner && t.alive())
                {
                    turns.applied_claim_gen = claim_gen;
                    let current_gen = turns.owner_gen;
                    let turn = &mut turns.list[at];
                    turn.owner_gen = current_gen;
                    if let Some((active_cancel, active_may_ctrl)) = active_turn {
                        turn.cancel = Some(active_cancel);
                        turn.may_control = active_may_ctrl && takeover_enabled;
                    } else {
                        turn.may_control = turn.may_control && takeover_enabled;
                    }
                    match &turn.link {
                        Some(link) if link.expires_at > now => Some((link.token.clone(), false)),
                        slot => {
                            let had_expired = slot.is_some();
                            new_token().map(|token| {
                                turn.link = Some(Link {
                                    token: token.clone(),
                                    created_at: now,
                                    expires_at: extended_share_expiry(now, now, share_ttl),
                                });
                                (token, had_expired)
                            })
                        }
                    }
                } else {
                    None
                }
            };
            if let Some((token, expired_old_link)) = existing {
                if expired_old_link
                    && lock(&self.shared.control).as_ref().is_some_and(|c| c.owner == owner)
                {
                    self.shared.release_control();
                }
                return Some(format!("{base}/s/{token}"));
            }
        }
        let (claim_gen, (active_cancel, active_may_ctrl)) =
            self.shared.cdp.try_claim_for_running_viewer(owner).ok()?;
        let effective_may_control = active_may_ctrl && takeover_enabled;
        let (token, expired_old_link, changed_owner, new_gen) = {
            let mut turns = lock(&self.shared.turns);
            if claim_gen < turns.applied_claim_gen {
                return None;
            }
            turns.applied_claim_gen = claim_gen;
            let before = turns.list.len();
            turns.list.retain(|t| t.owner == owner);
            let closed_other = turns.list.len() != before;
            let switched = turns.active_owner.as_deref() != Some(owner);
            if switched || closed_other {
                turns.owner_gen = turns.owner_gen.saturating_add(1);
                turns.active_owner = Some(owner.to_string());
            }
            let current_gen = turns.owner_gen;
            let idx = match turns.list.iter().position(|t| t.owner == owner && t.alive()) {
                Some(at) => {
                    turns.list[at].owner_gen = current_gen;
                    turns.list[at].cancel = Some(active_cancel);
                    turns.list[at].may_control = effective_may_control;
                    at
                }
                None => {
                    turns.list.retain(|t| t.owner != owner);
                    turns.list.push(LiveTurn {
                        owner: owner.to_string(),
                        owner_gen: current_gen,
                        cancel: Some(active_cancel),
                        may_control: effective_may_control,
                        link: None,
                        viewer_until: None,
                    });
                    turns.list.len() - 1
                }
            };
            let turn = &mut turns.list[idx];
            let (token, had_expired) = match &turn.link {
                Some(link) if link.expires_at > now => (link.token.clone(), false),
                slot => {
                    let had_expired = slot.is_some();
                    let token = new_token()?;
                    turn.link = Some(Link {
                        token: token.clone(),
                        created_at: now,
                        expires_at: extended_share_expiry(now, now, share_ttl),
                    });
                    (token, had_expired)
                }
            };
            (token, had_expired, switched || closed_other, current_gen)
        };
        let release_ctrl = lock(&self.shared.control)
            .as_ref()
            .is_some_and(|c| c.owner != owner || expired_old_link);
        if release_ctrl {
            self.shared.release_control();
        }
        if changed_owner {
            let activity = lock(&self.shared.activity).clone();
            self.shared.frames_tx.send_modify(|f| {
                f.seq = f.seq.saturating_add(1);
                f.owner_gen = new_gen;
                f.preview = None;
                f.activity = activity;
            });
        }
        if self.shared.cdp.has_pending_owner_reset() && tokio::runtime::Handle::try_current().is_ok() {
            let shared_bg = self.shared.clone();
            let owner_bg = owner.to_string();
            tokio::spawn(async move {
                if let Err(err) = shared_bg.cdp.flush_pending_owner_reset(&shared_bg.stop).await {
                    tracing::warn!(owner = %owner_bg, "failed to reset managed browser tabs during handoff: {err:#}");
                    shared_bg.end_session(&owner_bg);
                }
            });
        }
        Some(format!("{base}/s/{token}"))
    }

    /// True when the person on `owner` currently has the live browser view open (polled
    /// within `VIEWER_LEASE`). Channels skip sending static snapshot images while true.
    pub(crate) fn has_active_viewer(&self, owner: &str) -> bool {
        let now = Instant::now();
        lock(&self.shared.turns)
            .iter()
            .any(|t| t.owner == owner && t.alive() && t.viewer_until.is_some_and(|until| until > now))
    }

    /// Register the daemon callback that persists or stages a secret submitted via `/v/<token>`.
    pub(crate) fn set_secret_handler(&self, handler: SecretHandler) {
        *lock(&self.shared.secret_handler) = Some(handler);
    }

    /// Mint a single-use HTTPS link (`/v/<token>`) for a channel's pending `vault__request`.
    /// Returns `None` unless the server has a public HTTPS address and a registered handler.
    /// `check_public_url` takes plain HTTP for this machine itself; a form that takes a
    /// password is never offered that way, and such an address never goes to a chat.
    pub(crate) fn secret_entry_url(&self, owner: &str, request: &SecretRequest) -> Option<String> {
        self.secret_entry_url_over(owner, request, false)
    }

    /// `plain_http` is for the tests, which have no HTTPS proxy in front of the server.
    fn secret_entry_url_over(&self, owner: &str, request: &SecretRequest, plain_http: bool) -> Option<String> {
        if lock(&self.shared.secret_handler).is_none() {
            return None;
        }
        let base = lock(&self.shared.public).as_ref().map(|p| p.url.clone())?;
        if !plain_http && !base.starts_with("https://") {
            return None;
        }
        let token = new_token()?;
        let now = Instant::now();
        let mut secrets = lock(&self.shared.secrets);
        secrets.retain(|s| s.expires_at > now && s.request.id != request.id);
        secrets.push(PendingSecretLink {
            token: token.clone(),
            owner: owner.to_string(),
            request: request.clone(),
            expires_at: now + SECRET_TOKEN_TTL,
            busy: false,
            failed: 0,
        });
        Some(format!("{base}/v/{token}"))
    }

    /// Immediately invalidate any pending mobile Secure Store link for `request_id`
    /// (for example, after it was answered from the desktop TUI or bar widget).
    pub(crate) fn revoke_secret(&self, request_id: &str) {
        lock(&self.shared.secrets).retain(|s| s.request.id != request_id);
    }

    /// Register the read-only Spaces/Artifacts provider for `/a/<token>`.
    pub(crate) fn set_artifact_provider(&self, provider: Arc<dyn ArtifactProvider>) {
        *lock(&self.shared.artifact_provider) = Some(provider);
    }

    /// Register the approval-mode provider for `/s/<token>`.
    pub(crate) fn set_mode_provider(&self, provider: Arc<dyn ModeProvider>) {
        *lock(&self.shared.mode_provider) = Some(provider);
    }

    /// Register the owner-scoped approval provider for `/s/<token>`.
    pub(crate) fn set_approval_provider(&self, provider: Arc<dyn ApprovalProvider>) {
        *lock(&self.shared.approval_provider) = Some(provider);
    }

    /// Mint (or reuse) a scoped HTTPS link (`/a/<token>`) for `channel` to view one Space's
    /// artifacts. A link belongs to the channel it was made for and is never shared with another.
    pub(crate) fn artifact_view_url(&self, channel: &str, space: &str, initial_file: Option<&str>) -> Option<String> {
        self.artifact_view_url_over(channel, space, initial_file, false)
    }

    /// End every artifact link made for `channel`: its conversation started fresh, or the
    /// channel was removed or disabled.
    pub(crate) fn revoke_artifact_links(&self, channel: &str) {
        lock(&self.shared.artifacts).retain(|l| l.owner != channel);
    }

    /// Register the Wayland desktop provider for `/d/<token>`.
    pub(crate) fn set_desktop_provider(&self, provider: Arc<dyn DesktopProvider>) {
        *lock(&self.shared.desktop_provider) = Some(provider);
    }

    /// Mint (or reuse) a scoped HTTPS link (`/d/<token>`) for `channel` to watch/control the desktop.
    pub(crate) fn desktop_view_url(&self, channel: &str, may_control: bool) -> Option<String> {
        self.desktop_view_url_over(channel, may_control, false)
    }

    /// End every live desktop link made for `channel`, cancel any in-flight `/d/<token>/voice`
    /// job for `channel`, and release any takeover lease it held (never clears an active emergency stop).
    pub(crate) fn revoke_desktop_links(&self, channel: &str) {
        self.shared.revoke_desktop_owner(channel);
    }

    fn desktop_view_url_over(&self, channel: &str, may_control: bool, plain_http: bool) -> Option<String> {
        lock(&self.shared.desktop_provider).as_ref()?;
        let base = lock(&self.shared.public).as_ref().map(|p| p.url.clone())?;
        if !plain_http && !base.starts_with("https://") {
            return None;
        }
        let now = Instant::now();
        let mut links = lock(&self.shared.desktop_links);
        if self.shared.stop.is_cancelled() {
            return None;
        }
        self.shared.remove_expired_desktop_links(&mut links, now);
        if let Some(idx) = links.iter().position(|l| l.owner == channel) {
            if links[idx].may_control == may_control {
                let link = &mut links[idx];
                link.expires_at = extended_expiry(link.created_at, now);
                return Some(format!("{base}/d/{}", link.token));
            }
            // Never upgrade a previously shared read-only URL to a writable one.
            links.remove(idx);
            self.shared.cleanup_desktop_owner(channel);
        }
        let token = new_token()?;
        while links.len() >= MAX_DESKTOP_LINKS {
            let evicted = links.remove(0);
            self.shared.cleanup_desktop_owner(&evicted.owner);
        }
        links.push(PendingDesktopLink {
            token: token.clone(),
            owner: channel.to_string(),
            may_control,
            created_at: now,
            expires_at: now + TOKEN_TTL,
        });
        Some(format!("{base}/d/{token}"))
    }

    /// `plain_http` is for the tests, which have no HTTPS proxy in front of the server.
    fn artifact_view_url_over(&self, channel: &str, space: &str, initial_file: Option<&str>, plain_http: bool) -> Option<String> {
        if lock(&self.shared.artifact_provider).is_none() {
            return None;
        }
        let base = lock(&self.shared.public).as_ref().map(|p| p.url.clone())?;
        if !plain_http && !base.starts_with("https://") {
            return None;
        }
        let now = Instant::now();
        let initial = initial_file.map(str::trim).filter(|s| !s.is_empty());
        let query = initial.map(|f| format!("?file={}", percent_encode_query(f))).unwrap_or_default();
        let mut links = lock(&self.shared.artifacts);
        links.retain(|l| l.expires_at > now);
        if let Some(existing) = links.iter().find(|l| {
            l.owner == channel
                && l.space == space
                && l.expires_at.saturating_duration_since(now) > Duration::from_secs(10 * 60)
        }) {
            return Some(format!("{base}/a/{}{query}", existing.token));
        }
        let token = new_token()?;
        while links.len() >= MAX_ARTIFACT_LINKS {
            links.remove(0);
        }
        links.push(PendingArtifactLink {
            token: token.clone(),
            owner: channel.to_string(),
            space: space.to_string(),
            expires_at: now + ARTIFACT_TOKEN_TTL,
            views: Vec::new(),
        });
        Some(format!("{base}/a/{token}{query}"))
    }

    /// Update the short status label shown in the live viewer header (e.g. "Opening example.org...").
    pub(crate) fn set_activity(&self, status: &str) {
        let clean = sanitize_header_value(status);
        let label = if clean.is_empty() { "Completed".to_string() } else { clean };
        if *lock(&self.shared.activity) != label {
            self.shared.set_activity(&label);
        }
    }

    pub(crate) async fn shutdown(&self) {
        {
            let mut turns = lock(&self.shared.turns);
            turns.list.clear();
            turns.active_owner = None;
            turns.owner_gen = turns.owner_gen.saturating_add(1);
        }
        lock(&self.shared.secrets).clear();
        lock(&self.shared.artifacts).clear();
        self.shared.cdp.clear_ownership();
        self.shared.stop.cancel();
        for link in lock(&self.shared.desktop_links).drain(..) {
            self.shared.cleanup_desktop_owner(&link.owner);
        }
        self.shared.release_control();
        // And a takeover still waiting for the browser, which no control records yet.
        self.shared.cdp.release_any_takeover();
        let tailscale = lock(&self.shared.tailscale).take();
        if let Some(ts) = tailscale {
            ts.stop().await;
        }
    }
}

/// The server is only ever reached through a proxy on this machine (Tailscale Serve, or
/// the user's own): it must not listen where another machine can connect.
fn check_bind(bind: &str) -> Result<SocketAddr, String> {
    let addr: SocketAddr = bind
        .parse()
        .map_err(|_| format!("`live_bind = \"{bind}\"` is not an address and port. Use one like `{DEFAULT_BIND}` under [browser] in config.toml."))?;
    if !addr.ip().is_loopback() {
        return Err(format!(
            "`live_bind = \"{bind}\"` is not a loopback address. The live view listens on this machine only; use `{DEFAULT_BIND}` and put Tailscale Serve or your own HTTPS proxy in front of it."
        ));
    }
    Ok(addr)
}

/// The address links are made with: HTTPS, because the link is the credential. Plain HTTP
/// is taken only for this machine itself.
fn check_public_url(raw: &str) -> Result<Public, String> {
    let fix = "Set `live_public_url` under [browser] in config.toml to the `https://` address of your proxy, or leave it empty and use `tailscale = true`.";
    let trimmed = raw.trim().trim_end_matches('/');
    let url = reqwest::Url::parse(trimmed).map_err(|_| format!("`live_public_url` is not a web address. {fix}"))?;
    let local = url.host_str().is_some_and(|host| {
        host.eq_ignore_ascii_case("localhost") || host.trim_matches(['[', ']']).parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
    });
    let secure = url.scheme() == "https" || (url.scheme() == "http" && local);
    if !secure {
        return Err(format!("`live_public_url` must start with `https://`: the link in it is all that protects the browser. {fix}"));
    }
    if !url.username().is_empty() || url.password().is_some() || url.query().is_some() || url.fragment().is_some() {
        return Err(format!("`live_public_url` must be an address only, with no user name, `?` or `#`. {fix}"));
    }
    Ok(Public { url: trimmed.to_string(), origin: url.origin().ascii_serialization() })
}

async fn frame_pump(shared: Arc<Shared>) {
    loop {
        if shared.stop.is_cancelled() {
            break;
        }
        let active = lock(&shared.viewer_until).is_some_and(|t| t > Instant::now());
        if !active {
            tokio::select! {
                _ = shared.stop.cancelled() => break,
                _ = shared.wake_pump.notified() => continue,
            }
        }
        if !shared.cdp.has_pending_owner_reset() {
            let gen_before = shared.current_owner_gen();
            let cdp_before = shared.cdp.current_owner_and_gen();
            if let Some(shot) = preview::capture(&shared.cdp, &shared.stop).await
                && !shared.cdp.has_pending_owner_reset()
                && shared.cdp.current_owner_and_gen() == cdp_before
            {
                let activity = lock(&shared.activity).clone();
                let current_gen = shared.current_owner_gen();
                if current_gen == gen_before {
                    shared.frames_tx.send_modify(|f| {
                        if f.owner_gen == gen_before {
                            f.seq = f.seq.saturating_add(1);
                            f.preview = Some(shot);
                            f.activity = activity;
                        }
                    });
                }
            }
        }
        tokio::select! {
            _ = shared.stop.cancelled() => break,
            _ = shared.wake_pump.notified() => {}
            _ = tokio::time::sleep(FRAME_INTERVAL) => {}
        }
    }
}

struct Request {
    method: String,
    target: String,
    origin: Option<String>,
    content_type: Option<String>,
    tailscale_user: Option<String>,
    body: Vec<u8>,
}

/// Read one request, or the status to refuse it with. Nothing is kept alive and nothing
/// after the declared body is looked at, so a second request hidden in the first is never
/// served.
async fn read_request<S: AsyncRead + Unpin>(stream: &mut S) -> Result<Request, &'static str> {
    let mut buf = Vec::with_capacity(1024);
    let mut tmp = [0u8; 1024];
    let read_head = async {
        loop {
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                return Ok(pos);
            }
            if buf.len() > MAX_REQ_BYTES {
                return Err("431 Request Header Fields Too Large");
            }
            match stream.read(&mut tmp).await {
                Ok(0) | Err(_) => return Err(""),
                Ok(n) => buf.extend_from_slice(&tmp[..n]),
            }
        }
    };
    let head_end = tokio::time::timeout(HEAD_LIMIT, read_head).await.map_err(|_| "408 Request Timeout")??;
    let head = String::from_utf8_lossy(&buf[..head_end]).into_owned();
    let mut lines = head.split("\r\n");
    let mut first = lines.next().unwrap_or("").split(' ');
    let (method, target, version) = (first.next().unwrap_or(""), first.next().unwrap_or(""), first.next().unwrap_or(""));
    if !version.starts_with("HTTP/1.") || first.next().is_some() || !target.starts_with('/') {
        return Err("400 Bad Request");
    }
    if !matches!(method, "GET" | "POST") {
        return Err("405 Method Not Allowed");
    }
    let mut content_len: Option<usize> = None;
    let mut origin = None;
    let mut content_type = None;
    let mut tailscale_user: Option<String> = None;
    for line in lines {
        let Some((name, value)) = line.split_once(':') else { return Err("400 Bad Request") };
        let value = value.trim();
        if name.eq_ignore_ascii_case("transfer-encoding") {
            // Only a body with a stated length is read.
            return Err("400 Bad Request");
        } else if name.eq_ignore_ascii_case("content-length") {
            let n = value.parse::<usize>().map_err(|_| "400 Bad Request")?;
            if content_len.replace(n).is_some_and(|before| before != n) {
                return Err("400 Bad Request");
            }
        } else if name.eq_ignore_ascii_case("origin") {
            origin = Some(value.to_string());
        } else if name.eq_ignore_ascii_case("content-type") {
            content_type = Some(value.to_string());
        } else if name.eq_ignore_ascii_case("tailscale-user-login") {
            // A real Tailscale Serve request carries at most one identity header; reject duplicates.
            if tailscale_user.replace(value.to_string()).is_some() {
                return Err("400 Bad Request");
            }
        }
    }
    let content_len = if method == "POST" { content_len.unwrap_or(0) } else { 0 };
    let is_voice_upload = method == "POST"
        && target.starts_with("/d/")
        && target.split('?').next().is_some_and(|p| p.ends_with("/voice"));
    let max_body = if is_voice_upload { MAX_VOICE_BODY_BYTES } else { MAX_BODY_BYTES };
    let body_limit = if is_voice_upload { VOICE_BODY_LIMIT } else { BODY_LIMIT };
    if content_len > max_body {
        return Err("413 Payload Too Large");
    }
    let body_start = head_end + 4;
    let read_body = async {
        while buf.len() - body_start < content_len {
            match stream.read(&mut tmp).await {
                Ok(0) | Err(_) => return Err("400 Bad Request"),
                Ok(n) => buf.extend_from_slice(&tmp[..n]),
            }
        }
        Ok(())
    };
    tokio::time::timeout(body_limit, read_body).await.map_err(|_| "408 Request Timeout")??;
    let body = buf[body_start..body_start + content_len].to_vec();
    Ok(Request { method: method.to_string(), target: target.to_string(), origin, content_type, tailscale_user, body })
}

async fn respond_json<S: AsyncWrite + Unpin>(stream: &mut S, status: &str, body: Value) {
    let _ = write_response(stream, status, "application/json", &[], body.to_string().as_bytes()).await;
}

async fn handle_conn<S>(mut stream: S, shared: Arc<Shared>)
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let request = match read_request(&mut stream).await {
        Ok(request) => request,
        Err("") => return,
        Err(status) => {
            let _ = write_response(&mut stream, status, "text/plain", &[], b"").await;
            return;
        }
    };
    let path = request.target.split_once('?').map_or(request.target.as_str(), |(p, _)| p);
    // Long-running desktop turns (multi-step tool calls + approval wait + neural TTS) need more
    // than the 30s default connection limit; every other route keeps the tight CONNECTION_LIMIT.
    let is_desktop_turn = path.starts_with("/d/") && path.ends_with("/voice");
    let limit = if is_desktop_turn { DESKTOP_TURN_LIMIT } else { CONNECTION_LIMIT };
    let _ = tokio::time::timeout(limit, dispatch_request(stream, request, shared)).await;
}

async fn dispatch_request<S>(mut stream: S, request: Request, shared: Arc<Shared>)
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let (path, query) = request.target.split_once('?').unwrap_or((&request.target, ""));
    // Everything lives under a token. There is no index, health or static path to find.
    if let Some(rest) = path.strip_prefix("/v/") {
        handle_secret(&mut stream, &request, rest, &shared).await;
        return;
    }
    // Without a provider the remote viewer is off (`[spaces] remote_view`), and `/a/` is then
    // not a route at all: it gets the same answer as any unknown path.
    if let Some(rest) = path.strip_prefix("/a/")
        && lock(&shared.artifact_provider).is_some()
    {
        handle_artifact(&mut stream, &request, rest, &shared).await;
        return;
    }
    if let Some(rest) = path.strip_prefix("/d/")
        && lock(&shared.desktop_provider).is_some()
    {
        handle_desktop(&mut stream, &request, rest, &shared).await;
        return;
    }
    let Some(rest) = path.strip_prefix("/s/") else {
        let _ = write_response(&mut stream, "404 Not Found", "text/plain", &[], b"not found").await;
        return;
    };
    let (token, sub) = rest.split_once('/').unwrap_or((rest, ""));
    if !shared.share_enabled() {
        write_refusal(
            &mut stream,
            request.method == "GET" && sub.is_empty(),
            "SHARING OFF",
            "Live browser view is disabled",
            "Live browser sharing is turned off on this computer.",
            Some("Set share_mode = \"view\" or \"takeover\" under [browser] in config.toml and restart omakaid."),
            "live browser view is disabled",
        )
        .await;
        return;
    }
    let Some(access) = shared.access(token) else {
        write_refusal(
            &mut stream,
            request.method == "GET" && sub.is_empty(),
            "SESSION ENDED",
            "Live browser view ended",
            "This live view has ended.",
            Some("Ask Omakai to open a page in chat for a fresh link."),
            "this live view has ended",
        )
        .await;
        return;
    };
    if !shared.user_allowed(request.tailscale_user.as_deref()) {
        write_refusal(
            &mut stream,
            request.method == "GET" && sub.is_empty(),
            "ACCESS RESTRICTED",
            "Live view is restricted",
            "This live view is for other Tailscale users.",
            Some("Open the link from an allowed Tailscale account, or add your login to live_allowed_users under [browser] in config.toml and restart omakaid."),
            "this live view is for other Tailscale users. Open the link from a device signed in to Tailscale as an allowed user, or add your login to live_allowed_users under [browser] in config.toml and restart omakaid.",
        )
        .await;
        return;
    }
    let post = request.method == "POST";
    // The viewer page posts to its own address. A page somewhere else that learned the
    // link still cannot post with it from a browser.
    if post && !origin_allowed(&request, &shared) {
        let _ = write_response(&mut stream, "403 Forbidden", "text/plain", &[], b"wrong origin").await;
        return;
    }
    if post && matches!(sub, "mode" | "approve" | "control" | "input" | "stop") && !is_json(&request) {
        let _ = write_response(
            &mut stream,
            "415 Unsupported Media Type",
            "text/plain",
            &[],
            b"expected application/json",
        )
        .await;
        return;
    }
    shared.touch(&access.owner);

    let may_control = access.may_control && shared.takeover_enabled();
    match (post, sub) {
        (false, "") => {
            let html = VIEWER_HTML.replace("__MAY_CONTROL__", if may_control { "true" } else { "false" });
            let _ = write_response_csp(&mut stream, "200 OK", "text/html; charset=utf-8", &viewer_csp(), &[], html.as_bytes()).await;
        }
        (false, "frame") => {
            let want_after = parse_seq(query);
            let mut rx = shared.frames_rx.clone();
            let ready = |f: &FrameState, expected_gen: u64| {
                f.seq > want_after && f.owner_gen == expected_gen && f.preview.is_some()
            };
            let mut frame = Some(rx.borrow_and_update().clone()).filter(|f| ready(f, access.owner_gen));
            if frame.is_none()
                && tokio::time::timeout(FRAME_POLL_WAIT, rx.changed())
                    .await
                    .is_ok_and(|changed| changed.is_ok())
            {
                frame = Some(rx.borrow().clone());
            }
            // Revalidate token expiry, `/new` revocation, and ownership generation AFTER the
            // long-poll wait so a revoked or superseded viewer never receives another chat's frame.
            let Some(refreshed) = shared.access(token).filter(|a| a.owner_gen == access.owner_gen) else {
                write_refusal(
                    &mut stream,
                    false,
                    "SESSION ENDED",
                    "Live browser view ended",
                    "This live view has ended.",
                    Some("Ask Omakai to open a page in chat for a fresh link."),
                    "this live view has ended",
                )
                .await;
                return;
            };
            let refreshed_may_ctrl = refreshed.may_control && shared.takeover_enabled();
            let frame = frame.filter(|f| ready(f, refreshed.owner_gen));
            let ctrl = if shared.controlled_by(&refreshed.owner) { "1" } else { "0" };
            let running = if refreshed.cancel.is_some() { "1" } else { "0" };
            let mode = sanitize_header_value(&current_mode(&shared, &refreshed.owner, refreshed_may_ctrl));
            let has_approval = if refreshed_may_ctrl && !pending_approvals(&shared, &refreshed.owner).is_empty() {
                "1"
            } else {
                "0"
            };
            match frame {
                Some(FrameState { seq, preview: Some(p), activity, .. }) => {
                    let seq_s = seq.to_string();
                    let title = sanitize_header_value(&p.title);
                    let host = sanitize_header_value(&p.host);
                    let act = sanitize_header_value(&activity);
                    let extra = [
                        ("X-Seq", seq_s.as_str()),
                        ("X-Host", host.as_str()),
                        ("X-Title", title.as_str()),
                        ("X-Activity", act.as_str()),
                        ("X-Control", ctrl),
                        ("X-Running", running),
                        ("X-Mode", mode.as_str()),
                        ("X-Pending-Approval", has_approval),
                    ];
                    let _ = write_response(&mut stream, "200 OK", "image/jpeg", &extra, &p.jpeg).await;
                }
                _ => {
                    let _ = write_response(
                        &mut stream,
                        "204 No Content",
                        "text/plain",
                        &[
                            ("X-Control", ctrl),
                            ("X-Running", running),
                            ("X-Mode", mode.as_str()),
                            ("X-Pending-Approval", has_approval),
                        ],
                        b"",
                    )
                    .await;
                }
            }
        }
        (false, "mode") => {
            respond_json(
                &mut stream,
                "200 OK",
                json!({
                    "mode": current_mode(&shared, &access.owner, may_control),
                    "may_control": may_control,
                }),
            )
            .await;
        }
        (true, "mode") => {
            if !shared.takeover_enabled() {
                respond_json(
                    &mut stream,
                    "403 Forbidden",
                    json!({ "error": "Live browser view is configured as watch-only (share_mode = \"view\")." }),
                )
                .await;
                return;
            }
            handle_mode_post(&mut stream, &request, &shared, &access.owner, may_control).await;
        }
        (false, "approvals") => {
            let list = if may_control {
                pending_approvals(&shared, &access.owner)
            } else {
                Vec::new()
            };
            respond_json(&mut stream, "200 OK", json!({ "pending_approvals": list })).await;
        }
        (true, "approve") => {
            if !shared.takeover_enabled() {
                respond_json(
                    &mut stream,
                    "403 Forbidden",
                    json!({ "error": "Live browser view is configured as watch-only (share_mode = \"view\")." }),
                )
                .await;
                return;
            }
            handle_approve_post(&mut stream, &request, &shared, &access.owner, may_control).await;
        }
        (true, "control") => {
            if !may_control || !shared.takeover_enabled() {
                respond_json(&mut stream, "403 Forbidden", json!({ "error": "This live view is watch-only: you can watch and stop the task, not take control." })).await;
                return;
            }
            let Some(active) = serde_json::from_slice::<Value>(&request.body).ok().and_then(|v| v.get("active").and_then(Value::as_bool)) else {
                respond_json(&mut stream, "400 Bad Request", json!({ "error": "invalid request" })).await;
                return;
            };
            if active {
                if shared.cdp.uses_external_browser() {
                    respond_json(&mut stream, "403 Forbidden", json!({ "error": "Remote control is only available for Omakai's managed browser." })).await;
                    return;
                }
                if lock(&shared.control).as_ref().is_some_and(|c| c.owner != access.owner) {
                    respond_json(&mut stream, "409 Conflict", json!({ "error": "Another chat has control of the browser." })).await;
                    return;
                }
                if !shared.controlled_by(&access.owner) {
                    let Some(takeover) = shared.cdp.take_over(TAKEOVER_WAIT).await else {
                        respond_json(&mut stream, "409 Conflict", json!({ "error": "The agent is finishing a step. Try again in a moment." })).await;
                        return;
                    };
                    // The turn may have ended, been stopped, or switched owners while this waited.
                    if shared.access(token).filter(|a| a.owner_gen == access.owner_gen).is_none() {
                        shared.cdp.release_takeover(takeover);
                        respond_json(&mut stream, "403 Forbidden", json!({ "error": "This live view has ended." })).await;
                        return;
                    }
                    *lock(&shared.control) = Some(Control { owner: access.owner.clone(), seen: Instant::now(), acted: false, takeover });
                    shared.set_activity("In control");
                }
            } else if shared.controlled_by(&access.owner) {
                shared.release_control();
                shared.set_activity(if access.cancel.is_some() { "Resuming agent..." } else { "Completed" });
            }
            shared.wake_pump.notify_one();
            respond_json(&mut stream, "200 OK", json!({ "control": shared.controlled_by(&access.owner) })).await;
        }
        (true, "input") => {
            if !may_control || !shared.takeover_enabled() {
                respond_json(&mut stream, "403 Forbidden", json!({ "error": "This live view is watch-only." })).await;
                return;
            }
            if !shared.controlled_by(&access.owner) {
                respond_json(&mut stream, "409 Conflict", json!({ "error": "Tap Take control before interacting with the page." })).await;
                return;
            }
            let Ok(parsed) = serde_json::from_slice::<Value>(&request.body) else {
                respond_json(&mut stream, "400 Bad Request", json!({ "error": "invalid request" })).await;
                return;
            };
            if let Some(control) = lock(&shared.control).as_mut() {
                control.acted = true;
            }
            // What the person types is passed to the browser and nowhere else: it is not
            // logged, and it is not put into the answer below.
            let kind = parsed.get("kind").and_then(Value::as_str).unwrap_or("");
            let res = match kind {
                "click" => {
                    let nx = parsed.get("nx").and_then(Value::as_f64).unwrap_or(0.5);
                    let ny = parsed.get("ny").and_then(Value::as_f64).unwrap_or(0.5);
                    shared.cdp.dispatch_click(nx, ny, &shared.stop).await
                }
                "scroll" => {
                    let nx = parsed.get("nx").and_then(Value::as_f64).unwrap_or(0.5);
                    let ny = parsed.get("ny").and_then(Value::as_f64).unwrap_or(0.5);
                    let dy = parsed.get("dy").and_then(Value::as_f64).unwrap_or(360.0);
                    shared.cdp.dispatch_scroll(nx, ny, dy, &shared.stop).await
                }
                "text" => {
                    let text = parsed.get("text").and_then(Value::as_str).unwrap_or("");
                    shared.cdp.dispatch_text(text, &shared.stop).await
                }
                "key" => {
                    let key = parsed.get("key").and_then(Value::as_str).unwrap_or("");
                    shared.cdp.dispatch_key(key, &shared.stop).await
                }
                "back" => shared.cdp.dispatch_back(&shared.stop).await,
                "reload" => shared.cdp.dispatch_reload(&shared.stop).await,
                _ => Err(anyhow::anyhow!("unknown input kind")),
            };
            match res {
                Ok(()) => {
                    shared.wake_pump.notify_one();
                    respond_json(&mut stream, "200 OK", json!({ "ok": true })).await;
                }
                Err(_) => {
                    respond_json(&mut stream, "400 Bad Request", json!({ "error": "The browser did not take that. Wait for the page and try again." })).await;
                }
            }
        }
        (true, "stop") => {
            // Only the channel session this link was made for. Stopping ends the link too.
            if let Some(cancel) = &access.cancel {
                cancel.cancel();
            }
            shared.end_session(&access.owner);
            shared.set_activity("Stopped");
            respond_json(&mut stream, "200 OK", json!({ "stopped": true })).await;
        }
        _ => {
            let _ = write_response(&mut stream, "404 Not Found", "text/plain", &[], b"not found").await;
        }
    }
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn parse_seq(query: &str) -> u64 {
    for pair in query.split('&') {
        if let Some((k, v)) = pair.split_once('=')
            && k == "seq"
            && let Ok(n) = v.parse::<u64>()
        {
            return n;
        }
    }
    0
}

/// Page titles and hosts come from the page: only printable ASCII goes into a header, so
/// nothing in them can end the header or start another.
fn sanitize_header_value(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_ascii() && !c.is_ascii_control())
        .take(120)
        .collect()
}

/// What an answer is sent with unless it is one of the three pages or a raw artifact. It is
/// never shown in a frame: a page elsewhere that learned a link must not get to draw it.
const DEFAULT_CSP: &str = "default-src 'none'; img-src 'self' blob:; style-src 'unsafe-inline'; script-src 'unsafe-inline'; connect-src 'self'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'";

/// Who may show one of the three pages (`/s/`, `/v/`, `/a/`) in a frame: Telegram's web
/// client, which opens a Mini App button that way, and nobody else. Framed by any other
/// site, the live view would post from its own origin with the visitor's Tailscale login,
/// so a click the visitor was tricked into would take control or stop the task.
const PAGE_ANCESTORS: &str = "https://web.telegram.org";

/// The live view page: `DEFAULT_CSP` but for who may frame it and local blob media playback.
fn viewer_csp() -> String {
    DEFAULT_CSP
        .replace("img-src 'self' blob:;", "img-src 'self' blob:; media-src 'self' blob:;")
        .replace("frame-ancestors 'none'", &format!("frame-ancestors {PAGE_ANCESTORS}"))
}

async fn write_response<S: AsyncWrite + Unpin>(
    stream: &mut S,
    status: &str,
    content_type: &str,
    extra: &[(&str, &str)],
    body: &[u8],
) -> std::io::Result<()> {
    write_response_csp(stream, status, content_type, DEFAULT_CSP, extra, body).await
}

/// Serve a styled dark status card for top-level GET page refusals (expired/ended links or
/// restricted Tailscale access), while keeping compact `text/plain` for API/polling routes.
/// Always sends `403 Forbidden` with `DEFAULT_CSP` (`frame-ancestors 'none'`).
async fn write_refusal<S: AsyncWrite + Unpin>(
    stream: &mut S,
    is_page: bool,
    badge: &str,
    heading: &str,
    message: &str,
    next_step: Option<&str>,
    plain: &str,
) {
    if !is_page {
        let _ = write_response(stream, "403 Forbidden", "text/plain", &[], plain.as_bytes()).await;
        return;
    }
    let hint_html = next_step
        .map(|h| format!(r#"<div class="hint">{}</div>"#, escape_html_text(h)))
        .unwrap_or_default();
    let html = format!(
        r#"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1,viewport-fit=cover">
<meta name="color-scheme" content="dark">
<title>{heading} · Omakai</title>
<style>
  :root {{
    --bg: #0a0c10; --surface: #12161f; --border: rgba(255,255,255,.10);
    --fg: #eef1f7; --muted: #9aa3b2; --accent: 247, 118, 142;
    --ui: -apple-system, BlinkMacSystemFont, "Segoe UI", system-ui, sans-serif;
    --mono: ui-monospace, "SF Mono", Menlo, Consolas, monospace;
  }}
  * {{ box-sizing: border-box; }}
  html, body {{
    margin: 0; height: 100%; background: var(--bg); color: var(--fg);
    font: 15px/1.5 var(--ui); -webkit-font-smoothing: antialiased;
  }}
  body {{
    display: grid; place-items: center; min-height: 100dvh;
    padding: calc(20px + env(safe-area-inset-top)) calc(20px + env(safe-area-inset-right)) calc(20px + env(safe-area-inset-bottom)) calc(20px + env(safe-area-inset-left));
    background-image: radial-gradient(rgba(255,255,255,.045) 1px, transparent 1px);
    background-size: 20px 20px;
  }}
  main {{
    width: min(420px, 100%); padding: 24px 22px; border-radius: 16px;
    background: var(--surface); border: 1px solid var(--border);
    box-shadow: 0 20px 50px rgba(0,0,0,.55);
  }}
  .top {{ display: flex; align-items: center; gap: 10px; margin-bottom: 14px; }}
  .icon {{
    width: 34px; height: 34px; border-radius: 10px; flex-shrink: 0;
    display: grid; place-items: center;
    background: rgba(var(--accent), .14); border: 1px solid rgba(var(--accent), .35);
    color: rgb(var(--accent));
  }}
  .icon svg {{ width: 18px; height: 18px; fill: none; stroke: currentColor; stroke-width: 2; stroke-linecap: round; stroke-linejoin: round; }}
  .badge {{
    font: 700 10.5px/1 var(--mono); letter-spacing: .1em; text-transform: uppercase;
    color: rgb(var(--accent));
  }}
  h1 {{ margin: 0 0 8px; font-size: 19px; line-height: 1.25; font-weight: 650; letter-spacing: -.01em; }}
  p {{ margin: 0; color: var(--muted); font-size: 14.5px; line-height: 1.55; }}
  .hint {{
    margin-top: 16px; padding: 11px 13px; border-radius: 10px;
    background: rgba(255,255,255,.035); border: 1px solid rgba(255,255,255,.07);
    color: #c8d0df; font-size: 13px; line-height: 1.45;
  }}
  .brand {{
    margin-top: 18px; padding-top: 14px; border-top: 1px solid rgba(255,255,255,.06);
    font: 500 11.5px/1 var(--mono); color: #677082; letter-spacing: .04em;
  }}
</style>
</head>
<body>
<main role="status">
  <div class="top">
    <div class="icon" aria-hidden="true">
      <svg viewBox="0 0 24 24"><circle cx="12" cy="12" r="9"/><path d="M12 8v5M12 16.5v.1"/></svg>
    </div>
    <span class="badge">{badge}</span>
  </div>
  <h1>{heading}</h1>
  <p>{message}</p>
  {hint_html}
  <div class="brand">OMAKAI</div>
</main>
</body>
</html>"#,
        heading = escape_html_text(heading),
        badge = escape_html_text(badge),
        message = escape_html_text(message),
    );
    let _ = write_response(stream, "403 Forbidden", "text/html; charset=utf-8", &[], html.as_bytes()).await;
}

fn escape_html_text(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(ch),
        }
    }
    out
}

fn current_mode(shared: &Shared, owner: &str, may_control: bool) -> String {
    if !may_control {
        return "read-only".into();
    }
    lock(&shared.mode_provider)
        .as_ref()
        .map(|p| p.approval_mode(owner, true))
        .unwrap_or_else(|| "ask".into())
}

async fn handle_mode_post<S: AsyncWrite + Unpin>(
    stream: &mut S,
    request: &Request,
    shared: &Shared,
    owner: &str,
    may_control: bool,
) {
    if !may_control {
        respond_json(
            stream,
            "403 Forbidden",
            json!({ "error": "This channel is read-only. Change its mode on the computer." }),
        )
        .await;
        return;
    }
    let Ok(parsed) = serde_json::from_slice::<Value>(&request.body) else {
        respond_json(stream, "400 Bad Request", json!({ "error": "invalid JSON" })).await;
        return;
    };
    let Some(wanted) = parsed.get("mode").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) else {
        respond_json(stream, "400 Bad Request", json!({ "error": "missing mode" })).await;
        return;
    };
    let Some(provider) = lock(&shared.mode_provider).clone() else {
        respond_json(stream, "503 Service Unavailable", json!({ "error": "approval mode switching is unavailable" })).await;
        return;
    };
    match provider.set_approval_mode(owner, true, wanted) {
        Ok(mode) => {
            shared.broadcast_meta();
            respond_json(stream, "200 OK", json!({ "ok": true, "mode": mode })).await;
        }
        Err(e) => {
            let status = if e.to_ascii_lowercase().contains("read-only") {
                "403 Forbidden"
            } else {
                "400 Bad Request"
            };
            respond_json(stream, status, json!({ "error": e })).await;
        }
    }
}

fn pending_approvals(shared: &Shared, owner: &str) -> Vec<LiveApproval> {
    lock(&shared.approval_provider)
        .as_ref()
        .map(|p| p.pending_approvals(owner))
        .unwrap_or_default()
}

async fn handle_approve_post<S: AsyncWrite + Unpin>(
    stream: &mut S,
    request: &Request,
    shared: &Shared,
    owner: &str,
    may_control: bool,
) {
    if !may_control {
        respond_json(
            stream,
            "403 Forbidden",
            json!({ "error": "This channel is read-only: approvals cannot be answered from this link." }),
        )
        .await;
        return;
    }
    let Ok(parsed) = serde_json::from_slice::<Value>(&request.body) else {
        respond_json(stream, "400 Bad Request", json!({ "error": "invalid JSON" })).await;
        return;
    };
    let Some(id) = parsed.get("id").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) else {
        respond_json(stream, "400 Bad Request", json!({ "error": "missing approval id" })).await;
        return;
    };
    let decision = match parsed.get("decision").and_then(Value::as_str).map(|s| s.trim().to_ascii_lowercase()).as_deref() {
        Some("allow" | "yes") => Some(omakai_proto::Decision::Allow),
        Some("always" | "session") => Some(omakai_proto::Decision::AllowSession),
        Some("deny" | "no") => Some(omakai_proto::Decision::Deny),
        Some(_) => None,
        None => parsed.get("allow").and_then(Value::as_bool).map(|ok| {
            if ok {
                omakai_proto::Decision::Allow
            } else {
                omakai_proto::Decision::Deny
            }
        }),
    };
    let Some(decision) = decision else {
        respond_json(stream, "400 Bad Request", json!({ "error": "invalid decision (expected allow, always, or deny)" })).await;
        return;
    };
    let Some(provider) = lock(&shared.approval_provider).clone() else {
        respond_json(stream, "503 Service Unavailable", json!({ "error": "approvals are unavailable" })).await;
        return;
    };
    match provider.resolve_approval(owner, id, decision) {
        Ok(()) => respond_json(stream, "200 OK", json!({ "ok": true })).await,
        Err(e) => respond_json(stream, "400 Bad Request", json!({ "error": e })).await,
    }
}
async fn write_response_csp<S: AsyncWrite + Unpin>(
    stream: &mut S,
    status: &str,
    content_type: &str,
    csp: &str,
    extra: &[(&str, &str)],
    body: &[u8],
) -> std::io::Result<()> {
    let mut head = format!(
        "HTTP/1.1 {status}\r\n\
         Content-Type: {content_type}\r\n\
         Content-Length: {}\r\n\
         Cache-Control: no-store\r\n\
         Referrer-Policy: no-referrer\r\n\
         X-DNS-Prefetch-Control: off\r\n\
         X-Content-Type-Options: nosniff\r\n\
         Content-Security-Policy: {csp}\r\n\
         Connection: close\r\n",
        body.len()
    );
    // The older header can only say "nobody" or "this site", so it is sent only where
    // nobody may frame the answer: beside a policy that allows Telegram it would say less
    // than the policy does, and a browser that knows only this header would refuse.
    if csp.contains("frame-ancestors 'none'") {
        head.push_str("X-Frame-Options: DENY\r\n");
    }
    for (k, v) in extra {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes()).await?;
    if !body.is_empty() {
        stream.write_all(body).await?;
    }
    stream.flush().await
}

/// 128 bits from the system's generator. No token at all when that fails: a link that
/// could be guessed is worse than no link.
fn new_token() -> Option<String> {
    let mut buf = [0u8; 16];
    if let Err(e) = getrandom::fill(&mut buf) {
        tracing::warn!("no live view link: the system gave no random bytes: {e}");
        return None;
    }
    Some(buf.iter().map(|b| format!("{b:02x}")).collect())
}

/// The viewer page. It is the same for every link: the token is only in its address, and
/// what comes from the browsed page (title, host) is set as text, never as markup.
const VIEWER_HTML: &str = include_str!("viewer.html");

/// The mobile Secure Store entry page (`/v/<token>`).
const SECRET_HTML: &str = include_str!("secret.html");

/// The mobile Space Artifact viewer page (`/a/<token>`).
const ARTIFACT_HTML: &str = include_str!("artifact.html");

/// The mobile Live Desktop + Voice page (`/d/<token>`).
const DESKTOP_HTML: &str = include_str!("desktop_live.html");

fn origin_allowed(request: &Request, shared: &Shared) -> bool {
    let Some(origin) = &request.origin else {
        return true;
    };
    origin.eq_ignore_ascii_case(&shared.local_origin)
        || lock(&shared.public).as_ref().is_some_and(|p| origin.eq_ignore_ascii_case(&p.origin))
}

/// A Secure Store form posts to its own address, and says so: unlike the live view, a post
/// with no `Origin` (or `null`) is refused. Every browser sends one with a `fetch` POST.
fn secret_origin_allowed(request: &Request, shared: &Shared) -> bool {
    request.origin.is_some() && origin_allowed(request, shared)
}

fn is_json(request: &Request) -> bool {
    request.content_type.as_deref().is_some_and(|ct| {
        ct.split(';').next().unwrap_or("").trim().eq_ignore_ascii_case("application/json")
    })
}

/// The entry a token belongs to, compared against every entry so timing says nothing.
fn secret_index(secrets: &[PendingSecretLink], candidate: &str, now: Instant) -> Option<usize> {
    let mut matched = None;
    for (idx, entry) in secrets.iter().enumerate() {
        let same = constant_time_eq(entry.token.as_bytes(), candidate.as_bytes());
        if same && entry.expires_at > now {
            matched = Some(idx);
        }
    }
    matched
}

fn find_secret(shared: &Shared, candidate: &str) -> Option<SecretRequest> {
    let secrets = lock(&shared.secrets);
    secret_index(&secrets, candidate, Instant::now()).map(|idx| secrets[idx].request.clone())
}

/// Claim the link for one submission. Of two posts that arrive together one gets the
/// request and the other nothing: the claim is made under the lock.
fn claim_secret(shared: &Shared, candidate: &str) -> Option<SecretRequest> {
    let mut secrets = lock(&shared.secrets);
    let idx = secret_index(&secrets, candidate, Instant::now())?;
    let entry = &mut secrets[idx];
    if entry.busy {
        return None;
    }
    entry.busy = true;
    Some(entry.request.clone())
}

/// A claimed link, given back when the submission is over however it ends. A link that was
/// used or withdrawn meanwhile is no longer there, and nothing happens.
struct SecretClaim<'a> {
    shared: &'a Shared,
    token: &'a str,
}

impl Drop for SecretClaim<'_> {
    fn drop(&mut self) {
        let mut secrets = lock(&self.shared.secrets);
        if let Some(entry) = secrets.iter_mut().find(|e| constant_time_eq(e.token.as_bytes(), self.token.as_bytes())) {
            entry.busy = false;
        }
    }
}

/// Remove the link for good: it was used, or cancelled.
fn take_secret(shared: &Shared, candidate: &str) -> Option<SecretRequest> {
    let mut secrets = lock(&shared.secrets);
    let idx = secret_index(&secrets, candidate, Instant::now())?;
    if secrets[idx].busy {
        return None;
    }
    Some(secrets.remove(idx).request)
}

/// A post to the link failed. The link stays for another try until `MAX_SECRET_ATTEMPTS`;
/// then it is removed and its request is returned, to be cancelled. A link that was revoked
/// meanwhile (answered at the desktop, the turn ended) is gone and stays gone.
fn secret_failed(shared: &Shared, candidate: &str) -> Option<SecretRequest> {
    let mut secrets = lock(&shared.secrets);
    let idx = secrets.iter().position(|e| constant_time_eq(e.token.as_bytes(), candidate.as_bytes()))?;
    let entry = &mut secrets[idx];
    entry.busy = false;
    entry.failed = entry.failed.saturating_add(1);
    (entry.failed >= MAX_SECRET_ATTEMPTS).then(|| secrets.remove(idx).request)
}

/// Tell the daemon nobody will answer `request` through its link any more, so the turn that
/// waits for it goes on (and says so in the chat) instead of waiting on a dead link.
async fn cancel_secret_request(shared: &Shared, request: SecretRequest) {
    let handler = lock(&shared.secret_handler).clone();
    if let Some(handler) = handler {
        let _ = handler(SecretSubmission { request, cancelled: true, username: None, secret: String::new(), save: false }).await;
    }
}

/// Links past `SECRET_TOKEN_TTL` are removed and their requests cancelled. The daemon waits
/// at least as long for an answer, so without this a request could outlive its link with
/// nobody in the chat able to answer it.
async fn expire_secrets(shared: &Shared, now: Instant) {
    let expired: Vec<SecretRequest> = {
        let mut secrets = lock(&shared.secrets);
        let mut gone = Vec::new();
        secrets.retain(|entry| {
            let keep = entry.busy || entry.expires_at > now;
            if !keep {
                gone.push(entry.request.clone());
            }
            keep
        });
        gone
    };
    for request in expired {
        cancel_secret_request(shared, request).await;
    }
}

/// Escape JSON so it can be embedded safely inside a `<script type="application/json">` tag
/// without allowing `</script>` or HTML injection.
fn escape_json_for_html(json: &str) -> String {
    json.replace('&', "\\u0026")
        .replace('<', "\\u003c")
        .replace('>', "\\u003e")
        .replace('\u{2028}', "\\u2028")
        .replace('\u{2029}', "\\u2029")
}

const SECRET_LINK_GONE: &str = "This secure link has expired or was already used.";

async fn handle_secret<S: AsyncWrite + Unpin>(stream: &mut S, request: &Request, rest: &str, shared: &Shared) {
    let (token, sub) = rest.split_once('/').unwrap_or((rest, ""));
    let post = request.method == "POST";
    // The same order as the live view: the link first, then who is asking, then where a
    // post comes from. An unknown, used or expired link gets one plain answer with no detail.
    let Some(req) = find_secret(shared, token) else {
        let _ = write_response(stream, "403 Forbidden", "text/plain", &[], b"this secure entry link has expired or was already used").await;
        return;
    };
    if !shared.user_allowed(request.tailscale_user.as_deref()) {
        let _ = write_response(
            stream,
            "403 Forbidden",
            "text/plain",
            &[],
            b"this secure entry link is for other Tailscale users. Open it from a device signed in to Tailscale as an allowed user, or add your login to live_allowed_users under [browser] in config.toml and restart omakaid.",
        )
        .await;
        return;
    }
    if post && !secret_origin_allowed(request, shared) {
        let _ = write_response(stream, "403 Forbidden", "text/plain", &[], b"wrong origin").await;
        return;
    }
    // Only what the form itself sends. A page elsewhere cannot send JSON without asking first.
    if post && !is_json(request) {
        let _ = write_response(stream, "415 Unsupported Media Type", "text/plain", &[], b"send application/json").await;
        return;
    }

    match (post, sub) {
        (false, "") => {
            // The script and style run only with this answer's nonce, so text that got into
            // the page could not run as script even if the escaping below were wrong.
            let Some(nonce) = new_token() else {
                let _ = write_response(stream, "503 Service Unavailable", "text/plain", &[], b"try again").await;
                return;
            };
            // Never embed the token or internal request id into the HTML page. What is
            // shown is what the vault will record: the request was checked when it was made.
            let meta = json!({
                "name": req.name,
                "kind": req.kind,
                "origin": req.origin,
                "username": req.username,
                "env_var": req.env_var,
                "prompt": req.prompt,
            });
            let safe_meta = escape_json_for_html(&meta.to_string());
            let html = SECRET_HTML.replace("__NONCE__", &nonce).replace("__META_JSON__", &safe_meta);
            // Telegram's web client shows a Mini App in a frame; nothing else may frame this.
            let csp = format!(
                "default-src 'none'; style-src 'nonce-{nonce}'; script-src 'nonce-{nonce}'; connect-src 'self'; base-uri 'none'; form-action 'none'; frame-ancestors {PAGE_ANCESTORS}"
            );
            let _ = write_response_csp(stream, "200 OK", "text/html; charset=utf-8", &csp, &[], html.as_bytes()).await;
        }
        (true, "submit") => {
            // Never log the request body: it carries the user's secret.
            let parsed = serde_json::from_slice::<Value>(&request.body).ok();
            let secret = parsed.as_ref().and_then(|p| p.get("secret")).and_then(Value::as_str).unwrap_or("").to_string();
            let Some(req) = claim_secret(shared, token) else {
                respond_json(stream, "403 Forbidden", json!({ "error": SECRET_LINK_GONE })).await;
                return;
            };
            // From here to the answer the link is busy, and this task can be dropped while it
            // waits for the vault (the connection's time limit). Without this the link would
            // stay busy: refused to the person, kept by `expire_secrets`, never cancelled.
            let _claim = SecretClaim { shared, token };
            let outcome = match parsed {
                None => Err("Invalid request.".to_string()),
                Some(_) if secret.is_empty() => Err("Enter a secret before continuing.".to_string()),
                Some(parsed) => {
                    let username = parsed.get("username").and_then(Value::as_str).map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
                    let save = parsed.get("save").and_then(Value::as_bool).unwrap_or(true);
                    let handler = lock(&shared.secret_handler).clone();
                    match handler {
                        Some(handler) => handler(SecretSubmission { request: req, cancelled: false, username, secret, save }).await.map(|()| save),
                        None => Err("Secure Store is not available.".to_string()),
                    }
                }
            };
            match outcome {
                Ok(save) => {
                    lock(&shared.secrets).retain(|e| !constant_time_eq(e.token.as_bytes(), token.as_bytes()));
                    respond_json(stream, "200 OK", json!({ "ok": true, "saved": save })).await;
                }
                Err(msg) => {
                    // Too many failed posts: the link goes, and the turn is told to go on.
                    if let Some(request) = secret_failed(shared, token) {
                        cancel_secret_request(shared, request).await;
                        respond_json(stream, "403 Forbidden", json!({ "error": "Too many failed attempts. This secure link was withdrawn; ask again in the chat." })).await;
                    } else {
                        respond_json(stream, "400 Bad Request", json!({ "error": msg })).await;
                    }
                }
            }
        }
        (true, "cancel") => {
            let Some(req) = take_secret(shared, token) else {
                respond_json(stream, "403 Forbidden", json!({ "error": SECRET_LINK_GONE })).await;
                return;
            };
            cancel_secret_request(shared, req).await;
            respond_json(stream, "200 OK", json!({ "cancelled": true })).await;
        }
        _ => {
            let _ = write_response(stream, "404 Not Found", "text/plain", &[], b"not found").await;
        }
    }
}

/// The policy sent with a raw artifact file. `src` is where its sibling files may come from.
///
/// `sandbox` is what isolates the file, not `frame-ancestors`: every ancestor has to match
/// that directive, and the viewer that frames the file may itself be framed by Telegram's
/// web client, so the file allows the viewer (`'self'`) and what may frame the viewer.
/// `webrtc 'block'` closes a way out that `connect-src` does not cover. Browsers have no
/// directive that stops the file from sending its own frame to another address, so the
/// rest rests on what the address can open (see `handle_artifact`).
fn raw_artifact_csp(src: &str) -> String {
    format!(
        "sandbox allow-scripts; default-src {src} 'unsafe-inline' data: blob:; connect-src {src}; img-src {src} data: blob:; style-src {src} 'unsafe-inline'; script-src {src} 'unsafe-inline'; base-uri 'none'; form-action 'none'; webrtc 'block'; frame-ancestors 'self' {PAGE_ANCESTORS}"
    )
}

/// A key for one opening of the viewer page of the link `candidate`.
fn new_artifact_view(shared: &Shared, candidate: &str) -> Option<String> {
    let key = new_token()?;
    let now = Instant::now();
    let mut links = lock(&shared.artifacts);
    let link = links.iter_mut().find(|l| constant_time_eq(l.token.as_bytes(), candidate.as_bytes()) && l.expires_at > now)?;
    link.views.retain(|(_, until)| *until > now);
    while link.views.len() >= MAX_ARTIFACT_VIEWS {
        link.views.remove(0);
    }
    link.views.push((key.clone(), (now + ARTIFACT_VIEW_TTL).min(link.expires_at)));
    Some(key)
}

/// Whether `key` was given to a page opened from the link `candidate`, and still holds.
fn artifact_view_alive(shared: &Shared, candidate: &str, key: &str) -> bool {
    let now = Instant::now();
    let links = lock(&shared.artifacts);
    let mut alive = false;
    for link in links.iter().filter(|l| constant_time_eq(l.token.as_bytes(), candidate.as_bytes()) && l.expires_at > now) {
        for (held, until) in &link.views {
            alive |= constant_time_eq(held.as_bytes(), key.as_bytes()) && *until > now;
        }
    }
    alive
}

fn expire_artifacts(shared: &Shared, now: Instant) {
    lock(&shared.artifacts).retain(|entry| entry.expires_at > now);
}

fn find_artifact_link(shared: &Shared, candidate: &str) -> Option<String> {
    let now = Instant::now();
    let links = lock(&shared.artifacts);
    let mut matched = None;
    for entry in links.iter() {
        let same = constant_time_eq(entry.token.as_bytes(), candidate.as_bytes());
        if same && entry.expires_at > now {
            matched = Some(entry.space.clone());
        }
    }
    matched
}

fn percent_encode_query(s: &str) -> String {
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

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_nibble(bytes[i + 1]), hex_nibble(bytes[i + 2]))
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

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn safe_artifact_file(raw: &str) -> Option<String> {
    let decoded = percent_decode(raw);
    if decoded.is_empty()
        || decoded.contains('/')
        || decoded.contains('\\')
        || decoded.starts_with('.')
        || decoded.contains('\0')
    {
        return None;
    }
    Some(decoded)
}

async fn handle_artifact<S: AsyncWrite + Unpin>(stream: &mut S, request: &Request, rest: &str, shared: &Shared) {
    let (token, sub) = rest.split_once('/').unwrap_or((rest, ""));
    let Some(space) = find_artifact_link(shared, token) else {
        write_refusal(
            stream,
            request.method == "GET" && sub.is_empty(),
            "LINK ENDED",
            "Artifact link expired",
            "This artifact link has expired.",
            Some("Send /spaces in chat for a fresh link."),
            "This artifact link has expired. Send /spaces in the chat for a new one.",
        )
        .await;
        return;
    };
    if !shared.user_allowed(request.tailscale_user.as_deref()) {
        write_refusal(
            stream,
            request.method == "GET" && sub.is_empty(),
            "ACCESS RESTRICTED",
            "Artifact viewer is restricted",
            "This artifact viewer is for other Tailscale users.",
            Some("Open the link from an allowed Tailscale account, or add your login to live_allowed_users under [browser] in config.toml and restart omakaid."),
            "this artifact viewer is for other Tailscale users. Open the link from a device signed in to Tailscale as an allowed user, or add your login to live_allowed_users under [browser] in config.toml and restart omakaid.",
        )
        .await;
        return;
    }
    if request.method != "GET" {
        let _ = write_response(stream, "405 Method Not Allowed", "text/plain", &[], b"method not allowed").await;
        return;
    }
    let Some(provider) = lock(&shared.artifact_provider).clone() else {
        let _ = write_response(stream, "404 Not Found", "text/plain", &[], b"artifacts unavailable").await;
        return;
    };

    if sub.is_empty() {
        let Some(nonce) = new_token() else {
            let _ = write_response(stream, "503 Service Unavailable", "text/plain", &[], b"try again").await;
            return;
        };
        // Raw files open only with a key this page is given, so the link alone is not
        // enough to read one: see the raw route below.
        let Some(view) = new_artifact_view(shared, token) else {
            let _ = write_response(stream, "503 Service Unavailable", "text/plain", &[], b"try again").await;
            return;
        };
        let html = ARTIFACT_HTML.replace("__NONCE__", &nonce).replace("__VIEW__", &view);
        let csp = format!(
            "default-src 'none'; style-src 'nonce-{nonce}'; script-src 'nonce-{nonce}'; frame-src 'self'; connect-src 'self'; base-uri 'none'; form-action 'none'; frame-ancestors {PAGE_ANCESTORS}"
        );
        let _ = write_response_csp(stream, "200 OK", "text/html; charset=utf-8", &csp, &[], html.as_bytes()).await;
        return;
    }
    if sub == "api/space" {
        let Some(data) = provider.space_json(&space) else {
            respond_json(stream, "404 Not Found", json!({ "error": "space not found" })).await;
            return;
        };
        respond_json(stream, "200 OK", data).await;
        return;
    }
    if let Some(raw_name) = sub.strip_prefix("api/diff/") {
        let Some(file) = safe_artifact_file(raw_name) else {
            let _ = write_response(stream, "403 Forbidden", "text/plain", &[], b"forbidden").await;
            return;
        };
        match provider.diff_file(&space, &file) {
            Some(diff) => {
                let _ = write_response(stream, "200 OK", "text/plain; charset=utf-8", &[], diff.as_bytes()).await;
            }
            None => {
                let _ = write_response(stream, "404 Not Found", "text/plain", &[], b"not found").await;
            }
        }
        return;
    }
    if let Some(keyed) = sub.strip_prefix("raw/") {
        // A raw file answers `Origin: null`, because the sandboxed frame it is shown in has
        // no origin and must still fetch its sibling files. A sandboxed page on any other
        // site looks exactly the same from here (`Origin: null`, `Sec-Fetch-Site:
        // cross-site`, and no `Referer`: a document with an opaque origin sends none), so
        // the header cannot be kept for our own frame. What keeps such a page from reading
        // a Space through the visitor's browser is the key: it is made when the viewer page
        // is opened and is only in that page, which no other site can read or frame, so a
        // link that leaked opens no raw file on its own.
        let (view, raw_name) = keyed.split_once('/').unwrap_or((keyed, ""));
        if !artifact_view_alive(shared, token, view) {
            let _ = write_response(stream, "403 Forbidden", "text/plain", &[], b"This preview has ended. Reload the page, or send /spaces in the chat for a new link.").await;
            return;
        }
        let Some(file) = safe_artifact_file(raw_name) else {
            let _ = write_response(stream, "403 Forbidden", "text/plain", &[], b"forbidden").await;
            return;
        };
        match provider.read_file(&space, &file) {
            Some(art) => {
                // An artifact is written by the model and may hold script. `sandbox` in the
                // response's own policy gives it an opaque origin however it is loaded (in the
                // viewer's frame, top-level, or framed by another page), so it never runs in the
                // origin of `/s/` and `/v/`. The sources stop at `/a/`: it can load its sibling
                // files and reach nothing else here. The token is left out of the header on
                // purpose.
                let mut raw_sources = vec![format!("{}/a/", shared.local_origin)];
                if let Some(pub_origin) = lock(&shared.public).as_ref().map(|p| p.origin.clone())
                    && pub_origin != shared.local_origin
                {
                    raw_sources.push(format!("{pub_origin}/a/"));
                }
                let raw_csp = raw_artifact_csp(&raw_sources.join(" "));
                let _ = write_response_csp(
                    stream,
                    "200 OK",
                    art.content_type,
                    &raw_csp,
                    &[("Access-Control-Allow-Origin", "null")],
                    &art.bytes,
                )
                .await;
            }
            None => {
                let _ = write_response(stream, "404 Not Found", "text/plain", &[], b"not found").await;
            }
        }
        return;
    }
    let _ = write_response(stream, "404 Not Found", "text/plain", &[], b"not found").await;
}

fn find_desktop_link(shared: &Shared, candidate: &str) -> Option<(String, bool)> {
    let now = Instant::now();
    let mut links = lock(&shared.desktop_links);
    let mut matched = None;
    for (idx, link) in links.iter().enumerate() {
        let same = constant_time_eq(link.token.as_bytes(), candidate.as_bytes());
        if same && link.expires_at > now {
            matched = Some(idx);
        }
    }
    let idx = matched?;
    links[idx].expires_at = extended_expiry(links[idx].created_at, now);
    Some((links[idx].owner.clone(), links[idx].may_control))
}

fn query_param<'a>(target: &'a str, key: &str) -> Option<&'a str> {
    let query = target.split_once('?')?.1;
    for pair in query.split('&') {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        if k == key {
            return Some(v);
        }
    }
    None
}

fn voice_reply_json(reply: DesktopVoiceReply) -> Value {
    let mut out = json!({
        "ok": true,
        "transcript": reply.transcript,
        "reply": reply.reply,
        "steered": reply.steered,
    });
    if let (Some(b64), Some(mime)) = (reply.audio_base64, reply.audio_mime) {
        out["audio_base64"] = json!(b64);
        out["audio_mime"] = json!(mime);
    }
    if let Some(src) = reply.tts_source {
        out["tts_source"] = json!(src);
    }
    if let Some(err) = reply.tts_error {
        out["tts_error"] = json!(err);
    }
    out
}

async fn handle_desktop<S: AsyncWrite + Unpin>(
    stream: &mut S,
    request: &Request,
    rest: &str,
    shared: &Arc<Shared>,
) {
    let (token, sub) = rest.split_once('/').unwrap_or((rest, ""));
    let Some((owner, may_control)) = find_desktop_link(shared, token) else {
        write_refusal(
            stream,
            request.method == "GET" && sub.is_empty(),
            "SESSION ENDED",
            "Live desktop link ended",
            "This live desktop link has ended or expired.",
            Some("Send /screen in chat to open a new live desktop session."),
            "this live desktop link has ended",
        )
        .await;
        return;
    };
    if !shared.user_allowed(request.tailscale_user.as_deref()) {
        write_refusal(
            stream,
            request.method == "GET" && sub.is_empty(),
            "ACCESS RESTRICTED",
            "Live desktop is restricted",
            "This live desktop view is for other Tailscale users.",
            Some("Open the link from an allowed Tailscale account, or add your login to live_allowed_users under [browser] in config.toml and restart omakaid."),
            "this live desktop view is for other Tailscale users.",
        )
        .await;
        return;
    }
    let post = request.method == "POST";
    if post && !origin_allowed(request, shared) {
        let _ = write_response(stream, "403 Forbidden", "text/plain", &[], b"wrong origin").await;
        return;
    }
    if post && matches!(sub, "mode" | "approve" | "control" | "input" | "stop") && !is_json(request) {
        let _ = write_response(
            stream,
            "415 Unsupported Media Type",
            "text/plain",
            &[],
            b"expected application/json",
        )
        .await;
        return;
    }
    let Some(provider) = lock(&shared.desktop_provider).clone() else {
        let _ = write_response(stream, "404 Not Found", "text/plain", &[], b"not found").await;
        return;
    };
    shared.touch_desktop_control(&owner, Instant::now());

    match (post, sub) {
        (false, "") => {
            let html = DESKTOP_HTML.replace("__MAY_CONTROL__", if may_control { "true" } else { "false" });
            let _ = write_response_csp(stream, "200 OK", "text/html; charset=utf-8", &viewer_csp(), &[], html.as_bytes()).await;
        }
        (false, "frame") => match provider.capture_jpeg().await {
            Ok(jpeg) => {
                let win = sanitize_header_value(&provider.active_window());
                let paused = if provider.is_paused() { "1" } else { "0" };
                let in_control = if may_control && provider.can_viewer_inject(&owner) { "1" } else { "0" };
                let emergency = if provider.is_emergency_stopped() { "1" } else { "0" };
                let ctrl = if may_control { "1" } else { "0" };
                let pending = if may_control { provider.pending_approvals(Some(&owner)).len() } else { 0 }.to_string();
                let extra = [
                    ("X-Window", win.as_str()),
                    ("X-Paused", paused),
                    ("X-In-Control", in_control),
                    ("X-Emergency-Stopped", emergency),
                    ("X-May-Control", ctrl),
                    ("X-Pending", pending.as_str()),
                ];
                let _ = write_response(stream, "200 OK", "image/jpeg", &extra, &jpeg).await;
            }
            Err(e) => {
                respond_json(stream, "503 Service Unavailable", json!({ "error": e })).await;
            }
        },
        (false, "state") => {
            let approvals = if may_control { provider.pending_approvals(Some(&owner)) } else { Vec::new() };
            respond_json(
                stream,
                "200 OK",
                json!({
                    "window": sanitize_header_value(&provider.active_window()),
                    "paused": provider.is_paused(),
                    "in_control": may_control && provider.can_viewer_inject(&owner),
                    "emergency_stopped": provider.is_emergency_stopped(),
                    "may_control": may_control,
                    "approval_mode": current_mode(shared, &owner, may_control),
                    "pending_approvals": approvals,
                }),
            )
            .await;
        }
        (true, "mode") => {
            handle_mode_post(stream, request, shared, &owner, may_control).await;
        }
        (false, "job") => {
            let Some(job_id) = query_param(&request.target, "id").filter(|s| !s.is_empty()) else {
                respond_json(stream, "400 Bad Request", json!({ "error": "missing job id" })).await;
                return;
            };
            let state = {
                let now = Instant::now();
                let mut jobs = lock(&shared.desktop_jobs);
                jobs.retain(|_, j| now.saturating_duration_since(j.created_at) < TOKEN_TTL);
                let belongs = jobs.get(job_id).is_some_and(|j| constant_time_eq(j.token.as_bytes(), token.as_bytes()));
                if !belongs {
                    None
                } else if matches!(jobs.get(job_id).map(|j| &j.state), Some(DesktopJobState::Running)) {
                    Some(DesktopJobState::Running)
                } else {
                    jobs.remove(job_id).map(|j| j.state)
                }
            };
            match state {
                None => respond_json(stream, "404 Not Found", json!({ "error": "job not found or expired" })).await,
                Some(DesktopJobState::Running) => respond_json(stream, "200 OK", json!({ "status": "running" })).await,
                Some(DesktopJobState::Done(reply)) => {
                    let mut out = voice_reply_json(reply);
                    out["status"] = json!("done");
                    respond_json(stream, "200 OK", out).await;
                }
                Some(DesktopJobState::Failed(err)) => {
                    respond_json(stream, "200 OK", json!({ "status": "error", "error": err })).await;
                }
            }
        }
        (true, "control") => {
            if !may_control {
                respond_json(stream, "403 Forbidden", json!({ "error": "This channel is read-only: you can watch and stop, not take control." })).await;
                return;
            }
            let Some(active) = serde_json::from_slice::<Value>(&request.body).ok().and_then(|v| v.get("active").and_then(Value::as_bool)) else {
                respond_json(stream, "400 Bad Request", json!({ "error": "invalid request" })).await;
                return;
            };
            let res = {
                // Revocation or expiry may have raced the initial request check.
                let links = lock(&shared.desktop_links);
                if !links.iter().any(|link| {
                    link.may_control && link.expires_at > Instant::now() && constant_time_eq(link.token.as_bytes(), token.as_bytes())
                }) {
                    Err("This live desktop link has ended.".into())
                } else if active {
                    provider.take_viewer_control(&owner).map(|()| {
                        *lock(&shared.desktop_control) = Some((owner.clone(), Instant::now()));
                    })
                } else {
                    provider.release_viewer_control(&owner).map(|()| {
                        let mut ctrl = lock(&shared.desktop_control);
                        if ctrl.as_ref().is_some_and(|(holder, _)| holder == &owner) {
                            *ctrl = None;
                        }
                    })
                }
            };
            match res {
                Ok(()) => {
                    respond_json(
                        stream,
                        "200 OK",
                        json!({
                            "paused": provider.is_paused(),
                            "in_control": provider.can_viewer_inject(&owner),
                            "emergency_stopped": provider.is_emergency_stopped(),
                        }),
                    )
                    .await;
                }
                Err(e) => {
                    respond_json(
                        stream,
                        "409 Conflict",
                        json!({
                            "error": e,
                            "paused": provider.is_paused(),
                            "in_control": provider.can_viewer_inject(&owner),
                            "emergency_stopped": provider.is_emergency_stopped(),
                        }),
                    )
                    .await;
                }
            }
        }
        (true, "input") => {
            if !may_control {
                respond_json(stream, "403 Forbidden", json!({ "error": "This channel is read-only." })).await;
                return;
            }
            if provider.is_emergency_stopped() {
                respond_json(
                    stream,
                    "409 Conflict",
                    json!({ "error": "Desktop is emergency stopped. Resume on the desktop before sending input." }),
                )
                .await;
                return;
            }
            if !provider.can_viewer_inject(&owner) {
                respond_json(stream, "409 Conflict", json!({ "error": "Tap Take control before sending desktop input." })).await;
                return;
            }
            let Ok(parsed) = serde_json::from_slice::<Value>(&request.body) else {
                respond_json(stream, "400 Bad Request", json!({ "error": "invalid request" })).await;
                return;
            };
            let kind = parsed.get("kind").and_then(Value::as_str).unwrap_or("");
            let res = match kind {
                "click" => {
                    let nx = parsed.get("nx").and_then(Value::as_f64).unwrap_or(0.5);
                    let ny = parsed.get("ny").and_then(Value::as_f64).unwrap_or(0.5);
                    let btn = parsed.get("button").and_then(Value::as_str).unwrap_or("left");
                    let double = parsed.get("double").and_then(Value::as_bool).unwrap_or(false);
                    provider.dispatch_click(&owner, nx, ny, btn, double).await
                }
                "scroll" => {
                    let nx = parsed.get("nx").and_then(Value::as_f64).unwrap_or(0.5);
                    let ny = parsed.get("ny").and_then(Value::as_f64).unwrap_or(0.5);
                    let dx = parsed.get("dx").and_then(Value::as_f64).unwrap_or(0.0);
                    let dy = parsed.get("dy").and_then(Value::as_f64).unwrap_or(40.0);
                    provider.dispatch_scroll(&owner, nx, ny, dx, dy).await
                }
                "text" => {
                    let text = parsed.get("text").and_then(Value::as_str).unwrap_or("");
                    provider.dispatch_text(&owner, text).await
                }
                "key" => {
                    let combo = parsed.get("combo").and_then(Value::as_str).unwrap_or("");
                    provider.dispatch_key(&owner, combo).await
                }
                _ => Err("unknown input kind".into()),
            };
            match res {
                Ok(()) => respond_json(stream, "200 OK", json!({ "ok": true })).await,
                Err(e) => respond_json(stream, "400 Bad Request", json!({ "error": e })).await,
            }
        }
        (true, "approve") => {
            if !may_control {
                respond_json(stream, "403 Forbidden", json!({ "error": "This channel is read-only." })).await;
                return;
            }
            let Ok(parsed) = serde_json::from_slice::<Value>(&request.body) else {
                respond_json(stream, "400 Bad Request", json!({ "error": "invalid request" })).await;
                return;
            };
            let Some(id) = parsed.get("id").and_then(Value::as_str).filter(|s| !s.is_empty()) else {
                respond_json(stream, "400 Bad Request", json!({ "error": "missing approval id" })).await;
                return;
            };
            let (decision_str, decision) = match parsed.get("decision").and_then(Value::as_str) {
                Some("allow") => ("allow", omakai_proto::Decision::Allow),
                Some("always") => ("always", omakai_proto::Decision::AllowSession),
                Some("deny") => ("deny", omakai_proto::Decision::Deny),
                Some(other) => {
                    respond_json(
                        stream,
                        "400 Bad Request",
                        json!({ "error": format!("invalid approval decision `{other}`; expected allow, always, or deny") }),
                    )
                    .await;
                    return;
                }
                None => {
                    if parsed.get("allow").and_then(Value::as_bool).unwrap_or(false) {
                        ("allow", omakai_proto::Decision::Allow)
                    } else {
                        ("deny", omakai_proto::Decision::Deny)
                    }
                }
            };
            match provider.resolve_approval(Some(&owner), id, decision) {
                Ok(()) => respond_json(stream, "200 OK", json!({ "ok": true, "decision": decision_str })).await,
                Err(e) => respond_json(stream, "400 Bad Request", json!({ "error": e })).await,
            }
        }
        (true, "voice") => {
            if request.body.is_empty() {
                respond_json(stream, "400 Bad Request", json!({ "error": "empty voice or text request" })).await;
                return;
            }
            let mut want_tts = query_param(&request.target, "speak").is_none_or(|v| v != "0" && v != "false");
            let mut want_async = query_param(&request.target, "async").is_some_and(|v| v == "1" || v == "true");
            let (audio, text) = if is_json(request) {
                let Ok(parsed) = serde_json::from_slice::<Value>(&request.body) else {
                    respond_json(stream, "400 Bad Request", json!({ "error": "invalid JSON" })).await;
                    return;
                };
                if let Some(s) = parsed.get("speak").and_then(Value::as_bool) {
                    want_tts = s;
                }
                if let Some(a) = parsed.get("async").and_then(Value::as_bool) {
                    want_async = a;
                }
                let t = parsed.get("text").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(str::to_string);
                if t.is_none() {
                    respond_json(stream, "400 Bad Request", json!({ "error": "missing `text`" })).await;
                    return;
                }
                (None, t)
            } else {
                let mime = request
                    .content_type
                    .as_deref()
                    .and_then(|ct| ct.split(';').next())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("audio/webm")
                    .to_string();
                (Some((request.body.clone(), mime)), None)
            };
            let acquired = {
                let links = lock(&shared.desktop_links);
                let mut map = lock(&shared.desktop_in_flight);
                if map.contains_key(&owner) || !links.iter().any(|link| {
                    link.expires_at > Instant::now() && constant_time_eq(link.token.as_bytes(), token.as_bytes())
                }) {
                    None
                } else {
                    let seq = shared.desktop_in_flight_seq.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    let cancel = shared.stop.child_token();
                    map.insert(owner.clone(), DesktopInFlight { seq, cancel: cancel.clone() });
                    Some((cancel, DesktopInFlightGuard { shared: Arc::clone(shared), owner: owner.clone(), seq }))
                }
            };
            let Some((job_cancel, in_flight_guard)) = acquired else {
                respond_json(
                    stream,
                    "409 Conflict",
                    json!({ "error": "A request is already running for this channel; wait for it to finish or tap Stop." }),
                )
                .await;
                return;
            };
            if want_async {
                let Some(job_id) = new_token() else {
                    drop(in_flight_guard);
                    respond_json(stream, "500 Internal Server Error", json!({ "error": "could not allocate job id" })).await;
                    return;
                };
                let now = Instant::now();
                let inserted = {
                    let mut jobs = lock(&shared.desktop_jobs);
                    jobs.retain(|_, j| {
                        now.saturating_duration_since(j.created_at) < TOKEN_TTL
                            && j.finished_at.is_none_or(|t| now.saturating_duration_since(t) < DESKTOP_JOB_FINISHED_TTL)
                    });
                    let mut has_room = !job_cancel.is_cancelled();
                    while jobs.len() >= MAX_DESKTOP_JOBS {
                        let oldest_finished = jobs
                            .iter()
                            .filter(|(_, j)| j.finished_at.is_some())
                            .min_by_key(|(_, j)| j.created_at)
                            .map(|(k, _)| k.clone());
                        if let Some(k) = oldest_finished {
                            jobs.remove(&k);
                        } else {
                            has_room = false;
                            break;
                        }
                    }
                    if has_room {
                        jobs.insert(
                            job_id.clone(),
                            DesktopJob {
                                token: token.to_string(),
                                owner: owner.clone(),
                                created_at: now,
                                finished_at: None,
                                state: DesktopJobState::Running,
                            },
                        );
                    }
                    has_room
                };
                if !inserted {
                    drop(in_flight_guard);
                    respond_json(
                        stream,
                        "429 Too Many Requests",
                        json!({ "error": "Too many live desktop jobs are in flight; try again shortly." }),
                    )
                    .await;
                    return;
                }
                let shared_bg = Arc::clone(shared);
                let job_id_bg = job_id.clone();
                let owner_bg = owner.clone();
                tokio::spawn(async move {
                    let _guard = in_flight_guard;
                    let result = provider.submit_voice(&owner_bg, may_control, audio, text, want_tts, job_cancel).await;
                    let mut jobs = lock(&shared_bg.desktop_jobs);
                    if let Some(job) = jobs.get_mut(&job_id_bg) {
                        job.finished_at = Some(Instant::now());
                        job.state = match result {
                            Ok(reply) => DesktopJobState::Done(reply),
                            Err(err) => DesktopJobState::Failed(err),
                        };
                    }
                });
                respond_json(stream, "202 Accepted", json!({ "ok": true, "pending": true, "job_id": job_id })).await;
                return;
            }
            let _guard = in_flight_guard;
            match provider.submit_voice(&owner, may_control, audio, text, want_tts, job_cancel).await {
                Ok(reply) => respond_json(stream, "200 OK", voice_reply_json(reply)).await,
                Err(e) => respond_json(stream, "400 Bad Request", json!({ "error": e })).await,
            }
        }
        (true, "stop") => {
            provider.emergency_stop();
            provider.stop_channel(&owner);
            shared.revoke_desktop_owner(&owner);
            respond_json(stream, "200 OK", json!({ "stopped": true, "emergency_stopped": true })).await;
        }
        _ => {
            let _ = write_response(stream, "404 Not Found", "text/plain", &[], b"not found").await;
        }
    }
}

#[cfg(test)]
mod tests;
