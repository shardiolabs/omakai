//! Pure-Rust Wayland wire client for `zwlr_virtual_pointer_v1`.
//!
//! Connects directly to the compositor socket (`$XDG_RUNTIME_DIR/$WAYLAND_DISPLAY`)
//! without root privileges, `/dev/uinput`, or external C libraries.

use anyhow::{Context, Result, bail};
use omakai_core::CancellationToken;
use omakai_core::config::PointerSpeed;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use tokio::sync::Notify;

/// Maximum blocking sleep slice so cooperative pause/cancel always reacts in `< 20 ms`.
const MAX_SLEEP_SLICE: Duration = Duration::from_millis(10);

/// Logical-pixel displacement threshold beyond which external mouse motion triggers pause.
pub const INTERFERENCE_THRESHOLD_PX: f64 = 18.0;

/// Exact user-facing error returned when physical pointer interference pauses desktop control.
pub const INTERFERENCE_ERROR_MSG: &str =
    "Desktop control paused: pointer moved externally. Wait for the user to resume desktop control.";

/// Fast synchronous cursor sampler returning logical compositor `(x, y)` coordinates.
pub type CursorSampler = Arc<dyn Fn() -> Option<(f64, f64)> + Send + Sync>;

/// Best-effort physical mouse interference detector.
///
/// Tracks the last virtual cursor position sent by Omakai (in logical desktop coordinates)
/// and samples the live compositor cursor before pointer and keyboard steps. If the live
/// cursor drifted more than `18.0` logical pixels away, it triggers `on_interference`
/// (pausing `ComputerHost`) and returns [`INTERFERENCE_ERROR_MSG`].
#[derive(Clone)]
pub struct InterferenceGuard {
    sampler: CursorSampler,
    last_virtual: Arc<Mutex<Option<(f64, f64)>>>,
    triggered: Arc<AtomicBool>,
    on_interference: Arc<dyn Fn() + Send + Sync>,
    threshold_px: f64,
}

impl InterferenceGuard {
    pub fn new(sampler: CursorSampler, on_interference: Arc<dyn Fn() + Send + Sync>) -> Self {
        Self::with_shared_state(
            sampler,
            Arc::new(Mutex::new(None)),
            Arc::new(AtomicBool::new(false)),
            on_interference,
        )
    }

    pub fn with_shared_state(
        sampler: CursorSampler,
        last_virtual: Arc<Mutex<Option<(f64, f64)>>>,
        triggered: Arc<AtomicBool>,
        on_interference: Arc<dyn Fn() + Send + Sync>,
    ) -> Self {
        Self {
            sampler,
            last_virtual,
            triggered,
            on_interference,
            threshold_px: INTERFERENCE_THRESHOLD_PX,
        }
    }

    /// Record the last virtual cursor position sent by Omakai in logical desktop coordinates.
    pub fn record_virtual(&self, x: f64, y: f64) {
        if x.is_finite()
            && y.is_finite()
            && let Ok(mut guard) = self.last_virtual.lock()
        {
            *guard = Some((x, y));
        }
    }

    /// Record an [`AbsPoint`] converted back to logical compositor coordinates using `origin`.
    pub fn record_abs(&self, pt: AbsPoint, origin: (f64, f64)) {
        self.record_virtual(origin.0 + pt.x as f64, origin.1 + pt.y as f64);
    }

    /// Return the last recorded virtual cursor position in logical coordinates, if any.
    pub fn last_virtual(&self) -> Option<(f64, f64)> {
        self.last_virtual.lock().ok().and_then(|g| *g)
    }

    /// True if interference has already tripped this guard.
    pub fn was_triggered(&self) -> bool {
        self.triggered.load(Ordering::SeqCst)
    }

    /// Sample the live cursor and abort + pause if it moved beyond `threshold_px`.
    pub fn check(&self) -> Result<()> {
        if self.was_triggered() {
            bail!("{INTERFERENCE_ERROR_MSG}");
        }
        let Some((vx, vy)) = self.last_virtual() else {
            return Ok(());
        };
        let Some((lx, ly)) = (self.sampler)() else {
            return Ok(());
        };
        if !lx.is_finite() || !ly.is_finite() {
            return Ok(());
        }
        if (lx - vx).hypot(ly - vy) > self.threshold_px {
            self.triggered.store(true, Ordering::SeqCst);
            (self.on_interference)();
            bail!("{INTERFERENCE_ERROR_MSG}");
        }
        Ok(())
    }
}

/// Cooperative cancellation signal checked before every pointer/keyboard step and during sleeps.
/// Combines an optional shared pause flag (`ComputerHost::paused`), its async notifier,
/// an optional turn [`CancellationToken`], and an optional [`InterferenceGuard`].
#[derive(Clone, Default)]
pub struct StopToken {
    paused: Option<Arc<AtomicBool>>,
    pause_notify: Option<Arc<Notify>>,
    cancel: Option<CancellationToken>,
    interference: Option<InterferenceGuard>,
}

impl StopToken {
    /// A stop token that never stops (used for direct human-initiated live-desktop takeover input).
    pub fn never() -> Self {
        Self { paused: None, pause_notify: None, cancel: None, interference: None }
    }

    /// Combine a shared pause flag + notifier with a turn cancellation token.
    pub fn new(paused: Arc<AtomicBool>, pause_notify: Arc<Notify>, cancel: CancellationToken) -> Self {
        Self {
            paused: Some(paused),
            pause_notify: Some(pause_notify),
            cancel: Some(cancel),
            interference: None,
        }
    }

    /// Attach a physical mouse [`InterferenceGuard`] checked before pointer/keyboard steps.
    pub fn with_interference(mut self, guard: InterferenceGuard) -> Self {
        self.interference = Some(guard);
        self
    }

    /// Record a virtual pointer position sent by Omakai so subsequent checks compare against it.
    pub fn record_virtual_abs(&self, pt: AbsPoint, origin: (f64, f64)) {
        if let Some(ref guard) = self.interference {
            guard.record_abs(pt, origin);
        }
    }

    /// Stop when an external `AtomicBool` becomes `true`.
    pub fn from_atomic(paused: Arc<AtomicBool>) -> Self {
        Self { paused: Some(paused), pause_notify: None, cancel: None, interference: None }
    }

    /// Stop when a [`CancellationToken`] is cancelled.
    pub fn from_cancel(cancel: CancellationToken) -> Self {
        Self { paused: None, pause_notify: None, cancel: Some(cancel), interference: None }
    }

    pub fn is_paused(&self) -> bool {
        self.paused.as_ref().is_some_and(|p| p.load(Ordering::SeqCst))
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancel.as_ref().is_some_and(|c| c.is_cancelled())
    }

    pub fn is_stopped(&self) -> bool {
        self.is_paused()
            || self.is_cancelled()
            || self.interference.as_ref().is_some_and(InterferenceGuard::was_triggered)
    }

    /// Return an error immediately if paused, cancelled, or external mouse interference occurred.
    pub fn check(&self) -> Result<()> {
        if let Some(ref guard) = self.interference
            && guard.was_triggered()
        {
            bail!("{INTERFERENCE_ERROR_MSG}");
        }
        if self.is_paused() {
            bail!("Desktop control was paused by the user.");
        }
        if self.is_cancelled() {
            bail!("Desktop action was cancelled.");
        }
        if let Some(ref guard) = self.interference {
            guard.check()?;
        }
        Ok(())
    }

    /// Async counterpart to [`Self::check`]: checks pause/cancel immediately and, when an
    /// [`InterferenceGuard`] is attached, runs the blocking cursor sampler via
    /// `tokio::task::spawn_blocking` instead of blocking a Tokio worker thread.
    pub async fn check_async(&self) -> Result<()> {
        if let Some(ref guard) = self.interference
            && guard.was_triggered()
        {
            bail!("{INTERFERENCE_ERROR_MSG}");
        }
        if self.is_paused() {
            bail!("Desktop control was paused by the user.");
        }
        if self.is_cancelled() {
            bail!("Desktop action was cancelled.");
        }
        if let Some(guard) = self.interference.clone() {
            tokio::task::spawn_blocking(move || guard.check())
                .await
                .context("Interference check task panicked.")??;
        }
        Ok(())
    }

