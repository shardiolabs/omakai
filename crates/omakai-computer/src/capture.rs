//! Hyprland monitor/window inspection, normalized coordinate mapping, and `grim` screen capture.

use crate::keyboard::apply_wayland_env;
use crate::wayland::AbsPoint;
use anyhow::{Context, Result, bail};
use image::GenericImageView;
use image::codecs::jpeg::JpegEncoder;
use image::imageops::FilterType;
use serde::{Deserialize, Serialize};
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;
use tokio::process::Command;

/// Default JPEG quality for model-facing desktop screenshots.
pub const DEFAULT_SCREENSHOT_QUALITY: u8 = 74;

/// Default JPEG quality for `computer__crop` magnified views.
pub const DEFAULT_CROP_QUALITY: u8 = 82;

/// Output width and height in pixels for `computer__crop`.
pub const CROP_OUTPUT_SIZE: u32 = 512;

/// Short timeout for direct Hyprland Unix-socket queries (`<= 100 ms`).
pub const HYPR_SOCKET_TIMEOUT: Duration = Duration::from_millis(80);

/// Compute the full virtual-desktop bounding box `(min_x, min_y, extent_x, extent_y)`
/// in compositor logical coordinates across all active monitors.
pub fn desktop_bounds(monitors: &[MonitorInfo]) -> (f64, f64, u32, u32) {
    if monitors.is_empty() {
        return (0.0, 0.0, 1, 1);
    }
    let mut min_x = f64::INFINITY;
    let mut min_y = f64::INFINITY;
    let mut max_x = f64::NEG_INFINITY;
    let mut max_y = f64::NEG_INFINITY;
    for m in monitors {
        let mx = m.x as f64;
        let my = m.y as f64;
        min_x = min_x.min(mx);
        min_y = min_y.min(my);
        max_x = max_x.max(mx + m.logical_width());
        max_y = max_y.max(my + m.logical_height());
    }
    let extent_x = (max_x - min_x).round().max(1.0) as u32;
    let extent_y = (max_y - min_y).round().max(1.0) as u32;
    (min_x, min_y, extent_x, extent_y)
}

/// One monitor reported by `hyprctl -j monitors`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MonitorInfo {
    pub name: String,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    #[serde(default = "default_scale")]
    pub scale: f64,
    /// `wl_output::transform` value (`0`=0°, `1`=90°, `2`=180°, `3`=270°, `4..=7`=flipped).
    #[serde(default)]
    pub transform: i32,
    #[serde(default)]
    pub focused: bool,
    /// Name of the active workspace displayed on this monitor (from `hyprctl -j monitors`).
    #[serde(default)]
    pub active_workspace: String,
    /// Name of any active special workspace displayed on this monitor (empty when none).
    #[serde(default)]
    pub special_workspace: String,
}

fn default_scale() -> f64 {
    1.0
}

impl MonitorInfo {
    /// True when the monitor's `wl_output::transform` rotates it 90° or 270° (swapping width and height).
    pub fn is_rotated(&self) -> bool {
        matches!(self.transform.rem_euclid(4), 1 | 3)
    }

    /// Logical width in compositor coordinates, accounting for `scale` and 90°/270° `transform`.
    pub fn logical_width(&self) -> f64 {
        let s = if self.scale > 0.1 { self.scale } else { 1.0 };
        let raw = if self.is_rotated() { self.height } else { self.width };
        (raw as f64) / s
    }

    /// Logical height in compositor coordinates, accounting for `scale` and 90°/270° `transform`.
    pub fn logical_height(&self) -> f64 {
        let s = if self.scale > 0.1 { self.scale } else { 1.0 };
        let raw = if self.is_rotated() { self.width } else { self.height };
        (raw as f64) / s
    }
}

/// One desktop window reported by `hyprctl -j clients` / `activewindow`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WindowInfo {
    pub address: String,
    pub class: String,
    pub title: String,
    pub workspace: String,
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
    pub focused: bool,
    #[serde(default)]
    pub floating: bool,
}

impl WindowInfo {
    /// Short one-line label for approval prompts and screenshot summaries.
    pub fn label(&self) -> String {
        let title = truncate_chars(&self.title, 60);
        if self.class.is_empty() && title.is_empty() {
            self.address.clone()
        } else if title.is_empty() {
            self.class.clone()
        } else if self.class.is_empty() {
            title
        } else {
            format!("{} ({})", self.class, title)
        }
    }
}

/// Snapshot of desktop monitors and windows.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct DesktopState {
    pub monitors: Vec<MonitorInfo>,
    pub active_window: Option<WindowInfo>,
    pub windows: Vec<WindowInfo>,
}

/// Captured screenshot image bytes + geometry metadata.
#[derive(Debug, Clone)]
pub struct CapturedScreen {
    pub bytes: Vec<u8>,
    pub mime: &'static str,
    pub width: u32,
    pub height: u32,
    pub monitor: Option<String>,
}

/// Full-monitor screenshot containing both the bounded model-facing [`CapturedScreen`]
/// and the native-resolution image bytes prior to `max_width` downscaling.
#[derive(Debug, Clone)]
pub struct CapturedFrame {
    pub screen: CapturedScreen,
    /// Raw native-resolution capture bytes (JPEG/PNG) prior to `max_width` downscaling.
    pub native_bytes: Arc<Vec<u8>>,
}

/// Logical compositor rectangle `<x>,<y> <w>x<h>` passed to `grim -g`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CaptureRect {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

impl CaptureRect {
    /// Format as a `grim -g` geometry string (`"<x>,<y> <w>x<h>"`).
    pub fn to_grim_geometry(self) -> String {
        format!("{},{} {}x{}", self.x, self.y, self.width.max(1), self.height.max(1))
    }
}

/// Intersect a window's logical geometry with the compositor's active desktop bounds so
/// overhanging floating windows never pass out-of-bounds geometry to `grim -g`.
/// Returns `None` if the window has empty bounds or lies completely outside the desktop.
pub fn clamp_window_capture_rect(win: &WindowInfo, monitors: &[MonitorInfo]) -> Option<CaptureRect> {
    if win.width <= 0 || win.height <= 0 {
        return None;
    }
    if monitors.is_empty() {
        return Some(CaptureRect {
            x: win.x,
            y: win.y,
            width: win.width as u32,
            height: win.height as u32,
        });
    }
    let (min_x, min_y, extent_x, extent_y) = desktop_bounds(monitors);
    let dx0 = min_x.floor() as i64;
    let dy0 = min_y.floor() as i64;
    let dx1 = dx0 + i64::from(extent_x);
    let dy1 = dy0 + i64::from(extent_y);

    let wx0 = i64::from(win.x);
    let wy0 = i64::from(win.y);
    let wx1 = wx0 + i64::from(win.width);
    let wy1 = wy0 + i64::from(win.height);

    let ix0 = wx0.max(dx0);
    let iy0 = wy0.max(dy0);
    let ix1 = wx1.min(dx1);
    let iy1 = wy1.min(dy1);
    if ix1 <= ix0 || iy1 <= iy0 {
        return None;
    }
    Some(CaptureRect {
        x: ix0.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32,
        y: iy0.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32,
        width: (ix1 - ix0).min(i64::from(u32::MAX)) as u32,
        height: (iy1 - iy0).min(i64::from(u32::MAX)) as u32,
    })
}

/// Logical desktop rectangle of one of Omakai's own layer-shell overlay surfaces
/// (from Hyprland `j/layers`), used to refuse agent-initiated pointer input targeting
/// Omakai's own capsule, approval card, or overlay.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OverlayRect {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

impl OverlayRect {
    /// True when logical desktop coordinate `(lx, ly)` lands inside this rectangle.
    pub fn contains(self, lx: f64, ly: f64) -> bool {
        if self.width == 0 || self.height == 0 || !lx.is_finite() || !ly.is_finite() {
            return false;
        }
        let x0 = self.x as f64;
        let y0 = self.y as f64;
        let x1 = x0 + self.width as f64;
        let y1 = y0 + self.height as f64;
        lx >= x0 && lx < x1 && ly >= y0 && ly < y1
    }
}

/// Find the monitor containing `win`'s center (falling back to the focused or first monitor)
/// and return `(monitor, x0, y0, x1, y1)` where `x0..x1` and `y0..y1` are the window bounds
/// normalized into `0..=1000` on that monitor.
pub fn window_monitor_bounds<'a>(
    win: &WindowInfo,
    monitors: &'a [MonitorInfo],
) -> Result<(&'a MonitorInfo, f64, f64, f64, f64)> {
    if monitors.is_empty() {
        bail!("No active monitors reported by Hyprland.");
    }
    let cx = win.x as f64 + (win.width.max(0) as f64) / 2.0;
    let cy = win.y as f64 + (win.height.max(0) as f64) / 2.0;
    let mon = monitors
        .iter()
        .find(|m| {
            let mx = m.x as f64;
            let my = m.y as f64;
            cx >= mx && cx < mx + m.logical_width() && cy >= my && cy < my + m.logical_height()
        })
        .or_else(|| monitors.iter().find(|m| m.focused))
        .or_else(|| monitors.first())
        .ok_or_else(|| anyhow::anyhow!("No active monitors reported by Hyprland."))?;

    let mw = mon.logical_width().max(1.0);
    let mh = mon.logical_height().max(1.0);
    let x0 = ((win.x as f64 - mon.x as f64) / mw * 1000.0).clamp(0.0, 1000.0);
    let y0 = ((win.y as f64 - mon.y as f64) / mh * 1000.0).clamp(0.0, 1000.0);
    let x1 = (((win.x + win.width) as f64 - mon.x as f64) / mw * 1000.0).clamp(0.0, 1000.0);
    let y1 = (((win.y + win.height) as f64 - mon.y as f64) / mh * 1000.0).clamp(0.0, 1000.0);
    Ok((mon, x0, y0, x1, y1))
}

