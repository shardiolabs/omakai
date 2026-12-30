//! Shared daemon state: what the status line shows, and approvals waiting for an answer.

use async_trait::async_trait;
use omakai_core::{
    Approver, CancellationToken, Config, ModelManager, SecretOutcome, SecretRequester, SystemProfile,
};
use omakai_proto::{Approval, ApprovalMode, Decision, KeepMode, SecretRequest, State, Status};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{oneshot, watch};

struct Pending {
    approval: Approval,
    answer: oneshot::Sender<Decision>,
}

struct PendingSecret {
    request: SecretRequest,
    answer: oneshot::Sender<SecretOutcome>,
}

/// Explicit desktop control state separating interactive viewer takeover from emergency stop.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum DesktopControlState {
    #[default]
    Idle,
    /// An interactive viewer holds the takeover lease; agent mutations are paused
    /// and only `session_key` may inject input until it releases takeover.
    ViewerTakeover { session_key: String, generation: u64 },
    /// An emergency stop is active: agent mutations are paused, active turns were cancelled,
    /// and remote input injection is denied until explicitly resumed.
    EmergencyStopped { generation: u64 },
}

#[derive(Default)]
struct Inner {
    pending: BTreeMap<String, Pending>,
    pending_secrets: BTreeMap<String, PendingSecret>,
    busy: Vec<String>,
    /// Active sessions whose running turn came from an async channel (`session_id -> channel_name`).
    channel_sessions: BTreeMap<String, String>,
    keep: KeepMode,
    asleep: Option<String>,
    /// Why the last try to load the model failed, until a model runs again.
    model_problem: Option<String>,
    loading: bool,
    artifacts_url: Option<String>,
    desktop_control: DesktopControlState,
    desktop_generation: u64,
    viewer_cancel: CancellationToken,
    computer: Option<Arc<omakai_computer::ComputerHost>>,
    desktop_overlay: Option<omakai_proto::DesktopOverlay>,
    overlay_capture_hide_depth: usize,
    overlay_expires_at: Option<tokio::time::Instant>,
    overlay_seq: u64,
}

fn sync_computer_approval_pending(inner: &Inner) {
    if let Some(computer) = &inner.computer {
        let pending = !inner.pending.is_empty() || !inner.pending_secrets.is_empty();
        computer.set_approval_pending(pending);
    }
}

pub struct Hub {
    inner: Mutex<Inner>,
    /// Bumped on every change; subscribers recompute the status when it moves.
    changed: watch::Sender<u64>,
    timeout: Option<Duration>,
    channel_timeout: Option<Duration>,
    notify: bool,
    has_display: Option<bool>,
    has_notifier: Option<bool>,
    computer_enabled: bool,
    /// Active approval mode (`ask`, `auto`, or `bypass`). Persisted in `mode_file`.
    approval_mode: Mutex<ApprovalMode>,
    mode_file: std::path::PathBuf,
    /// In-flight daemon work (turns before session assignment and read-ahead primes).
    active_work: std::sync::atomic::AtomicUsize,
}

/// Decrements `Hub::active_work` on drop.
pub struct WorkGuard<'a>(&'a Hub);

impl Drop for WorkGuard<'_> {
    fn drop(&mut self) {
        self.0.active_work.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}

/// Removes a pending approval even when `Hub::request` is dropped mid-select (turn cancel).
struct PendingGuard<'a> {
    hub: &'a Hub,
    id: String,
}

impl Drop for PendingGuard<'_> {
    fn drop(&mut self) {
        let removed = {
            let mut inner = self.hub.lock();
            let removed = inner.pending.remove(&self.id).is_some();
            if removed {
                sync_computer_approval_pending(&inner);
            }
            removed
        };
        if removed {
            self.hub.touch();
        }
    }
}

/// Removes a pending secret request even when `Hub::request_secret` is dropped mid-select.
struct PendingSecretGuard<'a> {
    hub: &'a Hub,
    id: String,
}

impl Drop for PendingSecretGuard<'_> {
    fn drop(&mut self) {
        let removed = {
            let mut inner = self.hub.lock();
            let removed = inner.pending_secrets.remove(&self.id).is_some();
            if removed {
                sync_computer_approval_pending(&inner);
            }
            removed
        };
        if removed {
            self.hub.touch();
        }
    }
}

pub fn env_has_display() -> bool {
    std::env::var_os("DISPLAY").is_some_and(|v| !v.is_empty())
        || std::env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty())
        || omakai_shell::Env::default().wayland_display().is_some()
}

impl Hub {
    pub fn new(config: &Config) -> Arc<Self> {
        Self::new_in(config, &omakai_core::paths::state_dir())
    }

    pub fn new_for_profile(config: &Config, _profile: SystemProfile) -> Arc<Self> {
        Self::new_in_opts(config, &omakai_core::paths::state_dir(), None, None)
    }

    pub fn new_in(config: &Config, state_dir: &std::path::Path) -> Arc<Self> {
        Self::new_in_opts(config, state_dir, Some(true), Some(true))
    }

    pub fn new_in_with(
        config: &Config,
        state_dir: &std::path::Path,
        _profile: SystemProfile,
        has_display: bool,
        has_notifier: bool,
    ) -> Arc<Self> {
        Self::new_in_opts(config, state_dir, Some(has_display), Some(has_notifier))
    }

