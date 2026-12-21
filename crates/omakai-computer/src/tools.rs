//! Deferred `computer__*` tools, [`OverlaySink`], and [`ComputerHost`] (`ToolProvider`).

use crate::a11y::{
    A11yBackend, A11yElement, A11ySnapshot, AtSpi2Backend, MAX_A11Y_NODES, SnapshotViewOptions,
    element_center_to_abs, element_within_window, format_snapshot_view,
    sanitize_snapshot_for_window,
};
use crate::capture::{
    self, CaptureRect, CapturedFrame, CapturedScreen, DEFAULT_CROP_QUALITY,
    DEFAULT_SCREENSHOT_QUALITY, DesktopState, MonitorInfo, OverlayRect, WindowInfo,
    clamp_window_capture_rect, crop_region_bounds, desktop_bounds, normalized_box_to_rect,
    normalized_to_abs, render_crop_512, select_monitor, validate_window_address,
    window_monitor_bounds,
};
use crate::keyboard::{self, KeyCombo, parse_key_combo, validate_type_text};
use crate::preflight::{
    MAX_OBSERVED_SESSIONS, MonitorLayoutEntry, ObservedWindow, PendingPin, PreflightBaseline,
    SessionObservation, insert_bounded, monitor_layout, terminal_text_deny_reason,
    verify_focus_preflight, verify_keyboard_preflight, verify_live_terminal_guard,
    verify_pointer_coords_preflight, verify_ref_preflight,
};
use crate::wayland::{
    self, AbsPoint, CursorSampler, INTERFERENCE_ERROR_MSG, InterferenceGuard, MouseButton,
    StopToken,
};
use anyhow::{Result, bail};
use async_trait::async_trait;
use omakai_core::config::{ComputerConfig, PointerSpeed};
use omakai_core::image::load_image_bytes;
use omakai_core::{
    CancellationToken, Config, RiskDecision, Tool, ToolCtx, ToolOutput, ToolProvider, ToolSpec,
    excerpt,
};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};
use tokio::sync::{Mutex as AsyncMutex, MutexGuard as AsyncMutexGuard, Notify};

/// Refusal message returned when an agent-initiated pointer target lands on Omakai's own
/// desktop overlay, capsule, bar widget, or approval surface.
pub const OWN_OVERLAY_ERROR_MSG: &str =
    "Refused: target falls on Omakai's own desktop overlay. Target the underlying application instead.";

/// Refusal message returned when an agent attempts mutating desktop input targeting Omakai's own
/// chat TUI, Spaces Preview Panel, or daemon-launched terminal window.
pub const OWN_WINDOW_ERROR_MSG: &str =
    "Refused: target or active window is an Omakai surface. Focus a different application window first.";

/// True when `win` identifies one of Omakai's own windows (the `org.omakai.chat` TUI,
/// `org.omakai.*` managed terminals, or loopback Spaces Preview Panel / live viewer windows).
pub fn is_omakai_window(win: &WindowInfo) -> bool {
    let class_low = win.class.trim().to_ascii_lowercase();
    if class_low == "org.omakai.chat"
        || class_low.starts_with("org.omakai.")
        || class_low == "omakai"
        || class_low.starts_with("omakai-")
    {
        return true;
    }
    let title_low = win.title.trim().to_ascii_lowercase();
    if title_low == "omakai"
        || title_low == "omakai chat"
        || title_low == "omakai spaces"
        || title_low.starts_with("omakai · ")
        || title_low.starts_with("omakai - ")
        || title_low.starts_with("omakai — ")
        || title_low.contains("omakai preview")
    {
        return true;
    }
    let is_loopback = title_low.contains("127.0.0.1") || title_low.contains("localhost");
    is_loopback
        && (title_low.contains("/t/")
            || title_low.contains("/d/")
            || title_low.contains("/open/"))
}

/// True when any line of `text` begins with an Omakai TUI/channel slash control command
/// (`/bypass`, `/mode`, `/channel`, `/approve`) that could self-escalate approval settings.
pub fn contains_tui_control_command(text: &str) -> bool {
    const CONTROL_CMDS: &[&str] = &["/bypass", "/mode", "/channel", "/approve"];
    text.split(['\n', '\r']).any(|line| {
        let trimmed = line.trim_start().to_ascii_lowercase();
        CONTROL_CMDS.iter().any(|cmd| {
            trimmed == *cmd
                || trimmed
                    .strip_prefix(cmd)
                    .is_some_and(|rest| rest.starts_with(char::is_whitespace))
        })
    })
}

/// Refusal message returned when an agent attempts desktop input while any approval or secret
/// prompt is waiting for the user (prevents another session from clicking Allow/Always or typing
/// Return into an approval dialog or bar popup).
pub const APPROVAL_PENDING_ERROR_MSG: &str =
    "Desktop input is blocked while an approval or secret prompt is waiting for the user.";

/// Default settle delay after emitting `OverlaySignal::CaptureHide(true)` before invoking `grim`
/// for model-facing screenshots/crops, giving Quickshell time to hide the layer surface.
pub const CAPTURE_HIDE_SETTLE_DELAY: Duration = Duration::from_millis(65);

/// Maximum number of retained native-resolution screenshot frames kept across all sessions
/// (at most 1 frame per session, LRU-evicted beyond this global cap so memory stays bounded).
pub const MAX_RETAINED_FRAMES: usize = 4;

/// Default maximum age for a retained native-resolution screenshot frame before `computer__crop`
/// falls back to a live `grim -g` region capture.
pub const RETAINED_FRAME_TTL: Duration = Duration::from_secs(60);

/// Retained native-resolution full-monitor screenshot frame for zero-flicker local `computer__crop`.
#[derive(Debug, Clone)]
struct RetainedFrame {
    native_bytes: Arc<Vec<u8>>,
    monitor_name: String,
    monitor_x: i32,
    monitor_y: i32,
    monitor_width: u32,
    monitor_height: u32,
    monitor_transform: i32,
    monitor_scale_millis: i64,
    monitor_layout: Vec<MonitorLayoutEntry>,
    captured_at: Instant,
    touched: u64,
}

impl RetainedFrame {
    fn from_capture(
        native_bytes: Arc<Vec<u8>>,
        monitor: &MonitorInfo,
        monitors: &[MonitorInfo],
        captured_at: Instant,
        touched: u64,
    ) -> Self {
        let entry = MonitorLayoutEntry::from_monitor(monitor);
        Self {
            native_bytes,
            monitor_name: entry.name,
            monitor_x: entry.x,
            monitor_y: entry.y,
            monitor_width: entry.width,
            monitor_height: entry.height,
            monitor_transform: entry.transform,
            monitor_scale_millis: entry.scale_millis,
            monitor_layout: monitor_layout(monitors),
            captured_at,
            touched,
        }
    }

    fn matches_layout(&self, live_monitors: &[MonitorInfo]) -> bool {
        self.monitor_layout == monitor_layout(live_monitors)
    }

    fn matches_monitor(&self, monitor: &MonitorInfo) -> bool {
        let entry = MonitorLayoutEntry::from_monitor(monitor);
        self.monitor_name == entry.name
            && self.monitor_x == entry.x
            && self.monitor_y == entry.y
            && self.monitor_width == entry.width
            && self.monitor_height == entry.height
            && self.monitor_transform == entry.transform
            && self.monitor_scale_millis == entry.scale_millis
    }

    fn is_expired(&self, now: Instant, ttl: Duration) -> bool {
        now.saturating_duration_since(self.captured_at) >= ttl
    }
}

/// One numbered marker spec emitted by `computer__annotate` in normalized `0..1000` coordinates.
/// Strictly numeric/geometric: markers never carry text, HTML, or custom styling.
#[derive(Debug, Clone, PartialEq)]
pub struct OverlayMarkerSpec {
    pub index: u32,
    pub x: f64,
    pub y: f64,
    pub width: Option<f64>,
    pub height: Option<f64>,
    pub monitor: Option<String>,
}

/// Overlay lifecycle signals emitted around screenshots, Show-Me guidance, and pointer actions.
#[derive(Debug, Clone, PartialEq)]
pub enum OverlaySignal {
    Acting {
        x: f64,
        y: f64,
        from_x: Option<f64>,
        from_y: Option<f64>,
        label: String,
        app: Option<String>,
    },
    ShowMe {
        markers: Vec<OverlayMarkerSpec>,
        label: Option<String>,
        clear_after_secs: u64,
        monitor: Option<String>,
    },
    CaptureHide(bool),
    Clear,
}

/// Sink for optional desktop overlay feedback during computer-use actions.
pub trait OverlaySink: Send + Sync {
    fn emit(&self, signal: OverlaySignal);
}

struct NoopOverlaySink;

impl OverlaySink for NoopOverlaySink {
    fn emit(&self, _signal: OverlaySignal) {}
}

/// Drop guard that emits `CaptureHide(true)` on enter and ALWAYS restores `CaptureHide(false)` on exit.
struct CaptureHideGuard {
    sink: Arc<dyn OverlaySink>,
}

impl CaptureHideGuard {
    fn enter(sink: Arc<dyn OverlaySink>) -> Self {
        sink.emit(OverlaySignal::CaptureHide(true));
        Self { sink }
    }
}

impl Drop for CaptureHideGuard {
    fn drop(&mut self) {
        self.sink.emit(OverlaySignal::CaptureHide(false));
    }
}

/// Drop guard that emits `Acting { .. }` before a pointer action and ALWAYS emits `Clear` on exit.
struct ActingGuard {
    sink: Arc<dyn OverlaySink>,
}

impl ActingGuard {
    fn enter(
        sink: Arc<dyn OverlaySink>,
        x: f64,
        y: f64,
        from_x: Option<f64>,
        from_y: Option<f64>,
        label: String,
        app: Option<String>,
    ) -> Self {
        sink.emit(OverlaySignal::Acting { x, y, from_x, from_y, label, app });
        Self { sink }
    }
}

impl Drop for ActingGuard {
    fn drop(&mut self) {
        self.sink.emit(OverlaySignal::Clear);
    }
}

/// Drop guard that scopes `InterferenceGuard`'s virtual-cursor baseline to one active
/// mutating action: re-baselines on entry and always clears back to `None` on exit
/// (including error, cancel, or drop) so normal user mouse movement between actions never
/// false-trips the interference guard.
struct InterferenceScope {
    last_virtual: Arc<Mutex<Option<(f64, f64)>>>,
}

impl InterferenceScope {
    fn enter(last_virtual: Arc<Mutex<Option<(f64, f64)>>>, baseline: Option<(f64, f64)>) -> Self {
        let scope = Self { last_virtual };
        scope.rebaseline(baseline);
        scope
    }

    fn rebaseline(&self, baseline: Option<(f64, f64)>) {
        if let Ok(mut guard) = self.last_virtual.lock() {
            *guard = baseline.filter(|(x, y)| x.is_finite() && y.is_finite());
        }
    }
}

impl Drop for InterferenceScope {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.last_virtual.lock() {
            *guard = None;
        }
    }
}

/// Backend interface for desktop observation and input injection.
/// Production uses [`WaylandBackend`]; unit tests inject a fake backend.
#[async_trait]
pub trait ComputerBackend: Send + Sync {
    async fn desktop_state(&self) -> Result<DesktopState>;
    async fn own_overlay_rects(&self) -> Result<Vec<OverlayRect>> {
        Ok(Vec::new())
    }
    async fn capture_jpeg(&self, monitor: Option<&str>, max_width: u32, quality: u8) -> Result<CapturedScreen>;
    async fn capture_native_and_downscaled(
        &self,
        monitor: Option<&str>,
        max_width: u32,
        quality: u8,
    ) -> Result<CapturedFrame> {
        let screen = self.capture_jpeg(monitor, max_width, quality).await?;
        let native_bytes = Arc::new(screen.bytes.clone());
        Ok(CapturedFrame { screen, native_bytes })
    }
    async fn capture_region_jpeg(
        &self,
        rect: CaptureRect,
        max_width: u32,
        quality: u8,
    ) -> Result<CapturedScreen> {
        let _ = rect;
        self.capture_jpeg(None, max_width, quality).await
    }
    async fn focus_window(&self, address: &str) -> Result<()>;
    async fn pointer_move(&self, pt: AbsPoint, origin: (f64, f64), stop: StopToken) -> Result<()>;
    async fn pointer_click(
        &self,
        pt: AbsPoint,
        origin: (f64, f64),
        button: MouseButton,
        double: bool,
        stop: StopToken,
    ) -> Result<()>;
    async fn pointer_drag(
        &self,
        from: AbsPoint,
        to: AbsPoint,
        origin: (f64, f64),
        button: MouseButton,
        stop: StopToken,
    ) -> Result<()>;
    async fn pointer_scroll(
        &self,
        pt: AbsPoint,
        origin: (f64, f64),
        dx: f64,
        dy: f64,
        stop: StopToken,
    ) -> Result<()>;
    async fn send_text(&self, text: &str, stop: StopToken) -> Result<()>;
    async fn send_key(&self, combo: &KeyCombo, stop: StopToken) -> Result<()>;
}

/// Real Wayland/Hyprland backend (`grim` + `hyprctl` + `zwlr_virtual_pointer_v1` + `wtype`).
pub struct WaylandBackend {
    speed: PointerSpeed,
}

impl WaylandBackend {
    pub fn new(speed: PointerSpeed) -> Self {
        Self { speed }
    }

    async fn cursor_origin(
        &self,
        origin: (f64, f64),
        extent_x: u32,
        extent_y: u32,
        stop: &StopToken,
    ) -> Result<Option<AbsPoint>> {
        stop.check()?;
        if self.speed == PointerSpeed::Instant {
            return Ok(None);
        }
        let pos = tokio::select! {
            biased;
            _ = stop.wait_stopped() => {
                stop.check()?;
                return Ok(None);
            }
            pos = capture::query_cursor_pos(origin.0, origin.1, extent_x, extent_y) => pos,
        };
        stop.check()?;
        Ok(pos)
    }
}

#[async_trait]
impl ComputerBackend for WaylandBackend {
    async fn desktop_state(&self) -> Result<DesktopState> {
        capture::query_desktop_state().await
    }

    async fn own_overlay_rects(&self) -> Result<Vec<OverlayRect>> {
        capture::query_own_overlay_rects().await
    }

    async fn capture_jpeg(&self, monitor: Option<&str>, max_width: u32, quality: u8) -> Result<CapturedScreen> {
        capture::capture_jpeg(monitor, max_width, quality).await
    }

    async fn capture_native_and_downscaled(
        &self,
        monitor: Option<&str>,
        max_width: u32,
        quality: u8,
    ) -> Result<CapturedFrame> {
        capture::capture_native_and_downscaled(monitor, max_width, quality).await
    }

    async fn capture_region_jpeg(
        &self,
        rect: CaptureRect,
        max_width: u32,
        quality: u8,
    ) -> Result<CapturedScreen> {
        capture::capture_region_jpeg(rect, max_width, quality).await
    }

    async fn focus_window(&self, address: &str) -> Result<()> {
        capture::focus_window(address).await
    }

    async fn pointer_move(&self, pt: AbsPoint, origin: (f64, f64), stop: StopToken) -> Result<()> {
        let from = self.cursor_origin(origin, pt.extent_x, pt.extent_y, &stop).await?;
        wayland::pointer_move(from, pt, origin, self.speed, stop).await
    }

    async fn pointer_click(
        &self,
        pt: AbsPoint,
        origin: (f64, f64),
        button: MouseButton,
        double: bool,
        stop: StopToken,
    ) -> Result<()> {
        let from = self.cursor_origin(origin, pt.extent_x, pt.extent_y, &stop).await?;
        wayland::pointer_click(from, pt, origin, button, double, self.speed, stop).await
    }

    async fn pointer_drag(
        &self,
        from: AbsPoint,
        to: AbsPoint,
        origin: (f64, f64),
        button: MouseButton,
        stop: StopToken,
    ) -> Result<()> {
        let cursor = self.cursor_origin(origin, from.extent_x, from.extent_y, &stop).await?;
        wayland::pointer_drag(cursor, from, to, origin, button, self.speed, stop).await
    }

    async fn pointer_scroll(
        &self,
        pt: AbsPoint,
        origin: (f64, f64),
        dx: f64,
        dy: f64,
        stop: StopToken,
    ) -> Result<()> {
        let from = self.cursor_origin(origin, pt.extent_x, pt.extent_y, &stop).await?;
        wayland::pointer_scroll(from, pt, origin, dx, dy, self.speed, stop).await
    }

    async fn send_text(&self, text: &str, stop: StopToken) -> Result<()> {
        keyboard::send_text(text, self.speed, &stop).await
    }

    async fn send_key(&self, combo: &KeyCombo, stop: StopToken) -> Result<()> {
        keyboard::send_key(combo, &stop).await
    }
}

/// Shared state for computer-use configuration, backend, emergency pause, per-session
/// desktop observations/snapshots, approval-time pending pins, mutating action mutex,
/// physical mouse interference tracking, and overlay hook.
struct ComputerInner {
    config: ComputerConfig,
    backend: Arc<dyn ComputerBackend>,
    a11y: RwLock<Arc<dyn A11yBackend>>,
    overlay: RwLock<Arc<dyn OverlaySink>>,
    capture_hide_settle: RwLock<Duration>,
    cursor_sampler: RwLock<CursorSampler>,
    last_virtual: Arc<Mutex<Option<(f64, f64)>>>,
    last_overlay_pos: Mutex<Option<(f64, f64)>>,
    interference_triggered: Arc<AtomicBool>,
    paused: Arc<AtomicBool>,
    approval_pending: Arc<AtomicBool>,
    pause_notify: Arc<Notify>,
    action_lock: AsyncMutex<()>,
    observations: RwLock<HashMap<String, SessionObservation>>,
    pending_pins: Mutex<HashMap<String, PendingPin>>,
    retained_frames: Arc<Mutex<HashMap<String, RetainedFrame>>>,
    retained_frame_ttl: RwLock<Duration>,
    last_active_window: RwLock<Option<WindowInfo>>,
    last_monitors: RwLock<Vec<MonitorInfo>>,
    next_seq: AtomicU64,
}

/// Owns computer-use configuration, backend, emergency pause state, AT-SPI2 cache, and overlay sink.
#[derive(Clone)]
pub struct ComputerHost {
    inner: Arc<ComputerInner>,
}