/// Compute clamped normalized `0..=1000` crop bounds `(x0, y0, x1, y1)` centered around
/// `(x_norm, y_norm)` with half-width `radius` (preserving `2 * radius` span near edges).
pub fn crop_region_bounds(x_norm: f64, y_norm: f64, radius: f64) -> (f64, f64, f64, f64) {
    let span = (2.0 * radius).clamp(1.0, 1000.0);
    let half = span / 2.0;
    let x0 = (x_norm - half).clamp(0.0, 1000.0 - span);
    let y0 = (y_norm - half).clamp(0.0, 1000.0 - span);
    let x1 = (x0 + span).min(1000.0);
    let y1 = (y0 + span).min(1000.0);
    (x0, y0, x1, y1)
}

/// Convert a normalized `0..=1000` box on `monitor` into a compositor logical [`CaptureRect`].
pub fn normalized_box_to_rect(
    x0_norm: f64,
    y0_norm: f64,
    x1_norm: f64,
    y1_norm: f64,
    monitor: &MonitorInfo,
) -> CaptureRect {
    let mw = monitor.logical_width().max(1.0);
    let mh = monitor.logical_height().max(1.0);
    let lx0 = ((x0_norm / 1000.0) * mw).floor().clamp(0.0, (mw - 1.0).max(0.0));
    let ly0 = ((y0_norm / 1000.0) * mh).floor().clamp(0.0, (mh - 1.0).max(0.0));
    let lx1 = ((x1_norm / 1000.0) * mw).ceil().clamp(lx0 + 1.0, mw);
    let ly1 = ((y1_norm / 1000.0) * mh).ceil().clamp(ly0 + 1.0, mh);
    CaptureRect {
        x: monitor.x + lx0 as i32,
        y: monitor.y + ly0 as i32,
        width: (lx1 - lx0).round().max(1.0) as u32,
        height: (ly1 - ly0).round().max(1.0) as u32,
    }
}

/// Validate a Hyprland window address (`0x` followed by 1..=20 hex digits).
pub fn validate_window_address(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    let hex = trimmed.strip_prefix("0x").ok_or_else(|| {
        anyhow::anyhow!("Window address `{trimmed}` must start with `0x` (use `computer__windows` to list addresses).")
    })?;
    if hex.is_empty() || hex.len() > 20 || !hex.chars().all(|c| c.is_ascii_hexdigit()) {
        bail!("Invalid window address `{trimmed}`.");
    }
    Ok(format!("0x{}", hex.to_ascii_lowercase()))
}

/// Map normalized `0..=1000` coordinates on `target_monitor` (or the focused monitor) into
/// compositor virtual-desktop [`AbsPoint`] coordinates for `zwlr_virtual_pointer_v1`.
///
/// Coordinates are clamped strictly inside the selected monitor's logical bounds
/// (`0..=floor(logical_width) - 1`, `0..=floor(logical_height) - 1`) before offsetting
/// into full-desktop coordinates so `x = 1000` on a non-final monitor never spills onto
/// a neighboring monitor.
pub fn normalized_to_abs(
    x_norm: f64,
    y_norm: f64,
    monitors: &[MonitorInfo],
    target_monitor: Option<&str>,
) -> Result<(AbsPoint, MonitorInfo)> {
    if !x_norm.is_finite() || !y_norm.is_finite() {
        bail!("Coordinates must be finite numbers in 0..=1000.");
    }
    if !(0.0..=1000.0).contains(&x_norm) || !(0.0..=1000.0).contains(&y_norm) {
        bail!("Coordinates ({x_norm:.1}, {y_norm:.1}) are out of range; use normalized 0..=1000 values.");
    }
    if monitors.is_empty() {
        bail!("No active monitors reported by Hyprland.");
    }

    let monitor = select_monitor(monitors, target_monitor)?;
    let (min_x, min_y, extent_x, extent_y) = desktop_bounds(monitors);

    let mon_w = monitor.logical_width();
    let mon_h = monitor.logical_height();
    let max_local_x = (mon_w.floor() - 1.0).max(0.0);
    let max_local_y = (mon_h.floor() - 1.0).max(0.0);

    let local_x = ((x_norm / 1000.0) * mon_w).round().clamp(0.0, max_local_x);
    let local_y = ((y_norm / 1000.0) * mon_h).round().clamp(0.0, max_local_y);

    let gx = (monitor.x as f64 - min_x) + local_x;
    let gy = (monitor.y as f64 - min_y) + local_y;

    let x = gx.round().clamp(0.0, extent_x.saturating_sub(1) as f64) as u32;
    let y = gy.round().clamp(0.0, extent_y.saturating_sub(1) as f64) as u32;

    Ok((AbsPoint { x, y, extent_x, extent_y }, monitor.clone()))
}

/// Select the named monitor, or fall back to the focused monitor, or the first monitor.
pub fn select_monitor<'a>(monitors: &'a [MonitorInfo], name: Option<&str>) -> Result<&'a MonitorInfo> {
    if let Some(wanted) = name.map(str::trim).filter(|s| !s.is_empty()) {
        monitors.iter().find(|m| m.name == wanted).ok_or_else(|| {
            let avail: Vec<&str> = monitors.iter().map(|m| m.name.as_str()).collect();
            anyhow::anyhow!("Unknown monitor `{wanted}`. Available monitors: {}", avail.join(", "))
        })
    } else {
        monitors
            .iter()
            .find(|m| m.focused)
            .or_else(|| monitors.first())
            .ok_or_else(|| anyhow::anyhow!("No active monitors reported by Hyprland."))
    }
}

async fn query_desktop_state_with<F, Fut>(mut run: F) -> Result<DesktopState>
where
    F: FnMut(&[&str]) -> Fut,
    Fut: std::future::Future<Output = Result<String>>,
{
    let monitors_json = run(&["-j", "monitors"]).await?;
    let monitors = parse_monitors_json(&monitors_json)?;

    let active_json = run(&["-j", "activewindow"]).await.unwrap_or_default();
    let active_window = parse_active_window_json(&active_json);

    let clients_json = run(&["-j", "clients"]).await?;
    let active_addr = active_window.as_ref().map(|w| w.address.as_str());
    let windows = parse_clients_json(&clients_json, active_addr);

    Ok(DesktopState { monitors, active_window, windows })
}

/// Query Hyprland monitors, active window, and open windows via `hyprctl -j`.
pub async fn query_desktop_state() -> Result<DesktopState> {
    query_desktop_state_with(|args| {
        let owned: Vec<&'static str> = match args {
            ["-j", "monitors"] => vec!["-j", "monitors"],
            ["-j", "activewindow"] => vec!["-j", "activewindow"],
            ["-j", "clients"] => vec!["-j", "clients"],
            _ => unreachable!("unexpected hyprctl query"),
        };
        async move { run_hyprctl(&owned).await }
    })
    .await
}

/// Focus a Hyprland window by validated hex address (`0x...`).
pub async fn focus_window(address: &str) -> Result<()> {
    let valid = validate_window_address(address)?;
    let arg = format!("address:{valid}");
    run_hyprctl(&["dispatch", "focuswindow", &arg]).await?;
    Ok(())
}

/// Parse Hyprland `j/cursorpos` JSON (`{"x": 432, "y": 785}`) into logical compositor coordinates.
pub fn parse_cursor_logical_json(raw: &str) -> Option<(f64, f64)> {
    let val: serde_json::Value = serde_json::from_str(raw).ok()?;
    let cx = val.get("x")?.as_f64()?;
    let cy = val.get("y")?.as_f64()?;
    if !cx.is_finite() || !cy.is_finite() {
        return None;
    }
    Some((cx, cy))
}

/// Parse `hyprctl -j cursorpos` (`{"x": 432, "y": 785}`) into virtual-desktop [`AbsPoint`].
pub fn parse_cursor_pos_json(
    raw: &str,
    min_x: f64,
    min_y: f64,
    extent_x: u32,
    extent_y: u32,
) -> Option<AbsPoint> {
    if extent_x == 0 || extent_y == 0 {
        return None;
    }
    let (cx, cy) = parse_cursor_logical_json(raw)?;
    let x = (cx - min_x).round().clamp(0.0, extent_x.saturating_sub(1) as f64) as u32;
    let y = (cy - min_y).round().clamp(0.0, extent_y.saturating_sub(1) as f64) as u32;
    Some(AbsPoint { x, y, extent_x, extent_y })
}