    /// Sleep on a blocking thread in slices of `<= 10 ms`, aborting promptly if stopped.
    pub fn sleep_blocking(&self, duration: Duration) -> Result<()> {
        self.check()?;
        if duration.is_zero() {
            return Ok(());
        }
        let deadline = Instant::now() + duration;
        loop {
            self.check()?;
            let now = Instant::now();
            if now >= deadline {
                return Ok(());
            }
            std::thread::sleep((deadline - now).min(MAX_SLEEP_SLICE));
        }
    }

    /// Asynchronously resolve as soon as this token becomes paused or cancelled.
    pub async fn wait_stopped(&self) {
        if self.is_stopped() {
            return;
        }
        let cancel_fut = async {
            match &self.cancel {
                Some(tok) => tok.cancelled().await,
                None => std::future::pending::<()>().await,
            }
        };
        let pause_fut = async {
            let Some(flag) = &self.paused else {
                std::future::pending::<()>().await;
                return;
            };
            if let Some(notify) = &self.pause_notify {
                loop {
                    let notified = notify.notified();
                    if flag.load(Ordering::SeqCst) {
                        return;
                    }
                    notified.await;
                }
            } else {
                loop {
                    if flag.load(Ordering::SeqCst) {
                        return;
                    }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            }
        };
        tokio::select! {
            _ = cancel_fut => {}
            _ = pause_fut => {}
        }
    }
}

static LAST_CURSOR: OnceLock<Mutex<Option<AbsPoint>>> = OnceLock::new();

fn last_cursor_lock() -> &'static Mutex<Option<AbsPoint>> {
    LAST_CURSOR.get_or_init(|| Mutex::new(None))
}

fn remember_cursor(pt: AbsPoint) {
    if let Ok(mut guard) = last_cursor_lock().lock() {
        *guard = Some(pt);
    }
}

fn cached_cursor(extent_x: u32, extent_y: u32) -> Option<AbsPoint> {
    let pt = last_cursor_lock().lock().ok().and_then(|g| *g)?;
    if pt.extent_x == extent_x && pt.extent_y == extent_y {
        Some(pt)
    } else {
        None
    }
}

/// One step along a pointer transition.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MotionStep {
    pub point: AbsPoint,
    pub delay: Duration,
}

/// Generate a pointer trajectory for `speed`.
///
/// Speed adjusts trajectory and timing only — callers still enforce cooperative
/// cancellation checks and guaranteed button cleanup in every mode.
pub fn pointer_path(from: AbsPoint, to: AbsPoint, speed: PointerSpeed) -> Vec<MotionStep> {
    match speed {
        PointerSpeed::Instant => vec![MotionStep { point: to, delay: Duration::ZERO }],
        PointerSpeed::Human => bezier_pointer_path(from, to, false),
        PointerSpeed::Fast => bezier_pointer_path(from, to, true),
    }
}

/// Generate a human-like curved cubic Bézier trajectory with a minimum-jerk velocity profile
/// (`s(t) = 10t³ - 15t⁴ + 6t⁵`) and Fitts's-law duration between `from` and `to`.
pub fn human_pointer_path(from: AbsPoint, to: AbsPoint) -> Vec<MotionStep> {
    bezier_pointer_path(from, to, false)
}

fn bezier_pointer_path(from: AbsPoint, to: AbsPoint, fast: bool) -> Vec<MotionStep> {
    let extent_x = to.extent_x.max(1);
    let extent_y = to.extent_y.max(1);
    let sx = from.x as f64;
    let sy = from.y as f64;
    let tx = to.x as f64;
    let ty = to.y as f64;
    let dx = tx - sx;
    let dy = ty - sy;
    let dist = dx.hypot(dy);

    if dist < 3.0 {
        return vec![MotionStep { point: to, delay: Duration::ZERO }];
    }

    let (total_ms, steps, step_delay) = if fast {
        let total = (45.0 + dist.sqrt() * 4.5).clamp(55.0, 180.0);
        let n = ((total / 12.0).round() as usize).clamp(5, 16);
        let delay = Duration::from_millis((total / (n as f64)).round().max(6.0) as u64);
        (total, n, delay)
    } else {
        let total = (150.0 + dist.sqrt() * 15.0).clamp(180.0, 620.0);
        let n = ((total / 14.0).round() as usize).clamp(12, 46);
        let delay = Duration::from_millis((total / (n as f64)).round().max(8.0) as u64);
        (total, n, delay)
    };
    let _ = total_ms;

    // Deterministic SplitMix64 seed from endpoints so each move has a natural asymmetric arc
    // while remaining reproducible in unit tests.
    let mut z = ((from.x as u64) << 48)
        ^ ((from.y as u64) << 32)
        ^ ((to.x as u64) << 16)
        ^ (to.y as u64)
        ^ 0x9e37_79b9_7f4a_7c15;
    let mut next_unit = || -> f64 {
        z = z.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut x = z;
        x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        x ^= x >> 31;
        ((x >> 11) as f64) / ((1u64 << 53) as f64)
    };

    let sign = if next_unit() >= 0.5 { 1.0 } else { -1.0 };
    let r1 = next_unit();
    let r2 = next_unit();

    let nx = -dy / dist;
    let ny = dx / dist;
    let bow_scale = if fast { 0.55 } else { 1.0 };
    let bow1 = (dist * (0.07 + 0.08 * r1)).min(95.0) * bow_scale * sign;
    let bow2 = (dist * (0.02 + 0.05 * r2)).min(45.0) * bow_scale * sign;

    let c1x = sx + dx * 0.28 + nx * bow1;
    let c1y = sy + dy * 0.28 + ny * bow1;
    let c2x = sx + dx * 0.72 + nx * bow2;
    let c2y = sy + dy * 0.72 + ny * bow2;

    let max_x = extent_x.saturating_sub(1) as f64;
    let max_y = extent_y.saturating_sub(1) as f64;
    let mut out = Vec::with_capacity(steps);

    for i in 1..=steps {
        if i == steps {
            out.push(MotionStep { point: to, delay: Duration::ZERO });
            break;
        }
        let t = (i as f64) / (steps as f64);
        let u = t * t * t * (10.0 + t * (-15.0 + 6.0 * t));
        let inv = 1.0 - u;
        let sway = if fast { 0.3 } else { 0.8 }
            * (t * std::f64::consts::TAU).sin()
            * (t * std::f64::consts::PI).sin();
        let px = inv * inv * inv * sx
            + 3.0 * inv * inv * u * c1x
            + 3.0 * inv * u * u * c2x
            + u * u * u * tx
            + nx * sway;
        let py = inv * inv * inv * sy
            + 3.0 * inv * inv * u * c1y
            + 3.0 * inv * u * u * c2y
            + u * u * u * ty
            + ny * sway;

        let x = px.round().clamp(0.0, max_x) as u32;
        let y = py.round().clamp(0.0, max_y) as u32;
        out.push(MotionStep {
            point: AbsPoint { x, y, extent_x, extent_y },
            delay: step_delay,
        });
    }

    out
}

/// Linux `input-event-codes.h` mouse button codes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MouseButton {
    Left,
    Right,
    Middle,
}

impl MouseButton {
    pub fn parse(raw: &str) -> Result<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "" | "left" | "primary" => Ok(Self::Left),
            "right" | "secondary" => Ok(Self::Right),
            "middle" => Ok(Self::Middle),
            other => bail!("Unsupported mouse button `{other}`. Use left, right, or middle."),
        }
    }

    pub fn code(self) -> u32 {
        match self {
            Self::Left => 0x110,
            Self::Right => 0x111,
            Self::Middle => 0x112,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Left => "left",
            Self::Right => "right",
            Self::Middle => "middle",
        }
    }
}

/// Wayland wire protocol constants used by the virtual pointer client.
pub(crate) mod wire {
    pub const WL_DISPLAY_ID: u32 = 1;
    pub const WL_DISPLAY_SYNC: u16 = 0;
    pub const WL_DISPLAY_GET_REGISTRY: u16 = 1;
    pub const WL_DISPLAY_ERROR_EVENT: u16 = 0;