    fn new_in_opts(
        config: &Config,
        state_dir: &std::path::Path,
        has_display: Option<bool>,
        has_notifier: Option<bool>,
    ) -> Arc<Self> {
        let mode_file = state_dir.join("approval_mode");
        let initial_mode = match std::fs::read_to_string(&mode_file) {
            Ok(raw) => ApprovalMode::parse(&raw).unwrap_or_else(|| {
                tracing::warn!("invalid saved approval mode, using ask. Set it with omakai mode ask");
                ApprovalMode::Ask
            }),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => config.approvals.mode,
            Err(e) => {
                tracing::warn!("cannot read saved approval mode ({e}), using ask");
                ApprovalMode::Ask
            }
        };
        Arc::new(Self {
            inner: Mutex::new(Inner::default()),
            changed: watch::channel(0).0,
            timeout: (config.approvals.timeout_secs > 0).then(|| Duration::from_secs(config.approvals.timeout_secs)),
            channel_timeout: (config.approvals.channel_timeout_secs > 0).then(|| Duration::from_secs(config.approvals.channel_timeout_secs)),
            notify: config.approvals.notify,
            has_display,
            has_notifier,
            computer_enabled: config.computer.enabled,
            approval_mode: Mutex::new(initial_mode),
            mode_file,
            active_work: std::sync::atomic::AtomicUsize::new(0),
        })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub fn touch(&self) {
        self.changed.send_modify(|n| *n += 1);
    }

    pub fn approval_mode(&self) -> ApprovalMode {
        *self.approval_mode.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub fn bypass(&self) -> bool {
        self.approval_mode() == ApprovalMode::Bypass
    }

    /// Set approval mode (`ask`, `auto`, or `bypass`). Remembered across restarts.
    pub fn set_mode(&self, mode: ApprovalMode) -> std::io::Result<()> {
        let mut current = self.approval_mode.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(dir) = self.mode_file.parent() {
            std::fs::create_dir_all(dir)?;
        }
        std::fs::write(&self.mode_file, format!("{}\n", mode.as_str()))?;
        *current = mode;
        drop(current);
        tracing::info!(mode = mode.as_str(), "approval mode changed");
        self.touch();
        Ok(())
    }

    /// The model could not be loaded, and why: shown until a model runs again. A model
    /// that failed to load is not "asleep", which promises it loads when asked.
    pub fn set_model_problem(&self, problem: Option<String>) {
        self.lock().model_problem = problem;
        self.touch();
    }

    /// What the keeper wants shown: its mode, the sleeping model and whether one is loading.
    pub fn set_keep(&self, keep: KeepMode, asleep: Option<String>, loading: bool) {
        {
            let mut inner = self.lock();
            inner.keep = keep;
            inner.asleep = asleep;
            inner.loading = loading;
        }
        self.touch();
    }

    /// Advertise the daemon's built-in loopback artifact server URL in [`Status`].
    pub fn set_artifacts_url(&self, url: Option<String>) {
        self.lock().artifacts_url = url;
        self.touch();
    }

    /// Attach the daemon's [`omakai_computer::ComputerHost`] so desktop control state transitions
    /// update `ComputerHost::pause`/`resume` atomically under the hub lock and live overlay signals
    /// flow straight into [`Status::desktop_overlay`].
    pub fn attach_computer(self: &Arc<Self>, computer: Arc<omakai_computer::ComputerHost>) {
        let weak = Arc::downgrade(self);
        computer.with_overlay_sink(Arc::new(HubOverlaySink(weak)));
        let mut inner = self.lock();
        if matches!(inner.desktop_control, DesktopControlState::Idle) {
            computer.resume();
        } else {
            computer.pause();
        }
        inner.computer = Some(computer);
        sync_computer_approval_pending(&inner);
    }

    /// Apply a live visual overlay signal emitted by [`omakai_computer::ComputerHost`].
    pub fn apply_overlay_signal(self: &Arc<Self>, signal: omakai_computer::OverlaySignal) {
        let mut spawn_expiry: Option<(u64, u64)> = None;
        {
            let mut inner = self.lock();
            match signal {
                omakai_computer::OverlaySignal::Acting { x, y, from_x, from_y, label, app } => {
                    inner.overlay_seq = inner.overlay_seq.wrapping_add(1);
                    inner.overlay_expires_at = None;
                    let (norm_x, norm_y, norm_from_x, norm_from_y, output) =
                        if let Some((nx, ny, mon)) =
                            inner.computer.as_ref().and_then(|c| c.normalize_logical_point(x, y))
                        {
                            let norm_from = from_x.zip(from_y).and_then(|(fx, fy)| {
                                inner
                                    .computer
                                    .as_ref()
                                    .and_then(|c| c.normalize_logical_point_on(fx, fy, &mon))
                            });
                            (
                                nx,
                                ny,
                                norm_from.map(|p| p.0),
                                norm_from.map(|p| p.1),
                                (!mon.is_empty()).then_some(mon),
                            )
                        } else {
                            (x, y, from_x, from_y, None)
                        };
                    inner.desktop_overlay = Some(omakai_proto::DesktopOverlay {
                        mode: "acting".into(),
                        x: Some(norm_x),
                        y: Some(norm_y),
                        from_x: norm_from_x,
                        from_y: norm_from_y,
                        label: Some(label),
                        app,
                        approval_id: None,
                        output,
                        markers: Vec::new(),
                        hide_for_capture: inner.overlay_capture_hide_depth > 0,
                    });
                }
                omakai_computer::OverlaySignal::ShowMe { markers, label, clear_after_secs, monitor } => {
                    inner.overlay_seq = inner.overlay_seq.wrapping_add(1);
                    let seq = inner.overlay_seq;
                    let output = monitor
                        .filter(|m| !m.is_empty())
                        .or_else(|| markers.iter().find_map(|m| m.monitor.clone().filter(|s| !s.is_empty())));
                    let proto_markers: Vec<omakai_proto::OverlayMarker> = markers
                        .into_iter()
                        .take(6)
                        .map(|m| omakai_proto::OverlayMarker {
                            index: m.index,
                            x: m.x,
                            y: m.y,
                            width: m.width,
                            height: m.height,
                        })
                        .collect();
                    inner.desktop_overlay = Some(omakai_proto::DesktopOverlay {
                        mode: "show_me".into(),
                        markers: proto_markers,
                        label: label.or_else(|| Some("Show me: follow numbered rings".into())),
                        output,
                        hide_for_capture: inner.overlay_capture_hide_depth > 0,
                        ..Default::default()
                    });
                    inner.overlay_expires_at =
                        Some(tokio::time::Instant::now() + Duration::from_secs(clear_after_secs));
                    spawn_expiry = Some((seq, clear_after_secs));
                }
                omakai_computer::OverlaySignal::CaptureHide(hidden) => {
                    if hidden {
                        inner.overlay_capture_hide_depth =
                            inner.overlay_capture_hide_depth.saturating_add(1);
                    } else {
                        inner.overlay_capture_hide_depth =
                            inner.overlay_capture_hide_depth.saturating_sub(1);
                    }
                    let is_hidden = inner.overlay_capture_hide_depth > 0;
                    if let Some(ov) = &mut inner.desktop_overlay {
                        ov.hide_for_capture = is_hidden;
                    }
                }
                omakai_computer::OverlaySignal::Clear => {
                    inner.overlay_seq = inner.overlay_seq.wrapping_add(1);
                    inner.overlay_expires_at = None;
                    inner.desktop_overlay = None;
                }
            }
        }
        self.touch();

        if let Some((seq, clear_after_secs)) = spawn_expiry
            && let Ok(handle) = tokio::runtime::Handle::try_current()
        {
            let weak = Arc::downgrade(self);
            handle.spawn(async move {
                tokio::time::sleep(Duration::from_secs(clear_after_secs)).await;
                if let Some(hub) = weak.upgrade() {
                    let cleared = {
                        let mut inner = hub.lock();
                        if inner.overlay_seq == seq {
                            inner.desktop_overlay = None;
                            inner.overlay_expires_at = None;
                            true
                        } else {
                            false
                        }
                    };
                    if cleared {
                        hub.touch();
                    }
                }
            });
        }
    }
    pub fn desktop_control_state(&self) -> DesktopControlState {
        self.lock().desktop_control.clone()
    }

    pub fn is_desktop_paused(&self) -> bool {
        let inner = self.lock();
        !matches!(inner.desktop_control, DesktopControlState::Idle)
            || inner.computer.as_ref().is_some_and(|c| c.is_paused())
    }

    pub fn is_desktop_emergency_stopped(&self) -> bool {
        matches!(self.lock().desktop_control, DesktopControlState::EmergencyStopped { .. })
    }

    pub fn can_viewer_inject(&self, session_key: &str) -> bool {
        self.viewer_input_token(session_key).is_ok()
    }

    /// Validate the owner and pin this input to its lease in the same critical section.
    pub fn viewer_input_token(&self, session_key: &str) -> Result<CancellationToken, String> {
        let inner = self.lock();
        match &inner.desktop_control {
            DesktopControlState::ViewerTakeover { session_key: holder, .. } if holder == session_key => {
                Ok(inner.viewer_cancel.clone())
            }
            DesktopControlState::EmergencyStopped { .. } => {
                Err("Desktop is emergency stopped. Resume on the desktop before sending input.".into())
            }
            _ => Err("Tap Take control before sending desktop input.".into()),
        }
    }

    /// Acquire interactive viewer takeover for `session_key`. Refused while `EmergencyStopped`
    /// or while another viewer holds the takeover lease.
    pub fn take_viewer_control(&self, session_key: &str) -> Result<u64, String> {
        let mut inner = self.lock();
        match &inner.desktop_control {
            DesktopControlState::Idle => {
                inner.desktop_generation += 1;
                let generation = inner.desktop_generation;
                inner.viewer_cancel = CancellationToken::new();
                inner.desktop_control = DesktopControlState::ViewerTakeover {
                    session_key: session_key.to_string(),
                    generation,
                };
                if let Some(computer) = &inner.computer {
                    computer.pause();
                }
                drop(inner);
                self.touch();
                Ok(generation)
            }
            DesktopControlState::ViewerTakeover { session_key: holder, generation } if holder == session_key => {
                Ok(*generation)
            }
            DesktopControlState::ViewerTakeover { .. } => {
                Err("Another viewer currently holds desktop control.".into())
            }
            DesktopControlState::EmergencyStopped { .. } => {
                Err("Desktop is emergency stopped. Resume on the desktop before taking control.".into())
            }
        }
    }

    /// Release interactive viewer takeover held by `session_key`, returning to `Idle`.
    /// Never clears `EmergencyStopped` and never releases another viewer's takeover lease.
    pub fn release_viewer_control(&self, session_key: &str) -> Result<bool, String> {
        let mut inner = self.lock();
        match &inner.desktop_control {
            DesktopControlState::Idle => Ok(false),
            DesktopControlState::ViewerTakeover { session_key: holder, .. } if holder == session_key => {
                inner.viewer_cancel.cancel();
                inner.desktop_control = DesktopControlState::Idle;
                if let Some(computer) = &inner.computer {
                    computer.resume();
                }
                drop(inner);
                self.touch();
                Ok(true)
            }
            DesktopControlState::ViewerTakeover { .. } => {
                Err("Another viewer currently holds desktop control.".into())
            }
            DesktopControlState::EmergencyStopped { .. } => {
                Err("Desktop is emergency stopped. Resume on the desktop to clear it.".into())
            }
        }
    }

    /// Atomically enter `EmergencyStopped` and pause the attached `ComputerHost`.
    pub fn enter_emergency_stop(&self) -> u64 {
        let mut inner = self.lock();
        inner.desktop_generation += 1;
        let generation = inner.desktop_generation;
        inner.viewer_cancel.cancel();
        inner.desktop_control = DesktopControlState::EmergencyStopped { generation };
        if let Some(computer) = &inner.computer {
            computer.pause();
        }
        drop(inner);
        self.touch();
        generation
    }

    /// Clear `EmergencyStopped` (or any active viewer takeover) and resume the attached `ComputerHost`.
    pub fn resume_desktop(&self) {
        let mut inner = self.lock();
        inner.viewer_cancel.cancel();
        inner.desktop_control = DesktopControlState::Idle;
        if let Some(computer) = &inner.computer {
            computer.resume();
        }
        drop(inner);
        self.touch();
    }

    /// Whether any turn or read-ahead prime is running.
    pub fn busy(&self) -> bool {
        self.active_work.load(std::sync::atomic::Ordering::SeqCst) > 0 || !self.lock().busy.is_empty()
    }

    /// Track work (an unassigned turn or read-ahead prime) so the keeper does not sleep mid-flight.
    pub fn track_work(&self) -> WorkGuard<'_> {
        self.active_work.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        WorkGuard(self)
    }

    pub fn subscribe(&self) -> watch::Receiver<u64> {
        self.changed.subscribe()
    }

    /// Mark a session as running a turn. False when it already is.
    pub fn begin(&self, session: &str) -> bool {
        self.begin_origin(session, None)
    }

    /// Mark a session as running a turn from `channel`. False when it already is.
    pub fn begin_channel(&self, session: &str, channel: &str) -> bool {
        self.begin_origin(session, Some(channel))
    }

    /// Mark a session as running a turn, noting the channel name when it came from an async channel.
    pub fn begin_origin(&self, session: &str, channel: Option<&str>) -> bool {
        let mut inner = self.lock();
        if inner.busy.iter().any(|s| s == session) {
            return false;
        }
        inner.busy.push(session.to_string());
        if let Some(ch) = channel {
            inner.channel_sessions.insert(session.to_string(), ch.to_string());
        }
        drop(inner);
        self.touch();
        true
    }

    pub fn end(&self, session: &str) {
        let mut inner = self.lock();
        inner.busy.retain(|s| s != session);
        inner.channel_sessions.remove(session);
        drop(inner);
        self.touch();
    }

    /// True while any turn belonging to `channel` is currently running.
    pub fn has_active_turn_for_channel(&self, channel: &str) -> bool {
        self.lock().channel_sessions.values().any(|ch| ch == channel)
    }

    /// Channel name currently executing an active turn for `session`, or `None` for desktop,
    /// trigger, subagent, or idle sessions.
    pub fn active_channel_for_session(&self, session: &str) -> Option<String> {
        self.lock().channel_sessions.get(session).cloned()
    }

    /// True when ANY pending approval or secret prompt belongs to a session OTHER than `owner`
    /// (including local desktop turns, triggers, or another channel). Used to lock remote
    /// `/d/<token>/input` against cross-session UI approval hijacking.
    pub fn has_other_pending_approval_or_secret(&self, owner: &str) -> bool {
        let inner = self.lock();
        let other_approval = inner.pending.values().any(|p| {
            let ch = inner
                .channel_sessions
                .get(&p.approval.session)
                .map(String::as_str)
                .or(p.approval.channel.as_deref());
            owner.is_empty() || ch != Some(owner)
        });
        if other_approval {
            return true;
        }
        inner.pending_secrets.values().any(|s| {
            let ch = inner.channel_sessions.get(&s.request.session).map(String::as_str);
            owner.is_empty() || ch != Some(owner)
        })
    }

    /// Pending approvals belonging to active turns of `channel` only (fails closed for other
    /// channels and desktop turns).
    pub fn pending_approvals_for_channel(&self, channel: &str) -> Vec<Approval> {
        let inner = self.lock();
        inner
            .pending
            .values()
            .filter(|p| inner.channel_sessions.get(&p.approval.session).is_some_and(|ch| ch == channel))
            .map(|p| p.approval.clone())
            .collect()
    }

    /// Answer a pending approval only if it belongs to `channel`. Refuses `AllowSession` when
    /// the approval is once-only (`!approval.allows_always()`).
    pub fn resolve_for_channel(&self, channel: &str, approval_id: &str, decision: Decision) -> Result<(), String> {
        let pending = {
            let mut inner = self.lock();
            let Some(existing) = inner.pending.get(approval_id) else {
                return Err("approval not found or already answered".into());
            };
            let owner_matches = inner.channel_sessions.get(&existing.approval.session).is_some_and(|ch| ch == channel);
            if !owner_matches {
                return Err("approval does not belong to this channel".into());
            }
            if decision == Decision::AllowSession && !existing.approval.allows_always() {
                return Err("this action always asks and cannot be allowed always".into());
            }
            let p = inner.pending.remove(approval_id);
            if p.is_some() {
                sync_computer_approval_pending(&inner);
            }
            p
        };
        let Some(pending) = pending else {
            return Err("approval not found or already answered".into());
        };
        let _ = pending.answer.send(decision);
        self.touch();
        Ok(())
    }

    /// Answer a pending approval. False when the id is unknown (already answered or timed out).
    pub fn resolve(&self, approval_id: &str, decision: Decision) -> bool {
        let pending = {
            let mut inner = self.lock();
            if decision == Decision::AllowSession
                && inner.pending.get(approval_id).is_some_and(|p| !p.approval.allows_always())
            {
                return false;
            }
            let p = inner.pending.remove(approval_id);
            if p.is_some() {
                sync_computer_approval_pending(&inner);
            }
            p
        };
        let Some(pending) = pending else { return false };
        let _ = pending.answer.send(decision);
        self.touch();
        true
    }

    /// True when `request_id` is still waiting for a secret response.
    pub fn has_pending_secret(&self, request_id: &str) -> bool {
        self.lock().pending_secrets.contains_key(request_id)
    }

    /// Answer a pending secret request. False when the id is unknown (already answered or timed out).
    pub fn resolve_secret(&self, request_id: &str, outcome: SecretOutcome) -> bool {
        let pending = {
            let mut inner = self.lock();
            let p = inner.pending_secrets.remove(request_id);
            if p.is_some() {
                sync_computer_approval_pending(&inner);
            }
            p
        };
        let Some(pending) = pending else { return false };
        let _ = pending.answer.send(outcome);
        self.touch();
        true
    }

    fn has_display(&self) -> bool {
        self.has_display.unwrap_or_else(env_has_display)
    }

    fn has_notifier(&self) -> bool {
        self.has_notifier.unwrap_or_else(omakai_omarchy::has_approval_notifier)
    }

    fn desktop_notifications_available(&self) -> bool {
        self.notify && self.has_display() && self.has_notifier()
    }

    /// Whether a desktop notification toast should be sent for `approval`.
    /// Skipped when headless (`DISPLAY` and `WAYLAND_DISPLAY` unset and no Wayland socket),
    /// when no notification sender (`omarchy-notification-send` or `notify-send`) is available,
    /// and for `computer__*` approvals when `[computer] enabled = true` AND at least one live
    /// `watch` subscriber (such as the bar widget / desktop overlay) is connected.
    fn should_notify_approval(&self, approval: &Approval) -> bool {
        let overlay_watcher_active = self.computer_enabled && self.changed.receiver_count() > 0;
        self.desktop_notifications_available()
            && !(overlay_watcher_active
                && approval.channel.is_none()
                && approval.tool.starts_with("computer__"))
    }

    /// Whether an approval raised during a non-interactive web request (`POST /t/<token>/api/ask`)
    /// has a realistic way to be answered by the desktop user:
    /// - an interactive `Call::Subscribe` watcher (e.g. bar widget / overlay) is attached, OR
    /// - desktop notifications are available AND the approval is not `always_ask` (a toast can
    ///   never allow an `always_ask` action).
    pub fn can_answer_web_approval(&self, approval: &Approval) -> bool {
        if self.changed.receiver_count() > 0 {
            return true;
        }
        self.desktop_notifications_available() && !approval.always_ask
    }

    /// Configured desktop approval timeout, if bounded.
    pub fn approval_timeout(&self) -> Option<Duration> {
        self.timeout
    }

    pub async fn status(&self, models: &dyn ModelManager) -> Status {
        let model = models.active().await;
        let model_running = model.is_some();
        let mut inner = self.lock();
        if model_running {
            // Whatever went wrong before, a model runs now.
            inner.model_problem = None;
        }
        let state = if !inner.pending.is_empty() || !inner.pending_secrets.is_empty() {
            State::WaitingApproval
        } else if !inner.busy.is_empty() {
            State::Thinking
        } else if inner.loading {
            State::Loading
        } else if model.is_none() && inner.model_problem.is_some() {
            State::ModelDown
        } else if model.is_none() && inner.asleep.is_some() {
            State::Asleep
        } else if model.is_none() {
            State::ModelDown
        } else {
            State::Idle
        };
        let desktop_paused = !matches!(inner.desktop_control, DesktopControlState::Idle)
            || inner.computer.as_ref().is_some_and(|c| c.is_paused());
        let desktop_emergency_stopped = matches!(inner.desktop_control, DesktopControlState::EmergencyStopped { .. });
        let desktop_overlay = compute_desktop_overlay(
            &inner,
            desktop_paused,
            desktop_emergency_stopped,
        );
        Status {
            protocol: omakai_proto::PROTOCOL_VERSION,
            version: env!("CARGO_PKG_VERSION").to_string(),
            state,
            model,
            pending_approvals: inner.pending.values().map(|p| p.approval.clone()).collect(),
            pending_secrets: inner.pending_secrets.values().map(|p| p.request.clone()).collect(),
            busy_sessions: inner.busy.clone(),
            approval_mode: self.approval_mode(),
            keep: inner.keep,
            asleep: if model_running { None } else { inner.asleep.clone() },
            model_problem: inner.model_problem.clone().or_else(|| models.health_notice()),
            artifacts_url: inner.artifacts_url.clone(),
            fixed_prompt_tokens: None,
            computer_enabled: self.computer_enabled,
            desktop_paused,
            desktop_emergency_stopped,
            desktop_overlay,
        }
    }
}

#[async_trait]
impl Approver for Hub {
    fn allows_everything(&self) -> bool {
        self.bypass()
    }