/// Candidate Hyprland command Unix sockets in priority order:
/// 1. `$XDG_RUNTIME_DIR/hypr/$HYPRLAND_INSTANCE_SIGNATURE/.socket.sock` if present,
/// 2. Any `$XDG_RUNTIME_DIR/hypr/*/.socket.sock` sorted newest-modified first so a stale
///    `HYPRLAND_INSTANCE_SIGNATURE` falls back to the live compositor instance.
pub fn resolve_hyprland_socket_candidates_in(
    runtime_dir: &Path,
    instance_sig: Option<&OsStr>,
) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let hypr_dir = runtime_dir.join("hypr");
    let mut env_sock = None;
    if let Some(sig) = instance_sig.filter(|v| !v.is_empty()) {
        let sock = hypr_dir.join(sig).join(".socket.sock");
        if sock.exists() {
            env_sock = Some(sock.clone());
            out.push(sock);
        }
    }
    if let Ok(entries) = std::fs::read_dir(&hypr_dir) {
        let mut scanned: Vec<(std::time::SystemTime, PathBuf)> = entries
            .flatten()
            .map(|e| e.path().join(".socket.sock"))
            .filter(|p| p.exists() && env_sock.as_ref() != Some(p))
            .map(|p| {
                let mtime = std::fs::metadata(&p)
                    .and_then(|m| m.modified())
                    .unwrap_or(std::time::UNIX_EPOCH);
                (mtime, p)
            })
            .collect();
        scanned.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        out.extend(scanned.into_iter().map(|(_, p)| p));
    }
    out
}

/// Resolve the preferred Hyprland command Unix socket in `runtime_dir`, falling back from a
/// stale or unset `instance_sig` to the newest socket under `runtime_dir/hypr/*/.socket.sock`.
pub fn resolve_hyprland_socket_in(runtime_dir: &Path, instance_sig: Option<&OsStr>) -> Option<PathBuf> {
    resolve_hyprland_socket_candidates_in(runtime_dir, instance_sig)
        .into_iter()
        .next()
}

/// Resolve the Hyprland command Unix socket (`$XDG_RUNTIME_DIR/hypr/$HYPRLAND_INSTANCE_SIGNATURE/.socket.sock`),
/// falling back to scanning `$XDG_RUNTIME_DIR/hypr/*/.socket.sock` if the env signature is stale or unset.
pub fn resolve_hyprland_socket() -> Option<PathBuf> {
    let runtime_dir = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|p| !p.as_os_str().is_empty())?;
    let sig = std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE");
    resolve_hyprland_socket_in(&runtime_dir, sig.as_deref())
}

fn resolve_hyprland_socket_candidates() -> Vec<PathBuf> {
    let Some(runtime_dir) = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|p| !p.as_os_str().is_empty())
    else {
        return Vec::new();
    };
    let sig = std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE");
    resolve_hyprland_socket_candidates_in(&runtime_dir, sig.as_deref())
}

/// Query a Hyprland Unix socket synchronously with a short timeout (`<= 100 ms`).
/// Returns `None` cleanly if the socket is absent, unreachable, or times out.
#[cfg(unix)]
pub fn query_hyprland_socket_sync(path: &Path, command: &str, timeout: Duration) -> Option<String> {
    use std::io::{Read, Write};
    use std::os::unix::net::UnixStream;

    let mut stream = UnixStream::connect(path).ok()?;
    let bounded = timeout.min(Duration::from_millis(100));
    let _ = stream.set_read_timeout(Some(bounded));
    let _ = stream.set_write_timeout(Some(bounded));
    stream.write_all(command.as_bytes()).ok()?;
    let mut buf = Vec::with_capacity(128);
    stream.read_to_end(&mut buf).ok()?;
    String::from_utf8(buf).ok()
}

#[cfg(not(unix))]
pub fn query_hyprland_socket_sync(_path: &Path, _command: &str, _timeout: Duration) -> Option<String> {
    None
}

/// Query logical cursor coordinates `(x, y)` directly from a given Hyprland Unix socket path.
pub fn query_cursor_logical_from_socket(path: &Path) -> Option<(f64, f64)> {
    let raw = query_hyprland_socket_sync(path, "j/cursorpos", HYPR_SOCKET_TIMEOUT)?;
    parse_cursor_logical_json(&raw)
}

/// Fast synchronous cursor query directly over Hyprland's Unix socket (never spawns `hyprctl`).
/// Safe for use inside hot Bézier pointer loops and interference checks.
pub fn query_cursor_logical_sync() -> Option<(f64, f64)> {
    let path = resolve_hyprland_socket()?;
    query_cursor_logical_from_socket(&path)
}

/// Query the live desktop cursor position using the explicit virtual-desktop origin
/// `(min_x, min_y)` and extents. Uses the fast Hyprland Unix socket first (`<= 80 ms`),
/// falling back to `hyprctl -j cursorpos` only if socket connect is unavailable.
pub async fn query_cursor_pos(min_x: f64, min_y: f64, extent_x: u32, extent_y: u32) -> Option<AbsPoint> {
    #[cfg(unix)]
    if let Some(path) = resolve_hyprland_socket() {
        let sock_res = tokio::time::timeout(HYPR_SOCKET_TIMEOUT, async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            use tokio::net::UnixStream;
            let mut stream = UnixStream::connect(&path).await.ok()?;
            stream.write_all(b"j/cursorpos").await.ok()?;
            let mut buf = Vec::with_capacity(128);
            stream.read_to_end(&mut buf).await.ok()?;
            String::from_utf8(buf).ok()
        })
        .await;
        if let Ok(Some(raw)) = sock_res {
            return parse_cursor_pos_json(&raw, min_x, min_y, extent_x, extent_y);
        }
    }

    let raw = run_hyprctl(&["-j", "cursorpos"]).await.ok()?;
    parse_cursor_pos_json(&raw, min_x, min_y, extent_x, extent_y)
}

/// True when a Hyprland layer-shell namespace belongs to Omakai's interactive overlay surfaces
/// or the Omarchy bar/popups hosting Omakai's bar widget (which includes a 1-click `bypass` toggle).
///
/// The visual-only full-screen click-through surface (`"omakai-desktop-overlay"`, which always
/// uses an empty input mask and `WlrKeyboardFocus.None`) is intentionally excluded so it does
/// not block clicks on underlying applications.
pub fn is_protected_layer_namespace(ns: &str) -> bool {
    let ns_lower = ns.trim().to_ascii_lowercase();
    if ns_lower.is_empty() || ns_lower == "omakai-desktop-overlay" {
        return false;
    }
    ns_lower == "omakai"
        || ns_lower.starts_with("omakai-")
        || ns_lower == "omarchy-bar"
        || ns_lower.starts_with("omarchy-bar-")
        || ns_lower.starts_with("omarchy-bar_")
        || ns_lower.starts_with("omarchy-popup")
        || ns_lower.starts_with("omarchy-panel")
        || ns_lower.starts_with("quickshell-omakai")
}

/// Parse Hyprland `j/layers` JSON into logical [`OverlayRect`]s for protected interactive
/// layer-shell surfaces (`"omarchy-bar"`, bar popups, `"omakai-desktop-capsule"`,
/// `"omakai-desktop-approval"`, `"omakai-desktop-mode-menu"`, and any other `"omakai-*"`
/// surface except click-through `"omakai-desktop-overlay"`).
pub fn parse_own_overlay_rects_json(raw: &str) -> Result<Vec<OverlayRect>> {
    let val: serde_json::Value =
        serde_json::from_str(raw).context("Invalid JSON returned by Hyprland `j/layers`.")?;
    let Some(monitors) = val.as_object() else {
        bail!("Unexpected Hyprland `j/layers` payload (expected JSON object).");
    };
    let mut rects = Vec::new();
    for mon in monitors.values() {
        let Some(levels) = mon.get("levels").and_then(|l| l.as_object()) else {
            continue;
        };
        for surfaces in levels.values() {
            let Some(list) = surfaces.as_array() else {
                continue;
            };
            for surface in list {
                let Some(ns) = surface.get("namespace").and_then(|v| v.as_str()) else {
                    continue;
                };
                if !is_protected_layer_namespace(ns) {
                    continue;
                }
                let Some(x) = surface.get("x").and_then(|v| v.as_i64()) else {
                    continue;
                };
                let Some(y) = surface.get("y").and_then(|v| v.as_i64()) else {
                    continue;
                };
                let w = surface
                    .get("w")
                    .or_else(|| surface.get("width"))
                    .and_then(|v| v.as_i64())
                    .unwrap_or(0);
                let h = surface
                    .get("h")
                    .or_else(|| surface.get("height"))
                    .and_then(|v| v.as_i64())
                    .unwrap_or(0);
                if w <= 0 || h <= 0 {
                    continue;
                }
                rects.push(OverlayRect {
                    x: x.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32,
                    y: y.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32,
                    width: w.min(i64::from(u32::MAX)) as u32,
                    height: h.min(i64::from(u32::MAX)) as u32,
                });
            }
        }
    }
    Ok(rects)
}