impl ComputerHost {
    pub fn new(config: &Config) -> Arc<Self> {
        let speed = config.computer.effective_pointer_speed();
        let host = Self::with_backend(config.computer.clone(), Arc::new(WaylandBackend::new(speed)));
        host.with_capture_hide_settle(CAPTURE_HIDE_SETTLE_DELAY);
        host
    }

    pub fn with_backend(config: ComputerConfig, backend: Arc<dyn ComputerBackend>) -> Arc<Self> {
        Arc::new(Self {
            inner: Arc::new(ComputerInner {
                config,
                backend,
                a11y: RwLock::new(Arc::new(AtSpi2Backend::new())),
                overlay: RwLock::new(Arc::new(NoopOverlaySink)),
                capture_hide_settle: RwLock::new(Duration::ZERO),
                cursor_sampler: RwLock::new(Arc::new(capture::query_cursor_logical_sync)),
                last_virtual: Arc::new(Mutex::new(None)),
                last_overlay_pos: Mutex::new(None),
                interference_triggered: Arc::new(AtomicBool::new(false)),
                paused: Arc::new(AtomicBool::new(false)),
                approval_pending: Arc::new(AtomicBool::new(false)),
                pause_notify: Arc::new(Notify::new()),
                action_lock: AsyncMutex::new(()),
                observations: RwLock::new(HashMap::new()),
                pending_pins: Mutex::new(HashMap::new()),
                retained_frames: Arc::new(Mutex::new(HashMap::new())),
                retained_frame_ttl: RwLock::new(RETAINED_FRAME_TTL),
                last_active_window: RwLock::new(None),
                last_monitors: RwLock::new(Vec::new()),
                next_seq: AtomicU64::new(1),
            }),
        })
    }

    /// Attach an [`OverlaySink`] to receive `CaptureHide`, `Acting`, and `Clear` signals.
    pub fn with_overlay_sink(&self, sink: Arc<dyn OverlaySink>) {
        if let Ok(mut guard) = self.inner.overlay.write() {
            *guard = sink;
        }
    }

    /// Override the settle delay waited after `CaptureHide(true)` before model-facing captures.
    pub fn with_capture_hide_settle(&self, delay: Duration) {
        if let Ok(mut guard) = self.inner.capture_hide_settle.write() {
            *guard = delay;
        }
    }

    fn capture_hide_settle(&self) -> Duration {
        self.inner
            .capture_hide_settle
            .read()
            .map(|g| *g)
            .unwrap_or(Duration::ZERO)
    }

    /// Override the AT-SPI2 accessibility backend (useful for portable tests).
    pub fn with_a11y_backend(&self, backend: Arc<dyn A11yBackend>) {
        if let Ok(mut guard) = self.inner.a11y.write() {
            *guard = backend;
        }
    }

    /// Override the fast logical cursor sampler used for physical interference detection.
    pub fn with_cursor_sampler(&self, sampler: CursorSampler) {
        if let Ok(mut guard) = self.inner.cursor_sampler.write() {
            *guard = sampler;
        }
    }

    /// Record the last virtual cursor position sent by Omakai (logical desktop coordinates).
    pub fn record_virtual_cursor(&self, x: f64, y: f64) {
        if x.is_finite()
            && y.is_finite()
            && let Ok(mut guard) = self.inner.last_virtual.lock()
        {
            *guard = Some((x, y));
        }
    }

    fn record_overlay_pos(&self, x: f64, y: f64) {
        if x.is_finite()
            && y.is_finite()
            && let Ok(mut guard) = self.inner.last_overlay_pos.lock()
        {
            *guard = Some((x, y));
        }
    }

    async fn sample_cursor_async(&self) -> Option<(f64, f64)> {
        let sampler = self.cursor_sampler();
        tokio::task::spawn_blocking(move || sampler())
            .await
            .ok()
            .flatten()
            .filter(|(x, y)| x.is_finite() && y.is_finite())
    }

    async fn overlay_trail_origin(&self) -> Option<(f64, f64)> {
        self.sample_cursor_async()
            .await
            .or_else(|| self.inner.last_overlay_pos.lock().ok().and_then(|g| *g))
    }

    fn clear_virtual_cursor(&self) {
        if let Ok(mut guard) = self.inner.last_virtual.lock() {
            *guard = None;
        }
    }

    fn enter_pointer_interference_scope(&self) -> InterferenceScope {
        InterferenceScope::enter(self.inner.last_virtual.clone(), None)
    }

    async fn enter_keyboard_interference_scope(&self) -> InterferenceScope {
        let live = self.sample_cursor_async().await;
        InterferenceScope::enter(self.inner.last_virtual.clone(), live)
    }

    /// Check whether any logical target coordinate lands inside Omakai's own interactive
    /// desktop overlay, capsule, bar widget, approval card, or mode menu surfaces. Fails closed
    /// if the compositor layer query errors so input is never injected with unknown overlay bounds.
    async fn check_own_overlay_targets(&self, points: &[(f64, f64)]) -> Option<ToolOutput> {
        let rects = match self.inner.backend.own_overlay_rects().await {
            Ok(rects) => rects,
            Err(err) => {
                return Some(ToolOutput::error(format!(
                    "Blocked desktop input: could not verify Omakai overlay bounds ({err})."
                )));
            }
        };
        for &(lx, ly) in points {
            if rects.iter().any(|r| r.contains(lx, ly)) {
                return Some(ToolOutput::error(OWN_OVERLAY_ERROR_MSG));
            }
        }
        None
    }

    fn check_own_focus_target(&self, addr: &str, state: &DesktopState) -> Option<ToolOutput> {
        let target = state
            .windows
            .iter()
            .find(|w| w.address.eq_ignore_ascii_case(addr))
            .or_else(|| {
                state
                    .active_window
                    .as_ref()
                    .filter(|w| w.address.eq_ignore_ascii_case(addr))
            });
        if target.is_some_and(is_omakai_window) {
            return Some(ToolOutput::error(OWN_WINDOW_ERROR_MSG));
        }
        None
    }

    fn check_own_active_window(&self, state: &DesktopState) -> Option<ToolOutput> {
        if state.active_window.as_ref().is_some_and(is_omakai_window) {
            return Some(ToolOutput::error(OWN_WINDOW_ERROR_MSG));
        }
        None
    }

    fn check_own_pointer_targets(&self, points: &[(f64, f64)], state: &DesktopState) -> Option<ToolOutput> {
        if let Some(refused) = self.check_own_active_window(state) {
            return Some(refused);
        }
        let mut visible_workspaces: Vec<&str> = Vec::new();
        for m in &state.monitors {
            if !m.active_workspace.is_empty() {
                visible_workspaces.push(m.active_workspace.as_str());
            }
            if !m.special_workspace.is_empty() {
                visible_workspaces.push(m.special_workspace.as_str());
            }
        }
        let active_ws = state
            .active_window
            .as_ref()
            .map(|w| w.workspace.as_str())
            .filter(|ws| !ws.is_empty());
        for w in &state.windows {
            if !is_omakai_window(w) || w.width <= 0 || w.height <= 0 {
                continue;
            }
            let ws_visible = if w.workspace.is_empty() || w.workspace.starts_with("special:") {
                true
            } else if !visible_workspaces.is_empty() {
                visible_workspaces.contains(&w.workspace.as_str())
                    || active_ws == Some(w.workspace.as_str())
            } else {
                active_ws.is_none() || active_ws == Some(w.workspace.as_str())
            };
            if !ws_visible {
                continue;
            }
            let rect = OverlayRect {
                x: w.x,
                y: w.y,
                width: w.width as u32,
                height: w.height as u32,
            };
            if points.iter().any(|&(lx, ly)| rect.contains(lx, ly)) {
                return Some(ToolOutput::error(OWN_WINDOW_ERROR_MSG));
            }
        }
        None
    }

    fn overlay_sink(&self) -> Arc<dyn OverlaySink> {
        self.inner
            .overlay
            .read()
            .map(|g| g.clone())
            .unwrap_or_else(|_| Arc::new(NoopOverlaySink))
    }

    fn a11y_backend(&self) -> Arc<dyn A11yBackend> {
        self.inner
            .a11y
            .read()
            .map(|g| g.clone())
            .unwrap_or_else(|_| Arc::new(AtSpi2Backend::new()))
    }

    fn cursor_sampler(&self) -> CursorSampler {
        self.inner
            .cursor_sampler
            .read()
            .map(|g| g.clone())
            .unwrap_or_else(|_| Arc::new(capture::query_cursor_logical_sync))
    }

    pub fn enabled(&self) -> bool {
        self.inner.config.enabled
    }

    pub fn dry_run(&self) -> bool {
        self.inner.config.dry_run
    }

    pub fn config(&self) -> &ComputerConfig {
        &self.inner.config
    }

    /// Override the maximum age for retained native-resolution screenshot frames before
    /// `computer__crop` falls back to a live `grim -g` region capture.
    pub fn with_retained_frame_ttl(&self, ttl: Duration) {
        if let Ok(mut guard) = self.inner.retained_frame_ttl.write() {
            *guard = ttl;
        }
    }

    fn retained_frame_ttl(&self) -> Duration {
        self.inner
            .retained_frame_ttl
            .read()
            .map(|g| *g)
            .unwrap_or(RETAINED_FRAME_TTL)
    }

    /// Evict the retained native-resolution screenshot frame for `session`, if any.
    pub fn invalidate_retained_frame(&self, session: &str) {
        let mut map = self
            .inner
            .retained_frames
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        map.remove(session);
    }

    /// Evict all retained native-resolution screenshot frames across all sessions.
    pub fn clear_retained_frames(&self) {
        let mut map = self
            .inner
            .retained_frames
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        map.clear();
    }

    /// Number of retained native-resolution screenshot frames currently cached.
    pub fn retained_frame_count(&self) -> usize {
        self.inner
            .retained_frames
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .len()
    }

    fn store_retained_frame(
        &self,
        session: &str,
        native_bytes: Arc<Vec<u8>>,
        monitor: &MonitorInfo,
        monitors: &[MonitorInfo],
    ) {
        if native_bytes.is_empty() {
            self.invalidate_retained_frame(session);
            return;
        }
        let now = Instant::now();
        let ttl = self.retained_frame_ttl();
        let seq = self.next_seq();
        let frame = RetainedFrame::from_capture(native_bytes, monitor, monitors, now, seq);
        let mut map = self
            .inner
            .retained_frames
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        map.retain(|_, existing| !existing.is_expired(now, ttl));
        insert_bounded(&mut map, session.to_string(), frame, MAX_RETAINED_FRAMES, |f| f.touched);
    }

    fn lookup_retained_frame(
        &self,
        session: &str,
        monitor: &MonitorInfo,
        live_monitors: &[MonitorInfo],
    ) -> Option<Arc<Vec<u8>>> {
        let now = Instant::now();
        let ttl = self.retained_frame_ttl();
        let mut map = self
            .inner
            .retained_frames
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let expired_or_layout_changed = {
            let frame = map.get(session)?;
            frame.is_expired(now, ttl) || !frame.matches_layout(live_monitors)
        };
        if expired_or_layout_changed {
            map.remove(session);
            return None;
        }
        let frame = map.get_mut(session)?;
        if !frame.matches_monitor(monitor) {
            return None;
        }
        frame.touched = self.next_seq();
        Some(Arc::clone(&frame.native_bytes))
    }

    /// Emergency kill-switch / human takeover lock: blocks and cooperatively aborts all
    /// model-driven `computer__*` mutations within `< 20 ms`.
    pub fn pause(&self) {
        self.inner.paused.store(true, Ordering::SeqCst);
        self.clear_retained_frames();
        self.inner.pause_notify.notify_waiters();
    }

    pub fn resume(&self) {
        self.inner.interference_triggered.store(false, Ordering::SeqCst);
        self.clear_virtual_cursor();
        self.inner.paused.store(false, Ordering::SeqCst);
    }

    pub fn is_paused(&self) -> bool {
        self.inner.paused.load(Ordering::SeqCst)
    }

    /// Notify `ComputerHost` whether any daemon approval or secret prompt is currently waiting
    /// for the user. While true, all mutating `computer__*` actions fail closed.
    pub fn set_approval_pending(&self, pending: bool) {
        self.inner.approval_pending.store(pending, Ordering::SeqCst);
    }

    pub fn is_approval_pending(&self) -> bool {
        self.inner.approval_pending.load(Ordering::SeqCst)
    }

    /// Build a cooperative stop token combining this host's pause flag, turn cancel token,
    /// and best-effort physical mouse [`InterferenceGuard`].
    pub fn stop_token(&self, ctx: &ToolCtx) -> StopToken {
        let paused = self.inner.paused.clone();
        let notify = self.inner.pause_notify.clone();
        let retained = self.inner.retained_frames.clone();
        let guard = InterferenceGuard::with_shared_state(
            self.cursor_sampler(),
            self.inner.last_virtual.clone(),
            self.inner.interference_triggered.clone(),
            Arc::new(move || {
                paused.store(true, Ordering::SeqCst);
                if let Ok(mut map) = retained.lock() {
                    map.clear();
                }
                notify.notify_waiters();
            }),
        );
        StopToken::new(
            self.inner.paused.clone(),
            self.inner.pause_notify.clone(),
            ctx.cancel.clone(),
        )
        .with_interference(guard)
    }

    fn next_seq(&self) -> u64 {
        self.inner.next_seq.fetch_add(1, Ordering::Relaxed)
    }