    fn approval_mode(&self) -> ApprovalMode {
        Hub::approval_mode(self)
    }

    async fn request(&self, mut approval: Approval) -> Decision {
        let bypass = self.bypass();
        let (answer, wait) = oneshot::channel();
        let id = approval.id.clone();
        let is_channel = {
            let mut inner = self.lock();
            let ch = inner.channel_sessions.get(&approval.session).cloned();
            let is_ch = ch.is_some();
            // The agent already applied the channel's mode. A desktop mode change
            // must never answer a question that was sent to a chat.
            if bypass && !is_ch && !approval.always_ask && !approval.once_only && approval.site.is_none() {
                return Decision::Allow;
            }
            approval.channel = ch;
            inner.pending.insert(id.clone(), Pending { approval: approval.clone(), answer });
            sync_computer_approval_pending(&inner);
            is_ch
        };
        let _cleanup = PendingGuard { hub: self, id: id.clone() };
        self.touch();

        // The desktop notification is a second way to answer; whichever comes first wins.
        let send_notification = self.should_notify_approval(&approval);
        let notification = async {
            if send_notification {
                match omakai_omarchy::notify_approval(&approval).await {
                    // The toast may have cut the command short, so for an approval that
                    // always asks it can only refuse. It offers no Allow; this holds even
                    // if one arrives.
                    Some(Decision::Allow | Decision::AllowSession) if is_channel || approval.always_ask || approval.once_only => std::future::pending().await,
                    Some(decision) => decision,
                    None => std::future::pending().await,
                }
            } else {
                std::future::pending().await
            }
        };

        let limit = if is_channel { self.channel_timeout } else { self.timeout };
        let timed_out = async {
            match limit {
                Some(d) => tokio::time::sleep(d).await,
                None => std::future::pending().await,
            }
        };

        let decision = tokio::select! {
            answered = wait => answered.unwrap_or(Decision::Deny),
            decision = notification => decision,
            _ = timed_out => {
                tracing::info!(approval = %id, "approval timed out; denying");
                Decision::Deny
            }
        };
        drop(_cleanup);
        decision
    }
}

#[async_trait]
impl SecretRequester for Hub {
    async fn request_secret(&self, request: SecretRequest, cancel: CancellationToken) -> SecretOutcome {
        let (answer, wait) = oneshot::channel();
        let id = request.id.clone();
        {
            let mut inner = self.lock();
            inner.pending_secrets.insert(id.clone(), PendingSecret { request, answer });
            sync_computer_approval_pending(&inner);
        }
        let _cleanup = PendingSecretGuard { hub: self, id: id.clone() };
        self.touch();

        // Give the user enough time to look up a credential in a password manager (at least 10 minutes, or no limit when timeout_secs = 0).
        let timed_out = async {
            match self.timeout {
                Some(d) => tokio::time::sleep(d.max(Duration::from_secs(600))).await,
                None => std::future::pending().await,
            }
        };
        let outcome = tokio::select! {
            answered = wait => answered.unwrap_or(SecretOutcome::Cancelled),
            _ = cancel.cancelled() => SecretOutcome::Cancelled,
            _ = timed_out => {
                tracing::info!(secret_request = %id, "secret request timed out; cancelling");
                SecretOutcome::Cancelled
            }
        };
        drop(_cleanup);
        outcome
    }
}

/// Bridges [`omakai_computer::OverlaySink`] signals directly into [`Hub`] status broadcasts.
struct HubOverlaySink(std::sync::Weak<Hub>);

impl omakai_computer::OverlaySink for HubOverlaySink {
    fn emit(&self, signal: omakai_computer::OverlaySignal) {
        if let Some(hub) = self.0.upgrade() {
            hub.apply_overlay_signal(signal);
        }
    }
}

/// Extract normalized `0..=1000` `(x, y)` coordinates and optional compositor output name for a
/// pending `computer__*` approval summary so the full-screen Quickshell overlay can anchor the
/// approval popover right beside the target on the matching monitor.
fn extract_approval_coords(
    summary: &str,
    session: &str,
    computer: Option<&omakai_computer::ComputerHost>,
) -> Option<(f64, f64, Option<String>)> {
    // 1. Check `ref#<id>` first against the session's cached AT-SPI2 snapshot (already normalized
    //    0..=1000 center coordinates plus monitor/output name), falling back to the latest snapshot.
    if let Some(rest) = summary.split("ref#").nth(1) {
        let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
        if let Ok(ref_id) = digits.parse::<u32>()
            && let Some((cx, cy, mon)) = computer.and_then(|c| {
                c.cached_ref_coords_in_session(session, ref_id)
                    .or_else(|| c.cached_ref_coords(ref_id))
            })
        {
            return Some((cx, cy, (!mon.is_empty()).then_some(mon)));
        }
    }
    // 2. Fall back to explicit normalized `(<x>, <y>)` pairs (e.g. `computer click (500, 420)`).
    let mut search = summary;
    while let Some(open) = search.find('(') {
        let after = &search[open + 1..];
        let Some(close) = after.find(')') else { break };
        let inside = &after[..close];
        if let Some((xs, ys)) = inside.split_once(',')
            && let (Ok(x), Ok(y)) = (xs.trim().parse::<f64>(), ys.trim().parse::<f64>())
            && (0.0..=1000.0).contains(&x)
            && (0.0..=1000.0).contains(&y)
        {
            let output = computer.and_then(|c| c.focused_monitor_name());
            return Some((x, y, output));
        }
        search = &after[close + 1..];
    }
    None
}

fn compute_desktop_overlay(
    inner: &Inner,
    desktop_paused: bool,
    desktop_emergency_stopped: bool,
) -> Option<omakai_proto::DesktopOverlay> {
    let expired = inner
        .overlay_expires_at
        .is_some_and(|exp| tokio::time::Instant::now() >= exp);
    let active_overlay = if expired {
        None
    } else {
        inner.desktop_overlay.as_ref()
    };

    if inner.overlay_capture_hide_depth > 0 {
        let mut hidden = active_overlay.cloned().unwrap_or_else(|| omakai_proto::DesktopOverlay {
            mode: "acting".into(),
            ..Default::default()
        });
        if hidden.mode == "show_me" {
            hidden.mode = "acting".into();
        }
        hidden.hide_for_capture = true;
        hidden.markers.clear();
        return Some(hidden);
    }

    if desktop_paused || desktop_emergency_stopped {
        let mut base = active_overlay.cloned().unwrap_or_default();
        let label = if desktop_emergency_stopped {
            "Desktop emergency stopped".to_string()
        } else {
            "Desktop control paused".to_string()
        };
        base.mode = "paused".into();
        base.label = Some(label);
        base.approval_id = None;
        base.markers.clear();
        base.hide_for_capture = false;
        return Some(base);
    }

    if !inner.pending.is_empty() || !inner.pending_secrets.is_empty() {
        // Only desktop-owned `computer__*` approvals drive the desktop approval overlay;
        // remote channel approvals (WhatsApp / Telegram) stay on their channel.
        if let Some(first) = inner.pending.values().find(|p| {
            p.approval.tool.starts_with("computer__")
                && !inner.channel_sessions.contains_key(&p.approval.session)
        }) {
            let approval = &first.approval;
            let (x, y, output) = match extract_approval_coords(
                &approval.summary,
                &approval.session,
                inner.computer.as_deref(),
            ) {
                Some((cx, cy, out)) => (
                    Some(cx),
                    Some(cy),
                    out.or_else(|| active_overlay.and_then(|o| o.output.clone())),
                ),
                None => (
                    active_overlay.and_then(|o| o.x),
                    active_overlay.and_then(|o| o.y),
                    active_overlay
                        .and_then(|o| o.output.clone())
                        .or_else(|| inner.computer.as_ref().and_then(|c| c.focused_monitor_name())),
                ),
            };
            return Some(omakai_proto::DesktopOverlay {
                mode: "approval".into(),
                x,
                y,
                from_x: None,
                from_y: None,
                label: Some(approval.summary.clone()),
                app: inner.computer.as_ref().and_then(|c| {
                    c.last_window_label_in_session(&approval.session)
                        .or_else(|| c.last_window_label())
                }),
                approval_id: Some(approval.id.clone()),
                output,
                markers: Vec::new(),
                hide_for_capture: false,
            });
        }
        // Anti-spoofing: never display Show-Me markers while any approval or secret request is pending.
        return active_overlay.and_then(|ov| {
            if ov.mode == "show_me" {
                None
            } else {
                let mut clean = ov.clone();
                clean.markers.clear();
                Some(clean)
            }
        });
    }

    active_overlay.cloned()
}

#[cfg(test)]
mod tests {
    use super::*;