/// Fast async query of Omakai's own interactive layer-shell rects over a specific Hyprland Unix
/// socket (`j/layers`, timeout `<= 80 ms`). Fails closed (`Err`) on socket error, timeout, or
/// invalid JSON so the caller does not dispatch clicks blindly when surface bounds are unknown.
pub async fn query_own_overlay_rects_from_socket(path: &Path) -> Result<Vec<OverlayRect>> {
    #[cfg(unix)]
    {
        let path = path.to_path_buf();
        let sock_res = tokio::time::timeout(HYPR_SOCKET_TIMEOUT, async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            use tokio::net::UnixStream;
            let mut stream = UnixStream::connect(&path)
                .await
                .with_context(|| format!("Could not connect to Hyprland socket {}", path.display()))?;
            stream
                .write_all(b"j/layers")
                .await
                .context("Failed writing `j/layers` to Hyprland socket.")?;
            let mut buf = Vec::with_capacity(1024);
            stream
                .read_to_end(&mut buf)
                .await
                .context("Failed reading `j/layers` from Hyprland socket.")?;
            String::from_utf8(buf).context("Hyprland `j/layers` returned non-UTF-8 bytes.")
        })
        .await
        .map_err(|_| anyhow::anyhow!("Hyprland `j/layers` query timed out."))??;
        parse_own_overlay_rects_json(&sock_res)
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        Ok(Vec::new())
    }
}

/// Query protected layer-shell rects in a given `runtime_dir` and optional `instance_sig`.
/// Falls back across `$XDG_RUNTIME_DIR/hypr/*/.socket.sock` if `instance_sig` is stale, and
/// fails CLOSED (`Err`) when no live Hyprland socket can be resolved or queried.
pub async fn query_own_overlay_rects_in(
    runtime_dir: &Path,
    instance_sig: Option<&OsStr>,
) -> Result<Vec<OverlayRect>> {
    let candidates = resolve_hyprland_socket_candidates_in(runtime_dir, instance_sig);
    if candidates.is_empty() {
        bail!(
            "No Hyprland command socket found under `{}` (cannot verify protected overlay bounds).",
            runtime_dir.join("hypr").display()
        );
    }
    let mut last_err = None;
    for path in candidates {
        match query_own_overlay_rects_from_socket(&path).await {
            Ok(rects) => return Ok(rects),
            Err(err) => last_err = Some(err),
        }
    }
    Err(last_err.unwrap_or_else(|| anyhow::anyhow!("Could not query any live Hyprland socket.")))
}

/// Fast async query of protected layer-shell rects via Hyprland's command Unix socket
/// (`j/layers`, `<= 80 ms` timeout). Falls back from a stale `HYPRLAND_INSTANCE_SIGNATURE` to
/// live sockets under `$XDG_RUNTIME_DIR/hypr/*/.socket.sock` and fails CLOSED (`Err`) when no
/// live Hyprland socket can be resolved.
pub async fn query_own_overlay_rects() -> Result<Vec<OverlayRect>> {
    let candidates = resolve_hyprland_socket_candidates();
    if candidates.is_empty() {
        bail!("Could not resolve a live Hyprland command socket to verify protected overlay bounds.");
    }
    let mut last_err = None;
    for path in candidates {
        match query_own_overlay_rects_from_socket(&path).await {
            Ok(rects) => return Ok(rects),
            Err(err) => last_err = Some(err),
        }
    }
    Err(last_err.unwrap_or_else(|| anyhow::anyhow!("Could not query any live Hyprland socket.")))
}

/// Decode raw image bytes (JPEG or PNG), downscale in pure Rust so width is `<= max_width`
/// (preserving aspect ratio) whenever `max_width > 0` and width exceeds it, and return
/// `(jpeg_bytes, width, height)`. Fails on corrupt/unreadable input instead of falling back
/// to unscaled bytes.
pub fn downscale_to_jpeg(raw: &[u8], max_width: u32, quality: u8) -> Result<(Vec<u8>, u32, u32)> {
    if raw.is_empty() {
        bail!("Captured screenshot is empty.");
    }
    let img = image::load_from_memory(raw).context("Could not decode captured screenshot.")?;
    let (orig_w, orig_h) = img.dimensions();
    if orig_w == 0 || orig_h == 0 {
        bail!("Captured screenshot has zero dimensions.");
    }

    let clamped_quality = quality.clamp(30, 95);
    let is_jpeg = raw.len() >= 3 && raw[0] == 0xFF && raw[1] == 0xD8 && raw[2] == 0xFF;

    if max_width > 0 && orig_w > max_width {
        let new_w = max_width;
        let new_h = ((orig_h as f64) * (new_w as f64) / (orig_w as f64)).round().max(1.0) as u32;
        let resized = img.resize_exact(new_w, new_h, FilterType::Triangle);
        let bytes = encode_rgb_jpeg(&resized.to_rgb8(), clamped_quality)?;
        Ok((bytes, new_w, new_h))
    } else if is_jpeg {
        Ok((raw.to_vec(), orig_w, orig_h))
    } else {
        let bytes = encode_rgb_jpeg(&img.to_rgb8(), clamped_quality)?;
        Ok((bytes, orig_w, orig_h))
    }
}

fn encode_rgb_jpeg(rgb: &image::RgbImage, quality: u8) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    let mut encoder = JpegEncoder::new_with_quality(&mut out, quality);
    encoder.encode_image(rgb).context("Failed to encode resized screenshot as JPEG.")?;
    if out.is_empty() {
        bail!("JPEG encoder produced an empty screenshot.");
    }
    Ok(out)
}

/// Capture a full-monitor JPEG screenshot of `monitor` (or the focused/full desktop) using
/// `grim`, returning both the bounded model-facing [`CapturedScreen`] (`<= max_width`) and the
/// native-resolution raw bytes prior to downscaling.
pub async fn capture_native_and_downscaled(
    monitor: Option<&str>,
    max_width: u32,
    quality: u8,
) -> Result<CapturedFrame> {
    let state = query_desktop_state().await.ok();
    let chosen = state
        .as_ref()
        .and_then(|s| select_monitor(&s.monitors, monitor).ok().cloned());

    let clamped_quality = quality.clamp(30, 95);
    let mut cmd = Command::new("grim");
    apply_wayland_env(&mut cmd);
    cmd.args(["-t", "jpeg", "-q", &clamped_quality.to_string()]);
    let output_monitor = monitor
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| chosen.as_ref().map(|m| m.name.clone()));
    if let Some(ref mon) = output_monitor {
        cmd.args(["-o", mon]);
    }
    cmd.arg("-")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    let out = cmd.output().await.context("Could not run `grim`. Install `grim` to take Wayland screenshots.")?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        bail!("`grim` failed ({}): {}", out.status, stderr);
    }
    if out.stdout.is_empty() {
        bail!("`grim` returned an empty screenshot.");
    }

    let raw = Arc::new(out.stdout);
    let raw_for_resize = raw.clone();
    let (bytes, width, height) = tokio::task::spawn_blocking(move || {
        downscale_to_jpeg(&raw_for_resize, max_width, clamped_quality)
    })
    .await
    .context("Screenshot resize task panicked.")??;

    Ok(CapturedFrame {
        screen: CapturedScreen { bytes, mime: "image/jpeg", width, height, monitor: output_monitor },
        native_bytes: raw,
    })
}

/// Capture a JPEG screenshot of `monitor` (or the focused/full desktop) using `grim`
/// and bound its width to `<= max_width` in-process using pure-Rust resizing.
pub async fn capture_jpeg(
    monitor: Option<&str>,
    max_width: u32,
    quality: u8,
) -> Result<CapturedScreen> {
    Ok(capture_native_and_downscaled(monitor, max_width, quality).await?.screen)
}