    /// Acquire the async desktop action mutex so concurrent sessions never interleave
    /// mutating desktop actions, while still aborting immediately on cancel or pause.
    async fn acquire_action_lock(
        &self,
        ctx: &ToolCtx,
    ) -> std::result::Result<AsyncMutexGuard<'_, ()>, ToolOutput> {
        loop {
            if let Some(blocked) = self.check_mutating_gate(ctx) {
                self.clear_pending_pin(&ctx.session);
                return Err(blocked);
            }
            let notified = self.inner.pause_notify.notified();
            tokio::pin!(notified);
            if let Some(blocked) = self.check_mutating_gate(ctx) {
                self.clear_pending_pin(&ctx.session);
                return Err(blocked);
            }
            tokio::select! {
                biased;
                _ = ctx.cancel.cancelled() => {
                    self.clear_pending_pin(&ctx.session);
                    return Err(ToolOutput::error("Cancelled."));
                }
                _ = &mut notified => continue,
                guard = self.inner.action_lock.lock() => {
                    if let Some(blocked) = self.check_mutating_gate(ctx) {
                        self.clear_pending_pin(&ctx.session);
                        return Err(blocked);
                    }
                    return Ok(guard);
                }
            }
        }
    }

    pub fn last_active_window(&self) -> Option<WindowInfo> {
        self.inner.last_active_window.read().ok().and_then(|g| g.clone())
    }

    pub fn last_window_label(&self) -> Option<String> {
        self.last_active_window().map(|w| w.label())
    }

    pub fn last_window_label_in_session(&self, session: &str) -> Option<String> {
        self.inner
            .observations
            .read()
            .ok()
            .and_then(|map| map.get(session).and_then(|o| o.active_window.as_ref().map(|w| w.label.clone())))
    }

    fn record_fallback_window(&self, state: &DesktopState) {
        if let Ok(mut guard) = self.inner.last_active_window.write() {
            *guard = state.active_window.clone();
        }
        if !state.monitors.is_empty()
            && let Ok(mut guard) = self.inner.last_monitors.write()
        {
            *guard = state.monitors.clone();
        }
    }

    fn record_observation(&self, session: &str, state: &DesktopState) {
        let seq = self.next_seq();
        self.record_fallback_window(state);
        if let Ok(mut map) = self.inner.observations.write() {
            let existing_snap = map.get(session).and_then(|o| o.last_snapshot.clone());
            let obs = SessionObservation::from_desktop_state(state, existing_snap, seq);
            insert_bounded(&mut map, session.to_string(), obs, MAX_OBSERVED_SESSIONS, |o| o.touched);
        }
    }

    fn store_snapshot(&self, session: &str, state: Option<&DesktopState>, snap: A11ySnapshot) {
        let seq = self.next_seq();
        if let Some(st) = state {
            self.record_fallback_window(st);
        }
        if let Ok(mut map) = self.inner.observations.write() {
            if let Some(st) = state {
                let obs = SessionObservation::from_desktop_state(st, Some(snap), seq);
                insert_bounded(&mut map, session.to_string(), obs, MAX_OBSERVED_SESSIONS, |o| o.touched);
            } else if let Some(obs) = map.get_mut(session) {
                obs.last_snapshot = Some(snap);
                obs.touched = seq;
            } else {
                let obs = SessionObservation {
                    active_window: None,
                    windows: Vec::new(),
                    monitors: Vec::new(),
                    monitor_layout: Vec::new(),
                    last_snapshot: Some(snap),
                    touched: seq,
                };
                insert_bounded(&mut map, session.to_string(), obs, MAX_OBSERVED_SESSIONS, |o| o.touched);
            }
        }
    }

    fn session_observation(&self, session: &str) -> Option<SessionObservation> {
        self.inner
            .observations
            .read()
            .ok()
            .and_then(|map| map.get(session).cloned())
    }

    fn record_pending_pin(&self, session: &str, pin: PendingPin) {
        let mut map = self.inner.pending_pins.lock().unwrap_or_else(|p| p.into_inner());
        insert_bounded(&mut map, session.to_string(), pin, MAX_OBSERVED_SESSIONS, |p| p.asked);
    }

    fn clear_pending_pin(&self, session: &str) {
        let mut map = self.inner.pending_pins.lock().unwrap_or_else(|p| p.into_inner());
        map.remove(session);
    }

    fn take_pending_pin(&self, session: &str, tool: &'static str, args: &Value) -> Option<PendingPin> {
        let mut map = self.inner.pending_pins.lock().unwrap_or_else(|p| p.into_inner());
        let pin = map.remove(session)?;
        (pin.tool == tool && pin.args == *args).then_some(pin)
    }

    fn preflight_baseline(
        &self,
        session: &str,
        tool: &'static str,
        args: &Value,
    ) -> (PreflightBaseline, Option<PendingPin>) {
        if let Some(pin) = self.take_pending_pin(session, tool, args) {
            let baseline = PreflightBaseline::from_pin(&pin);
            (baseline, Some(pin))
        } else {
            let obs = self.session_observation(session);
            (PreflightBaseline::from_observation(obs.as_ref()), None)
        }
    }

    fn cached_ref_label_in_session(&self, session: Option<&str>, ref_id: u32) -> Option<String> {
        let session = session?;
        let guard = self.inner.observations.read().ok()?;
        let snap = guard.get(session)?.last_snapshot.as_ref()?;
        let el = snap.elements.iter().find(|e| e.r#ref == ref_id)?;
        if el.label.is_empty() {
            Some(el.role.clone())
        } else {
            Some(format!("{} {:?}", el.role, el.label))
        }
    }

    /// Look up normalized `0..=1000` center coordinates and monitor name of a session's cached
    /// snapshot ref for UI overlays (matching [`Self::resolve_ref_normalized`]).
    pub fn cached_ref_coords_in_session(&self, session: &str, ref_id: u32) -> Option<(f64, f64, String)> {
        let guard = self.inner.observations.read().ok()?;
        let obs = guard.get(session)?;
        let snap = obs.last_snapshot.as_ref()?;
        let el = snap.elements.iter().find(|e| e.r#ref == ref_id)?;
        let fallback_monitors;
        let monitors: &[MonitorInfo] = if !obs.monitors.is_empty() {
            &obs.monitors
        } else {
            fallback_monitors = self.inner.last_monitors.read().ok()?;
            &fallback_monitors
        };
        let (nx, ny, _, _, mon_name) = element_center_normalized(el, monitors)?;
        Some((nx, ny, mon_name))
    }

    /// Name of the last known focused monitor (or first cached monitor), if any.
    pub fn focused_monitor_name(&self) -> Option<String> {
        let monitors = self.inner.last_monitors.read().ok()?;
        monitors
            .iter()
            .find(|m| m.focused)
            .or_else(|| monitors.first())
            .map(|m| m.name.clone())
            .filter(|n| !n.is_empty())
    }

    /// Map a virtual-desktop logical point `(lx, ly)` onto its owning monitor's normalized
    /// `0..=1000` coordinates plus the monitor name, using the last cached monitor layout.
    pub fn normalize_logical_point(&self, lx: f64, ly: f64) -> Option<(f64, f64, String)> {
        let monitors = self.inner.last_monitors.read().ok()?;
        let mon = monitors
            .iter()
            .find(|m| {
                let mx = m.x as f64;
                let my = m.y as f64;
                lx >= mx && lx < mx + m.logical_width() && ly >= my && ly < my + m.logical_height()
            })
            .or_else(|| monitors.iter().find(|m| m.focused))
            .or_else(|| monitors.first())?;
        let mw = mon.logical_width().max(1.0);
        let mh = mon.logical_height().max(1.0);
        let nx = ((lx - mon.x as f64) / mw * 1000.0).clamp(0.0, 1000.0);
        let ny = ((ly - mon.y as f64) / mh * 1000.0).clamp(0.0, 1000.0);
        Some((nx, ny, mon.name.clone()))
    }

    /// Map a virtual-desktop logical point `(lx, ly)` onto the named monitor's normalized
    /// `0..=1000` coordinate space (used for trail start points on the same output).
    pub fn normalize_logical_point_on(&self, lx: f64, ly: f64, monitor: &str) -> Option<(f64, f64)> {
        let monitors = self.inner.last_monitors.read().ok()?;
        let mon = monitors.iter().find(|m| m.name == monitor)?;
        let mw = mon.logical_width().max(1.0);
        let mh = mon.logical_height().max(1.0);
        let nx = ((lx - mon.x as f64) / mw * 1000.0).clamp(0.0, 1000.0);
        let ny = ((ly - mon.y as f64) / mh * 1000.0).clamp(0.0, 1000.0);
        Some((nx, ny))
    }

    /// Look up normalized `0..=1000` center coordinates and monitor name of the most recently
    /// updated cached snapshot ref for session-less overlay callers.
    pub fn cached_ref_coords(&self, ref_id: u32) -> Option<(f64, f64, String)> {
        let guard = self.inner.observations.read().ok()?;
        let obs = guard
            .values()
            .filter(|o| o.last_snapshot.is_some())
            .max_by_key(|o| o.touched)?;
        let snap = obs.last_snapshot.as_ref()?;
        let el = snap.elements.iter().find(|e| e.r#ref == ref_id)?;
        let fallback_monitors;
        let monitors: &[MonitorInfo] = if !obs.monitors.is_empty() {
            &obs.monitors
        } else {
            fallback_monitors = self.inner.last_monitors.read().ok()?;
            &fallback_monitors
        };
        let (nx, ny, _, _, mon_name) = element_center_normalized(el, monitors)?;
        Some((nx, ny, mon_name))
    }

    /// Resolve a session's cached AT-SPI2 element `ref` into virtual-desktop coordinates while
    /// enforcing the wrong-window guard (active window address must still match the snapshot and
    /// the element center must fall within `active_window`'s bounds).
    fn resolve_ref(
        &self,
        session: &str,
        ref_id: u32,
        state: &DesktopState,
    ) -> Result<(AbsPoint, A11yElement, String)> {
        let snap = self
            .inner
            .observations
            .read()
            .ok()
            .and_then(|map| map.get(session).and_then(|o| o.last_snapshot.clone()))
            .ok_or_else(|| {
                anyhow::anyhow!("No cached accessibility snapshot. Call `computer__snapshot` first.")
            })?;

        let active_win = state.active_window.as_ref();
        let live_addr = active_win.map(|w| w.address.as_str());
        let same_window = match live_addr {
            Some(addr) if !addr.is_empty() && !snap.window_address.is_empty() => {
                addr.eq_ignore_ascii_case(&snap.window_address)
            }
            _ => false,
        };
        if !same_window {
            let now = live_addr.unwrap_or("none");
            let expected = if snap.window_address.is_empty() {
                "unknown"
            } else {
                snap.window_address.as_str()
            };
            bail!(
                "Active window changed since the last `computer__snapshot` (expected {expected}, now {now}). Call `computer__snapshot` again before using a ref."
            );
        }

        let elem = snap
            .elements
            .iter()
            .find(|e| e.r#ref == ref_id)
            .cloned()
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "Ref {ref_id} was not found in the current accessibility snapshot. Call `computer__snapshot` again."
                )
            })?;

        if let Some(win) = active_win
            && !element_within_window(&elem, win)
        {
            let cx = elem.x + elem.width.max(0.0) / 2.0;
            let cy = elem.y + elem.height.max(0.0) / 2.0;
            bail!(
                "Ref #{ref_id} resolved to ({cx:.0}, {cy:.0}), outside active window {} bounds ({},{} {}x{}). Fall back to `computer__screenshot`.",
                win.address,
                win.x,
                win.y,
                win.width,
                win.height
            );
        }

        let (pt, mon_name) = element_center_to_abs(&elem, &state.monitors)?;
        Ok((pt, elem, mon_name))
    }

    /// Resolve a session's cached AT-SPI2 element `ref` into normalized `0..=1000` monitor coordinates
    /// `(center_x, center_y, width, height, monitor_name, elem)` for Show-Me markers, enforcing
    /// the wrong-window guard and clamping bounding box extents to `10..=400` so markers cannot
    /// imitate dialogs.
    fn resolve_ref_normalized(
        &self,
        session: &str,
        ref_id: u32,
        state: &DesktopState,
    ) -> Result<(f64, f64, f64, f64, String, A11yElement)> {
        let (_, elem, _) = self.resolve_ref(session, ref_id, state)?;
        let (norm_x, norm_y, norm_w, norm_h, mon_name) = element_center_normalized(&elem, &state.monitors)
            .ok_or_else(|| anyhow::anyhow!("No active monitors reported by Hyprland."))?;
        Ok((norm_x, norm_y, norm_w, norm_h, mon_name, elem))
    }

    /// Capture a raw JPEG frame of the desktop (used by the live desktop viewer `/d/<token>/frame`).
    /// Deliberately skips `CaptureHide` so remote frame polling never flickers the local overlay
    /// or spams daemon status broadcasts.
    pub async fn capture_jpeg(&self, monitor: Option<&str>, quality: u8) -> Result<CapturedScreen> {
        self.inner.backend.capture_jpeg(monitor, self.inner.config.max_width, quality).await
    }

    async fn wait_capture_hide_settle(&self, cancel: &CancellationToken) -> Result<()> {
        let delay = self.capture_hide_settle();
        if delay.is_zero() {
            return Ok(());
        }
        tokio::select! {
            biased;
            _ = cancel.cancelled() => bail!("Cancelled."),
            _ = tokio::time::sleep(delay) => Ok(()),
        }
    }

    /// Capture a model-facing full-monitor JPEG alongside its native-resolution capture bytes:
    /// emits `CaptureHide(true)`, waits the settle delay so Quickshell hides its layer before
    /// `grim` reads pixels, and always restores `CaptureHide(false)` via drop guard.
    async fn capture_for_model(
        &self,
        monitor: Option<&str>,
        quality: u8,
        cancel: &CancellationToken,
    ) -> Result<CapturedFrame> {
        let _hide = CaptureHideGuard::enter(self.overlay_sink());
        self.wait_capture_hide_settle(cancel).await?;
        self.inner
            .backend
            .capture_native_and_downscaled(monitor, self.inner.config.max_width, quality)
            .await
    }

    /// Capture a model-facing region JPEG (window-scoped screenshot or `computer__crop`) with
    /// `CaptureHide(true)` + settle delay and guaranteed `CaptureHide(false)` drop guard.
    async fn capture_region_for_model(
        &self,
        rect: CaptureRect,
        max_width: u32,
        quality: u8,
        cancel: &CancellationToken,
    ) -> Result<CapturedScreen> {
        let _hide = CaptureHideGuard::enter(self.overlay_sink());
        self.wait_capture_hide_settle(cancel).await?;
        self.inner.backend.capture_region_jpeg(rect, max_width, quality).await
    }

    /// Dispatch a direct human-initiated click (e.g. from the live desktop takeover page).
    /// Enforces `dry_run`, own-window pointer target protection, and own-overlay bounds protection.
    pub async fn dispatch_click(
        &self,
        x_norm: f64,
        y_norm: f64,
        button: MouseButton,
        double: bool,
        monitor: Option<&str>,
        lease: CancellationToken,
    ) -> Result<()> {
        if self.dry_run() {
            bail!("Desktop input is disabled while computer.dry_run is enabled.");
        }
        let state = self.inner.backend.desktop_state().await?;
        self.record_fallback_window(&state);
        self.clear_virtual_cursor();
        self.clear_retained_frames();
        let (min_x, min_y, _, _) = desktop_bounds(&state.monitors);
        let (pt, _) = normalized_to_abs(x_norm, y_norm, &state.monitors, monitor)?;
        let lx = min_x + pt.x as f64;
        let ly = min_y + pt.y as f64;
        if let Some(refused) = self.check_own_pointer_targets(&[(lx, ly)], &state) {
            bail!("{}", refused.content);
        }
        if let Some(refused) = self.check_own_overlay_targets(&[(lx, ly)]).await {
            bail!("{}", refused.content);
        }
        self.inner.backend.pointer_click(pt, (min_x, min_y), button, double, StopToken::from_cancel(lease)).await
    }

    /// Dispatch a direct human-initiated scroll (e.g. from the live desktop takeover page).
    /// Enforces `dry_run`, own-window pointer target protection, and own-overlay bounds protection.
    pub async fn dispatch_scroll(
        &self,
        x_norm: f64,
        y_norm: f64,
        dx: f64,
        dy: f64,
        monitor: Option<&str>,
        lease: CancellationToken,
    ) -> Result<()> {
        if self.dry_run() {
            bail!("Desktop input is disabled while computer.dry_run is enabled.");
        }
        let state = self.inner.backend.desktop_state().await?;
        self.record_fallback_window(&state);
        self.clear_virtual_cursor();
        self.clear_retained_frames();
        let (min_x, min_y, _, _) = desktop_bounds(&state.monitors);
        let (pt, _) = normalized_to_abs(x_norm, y_norm, &state.monitors, monitor)?;
        let lx = min_x + pt.x as f64;
        let ly = min_y + pt.y as f64;
        if let Some(refused) = self.check_own_pointer_targets(&[(lx, ly)], &state) {
            bail!("{}", refused.content);
        }
        if let Some(refused) = self.check_own_overlay_targets(&[(lx, ly)]).await {
            bail!("{}", refused.content);
        }
        self.inner.backend.pointer_scroll(pt, (min_x, min_y), dx, dy, StopToken::from_cancel(lease)).await
    }

    /// Dispatch direct human-initiated text typing (e.g. from the live desktop takeover page).
    /// Enforces `dry_run` and own-active-window protection.
    pub async fn dispatch_type(&self, text: &str, lease: CancellationToken) -> Result<()> {
        if self.dry_run() {
            bail!("Desktop input is disabled while computer.dry_run is enabled.");
        }
        validate_type_text(text)?;
        let state = self.inner.backend.desktop_state().await?;
        self.record_fallback_window(&state);
        self.clear_retained_frames();
        if let Some(refused) = self.check_own_active_window(&state) {
            bail!("{}", refused.content);
        }
        self.inner.backend.send_text(text, StopToken::from_cancel(lease)).await
    }

    /// Dispatch a direct human-initiated key combo (e.g. from the live desktop takeover page).
    /// Enforces `dry_run` and own-active-window protection.
    pub async fn dispatch_key(&self, raw_combo: &str, lease: CancellationToken) -> Result<()> {
        if self.dry_run() {
            bail!("Desktop input is disabled while computer.dry_run is enabled.");
        }
        let combo = parse_key_combo(raw_combo)?;
        let state = self.inner.backend.desktop_state().await?;
        self.record_fallback_window(&state);
        self.clear_retained_frames();
        if let Some(refused) = self.check_own_active_window(&state) {
            bail!("{}", refused.content);
        }
        self.inner.backend.send_key(&combo, StopToken::from_cancel(lease)).await
    }

    fn backend(&self) -> &dyn ComputerBackend {
        self.inner.backend.as_ref()
    }

    fn window_suffix_from_obs(obs: Option<&SessionObservation>) -> String {
        match obs.and_then(|o| o.active_window.as_ref()) {
            Some(win) => format!(" in {}", win.label),
            None => String::new(),
        }
    }

    fn window_suffix_for_coords(
        obs: Option<&SessionObservation>,
        coords: &[(f64, f64)],
        monitor: Option<&str>,
    ) -> String {
        let Some(o) = obs else {
            return String::new();
        };
        for &(x, y) in coords {
            if let Some((_, _, Some(win))) = o.resolve_normalized_target(x, y, monitor) {
                return format!(" in {}", win.label);
            }
        }
        Self::window_suffix_from_obs(obs)
    }

    fn window_suffix_in_session(&self, session: &str) -> String {
        match self.last_window_label_in_session(session) {
            Some(label) => format!(" in {label}"),
            None => String::new(),
        }
    }

    fn active_app_name(state: &DesktopState) -> Option<String> {
        state.active_window.as_ref().and_then(|w| {
            if !w.class.is_empty() {
                Some(w.class.clone())
            } else if !w.title.is_empty() {
                Some(w.title.clone())
            } else {
                None
            }
        })
    }

    /// Query live desktop state after a successful mutating action, refresh this session's
    /// observation to the post-action state, and build a compact structured delta reporting
    /// the active window class, title, and whether focus changed.
    async fn post_action_delta(&self, session: &str, before: Option<&WindowInfo>) -> String {
        let Ok(after_state) = self.inner.backend.desktop_state().await else {
            return String::new();
        };
        self.record_observation(session, &after_state);

        let before_addr = before.map(|w| w.address.as_str());
        let after_win = after_state.active_window.as_ref();
        let after_addr = after_win.map(|w| w.address.as_str());
        let focus_changed = active_address_changed(before_addr, after_addr);
        format_active_window_delta(after_win, focus_changed)
    }

    fn paused_error(&self) -> Option<ToolOutput> {
        if !self.is_paused() {
            return None;
        }
        if self.inner.interference_triggered.load(Ordering::SeqCst) {
            return Some(ToolOutput::error(INTERFERENCE_ERROR_MSG));
        }
        Some(ToolOutput::error(
            "Desktop control is paused by the user. Wait until they resume control before sending input.",
        ))
    }

    fn check_mutating_gate(&self, ctx: &ToolCtx) -> Option<ToolOutput> {
        if ctx.unattended {
            return Some(ToolOutput::error(
                "Desktop input is not allowed during unattended runs.",
            ));
        }
        if ctx.read_only {
            return Some(ToolOutput::error(
                "Desktop input is not allowed on a read-only channel.",
            ));
        }
        if ctx.cancel.is_cancelled() {
            return Some(ToolOutput::error("Cancelled."));
        }
        if let Some(paused) = self.paused_error() {
            return Some(paused);
        }
        if self.is_approval_pending() {
            return Some(ToolOutput::error(APPROVAL_PENDING_ERROR_MSG));
        }
        None
    }
}

#[async_trait]
impl ToolProvider for ComputerHost {
    async fn tools(&self) -> Vec<Arc<dyn Tool>> {
        if !self.enabled() {
            return Vec::new();
        }
        vec![
            Arc::new(ScreenshotTool(self.clone())),
            Arc::new(CropTool(self.clone())),
            Arc::new(SnapshotTool(self.clone())),
            Arc::new(WindowsTool(self.clone())),
            Arc::new(AnnotateTool(self.clone())),
            Arc::new(WaitTool(self.clone())),
            Arc::new(FocusTool(self.clone())),
            Arc::new(ClickTool(self.clone())),
            Arc::new(MoveTool(self.clone())),
            Arc::new(DragTool(self.clone())),
            Arc::new(ScrollTool(self.clone())),
            Arc::new(TypeTool(self.clone())),
            Arc::new(KeyTool(self.clone())),
        ]
    }
}