    pub const WL_REGISTRY_BIND: u16 = 0;
    pub const WL_REGISTRY_GLOBAL_EVENT: u16 = 0;

    pub const WL_CALLBACK_DONE_EVENT: u16 = 0;

    pub const VP_MGR_INTERFACE: &str = "zwlr_virtual_pointer_manager_v1";
    pub const VP_MGR_CREATE_VIRTUAL_POINTER: u16 = 0;

    pub const VP_MOTION_ABSOLUTE: u16 = 1;
    pub const VP_BUTTON: u16 = 2;
    pub const VP_AXIS: u16 = 3;
    pub const VP_FRAME: u16 = 4;
    pub const VP_AXIS_SOURCE: u16 = 5;
    pub const VP_AXIS_DISCRETE: u16 = 7;
    pub const VP_DESTROY: u16 = 8;

    pub const BUTTON_RELEASED: u32 = 0;
    pub const BUTTON_PRESSED: u32 = 1;

    pub const AXIS_VERTICAL: u32 = 0;
    pub const AXIS_HORIZONTAL: u32 = 1;
    pub const AXIS_SOURCE_WHEEL: u32 = 0;

    /// Encode one Wayland wire message (8-byte header + 4-byte aligned payload).
    pub fn encode_message(object_id: u32, opcode: u16, payload: &[u8]) -> Vec<u8> {
        debug_assert_eq!(payload.len() % 4, 0, "Wayland payload must be 4-byte aligned");
        let total_size = (8 + payload.len()) as u32;
        let size_and_op = (total_size << 16) | u32::from(opcode);
        let mut out = Vec::with_capacity(total_size as usize);
        out.extend_from_slice(&object_id.to_ne_bytes());
        out.extend_from_slice(&size_and_op.to_ne_bytes());
        out.extend_from_slice(payload);
        out
    }

    /// Encode a Wayland string (`u32` length including NUL, bytes, NUL, 4-byte NUL padding).
    pub fn encode_string(buf: &mut Vec<u8>, s: &str) {
        let len_with_nul = (s.len() + 1) as u32;
        buf.extend_from_slice(&len_with_nul.to_ne_bytes());
        buf.extend_from_slice(s.as_bytes());
        buf.push(0);
        while !buf.len().is_multiple_of(4) {
            buf.push(0);
        }
    }

    /// Encode a Wayland 24.8 signed fixed-point value (`wl_fixed_t`).
    pub fn encode_fixed(value: f64) -> i32 {
        (value * 256.0).round().clamp(i32::MIN as f64, i32::MAX as f64) as i32
    }

    /// Decode a Wayland string at `offset`, returning `(string, next_offset)`.
    pub fn decode_string(payload: &[u8], offset: usize) -> Option<(String, usize)> {
        let len_bytes: [u8; 4] = payload.get(offset..offset + 4)?.try_into().ok()?;
        let len = u32::from_ne_bytes(len_bytes) as usize;
        let start = offset + 4;
        if len == 0 || start.checked_add(len)? > payload.len() {
            return None;
        }
        let raw = &payload[start..start + len - 1];
        let s = String::from_utf8_lossy(raw).into_owned();
        let padded = (len + 3) & !3;
        Some((s, start + padded))
    }

    /// Parse a `wl_registry::global` event payload into `(name, interface, version)`.
    pub fn decode_registry_global(payload: &[u8]) -> Option<(u32, String, u32)> {
        let name = u32::from_ne_bytes(payload.get(0..4)?.try_into().ok()?);
        let (iface, next) = decode_string(payload, 4)?;
        let version = u32::from_ne_bytes(payload.get(next..next + 4)?.try_into().ok()?);
        Some((name, iface, version))
    }
}

/// Resolve the Wayland compositor Unix socket path from `$XDG_RUNTIME_DIR` and `$WAYLAND_DISPLAY`.
/// If `WAYLAND_DISPLAY` is unset, falls back to the first `wayland-*` socket in `$XDG_RUNTIME_DIR`.
pub fn resolve_wayland_socket() -> Result<PathBuf> {
    let runtime_dir = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or_else(|| anyhow::anyhow!("XDG_RUNTIME_DIR is not set. Computer use needs a running Wayland session."))?;

    if let Some(display) = std::env::var_os("WAYLAND_DISPLAY").filter(|d| !d.is_empty()) {
        let p = PathBuf::from(&display);
        let full = if p.is_absolute() { p } else { runtime_dir.join(p) };
        if full.exists() {
            return Ok(full);
        }
        bail!(
            "Wayland socket `{}` does not exist. Start Hyprland or check WAYLAND_DISPLAY.",
            full.display()
        );
    }

    let mut candidates: Vec<PathBuf> = std::fs::read_dir(&runtime_dir)
        .with_context(|| format!("Cannot read `{}` to locate a Wayland socket.", runtime_dir.display()))?
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("wayland-") && !n.ends_with(".lock"))
        })
        .collect();
    candidates.sort();
    candidates.into_iter().next().ok_or_else(|| {
        anyhow::anyhow!(
            "No Wayland socket found in `{}`. Computer use needs a running Wayland/Hyprland session.",
            runtime_dir.display()
        )
    })
}

/// Absolute pointer coordinates on the Wayland compositor virtual desktop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AbsPoint {
    pub x: u32,
    pub y: u32,
    pub extent_x: u32,
    pub extent_y: u32,
}

/// Convert a continuous wheel scroll delta (logical pixels; 15px = 1 standard wheel click)
/// into a non-zero discrete wheel detent count for `zwlr_virtual_pointer_v1::axis_discrete`.
fn discrete_wheel_steps(delta: f64) -> i32 {
    let steps = (delta / 15.0).round() as i32;
    if steps == 0 {
        if delta > 0.0 { 1 } else { -1 }
    } else {
        steps
    }
}

#[cfg(unix)]
pub(crate) mod unix_client {
    use super::{AbsPoint, MouseButton, PointerSpeed, StopToken, resolve_wayland_socket, wire};
    use anyhow::{Context, Result, bail};
    use std::io::{Read, Write};
    use std::os::unix::net::UnixStream;
    use std::path::Path;
    use std::time::{Duration, Instant};

    /// Active virtual pointer session on the Wayland compositor.
    /// Guarantees every pressed button is released and the virtual pointer object is destroyed + synced on Drop.
    pub struct VirtualPointer {
        stream: UnixStream,
        pointer_id: u32,
        next_id: u32,
        started: Instant,
        pressed_buttons: Vec<u32>,
        destroyed: bool,
    }

    impl VirtualPointer {
        pub fn connect() -> Result<Self> {
            let path = resolve_wayland_socket()?;
            Self::connect_path(&path)
        }