    const DAY: Duration = Duration::from_secs(24 * 60 * 60);

    fn hub(timeout_secs: u64, channel_timeout_secs: u64) -> (tempfile::TempDir, Arc<Hub>) {
        let mut config = Config::default();
        config.approvals.timeout_secs = timeout_secs;
        config.approvals.channel_timeout_secs = channel_timeout_secs;
        config.approvals.notify = false;
        let dir = tempfile::tempdir().unwrap();
        let hub = Hub::new_in(&config, dir.path());
        (dir, hub)
    }

    #[test]
    fn saved_mode_overrides_config_and_invalid_state_fails_closed() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = Config::default();
        config.approvals.mode = ApprovalMode::Bypass;
        let hub = Hub::new_in(&config, dir.path());
        assert_eq!(hub.approval_mode(), ApprovalMode::Bypass);
        hub.set_mode(ApprovalMode::Auto).unwrap();
        assert_eq!(Hub::new_in(&config, dir.path()).approval_mode(), ApprovalMode::Auto);
        std::fs::write(&hub.mode_file, "invalid").unwrap();
        assert_eq!(Hub::new_in(&config, dir.path()).approval_mode(), ApprovalMode::Ask);
        std::fs::remove_file(&hub.mode_file).unwrap();
        std::fs::create_dir(&hub.mode_file).unwrap();
        assert!(hub.set_mode(ApprovalMode::Bypass).is_err());
        assert_eq!(hub.approval_mode(), ApprovalMode::Auto);
    }

    /// A model manager that only says whether a model runs.
    struct Models(std::sync::atomic::AtomicBool);