fn element_center_normalized(
    elem: &A11yElement,
    monitors: &[MonitorInfo],
) -> Option<(f64, f64, f64, f64, String)> {
    if monitors.is_empty()
        || !elem.x.is_finite()
        || !elem.y.is_finite()
        || !elem.width.is_finite()
        || !elem.height.is_finite()
    {
        return None;
    }
    let cx = elem.x + elem.width.max(0.0) / 2.0;
    let cy = elem.y + elem.height.max(0.0) / 2.0;
    let mon = monitors
        .iter()
        .find(|m| {
            let mx = m.x as f64;
            let my = m.y as f64;
            cx >= mx && cx < mx + m.logical_width() && cy >= my && cy < my + m.logical_height()
        })
        .or_else(|| monitors.iter().find(|m| m.focused))
        .or_else(|| monitors.first())?;
    let mw = mon.logical_width().max(1.0);
    let mh = mon.logical_height().max(1.0);
    let norm_x = ((cx - mon.x as f64) / mw * 1000.0).clamp(0.0, 1000.0);
    let norm_y = ((cy - mon.y as f64) / mh * 1000.0).clamp(0.0, 1000.0);
    let norm_w = (elem.width / mw * 1000.0).clamp(MIN_MARKER_EXTENT, MAX_MARKER_EXTENT);
    let norm_h = (elem.height / mh * 1000.0).clamp(MIN_MARKER_EXTENT, MAX_MARKER_EXTENT);
    Some((norm_x, norm_y, norm_w, norm_h, mon.name.clone()))
}

fn active_address_changed(before: Option<&str>, after: Option<&str>) -> bool {
    match (before, after) {
        (Some(a), Some(b)) => !a.eq_ignore_ascii_case(b),
        (None, None) => false,
        _ => true,
    }
}

fn format_active_window_delta(after_win: Option<&WindowInfo>, focus_changed: bool) -> String {
    match after_win {
        Some(w) => {
            let title = clean_single_line(&w.title, 80);
            format!(
                "\n[delta] active_window: class={} title={:?} focus_changed={focus_changed}",
                if w.class.is_empty() { "unknown" } else { w.class.as_str() },
                title
            )
        }
        None => format!("\n[delta] active_window: none focus_changed={focus_changed}"),
    }
}

fn optional_nonempty_str<'a>(args: &'a Value, key: &str) -> std::result::Result<Option<&'a str>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => {
            let s = v.as_str().ok_or_else(|| format!("`{key}` must be a string."))?;
            let trimmed = s.trim();
            if trimmed.is_empty() { Ok(None) } else { Ok(Some(trimmed)) }
        }
    }
}

fn clean_single_line(s: &str, max_chars: usize) -> String {
    let flat: String = s.chars().map(|c| if c.is_control() { ' ' } else { c }).collect();
    let compact = flat.split_whitespace().collect::<Vec<_>>().join(" ");
    match compact.char_indices().nth(max_chars) {
        Some((at, _)) => format!("{}...", &compact[..at]),
        None => compact,
    }
}

fn coord_arg(args: &Value, key: &str) -> std::result::Result<f64, String> {
    let val = args
        .get(key)
        .and_then(|v| v.as_f64())
        .ok_or_else(|| format!("Missing numeric `{key}` (0..=1000)."))?;
    if !val.is_finite() || !(0.0..=1000.0).contains(&val) {
        return Err(format!("`{key}` must be between 0 and 1000."));
    }
    Ok(val)
}

fn is_valid_monitor_name(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 32
        && s.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

fn monitor_arg(args: &Value) -> Option<&str> {
    args.get("monitor")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| is_valid_monitor_name(s))
}

fn window_arg(args: &Value) -> Option<&str> {
    args.get("window").and_then(|v| v.as_str()).map(str::trim).filter(|s| !s.is_empty())
}

fn optional_ref_arg(args: &Value) -> std::result::Result<Option<u32>, String> {
    match args.get("ref") {
        None | Some(Value::Null) => Ok(None),
        Some(v) => {
            let n = v
                .as_u64()
                .filter(|&n| n >= 1 && n <= u64::from(u32::MAX))
                .ok_or_else(|| "Invalid `ref`: expected a positive integer from `computer__snapshot`.".to_string())?;
            Ok(Some(n as u32))
        }
    }
}

#[derive(Debug, Clone, Copy)]
enum PointerTargetArgs {
    Ref(u32),
    Coords { x: f64, y: f64 },
}

fn parse_pointer_target(args: &Value) -> std::result::Result<PointerTargetArgs, String> {
    if let Some(ref_id) = optional_ref_arg(args)? {
        return Ok(PointerTargetArgs::Ref(ref_id));
    }
    let x = coord_arg(args, "x")?;
    let y = coord_arg(args, "y")?;
    Ok(PointerTargetArgs::Coords { x, y })
}

fn crop_radius_arg(args: &Value) -> std::result::Result<f64, String> {
    let val = match args.get("radius") {
        None | Some(Value::Null) => 160.0,
        Some(v) => v
            .as_f64()
            .ok_or_else(|| "`radius` must be a number between 100 and 300.".to_string())?,
    };
    if !val.is_finite() || !(100.0..=300.0).contains(&val) {
        return Err("`radius` must be between 100 and 300.".into());
    }
    Ok(val)
}

// ---------------------------------------------------------------------------
// 1. computer__screenshot
// ---------------------------------------------------------------------------

struct ScreenshotTool(ComputerHost);

#[async_trait]
impl Tool for ScreenshotTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "computer__screenshot".into(),
            description: "Capture a screenshot of the Wayland desktop (or one window via `window: \"active\" | \"0x...\"`) and attach it to the next step. Pointer coordinates use a 0..1000 normalized grid on the monitor.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "monitor": { "type": "string", "description": "Optional monitor name from computer__windows (defaults to focused monitor)." },
                    "window": { "type": "string", "description": "Optional window target (`\"active\"` or hex address `\"0x...\"`) to capture only that window's bounds at higher detail." }
                },
                "additionalProperties": false
            }),
        }
    }

    fn risk(&self, args: &Value) -> RiskDecision {
        if let Some(win) = window_arg(args) {
            return RiskDecision::read_only(format!("computer screenshot (window {win})"));
        }
        let mon = monitor_arg(args).unwrap_or("focused monitor");
        RiskDecision::read_only(format!("computer screenshot ({mon})"))
    }

    fn returns_untrusted(&self) -> Option<bool> {
        Some(true)
    }

    async fn call(&self, args: Value, ctx: &ToolCtx) -> ToolOutput {
        if ctx.cancel.is_cancelled() {
            return ToolOutput::error("Cancelled.");
        }
        let mon = monitor_arg(&args);
        let win_target = window_arg(&args);
        let state = self.0.backend().desktop_state().await.ok();

        if let Some(win_sel) = win_target {
            let Some(ref st) = state else {
                return ToolOutput::error("Could not query desktop windows for window-scoped screenshot.");
            };
            let target_win = if win_sel.eq_ignore_ascii_case("active") {
                match st.active_window.as_ref() {
                    Some(w) => w,
                    None => return ToolOutput::error("No active window to capture."),
                }
            } else {
                let valid = match validate_window_address(win_sel) {
                    Ok(a) => a,
                    Err(e) => return ToolOutput::error(e.to_string()),
                };
                match st
                    .windows
                    .iter()
                    .find(|w| w.address.eq_ignore_ascii_case(&valid))
                    .or_else(|| {
                        st.active_window
                            .as_ref()
                            .filter(|w| w.address.eq_ignore_ascii_case(&valid))
                    }) {
                    Some(w) => w,
                    None => {
                        return ToolOutput::error(format!(
                            "Window {valid} not found. Use `computer__windows` to list open windows."
                        ));
                    }
                }
            };
            let Some(rect) = clamp_window_capture_rect(target_win, &st.monitors) else {
                return ToolOutput::error(format!(
                    "Window {} has empty or off-screen bounds and cannot be captured.",
                    target_win.address
                ));
            };
            let shot = match self
                .0
                .capture_region_for_model(rect, self.0.config().max_width, DEFAULT_SCREENSHOT_QUALITY, &ctx.cancel)
                .await
            {
                Ok(s) => s,
                Err(e) => return ToolOutput::error(format!("Window screenshot failed: {e:#}")),
            };
            let img = match load_image_bytes(&shot.bytes) {
                Ok(i) => i,
                Err(e) => {
                    return ToolOutput::error(format!(
                        "Captured window screenshot could not be encoded: {e:#}"
                    ));
                }
            };
            self.0.record_observation(&ctx.session, st);
            let mode_note = if self.0.dry_run() { " [dry_run enabled]" } else { "" };
            let mapping_note = match window_monitor_bounds(target_win, &st.monitors) {
                Ok((m, x0, y0, x1, y1)) => format!(
                    " on {} covering monitor 0..1000 region x=[{x0:.0}..{x1:.0}], y=[{y0:.0}..{y1:.0}]",
                    m.name
                ),
                Err(_) => String::new(),
            };
            let summary = format!(
                "Captured window screenshot of {} [{}]{mapping_note} ({} KB){mode_note}. Pointer coordinates use monitor 0..1000 (map window top-left/bottom-right into the region above, or use `computer__snapshot` refs).",
                target_win.label(),
                target_win.address,
                shot.bytes.len().div_ceil(1024),
            );
            return ToolOutput::untrusted(summary).with_images(vec![img]);
        }

        let frame = match self.0.capture_for_model(mon, DEFAULT_SCREENSHOT_QUALITY, &ctx.cancel).await {
            Ok(f) => f,
            Err(e) => {
                self.0.invalidate_retained_frame(&ctx.session);
                return ToolOutput::error(format!("Screenshot failed: {e:#}"));
            }
        };
        let shot = frame.screen;
        let img = match load_image_bytes(&shot.bytes) {
            Ok(i) => i,
            Err(e) => {
                self.0.invalidate_retained_frame(&ctx.session);
                return ToolOutput::error(format!("Captured screenshot could not be encoded: {e:#}"));
            }
        };
        if let Some(ref st) = state {
            self.0.record_observation(&ctx.session, st);
            // Only retain when the captured image corresponds unambiguously to a single known
            // monitor (either named by the backend or the sole active monitor).
            let captured_monitor = match shot.monitor.as_deref() {
                Some(name) => select_monitor(&st.monitors, Some(name)).ok(),
                None if st.monitors.len() == 1 => st.monitors.first(),
                None => None,
            };
            if let Some(monitor) = captured_monitor {
                self.0
                    .store_retained_frame(&ctx.session, frame.native_bytes, monitor, &st.monitors);
            } else {
                self.0.invalidate_retained_frame(&ctx.session);
            }
        } else {
            self.0.invalidate_retained_frame(&ctx.session);
        }
        let mon_label = shot.monitor.as_deref().unwrap_or("default");
        let active = state
            .as_ref()
            .and_then(|s| s.active_window.as_ref())
            .map(|w| format!("; active window: {} [{}]", w.label(), w.address))
            .unwrap_or_default();
        let mode_note = if self.0.dry_run() { " [dry_run enabled]" } else { "" };
        // Deliberately omit raw pixel dimensions here so small VLMs do not confuse pixel
        // dimensions with the normalized 0..1000 pointer coordinate grid.
        let summary = format!(
            "Captured desktop screenshot on {mon_label} ({} KB){active}{mode_note}. Coordinates for pointer actions are normalized 0..1000 (0,0 top-left; 1000,1000 bottom-right).",
            shot.bytes.len().div_ceil(1024),
        );
        ToolOutput::untrusted(summary).with_images(vec![img])
    }
}

// ---------------------------------------------------------------------------
// 2. computer__crop
// ---------------------------------------------------------------------------

struct CropTool(ComputerHost);

#[async_trait]
impl Tool for CropTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "computer__crop".into(),
            description: "Render a 512x512 native-detail magnified view around normalized (x, y) with subtle outer-edge 0..1000 tick marks for pinpointing small UI targets. Reuses the retained native-resolution frame from the last full-monitor computer__screenshot when valid; set `fresh: true` to force a new live capture.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "x": { "type": "number", "description": "Horizontal center in 0..1000." },
                    "y": { "type": "number", "description": "Vertical center in 0..1000." },
                    "radius": { "type": "number", "description": "Half-width in normalized 0..1000 units (100..300, default 160)." },
                    "monitor": { "type": "string", "description": "Optional monitor name." },
                    "fresh": { "type": "boolean", "description": "If true, bypass the retained screenshot frame and capture a fresh live region (default: false)." }
                },
                "required": ["x", "y"],
                "additionalProperties": false
            }),
        }
    }

    fn risk(&self, args: &Value) -> RiskDecision {
        let x = args.get("x").and_then(|v| v.as_f64()).unwrap_or(500.0);
        let y = args.get("y").and_then(|v| v.as_f64()).unwrap_or(500.0);
        RiskDecision::read_only(format!("computer crop ({x:.0}, {y:.0})"))
    }

    fn returns_untrusted(&self) -> Option<bool> {
        Some(true)
    }

    async fn call(&self, args: Value, ctx: &ToolCtx) -> ToolOutput {
        if ctx.cancel.is_cancelled() {
            return ToolOutput::error("Cancelled.");
        }
        let x = match coord_arg(&args, "x") {
            Ok(v) => v,
            Err(e) => return ToolOutput::error(e),
        };
        let y = match coord_arg(&args, "y") {
            Ok(v) => v,
            Err(e) => return ToolOutput::error(e),
        };
        let radius = match crop_radius_arg(&args) {
            Ok(r) => r,
            Err(e) => return ToolOutput::error(e),
        };
        let fresh = match args.get("fresh") {
            None | Some(Value::Null) => false,
            Some(v) => match v.as_bool() {
                Some(b) => b,
                None => return ToolOutput::error("`fresh` must be a boolean."),
            },
        };
        let mon_opt = monitor_arg(&args);

        let state = match self.0.backend().desktop_state().await {
            Ok(s) => s,
            Err(e) => return ToolOutput::error(format!("Could not read desktop geometry: {e:#}")),
        };
        let monitor = match select_monitor(&state.monitors, mon_opt) {
            Ok(m) => m.clone(),
            Err(e) => return ToolOutput::error(e.to_string()),
        };

        let (x0, y0, x1, y1) = crop_region_bounds(x, y, radius);

        if fresh {
            self.0.invalidate_retained_frame(&ctx.session);
        } else if let Some(native_bytes) =
            self.0.lookup_retained_frame(&ctx.session, &monitor, &state.monitors)
        {
            // Fast path: slice directly from the retained native-resolution frame in-process
            // with zero `grim` spawn, zero `CaptureHide` overlay flicker, and zero settle sleep.
            let rendered_res = tokio::task::spawn_blocking(move || {
                render_crop_512(&native_bytes, x0, y0, x1, y1, true, DEFAULT_CROP_QUALITY)
            })
            .await;
            match rendered_res {
                Ok(Ok(rendered)) => {
                    let img = match load_image_bytes(&rendered) {
                        Ok(i) => i,
                        Err(e) => {
                            return ToolOutput::error(format!(
                                "Cropped image could not be encoded: {e:#}"
                            ));
                        }
                    };
                    self.0.record_observation(&ctx.session, &state);
                    let summary = format!(
                        "Cropped magnified view from retained screenshot on {} ({} KB) covering monitor 0..1000 region x=[{x0:.0}..{x1:.0}], y=[{y0:.0}..{y1:.0}]. Outer-edge tick marks indicate 0..1000 monitor coordinates.",
                        monitor.name,
                        rendered.len().div_ceil(1024),
                    );
                    return ToolOutput::untrusted(summary).with_images(vec![img]);
                }
                Ok(Err(_)) | Err(_) => {
                    // Evict unreadable retained bytes and fall back cleanly to live region capture.
                    self.0.invalidate_retained_frame(&ctx.session);
                }
            }
        }

        let rect = normalized_box_to_rect(x0, y0, x1, y1, &monitor);

        // Capture full native detail of the sub-rectangle (max_width = 0) before rendering 512x512 crop.
        let shot = match self
            .0
            .capture_region_for_model(rect, 0, DEFAULT_CROP_QUALITY, &ctx.cancel)
            .await
        {
            Ok(s) => s,
            Err(e) => return ToolOutput::error(format!("Crop capture failed: {e:#}")),
        };

        let raw = shot.bytes;
        let rendered = match tokio::task::spawn_blocking(move || {
            render_crop_512(&raw, x0, y0, x1, y1, false, DEFAULT_CROP_QUALITY)
        })
        .await
        {
            Ok(Ok(bytes)) => bytes,
            Ok(Err(e)) => return ToolOutput::error(format!("Crop render failed: {e:#}")),
            Err(e) => return ToolOutput::error(format!("Crop task panicked: {e}")),
        };

        let img = match load_image_bytes(&rendered) {
            Ok(i) => i,
            Err(e) => return ToolOutput::error(format!("Cropped image could not be encoded: {e:#}")),
        };
        self.0.record_observation(&ctx.session, &state);

        let summary = format!(
            "Captured magnified crop on {} ({} KB) covering monitor 0..1000 region x=[{x0:.0}..{x1:.0}], y=[{y0:.0}..{y1:.0}]. Outer-edge tick marks indicate 0..1000 monitor coordinates.",
            monitor.name,
            rendered.len().div_ceil(1024),
        );
        ToolOutput::untrusted(summary).with_images(vec![img])
    }
}

// ---------------------------------------------------------------------------
// 3. computer__snapshot
// ---------------------------------------------------------------------------

struct SnapshotTool(ComputerHost);

struct SnapshotArgs {
    query: Option<String>,
    offset: usize,
    limit: usize,
    cached: bool,
}

fn parse_snapshot_args(args: &Value) -> std::result::Result<SnapshotArgs, String> {
    let query = optional_nonempty_str(args, "query")?.map(str::to_string);

    let offset = match args.get("offset") {
        None | Some(Value::Null) => 0,
        Some(v) => {
            let n = v
                .as_u64()
                .ok_or_else(|| "`offset` must be a non-negative integer.".to_string())?;
            usize::try_from(n).unwrap_or(usize::MAX)
        }
    };

    let limit = match args.get("limit") {
        None | Some(Value::Null) => MAX_A11Y_NODES,
        Some(v) => {
            if let Some(n) = v.as_u64() {
                (n.clamp(1, MAX_A11Y_NODES as u64)) as usize
            } else if let Some(n) = v.as_i64() {
                (n.clamp(1, MAX_A11Y_NODES as i64)) as usize
            } else {
                return Err(format!(
                    "`limit` must be an integer between 1 and {MAX_A11Y_NODES}."
                ));
            }
        }
    };

    let cached = match args.get("cached") {
        None | Some(Value::Null) => false,
        Some(v) => v.as_bool().ok_or_else(|| "`cached` must be a boolean.".to_string())?,
    };

    Ok(SnapshotArgs { query, offset, limit, cached })
}