        pub fn connect_path(path: &Path) -> Result<Self> {
            let mut stream = UnixStream::connect(path).with_context(|| {
                format!("Could not connect to Wayland compositor at `{}`.", path.display())
            })?;
            stream.set_read_timeout(Some(Duration::from_secs(3))).ok();
            stream.set_write_timeout(Some(Duration::from_secs(3))).ok();

            let registry_id = 2u32;
            let sync_id = 3u32;

            // Request registry + initial roundtrip to enumerate compositor globals.
            let mut batch = Vec::new();
            batch.extend_from_slice(&wire::encode_message(
                wire::WL_DISPLAY_ID,
                wire::WL_DISPLAY_GET_REGISTRY,
                &registry_id.to_ne_bytes(),
            ));
            batch.extend_from_slice(&wire::encode_message(
                wire::WL_DISPLAY_ID,
                wire::WL_DISPLAY_SYNC,
                &sync_id.to_ne_bytes(),
            ));
            stream.write_all(&batch).context("Failed to send Wayland registry request.")?;

            let mut vp_mgr: Option<(u32, u32)> = None;
            read_until_callback(&mut stream, sync_id, |obj, op, payload| {
                if obj == registry_id
                    && op == wire::WL_REGISTRY_GLOBAL_EVENT
                    && let Some((name, iface, version)) = wire::decode_registry_global(payload)
                    && iface == wire::VP_MGR_INTERFACE
                {
                    vp_mgr = Some((name, version));
                }
            })?;

            let Some((mgr_name, mgr_version)) = vp_mgr else {
                bail!(
                    "The Wayland compositor does not advertise `{}`. Hyprland or a wlroots compositor is required.",
                    wire::VP_MGR_INTERFACE
                );
            };

            let mgr_id = 4u32;
            let pointer_id = 5u32;
            let bind_version = mgr_version.clamp(1, 2);

            let mut bind_payload = Vec::new();
            bind_payload.extend_from_slice(&mgr_name.to_ne_bytes());
            wire::encode_string(&mut bind_payload, wire::VP_MGR_INTERFACE);
            bind_payload.extend_from_slice(&bind_version.to_ne_bytes());
            bind_payload.extend_from_slice(&mgr_id.to_ne_bytes());

            let mut create_payload = Vec::with_capacity(8);
            create_payload.extend_from_slice(&0u32.to_ne_bytes()); // seat = null (default seat)
            create_payload.extend_from_slice(&pointer_id.to_ne_bytes());

            let mut setup = Vec::new();
            setup.extend_from_slice(&wire::encode_message(registry_id, wire::WL_REGISTRY_BIND, &bind_payload));
            setup.extend_from_slice(&wire::encode_message(
                mgr_id,
                wire::VP_MGR_CREATE_VIRTUAL_POINTER,
                &create_payload,
            ));
            stream.write_all(&setup).context("Failed to create Wayland virtual pointer.")?;

            let mut vp = Self {
                stream,
                pointer_id,
                next_id: 6,
                started: Instant::now(),
                pressed_buttons: Vec::new(),
                destroyed: false,
            };
            vp.roundtrip()?;
            Ok(vp)
        }

        fn time_ms(&self) -> u32 {
            self.started.elapsed().as_millis() as u32
        }

        fn send_frame(&mut self) -> Result<()> {
            let msg = wire::encode_message(self.pointer_id, wire::VP_FRAME, &[]);
            self.stream.write_all(&msg).context("Failed to send Wayland pointer frame.")
        }

        pub fn roundtrip(&mut self) -> Result<()> {
            let cb_id = self.next_id;
            self.next_id = self.next_id.wrapping_add(1).max(6);
            let msg = wire::encode_message(wire::WL_DISPLAY_ID, wire::WL_DISPLAY_SYNC, &cb_id.to_ne_bytes());
            self.stream.write_all(&msg).context("Failed to send Wayland sync.")?;
            read_until_callback(&mut self.stream, cb_id, |_, _, _| {})
        }

        pub fn move_abs(&mut self, pt: AbsPoint) -> Result<()> {
            let mut payload = Vec::with_capacity(20);
            payload.extend_from_slice(&self.time_ms().to_ne_bytes());
            payload.extend_from_slice(&pt.x.to_ne_bytes());
            payload.extend_from_slice(&pt.y.to_ne_bytes());
            payload.extend_from_slice(&pt.extent_x.max(1).to_ne_bytes());
            payload.extend_from_slice(&pt.extent_y.max(1).to_ne_bytes());
            let msg = wire::encode_message(self.pointer_id, wire::VP_MOTION_ABSOLUTE, &payload);
            self.stream.write_all(&msg).context("Failed to send Wayland motion_absolute.")?;
            self.send_frame()?;
            self.roundtrip()
        }

        pub fn button(&mut self, btn: MouseButton, pressed: bool) -> Result<()> {
            let code = btn.code();
            let state = if pressed { wire::BUTTON_PRESSED } else { wire::BUTTON_RELEASED };
            let mut payload = Vec::with_capacity(12);
            payload.extend_from_slice(&self.time_ms().to_ne_bytes());
            payload.extend_from_slice(&code.to_ne_bytes());
            payload.extend_from_slice(&state.to_ne_bytes());
            let msg = wire::encode_message(self.pointer_id, wire::VP_BUTTON, &payload);
            self.stream.write_all(&msg).context("Failed to send Wayland button event.")?;
            if pressed {
                if !self.pressed_buttons.contains(&code) {
                    self.pressed_buttons.push(code);
                }
            } else {
                self.pressed_buttons.retain(|c| *c != code);
            }
            self.send_frame()?;
            self.roundtrip()
        }

        pub fn glide_to(
            &mut self,
            from: Option<AbsPoint>,
            to: AbsPoint,
            origin: (f64, f64),
            speed: PointerSpeed,
            stop: &StopToken,
        ) -> Result<()> {
            stop.check()?;
            if speed != PointerSpeed::Instant {
                let start = from.or_else(|| super::cached_cursor(to.extent_x, to.extent_y));
                if let Some(start_pt) = start {
                    for step in super::pointer_path(start_pt, to, speed) {
                        stop.check()?;
                        self.move_abs(step.point)?;
                        super::remember_cursor(step.point);
                        stop.record_virtual_abs(step.point, origin);
                        if !step.delay.is_zero() {
                            stop.sleep_blocking(step.delay)?;
                        }
                    }
                    return Ok(());
                }
            }
            stop.check()?;
            self.move_abs(to)?;
            super::remember_cursor(to);
            stop.record_virtual_abs(to, origin);
            Ok(())
        }

        #[allow(clippy::too_many_arguments)]
        pub fn click(
            &mut self,
            from: Option<AbsPoint>,
            pt: AbsPoint,
            origin: (f64, f64),
            btn: MouseButton,
            double: bool,
            speed: PointerSpeed,
            stop: &StopToken,
        ) -> Result<()> {
            self.glide_to(from, pt, origin, speed, stop)?;
            let pre_ms = match speed {
                PointerSpeed::Human => 45,
                PointerSpeed::Fast => 15,
                PointerSpeed::Instant => 0,
            };
            if pre_ms > 0 {
                stop.sleep_blocking(Duration::from_millis(pre_ms))?;
            }
            let clicks = if double { 2 } else { 1 };
            let (hold_ms, gap_ms) = match speed {
                PointerSpeed::Human => (45, 85),
                PointerSpeed::Fast => (30, 65),
                PointerSpeed::Instant => (35, 75),
            };
            for i in 0..clicks {
                stop.check()?;
                self.button(btn, true)?;
                if let Err(e) = stop.sleep_blocking(Duration::from_millis(hold_ms)) {
                    let _ = self.button(btn, false);
                    return Err(e);
                }
                self.button(btn, false)?;
                if i + 1 < clicks {
                    stop.sleep_blocking(Duration::from_millis(gap_ms))?;
                    stop.check()?;
                }
            }
            Ok(())
        }

        #[allow(clippy::too_many_arguments)]
        pub fn drag(
            &mut self,
            cursor: Option<AbsPoint>,
            from: AbsPoint,
            to: AbsPoint,
            origin: (f64, f64),
            btn: MouseButton,
            speed: PointerSpeed,
            stop: &StopToken,
        ) -> Result<()> {
            self.glide_to(cursor, from, origin, speed, stop)?;
            let pre_ms = match speed {
                PointerSpeed::Human => 40,
                PointerSpeed::Fast => 20,
                PointerSpeed::Instant => 30,
            };
            stop.sleep_blocking(Duration::from_millis(pre_ms))?;
            stop.check()?;
            self.button(btn, true)?;
            // From here until button release, any early `?` drops `VirtualPointer`, which
            // releases `btn`, destroys the pointer, and runs a Wayland sync roundtrip.
            match speed {
                PointerSpeed::Human | PointerSpeed::Fast => {
                    let post_press_ms = if speed == PointerSpeed::Human { 25 } else { 15 };
                    stop.sleep_blocking(Duration::from_millis(post_press_ms))?;
                    for step in super::pointer_path(from, to, speed) {
                        stop.check()?;
                        self.move_abs(step.point)?;
                        super::remember_cursor(step.point);
                        stop.record_virtual_abs(step.point, origin);
                        if !step.delay.is_zero() {
                            stop.sleep_blocking(step.delay)?;
                        }
                    }
                    let pre_release_ms = if speed == PointerSpeed::Human { 35 } else { 15 };
                    stop.sleep_blocking(Duration::from_millis(pre_release_ms))?;
                }
                PointerSpeed::Instant => {
                    let steps = 10u32;
                    for step in 1..=steps {
                        stop.check()?;
                        let frac = (step as f64) / (steps as f64);
                        let x = ((from.x as f64) + ((to.x as f64) - (from.x as f64)) * frac).round().max(0.0) as u32;
                        let y = ((from.y as f64) + ((to.y as f64) - (from.y as f64)) * frac).round().max(0.0) as u32;
                        let pt = AbsPoint { x, y, extent_x: to.extent_x, extent_y: to.extent_y };
                        self.move_abs(pt)?;
                        super::remember_cursor(pt);
                        stop.record_virtual_abs(pt, origin);
                        stop.sleep_blocking(Duration::from_millis(16))?;
                    }
                }
            }
            super::remember_cursor(to);
            stop.record_virtual_abs(to, origin);
            self.button(btn, false)?;
            Ok(())
        }