    #[async_trait]
    impl ModelManager for Models {
        async fn active(&self) -> Option<omakai_proto::ActiveModel> {
            self.0.load(std::sync::atomic::Ordering::SeqCst).then(|| omakai_proto::ActiveModel {
                recipe: "fast".into(),
                model: "fast".into(),
                context_tokens: 32768,
                location: "local".into(),
            })
        }
        async fn client(&self) -> anyhow::Result<Arc<dyn omakai_core::ModelClient>> {
            anyhow::bail!("unused")
        }
        async fn list(&self) -> anyhow::Result<Vec<omakai_proto::RecipeInfo>> {
            Ok(vec![])
        }
        async fn use_recipe(&self, _: &str, _: tokio::sync::mpsc::Sender<omakai_core::SwitchProgress>) -> anyhow::Result<omakai_proto::ActiveModel> {
            anyhow::bail!("unused")
        }
        async fn stop(&self) -> anyhow::Result<()> {
            Ok(())
        }
        async fn add(&self, _: &str) -> anyhow::Result<()> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn a_model_that_could_not_be_loaded_is_down_not_asleep() {
        let (_dir, hub) = hub(60, 0);
        let models = Models(std::sync::atomic::AtomicBool::new(false));
        // Nothing runs at start and the model waits to be needed: asleep, as before.
        hub.set_keep(KeepMode::AlwaysOn, Some("fast".into()), false);
        let status = hub.status(&models).await;
        assert_eq!((status.state, status.model_problem), (State::Asleep, None));

        // Loading it failed: "asleep, loads when you ask" would be a promise it cannot keep.
        hub.set_model_problem(Some("fast could not be loaded: its server does not answer".into()));
        let status = hub.status(&models).await;
        assert_eq!(status.state, State::ModelDown);
        assert_eq!(status.model_problem.as_deref(), Some("fast could not be loaded: its server does not answer"));

        // A model runs again, however it got there: the old failure is forgotten for good.
        models.0.store(true, std::sync::atomic::Ordering::SeqCst);
        let status = hub.status(&models).await;
        assert_eq!((status.state, status.model_problem), (State::Idle, None));
        models.0.store(false, std::sync::atomic::Ordering::SeqCst);
        let status = hub.status(&models).await;
        assert_eq!((status.state, status.model_problem), (State::Asleep, None));
    }

    fn approval(id: &str, session: &str) -> Approval {
        Approval {
            id: id.into(),
            session: session.into(),
            tool: "shell".into(),
            summary: "echo hi".into(),
            reason: "runs a command".into(),
            always_ask: true,
            once_only: false,
            site: None,
            channel: None,
        }
    }

    // The clock is paused in these tests: a wait of a day takes no time, and nothing
    // depends on how loaded the machine is.

    #[tokio::test(start_paused = true)]
    async fn a_desktop_approval_times_out_as_a_no_and_a_channel_one_waits_for_its_answer() {
        let (_dir, hub) = hub(120, 0);

        assert!(hub.begin("desktop-s"));
        assert_eq!(hub.request(approval("a-desk", "desktop-s")).await, Decision::Deny);
        assert!(!hub.resolve("a-desk", Decision::Allow), "a timed-out approval is gone");
        hub.end("desktop-s");

        assert!(hub.begin_channel("chan-s", "telegram"));
        let h = hub.clone();
        let ask = tokio::spawn(async move { h.request(approval("a-chan", "chan-s")).await });
        tokio::time::sleep(DAY).await;
        assert!(!ask.is_finished(), "nobody answered, so nothing was decided");
        assert!(hub.resolve("a-chan", Decision::Allow));
        assert_eq!(ask.await.unwrap(), Decision::Allow);
        hub.end("chan-s");
    }

    #[tokio::test(start_paused = true)]
    async fn a_channel_approval_with_a_limit_times_out_as_a_no() {
        let (_dir, hub) = hub(120, 300);
        assert!(hub.begin_channel("chan-s", "telegram"));
        let started = tokio::time::Instant::now();
        assert_eq!(hub.request(approval("a-chan", "chan-s")).await, Decision::Deny);
        assert_eq!(started.elapsed(), Duration::from_secs(300), "the channel's limit, not the desktop's");
        assert!(!hub.resolve("a-chan", Decision::Allow));
    }

    #[tokio::test(start_paused = true)]
    async fn only_a_turn_begun_by_a_channel_gets_the_channel_wait() {
        let (_dir, hub) = hub(120, 0);
        // The same session, once the channel's turn is over, run from the desktop.
        assert!(hub.begin_channel("s", "telegram"));
        hub.end("s");
        assert!(hub.begin("s"));
        assert_eq!(hub.request(approval("a1", "s")).await, Decision::Deny);
        hub.end("s");
        // A session the hub was never told about is the desktop's.
        assert_eq!(hub.request(approval("a2", "unknown")).await, Decision::Deny);
    }

    #[tokio::test(start_paused = true)]
    async fn an_endless_wait_ends_when_the_turn_is_stopped_and_leaves_nothing_pending() {
        let (_dir, hub) = hub(0, 0);
        assert!(hub.begin("desktop-s"));
        let h = hub.clone();
        let ask = tokio::spawn(async move { h.request(approval("a-desk", "desktop-s")).await });
        tokio::time::sleep(DAY).await;
        assert!(!ask.is_finished(), "timeout_secs = 0 waits");
        // A stopped turn drops the request, as the agent does when its turn is cancelled.
        ask.abort();
        let _ = ask.await;
        assert!(!hub.resolve("a-desk", Decision::Allow), "a late yes finds nothing to allow");
        hub.end("desktop-s");
        assert!(!hub.busy());
    }

    #[test]
    fn viewer_input_is_pinned_to_one_lease() {
        let (_dir, hub) = hub(0, 0);
        hub.take_viewer_control("phone").unwrap();
        let first = hub.viewer_input_token("phone").unwrap();
        assert!(hub.viewer_input_token("tablet").is_err());
        assert!(hub.release_viewer_control("tablet").is_err());
        assert!(!first.is_cancelled());
        hub.release_viewer_control("phone").unwrap();
        hub.take_viewer_control("phone").unwrap();
        let second = hub.viewer_input_token("phone").unwrap();
        assert!(first.is_cancelled());
        assert!(!second.is_cancelled());
        hub.resume_desktop();
        assert!(second.is_cancelled());
    }

    #[tokio::test]
    async fn desktop_control_state_separates_viewer_takeover_from_emergency_stop() {
        let config = Config::default();
        let (_dir, hub) = hub(60, 0);
        let computer = omakai_computer::ComputerHost::new(&config);
        let models = Models(std::sync::atomic::AtomicBool::new(true));
        hub.attach_computer(computer.clone());

        assert_eq!(hub.desktop_control_state(), DesktopControlState::Idle);
        assert!(!computer.is_paused());
        let st = hub.status(&models).await;
        assert!(!st.desktop_paused);
        assert!(!st.desktop_emergency_stopped);

        // Viewer takeover pauses agent mutations and grants injection ONLY to the holder.
        let gen1 = hub.take_viewer_control("telegram").unwrap();
        assert_eq!(
            hub.desktop_control_state(),
            DesktopControlState::ViewerTakeover { session_key: "telegram".into(), generation: gen1 }
        );
        assert!(computer.is_paused());
        assert!(hub.can_viewer_inject("telegram"));
        assert!(!hub.can_viewer_inject("whatsapp"));
        assert!(hub.take_viewer_control("whatsapp").is_err());
        assert!(hub.release_viewer_control("whatsapp").is_err());
        let st = hub.status(&models).await;
        assert!(st.desktop_paused);
        assert!(!st.desktop_emergency_stopped);

        // Emergency stop replaces takeover, keeps ComputerHost paused, and denies viewer injection.
        let gen2 = hub.enter_emergency_stop();
        assert!(gen2 > gen1);
        assert_eq!(hub.desktop_control_state(), DesktopControlState::EmergencyStopped { generation: gen2 });
        assert!(computer.is_paused());
        assert!(hub.is_desktop_emergency_stopped());
        assert!(!hub.can_viewer_inject("telegram"));
        let st = hub.status(&models).await;
        assert!(st.desktop_paused);
        assert!(st.desktop_emergency_stopped);

        // Releasing viewer takeover or trying to retake MUST NOT clear emergency stop.
        assert!(hub.release_viewer_control("telegram").is_err());
        assert!(hub.take_viewer_control("telegram").is_err());
        assert!(hub.is_desktop_emergency_stopped());
        assert!(computer.is_paused());
        assert!(!hub.can_viewer_inject("telegram"));

        // Explicit resume clears emergency stop and unpauses ComputerHost.
        hub.resume_desktop();
        assert_eq!(hub.desktop_control_state(), DesktopControlState::Idle);
        assert!(!computer.is_paused());
        assert!(!hub.is_desktop_emergency_stopped());
        let st = hub.status(&models).await;
        assert!(!st.desktop_paused);
        assert!(!st.desktop_emergency_stopped);

        // Normal takeover -> release cycle returns cleanly to Idle.
        let gen3 = hub.take_viewer_control("telegram").unwrap();
        assert!(gen3 > gen2);
        assert!(computer.is_paused());
        assert_eq!(hub.release_viewer_control("telegram"), Ok(true));
        assert_eq!(hub.desktop_control_state(), DesktopControlState::Idle);
        assert!(!computer.is_paused());
    }