#[async_trait]
impl Tool for SnapshotTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "computer__snapshot".into(),
            description: "Read a bounded, read-only AT-SPI2 accessibility tree snapshot of the active window and return clickable element refs for computer__click/move/scroll/type. Supports optional `query`, `offset`, `limit` (1..=120), and `cached: true` pagination over the cached sanitized tree. Sensitive password/secret fields are scrubbed.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "query": {
                        "type": "string",
                        "description": "Optional case-insensitive substring filter matched against element role or label."
                    },
                    "offset": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "0-based starting index into matching elements (default 0)."
                    },
                    "limit": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": MAX_A11Y_NODES,
                        "description": "Maximum elements to return in this page (clamped 1..=120, default 120)."
                    },
                    "cached": {
                        "type": "boolean",
                        "description": "If true, filter/paginate the session's cached sanitized snapshot when the active window has not changed, without re-querying AT-SPI2 (default false)."
                    }
                },
                "additionalProperties": false
            }),
        }
    }

    fn risk(&self, args: &Value) -> RiskDecision {
        let mut details = Vec::new();
        if let Ok(Some(q)) = optional_nonempty_str(args, "query") {
            details.push(format!("query={:?}", excerpt(q, 40)));
        }
        if let Some(off) = args.get("offset").and_then(|v| v.as_u64()).filter(|&n| n > 0) {
            details.push(format!("offset={off}"));
        }
        if args.get("cached").and_then(|v| v.as_bool()).unwrap_or(false) {
            details.push("cached".into());
        }
        if details.is_empty() {
            RiskDecision::read_only("computer snapshot")
        } else {
            RiskDecision::read_only(format!("computer snapshot ({})", details.join(", ")))
        }
    }

    fn returns_untrusted(&self) -> Option<bool> {
        Some(true)
    }

    async fn call(&self, args: Value, ctx: &ToolCtx) -> ToolOutput {
        if ctx.cancel.is_cancelled() {
            return ToolOutput::error("Cancelled.");
        }
        let parsed = match parse_snapshot_args(&args) {
            Ok(a) => a,
            Err(e) => return ToolOutput::error(e),
        };
        let state = self.0.backend().desktop_state().await.ok();
        let active_window = state.as_ref().and_then(|s| s.active_window.as_ref());

        if parsed.cached
            && let Some(live_addr) = active_window.map(|w| w.address.as_str()).filter(|s| !s.is_empty())
            && let Some(cached_snap) = self
                .0
                .session_observation(&ctx.session)
                .and_then(|o| o.last_snapshot)
            && !cached_snap.window_address.is_empty()
            && cached_snap.window_address.eq_ignore_ascii_case(live_addr)
        {
            if let Some(ref st) = state {
                self.0.record_observation(&ctx.session, st);
            }
            let opts = SnapshotViewOptions {
                query: parsed.query.as_deref(),
                offset: parsed.offset,
                limit: parsed.limit,
                from_cache: true,
            };
            let text = format_snapshot_view(&cached_snap, active_window, &opts);
            return ToolOutput::untrusted(text);
        }

        let raw_snap = match self.0.a11y_backend().snapshot(active_window).await {
            Ok(s) => s,
            Err(e) => {
                if let Some(ref st) = state {
                    self.0.record_observation(&ctx.session, st);
                }
                return ToolOutput::untrusted(format!(
                    "Accessibility snapshot unavailable ({e:#}); fall back to `computer__screenshot` and `computer__crop`."
                ));
            }
        };
        let clean = sanitize_snapshot_for_window(raw_snap, active_window, None);
        let opts = SnapshotViewOptions {
            query: parsed.query.as_deref(),
            offset: parsed.offset,
            limit: parsed.limit,
            from_cache: false,
        };
        let text = format_snapshot_view(&clean, active_window, &opts);
        self.0.store_snapshot(&ctx.session, state.as_ref(), clean);
        ToolOutput::untrusted(text)
    }
}

// ---------------------------------------------------------------------------
// 4. computer__windows
// ---------------------------------------------------------------------------

struct WindowsTool(ComputerHost);

#[async_trait]
impl Tool for WindowsTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "computer__windows".into(),
            description: "List Hyprland monitors, active window, and open windows with addresses and bounds.".into(),
            parameters: json!({
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }),
        }
    }

    fn risk(&self, _args: &Value) -> RiskDecision {
        RiskDecision::read_only("computer windows")
    }

    fn returns_untrusted(&self) -> Option<bool> {
        Some(true)
    }

    async fn call(&self, _args: Value, ctx: &ToolCtx) -> ToolOutput {
        if ctx.cancel.is_cancelled() {
            return ToolOutput::error("Cancelled.");
        }
        let state = match self.0.backend().desktop_state().await {
            Ok(s) => s,
            Err(e) => return ToolOutput::error(format!("Could not query desktop windows: {e:#}")),
        };
        self.0.record_observation(&ctx.session, &state);

        let mut lines = Vec::new();
        lines.push("Monitors:".into());
        for m in &state.monitors {
            let star = if m.focused { " (focused)" } else { "" };
            lines.push(format!(
                "  - {} {}x{} @ {},{} scale {:.2}{star}",
                m.name, m.width, m.height, m.x, m.y, m.scale
            ));
        }
        if let Some(ref w) = state.active_window {
            lines.push(format!("Active window: {} [{}] ws={}", w.label(), w.address, w.workspace));
        } else {
            lines.push("Active window: none".into());
        }
        lines.push("Windows:".into());
        for w in state.windows.iter().take(40) {
            let star = if w.focused { "*" } else { " " };
            lines.push(format!(
                " {star} {} ws={} {}x{}@{},{} {}",
                w.address,
                w.workspace,
                w.width,
                w.height,
                w.x,
                w.y,
                w.label()
            ));
        }
        if state.windows.len() > 40 {
            lines.push(format!("  ... and {} more windows", state.windows.len() - 40));
        }
        ToolOutput::untrusted(lines.join("\n"))
    }
}

// ---------------------------------------------------------------------------
// 5. computer__focus
// ---------------------------------------------------------------------------

struct FocusTool(ComputerHost);

impl FocusTool {
    fn classify(&self, args: &Value, session: Option<&str>) -> RiskDecision {
        let raw = args.get("address").and_then(|v| v.as_str()).unwrap_or("");
        match validate_window_address(raw) {
            Ok(addr) => {
                let obs = session.and_then(|s| self.0.session_observation(s));
                let target_win = obs.as_ref().and_then(|o| o.window_by_address(&addr)).cloned();
                if let Some(s) = session {
                    let pin = PendingPin::from_observation(
                        "computer__focus",
                        args.clone(),
                        obs.as_ref(),
                        target_win.clone(),
                        false,
                        self.0.next_seq(),
                    );
                    self.0.record_pending_pin(s, pin);
                }
                let suffix = target_win
                    .as_ref()
                    .map(|w| format!(" in {}", w.label))
                    .unwrap_or_default();
                RiskDecision::ask(
                    format!("computer focus {addr}{suffix}"),
                    "switches keyboard and pointer focus on the desktop",
                )
            }
            Err(e) => {
                if let Some(s) = session {
                    self.0.clear_pending_pin(s);
                }
                RiskDecision::deny(format!("computer focus {raw}"), e.to_string())
            }
        }
    }
}

#[async_trait]
impl Tool for FocusTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "computer__focus".into(),
            description: "Focus a desktop window by its hex address from computer__windows.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "address": { "type": "string", "description": "Window hex address, e.g. 0x55a12bc." }
                },
                "required": ["address"],
                "additionalProperties": false
            }),
        }
    }

    fn risk(&self, args: &Value) -> RiskDecision {
        self.classify(args, None)
    }

    fn risk_in_session(&self, args: &Value, session: &str) -> RiskDecision {
        self.classify(args, Some(session))
    }

    async fn call(&self, args: Value, ctx: &ToolCtx) -> ToolOutput {
        let _action_guard = match self.0.acquire_action_lock(ctx).await {
            Ok(g) => g,
            Err(blocked) => return blocked,
        };
        let (_, pin) = self.0.preflight_baseline(&ctx.session, "computer__focus", &args);
        let raw = args.get("address").and_then(|v| v.as_str()).unwrap_or("");
        let addr = match validate_window_address(raw) {
            Ok(a) => a,
            Err(e) => return ToolOutput::error(e.to_string()),
        };
        let before_state = match self.0.backend().desktop_state().await {
            Ok(s) => s,
            Err(e) => {
                return ToolOutput::error(format!(
                    "Blocked desktop focus: could not verify target window identity ({e:#})."
                ));
            }
        };
        if let Some(refused) = self.0.check_own_focus_target(&addr, &before_state) {
            return refused;
        }
        if let Some(ref p) = pin
            && let Err(why) = verify_focus_preflight(p, &addr, &before_state)
        {
            return ToolOutput::error(why);
        }
        if self.0.dry_run() {
            return ToolOutput::ok(format!("[dry_run] Would focus window {addr}."));
        }
        // Clear any Show-Me markers, retained screenshot frames, and stale virtual-cursor baseline
        // as the action begins.
        self.0.clear_virtual_cursor();
        self.0.clear_retained_frames();
        self.0.overlay_sink().emit(OverlaySignal::Clear);
        if let Err(e) = self.0.backend().focus_window(&addr).await {
            return ToolOutput::error(format!("Could not focus window {addr}: {e:#}"));
        }
        let delta = self
            .0
            .post_action_delta(&ctx.session, before_state.active_window.as_ref())
            .await;
        ToolOutput::ok(format!(
            "Focused window {addr}{}.{delta}",
            self.0.window_suffix_in_session(&ctx.session)
        ))
    }
}

// ---------------------------------------------------------------------------
// 6. computer__click
// ---------------------------------------------------------------------------

struct ClickTool(ComputerHost);

impl ClickTool {
    fn classify(&self, args: &Value, session: Option<&str>) -> RiskDecision {
        let target = match parse_pointer_target(args) {
            Ok(t) => t,
            Err(e) => {
                if let Some(s) = session {
                    self.0.clear_pending_pin(s);
                }
                return RiskDecision::deny("computer click", e);
            }
        };
        let btn = match MouseButton::parse(args.get("button").and_then(|v| v.as_str()).unwrap_or("left")) {
            Ok(b) => b,
            Err(e) => {
                if let Some(s) = session {
                    self.0.clear_pending_pin(s);
                }
                return RiskDecision::deny("computer click", e.to_string());
            }
        };
        let dbl = if args.get("double").and_then(|v| v.as_bool()).unwrap_or(false) { "double-" } else { "" };
        let obs = session.and_then(|s| self.0.session_observation(s));
        let mon = monitor_arg(args);
        let (target_desc, suffix) = match target {
            PointerTargetArgs::Ref(id) => {
                let desc = match self.0.cached_ref_label_in_session(session, id) {
                    Some(lbl) => format!("ref#{id} ({lbl})"),
                    None => format!("ref#{id}"),
                };
                (desc, ComputerHost::window_suffix_from_obs(obs.as_ref()))
            }
            PointerTargetArgs::Coords { x, y } => (
                format!("({x:.0}, {y:.0})"),
                ComputerHost::window_suffix_for_coords(obs.as_ref(), &[(x, y)], mon),
            ),
        };
        if let Some(s) = session {
            let pin = PendingPin::from_observation(
                "computer__click",
                args.clone(),
                obs.as_ref(),
                None,
                false,
                self.0.next_seq(),
            );
            self.0.record_pending_pin(s, pin);
        }
        RiskDecision::ask(
            format!("computer {dbl}click {target_desc} [{btn}]{suffix}", btn = btn.as_str()),
            "injects a real mouse click on the desktop",
        )
    }
}

#[async_trait]
impl Tool for ClickTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "computer__click".into(),
            description: "Click the desktop pointer at a `ref` from computer__snapshot OR at normalized 0..1000 (x, y) coordinates on the focused or named monitor.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "ref": { "type": "integer", "minimum": 1, "description": "Optional element ref from computer__snapshot (overrides x/y)." },
                    "x": { "type": "number", "description": "Horizontal coordinate in 0..1000 (left to right)." },
                    "y": { "type": "number", "description": "Vertical coordinate in 0..1000 (top to bottom)." },
                    "button": { "type": "string", "enum": ["left", "right", "middle"], "description": "Mouse button (default: left)." },
                    "double": { "type": "boolean", "description": "Send a double-click (default: false)." },
                    "monitor": { "type": "string", "description": "Optional monitor name." }
                },
                "additionalProperties": false
            }),
        }
    }

    fn risk(&self, args: &Value) -> RiskDecision {
        self.classify(args, None)
    }

    fn risk_in_session(&self, args: &Value, session: &str) -> RiskDecision {
        self.classify(args, Some(session))
    }

    async fn call(&self, args: Value, ctx: &ToolCtx) -> ToolOutput {
        let _action_guard = match self.0.acquire_action_lock(ctx).await {
            Ok(g) => g,
            Err(blocked) => return blocked,
        };
        let (baseline, _) = self.0.preflight_baseline(&ctx.session, "computer__click", &args);
        let target = match parse_pointer_target(&args) {
            Ok(t) => t,
            Err(e) => return ToolOutput::error(e),
        };
        let btn = match MouseButton::parse(args.get("button").and_then(|v| v.as_str()).unwrap_or("left")) {
            Ok(b) => b,
            Err(e) => return ToolOutput::error(e.to_string()),
        };
        let double = args.get("double").and_then(|v| v.as_bool()).unwrap_or(false);
        let mon = monitor_arg(&args);

        let state = match self.0.backend().desktop_state().await {
            Ok(s) => s,
            Err(e) => return ToolOutput::error(format!("Could not read desktop geometry: {e:#}")),
        };
        if let Some(blocked) = self.0.check_mutating_gate(ctx) {
            return blocked;
        }
        if let Some(refused) = self.0.check_own_active_window(&state) {
            return refused;
        }
        let (min_x, min_y, _, _) = desktop_bounds(&state.monitors);
        let (pt, target_mon, desc, overlay_label) = match target {
            PointerTargetArgs::Ref(ref_id) => {
                if let Err(why) = verify_ref_preflight(&baseline, &state) {
                    return ToolOutput::error(why);
                }
                match self.0.resolve_ref(&ctx.session, ref_id, &state) {
                    Ok((pt, el, mon_name)) => {
                        let lbl = if el.label.is_empty() {
                            format!("ref#{ref_id} ({})", el.role)
                        } else {
                            format!("ref#{ref_id} ({} {:?})", el.role, el.label)
                        };
                        let ov = if el.label.is_empty() {
                            format!("Click ref#{ref_id}")
                        } else {
                            format!("Click {:?}", el.label)
                        };
                        (pt, mon_name, lbl, ov)
                    }
                    Err(e) => return ToolOutput::error(e.to_string()),
                }
            }
            PointerTargetArgs::Coords { x, y } => {
                if let Ok((probe_pt, _)) = normalized_to_abs(x, y, &state.monitors, mon)
                    && let Some(refused) = self.0.check_own_pointer_targets(
                        &[(min_x + probe_pt.x as f64, min_y + probe_pt.y as f64)],
                        &state,
                    )
                {
                    return refused;
                }
                if let Err(why) = verify_pointer_coords_preflight(&baseline, &[(x, y)], mon, &state) {
                    return ToolOutput::error(why);
                }
                match normalized_to_abs(x, y, &state.monitors, mon) {
                    Ok((pt, m)) => {
                        let ov = if double {
                            "Double-click".to_string()
                        } else if btn == MouseButton::Right {
                            "Right-click".to_string()
                        } else {
                            "Click".to_string()
                        };
                        (pt, m.name, format!("({x:.0}, {y:.0})"), ov)
                    }
                    Err(e) => return ToolOutput::error(e.to_string()),
                }
            }
        };

        let lx = min_x + pt.x as f64;
        let ly = min_y + pt.y as f64;
        if let Some(refused) = self.0.check_own_pointer_targets(&[(lx, ly)], &state) {
            return refused;
        }
        if let Some(refused) = self.0.check_own_overlay_targets(&[(lx, ly)]).await {
            return refused;
        }
        if self.0.dry_run() {
            return ToolOutput::ok(format!(
                "[dry_run] Would {}click {} at {desc} -> pixel ({}, {}) on {target_mon}.",
                if double { "double-" } else { "" },
                btn.as_str(),
                pt.x,
                pt.y,
            ));
        }

        let prev = self.0.overlay_trail_origin().await;
        let _acting = ActingGuard::enter(
            self.0.overlay_sink(),
            lx,
            ly,
            prev.map(|p| p.0),
            prev.map(|p| p.1),
            overlay_label,
            ComputerHost::active_app_name(&state),
        );

        self.0.clear_retained_frames();
        let _interference = self.0.enter_pointer_interference_scope();
        let stop = self.0.stop_token(ctx);
        if let Err(e) = self.0.backend().pointer_click(pt, (min_x, min_y), btn, double, stop).await {
            return ToolOutput::error(format!("Click failed: {e:#}"));
        }
        drop(_interference);
        self.0.record_overlay_pos(lx, ly);
        drop(_acting);

        let delta = self
            .0
            .post_action_delta(&ctx.session, state.active_window.as_ref())
            .await;
        ToolOutput::ok(format!(
            "{} {} at {desc} -> ({}, {}) on {target_mon}.{delta}",
            if double { "Double-clicked" } else { "Clicked" },
            btn.as_str(),
            pt.x,
            pt.y,
        ))
    }
}

// ---------------------------------------------------------------------------
// 7. computer__move
// ---------------------------------------------------------------------------

struct MoveTool(ComputerHost);