        #[allow(clippy::too_many_arguments)]
        pub fn scroll(
            &mut self,
            from: Option<AbsPoint>,
            pt: AbsPoint,
            origin: (f64, f64),
            dx: f64,
            dy: f64,
            speed: PointerSpeed,
            stop: &StopToken,
        ) -> Result<()> {
            self.glide_to(from, pt, origin, speed, stop)?;
            let pre_ms = match speed {
                PointerSpeed::Human => 25,
                PointerSpeed::Fast => 10,
                PointerSpeed::Instant => 0,
            };
            if pre_ms > 0 {
                stop.sleep_blocking(Duration::from_millis(pre_ms))?;
            }
            stop.check()?;
            let src = wire::encode_message(
                self.pointer_id,
                wire::VP_AXIS_SOURCE,
                &wire::AXIS_SOURCE_WHEEL.to_ne_bytes(),
            );
            self.stream.write_all(&src).context("Failed to send Wayland axis_source.")?;

            if dy.abs() > f64::EPSILON {
                let ts = self.time_ms();
                let fixed = wire::encode_fixed(dy);
                let mut payload = Vec::with_capacity(12);
                payload.extend_from_slice(&ts.to_ne_bytes());
                payload.extend_from_slice(&wire::AXIS_VERTICAL.to_ne_bytes());
                payload.extend_from_slice(&fixed.to_ne_bytes());
                let msg = wire::encode_message(self.pointer_id, wire::VP_AXIS, &payload);
                self.stream.write_all(&msg).context("Failed to send vertical scroll.")?;

                let discrete = super::discrete_wheel_steps(dy);
                let mut disc_payload = Vec::with_capacity(16);
                disc_payload.extend_from_slice(&ts.to_ne_bytes());
                disc_payload.extend_from_slice(&wire::AXIS_VERTICAL.to_ne_bytes());
                disc_payload.extend_from_slice(&fixed.to_ne_bytes());
                disc_payload.extend_from_slice(&discrete.to_ne_bytes());
                let disc_msg = wire::encode_message(self.pointer_id, wire::VP_AXIS_DISCRETE, &disc_payload);
                self.stream
                    .write_all(&disc_msg)
                    .context("Failed to send vertical discrete scroll.")?;
            }
            if dx.abs() > f64::EPSILON {
                let ts = self.time_ms();
                let fixed = wire::encode_fixed(dx);
                let mut payload = Vec::with_capacity(12);
                payload.extend_from_slice(&ts.to_ne_bytes());
                payload.extend_from_slice(&wire::AXIS_HORIZONTAL.to_ne_bytes());
                payload.extend_from_slice(&fixed.to_ne_bytes());
                let msg = wire::encode_message(self.pointer_id, wire::VP_AXIS, &payload);
                self.stream.write_all(&msg).context("Failed to send horizontal scroll.")?;

                let discrete = super::discrete_wheel_steps(dx);
                let mut disc_payload = Vec::with_capacity(16);
                disc_payload.extend_from_slice(&ts.to_ne_bytes());
                disc_payload.extend_from_slice(&wire::AXIS_HORIZONTAL.to_ne_bytes());
                disc_payload.extend_from_slice(&fixed.to_ne_bytes());
                disc_payload.extend_from_slice(&discrete.to_ne_bytes());
                let disc_msg = wire::encode_message(self.pointer_id, wire::VP_AXIS_DISCRETE, &disc_payload);
                self.stream
                    .write_all(&disc_msg)
                    .context("Failed to send horizontal discrete scroll.")?;
            }
            self.send_frame()?;
            self.roundtrip()
        }

        pub fn close(mut self) {
            self.cleanup();
        }

        fn cleanup(&mut self) {
            if self.destroyed {
                return;
            }
            self.destroyed = true;
            // Release any button still held so an aborted click/drag never leaves a stuck button.
            let held = std::mem::take(&mut self.pressed_buttons);
            for code in held {
                let mut payload = Vec::with_capacity(12);
                payload.extend_from_slice(&self.time_ms().to_ne_bytes());
                payload.extend_from_slice(&code.to_ne_bytes());
                payload.extend_from_slice(&wire::BUTTON_RELEASED.to_ne_bytes());
                let _ = self.stream.write_all(&wire::encode_message(self.pointer_id, wire::VP_BUTTON, &payload));
                let _ = self.send_frame();
            }
            let _ = self.stream.write_all(&wire::encode_message(self.pointer_id, wire::VP_DESTROY, &[]));
            let _ = self.roundtrip();
        }
    }

    impl Drop for VirtualPointer {
        fn drop(&mut self) {
            self.cleanup();
        }
    }

    fn read_until_callback<F>(stream: &mut UnixStream, callback_id: u32, mut on_event: F) -> Result<()>
    where
        F: FnMut(u32, u16, &[u8]),
    {
        let mut hdr = [0u8; 8];
        loop {
            stream.read_exact(&mut hdr).context("Wayland compositor closed the connection.")?;
            let obj_id = u32::from_ne_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]);
            let size_op = u32::from_ne_bytes([hdr[4], hdr[5], hdr[6], hdr[7]]);
            let size = (size_op >> 16) as usize;
            let opcode = (size_op & 0xffff) as u16;
            if !(8..=65_536).contains(&size) {
                bail!("Invalid Wayland message size ({size} bytes).");
            }
            let payload_len = size - 8;
            let mut payload = vec![0u8; payload_len];
            if payload_len > 0 {
                stream.read_exact(&mut payload).context("Truncated Wayland event payload.")?;
            }
            if obj_id == wire::WL_DISPLAY_ID && opcode == wire::WL_DISPLAY_ERROR_EVENT {
                let err_obj = payload.get(0..4).and_then(|b| b.try_into().ok()).map(u32::from_ne_bytes).unwrap_or(0);
                let err_code = payload.get(4..8).and_then(|b| b.try_into().ok()).map(u32::from_ne_bytes).unwrap_or(0);
                let msg = wire::decode_string(&payload, 8).map(|(s, _)| s).unwrap_or_default();
                bail!("Wayland protocol error on object {err_obj} (code {err_code}): {msg}");
            }
            if obj_id == callback_id && opcode == wire::WL_CALLBACK_DONE_EVENT {
                return Ok(());
            }
            on_event(obj_id, opcode, &payload);
        }
    }
}

pub async fn pointer_move(
    from: Option<AbsPoint>,
    pt: AbsPoint,
    origin: (f64, f64),
    speed: PointerSpeed,
    stop: StopToken,
) -> Result<()> {
    stop.check()?;
    #[cfg(unix)]
    {
        tokio::task::spawn_blocking(move || {
            stop.check()?;
            let mut vp = unix_client::VirtualPointer::connect()?;
            vp.glide_to(from, pt, origin, speed, &stop)?;
            vp.close();
            Ok(())
        })
        .await
        .context("Wayland pointer task panicked.")?
    }
    #[cfg(not(unix))]
    {
        let _ = (from, pt, origin, speed, stop);
        bail!("Wayland computer use is only supported on Linux.")
    }
}