/// Capture a JPEG screenshot of a specific logical rectangle (`grim -g "<x>,<y> <w>x<h>"`).
/// If `max_width > 0`, downscales in-process so width is `<= max_width`.
pub async fn capture_region_jpeg(
    rect: CaptureRect,
    max_width: u32,
    quality: u8,
) -> Result<CapturedScreen> {
    let clamped_quality = quality.clamp(30, 95);
    let geom = rect.to_grim_geometry();
    let mut cmd = Command::new("grim");
    apply_wayland_env(&mut cmd);
    cmd.args(["-t", "jpeg", "-q", &clamped_quality.to_string(), "-g", &geom, "-"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    let out = cmd
        .output()
        .await
        .context("Could not run `grim`. Install `grim` to take Wayland screenshots.")?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        bail!("`grim -g {geom}` failed ({}): {}", out.status, stderr);
    }
    if out.stdout.is_empty() {
        bail!("`grim -g {geom}` returned an empty screenshot.");
    }

    let raw = out.stdout;
    let (bytes, width, height) = tokio::task::spawn_blocking(move || {
        downscale_to_jpeg(&raw, max_width, clamped_quality)
    })
    .await
    .context("Screenshot resize task panicked.")??;

    Ok(CapturedScreen { bytes, mime: "image/jpeg", width, height, monitor: None })
}

/// Produce a `512×512` native-detail JPEG around normalized `(x0_norm..x1_norm, y0_norm..y1_norm)`
/// and draw subtle outer-edge `0..1000` tick marks + major labels so small VLMs can pinpoint
/// tiny UI targets accurately without obscuring the interior image.
///
/// When `crop_from_full` is `true`, `raw` is treated as a full-monitor image and cropped first;
/// when `false`, `raw` is already the captured sub-rectangle from `grim -g`.
pub fn render_crop_512(
    raw: &[u8],
    x0_norm: f64,
    y0_norm: f64,
    x1_norm: f64,
    y1_norm: f64,
    crop_from_full: bool,
    quality: u8,
) -> Result<Vec<u8>> {
    if raw.is_empty() {
        bail!("Captured crop image is empty.");
    }
    let img = image::load_from_memory(raw).context("Could not decode captured crop image.")?;
    let (orig_w, orig_h) = img.dimensions();
    if orig_w == 0 || orig_h == 0 {
        bail!("Captured crop image has zero dimensions.");
    }

    let sub = if crop_from_full {
        let px0 = ((x0_norm / 1000.0) * (orig_w as f64)).floor().clamp(0.0, (orig_w - 1) as f64) as u32;
        let py0 = ((y0_norm / 1000.0) * (orig_h as f64)).floor().clamp(0.0, (orig_h - 1) as f64) as u32;
        let px1 = ((x1_norm / 1000.0) * (orig_w as f64)).ceil().clamp((px0 + 1) as f64, orig_w as f64) as u32;
        let py1 = ((y1_norm / 1000.0) * (orig_h as f64)).ceil().clamp((py0 + 1) as f64, orig_h as f64) as u32;
        img.crop_imm(px0, py0, (px1 - px0).max(1), (py1 - py0).max(1))
    } else {
        img
    };

    let mut rgb = sub
        .resize_exact(CROP_OUTPUT_SIZE, CROP_OUTPUT_SIZE, FilterType::Triangle)
        .to_rgb8();
    draw_outer_edge_ticks(&mut rgb, x0_norm, y0_norm, x1_norm, y1_norm);
    encode_rgb_jpeg(&rgb, quality.clamp(30, 95))
}

fn blend_pixel(rgb: &mut image::RgbImage, x: u32, y: u32, color: [u8; 3], alpha: f32) {
    if x >= rgb.width() || y >= rgb.height() {
        return;
    }
    let p = rgb.get_pixel_mut(x, y);
    let inv = 1.0 - alpha;
    p[0] = ((p[0] as f32) * inv + (color[0] as f32) * alpha).round().clamp(0.0, 255.0) as u8;
    p[1] = ((p[1] as f32) * inv + (color[1] as f32) * alpha).round().clamp(0.0, 255.0) as u8;
    p[2] = ((p[2] as f32) * inv + (color[2] as f32) * alpha).round().clamp(0.0, 255.0) as u8;
}

/// 3x5 bitmap glyphs for ASCII digits `0..=9` (3 bits wide × 5 rows, MSB left).
const DIGIT_GLYPHS: [[u8; 5]; 10] = [
    [0b111, 0b101, 0b101, 0b101, 0b111], // 0
    [0b010, 0b110, 0b010, 0b010, 0b111], // 1
    [0b111, 0b001, 0b111, 0b100, 0b111], // 2
    [0b111, 0b001, 0b111, 0b001, 0b111], // 3
    [0b101, 0b101, 0b111, 0b001, 0b001], // 4
    [0b111, 0b100, 0b111, 0b001, 0b111], // 5
    [0b111, 0b100, 0b111, 0b101, 0b111], // 6
    [0b111, 0b001, 0b010, 0b010, 0b010], // 7
    [0b111, 0b101, 0b111, 0b101, 0b111], // 8
    [0b111, 0b101, 0b111, 0b001, 0b111], // 9
];

fn draw_tiny_number(rgb: &mut image::RgbImage, mut x: u32, y: u32, value: u32) {
    let text = value.to_string();
    let total_w = (text.len() as u32) * 4;
    // Subtle dark pill behind the tiny outer-edge label so digits stay legible on light UIs.
    for dy in 0..7u32 {
        for dx in 0..(total_w + 1) {
            blend_pixel(rgb, x.saturating_add(dx).saturating_sub(1), y.saturating_add(dy).saturating_sub(1), [12, 16, 24], 0.62);
        }
    }
    for ch in text.bytes() {
        if let Some(d) = (ch as char).to_digit(10) {
            let glyph = DIGIT_GLYPHS[d as usize];
            for (row, bits) in glyph.iter().enumerate() {
                for col in 0..3u32 {
                    if (bits >> (2 - col)) & 1 == 1 {
                        blend_pixel(rgb, x + col, y + row as u32, [235, 248, 255], 0.9);
                    }
                }
            }
            x = x.saturating_add(4);
        }
    }
}

fn draw_outer_edge_ticks(rgb: &mut image::RgbImage, x0: f64, y0: f64, x1: f64, y1: f64) {
    let w = rgb.width();
    let h = rgb.height();
    let span_x = (x1 - x0).max(1.0);
    let span_y = (y1 - y0).max(1.0);
    let tick_fg = [235, 248, 255];
    let tick_bg = [12, 16, 24];

    // Minor ticks every 25 normalized units, major ticks every 50, numeric labels every 100.
    let start_x = ((x0 / 25.0).ceil() as i32 * 25).max(0);
    let end_x = ((x1 / 25.0).floor() as i32 * 25).min(1000);
    let mut tx = start_x;
    while tx <= end_x {
        let frac = ((tx as f64) - x0) / span_x;
        let px = (frac * (w.saturating_sub(1) as f64)).round().clamp(0.0, (w - 1) as f64) as u32;
        let major = tx % 50 == 0;
        let len = if major { 9u32 } else { 5u32 };
        for d in 0..len {
            // Top edge + bottom edge, with 1px dark contrast shadow beside the light tick.
            blend_pixel(rgb, px, d, tick_fg, 0.85);
            blend_pixel(rgb, px.saturating_add(1), d, tick_bg, 0.55);
            blend_pixel(rgb, px, h.saturating_sub(1 + d), tick_fg, 0.85);
            blend_pixel(rgb, px.saturating_add(1), h.saturating_sub(1 + d), tick_bg, 0.55);
        }
        if tx % 100 == 0 && px >= 10 && px + 18 < w {
            draw_tiny_number(rgb, px.saturating_sub(6), 11, tx as u32);
        }
        tx += 25;
    }

    let start_y = ((y0 / 25.0).ceil() as i32 * 25).max(0);
    let end_y = ((y1 / 25.0).floor() as i32 * 25).min(1000);
    let mut ty = start_y;
    while ty <= end_y {
        let frac = ((ty as f64) - y0) / span_y;
        let py = (frac * (h.saturating_sub(1) as f64)).round().clamp(0.0, (h - 1) as f64) as u32;
        let major = ty % 50 == 0;
        let len = if major { 9u32 } else { 5u32 };
        for d in 0..len {
            // Left edge + right edge.
            blend_pixel(rgb, d, py, tick_fg, 0.85);
            blend_pixel(rgb, d, py.saturating_add(1), tick_bg, 0.55);
            blend_pixel(rgb, w.saturating_sub(1 + d), py, tick_fg, 0.85);
            blend_pixel(rgb, w.saturating_sub(1 + d), py.saturating_add(1), tick_bg, 0.55);
        }
        if ty % 100 == 0 && py >= 12 && py + 12 < h {
            draw_tiny_number(rgb, 11, py.saturating_sub(2), ty as u32);
        }
        ty += 25;
    }
}

async fn run_hyprctl(args: &[&str]) -> Result<String> {
    let mut cmd = Command::new("hyprctl");
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    apply_hyprland_env(&mut cmd);
    let out = cmd.output().await.context("Could not run `hyprctl`. Computer use needs a running Hyprland session.")?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        bail!("`hyprctl {}` failed ({}): {}", args.join(" "), out.status, stderr);
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn apply_hyprland_env(cmd: &mut Command) {
    let Some(runtime_dir) = std::env::var_os("XDG_RUNTIME_DIR")
        .map(std::path::PathBuf::from)
        .filter(|p| !p.as_os_str().is_empty())
    else {
        return;
    };
    let current = std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE").filter(|v| !v.is_empty());
    if let Some(ref sig) = current
        && runtime_dir.join("hypr").join(sig).join(".socket.sock").exists()
    {
        return;
    }
    if let Some(sock) = resolve_hyprland_socket_in(&runtime_dir, current.as_deref())
        && let Some(sig) = sock.parent().and_then(|p| p.file_name())
    {
        cmd.env("HYPRLAND_INSTANCE_SIGNATURE", sig);
    }
}

pub fn parse_monitors_json(raw: &str) -> Result<Vec<MonitorInfo>> {
    let vals: Vec<serde_json::Value> = serde_json::from_str(raw).context("Invalid JSON from `hyprctl -j monitors`.")?;
    let mut out = Vec::with_capacity(vals.len());
    for v in vals {
        let name = v.get("name").and_then(|s| s.as_str()).unwrap_or("").to_string();
        if name.is_empty() {
            continue;
        }
        let active_workspace = v
            .get("activeWorkspace")
            .and_then(|w| {
                w.get("name")
                    .and_then(|s| s.as_str())
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .or_else(|| {
                        w.get("id")
                            .and_then(|n| n.as_i64())
                            .filter(|&id| id != 0)
                            .map(|n| n.to_string())
                    })
            })
            .unwrap_or_default();
        let special_workspace = v
            .get("specialWorkspace")
            .and_then(|w| {
                w.get("name")
                    .and_then(|s| s.as_str())
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
            })
            .unwrap_or_default();
        out.push(MonitorInfo {
            name,
            x: v.get("x").and_then(|n| n.as_i64()).unwrap_or(0) as i32,
            y: v.get("y").and_then(|n| n.as_i64()).unwrap_or(0) as i32,
            width: v.get("width").and_then(|n| n.as_u64()).unwrap_or(0) as u32,
            height: v.get("height").and_then(|n| n.as_u64()).unwrap_or(0) as u32,
            scale: v.get("scale").and_then(|n| n.as_f64()).unwrap_or(1.0),
            transform: v.get("transform").and_then(|n| n.as_i64()).unwrap_or(0) as i32,
            focused: v.get("focused").and_then(|b| b.as_bool()).unwrap_or(false),
            active_workspace,
            special_workspace,
        });
    }
    Ok(out)
}

pub fn parse_active_window_json(raw: &str) -> Option<WindowInfo> {
    let v: serde_json::Value = serde_json::from_str(raw).ok()?;
    parse_window_value(&v, true)
}

pub fn parse_clients_json(raw: &str, active_address: Option<&str>) -> Vec<WindowInfo> {
    let Ok(vals) = serde_json::from_str::<Vec<serde_json::Value>>(raw) else {
        return Vec::new();
    };
    vals.iter()
        .filter_map(|v| {
            let addr = v.get("address").and_then(|s| s.as_str()).unwrap_or("");
            let focused = active_address.is_some_and(|a| !a.is_empty() && a.eq_ignore_ascii_case(addr));
            parse_window_value(v, focused)
        })
        .collect()
}

fn parse_window_value(v: &serde_json::Value, focused: bool) -> Option<WindowInfo> {
    let address = v.get("address").and_then(|s| s.as_str())?.trim().to_string();
    if address.is_empty() || address == "0x0" {
        return None;
    }
    let class = v.get("class").and_then(|s| s.as_str()).unwrap_or("").to_string();
    let title = v.get("title").and_then(|s| s.as_str()).unwrap_or("").to_string();
    let workspace = v
        .get("workspace")
        .and_then(|w| w.get("name").and_then(|s| s.as_str()).map(str::to_string).or_else(|| w.get("id").and_then(|n| n.as_i64()).map(|n| n.to_string())))
        .unwrap_or_default();
    let (x, y) = v
        .get("at")
        .and_then(|a| a.as_array())
        .map(|arr| {
            (
                arr.first().and_then(|n| n.as_i64()).unwrap_or(0) as i32,
                arr.get(1).and_then(|n| n.as_i64()).unwrap_or(0) as i32,
            )
        })
        .unwrap_or((0, 0));
    let (width, height) = v
        .get("size")
        .and_then(|a| a.as_array())
        .map(|arr| {
            (
                arr.first().and_then(|n| n.as_i64()).unwrap_or(0) as i32,
                arr.get(1).and_then(|n| n.as_i64()).unwrap_or(0) as i32,
            )
        })
        .unwrap_or((0, 0));
    let floating = v.get("floating").and_then(|b| b.as_bool()).unwrap_or(false);
    Some(WindowInfo { address, class, title, workspace, x, y, width, height, focused, floating })
}

fn truncate_chars(s: &str, max: usize) -> String {
    match s.char_indices().nth(max) {
        Some((at, _)) => format!("{}...", &s[..at]),
        None => s.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mon(name: &str, pos: (i32, i32), size: (u32, u32), scale: f64, transform: i32, focused: bool) -> MonitorInfo {
        MonitorInfo {
            name: name.into(),
            x: pos.0,
            y: pos.1,
            width: size.0,
            height: size.1,
            scale,
            transform,
            focused,
            active_workspace: String::new(),
            special_workspace: String::new(),
        }
    }

    #[test]
    fn maps_normalized_coords_on_single_and_multi_monitor() {
        let single = vec![mon("Virtual-1", (0, 0), (1280, 800), 1.0, 0, true)];
        let (pt, m) = normalized_to_abs(500.0, 250.0, &single, None).unwrap();
        assert_eq!(m.name, "Virtual-1");
        assert_eq!(pt, AbsPoint { x: 640, y: 200, extent_x: 1280, extent_y: 800 });

        // Multi-monitor with HiDPI scaling on the right monitor.
        let dual = vec![
            mon("DP-1", (0, 0), (1920, 1080), 1.0, 0, false),
            mon("DP-2", (1920, 0), (3840, 2160), 2.0, 0, true),
        ];
        let (pt2, mon2) = normalized_to_abs(500.0, 500.0, &dual, None).unwrap();
        assert_eq!(mon2.name, "DP-2");
        assert_eq!(pt2, AbsPoint { x: 1920 + 960, y: 540, extent_x: 3840, extent_y: 1080 });
    }

    #[test]
    fn clamps_boundary_1000_strictly_inside_selected_monitor() {
        // Two side-by-side monitors plus a stacked monitor below DP-1.
        let mons = vec![
            mon("DP-1", (0, 0), (1920, 1080), 1.0, 0, true),
            mon("DP-2", (1920, 0), (1920, 1080), 1.0, 0, false),
            mon("HDMI-1", (0, 1080), (1920, 1080), 1.0, 0, false),
        ];
        // x=1000, y=1000 on DP-1 MUST stay at (1919, 1079), never spilling onto DP-2 (x=1920) or HDMI-1 (y=1080).
        let (edge, target) = normalized_to_abs(1000.0, 1000.0, &mons, Some("DP-1")).unwrap();
        assert_eq!(target.name, "DP-1");
        assert_eq!(edge, AbsPoint { x: 1919, y: 1079, extent_x: 3840, extent_y: 2160 });

        // Origin (0, 0) on DP-2 lands on the first pixel of DP-2.
        let (dp2_origin, _) = normalized_to_abs(0.0, 0.0, &mons, Some("DP-2")).unwrap();
        assert_eq!(dp2_origin, AbsPoint { x: 1920, y: 0, extent_x: 3840, extent_y: 2160 });

        // Edge (1000, 1000) on DP-2 lands on the last pixel of DP-2.
        let (dp2_edge, _) = normalized_to_abs(1000.0, 1000.0, &mons, Some("DP-2")).unwrap();
        assert_eq!(dp2_edge, AbsPoint { x: 3839, y: 1079, extent_x: 3840, extent_y: 2160 });
    }

    #[test]
    fn handles_negative_origins_fractional_scale_and_rotated_monitors() {
        // Left monitor at negative X and Y with fractional scale 1.5 (2560/1.5 = 1706.67, 1440/1.5 = 960).
        // Middle primary monitor at (0, 0).
        // Right portrait monitor rotated 90 degrees (transform = 1): 1920x1080 becomes 1080x1920 logical.
        let mons = vec![
            mon("DP-1", (-1707, -200), (2560, 1440), 1.5, 0, false),
            mon("DP-2", (0, 0), (1920, 1080), 1.0, 0, true),
            mon("DP-3", (1920, 0), (1920, 1080), 1.0, 1, false),
        ];

        let (min_x, min_y, extent_x, extent_y) = desktop_bounds(&mons);
        assert_eq!(min_x, -1707.0);
        assert_eq!(min_y, -200.0);
        // max_x = 1920 + 1080 = 3000 -> extent_x = 4707; max_y = 1920 -> extent_y = 2120.
        assert_eq!(extent_x, 4707);
        assert_eq!(extent_y, 2120);

        // Fractional-scale monitor: x=1000 stays strictly inside DP-1 (local_x <= 1705 -> global <= 1705 < 1707).
        let (left_edge, _) = normalized_to_abs(1000.0, 1000.0, &mons, Some("DP-1")).unwrap();
        assert_eq!(left_edge, AbsPoint { x: 1705, y: 959, extent_x: 4707, extent_y: 2120 });

        // Primary monitor at (0, 0) shifts by (-min_x, -min_y) = (+1707, +200).
        let (mid_origin, _) = normalized_to_abs(0.0, 0.0, &mons, Some("DP-2")).unwrap();
        assert_eq!(mid_origin, AbsPoint { x: 1707, y: 200, extent_x: 4707, extent_y: 2120 });

        // Rotated monitor DP-3: logical 1080x1920 at x=1920, y=0.
        let (rot_center, _) = normalized_to_abs(500.0, 500.0, &mons, Some("DP-3")).unwrap();
        assert_eq!(rot_center, AbsPoint { x: 1707 + 1920 + 540, y: 200 + 960, extent_x: 4707, extent_y: 2120 });

        let (rot_edge, _) = normalized_to_abs(1000.0, 1000.0, &mons, Some("DP-3")).unwrap();
        assert_eq!(rot_edge, AbsPoint { x: 1707 + 1920 + 1079, y: 200 + 1919, extent_x: 4707, extent_y: 2120 });

        // Verify transform 2 (180°) does NOT swap, while 3 (270°) and 5 (flipped 90°) DO swap.
        assert!(!mon("M", (0, 0), (1920, 1080), 1.0, 2, false).is_rotated());
        assert!(mon("M", (0, 0), (1920, 1080), 1.0, 3, false).is_rotated());
        assert!(mon("M", (0, 0), (1920, 1080), 1.0, 5, false).is_rotated());
        assert!(!mon("M", (0, 0), (1920, 1080), 1.0, 4, false).is_rotated());
    }

    #[test]
    fn downscale_to_jpeg_bounds_4k_and_preserves_small_images() {
        // Generate an in-memory 2048x1024 PNG image (simulating HiDPI/4K capture).
        let big = image::RgbImage::from_fn(2048, 1024, |x, y| {
            image::Rgb([(x % 256) as u8, (y % 256) as u8, 128])
        });
        let mut png_bytes = Vec::new();
        big.write_to(&mut std::io::Cursor::new(&mut png_bytes), image::ImageFormat::Png).unwrap();

        let (scaled, w, h) = downscale_to_jpeg(&png_bytes, 1024, DEFAULT_SCREENSHOT_QUALITY).unwrap();
        assert_eq!((w, h), (1024, 512));
        assert!(scaled.starts_with(&[0xFF, 0xD8, 0xFF]), "output must be valid JPEG");
        let decoded = image::load_from_memory(&scaled).unwrap();
        assert_eq!(decoded.dimensions(), (1024, 512));

        // Downscale a JPEG wider than max_width as well.
        let (re_scaled, w2, h2) = downscale_to_jpeg(&scaled, 512, 74).unwrap();
        assert_eq!((w2, h2), (512, 256));
        assert_eq!(image::load_from_memory(&re_scaled).unwrap().dimensions(), (512, 256));

        // Image already <= max_width keeps its original dimensions.
        let (kept, w3, h3) = downscale_to_jpeg(&re_scaled, 1024, 74).unwrap();
        assert_eq!((w3, h3), (512, 256));
        assert_eq!(kept, re_scaled, "JPEG already within max_width is returned without re-encoding");

        // Corrupt bytes fail rather than falling back to unscaled output.
        assert!(downscale_to_jpeg(b"not an image", 1024, 74).is_err());
        assert!(downscale_to_jpeg(b"", 1024, 74).is_err());
    }

    #[test]
    fn rejects_out_of_range_coords_and_bad_addresses() {
        let mons = vec![mon("DP-1", (0, 0), (1280, 800), 1.0, 0, true)];
        assert!(normalized_to_abs(-1.0, 500.0, &mons, None).is_err());
        assert!(normalized_to_abs(1001.0, 500.0, &mons, None).is_err());
        assert!(normalized_to_abs(f64::NAN, 500.0, &mons, None).is_err());

        assert_eq!(validate_window_address("0x55AB12").unwrap(), "0x55ab12");
        assert!(validate_window_address("55ab12").is_err());
        assert!(validate_window_address("0x123;rm -rf /").is_err());
    }

    #[test]
    fn parses_hyprctl_json() {
        let mons = parse_monitors_json(
            r#"[{"name":"Virtual-1","x":0,"y":0,"width":1280,"height":800,"scale":1.0,"transform":1,"focused":true,"activeWorkspace":{"id":2,"name":"2"},"specialWorkspace":{"id":-98,"name":"special:omakai"}}]"#,
        )
        .unwrap();
        assert_eq!(mons.len(), 1);
        assert_eq!(mons[0].width, 1280);
        assert_eq!(mons[0].transform, 1);
        assert!(mons[0].is_rotated());
        assert_eq!(mons[0].logical_width(), 800.0);
        assert_eq!(mons[0].logical_height(), 1280.0);
        assert_eq!(mons[0].active_workspace, "2");
        assert_eq!(mons[0].special_workspace, "special:omakai");

        let active = parse_active_window_json(
            r#"{"address":"0xabc123","class":"Alacritty","title":"omakai","workspace":{"id":1,"name":"1"},"at":[10,20],"size":[600,400]}"#,
        )
        .unwrap();
        assert_eq!(active.label(), "Alacritty (omakai)");

        let clients = parse_clients_json(
            r#"[{"address":"0xabc123","class":"Alacritty","title":"omakai","workspace":{"id":1,"name":"1"},"at":[10,20],"size":[600,400]}]"#,
            Some("0xABC123"),
        );
        assert_eq!(clients.len(), 1);
        assert!(clients[0].focused);

        let cur = parse_cursor_pos_json(r#"{"x": 432, "y": 785}"#, 0.0, 0.0, 1280, 800).unwrap();
        assert_eq!(cur, AbsPoint { x: 432, y: 785, extent_x: 1280, extent_y: 800 });

        let shifted = parse_cursor_pos_json(r#"{"x": -100, "y": 50}"#, -1920.0, 0.0, 3840, 1080).unwrap();
        assert_eq!(shifted, AbsPoint { x: 1820, y: 50, extent_x: 3840, extent_y: 1080 });
    }

    #[cfg(unix)]
    #[test]
    fn queries_hyprland_cursor_directly_over_unix_socket() {
        use std::io::{Read, Write};
        use std::os::unix::net::UnixListener;

        let dir = tempfile::tempdir().unwrap();
        let sock_path = dir.path().join(".socket.sock");
        let listener = UnixListener::bind(&sock_path).unwrap();

        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0u8; 64];
            let n = stream.read(&mut buf).unwrap();
            assert_eq!(&buf[..n], b"j/cursorpos");
            stream.write_all(br#"{"x": 612, "y": 344}"#).unwrap();
        });

        let pos = query_cursor_logical_from_socket(&sock_path).unwrap();
        server.join().unwrap();
        assert_eq!(pos, (612.0, 344.0));

        // Missing socket returns None cleanly without failing or spawning subprocesses.
        let missing = dir.path().join("does-not-exist.sock");
        assert!(query_cursor_logical_from_socket(&missing).is_none());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn queries_own_overlay_rects_over_hyprland_unix_socket() {
        use std::io::{Read, Write};
        use std::os::unix::net::UnixListener;

        let dir = tempfile::tempdir().unwrap();
        let sock_path = dir.path().join(".socket.sock");
        let listener = UnixListener::bind(&sock_path).unwrap();

        // Production layer geometry: full-screen click-through `omakai-desktop-overlay` is excluded
        // by namespace, while content-sized `omakai-desktop-capsule`, `omakai-desktop-approval`,
        // and `omakai-desktop-mode-menu` are returned verbatim.
        let layers_json = r#"{
            "Virtual-1": {
                "levels": {
                    "2": [
                        {"address":"0x1","x":0,"y":0,"w":1280,"h":26,"namespace":"omarchy-bar","pid":100}
                    ],
                    "3": [
                        {"address":"0x2","x":0,"y":0,"w":1280,"h":800,"namespace":"omakai-desktop-overlay","pid":200},
                        {"address":"0x3","x":350,"y":732,"w":580,"h":48,"namespace":"omakai-desktop-capsule","pid":200},
                        {"address":"0x4","x":910,"y":40,"w":310,"h":160,"namespace":"omakai-desktop-approval","pid":200},
                        {"address":"0x5","x":610,"y":514,"w":264,"h":210,"namespace":"omakai-desktop-mode-menu","pid":200},
                        {"address":"0x6","x":0,"y":0,"w":0,"h":0,"namespace":"omakai-empty","pid":200}
                    ]
                }
            }
        }"#;
        let payload = layers_json.to_string();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0u8; 64];
            let n = stream.read(&mut buf).unwrap();
            assert_eq!(&buf[..n], b"j/layers");
            stream.write_all(payload.as_bytes()).unwrap();
        });

        let rects = query_own_overlay_rects_from_socket(&sock_path).await.unwrap();
        server.join().unwrap();
        assert_eq!(rects.len(), 4, "{rects:?}");
        assert!(
            rects.contains(&OverlayRect { x: 0, y: 0, width: 1280, height: 26 }),
            "omarchy-bar hosting BarWidget.qml must be protected: {rects:?}"
        );
        assert!(rects.contains(&OverlayRect { x: 350, y: 732, width: 580, height: 48 }));
        assert!(rects.contains(&OverlayRect { x: 910, y: 40, width: 310, height: 160 }));
        assert!(rects.contains(&OverlayRect { x: 610, y: 514, width: 264, height: 210 }));
        assert!(!rects.contains(&OverlayRect { x: 0, y: 0, width: 1280, height: 800 }));

        assert!(OverlayRect { x: 350, y: 732, width: 580, height: 48 }.contains(640.0, 755.0));
        assert!(!OverlayRect { x: 350, y: 732, width: 580, height: 48 }.contains(349.0, 755.0));
        assert!(!OverlayRect { x: 350, y: 732, width: 580, height: 48 }.contains(930.0, 755.0));

        // Missing socket fails closed (Err) so callers refuse input when surface bounds cannot be verified.
        let missing = dir.path().join("no-such.sock");
        assert!(query_own_overlay_rects_from_socket(&missing).await.is_err());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn query_own_overlay_rects_fails_closed_when_missing_and_recovers_from_stale_signature() {
        use std::io::{Read, Write};
        use std::os::unix::net::UnixListener;

        let dir = tempfile::tempdir().unwrap();
        // 1. No hypr socket at all -> fails CLOSED (Err), never Ok(vec![]).
        let err = query_own_overlay_rects_in(dir.path(), Some(OsStr::new("stale-sig")))
            .await
            .expect_err("missing Hyprland socket must fail closed");
        assert!(err.to_string().contains("Hyprland"), "{err}");

        // 2. Stale HYPRLAND_INSTANCE_SIGNATURE pointing to a dead socket file falls back to live socket.
        let stale_dir = dir.path().join("hypr").join("old-crashed-sig");
        std::fs::create_dir_all(&stale_dir).unwrap();
        // Create a bound-then-dropped socket file so `.exists()` is true but connect fails with ECONNREFUSED.
        let stale_sock = stale_dir.join(".socket.sock");
        {
            let _dead = UnixListener::bind(&stale_sock).unwrap();
        }
        assert!(stale_sock.exists());

        let live_dir = dir.path().join("hypr").join("live-sig");
        std::fs::create_dir_all(&live_dir).unwrap();
        let live_sock = live_dir.join(".socket.sock");
        let listener = UnixListener::bind(&live_sock).unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0u8; 64];
            let n = stream.read(&mut buf).unwrap();
            assert_eq!(&buf[..n], b"j/layers");
            let payload = r#"{"Virtual-1":{"levels":{"2":[{"x":0,"y":0,"w":1280,"h":26,"namespace":"omarchy-bar"}]}}}"#;
            stream.write_all(payload.as_bytes()).unwrap();
        });

        let rects = query_own_overlay_rects_in(dir.path(), Some(OsStr::new("old-crashed-sig")))
            .await
            .expect("stale signature must fall back to live socket");
        server.join().unwrap();
        assert_eq!(rects, vec![OverlayRect { x: 0, y: 0, width: 1280, height: 26 }]);
    }

    #[test]
    fn clamps_overhanging_window_capture_rect_to_desktop_bounds() {
        let mons = vec![mon("DP-1", (0, 0), (1280, 800), 1.0, 0, true)];
        let overhang_tl = WindowInfo {
            address: "0x1".into(),
            class: "App".into(),
            title: "Floating".into(),
            workspace: "1".into(),
            x: -100,
            y: -40,
            width: 500,
            height: 400,
            focused: true,
            floating: true,
        };
        assert_eq!(
            clamp_window_capture_rect(&overhang_tl, &mons),
            Some(CaptureRect { x: 0, y: 0, width: 400, height: 360 })
        );

        let overhang_br = WindowInfo { x: 1000, y: 600, width: 500, height: 400, ..overhang_tl.clone() };
        assert_eq!(
            clamp_window_capture_rect(&overhang_br, &mons),
            Some(CaptureRect { x: 1000, y: 600, width: 280, height: 200 })
        );

        let offscreen = WindowInfo { x: 2000, y: 100, width: 300, height: 200, ..overhang_tl };
        assert_eq!(clamp_window_capture_rect(&offscreen, &mons), None);
    }

    #[tokio::test]
    async fn query_desktop_state_propagates_clients_query_failure() {
        let err = query_desktop_state_with(|args| {
            let key = args.join(" ");
            async move {
                match key.as_str() {
                    "-j monitors" => Ok(r#"[{"name":"DP-1","x":0,"y":0,"width":1920,"height":1080,"scale":1.0,"focused":true}]"#.into()),
                    "-j activewindow" => Ok(r#"{"address":"0x1","class":"Firefox","title":"Docs","workspace":{"id":1,"name":"1"},"at":[0,0],"size":[960,1080]}"#.into()),
                    "-j clients" => bail!("hyprctl -j clients failed"),
                    _ => bail!("unexpected {key}"),
                }
            }
        })
        .await
        .expect_err("query_desktop_state must propagate clients query errors");
        assert!(err.to_string().contains("clients"), "{err}");
    }

    #[test]
    fn crop_bounds_and_render_crop_512_produce_annotated_jpeg() {
        assert_eq!(crop_region_bounds(500.0, 500.0, 160.0), (340.0, 340.0, 660.0, 660.0));
        assert_eq!(crop_region_bounds(50.0, 960.0, 160.0), (0.0, 680.0, 320.0, 1000.0));

        let rect = CaptureRect { x: 100, y: 200, width: 800, height: 600 };
        assert_eq!(rect.to_grim_geometry(), "100,200 800x600");

        let mons = vec![mon("DP-1", (0, 0), (1920, 1080), 1.0, 0, true)];
        let win = WindowInfo {
            address: "0x1234".into(),
            class: "App".into(),
            title: "Win".into(),
            workspace: "1".into(),
            x: 192,
            y: 108,
            width: 960,
            height: 540,
            focused: true,
            floating: false,
        };
        let (m, x0, y0, x1, y1) = window_monitor_bounds(&win, &mons).unwrap();
        assert_eq!(m.name, "DP-1");
        assert!((x0 - 100.0).abs() < 0.01);
        assert!((y0 - 100.0).abs() < 0.01);
        assert!((x1 - 600.0).abs() < 0.01);
        assert!((y1 - 600.0).abs() < 0.01);

        // Render a solid dark blue image into a 512x512 crop with outer-edge ticks.
        let solid = image::RgbImage::from_pixel(400, 400, image::Rgb([20, 30, 50]));
        let mut png = Vec::new();
        solid.write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png).unwrap();

        let crop_jpeg = render_crop_512(&png, 340.0, 340.0, 660.0, 660.0, false, DEFAULT_CROP_QUALITY).unwrap();
        assert!(crop_jpeg.starts_with(&[0xFF, 0xD8, 0xFF]));
        let decoded = image::load_from_memory(&crop_jpeg).unwrap().to_rgb8();
        assert_eq!(decoded.dimensions(), (512, 512));

        // Center pixel should remain close to the original dark blue (untouched by outer ticks).
        let center = decoded.get_pixel(256, 256);
        assert!(center[0] < 45 && center[1] < 55 && center[2] < 75, "center={center:?}");

        // Top edge should contain bright tick marks (at normalized x=400, 450, 500, etc.).
        let max_top_luma = (0..512)
            .map(|x| {
                let p = decoded.get_pixel(x, 1);
                u16::from(p[0]) + u16::from(p[1]) + u16::from(p[2])
            })
            .max()
            .unwrap_or(0);
        assert!(max_top_luma > 350, "expected bright outer-edge ticks on top border, max_luma={max_top_luma}");
    }

    #[test]
    fn render_crop_512_slices_normalized_region_from_full_native_frame() {
        // Build a 2000x1000 four-quadrant image:
        // TL=red, TR=green, BL=blue, BR=yellow.
        let quad = image::RgbImage::from_fn(2000, 1000, |x, y| match (x >= 1000, y >= 500) {
            (false, false) => image::Rgb([220, 20, 20]),
            (true, false) => image::Rgb([20, 210, 20]),
            (false, true) => image::Rgb([20, 20, 220]),
            (true, true) => image::Rgb([220, 210, 20]),
        });
        let mut jpeg = Vec::new();
        let mut enc = JpegEncoder::new_with_quality(&mut jpeg, 85);
        enc.encode_image(&quad).unwrap();

        // Crop strictly inside TR (green): normalized x=[600..900], y=[100..400].
        let tr = render_crop_512(&jpeg, 600.0, 100.0, 900.0, 400.0, true, DEFAULT_CROP_QUALITY).unwrap();
        let decoded = image::load_from_memory(&tr).unwrap().to_rgb8();
        assert_eq!(decoded.dimensions(), (512, 512));
        let center = decoded.get_pixel(256, 256);
        assert!(center[1] > 170 && center[0] < 60 && center[2] < 60, "expected green TR crop, got {center:?}");

        // Crop strictly inside BL (blue): normalized x=[100..400], y=[600..900].
        let bl = render_crop_512(&jpeg, 100.0, 600.0, 400.0, 900.0, true, DEFAULT_CROP_QUALITY).unwrap();
        let decoded_bl = image::load_from_memory(&bl).unwrap().to_rgb8();
        assert_eq!(decoded_bl.dimensions(), (512, 512));
        let center_bl = decoded_bl.get_pixel(256, 256);
        assert!(center_bl[2] > 170 && center_bl[0] < 60 && center_bl[1] < 60, "expected blue BL crop, got {center_bl:?}");

        // Outer-edge ticks remain rendered on top and left borders.
        let max_left_luma = (0..512)
            .map(|y| {
                let p = decoded_bl.get_pixel(1, y);
                u16::from(p[0]) + u16::from(p[1]) + u16::from(p[2])
            })
            .max()
            .unwrap_or(0);
        assert!(max_left_luma > 400, "expected bright outer-edge ticks on left border, max_luma={max_left_luma}");
    }
}