impl MoveTool {
    fn classify(&self, args: &Value, session: Option<&str>) -> RiskDecision {
        let target = match parse_pointer_target(args) {
            Ok(t) => t,
            Err(e) => {
                if let Some(s) = session {
                    self.0.clear_pending_pin(s);
                }
                return RiskDecision::deny("computer move", e);
            }
        };
        let obs = session.and_then(|s| self.0.session_observation(s));
        let mon = monitor_arg(args);
        let (target_desc, suffix) = match target {
            PointerTargetArgs::Ref(id) => {
                let desc = match self.0.cached_ref_label_in_session(session, id) {
                    Some(lbl) => format!("ref#{id} ({lbl})"),
                    None => format!("ref#{id}"),
                };
                (desc, ComputerHost::window_suffix_from_obs(obs.as_ref()))
            }
            PointerTargetArgs::Coords { x, y } => (
                format!("({x:.0}, {y:.0})"),
                ComputerHost::window_suffix_for_coords(obs.as_ref(), &[(x, y)], mon),
            ),
        };
        if let Some(s) = session {
            let pin = PendingPin::from_observation(
                "computer__move",
                args.clone(),
                obs.as_ref(),
                None,
                false,
                self.0.next_seq(),
            );
            self.0.record_pending_pin(s, pin);
        }
        RiskDecision::ask(
            format!("computer move {target_desc}{suffix}"),
            "moves the desktop pointer (which can also change focus-follows-mouse)",
        )
    }
}

#[async_trait]
impl Tool for MoveTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "computer__move".into(),
            description: "Move the desktop pointer to a `ref` from computer__snapshot OR to normalized 0..1000 (x, y) coordinates without clicking.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "ref": { "type": "integer", "minimum": 1, "description": "Optional element ref from computer__snapshot (overrides x/y)." },
                    "x": { "type": "number", "description": "Horizontal coordinate in 0..1000." },
                    "y": { "type": "number", "description": "Vertical coordinate in 0..1000." },
                    "monitor": { "type": "string", "description": "Optional monitor name." }
                },
                "additionalProperties": false
            }),
        }
    }

    fn risk(&self, args: &Value) -> RiskDecision {
        self.classify(args, None)
    }

    fn risk_in_session(&self, args: &Value, session: &str) -> RiskDecision {
        self.classify(args, Some(session))
    }

    async fn call(&self, args: Value, ctx: &ToolCtx) -> ToolOutput {
        let _action_guard = match self.0.acquire_action_lock(ctx).await {
            Ok(g) => g,
            Err(blocked) => return blocked,
        };
        let (baseline, _) = self.0.preflight_baseline(&ctx.session, "computer__move", &args);
        let target = match parse_pointer_target(&args) {
            Ok(t) => t,
            Err(e) => return ToolOutput::error(e),
        };
        let mon = monitor_arg(&args);
        let state = match self.0.backend().desktop_state().await {
            Ok(s) => s,
            Err(e) => return ToolOutput::error(format!("Could not read desktop geometry: {e:#}")),
        };
        if let Some(blocked) = self.0.check_mutating_gate(ctx) {
            return blocked;
        }
        if let Some(refused) = self.0.check_own_active_window(&state) {
            return refused;
        }
        let (min_x, min_y, _, _) = desktop_bounds(&state.monitors);
        let (pt, target_mon, desc) = match target {
            PointerTargetArgs::Ref(ref_id) => {
                if let Err(why) = verify_ref_preflight(&baseline, &state) {
                    return ToolOutput::error(why);
                }
                match self.0.resolve_ref(&ctx.session, ref_id, &state) {
                    Ok((pt, el, mon_name)) => (pt, mon_name, format!("ref#{ref_id} ({})", el.role)),
                    Err(e) => return ToolOutput::error(e.to_string()),
                }
            }
            PointerTargetArgs::Coords { x, y } => {
                if let Ok((probe_pt, _)) = normalized_to_abs(x, y, &state.monitors, mon)
                    && let Some(refused) = self.0.check_own_pointer_targets(
                        &[(min_x + probe_pt.x as f64, min_y + probe_pt.y as f64)],
                        &state,
                    )
                {
                    return refused;
                }
                if let Err(why) = verify_pointer_coords_preflight(&baseline, &[(x, y)], mon, &state) {
                    return ToolOutput::error(why);
                }
                match normalized_to_abs(x, y, &state.monitors, mon) {
                    Ok((pt, m)) => (pt, m.name, format!("({x:.0}, {y:.0})")),
                    Err(e) => return ToolOutput::error(e.to_string()),
                }
            }
        };
        let lx = min_x + pt.x as f64;
        let ly = min_y + pt.y as f64;
        if let Some(refused) = self.0.check_own_pointer_targets(&[(lx, ly)], &state) {
            return refused;
        }
        if let Some(refused) = self.0.check_own_overlay_targets(&[(lx, ly)]).await {
            return refused;
        }
        if self.0.dry_run() {
            return ToolOutput::ok(format!(
                "[dry_run] Would move pointer to {desc} -> ({}, {}) on {target_mon}.",
                pt.x, pt.y
            ));
        }

        let prev = self.0.overlay_trail_origin().await;
        let _acting = ActingGuard::enter(
            self.0.overlay_sink(),
            lx,
            ly,
            prev.map(|p| p.0),
            prev.map(|p| p.1),
            "Move".into(),
            ComputerHost::active_app_name(&state),
        );

        self.0.clear_retained_frames();
        let _interference = self.0.enter_pointer_interference_scope();
        let stop = self.0.stop_token(ctx);
        if let Err(e) = self.0.backend().pointer_move(pt, (min_x, min_y), stop).await {
            return ToolOutput::error(format!("Pointer move failed: {e:#}"));
        }
        drop(_interference);
        self.0.record_overlay_pos(lx, ly);
        drop(_acting);

        let delta = self
            .0
            .post_action_delta(&ctx.session, state.active_window.as_ref())
            .await;
        ToolOutput::ok(format!("Moved pointer to {desc} -> ({}, {}) on {target_mon}.{delta}", pt.x, pt.y))
    }
}

// ---------------------------------------------------------------------------
// 8. computer__drag
// ---------------------------------------------------------------------------

struct DragTool(ComputerHost);

impl DragTool {
    fn classify(&self, args: &Value, session: Option<&str>) -> RiskDecision {
        let clear = || {
            if let Some(s) = session {
                self.0.clear_pending_pin(s);
            }
        };
        let fx = match coord_arg(args, "from_x") {
            Ok(v) => v,
            Err(e) => {
                clear();
                return RiskDecision::deny("computer drag", e);
            }
        };
        let fy = match coord_arg(args, "from_y") {
            Ok(v) => v,
            Err(e) => {
                clear();
                return RiskDecision::deny("computer drag", e);
            }
        };
        let tx = match coord_arg(args, "to_x") {
            Ok(v) => v,
            Err(e) => {
                clear();
                return RiskDecision::deny("computer drag", e);
            }
        };
        let ty = match coord_arg(args, "to_y") {
            Ok(v) => v,
            Err(e) => {
                clear();
                return RiskDecision::deny("computer drag", e);
            }
        };
        let btn = match MouseButton::parse(args.get("button").and_then(|v| v.as_str()).unwrap_or("left")) {
            Ok(b) => b,
            Err(e) => {
                clear();
                return RiskDecision::deny("computer drag", e.to_string());
            }
        };
        let obs = session.and_then(|s| self.0.session_observation(s));
        let mon = monitor_arg(args);
        let suffix = ComputerHost::window_suffix_for_coords(obs.as_ref(), &[(fx, fy), (tx, ty)], mon);
        if let Some(s) = session {
            let pin = PendingPin::from_observation(
                "computer__drag",
                args.clone(),
                obs.as_ref(),
                None,
                false,
                self.0.next_seq(),
            );
            self.0.record_pending_pin(s, pin);
        }
        RiskDecision::ask(
            format!(
                "computer drag ({fx:.0}, {fy:.0}) -> ({tx:.0}, {ty:.0}) [{}]{suffix}",
                btn.as_str()
            ),
            "drags across the desktop with a held mouse button",
        )
    }
}

#[async_trait]
impl Tool for DragTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "computer__drag".into(),
            description: "Drag the desktop pointer from (from_x, from_y) to (to_x, to_y) in normalized 0..1000 coordinates.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "from_x": { "type": "number" },
                    "from_y": { "type": "number" },
                    "to_x": { "type": "number" },
                    "to_y": { "type": "number" },
                    "button": { "type": "string", "enum": ["left", "right", "middle"] },
                    "monitor": { "type": "string" }
                },
                "required": ["from_x", "from_y", "to_x", "to_y"],
                "additionalProperties": false
            }),
        }
    }

    fn risk(&self, args: &Value) -> RiskDecision {
        self.classify(args, None)
    }

    fn risk_in_session(&self, args: &Value, session: &str) -> RiskDecision {
        self.classify(args, Some(session))
    }

    async fn call(&self, args: Value, ctx: &ToolCtx) -> ToolOutput {
        let _action_guard = match self.0.acquire_action_lock(ctx).await {
            Ok(g) => g,
            Err(blocked) => return blocked,
        };
        let (baseline, _) = self.0.preflight_baseline(&ctx.session, "computer__drag", &args);
        let fx = match coord_arg(&args, "from_x") {
            Ok(v) => v,
            Err(e) => return ToolOutput::error(e),
        };
        let fy = match coord_arg(&args, "from_y") {
            Ok(v) => v,
            Err(e) => return ToolOutput::error(e),
        };
        let tx = match coord_arg(&args, "to_x") {
            Ok(v) => v,
            Err(e) => return ToolOutput::error(e),
        };
        let ty = match coord_arg(&args, "to_y") {
            Ok(v) => v,
            Err(e) => return ToolOutput::error(e),
        };
        let btn = match MouseButton::parse(args.get("button").and_then(|v| v.as_str()).unwrap_or("left")) {
            Ok(b) => b,
            Err(e) => return ToolOutput::error(e.to_string()),
        };
        let mon = monitor_arg(&args);
        let state = match self.0.backend().desktop_state().await {
            Ok(s) => s,
            Err(e) => return ToolOutput::error(format!("Could not read desktop geometry: {e:#}")),
        };
        if let Some(blocked) = self.0.check_mutating_gate(ctx) {
            return blocked;
        }
        if let Some(refused) = self.0.check_own_active_window(&state) {
            return refused;
        }
        let (min_x, min_y, _, _) = desktop_bounds(&state.monitors);
        if let (Ok((fp, _)), Ok((tp, _))) = (
            normalized_to_abs(fx, fy, &state.monitors, mon),
            normalized_to_abs(tx, ty, &state.monitors, mon),
        ) && let Some(refused) = self.0.check_own_pointer_targets(
            &[
                (min_x + fp.x as f64, min_y + fp.y as f64),
                (min_x + tp.x as f64, min_y + tp.y as f64),
            ],
            &state,
        ) {
            return refused;
        }
        if let Err(why) =
            verify_pointer_coords_preflight(&baseline, &[(fx, fy), (tx, ty)], mon, &state)
        {
            return ToolOutput::error(why);
        }
        let (from_pt, target) = match normalized_to_abs(fx, fy, &state.monitors, mon) {
            Ok(v) => v,
            Err(e) => return ToolOutput::error(e.to_string()),
        };
        let (to_pt, _) = match normalized_to_abs(tx, ty, &state.monitors, mon) {
            Ok(v) => v,
            Err(e) => return ToolOutput::error(e.to_string()),
        };
        let flx = min_x + from_pt.x as f64;
        let fly = min_y + from_pt.y as f64;
        let tlx = min_x + to_pt.x as f64;
        let tly = min_y + to_pt.y as f64;
        if let Some(refused) = self.0.check_own_pointer_targets(&[(flx, fly), (tlx, tly)], &state) {
            return refused;
        }
        if let Some(refused) = self
            .0
            .check_own_overlay_targets(&[(flx, fly), (tlx, tly)])
            .await
        {
            return refused;
        }
        if self.0.dry_run() {
            return ToolOutput::ok(format!(
                "[dry_run] Would drag {} from ({fx:.0}, {fy:.0}) to ({tx:.0}, {ty:.0}) on {}.",
                btn.as_str(),
                target.name
            ));
        }

        let _acting = ActingGuard::enter(
            self.0.overlay_sink(),
            tlx,
            tly,
            Some(flx),
            Some(fly),
            "Drag".into(),
            ComputerHost::active_app_name(&state),
        );

        self.0.clear_retained_frames();
        let _interference = self.0.enter_pointer_interference_scope();
        let stop = self.0.stop_token(ctx);
        if let Err(e) = self.0.backend().pointer_drag(from_pt, to_pt, (min_x, min_y), btn, stop).await {
            return ToolOutput::error(format!("Drag failed: {e:#}"));
        }
        drop(_interference);
        self.0.record_overlay_pos(tlx, tly);
        drop(_acting);

        let delta = self
            .0
            .post_action_delta(&ctx.session, state.active_window.as_ref())
            .await;
        ToolOutput::ok(format!(
            "Dragged {} from ({fx:.0}, {fy:.0}) to ({tx:.0}, {ty:.0}) on {}.{delta}",
            btn.as_str(),
            target.name
        ))
    }
}

// ---------------------------------------------------------------------------
// 9. computer__scroll
// ---------------------------------------------------------------------------

struct ScrollTool(ComputerHost);

impl ScrollTool {
    fn classify(&self, args: &Value, session: Option<&str>) -> RiskDecision {
        let clear = || {
            if let Some(s) = session {
                self.0.clear_pending_pin(s);
            }
        };
        let target = match parse_pointer_target(args) {
            Ok(t) => t,
            Err(e) => {
                clear();
                return RiskDecision::deny("computer scroll", e);
            }
        };
        let dx = args.get("dx").and_then(|v| v.as_f64()).unwrap_or(0.0);
        let dy = args.get("dy").and_then(|v| v.as_f64()).unwrap_or(0.0);
        if !dx.is_finite() || !dy.is_finite() {
            clear();
            return RiskDecision::deny("computer scroll", "Scroll deltas must be finite numbers.");
        }
        let obs = session.and_then(|s| self.0.session_observation(s));
        let mon = monitor_arg(args);
        let (target_desc, suffix) = match target {
            PointerTargetArgs::Ref(id) => {
                let desc = match self.0.cached_ref_label_in_session(session, id) {
                    Some(lbl) => format!("ref#{id} ({lbl})"),
                    None => format!("ref#{id}"),
                };
                (desc, ComputerHost::window_suffix_from_obs(obs.as_ref()))
            }
            PointerTargetArgs::Coords { x, y } => (
                format!("({x:.0}, {y:.0})"),
                ComputerHost::window_suffix_for_coords(obs.as_ref(), &[(x, y)], mon),
            ),
        };
        if let Some(s) = session {
            let pin = PendingPin::from_observation(
                "computer__scroll",
                args.clone(),
                obs.as_ref(),
                None,
                false,
                self.0.next_seq(),
            );
            self.0.record_pending_pin(s, pin);
        }
        RiskDecision::ask(
            format!("computer scroll {target_desc} dx={dx:.0} dy={dy:.0}{suffix}"),
            "injects mouse wheel scroll events on the desktop",
        )
    }
}

#[async_trait]
impl Tool for ScrollTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "computer__scroll".into(),
            description: "Scroll at a `ref` from computer__snapshot OR at normalized 0..1000 (x, y) coordinates. Positive dy scrolls down; negative dy scrolls up.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "ref": { "type": "integer", "minimum": 1, "description": "Optional element ref from computer__snapshot (overrides x/y)." },
                    "x": { "type": "number" },
                    "y": { "type": "number" },
                    "dx": { "type": "number", "description": "Horizontal scroll amount (default: 0)." },
                    "dy": { "type": "number", "description": "Vertical scroll amount (positive = down, negative = up)." },
                    "monitor": { "type": "string" }
                },
                "required": ["dy"],
                "additionalProperties": false
            }),
        }
    }

    fn risk(&self, args: &Value) -> RiskDecision {
        self.classify(args, None)
    }

    fn risk_in_session(&self, args: &Value, session: &str) -> RiskDecision {
        self.classify(args, Some(session))
    }

    async fn call(&self, args: Value, ctx: &ToolCtx) -> ToolOutput {
        let _action_guard = match self.0.acquire_action_lock(ctx).await {
            Ok(g) => g,
            Err(blocked) => return blocked,
        };
        let (baseline, _) = self.0.preflight_baseline(&ctx.session, "computer__scroll", &args);
        let target = match parse_pointer_target(&args) {
            Ok(t) => t,
            Err(e) => return ToolOutput::error(e),
        };
        let dx = args.get("dx").and_then(|v| v.as_f64()).unwrap_or(0.0).clamp(-500.0, 500.0);
        let dy = args.get("dy").and_then(|v| v.as_f64()).unwrap_or(0.0).clamp(-500.0, 500.0);
        let mon = monitor_arg(&args);
        let state = match self.0.backend().desktop_state().await {
            Ok(s) => s,
            Err(e) => return ToolOutput::error(format!("Could not read desktop geometry: {e:#}")),
        };
        if let Some(blocked) = self.0.check_mutating_gate(ctx) {
            return blocked;
        }
        if let Some(refused) = self.0.check_own_active_window(&state) {
            return refused;
        }
        let (min_x, min_y, _, _) = desktop_bounds(&state.monitors);
        let (pt, target_mon, desc) = match target {
            PointerTargetArgs::Ref(ref_id) => {
                if let Err(why) = verify_ref_preflight(&baseline, &state) {
                    return ToolOutput::error(why);
                }
                match self.0.resolve_ref(&ctx.session, ref_id, &state) {
                    Ok((pt, el, mon_name)) => (pt, mon_name, format!("ref#{ref_id} ({})", el.role)),
                    Err(e) => return ToolOutput::error(e.to_string()),
                }
            }
            PointerTargetArgs::Coords { x, y } => {
                if let Ok((probe_pt, _)) = normalized_to_abs(x, y, &state.monitors, mon)
                    && let Some(refused) = self.0.check_own_pointer_targets(
                        &[(min_x + probe_pt.x as f64, min_y + probe_pt.y as f64)],
                        &state,
                    )
                {
                    return refused;
                }
                if let Err(why) = verify_pointer_coords_preflight(&baseline, &[(x, y)], mon, &state) {
                    return ToolOutput::error(why);
                }
                match normalized_to_abs(x, y, &state.monitors, mon) {
                    Ok((pt, m)) => (pt, m.name, format!("({x:.0}, {y:.0})")),
                    Err(e) => return ToolOutput::error(e.to_string()),
                }
            }
        };
        let lx = min_x + pt.x as f64;
        let ly = min_y + pt.y as f64;
        if let Some(refused) = self.0.check_own_pointer_targets(&[(lx, ly)], &state) {
            return refused;
        }
        if let Some(refused) = self.0.check_own_overlay_targets(&[(lx, ly)]).await {
            return refused;
        }
        if self.0.dry_run() {
            return ToolOutput::ok(format!(
                "[dry_run] Would scroll dx={dx:.0} dy={dy:.0} at {desc} on {target_mon}."
            ));
        }

        let prev = self.0.overlay_trail_origin().await;
        let _acting = ActingGuard::enter(
            self.0.overlay_sink(),
            lx,
            ly,
            prev.map(|p| p.0),
            prev.map(|p| p.1),
            "Scroll".into(),
            ComputerHost::active_app_name(&state),
        );

        self.0.clear_retained_frames();
        let _interference = self.0.enter_pointer_interference_scope();
        let stop = self.0.stop_token(ctx);
        if let Err(e) = self.0.backend().pointer_scroll(pt, (min_x, min_y), dx, dy, stop).await {
            return ToolOutput::error(format!("Scroll failed: {e:#}"));
        }
        drop(_interference);
        self.0.record_overlay_pos(lx, ly);
        drop(_acting);

        let delta = self
            .0
            .post_action_delta(&ctx.session, state.active_window.as_ref())
            .await;
        ToolOutput::ok(format!("Scrolled dx={dx:.0} dy={dy:.0} at {desc} on {target_mon}.{delta}"))
    }
}