pub async fn pointer_click(
    from: Option<AbsPoint>,
    pt: AbsPoint,
    origin: (f64, f64),
    button: MouseButton,
    double: bool,
    speed: PointerSpeed,
    stop: StopToken,
) -> Result<()> {
    stop.check()?;
    #[cfg(unix)]
    {
        tokio::task::spawn_blocking(move || {
            stop.check()?;
            let mut vp = unix_client::VirtualPointer::connect()?;
            vp.click(from, pt, origin, button, double, speed, &stop)?;
            vp.close();
            Ok(())
        })
        .await
        .context("Wayland pointer task panicked.")?
    }
    #[cfg(not(unix))]
    {
        let _ = (from, pt, origin, button, double, speed, stop);
        bail!("Wayland computer use is only supported on Linux.")
    }
}

pub async fn pointer_drag(
    cursor: Option<AbsPoint>,
    from: AbsPoint,
    to: AbsPoint,
    origin: (f64, f64),
    button: MouseButton,
    speed: PointerSpeed,
    stop: StopToken,
) -> Result<()> {
    stop.check()?;
    #[cfg(unix)]
    {
        tokio::task::spawn_blocking(move || {
            stop.check()?;
            let mut vp = unix_client::VirtualPointer::connect()?;
            vp.drag(cursor, from, to, origin, button, speed, &stop)?;
            vp.close();
            Ok(())
        })
        .await
        .context("Wayland pointer task panicked.")?
    }
    #[cfg(not(unix))]
    {
        let _ = (cursor, from, to, origin, button, speed, stop);
        bail!("Wayland computer use is only supported on Linux.")
    }
}