    #[tokio::test]
    async fn desktop_overlay_tracks_acting_capture_hide_approval_and_pause() {
        let config = Config::default();
        let (_dir, hub) = hub(60, 0);
        let computer = omakai_computer::ComputerHost::new(&config);
        let models = Models(std::sync::atomic::AtomicBool::new(true));
        hub.attach_computer(computer.clone());

        assert!(hub.status(&models).await.desktop_overlay.is_none());

        // 1. Acting signal propagates coordinates and narration.
        hub.apply_overlay_signal(omakai_computer::OverlaySignal::Acting {
            x: 620.0,
            y: 180.0,
            from_x: Some(200.0),
            from_y: Some(400.0),
            label: "Click Start".into(),
            app: Some("chromium".into()),
        });
        let ov = hub.status(&models).await.desktop_overlay.expect("acting overlay");
        assert_eq!(ov.mode, "acting");
        assert_eq!((ov.x, ov.y), (Some(620.0), Some(180.0)));
        assert!(!ov.hide_for_capture);

        // 2. CaptureHide(true) forces hide_for_capture even when no acting overlay is set.
        hub.apply_overlay_signal(omakai_computer::OverlaySignal::Clear);
        hub.apply_overlay_signal(omakai_computer::OverlaySignal::CaptureHide(true));
        let ov = hub.status(&models).await.desktop_overlay.expect("capture-hide sentinel");
        assert!(ov.hide_for_capture);
        hub.apply_overlay_signal(omakai_computer::OverlaySignal::CaptureHide(false));
        assert!(hub.status(&models).await.desktop_overlay.is_none());

        // 3. Pending computer__* approval anchors overlay at parsed (x, y) coords.
        let h_req = hub.clone();
        let ask = tokio::spawn(async move {
            h_req
                .request(Approval {
                    id: "ap-click".into(),
                    session: "s1".into(),
                    tool: "computer__click".into(),
                    summary: "computer click (512, 340) [left] in chromium".into(),
                    reason: "injects a real mouse click".into(),
                    always_ask: false,
                    once_only: false,
                    site: None,
                    channel: None,
                })
                .await
        });
        tokio::task::yield_now().await;
        let ov = hub.status(&models).await.desktop_overlay.expect("approval overlay");
        assert_eq!(ov.mode, "approval");
        assert_eq!((ov.x, ov.y), (Some(512.0), Some(340.0)));
        assert_eq!(ov.approval_id.as_deref(), Some("ap-click"));
        assert!(hub.resolve("ap-click", Decision::Deny));
        assert_eq!(ask.await.unwrap(), Decision::Deny);

        // 4. Emergency stop switches overlay to paused.
        hub.enter_emergency_stop();
        let ov = hub.status(&models).await.desktop_overlay.expect("paused overlay");
        assert_eq!(ov.mode, "paused");
        hub.resume_desktop();
        assert!(hub.status(&models).await.desktop_overlay.is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn show_me_overlay_populates_markers_enforces_anti_spoofing_and_auto_expires() {
        let config = Config::default();
        let (_dir, hub) = hub(60, 0);
        let computer = omakai_computer::ComputerHost::new(&config);
        let models = Models(std::sync::atomic::AtomicBool::new(true));
        hub.attach_computer(computer);

        let mut watcher = hub.subscribe();
        let sample_markers = vec![
            omakai_computer::OverlayMarkerSpec {
                index: 1,
                x: 187.5,
                y: 150.0,
                width: Some(62.5),
                height: Some(50.0),
                monitor: Some("DP-1".into()),
            },
            omakai_computer::OverlayMarkerSpec {
                index: 2,
                x: 500.0,
                y: 420.0,
                width: None,
                height: None,
                monitor: Some("DP-1".into()),
            },
        ];

        // 1. ShowMe populates Status.desktop_overlay with mode == "show_me", output, and numbered markers.
        hub.apply_overlay_signal(omakai_computer::OverlaySignal::ShowMe {
            markers: sample_markers.clone(),
            label: None,
            clear_after_secs: 15,
            monitor: Some("DP-1".into()),
        });
        let ov = hub.status(&models).await.desktop_overlay.expect("show_me overlay");
        assert_eq!(ov.mode, "show_me");
        assert_eq!(ov.label.as_deref(), Some("Show me: follow numbered rings"));
        assert_eq!(ov.output.as_deref(), Some("DP-1"));
        assert_eq!(ov.markers.len(), 2);
        assert_eq!(ov.markers[0].index, 1);
        assert_eq!(ov.markers[0].width, Some(62.5));
        assert_eq!(ov.markers[1].index, 2);
        assert!(!ov.hide_for_capture);

        // 2a. CaptureHide(true) suppresses Show-Me markers immediately.
        hub.apply_overlay_signal(omakai_computer::OverlaySignal::CaptureHide(true));
        let hidden = hub.status(&models).await.desktop_overlay.expect("capture-hide overlay");
        assert!(hidden.hide_for_capture);
        assert_ne!(hidden.mode, "show_me");
        assert!(hidden.markers.is_empty());
        hub.apply_overlay_signal(omakai_computer::OverlaySignal::CaptureHide(false));
        let restored = hub.status(&models).await.desktop_overlay.expect("restored show_me");
        assert_eq!(restored.mode, "show_me");
        assert_eq!(restored.markers.len(), 2);

        // 2b. Pending approval (non-computer AND computer) suppresses Show-Me markers immediately.
        let h_req = hub.clone();
        let ask_shell = tokio::spawn(async move { h_req.request(approval("ap-shell", "s1")).await });
        tokio::task::yield_now().await;
        let during_shell = hub.status(&models).await.desktop_overlay;
        assert!(
            during_shell
                .as_ref()
                .is_none_or(|o| o.mode != "show_me" && o.markers.is_empty()),
            "Show-Me markers must be suppressed during non-computer approval: {during_shell:?}"
        );
        assert!(hub.resolve("ap-shell", Decision::Deny));
        assert_eq!(ask_shell.await.unwrap(), Decision::Deny);

        let h_req2 = hub.clone();
        let ask_comp = tokio::spawn(async move {
            h_req2
                .request(Approval {
                    id: "ap-comp".into(),
                    session: "s1".into(),
                    tool: "computer__click".into(),
                    summary: "computer click (200, 300) [left]".into(),
                    reason: "click".into(),
                    always_ask: false,
                    once_only: false,
                    site: None,
                    channel: None,
                })
                .await
        });
        tokio::task::yield_now().await;
        let during_comp = hub.status(&models).await.desktop_overlay.expect("approval overlay");
        assert_eq!(during_comp.mode, "approval");
        assert!(during_comp.markers.is_empty());
        assert!(hub.resolve("ap-comp", Decision::Deny));
        assert_eq!(ask_comp.await.unwrap(), Decision::Deny);

        // 2c. Pending secret request suppresses Show-Me markers immediately.
        let h_sec = hub.clone();
        let cancel_sec = CancellationToken::new();
        let cancel_sec_bg = cancel_sec.clone();
        let ask_sec = tokio::spawn(async move {
            h_sec
                .request_secret(
                    SecretRequest {
                        id: "sec-1".into(),
                        session: "s1".into(),
                        name: "github".into(),
                        kind: "token".into(),
                        origin: None,
                        username: None,
                        env_var: None,
                        prompt: "Enter token".into(),
                    },
                    cancel_sec_bg,
                )
                .await
        });
        tokio::task::yield_now().await;
        let during_sec = hub.status(&models).await.desktop_overlay;
        assert!(
            during_sec
                .as_ref()
                .is_none_or(|o| o.mode != "show_me" && o.markers.is_empty()),
            "Show-Me markers must be suppressed during secret request: {during_sec:?}"
        );
        assert!(hub.resolve_secret("sec-1", SecretOutcome::Cancelled));
        let _ = ask_sec.await;

        // 2d. EmergencyStop suppresses Show-Me markers immediately.
        hub.enter_emergency_stop();
        let during_stop = hub.status(&models).await.desktop_overlay.expect("paused overlay");
        assert_eq!(during_stop.mode, "paused");
        assert!(during_stop.markers.is_empty());
        hub.resume_desktop();

        // 3. Auto-expiry clears Show-Me markers and notifies subscribers.
        let _ = watcher.borrow_and_update();
        tokio::time::advance(Duration::from_secs(16)).await;
        tokio::task::yield_now().await;
        assert!(watcher.has_changed().unwrap(), "expiry task must call touch() for subscribers");
        assert!(hub.status(&models).await.desktop_overlay.is_none());

        // 4. Superseding ShowMe with a newer ShowMe invalidates the earlier expiry timer via overlay_seq.
        hub.apply_overlay_signal(omakai_computer::OverlaySignal::ShowMe {
            markers: sample_markers.clone(),
            label: None,
            clear_after_secs: 5,
            monitor: Some("DP-1".into()),
        });
        tokio::time::advance(Duration::from_secs(3)).await;
        hub.apply_overlay_signal(omakai_computer::OverlaySignal::ShowMe {
            markers: vec![omakai_computer::OverlayMarkerSpec {
                index: 1,
                x: 750.0,
                y: 250.0,
                width: None,
                height: None,
                monitor: Some("HDMI-A-1".into()),
            }],
            label: None,
            clear_after_secs: 20,
            monitor: None,
        });
        // Past the first 5s timer, the newer 20s overlay must still be active and inherit marker.monitor as output.
        tokio::time::advance(Duration::from_secs(4)).await;
        tokio::task::yield_now().await;
        let still_active = hub.status(&models).await.desktop_overlay.expect("newer show_me still active");
        assert_eq!(still_active.mode, "show_me");
        assert_eq!(still_active.output.as_deref(), Some("HDMI-A-1"));
        assert_eq!(still_active.markers.len(), 1);
        assert_eq!(still_active.markers[0].x, 750.0);

        // Once the newer 20s timer elapses, it clears cleanly.
        tokio::time::advance(Duration::from_secs(17)).await;
        tokio::task::yield_now().await;
        assert!(hub.status(&models).await.desktop_overlay.is_none());
    }

    #[tokio::test]
    async fn computer_enabled_populates_status_and_suppresses_redundant_computer_toasts() {
        let models = Models(std::sync::atomic::AtomicBool::new(true));
        let computer_approval = Approval {
            id: "ap-comp".into(),
            session: "s1".into(),
            tool: "computer__click".into(),
            summary: "computer click (500, 400) [left]".into(),
            reason: "click".into(),
            always_ask: false,
            once_only: false,
            site: None,
            channel: None,
        };
        let shell_approval = approval("ap-shell", "s1");

        // Default config: computer disabled, notify enabled -> both tools notify, status reports false.
        let mut cfg_off = Config::default();
        cfg_off.approvals.notify = true;
        cfg_off.computer.enabled = false;
        let dir = tempfile::tempdir().unwrap();
        let hub_off = Hub::new_in(&cfg_off, dir.path());
        assert!(!hub_off.status(&models).await.computer_enabled);
        assert!(hub_off.should_notify_approval(&computer_approval));
        assert!(hub_off.should_notify_approval(&shell_approval));

        // Computer enabled + notify enabled + NO watch subscriber -> toast STILL fires so approvals are not missed.
        let mut cfg_on = Config::default();
        cfg_on.approvals.notify = true;
        cfg_on.computer.enabled = true;
        let hub_on = Hub::new_in(&cfg_on, dir.path());
        assert!(hub_on.status(&models).await.computer_enabled);
        assert!(hub_on.should_notify_approval(&computer_approval));
        assert!(hub_on.should_notify_approval(&shell_approval));

        // Once a live watcher (bar widget / overlay) subscribes, redundant computer__* toasts are suppressed.
        let _watcher = hub_on.subscribe();
        assert!(!hub_on.should_notify_approval(&computer_approval));
        assert!(hub_on.should_notify_approval(&shell_approval));
        drop(_watcher);
        assert!(hub_on.should_notify_approval(&computer_approval));

        // Notify disabled -> neither tool notifies even when computer is enabled.
        let mut cfg_quiet = Config::default();
        cfg_quiet.approvals.notify = false;
        cfg_quiet.computer.enabled = true;
        let hub_quiet = Hub::new_in(&cfg_quiet, dir.path());
        assert!(hub_quiet.status(&models).await.computer_enabled);
        assert!(!hub_quiet.should_notify_approval(&computer_approval));
        assert!(!hub_quiet.should_notify_approval(&shell_approval));

        // Generic profile graphical desktops (GNOME/KDE/Sway) get approval toasts when a display
        // and notifier (`notify-send` / `omarchy-notification-send`) exist, while headless hosts
        // or hosts without a notifier return false cleanly.
        let mut cfg_generic = Config::default();
        cfg_generic.approvals.notify = true;
        let hub_generic_desktop =
            Hub::new_in_with(&cfg_generic, dir.path(), SystemProfile::Generic, true, true);
        assert!(hub_generic_desktop.should_notify_approval(&shell_approval));
        assert!(hub_generic_desktop.can_answer_web_approval(&Approval {
            always_ask: false,
            ..shell_approval.clone()
        }));
        assert!(!hub_generic_desktop.can_answer_web_approval(&shell_approval));

        let hub_generic_no_notifier =
            Hub::new_in_with(&cfg_generic, dir.path(), SystemProfile::Generic, true, false);
        assert!(!hub_generic_no_notifier.should_notify_approval(&shell_approval));
        assert!(!hub_generic_no_notifier.can_answer_web_approval(&Approval {
            always_ask: false,
            ..shell_approval.clone()
        }));

        let hub_generic_headless =
            Hub::new_in_with(&cfg_generic, dir.path(), SystemProfile::Generic, false, true);
        assert!(!hub_generic_headless.should_notify_approval(&shell_approval));
        assert!(!hub_generic_headless.can_answer_web_approval(&Approval {
            always_ask: false,
            ..shell_approval.clone()
        }));

        let hub_headless =
            Hub::new_in_with(&cfg_generic, dir.path(), SystemProfile::Omarchy, false, true);
        assert!(!hub_headless.should_notify_approval(&shell_approval));
        assert!(!hub_headless.can_answer_web_approval(&Approval {
            always_ask: false,
            ..shell_approval
        }));
    }

    #[tokio::test]
    async fn pending_approvals_sync_computer_lock_and_capture_hide_is_refcounted() {
        let models = Models(std::sync::atomic::AtomicBool::new(true));
        let mut cfg = Config::default();
        cfg.approvals.notify = false;
        cfg.computer.enabled = true;
        let dir = tempfile::tempdir().unwrap();
        let hub = Hub::new_in(&cfg, dir.path());
        let computer = omakai_computer::ComputerHost::new(&cfg);
        hub.attach_computer(computer.clone());
        assert!(!computer.is_approval_pending());

        // Pending approval immediately locks ComputerHost until resolved.
        let req_hub = hub.clone();
        let req_task = tokio::spawn(async move {
            req_hub.request(approval("ap-lock", "s1")).await
        });
        tokio::task::yield_now().await;
        assert!(computer.is_approval_pending());
        assert!(hub.resolve("ap-lock", Decision::Allow));
        assert_eq!(req_task.await.unwrap(), Decision::Allow);
        assert!(!computer.is_approval_pending());

        // Pending secret request locks ComputerHost and unlocks even if the task is aborted mid-select.
        let sec_hub = hub.clone();
        let cancel = CancellationToken::new();
        let sec_req = SecretRequest {
            id: "sec-lock".into(),
            session: "s1".into(),
            name: "api_key".into(),
            kind: "token".into(),
            origin: None,
            username: None,
            env_var: None,
            prompt: "Enter API key".into(),
        };
        let sec_task = tokio::spawn(async move { sec_hub.request_secret(sec_req, cancel).await });
        tokio::task::yield_now().await;
        assert!(computer.is_approval_pending());
        sec_task.abort();
        let _ = sec_task.await;
        assert!(!computer.is_approval_pending());
        assert!(!hub.has_pending_secret("sec-lock"));

        // Overlapping CaptureHide(true) calls stay hidden until both emit CaptureHide(false).
        hub.apply_overlay_signal(omakai_computer::OverlaySignal::CaptureHide(true));
        hub.apply_overlay_signal(omakai_computer::OverlaySignal::CaptureHide(true));
        assert!(hub.status(&models).await.desktop_overlay.as_ref().is_some_and(|o| o.hide_for_capture));
        hub.apply_overlay_signal(omakai_computer::OverlaySignal::CaptureHide(false));
        assert!(hub.status(&models).await.desktop_overlay.as_ref().is_some_and(|o| o.hide_for_capture));
        hub.apply_overlay_signal(omakai_computer::OverlaySignal::CaptureHide(false));
        assert!(hub.status(&models).await.desktop_overlay.is_none());
    }

    #[tokio::test]
    async fn channel_scoped_approvals_only_see_and_resolve_own_channel() {
        let (_dir, hub) = hub(60, 0);
        hub.set_mode(ApprovalMode::Bypass).unwrap();
        assert!(hub.begin_channel("tg-s", "telegram"));
        assert!(hub.begin_channel("wa-s", "whatsapp"));
        assert!(hub.begin("desk-s"));

        let mut tg_ap = approval("ap-tg", "tg-s");
        tg_ap.always_ask = true;
        tg_ap.once_only = false;
        tg_ap.site = Some("example.com".into());

        // Ordinary channel prompts still support session grants in chat.
        let mut tg_shell_ap = approval("ap-tg-shell", "tg-s");
        tg_shell_ap.always_ask = false;
        tg_shell_ap.once_only = false;
        tg_shell_ap.site = None;

        // Genuine `force_ask` channel approval: `once_only = true`, refuses `AllowSession`.
        let mut wa_ap = approval("ap-wa", "wa-s");
        wa_ap.always_ask = true;
        wa_ap.once_only = true;

        let mut desk_ap = approval("ap-desk", "desk-s");
        desk_ap.tool = "computer__key".into();

        let h1 = hub.clone();
        let tg_wait = tokio::spawn(async move { h1.request(tg_ap).await });
        let h1b = hub.clone();
        let tg_shell_wait = tokio::spawn(async move { h1b.request(tg_shell_ap).await });
        let h2 = hub.clone();
        let wa_wait = tokio::spawn(async move { h2.request(wa_ap).await });
        let h3 = hub.clone();
        let desk_wait = tokio::spawn(async move { h3.request(desk_ap).await });

        for _ in 0..50 {
            if hub.pending_approvals_for_channel("telegram").len() == 2
                && hub.pending_approvals_for_channel("whatsapp").len() == 1
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }

        // Each channel sees only its own pending approvals.
        assert_eq!(hub.pending_approvals_for_channel("telegram").len(), 2);
        assert_eq!(hub.pending_approvals_for_channel("whatsapp").len(), 1);
        assert_eq!(hub.pending_approvals_for_channel("whatsapp")[0].id, "ap-wa");

        // Cross-channel and desktop approvals cannot be resolved by telegram.
        assert!(hub.resolve_for_channel("telegram", "ap-wa", Decision::Allow).is_err());
        assert!(hub.resolve_for_channel("telegram", "ap-desk", Decision::Allow).is_err());

        // Genuine force_ask (`once_only = true`) channel approval refuses AllowSession.
        assert!(!hub.resolve("ap-wa", Decision::AllowSession));
        assert!(hub.resolve_for_channel("whatsapp", "ap-wa", Decision::AllowSession).is_err());

        assert!(!hub.resolve("ap-desk", Decision::AllowSession));
        assert!(hub.resolve_for_channel("telegram", "ap-tg-shell", Decision::AllowSession).is_ok());
        assert_eq!(tg_shell_wait.await.unwrap(), Decision::AllowSession);

        // Site approval accepts AllowSession; once-only accepts Deny.
        assert!(hub.resolve_for_channel("telegram", "ap-tg", Decision::AllowSession).is_ok());
        assert_eq!(tg_wait.await.unwrap(), Decision::AllowSession);
        assert!(hub.resolve_for_channel("whatsapp", "ap-wa", Decision::Deny).is_ok());
        assert_eq!(wa_wait.await.unwrap(), Decision::Deny);
        assert!(hub.resolve("ap-desk", Decision::Allow));
        assert_eq!(desk_wait.await.unwrap(), Decision::Allow);

        hub.end("tg-s");
        hub.end("wa-s");
        hub.end("desk-s");
    }

    #[tokio::test]
    async fn ref_approval_coords_use_normalized_center_and_output_not_raw_pixels() {
        use omakai_computer::{
            A11yBackend, A11yElement, A11ySnapshot, AbsPoint, CaptureRect, CapturedScreen,
            ComputerBackend, DesktopState, KeyCombo, MonitorInfo, MouseButton, OverlayRect,
            StopToken, WindowInfo,
        };
        use omakai_core::{ToolCtx, ToolProvider};

        struct MultiMonBackend;
        #[async_trait]
        impl ComputerBackend for MultiMonBackend {
            async fn own_overlay_rects(&self) -> anyhow::Result<Vec<OverlayRect>> {
                Ok(vec![])
            }
            async fn desktop_state(&self) -> anyhow::Result<DesktopState> {
                let win = WindowInfo {
                    address: "0xabc123".into(),
                    class: "Firefox".into(),
                    title: "Settings".into(),
                    workspace: "2".into(),
                    x: 1920,
                    y: 0,
                    width: 2560,
                    height: 1440,
                    focused: true,
                    floating: false,
                };
                Ok(DesktopState {
                    monitors: vec![
                        MonitorInfo {
                            name: "DP-1".into(),
                            x: 0,
                            y: 0,
                            width: 1920,
                            height: 1080,
                            scale: 1.0,
                            transform: 0,
                            focused: false,
                            active_workspace: "1".into(),
                            special_workspace: String::new(),
                        },
                        MonitorInfo {
                            name: "DP-2".into(),
                            x: 1920,
                            y: 0,
                            width: 2560,
                            height: 1440,
                            scale: 1.0,
                            transform: 0,
                            focused: true,
                            active_workspace: "2".into(),
                            special_workspace: String::new(),
                        },
                    ],
                    active_window: Some(win.clone()),
                    windows: vec![win],
                })
            }
            async fn capture_jpeg(&self, _: Option<&str>, _: u32, _: u8) -> anyhow::Result<CapturedScreen> {
                anyhow::bail!("unused")
            }
            async fn capture_region_jpeg(&self, _: CaptureRect, _: u32, _: u8) -> anyhow::Result<CapturedScreen> {
                anyhow::bail!("unused")
            }
            async fn focus_window(&self, _: &str) -> anyhow::Result<()> {
                Ok(())
            }
            async fn pointer_move(&self, _: AbsPoint, _: (f64, f64), _: StopToken) -> anyhow::Result<()> {
                Ok(())
            }
            async fn pointer_click(&self, _: AbsPoint, _: (f64, f64), _: MouseButton, _: bool, _: StopToken) -> anyhow::Result<()> {
                Ok(())
            }
            async fn pointer_drag(&self, _: AbsPoint, _: AbsPoint, _: (f64, f64), _: MouseButton, _: StopToken) -> anyhow::Result<()> {
                Ok(())
            }
            async fn pointer_scroll(&self, _: AbsPoint, _: (f64, f64), _: f64, _: f64, _: StopToken) -> anyhow::Result<()> {
                Ok(())
            }
            async fn send_text(&self, _: &str, _: StopToken) -> anyhow::Result<()> {
                Ok(())
            }
            async fn send_key(&self, _: &KeyCombo, _: StopToken) -> anyhow::Result<()> {
                Ok(())
            }
        }

        struct FakeA11y;
        #[async_trait]
        impl A11yBackend for FakeA11y {
            async fn snapshot(&self, active_window: Option<&WindowInfo>) -> anyhow::Result<A11ySnapshot> {
                let addr = active_window.map(|w| w.address.clone()).unwrap_or_default();
                Ok(A11ySnapshot {
                    window_address: addr.clone(),
                    app_name: "Firefox".into(),
                    truncated: false,
                    note: None,
                    coords_normalized: true,
                    elements: vec![A11yElement {
                        r#ref: 1,
                        role: "push button".into(),
                        label: "Save".into(),
                        // Placed on second monitor DP-2 (x=1920..4480, y=0..1440):
                        // center = (1920 + 640 + 64, 360 + 36) = (2624, 396) in raw logical pixels,
                        // which normalizes on DP-2 to (704/2560*1000 = 275.0, 396/1440*1000 = 275.0).
                        x: 2560.0,
                        y: 360.0,
                        width: 128.0,
                        height: 72.0,
                        window_address: addr,
                    }],
                })
            }
        }

        let cfg = omakai_core::config::ComputerConfig { enabled: true, ..Default::default() };
        let computer = omakai_computer::ComputerHost::with_backend(cfg, Arc::new(MultiMonBackend));
        computer.with_a11y_backend(Arc::new(FakeA11y));

        // Populate cached snapshot and multi-monitor layout via computer__snapshot.
        let tools = computer.clone().tools().await;
        let snap_tool = tools.into_iter().find(|t| t.spec().name == "computer__snapshot").unwrap();
        let ctx = ToolCtx::new("s1", std::env::temp_dir(), CancellationToken::new());
        assert!(!snap_tool.call(serde_json::json!({}), &ctx).await.is_error);

        let (_dir, hub) = hub(60, 0);
        let models = Models(std::sync::atomic::AtomicBool::new(true));
        hub.attach_computer(computer);

        // 1. Desktop ref#1 approval produces normalized 0..=1000 center coords + DP-2 output (never raw x=2624!).
        let h_req = hub.clone();
        let ask = tokio::spawn(async move {
            h_req
                .request(Approval {
                    id: "ap-ref".into(),
                    session: "s1".into(),
                    tool: "computer__click".into(),
                    summary: "computer click ref#1 (push button \"Save\") [left] in Firefox".into(),
                    reason: "click".into(),
                    always_ask: false,
                    once_only: false,
                    site: None,
                    channel: None,
                })
                .await
        });
        tokio::task::yield_now().await;
        let st = hub.status(&models).await;
        assert_eq!(st.pending_approvals.len(), 1);
        assert_eq!(st.pending_approvals[0].channel, None);
        let ov = st.desktop_overlay.expect("ref approval overlay");
        assert_eq!(ov.mode, "approval");
        assert_eq!(ov.output.as_deref(), Some("DP-2"));
        let x = ov.x.expect("x");
        let y = ov.y.expect("y");
        assert!((0.0..=1000.0).contains(&x) && (0.0..=1000.0).contains(&y), "must be normalized 0..=1000, got ({x}, {y})");
        assert!((x - 275.0).abs() < 0.01, "expected x=275.0, got {x}");
        assert!((y - 275.0).abs() < 0.01, "expected y=275.0, got {y}");
        assert!(hub.resolve("ap-ref", Decision::Deny));
        assert_eq!(ask.await.unwrap(), Decision::Deny);

        // 2. Acting signal on DP-2 normalizes logical pixels into 0..=1000 and populates output = DP-2.
        hub.apply_overlay_signal(omakai_computer::OverlaySignal::Acting {
            x: 1920.0 + 1280.0,
            y: 720.0,
            from_x: Some(1920.0 + 640.0),
            from_y: Some(360.0),
            label: "Click Save".into(),
            app: Some("Firefox".into()),
        });
        let acting = hub.status(&models).await.desktop_overlay.expect("acting overlay");
        assert_eq!(acting.mode, "acting");
        assert_eq!(acting.output.as_deref(), Some("DP-2"));
        assert!((acting.x.unwrap() - 500.0).abs() < 0.01);
        assert!((acting.y.unwrap() - 500.0).abs() < 0.01);
        assert!((acting.from_x.unwrap() - 250.0).abs() < 0.01);
        assert!((acting.from_y.unwrap() - 250.0).abs() < 0.01);
        hub.apply_overlay_signal(omakai_computer::OverlaySignal::Clear);

        // 3. Remote channel computer__* approval carries `channel = Some("telegram")` and does NOT
        //    drive the desktop approval overlay.
        assert!(hub.begin_channel("tg-s", "telegram"));
        let h_chan = hub.clone();
        let chan_ask = tokio::spawn(async move {
            h_chan
                .request(Approval {
                    id: "ap-tg-comp".into(),
                    session: "tg-s".into(),
                    tool: "computer__click".into(),
                    summary: "computer click (500, 500) [left]".into(),
                    reason: "click".into(),
                    always_ask: true,
                    once_only: false,
                    site: None,
                    channel: None,
                })
                .await
        });
        tokio::task::yield_now().await;
        let chan_st = hub.status(&models).await;
        assert_eq!(chan_st.pending_approvals.len(), 1);
        assert_eq!(chan_st.pending_approvals[0].channel.as_deref(), Some("telegram"));
        assert!(
            chan_st.desktop_overlay.is_none(),
            "remote channel approval must not pop up desktop approval overlay: {:?}",
            chan_st.desktop_overlay
        );
        assert!(hub.resolve("ap-tg-comp", Decision::Deny));
        assert_eq!(chan_ask.await.unwrap(), Decision::Deny);
        hub.end("tg-s");
    }
}