// ---------------------------------------------------------------------------
// 10. computer__type
// ---------------------------------------------------------------------------

struct TypeTool(ComputerHost);

impl TypeTool {
    fn classify(&self, args: &Value, session: Option<&str>) -> RiskDecision {
        let clear_pin = || {
            if let Some(s) = session {
                self.0.clear_pending_pin(s);
            }
        };
        let text = args.get("text").and_then(|v| v.as_str()).unwrap_or("");
        if let Err(e) = validate_type_text(text) {
            clear_pin();
            return RiskDecision::deny("computer type", e.to_string());
        }
        let ref_id = match optional_ref_arg(args) {
            Ok(r) => r,
            Err(e) => {
                clear_pin();
                return RiskDecision::deny("computer type", e);
            }
        };
        let clear = match args.get("clear") {
            None | Some(Value::Null) => false,
            Some(v) => match v.as_bool() {
                Some(b) => b,
                None => {
                    clear_pin();
                    return RiskDecision::deny("computer type", "`clear` must be a boolean.");
                }
            },
        };
        let trailing_key = match parse_type_key(args) {
            Ok(k) => k,
            Err(e) => {
                clear_pin();
                return RiskDecision::deny("computer type", e);
            }
        };
        let obs = session.and_then(|s| self.0.session_observation(s));
        let active = obs.as_ref().and_then(|o| o.active_window.as_ref());
        let is_terminal = active.is_some_and(|w| w.is_terminal());

        let preview = excerpt(text, 120);
        let mut extras = Vec::new();
        if let Some(id) = ref_id {
            extras.push(format!("ref#{id}"));
        }
        if clear {
            extras.push("clear".into());
        }
        if let Some(k) = trailing_key {
            extras.push(format!("then {}", k.canonical));
        }
        let extra_str = if extras.is_empty() {
            String::new()
        } else {
            format!(" ({})", extras.join(", "))
        };
        let summary = format!(
            "computer type {:?}{extra_str}{}",
            preview,
            ComputerHost::window_suffix_from_obs(obs.as_ref())
        );

        if is_terminal {
            if let Some(why) = terminal_text_deny_reason(text) {
                clear_pin();
                return RiskDecision::deny(
                    summary,
                    format!("blocked when typing into a terminal window: {why}"),
                );
            }
            if let Some(s) = session {
                let pin = PendingPin::from_observation(
                    "computer__type",
                    args.clone(),
                    obs.as_ref(),
                    None,
                    true,
                    self.0.next_seq(),
                );
                self.0.record_pending_pin(s, pin);
            }
            return RiskDecision::ask_always(
                summary,
                "types keystrokes into a terminal window (always asks for explicit approval)",
            );
        }

        if let Some(s) = session {
            let pin = PendingPin::from_observation(
                "computer__type",
                args.clone(),
                obs.as_ref(),
                None,
                false,
                self.0.next_seq(),
            );
            self.0.record_pending_pin(s, pin);
        }
        if contains_tui_control_command(text) || omakai_core::names_omakai(text) {
            return RiskDecision::ask_always(
                summary,
                "types an Omakai control command or self-reference into the focused window",
            );
        }
        if active.is_none() {
            return RiskDecision::ask_always(
                summary,
                "types keystrokes into an unverified desktop window (always asks for explicit approval)",
            );
        }
        RiskDecision::ask(
            summary,
            "types keystrokes into the currently focused desktop window",
        )
    }
}

fn parse_type_key(args: &Value) -> std::result::Result<Option<KeyCombo>, String> {
    match args.get("key") {
        None | Some(Value::Null) => Ok(None),
        Some(v) => {
            let raw = v
                .as_str()
                .ok_or_else(|| "`key` must be a key combo string such as `Return` or `Tab`.".to_string())?;
            if raw.trim().is_empty() {
                return Ok(None);
            }
            parse_key_combo(raw).map(Some).map_err(|e| e.to_string())
        }
    }
}

#[async_trait]
impl Tool for TypeTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "computer__type".into(),
            description: "Type text into the focused window (optionally clicking an AT-SPI2 `ref` first, clearing with ctrl+a + BackSpace via `clear: true`, and pressing a trailing `key` such as `Return`).".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "text": { "type": "string", "description": "Plain text to type (newlines and tabs allowed)." },
                    "ref": { "type": "integer", "minimum": 1, "description": "Optional element ref from computer__snapshot to click before typing." },
                    "clear": { "type": "boolean", "description": "If true, send ctrl+a then BackSpace before typing." },
                    "key": { "type": "string", "description": "Optional trailing key combo to press after typing (e.g. Return, Tab)." }
                },
                "required": ["text"],
                "additionalProperties": false
            }),
        }
    }

    fn risk(&self, args: &Value) -> RiskDecision {
        self.classify(args, None)
    }

    fn risk_in_session(&self, args: &Value, session: &str) -> RiskDecision {
        self.classify(args, Some(session))
    }

    async fn call(&self, args: Value, ctx: &ToolCtx) -> ToolOutput {
        let _action_guard = match self.0.acquire_action_lock(ctx).await {
            Ok(g) => g,
            Err(blocked) => return blocked,
        };
        let (baseline, _) = self.0.preflight_baseline(&ctx.session, "computer__type", &args);
        let text = args.get("text").and_then(|v| v.as_str()).unwrap_or("");
        if let Err(e) = validate_type_text(text) {
            return ToolOutput::error(e.to_string());
        }
        let ref_id = match optional_ref_arg(&args) {
            Ok(r) => r,
            Err(e) => return ToolOutput::error(e),
        };
        let clear = match args.get("clear") {
            None | Some(Value::Null) => false,
            Some(v) => match v.as_bool() {
                Some(b) => b,
                None => return ToolOutput::error("`clear` must be a boolean."),
            },
        };
        let trailing_key = match parse_type_key(&args) {
            Ok(k) => k,
            Err(e) => return ToolOutput::error(e),
        };

        let before_state = match self.0.backend().desktop_state().await {
            Ok(st) => st,
            Err(e) => {
                return ToolOutput::error(format!(
                    "Could not verify active window before typing: {e:#}"
                ));
            }
        };
        if let Some(blocked) = self.0.check_mutating_gate(ctx) {
            return blocked;
        }
        if let Some(refused) = self.0.check_own_active_window(&before_state) {
            return refused;
        }

        let resolved_ref = if let Some(id) = ref_id {
            if let Err(why) = verify_ref_preflight(&baseline, &before_state) {
                return ToolOutput::error(why);
            }
            let (min_x, min_y, _, _) = desktop_bounds(&before_state.monitors);
            match self.0.resolve_ref(&ctx.session, id, &before_state) {
                Ok((pt, el, _mon)) => Some((pt, (min_x, min_y), el)),
                Err(e) => return ToolOutput::error(e.to_string()),
            }
        } else {
            if let Err(why) = verify_keyboard_preflight(&baseline, &before_state) {
                return ToolOutput::error(why);
            }
            None
        };

        if let Err(why) = verify_live_terminal_guard(&baseline, &before_state, Some(text)) {
            return ToolOutput::error(why);
        }

        if let Some((pt, origin, _)) = resolved_ref.as_ref() {
            let lx = origin.0 + pt.x as f64;
            let ly = origin.1 + pt.y as f64;
            if let Some(refused) = self.0.check_own_pointer_targets(&[(lx, ly)], &before_state) {
                return refused;
            }
            if let Some(refused) = self.0.check_own_overlay_targets(&[(lx, ly)]).await {
                return refused;
            }
        }

        if self.0.dry_run() {
            let mut steps = Vec::new();
            if let Some((_, _, ref el)) = resolved_ref {
                steps.push(format!("click ref#{}", el.r#ref));
            }
            if clear {
                steps.push("clear (ctrl+a, BackSpace)".into());
            }
            steps.push(format!("type {} character(s)", text.chars().count()));
            if let Some(ref k) = trailing_key {
                steps.push(format!("press {}", k.canonical));
            }
            return ToolOutput::ok(format!(
                "[dry_run] Would {}{}.",
                steps.join(", "),
                self.0.window_suffix_in_session(&ctx.session)
            ));
        }

        self.0.clear_retained_frames();
        let interference = self.0.enter_pointer_interference_scope();
        let stop = self.0.stop_token(ctx);
        if let Some((pt, origin, el)) = resolved_ref {
            let lx = origin.0 + pt.x as f64;
            let ly = origin.1 + pt.y as f64;
            let prev = self.0.overlay_trail_origin().await;
            let app = ComputerHost::active_app_name(&before_state);
            let _acting = ActingGuard::enter(
                self.0.overlay_sink(),
                lx,
                ly,
                prev.map(|p| p.0),
                prev.map(|p| p.1),
                if el.label.is_empty() {
                    format!("Focus ref#{}", el.r#ref)
                } else {
                    format!("Focus {:?}", el.label)
                },
                app,
            );
            if let Err(e) = self
                .0
                .backend()
                .pointer_click(pt, origin, MouseButton::Left, false, stop.clone())
                .await
            {
                return ToolOutput::error(format!("Focus click for typing failed: {e:#}"));
            }
            self.0.record_overlay_pos(lx, ly);
        } else {
            // Clear any Show-Me markers the moment typing begins without a pointer click.
            self.0.overlay_sink().emit(OverlaySignal::Clear);
        }

        // Re-baseline interference detection to the current live cursor before typing so
        // pre-action mouse movement never trips, while mouse movement during typing still aborts.
        interference.rebaseline(self.0.sample_cursor_async().await);

        if clear {
            let select_all = match parse_key_combo("ctrl+a") {
                Ok(c) => c,
                Err(e) => return ToolOutput::error(e.to_string()),
            };
            let backspace = match parse_key_combo("BackSpace") {
                Ok(c) => c,
                Err(e) => return ToolOutput::error(e.to_string()),
            };
            if let Err(e) = self.0.backend().send_key(&select_all, stop.clone()).await {
                return ToolOutput::error(format!("Clear (ctrl+a) failed: {e:#}"));
            }
            if let Err(e) = self.0.backend().send_key(&backspace, stop.clone()).await {
                return ToolOutput::error(format!("Clear (BackSpace) failed: {e:#}"));
            }
        }

        if let Err(e) = self.0.backend().send_text(text, stop.clone()).await {
            return ToolOutput::error(format!("Typing failed: {e:#}"));
        }

        if let Some(ref combo) = trailing_key
            && let Err(e) = self.0.backend().send_key(combo, stop).await
        {
            return ToolOutput::error(format!("Trailing key {} failed: {e:#}", combo.canonical));
        }

        let delta = self
            .0
            .post_action_delta(&ctx.session, before_state.active_window.as_ref())
            .await;
        let key_note = trailing_key
            .as_ref()
            .map(|k| format!(" and pressed {}", k.canonical))
            .unwrap_or_default();
        ToolOutput::ok(format!(
            "Typed {} character(s){key_note}{}.{delta}",
            text.chars().count(),
            self.0.window_suffix_in_session(&ctx.session)
        ))
    }
}

// ---------------------------------------------------------------------------
// 11. computer__key
// ---------------------------------------------------------------------------

struct KeyTool(ComputerHost);

impl KeyTool {
    fn classify(&self, args: &Value, session: Option<&str>) -> RiskDecision {
        let raw = args.get("combo").and_then(|v| v.as_str()).unwrap_or("");
        match parse_key_combo(raw) {
            Ok(combo) => {
                let obs = session.and_then(|s| self.0.session_observation(s));
                let active = obs.as_ref().and_then(|o| o.active_window.as_ref());
                let is_terminal = active.is_some_and(|w| w.is_terminal());
                let summary = format!(
                    "computer key {}{}",
                    combo.canonical,
                    ComputerHost::window_suffix_from_obs(obs.as_ref())
                );
                if let Some(s) = session {
                    let pin = PendingPin::from_observation(
                        "computer__key",
                        args.clone(),
                        obs.as_ref(),
                        None,
                        is_terminal,
                        self.0.next_seq(),
                    );
                    self.0.record_pending_pin(s, pin);
                }
                if is_terminal {
                    RiskDecision::ask_always(
                        summary,
                        "sends a key combination to a terminal window (always asks for explicit approval)",
                    )
                } else if active.is_none() {
                    RiskDecision::ask_always(
                        summary,
                        "sends a key combination to an unverified desktop window (always asks for explicit approval)",
                    )
                } else {
                    RiskDecision::ask(
                        summary,
                        "sends a key combination to the currently focused desktop window",
                    )
                }
            }
            Err(e) => {
                if let Some(s) = session {
                    self.0.clear_pending_pin(s);
                }
                RiskDecision::deny(format!("computer key {raw}"), e.to_string())
            }
        }
    }
}

#[async_trait]
impl Tool for KeyTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "computer__key".into(),
            description: "Send a validated key or modifier combo to the focused window (e.g. Return, Escape, ctrl+l, alt+Tab).".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "combo": { "type": "string", "description": "Key or modifier+key combo, e.g. Return, ctrl+c, ctrl+shift+t." }
                },
                "required": ["combo"],
                "additionalProperties": false
            }),
        }
    }

    fn risk(&self, args: &Value) -> RiskDecision {
        self.classify(args, None)
    }

    fn risk_in_session(&self, args: &Value, session: &str) -> RiskDecision {
        self.classify(args, Some(session))
    }

    async fn call(&self, args: Value, ctx: &ToolCtx) -> ToolOutput {
        let _action_guard = match self.0.acquire_action_lock(ctx).await {
            Ok(g) => g,
            Err(blocked) => return blocked,
        };
        let (baseline, _) = self.0.preflight_baseline(&ctx.session, "computer__key", &args);
        let raw = args.get("combo").and_then(|v| v.as_str()).unwrap_or("");
        let combo = match parse_key_combo(raw) {
            Ok(c) => c,
            Err(e) => return ToolOutput::error(e.to_string()),
        };
        let before_state = match self.0.backend().desktop_state().await {
            Ok(st) => st,
            Err(e) => {
                return ToolOutput::error(format!(
                    "Could not verify active window before sending key combo: {e:#}"
                ));
            }
        };
        if let Some(blocked) = self.0.check_mutating_gate(ctx) {
            return blocked;
        }
        if let Some(refused) = self.0.check_own_active_window(&before_state) {
            return refused;
        }
        if let Err(why) = verify_keyboard_preflight(&baseline, &before_state) {
            return ToolOutput::error(why);
        }
        if let Err(why) = verify_live_terminal_guard(&baseline, &before_state, None) {
            return ToolOutput::error(why);
        }
        if self.0.dry_run() {
            return ToolOutput::ok(format!(
                "[dry_run] Would press {}{}.",
                combo.canonical,
                self.0.window_suffix_in_session(&ctx.session)
            ));
        }
        // Clear any Show-Me markers the moment a keystroke action begins, and re-baseline
        // interference detection to the current live cursor so pre-action mouse movement never trips.
        self.0.clear_retained_frames();
        self.0.overlay_sink().emit(OverlaySignal::Clear);
        let _interference = self.0.enter_keyboard_interference_scope().await;
        let stop = self.0.stop_token(ctx);
        if let Err(e) = self.0.backend().send_key(&combo, stop).await {
            return ToolOutput::error(format!("Key press failed: {e:#}"));
        }
        drop(_interference);
        let delta = self
            .0
            .post_action_delta(&ctx.session, before_state.active_window.as_ref())
            .await;
        ToolOutput::ok(format!(
            "Pressed {}{}.{delta}",
            combo.canonical,
            self.0.window_suffix_in_session(&ctx.session)
        ))
    }
}

// ---------------------------------------------------------------------------
// 12. computer__wait
// ---------------------------------------------------------------------------

const WAIT_POLL_INTERVAL: Duration = Duration::from_millis(100);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WaitCondition {
    WindowChange,
    WindowFocus,
}

impl WaitCondition {
    fn as_str(self) -> &'static str {
        match self {
            Self::WindowChange => "window_change",
            Self::WindowFocus => "window_focus",
        }
    }
}

struct WaitArgs {
    seconds: f64,
    until: Option<WaitCondition>,
    match_class: Option<String>,
    match_title: Option<String>,
}