pub async fn pointer_scroll(
    from: Option<AbsPoint>,
    pt: AbsPoint,
    origin: (f64, f64),
    dx: f64,
    dy: f64,
    speed: PointerSpeed,
    stop: StopToken,
) -> Result<()> {
    stop.check()?;
    #[cfg(unix)]
    {
        tokio::task::spawn_blocking(move || {
            stop.check()?;
            let mut vp = unix_client::VirtualPointer::connect()?;
            vp.scroll(from, pt, origin, dx, dy, speed, &stop)?;
            vp.close();
            Ok(())
        })
        .await
        .context("Wayland pointer task panicked.")?
    }
    #[cfg(not(unix))]
    {
        let _ = (from, pt, origin, dx, dy, speed, stop);
        bail!("Wayland computer use is only supported on Linux.")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_wayland_header_and_padded_string() {
        let mut payload = Vec::new();
        payload.extend_from_slice(&42u32.to_ne_bytes());
        wire::encode_string(&mut payload, "zwlr_virtual_pointer_manager_v1");
        payload.extend_from_slice(&2u32.to_ne_bytes());
        assert_eq!(payload.len() % 4, 0);

        let (name, iface, version) = wire::decode_registry_global(&payload).unwrap();
        assert_eq!(name, 42);
        assert_eq!(iface, "zwlr_virtual_pointer_manager_v1");
        assert_eq!(version, 2);

        let msg = wire::encode_message(1, 0, &3u32.to_ne_bytes());
        assert_eq!(msg.len(), 12);
        let obj = u32::from_ne_bytes(msg[0..4].try_into().unwrap());
        let size_op = u32::from_ne_bytes(msg[4..8].try_into().unwrap());
        assert_eq!(obj, 1);
        assert_eq!(size_op >> 16, 12);
        assert_eq!(size_op & 0xffff, 0);
    }

    #[test]
    fn encodes_wl_fixed_24_8() {
        assert_eq!(wire::encode_fixed(15.0), 15 * 256);
        assert_eq!(wire::encode_fixed(-15.5), -3968);
    }

    #[test]
    fn parses_mouse_buttons() {
        assert_eq!(MouseButton::parse("").unwrap(), MouseButton::Left);
        assert_eq!(MouseButton::parse("RIGHT").unwrap(), MouseButton::Right);
        assert_eq!(MouseButton::parse("middle").unwrap(), MouseButton::Middle);
        assert!(MouseButton::parse("extra").is_err());
    }

    #[test]
    fn pointer_speed_profiles_adjust_trajectory_and_land_exact() {
        let from = AbsPoint { x: 100, y: 120, extent_x: 1280, extent_y: 800 };
        let to = AbsPoint { x: 900, y: 620, extent_x: 1280, extent_y: 800 };

        let human = pointer_path(from, to, PointerSpeed::Human);
        let fast = pointer_path(from, to, PointerSpeed::Fast);
        let instant = pointer_path(from, to, PointerSpeed::Instant);

        assert_eq!(instant.len(), 1);
        assert_eq!(instant[0], MotionStep { point: to, delay: Duration::ZERO });
        assert!(fast.len() >= 5 && fast.len() < human.len(), "fast={} human={}", fast.len(), human.len());
        assert_eq!(fast.last().unwrap().point, to);
        assert_eq!(human.last().unwrap().point, to);
    }

    #[test]
    fn human_pointer_path_curves_smoothly_and_lands_exact() {
        let from = AbsPoint { x: 100, y: 120, extent_x: 1280, extent_y: 800 };
        let to = AbsPoint { x: 900, y: 620, extent_x: 1280, extent_y: 800 };
        let path = human_pointer_path(from, to);
        assert!(path.len() >= 15, "expected smooth multi-step path, got {}", path.len());
        assert_eq!(path.last().unwrap().point, to);
        assert_eq!(path.last().unwrap().delay, Duration::ZERO);

        // Every point stays inside desktop bounds.
        for step in &path {
            assert!(step.point.x < 1280);
            assert!(step.point.y < 800);
        }

        // Trajectory bends away from the straight line (non-robotic curve).
        let dx = (to.x as f64) - (from.x as f64);
        let dy = (to.y as f64) - (from.y as f64);
        let dist = dx.hypot(dy);
        let max_perp = path
            .iter()
            .map(|s| {
                let px = (s.point.x as f64) - (from.x as f64);
                let py = (s.point.y as f64) - (from.y as f64);
                ((px * dy - py * dx).abs()) / dist
            })
            .fold(0.0_f64, f64::max);
        assert!(max_perp > 5.0, "expected natural curved arc, max perp offset was {max_perp:.2}");

        // Tiny move collapses to a single exact step.
        let near = AbsPoint { x: 101, y: 121, extent_x: 1280, extent_y: 800 };
        let short = human_pointer_path(from, near);
        assert_eq!(short.len(), 1);
        assert_eq!(short[0].point, near);
    }

    #[cfg(unix)]
    #[test]
    fn abort_mid_drag_reacts_fast_releases_button_and_destroys_pointer() {
        use std::io::{Read, Write};
        use std::os::unix::net::UnixListener;

        let dir = tempfile::tempdir().unwrap();
        let sock_path = dir.path().join("wayland-test");
        let listener = UnixListener::bind(&sock_path).unwrap();

        #[derive(Debug, Clone, PartialEq, Eq)]
        enum WireEvent {
            Motion,
            Button { code: u32, state: u32 },
            Destroy,
            Sync,
        }

        let events: Arc<Mutex<Vec<WireEvent>>> = Arc::new(Mutex::new(Vec::new()));
        let events_srv = events.clone();

        // Fake Wayland compositor thread speaking the real wire protocol.
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut pointer_id = 0u32;
            let mut hdr = [0u8; 8];
            while stream.read_exact(&mut hdr).is_ok() {
                let obj = u32::from_ne_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]);
                let size_op = u32::from_ne_bytes([hdr[4], hdr[5], hdr[6], hdr[7]]);
                let size = (size_op >> 16) as usize;
                let op = (size_op & 0xffff) as u16;
                let mut payload = vec![0u8; size - 8];
                if !payload.is_empty() && stream.read_exact(&mut payload).is_err() {
                    break;
                }
                if obj == wire::WL_DISPLAY_ID && op == wire::WL_DISPLAY_GET_REGISTRY {
                    let registry_id = u32::from_ne_bytes(payload[0..4].try_into().unwrap());
                    let mut gp = Vec::new();
                    gp.extend_from_slice(&1u32.to_ne_bytes());
                    wire::encode_string(&mut gp, wire::VP_MGR_INTERFACE);
                    gp.extend_from_slice(&2u32.to_ne_bytes());
                    let _ = stream.write_all(&wire::encode_message(
                        registry_id,
                        wire::WL_REGISTRY_GLOBAL_EVENT,
                        &gp,
                    ));
                } else if obj == wire::WL_DISPLAY_ID && op == wire::WL_DISPLAY_SYNC {
                    let cb_id = u32::from_ne_bytes(payload[0..4].try_into().unwrap());
                    events_srv.lock().unwrap().push(WireEvent::Sync);
                    let _ = stream.write_all(&wire::encode_message(
                        cb_id,
                        wire::WL_CALLBACK_DONE_EVENT,
                        &0u32.to_ne_bytes(),
                    ));
                } else if obj == 4 && op == wire::VP_MGR_CREATE_VIRTUAL_POINTER {
                    pointer_id = u32::from_ne_bytes(payload[4..8].try_into().unwrap());
                } else if obj == pointer_id && op == wire::VP_MOTION_ABSOLUTE {
                    events_srv.lock().unwrap().push(WireEvent::Motion);
                } else if obj == pointer_id && op == wire::VP_BUTTON {
                    let code = u32::from_ne_bytes(payload[4..8].try_into().unwrap());
                    let state = u32::from_ne_bytes(payload[8..12].try_into().unwrap());
                    events_srv.lock().unwrap().push(WireEvent::Button { code, state });
                } else if obj == pointer_id && op == wire::VP_DESTROY {
                    events_srv.lock().unwrap().push(WireEvent::Destroy);
                }
            }
        });

        let paused = Arc::new(AtomicBool::new(false));
        let stop = StopToken::from_atomic(paused.clone());
        let events_watcher = events.clone();

        // Trigger pause as soon as the drag button has been pressed, measuring abort latency.
        let trigger_time = Arc::new(Mutex::new(None::<Instant>));
        let trigger_time_bg = trigger_time.clone();
        let watcher = std::thread::spawn(move || {
            let start = Instant::now();
            while start.elapsed() < Duration::from_secs(2) {
                let pressed = events_watcher.lock().unwrap().iter().any(|e| {
                    matches!(e, WireEvent::Button { state, .. } if *state == wire::BUTTON_PRESSED)
                });
                if pressed {
                    *trigger_time_bg.lock().unwrap() = Some(Instant::now());
                    paused.store(true, Ordering::SeqCst);
                    return;
                }
                std::thread::sleep(Duration::from_millis(2));
            }
        });

        let from = AbsPoint { x: 100, y: 100, extent_x: 1280, extent_y: 800 };
        let to = AbsPoint { x: 1100, y: 700, extent_x: 1280, extent_y: 800 };

        let res = {
            let mut vp = unix_client::VirtualPointer::connect_path(&sock_path).unwrap();
            vp.drag(Some(from), from, to, (0.0, 0.0), MouseButton::Left, PointerSpeed::Human, &stop)
        };
        let done_at = Instant::now();
        watcher.join().unwrap();
        server.join().unwrap();

        assert!(res.is_err(), "drag must abort when paused mid-flight");
        let fired = trigger_time.lock().unwrap().expect("watcher must have observed button down");
        let abort_latency = done_at.saturating_duration_since(fired);
        assert!(
            abort_latency < Duration::from_millis(50),
            "abort + cleanup took too long: {abort_latency:?}"
        );

        let recorded = events.lock().unwrap();
        let presses = recorded
            .iter()
            .filter(|e| matches!(e, WireEvent::Button { code, state } if *code == MouseButton::Left.code() && *state == wire::BUTTON_PRESSED))
            .count();
        let releases = recorded
            .iter()
            .filter(|e| matches!(e, WireEvent::Button { code, state } if *code == MouseButton::Left.code() && *state == wire::BUTTON_RELEASED))
            .count();
        assert_eq!(presses, 1);
        assert_eq!(releases, 1, "pressed button must always be released on abort: {recorded:?}");
        let destroy_pos = recorded.iter().position(|e| *e == WireEvent::Destroy).expect("must send VP_DESTROY");
        assert!(
            recorded[destroy_pos + 1..].contains(&WireEvent::Sync),
            "must sync after VP_DESTROY: {recorded:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn interference_guard_aborts_mid_drag_pauses_and_releases_button() {
        use std::io::{Read, Write};
        use std::os::unix::net::UnixListener;

        let dir = tempfile::tempdir().unwrap();
        let sock_path = dir.path().join("wayland-interf");
        let listener = UnixListener::bind(&sock_path).unwrap();

        #[derive(Debug, Clone, PartialEq, Eq)]
        enum WireEvent {
            Motion(u32, u32),
            Button { code: u32, state: u32 },
            Destroy,
        }

        let events: Arc<Mutex<Vec<WireEvent>>> = Arc::new(Mutex::new(Vec::new()));
        let live_cursor: Arc<Mutex<(f64, f64)>> = Arc::new(Mutex::new((100.0, 100.0)));
        let events_srv = events.clone();
        let cursor_srv = live_cursor.clone();

        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut pointer_id = 0u32;
            let mut hdr = [0u8; 8];
            let mut drag_motions = 0usize;
            while stream.read_exact(&mut hdr).is_ok() {
                let obj = u32::from_ne_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]);
                let size_op = u32::from_ne_bytes([hdr[4], hdr[5], hdr[6], hdr[7]]);
                let size = (size_op >> 16) as usize;
                let op = (size_op & 0xffff) as u16;
                let mut payload = vec![0u8; size - 8];
                if !payload.is_empty() && stream.read_exact(&mut payload).is_err() {
                    break;
                }
                if obj == wire::WL_DISPLAY_ID && op == wire::WL_DISPLAY_GET_REGISTRY {
                    let registry_id = u32::from_ne_bytes(payload[0..4].try_into().unwrap());
                    let mut gp = Vec::new();
                    gp.extend_from_slice(&1u32.to_ne_bytes());
                    wire::encode_string(&mut gp, wire::VP_MGR_INTERFACE);
                    gp.extend_from_slice(&2u32.to_ne_bytes());
                    let _ = stream.write_all(&wire::encode_message(
                        registry_id,
                        wire::WL_REGISTRY_GLOBAL_EVENT,
                        &gp,
                    ));
                } else if obj == wire::WL_DISPLAY_ID && op == wire::WL_DISPLAY_SYNC {
                    let cb_id = u32::from_ne_bytes(payload[0..4].try_into().unwrap());
                    let _ = stream.write_all(&wire::encode_message(
                        cb_id,
                        wire::WL_CALLBACK_DONE_EVENT,
                        &0u32.to_ne_bytes(),
                    ));
                } else if obj == 4 && op == wire::VP_MGR_CREATE_VIRTUAL_POINTER {
                    pointer_id = u32::from_ne_bytes(payload[4..8].try_into().unwrap());
                } else if obj == pointer_id && op == wire::VP_MOTION_ABSOLUTE {
                    let x = u32::from_ne_bytes(payload[4..8].try_into().unwrap());
                    let y = u32::from_ne_bytes(payload[8..12].try_into().unwrap());
                    events_srv.lock().unwrap().push(WireEvent::Motion(x, y));
                    drag_motions += 1;
                    // Follow virtual pointer for the first 3 motions, then simulate human yanking mouse +80px.
                    if drag_motions >= 4 {
                        *cursor_srv.lock().unwrap() = (x as f64 + 80.0, y as f64);
                    } else {
                        *cursor_srv.lock().unwrap() = (x as f64, y as f64);
                    }
                } else if obj == pointer_id && op == wire::VP_BUTTON {
                    let code = u32::from_ne_bytes(payload[4..8].try_into().unwrap());
                    let state = u32::from_ne_bytes(payload[8..12].try_into().unwrap());
                    events_srv.lock().unwrap().push(WireEvent::Button { code, state });
                } else if obj == pointer_id && op == wire::VP_DESTROY {
                    events_srv.lock().unwrap().push(WireEvent::Destroy);
                }
            }
        });

        let paused = Arc::new(AtomicBool::new(false));
        let paused_cb = paused.clone();
        let cursor_sampler = live_cursor.clone();
        let guard = InterferenceGuard::new(
            Arc::new(move || Some(*cursor_sampler.lock().unwrap())),
            Arc::new(move || paused_cb.store(true, Ordering::SeqCst)),
        );
        let stop = StopToken::from_atomic(paused.clone()).with_interference(guard);

        let from = AbsPoint { x: 100, y: 100, extent_x: 1280, extent_y: 800 };
        let to = AbsPoint { x: 900, y: 600, extent_x: 1280, extent_y: 800 };

        let res = {
            let mut vp = unix_client::VirtualPointer::connect_path(&sock_path).unwrap();
            vp.drag(Some(from), from, to, (0.0, 0.0), MouseButton::Left, PointerSpeed::Fast, &stop)
        };
        server.join().unwrap();

        let err = res.expect_err("drag must abort when external mouse movement > 18px occurs");
        assert_eq!(err.to_string(), INTERFERENCE_ERROR_MSG);
        assert!(paused.load(Ordering::SeqCst), "interference must trigger pause callback");

        let recorded = events.lock().unwrap();
        let presses = recorded
            .iter()
            .filter(|e| matches!(e, WireEvent::Button { state, .. } if *state == wire::BUTTON_PRESSED))
            .count();
        let releases = recorded
            .iter()
            .filter(|e| matches!(e, WireEvent::Button { state, .. } if *state == wire::BUTTON_RELEASED))
            .count();
        assert_eq!(presses, 1);
        assert_eq!(releases, 1, "held button must be released on interference abort: {recorded:?}");
        assert!(recorded.contains(&WireEvent::Destroy));
    }

    #[test]
    fn interference_guard_allows_small_jitter_and_trips_above_18px() {
        let live = Arc::new(Mutex::new((200.0, 200.0)));
        let paused = Arc::new(AtomicBool::new(false));
        let live_s = live.clone();
        let paused_cb = paused.clone();
        let guard = InterferenceGuard::new(
            Arc::new(move || Some(*live_s.lock().unwrap())),
            Arc::new(move || paused_cb.store(true, Ordering::SeqCst)),
        );

        // No recorded virtual position yet -> never trips.
        assert!(guard.check().is_ok());

        guard.record_virtual(200.0, 200.0);
        // 10px jitter is within the 18px threshold.
        *live.lock().unwrap() = (210.0, 200.0);
        assert!(guard.check().is_ok());
        assert!(!paused.load(Ordering::SeqCst));

        // 19px displacement exceeds 18px -> pauses and returns exact error.
        *live.lock().unwrap() = (219.0, 200.0);
        let err = guard.check().unwrap_err();
        assert_eq!(err.to_string(), INTERFERENCE_ERROR_MSG);
        assert!(paused.load(Ordering::SeqCst));
    }

    #[cfg(unix)]
    #[test]
    fn scroll_emits_axis_discrete_alongside_axis_for_wheel_events() {
        use std::io::{Read, Write};
        use std::os::unix::net::UnixListener;

        let dir = tempfile::tempdir().unwrap();
        let sock_path = dir.path().join("wayland-scroll");
        let listener = UnixListener::bind(&sock_path).unwrap();

        #[derive(Debug, Clone, PartialEq, Eq)]
        enum WireEvent {
            AxisSource(u32),
            Axis { axis: u32, fixed: i32 },
            AxisDiscrete { axis: u32, fixed: i32, discrete: i32 },
            Frame,
        }

        let events: Arc<Mutex<Vec<WireEvent>>> = Arc::new(Mutex::new(Vec::new()));
        let events_srv = events.clone();

        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut pointer_id = 0u32;
            let mut hdr = [0u8; 8];
            while stream.read_exact(&mut hdr).is_ok() {
                let obj = u32::from_ne_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]);
                let size_op = u32::from_ne_bytes([hdr[4], hdr[5], hdr[6], hdr[7]]);
                let size = (size_op >> 16) as usize;
                let op = (size_op & 0xffff) as u16;
                let mut payload = vec![0u8; size - 8];
                if !payload.is_empty() && stream.read_exact(&mut payload).is_err() {
                    break;
                }
                if obj == wire::WL_DISPLAY_ID && op == wire::WL_DISPLAY_GET_REGISTRY {
                    let registry_id = u32::from_ne_bytes(payload[0..4].try_into().unwrap());
                    let mut gp = Vec::new();
                    gp.extend_from_slice(&1u32.to_ne_bytes());
                    wire::encode_string(&mut gp, wire::VP_MGR_INTERFACE);
                    gp.extend_from_slice(&2u32.to_ne_bytes());
                    let _ = stream.write_all(&wire::encode_message(
                        registry_id,
                        wire::WL_REGISTRY_GLOBAL_EVENT,
                        &gp,
                    ));
                } else if obj == wire::WL_DISPLAY_ID && op == wire::WL_DISPLAY_SYNC {
                    let cb_id = u32::from_ne_bytes(payload[0..4].try_into().unwrap());
                    let _ = stream.write_all(&wire::encode_message(
                        cb_id,
                        wire::WL_CALLBACK_DONE_EVENT,
                        &0u32.to_ne_bytes(),
                    ));
                } else if obj == 4 && op == wire::VP_MGR_CREATE_VIRTUAL_POINTER {
                    pointer_id = u32::from_ne_bytes(payload[4..8].try_into().unwrap());
                } else if obj == pointer_id && op == wire::VP_AXIS_SOURCE {
                    let src = u32::from_ne_bytes(payload[0..4].try_into().unwrap());
                    events_srv.lock().unwrap().push(WireEvent::AxisSource(src));
                } else if obj == pointer_id && op == wire::VP_AXIS {
                    let axis = u32::from_ne_bytes(payload[4..8].try_into().unwrap());
                    let fixed = i32::from_ne_bytes(payload[8..12].try_into().unwrap());
                    events_srv.lock().unwrap().push(WireEvent::Axis { axis, fixed });
                } else if obj == pointer_id && op == wire::VP_AXIS_DISCRETE {
                    let axis = u32::from_ne_bytes(payload[4..8].try_into().unwrap());
                    let fixed = i32::from_ne_bytes(payload[8..12].try_into().unwrap());
                    let discrete = i32::from_ne_bytes(payload[12..16].try_into().unwrap());
                    events_srv.lock().unwrap().push(WireEvent::AxisDiscrete { axis, fixed, discrete });
                } else if obj == pointer_id && op == wire::VP_FRAME {
                    events_srv.lock().unwrap().push(WireEvent::Frame);
                }
            }
        });

        let pt = AbsPoint { x: 400, y: 300, extent_x: 1280, extent_y: 800 };
        {
            let mut vp = unix_client::VirtualPointer::connect_path(&sock_path).unwrap();
            vp.scroll(None, pt, (0.0, 0.0), -15.0, 45.0, PointerSpeed::Instant, &StopToken::never())
                .unwrap();
        }
        server.join().unwrap();

        let recorded = events.lock().unwrap();
        assert!(recorded.contains(&WireEvent::AxisSource(wire::AXIS_SOURCE_WHEEL)));
        assert!(recorded.contains(&WireEvent::Axis { axis: wire::AXIS_VERTICAL, fixed: 45 * 256 }));
        assert!(recorded.contains(&WireEvent::AxisDiscrete {
            axis: wire::AXIS_VERTICAL,
            fixed: 45 * 256,
            discrete: 3,
        }));
        assert!(recorded.contains(&WireEvent::Axis { axis: wire::AXIS_HORIZONTAL, fixed: -15 * 256 }));
        assert!(recorded.contains(&WireEvent::AxisDiscrete {
            axis: wire::AXIS_HORIZONTAL,
            fixed: -15 * 256,
            discrete: -1,
        }));
        assert!(recorded.contains(&WireEvent::Frame));
    }
}