impl WaitArgs {
    fn condition_summary(&self) -> String {
        let Some(until) = self.until else {
            return String::new();
        };
        let mut parts = vec![until.as_str().to_string()];
        if let Some(ref c) = self.match_class {
            parts.push(format!("class~={c:?}"));
        }
        if let Some(ref t) = self.match_title {
            parts.push(format!("title~={t:?}"));
        }
        parts.join(", ")
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct WindowFingerprint {
    address: String,
    class: String,
    title: String,
}

impl WindowFingerprint {
    fn from_window(w: &WindowInfo) -> Self {
        Self {
            address: w.address.to_ascii_lowercase(),
            class: w.class.to_ascii_lowercase(),
            title: w.title.clone(),
        }
    }

    fn from_observed(w: &ObservedWindow) -> Self {
        Self {
            address: w.address.to_ascii_lowercase(),
            class: w.class.to_ascii_lowercase(),
            title: w.title.clone(),
        }
    }
}

fn matches_window_filters(
    win: Option<&WindowInfo>,
    match_class: Option<&str>,
    match_title: Option<&str>,
) -> bool {
    if match_class.is_none() && match_title.is_none() {
        return true;
    }
    let Some(w) = win else {
        return false;
    };
    if let Some(c) = match_class
        && !w.class.to_lowercase().contains(&c.to_lowercase())
    {
        return false;
    }
    if let Some(t) = match_title
        && !w.title.to_lowercase().contains(&t.to_lowercase())
    {
        return false;
    }
    true
}

struct WaitTool(ComputerHost);

fn wait_seconds_arg(args: &Value) -> std::result::Result<f64, String> {
    let val = match args.get("seconds") {
        None | Some(Value::Null) => 2.0,
        Some(v) => v.as_f64().ok_or_else(|| "`seconds` must be a number between 0.1 and 30.".to_string())?,
    };
    if !val.is_finite() || !(0.1..=30.0).contains(&val) {
        return Err("`seconds` must be between 0.1 and 30.".into());
    }
    Ok(val)
}

fn parse_wait_args(args: &Value) -> std::result::Result<WaitArgs, String> {
    let seconds = wait_seconds_arg(args)?;
    let until = match optional_nonempty_str(args, "until")? {
        None => None,
        Some("window_change") => Some(WaitCondition::WindowChange),
        Some("window_focus") => Some(WaitCondition::WindowFocus),
        Some(other) => {
            return Err(format!(
                "Invalid `until` {other:?}: expected \"window_change\" or \"window_focus\"."
            ));
        }
    };
    let match_class = optional_nonempty_str(args, "match_class")?.map(str::to_string);
    let match_title = optional_nonempty_str(args, "match_title")?.map(str::to_string);

    if until.is_none() && (match_class.is_some() || match_title.is_some()) {
        return Err(
            "`match_class` and `match_title` require `until` (\"window_change\" or \"window_focus\")."
                .into(),
        );
    }
    if until == Some(WaitCondition::WindowFocus) && match_class.is_none() && match_title.is_none() {
        return Err("`until: \"window_focus\"` requires `match_class` or `match_title`.".into());
    }

    Ok(WaitArgs { seconds, until, match_class, match_title })
}

#[async_trait]
impl Tool for WaitTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "computer__wait".into(),
            description: "Wait (0.1 to 30 seconds, default 2) for a page or app to finish loading, or poll until a window condition holds (`until: \"window_change\" | \"window_focus\"`, optionally filtered by `match_class` / `match_title`) and return early. Read-only and never asks for approval.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "seconds": { "type": "number", "description": "Fixed sleep duration, or maximum seconds to wait when `until` is set (0.1 to 30, default 2)." },
                    "until": {
                        "type": "string",
                        "enum": ["window_change", "window_focus"],
                        "description": "Optional early-return condition: \"window_change\" returns when the active window (address, class, or title) changes; \"window_focus\" returns when the active window matches `match_class` and/or `match_title`."
                    },
                    "match_class": { "type": "string", "description": "Optional case-insensitive substring that the active window class must contain (used with `until`)." },
                    "match_title": { "type": "string", "description": "Optional case-insensitive substring that the active window title must contain (used with `until`)." }
                },
                "additionalProperties": false
            }),
        }
    }

    fn risk(&self, args: &Value) -> RiskDecision {
        let secs = wait_seconds_arg(args).unwrap_or(2.0);
        if let Ok(Some(until)) = optional_nonempty_str(args, "until") {
            return RiskDecision::read_only(format!("computer wait (up to {secs:.1}s, {until})"));
        }
        RiskDecision::read_only(format!("computer wait ({secs:.1}s)"))
    }

    fn returns_untrusted(&self) -> Option<bool> {
        Some(false)
    }

    async fn call(&self, args: Value, ctx: &ToolCtx) -> ToolOutput {
        if ctx.cancel.is_cancelled() {
            return ToolOutput::error("Cancelled.");
        }
        let parsed = match parse_wait_args(&args) {
            Ok(a) => a,
            Err(e) => return ToolOutput::error(e),
        };
        let secs = parsed.seconds;

        let Some(cond) = parsed.until else {
            if self.0.dry_run() {
                return ToolOutput::ok(format!("[dry_run] Would wait {secs:.1}s."));
            }
            return tokio::select! {
                _ = ctx.cancel.cancelled() => ToolOutput::error("Cancelled."),
                _ = tokio::time::sleep(Duration::from_secs_f64(secs)) => {
                    self.0.invalidate_retained_frame(&ctx.session);
                    ToolOutput::ok(format!("Waited {secs:.1}s."))
                }
            };
        };

        let cond_desc = parsed.condition_summary();
        if self.0.dry_run() {
            return ToolOutput::ok(format!(
                "[dry_run] Would wait up to {secs:.1}s until {cond_desc}."
            ));
        }

        let started = Instant::now();
        let deadline = started + Duration::from_secs_f64(secs);
        let mut baseline: Option<Option<WindowFingerprint>> = self
            .0
            .session_observation(&ctx.session)
            .map(|o| o.active_window.as_ref().map(WindowFingerprint::from_observed));

        loop {
            let notified = self.0.inner.pause_notify.notified();
            tokio::pin!(notified);
            if ctx.cancel.is_cancelled() {
                return ToolOutput::error("Cancelled.");
            }
            if let Some(paused) = self.0.paused_error() {
                return paused;
            }

            let state = tokio::select! {
                biased;
                _ = ctx.cancel.cancelled() => return ToolOutput::error("Cancelled."),
                _ = &mut notified => {
                    if let Some(paused) = self.0.paused_error() {
                        return paused;
                    }
                    continue;
                }
                res = self.0.backend().desktop_state() => match res {
                    Ok(s) => s,
                    Err(e) => return ToolOutput::error(format!("Could not read desktop state: {e:#}")),
                }
            };

            let live_fp = state.active_window.as_ref().map(WindowFingerprint::from_window);
            if baseline.is_none() {
                baseline = Some(live_fp.clone());
            }

            let matched = match cond {
                WaitCondition::WindowChange => {
                    let changed = baseline.as_ref().is_some_and(|b| b != &live_fp);
                    changed
                        && matches_window_filters(
                            state.active_window.as_ref(),
                            parsed.match_class.as_deref(),
                            parsed.match_title.as_deref(),
                        )
                }
                WaitCondition::WindowFocus => matches_window_filters(
                    state.active_window.as_ref(),
                    parsed.match_class.as_deref(),
                    parsed.match_title.as_deref(),
                ),
            };

            let baseline_addr = baseline
                .as_ref()
                .and_then(|opt| opt.as_ref())
                .map(|fp| fp.address.as_str());
            let live_addr = state.active_window.as_ref().map(|w| w.address.as_str());
            let focus_changed = active_address_changed(baseline_addr, live_addr);

            if matched {
                self.0.invalidate_retained_frame(&ctx.session);
                self.0.record_observation(&ctx.session, &state);
                let delta = format_active_window_delta(state.active_window.as_ref(), focus_changed);
                return ToolOutput::untrusted(format!(
                    "Condition met ({cond_desc}) after {:.2}s.{delta}",
                    started.elapsed().as_secs_f64()
                ));
            }

            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                self.0.invalidate_retained_frame(&ctx.session);
                self.0.record_observation(&ctx.session, &state);
                let delta = format_active_window_delta(state.active_window.as_ref(), focus_changed);
                return ToolOutput::untrusted(format!(
                    "Timed out after {:.1}s waiting for {cond_desc}.{delta}",
                    started.elapsed().as_secs_f64()
                ));
            }

            let sleep_for = WAIT_POLL_INTERVAL.min(remaining);
            let notified_sleep = self.0.inner.pause_notify.notified();
            tokio::pin!(notified_sleep);
            if ctx.cancel.is_cancelled() {
                return ToolOutput::error("Cancelled.");
            }
            if let Some(paused) = self.0.paused_error() {
                return paused;
            }
            tokio::select! {
                biased;
                _ = ctx.cancel.cancelled() => return ToolOutput::error("Cancelled."),
                _ = &mut notified_sleep => {
                    if let Some(paused) = self.0.paused_error() {
                        return paused;
                    }
                }
                _ = tokio::time::sleep(sleep_for) => {}
            }
        }
    }
}

// ---------------------------------------------------------------------------
// 13. computer__annotate (Constrained "Show Me" numbered markers)
// ---------------------------------------------------------------------------

const MAX_ANNOTATE_MARKERS: usize = 6;
const MIN_MARKER_EXTENT: f64 = 10.0;
const MAX_MARKER_EXTENT: f64 = 400.0;
const DEFAULT_ANNOTATE_DURATION_SECS: u64 = 25;
const MIN_ANNOTATE_DURATION_SECS: u64 = 5;
const MAX_ANNOTATE_DURATION_SECS: u64 = 30;

fn optional_marker_extent(args: &Value, key: &str) -> std::result::Result<Option<f64>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => {
            let val = v.as_f64().ok_or_else(|| {
                format!(
                    "`{key}` must be a number between {MIN_MARKER_EXTENT:.0} and {MAX_MARKER_EXTENT:.0} normalized units."
                )
            })?;
            if !val.is_finite() || !(MIN_MARKER_EXTENT..=MAX_MARKER_EXTENT).contains(&val) {
                return Err(format!(
                    "`{key}` must be between {MIN_MARKER_EXTENT:.0} and {MAX_MARKER_EXTENT:.0} normalized units (oversized boxes are rejected)."
                ));
            }
            Ok(Some(val))
        }
    }
}

fn annotate_duration_secs(args: &Value) -> std::result::Result<u64, String> {
    match args.get("duration_secs") {
        None | Some(Value::Null) => Ok(DEFAULT_ANNOTATE_DURATION_SECS),
        Some(v) => {
            if let Some(n) = v.as_u64() {
                Ok(n.clamp(MIN_ANNOTATE_DURATION_SECS, MAX_ANNOTATE_DURATION_SECS))
            } else if let Some(n) = v.as_i64() {
                Ok(n.clamp(MIN_ANNOTATE_DURATION_SECS as i64, MAX_ANNOTATE_DURATION_SECS as i64) as u64)
            } else if let Some(f) = v.as_f64() && f.is_finite() {
                Ok(f.round().clamp(MIN_ANNOTATE_DURATION_SECS as f64, MAX_ANNOTATE_DURATION_SECS as f64) as u64)
            } else {
                Err(format!(
                    "`duration_secs` must be a number between {MIN_ANNOTATE_DURATION_SECS} and {MAX_ANNOTATE_DURATION_SECS}."
                ))
            }
        }
    }
}

struct AnnotateTool(ComputerHost);

#[async_trait]
impl Tool for AnnotateTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "computer__annotate".into(),
            description: "Highlight 1 to 6 on-screen targets with numbered rings (1..6) to guide the user without sending OS input, or pass `clear: true` to dismiss markers. Markers show numbers only (no text, HTML, or custom colors); explain each numbered step in your plain chat reply.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "clear": {
                        "type": "boolean",
                        "description": "If true, clear all active on-screen Show-Me markers."
                    },
                    "targets": {
                        "type": "array",
                        "minItems": 1,
                        "maxItems": MAX_ANNOTATE_MARKERS,
                        "description": "1 to 6 targets to highlight with numbered rings (1..6). Explain each numbered step in your plain chat reply.",
                        "items": {
                            "type": "object",
                            "properties": {
                                "ref": {
                                    "type": "integer",
                                    "minimum": 1,
                                    "description": "Element ref from computer__snapshot (resolves center and bounding box)."
                                },
                                "x": {
                                    "type": "number",
                                    "minimum": 0,
                                    "maximum": 1000,
                                    "description": "Horizontal coordinate in normalized 0..1000 monitor units."
                                },
                                "y": {
                                    "type": "number",
                                    "minimum": 0,
                                    "maximum": 1000,
                                    "description": "Vertical coordinate in normalized 0..1000 monitor units."
                                },
                                "width": {
                                    "type": "number",
                                    "minimum": 10,
                                    "maximum": 400,
                                    "description": "Optional bounding box width in 10..400 normalized units."
                                },
                                "height": {
                                    "type": "number",
                                    "minimum": 10,
                                    "maximum": 400,
                                    "description": "Optional bounding box height in 10..400 normalized units."
                                },
                                "monitor": {
                                    "type": "string",
                                    "description": "Optional monitor name."
                                }
                            },
                            "additionalProperties": false
                        }
                    },
                    "monitor": {
                        "type": "string",
                        "description": "Optional monitor name for all coordinate targets."
                    },
                    "duration_secs": {
                        "type": "integer",
                        "minimum": MIN_ANNOTATE_DURATION_SECS,
                        "maximum": MAX_ANNOTATE_DURATION_SECS,
                        "description": "Auto-clear timeout in seconds (clamped to 5..30, default 25)."
                    }
                },
                "additionalProperties": false
            }),
        }
    }

    fn risk(&self, args: &Value) -> RiskDecision {
        if args.get("clear").and_then(|v| v.as_bool()).unwrap_or(false) {
            return RiskDecision::read_only("computer annotate (clear)");
        }
        let count = args
            .get("targets")
            .and_then(|v| v.as_array())
            .map(|a| a.len())
            .unwrap_or(0);
        RiskDecision::read_only(format!(
            "computer annotate ({count} marker{})",
            if count == 1 { "" } else { "s" }
        ))
    }

    fn returns_untrusted(&self) -> Option<bool> {
        Some(false)
    }

    async fn call(&self, args: Value, ctx: &ToolCtx) -> ToolOutput {
        if ctx.cancel.is_cancelled() {
            return ToolOutput::error("Cancelled.");
        }

        let clear = match args.get("clear") {
            None | Some(Value::Null) => false,
            Some(v) => match v.as_bool() {
                Some(b) => b,
                None => return ToolOutput::error("`clear` must be a boolean."),
            },
        };
        if clear {
            self.0.overlay_sink().emit(OverlaySignal::Clear);
            return ToolOutput::ok("Cleared on-screen markers.");
        }

        let duration_secs = match annotate_duration_secs(&args) {
            Ok(d) => d,
            Err(e) => return ToolOutput::error(e),
        };

        let Some(raw_targets) = args.get("targets").and_then(|v| v.as_array()) else {
            return ToolOutput::error(
                "Missing `targets` array (1 to 6 markers) or set `clear: true`.",
            );
        };
        if raw_targets.is_empty() {
            return ToolOutput::error("`targets` must contain between 1 and 6 markers.");
        }
        if raw_targets.len() > MAX_ANNOTATE_MARKERS {
            return ToolOutput::error(format!(
                "`targets` cannot contain more than {MAX_ANNOTATE_MARKERS} markers (got {}).",
                raw_targets.len()
            ));
        }

        // Only query desktop_state when at least one target uses an accessibility `ref`.
        let mut cached_state: Option<DesktopState> = None;
        let mut markers = Vec::with_capacity(raw_targets.len());

        for (idx, item) in raw_targets.iter().enumerate() {
            let number = (idx + 1) as u32;
            if !item.is_object() {
                return ToolOutput::error(format!(
                    "Target #{number} must be an object with `ref` or `x` and `y`."
                ));
            }
            // Anti-spoofing: strictly extract only `ref` or normalized `x`, `y`, `width`, `height`.
            // Any arbitrary text, HTML, or color styling fields are ignored.
            let ref_id = match optional_ref_arg(item) {
                Ok(r) => r,
                Err(e) => return ToolOutput::error(format!("Target #{number}: {e}")),
            };
            if let Some(id) = ref_id {
                if cached_state.is_none() {
                    match self.0.backend().desktop_state().await {
                        Ok(st) => {
                            cached_state = Some(st);
                        }
                        Err(e) => {
                            return ToolOutput::error(format!(
                                "Could not read desktop geometry to resolve ref#{id}: {e:#}"
                            ));
                        }
                    }
                }
                let Some(state) = cached_state.as_ref() else {
                    return ToolOutput::error("Could not read desktop geometry.");
                };
                match self.0.resolve_ref_normalized(&ctx.session, id, state) {
                    Ok((x, y, w, h, mon_name, _el)) => {
                        markers.push(OverlayMarkerSpec {
                            index: number,
                            x,
                            y,
                            width: Some(w),
                            height: Some(h),
                            monitor: Some(mon_name),
                        });
                    }
                    Err(e) => return ToolOutput::error(format!("Target #{number}: {e}")),
                }
            } else {
                let x = match coord_arg(item, "x") {
                    Ok(v) => v,
                    Err(e) => return ToolOutput::error(format!("Target #{number}: {e}")),
                };
                let y = match coord_arg(item, "y") {
                    Ok(v) => v,
                    Err(e) => return ToolOutput::error(format!("Target #{number}: {e}")),
                };
                let width = match optional_marker_extent(item, "width") {
                    Ok(v) => v,
                    Err(e) => return ToolOutput::error(format!("Target #{number}: {e}")),
                };
                let height = match optional_marker_extent(item, "height") {
                    Ok(v) => v,
                    Err(e) => return ToolOutput::error(format!("Target #{number}: {e}")),
                };
                let mon = monitor_arg(item)
                    .or_else(|| monitor_arg(&args))
                    .map(str::to_string);
                markers.push(OverlayMarkerSpec {
                    index: number,
                    x,
                    y,
                    width,
                    height,
                    monitor: mon,
                });
            }
        }

        let top_monitor = monitor_arg(&args)
            .map(str::to_string)
            .or_else(|| {
                let first = markers.first().and_then(|m| m.monitor.as_ref())?;
                if markers.iter().all(|m| m.monitor.as_ref() == Some(first)) {
                    Some(first.clone())
                } else {
                    None
                }
            });

        let count = markers.len();
        self.0.overlay_sink().emit(OverlaySignal::ShowMe {
            markers,
            label: None,
            clear_after_secs: duration_secs,
            monitor: top_monitor,
        });

        let range_note = if count == 1 {
            "marker #1".to_string()
        } else {
            format!("markers #1..#{count}")
        };
        ToolOutput::ok(format!(
            "Displayed {count} numbered on-screen {range_note} for {duration_secs}s. Explain each numbered step in your plain chat reply (markers show numbers only, never text)."
        ))
    }
}
