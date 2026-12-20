//! Bounded, read-only Linux AT-SPI2 accessibility tree grounding (`computer__snapshot`).
//!
//! Security contract:
//! - Read-only: never invokes AT-SPI2 actions or mutates widget state.
//! - Never reads `Value`, `Text`, `EditableText`, or clipboard interfaces.
//! - Conservatively suppresses password fields (`password-text`, `password text`) and any
//!   subtree whose role or accessible name suggests secrets, passwords, PINs, tokens, or cards.
//! - Bounded: `<= 800 ms` timeout, max 500 collected interactive nodes cached per session
//!   (returned in pages of up to 120 by default), max depth 12, with cycle detection.

use crate::capture::{MonitorInfo, WindowInfo, desktop_bounds};
use crate::wayland::AbsPoint;
use anyhow::{Result, bail};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::process::Stdio;
use std::time::Duration;
use tokio::process::Command;

/// Default and maximum number of interactive accessibility nodes returned in one page.
pub const MAX_A11Y_NODES: usize = 120;

/// Maximum number of sanitized interactive accessibility nodes collected and cached per session.
pub const MAX_COLLECTED_A11Y_NODES: usize = 500;

/// Maximum tree depth traversed from the focused window root.
pub const MAX_A11Y_DEPTH: usize = 12;

/// Strict wall-clock budget for collecting an AT-SPI2 snapshot.
pub const A11Y_TIMEOUT: Duration = Duration::from_millis(800);

/// One interactive accessibility node returned by `computer__snapshot`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct A11yElement {
    pub r#ref: u32,
    pub role: String,
    pub label: String,
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
    pub window_address: String,
}

/// Bounded read-only accessibility snapshot for the currently active window.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct A11ySnapshot {
    pub window_address: String,
    pub app_name: String,
    pub elements: Vec<A11yElement>,
    #[serde(default)]
    pub truncated: bool,
    #[serde(default)]
    pub note: Option<String>,
    /// True once `normalize_a11y_coords` has already run on `elements` so repeated
    /// sanitization (e.g. `AtSpi2Backend::snapshot` followed by `SnapshotTool::call`) is idempotent.
    #[serde(skip)]
    pub coords_normalized: bool,
}

/// Pluggable backend for reading the focused window's accessibility tree.
/// Production uses [`AtSpi2Backend`]; unit tests inject a portable fake.
#[async_trait]
pub trait A11yBackend: Send + Sync {
    async fn snapshot(&self, active_window: Option<&WindowInfo>) -> Result<A11ySnapshot>;
}

/// Substring markers that unconditionally indicate sensitive fields in any role or label.
const SENSITIVE_SUBSTRINGS: &[&str] = &[
    "password",
    "passwd",
    "passphrase",
    "secret",
    "token",
    "apikey",
    "api_key",
    "api-key",
    "privatekey",
    "private_key",
    "private-key",
    "totp",
    "cvv",
    "cvc",
    "seedphrase",
    "seed_phrase",
    "seed-phrase",
    "mnemonic",
    "recoverycode",
    "recovery_code",
    "recovery-code",
];

/// Whole-word/camelCase tokens that indicate sensitive fields without false-matching
/// benign UI strings like "Discard" or "Shopping".
const SENSITIVE_TOKENS: &[&str] = &[
    "pin",
    "pincode",
    "otp",
    "2fa",
    "mfa",
    "ssn",
    "card",
    "creditcard",
    "debitcard",
    "cvv",
    "cvc",
    "passcode",
    "passkey",
];

/// Split a label into lowercase ASCII/alphanumeric tokens, splitting on punctuation,
/// whitespace, and camelCase boundaries (`userPin` -> `["user", "pin"]`).
fn split_identifier_tokens(s: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut cur = String::new();
    let mut prev_lower = false;

    for ch in s.chars() {
        if !ch.is_alphanumeric() {
            if !cur.is_empty() {
                tokens.push(std::mem::take(&mut cur));
            }
            prev_lower = false;
            continue;
        }
        if ch.is_uppercase() && prev_lower && !cur.is_empty() {
            tokens.push(std::mem::take(&mut cur));
        }
        for lower in ch.to_lowercase() {
            cur.push(lower);
        }
        prev_lower = ch.is_lowercase();
    }
    if !cur.is_empty() {
        tokens.push(cur);
    }
    tokens
}

/// Returns `true` when an accessibility node (and its entire subtree) must be suppressed
/// because its role or accessible label indicates a password, secret, PIN, token, or card.
pub fn is_sensitive_node(role: &str, label: &str) -> bool {
    let role_norm = role.trim().to_ascii_lowercase().replace(['_', ' '], "-");
    if role_norm == "password-text"
        || role_norm == "password"
        || role_norm.contains("password")
        || role_norm.contains("secret")
    {
        return true;
    }

    let label_lower = label.to_ascii_lowercase();
    if SENSITIVE_SUBSTRINGS.iter().any(|needle| label_lower.contains(needle)) {
        return true;
    }
    if label_lower.contains("api key")
        || label_lower.contains("private key")
        || label_lower.contains("seed phrase")
        || label_lower.contains("recovery code")
        || label_lower.contains("credit card")
        || label_lower.contains("debit card")
        || label_lower.contains("pin code")
    {
        return true;
    }

    let tokens = split_identifier_tokens(label);
    tokens.iter().any(|tok| SENSITIVE_TOKENS.contains(&tok.as_str()))
}

/// Clean an accessible label for compact model output (single line, no control chars, max 120 chars).
fn clean_label(raw: &str) -> String {
    let collapsed: String = raw
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let trimmed = collapsed.split_whitespace().collect::<Vec<_>>().join(" ");
    match trimmed.char_indices().nth(120) {
        Some((at, _)) => format!("{}...", &trimmed[..at]),
        None => trimmed,
    }
}

/// Tolerance in logical pixels when verifying an AT-SPI2 element center lies within the
/// active window's Hyprland bounds (absorbs sub-pixel rounding and thin window borders).
const WINDOW_BOUNDS_TOLERANCE_PX: f64 = 4.0;

/// True when `elem`'s center lies within `active_window`'s logical bounds (with a small border tolerance).
pub fn element_within_window(elem: &A11yElement, active_window: &WindowInfo) -> bool {
    if active_window.width <= 0 || active_window.height <= 0 {
        return true;
    }
    let cx = elem.x + elem.width.max(0.0) / 2.0;
    let cy = elem.y + elem.height.max(0.0) / 2.0;
    let wx0 = active_window.x as f64 - WINDOW_BOUNDS_TOLERANCE_PX;
    let wy0 = active_window.y as f64 - WINDOW_BOUNDS_TOLERANCE_PX;
    let wx1 = (active_window.x + active_window.width) as f64 + WINDOW_BOUNDS_TOLERANCE_PX;
    let wy1 = (active_window.y + active_window.height) as f64 + WINDOW_BOUNDS_TOLERANCE_PX;
    cx >= wx0 && cx <= wx1 && cy >= wy0 && cy <= wy1
}

/// Convert native-Wayland window-relative AT-SPI2 coordinates into Hyprland global compositor
/// coordinates using `active_window`'s origin, without double-offsetting XWayland apps that
/// already report global screen coordinates.
pub fn normalize_a11y_coords(
    elements: &mut [A11yElement],
    active_window: &WindowInfo,
    root_origin: Option<(f64, f64)>,
) {
    if elements.is_empty() || (active_window.x == 0 && active_window.y == 0) {
        return;
    }
    let wx = active_window.x as f64;
    let wy = active_window.y as f64;
    let ww = active_window.width.max(0) as f64;
    let wh = active_window.height.max(0) as f64;

    let offset = if let Some((rx, ry)) = root_origin.filter(|(x, y)| x.is_finite() && y.is_finite()) {
        // Native Wayland apps report toplevel window extents starting near (0, 0), whereas
        // XWayland apps already report global screen coordinates near (wx, wy).
        let dist_to_zero = rx.hypot(ry);
        let dist_to_window = (rx - wx).hypot(ry - wy);
        if dist_to_zero < dist_to_window {
            Some((wx - rx, wy - ry))
        } else {
            None
        }
    } else if ww > 0.0 && wh > 0.0 {
        // Fallback when AT-SPI2 root has no Component extents: compare how many element centers
        // already land in global window bounds vs after shifting by (wx, wy).
        let in_box = |cx: f64, cy: f64| {
            cx >= wx - WINDOW_BOUNDS_TOLERANCE_PX
                && cx <= wx + ww + WINDOW_BOUNDS_TOLERANCE_PX
                && cy >= wy - WINDOW_BOUNDS_TOLERANCE_PX
                && cy <= wy + wh + WINDOW_BOUNDS_TOLERANCE_PX
        };
        let mut in_global = 0usize;
        let mut in_shifted = 0usize;
        for el in elements.iter() {
            let cx = el.x + el.width.max(0.0) / 2.0;
            let cy = el.y + el.height.max(0.0) / 2.0;
            if in_box(cx, cy) {
                in_global += 1;
            }
            if in_box(cx + wx, cy + wy) {
                in_shifted += 1;
            }
        }
        if in_shifted > in_global {
            Some((wx, wy))
        } else {
            None
        }
    } else {
        None
    };

    if let Some((ox, oy)) = offset {
        for el in elements.iter_mut() {
            el.x += ox;
            el.y += oy;
        }
    }
}

/// Enforce all security scrubbing, coordinate normalization (for native Wayland window-relative
/// AT-SPI2 extents), bounding, and window-address invariants on an [`A11ySnapshot`].
/// Idempotent: skips re-normalizing coordinates when `snap.coords_normalized` is already `true`.
pub fn sanitize_snapshot_for_window(
    snap: A11ySnapshot,
    active_window: Option<&WindowInfo>,
    root_origin: Option<(f64, f64)>,
) -> A11ySnapshot {
    let already_normalized = snap.coords_normalized;
    let mut clean = sanitize_snapshot(snap, active_window.map(|w| w.address.as_str()));
    if already_normalized {
        clean.coords_normalized = true;
    } else if let Some(win) = active_window {
        normalize_a11y_coords(&mut clean.elements, win, root_origin);
        clean.coords_normalized = true;
    }
    clean
}

/// Enforce all security scrubbing, bounding, coordinate sanity, and window-address invariants
/// on any [`A11ySnapshot`] regardless of which backend produced it.
pub fn sanitize_snapshot(mut snap: A11ySnapshot, active_address: Option<&str>) -> A11ySnapshot {
    let addr = active_address
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| snap.window_address.clone());

    snap.window_address = addr.clone();
    snap.app_name = clean_label(&snap.app_name);

    let mut clean = Vec::with_capacity(snap.elements.len().min(MAX_COLLECTED_A11Y_NODES));
    let mut seen_refs = HashSet::with_capacity(snap.elements.len().min(MAX_COLLECTED_A11Y_NODES));
    let mut next_ref: u32 = 1;
    let mut saw_extra = false;

    for elem in snap.elements {
        if is_sensitive_node(&elem.role, &elem.label) {
            continue;
        }
        if !elem.x.is_finite()
            || !elem.y.is_finite()
            || !elem.width.is_finite()
            || !elem.height.is_finite()
            || elem.width <= 0.0
            || elem.height <= 0.0
        {
            continue;
        }
        if clean.len() >= MAX_COLLECTED_A11Y_NODES {
            saw_extra = true;
            break;
        }
        let assigned_ref = if elem.r#ref > 0 && seen_refs.insert(elem.r#ref) {
            next_ref = next_ref.max(elem.r#ref + 1);
            elem.r#ref
        } else {
            while !seen_refs.insert(next_ref) {
                next_ref = next_ref.saturating_add(1);
            }
            let r = next_ref;
            next_ref = next_ref.saturating_add(1);
            r
        };
        clean.push(A11yElement {
            r#ref: assigned_ref,
            role: clean_label(&elem.role),
            label: clean_label(&elem.label),
            x: elem.x,
            y: elem.y,
            width: elem.width,
            height: elem.height,
            window_address: addr.clone(),
        });
    }

    snap.elements = clean;
    snap.truncated = snap.truncated || saw_extra;
    snap
}

/// Map an [`A11yElement`]'s center point (in compositor logical coordinates) to virtual-desktop
/// [`AbsPoint`] coordinates and return `(point, monitor_name)`.
pub fn element_center_to_abs(elem: &A11yElement, monitors: &[MonitorInfo]) -> Result<(AbsPoint, String)> {
    if monitors.is_empty() {
        bail!("No active monitors reported by Hyprland.");
    }
    if !elem.x.is_finite()
        || !elem.y.is_finite()
        || !elem.width.is_finite()
        || !elem.height.is_finite()
    {
        bail!("Accessibility element #{} has non-finite bounds.", elem.r#ref);
    }

    let cx = elem.x + elem.width.max(0.0) / 2.0;
    let cy = elem.y + elem.height.max(0.0) / 2.0;
    let (min_x, min_y, extent_x, extent_y) = desktop_bounds(monitors);
    let x = (cx - min_x).round().clamp(0.0, extent_x.saturating_sub(1) as f64) as u32;
    let y = (cy - min_y).round().clamp(0.0, extent_y.saturating_sub(1) as f64) as u32;

    let mon_name = monitors
        .iter()
        .find(|m| {
            let mx = m.x as f64;
            let my = m.y as f64;
            cx >= mx && cx < mx + m.logical_width() && cy >= my && cy < my + m.logical_height()
        })
        .or_else(|| monitors.iter().find(|m| m.focused))
        .or_else(|| monitors.first())
        .map(|m| m.name.clone())
        .unwrap_or_else(|| "default".into());

    Ok((AbsPoint { x, y, extent_x, extent_y }, mon_name))
}

/// Filtering and pagination options for formatting a sanitized [`A11ySnapshot`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnapshotViewOptions<'a> {
    pub query: Option<&'a str>,
    pub offset: usize,
    pub limit: usize,
    pub from_cache: bool,
}

impl Default for SnapshotViewOptions<'_> {
    fn default() -> Self {
        Self {
            query: None,
            offset: 0,
            limit: MAX_A11Y_NODES,
            from_cache: false,
        }
    }
}

/// Format an [`A11ySnapshot`] compactly for small VLMs without leaking raw pixel coordinates,
/// applying optional substring filtering (`query`) and pagination (`offset`, `limit`) while
/// preserving each element's original stable `ref` ID.
pub fn format_snapshot_view(
    snap: &A11ySnapshot,
    active_window: Option<&WindowInfo>,
    opts: &SnapshotViewOptions<'_>,
) -> String {
    let header_win = active_window
        .map(|w| format!("{} [{}]", w.label(), w.address))
        .unwrap_or_else(|| {
            if snap.window_address.is_empty() {
                "active window".into()
            } else {
                format!("{} [{}]", snap.app_name, snap.window_address)
            }
        });

    if snap.elements.is_empty() {
        let note = snap
            .note
            .as_deref()
            .unwrap_or("No interactive AT-SPI2 elements found; use computer__screenshot or computer__crop.");
        return format!("Accessibility snapshot for {header_win}: 0 interactive elements. {note}");
    }

    let query = opts.query.map(str::trim).filter(|s| !s.is_empty());
    let limit = if opts.limit == 0 {
        MAX_A11Y_NODES
    } else {
        opts.limit.clamp(1, MAX_A11Y_NODES)
    };
    let cache_tag = if opts.from_cache { " [cached]" } else { "" };
    let trunc = if snap.truncated { ", truncated" } else { "" };
    let total_collected = snap.elements.len();

    let matched: Vec<&A11yElement> = match query {
        Some(q) => {
            let needle = q.to_lowercase();
            snap.elements
                .iter()
                .filter(|el| {
                    el.role.to_lowercase().contains(&needle)
                        || el.label.to_lowercase().contains(&needle)
                })
                .collect()
        }
        None => snap.elements.iter().collect(),
    };
    let total_matched = matched.len();

    if total_matched == 0 {
        let q = query.unwrap_or_default();
        return format!(
            "Accessibility snapshot for {header_win}{cache_tag}: 0 matching elements for query {q:?} (out of {total_collected} collected{trunc}). Try a broader query or call computer__snapshot with {{\"cached\": true}}."
        );
    }

    let start = opts.offset.min(total_matched);
    let end = start.saturating_add(limit).min(total_matched);
    let page = &matched[start..end];

    if page.is_empty() {
        let query_note = query.map(|q| format!(" for query {q:?}")).unwrap_or_default();
        return format!(
            "Accessibility snapshot for {header_win}{cache_tag}: 0 elements at offset {} ({total_matched} matching{query_note}{trunc}).",
            opts.offset
        );
    }

    let is_paged = start > 0 || end < total_matched;
    let mut lines = Vec::with_capacity(page.len() + 4);
    let header = if let Some(q) = query {
        format!(
            "Accessibility snapshot for {header_win}{cache_tag} (showing {} of {total_matched} matching {q:?}, total {total_collected}, offset={start}{trunc}):",
            page.len()
        )
    } else if is_paged {
        format!(
            "Accessibility snapshot for {header_win}{cache_tag} (showing {} of {total_collected} interactive elements, offset={start}{trunc}):",
            page.len()
        )
    } else {
        format!(
            "Accessibility snapshot for {header_win}{cache_tag} ({total_matched} interactive elements{trunc}):"
        )
    };
    lines.push(header);

    for el in page {
        if el.label.is_empty() {
            lines.push(format!("[{}] {}", el.r#ref, el.role));
        } else {
            lines.push(format!("[{}] {} {:?}", el.r#ref, el.role, el.label));
        }
    }

    if end < total_matched {
        if let Some(q) = query {
            let q_json = serde_json::to_string(q).unwrap_or_else(|_| format!("{q:?}"));
            lines.push(format!(
                "More matching elements remain; call computer__snapshot with {{\"cached\": true, \"query\": {q_json}, \"offset\": {end}}}."
            ));
        } else {
            lines.push(format!(
                "More elements remain; call computer__snapshot with {{\"cached\": true, \"offset\": {end}}}."
            ));
        }
    }
    if let Some(ref note) = snap.note {
        lines.push(note.clone());
    }
    lines.push(
        "Use `ref` with computer__click, computer__move, computer__scroll, or computer__type (valid while this window remains active).".into(),
    );
    lines.join("\n")
}

/// Format an [`A11ySnapshot`] compactly for small VLMs without leaking raw pixel coordinates.
pub fn format_snapshot_for_model(snap: &A11ySnapshot, active_window: Option<&WindowInfo>) -> String {
    format_snapshot_view(snap, active_window, &SnapshotViewOptions::default())
}

/// Production AT-SPI2 accessibility backend using a bounded read-only `python3` helper
/// (`gi.repository.Atspi` with `pyatspi` fallback). Fails gracefully with an empty snapshot
/// if AT-SPI2, D-Bus, or Python bindings are unavailable.
pub struct AtSpi2Backend {
    python_bin: String,
    timeout: Duration,
}

impl Default for AtSpi2Backend {
    fn default() -> Self {
        Self::new()
    }
}

impl AtSpi2Backend {
    pub fn new() -> Self {
        Self { python_bin: "python3".into(), timeout: A11Y_TIMEOUT }
    }

    #[cfg(test)]
    pub(crate) fn with_binary(python_bin: impl Into<String>, timeout: Duration) -> Self {
        Self { python_bin: python_bin.into(), timeout }
    }
}

/// Bounded read-only AT-SPI2 collector.
///
/// Security invariants enforced inside the collector (and re-enforced in Rust):
/// - Never calls `Text`, `EditableText`, `Value`, or clipboard interfaces.
/// - Prunes any sensitive node AND its entire subtree before recursing into children.
/// - Caps depth at 12, collected nodes at 500, tracks visited object identities for cycles,
///   and stops before the 800 ms deadline.
const ATSPI2_COLLECTOR_SCRIPT: &str = r#"
import json, re, sys, time

DEADLINE = time.monotonic() + 0.68
MAX_NODES = 500
MAX_DEPTH = 12

INTERACTIVE_ROLES = {
    "push button", "push-button", "toggle button", "toggle-button",
    "radio button", "radio-button", "check box", "check-box",
    "menu item", "menu-item", "check menu item", "check-menu-item",
    "radio menu item", "radio-menu-item", "menu", "link", "document link",
    "entry", "text", "search entry", "combo box", "combo-box",
    "list item", "list-item", "tab", "page tab", "page-tab",
    "tree item", "tree-item", "table cell", "table-cell",
    "spin button", "spin-button", "slider", "switch", "icon",
    "tool bar button", "toolbar button",
}

SENSITIVE_SUBSTRS = (
    "password", "passwd", "passphrase", "secret", "token",
    "apikey", "api_key", "api-key", "api key",
    "privatekey", "private_key", "private-key", "private key",
    "totp", "cvv", "cvc", "seedphrase", "seed_phrase", "seed-phrase", "seed phrase",
    "mnemonic", "recoverycode", "recovery_code", "recovery-code", "recovery code",
    "credit card", "debit card", "pin code",
)
SENSITIVE_TOKENS = {
    "pin", "pincode", "otp", "2fa", "mfa", "ssn", "card",
    "creditcard", "debitcard", "cvv", "cvc", "passcode", "passkey",
}

def is_sensitive(role, label):
    rn = (role or "").strip().lower().replace("_", "-").replace(" ", "-")
    if "password" in rn or "secret" in rn:
        return True
    ll = (label or "").lower()
    for sub in SENSITIVE_SUBSTRS:
        if sub in ll:
            return True
    raw = label or ""
    tokens = [t.lower() for t in re.findall(r"[A-Z]?[a-z]+|[A-Z]+(?=[A-Z]|$)|[0-9]+", raw)]
    return any(t in SENSITIVE_TOKENS for t in tokens)

def empty(addr, note):
    print(json.dumps({"window_address": addr, "app_name": "", "elements": [], "truncated": False, "note": note, "root_origin": None}))
    sys.exit(0)

win_addr = sys.argv[1] if len(sys.argv) > 1 else ""
win_class = (sys.argv[2] if len(sys.argv) > 2 else "").strip().lower()
win_title = (sys.argv[3] if len(sys.argv) > 3 else "").strip().lower()
win_x = float(sys.argv[4]) if len(sys.argv) > 4 else 0.0
win_y = float(sys.argv[5]) if len(sys.argv) > 5 else 0.0
win_w = float(sys.argv[6]) if len(sys.argv) > 6 else 0.0
win_h = float(sys.argv[7]) if len(sys.argv) > 7 else 0.0
_ = (win_x, win_y, win_w, win_h)

Atspi = None
try:
    import gi
    gi.require_version("Atspi", "2.0")
    from gi.repository import Atspi as _Atspi
    Atspi = _Atspi
except Exception:
    empty(win_addr, "AT-SPI2 Python bindings (gi.repository.Atspi) are unavailable; fall back to computer__screenshot.")

try:
    desktop = Atspi.get_desktop(0)
except Exception:
    empty(win_addr, "AT-SPI2 session bus is unavailable; fall back to computer__screenshot.")

if desktop is None:
    empty(win_addr, "AT-SPI2 desktop returned no applications.")

def safe_name(node):
    try:
        return node.get_name() or ""
    except Exception:
        return ""

def safe_role(node):
    try:
        return node.get_role_name() or ""
    except Exception:
        return ""

def node_key(node):
    try:
        app = node.get_application()
        app_id = app.get_name() if app is not None else ""
    except Exception:
        app_id = ""
    try:
        path = node.path if hasattr(node, "path") else ""
    except Exception:
        path = ""
    if path:
        return (app_id, str(path))
    return ("id", id(node))

def has_state(node, st):
    try:
        ss = node.get_state_set()
        return ss is not None and ss.contains(st)
    except Exception:
        return False

def score_candidate(app_name, w_name, is_active, target_class, target_title):
    app_low = (app_name or "").strip().lower()
    win_low = (w_name or "").strip().lower()
    title_exact = bool(target_title and win_low and win_low == target_title)
    title_match = bool(target_title and win_low and (target_title in win_low or win_low in target_title))
    class_match = bool(target_class and app_low and (target_class == app_low or target_class in app_low or app_low in target_class))

    if target_class or target_title:
        if not title_match and not class_match:
            return 0
        score = 0
        if is_active:
            score += 4
        if title_exact:
            score += 4
        elif title_match:
            score += 2
        if class_match:
            score += 2
        return score
    return 1 if is_active else 0

def find_target_root():
    best = None
    best_app = ""
    best_score = 0
    try:
        n_apps = desktop.get_child_count()
    except Exception:
        return None, ""
    for i in range(min(n_apps, 64)):
        if time.monotonic() > DEADLINE:
            break
        try:
            app = desktop.get_child_at_index(i)
        except Exception:
            continue
        if app is None:
            continue
        app_name = safe_name(app)
        try:
            n_wins = app.get_child_count()
        except Exception:
            continue
        for j in range(min(n_wins, 32)):
            if time.monotonic() > DEADLINE:
                break
            try:
                w = app.get_child_at_index(j)
            except Exception:
                continue
            if w is None:
                continue
            is_active = has_state(w, Atspi.StateType.ACTIVE)
            score = score_candidate(app_name, safe_name(w), is_active, win_class, win_title)
            if score > best_score:
                best_score = score
                best = w
                best_app = app_name
    return best, best_app

root, app_name = find_target_root()
if root is None:
    empty(win_addr, "No focused AT-SPI2 application window found; fall back to computer__screenshot.")

root_origin = None
try:
    rcomp = root.get_component_iface()
    if rcomp is not None:
        rext = rcomp.get_extents(Atspi.CoordType.SCREEN)
        if rext.width > 0 and rext.height > 0:
            root_origin = [float(rext.x), float(rext.y)]
except Exception:
    root_origin = None

elements = []
truncated = False
visited = set()
stack = [(root, 0)]

while stack:
    if time.monotonic() > DEADLINE:
        truncated = True
        break
    if len(elements) >= MAX_NODES:
        truncated = True
        break
    node, depth = stack.pop()
    if node is None or depth > MAX_DEPTH:
        continue
    key = node_key(node)
    if key in visited:
        continue
    visited.add(key)

    role = safe_role(node)
    label = safe_name(node)
    # Conservatively prune sensitive nodes and their entire subtrees.
    if is_sensitive(role, label):
        continue

    if role.lower() in INTERACTIVE_ROLES:
        if has_state(node, Atspi.StateType.SHOWING) or has_state(node, Atspi.StateType.VISIBLE):
            try:
                comp = node.get_component_iface()
                if comp is not None:
                    ext = comp.get_extents(Atspi.CoordType.SCREEN)
                    if ext.width > 0 and ext.height > 0:
                        elements.append({
                            "ref": len(elements) + 1,
                            "role": role,
                            "label": label,
                            "x": float(ext.x),
                            "y": float(ext.y),
                            "width": float(ext.width),
                            "height": float(ext.height),
                            "window_address": win_addr,
                        })
            except Exception:
                pass

    if depth < MAX_DEPTH and len(elements) < MAX_NODES:
        try:
            count = min(node.get_child_count(), 64)
        except Exception:
            count = 0
        for idx in range(count - 1, -1, -1):
            if time.monotonic() > DEADLINE:
                truncated = True
                break
            try:
                child = node.get_child_at_index(idx)
                if child is not None:
                    stack.append((child, depth + 1))
            except Exception:
                continue

print(json.dumps({
    "window_address": win_addr,
    "app_name": app_name,
    "elements": elements,
    "truncated": truncated,
    "note": None,
    "root_origin": root_origin,
}))
"#;

#[derive(Debug, Deserialize)]
struct RawAtSpi2Snapshot {
    #[serde(flatten)]
    snapshot: A11ySnapshot,
    #[serde(default)]
    root_origin: Option<[f64; 2]>,
}

#[async_trait]
impl A11yBackend for AtSpi2Backend {
    async fn snapshot(&self, active_window: Option<&WindowInfo>) -> Result<A11ySnapshot> {
        let win_addr = active_window.map(|w| w.address.clone()).unwrap_or_default();
        let win_class = active_window.map(|w| w.class.clone()).unwrap_or_default();
        let win_title = active_window.map(|w| w.title.clone()).unwrap_or_default();
        let win_x = active_window.map(|w| w.x.to_string()).unwrap_or_else(|| "0".into());
        let win_y = active_window.map(|w| w.y.to_string()).unwrap_or_else(|| "0".into());
        let win_w = active_window.map(|w| w.width.to_string()).unwrap_or_else(|| "0".into());
        let win_h = active_window.map(|w| w.height.to_string()).unwrap_or_else(|| "0".into());

        #[cfg(not(target_os = "linux"))]
        {
            let _ = (&self.python_bin, self.timeout, win_class, win_title, win_x, win_y, win_w, win_h);
            return Ok(A11ySnapshot {
                window_address: win_addr,
                app_name: String::new(),
                elements: Vec::new(),
                truncated: false,
                note: Some(
                    "AT-SPI2 accessibility snapshots are only supported on Linux; use computer__screenshot.".into(),
                ),
                coords_normalized: true,
            });
        }

        #[cfg(target_os = "linux")]
        {
            let mut cmd = Command::new(&self.python_bin);
            cmd.args([
                "-c",
                ATSPI2_COLLECTOR_SCRIPT,
                &win_addr,
                &win_class,
                &win_title,
                &win_x,
                &win_y,
                &win_w,
                &win_h,
            ])
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .kill_on_drop(true);

            let out = match tokio::time::timeout(self.timeout, cmd.output()).await {
                Ok(Ok(out)) => out,
                Ok(Err(_)) => {
                    return Ok(A11ySnapshot {
                        window_address: win_addr,
                        app_name: String::new(),
                        elements: Vec::new(),
                        truncated: false,
                        note: Some(
                            "AT-SPI2 helper unavailable; fall back to computer__screenshot and computer__crop.".into(),
                        ),
                        coords_normalized: true,
                    });
                }
                Err(_) => {
                    return Ok(A11ySnapshot {
                        window_address: win_addr,
                        app_name: String::new(),
                        elements: Vec::new(),
                        truncated: true,
                        note: Some(
                            "AT-SPI2 snapshot timed out; fall back to computer__screenshot and computer__crop.".into(),
                        ),
                        coords_normalized: true,
                    });
                }
            };

            if !out.status.success() || out.stdout.is_empty() {
                return Ok(A11ySnapshot {
                    window_address: win_addr,
                    app_name: String::new(),
                    elements: Vec::new(),
                    truncated: false,
                    note: Some(
                        "AT-SPI2 accessibility tree unavailable; fall back to computer__screenshot.".into(),
                    ),
                    coords_normalized: true,
                });
            }

            let parsed: RawAtSpi2Snapshot = match serde_json::from_slice(&out.stdout) {
                Ok(s) => s,
                Err(_) => {
                    return Ok(A11ySnapshot {
                        window_address: win_addr,
                        app_name: String::new(),
                        elements: Vec::new(),
                        truncated: false,
                        note: Some(
                            "AT-SPI2 returned unreadable output; fall back to computer__screenshot.".into(),
                        ),
                        coords_normalized: true,
                    });
                }
            };

            let root_origin = parsed.root_origin.map(|[x, y]| (x, y));
            Ok(sanitize_snapshot_for_window(parsed.snapshot, active_window, root_origin))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn elem(r#ref: u32, role: &str, label: &str) -> A11yElement {
        A11yElement {
            r#ref,
            role: role.into(),
            label: label.into(),
            x: 100.0,
            y: 200.0,
            width: 80.0,
            height: 30.0,
            window_address: "0xabc".into(),
        }
    }

    #[test]
    fn scrubs_sensitive_roles_and_labels_without_false_positives() {
        assert!(is_sensitive_node("password-text", ""));
        assert!(is_sensitive_node("password text", "Enter value"));
        assert!(is_sensitive_node("entry", "Password"));
        assert!(is_sensitive_node("entry", "Master passphrase"));
        assert!(is_sensitive_node("entry", "API Secret Key"));
        assert!(is_sensitive_node("entry", "userPin"));
        assert!(is_sensitive_node("entry", "Enter PIN"));
        assert!(is_sensitive_node("entry", "AuthToken"));
        assert!(is_sensitive_node("entry", "Credit Card Number"));
        assert!(is_sensitive_node("entry", "CVV"));
        assert!(is_sensitive_node("entry", "2FA code"));
        assert!(is_sensitive_node("entry", "Seed phrase"));

        // Benign UI elements must not be over-filtered.
        assert!(!is_sensitive_node("push button", "Submit"));
        assert!(!is_sensitive_node("push button", "Discard changes"));
        assert!(!is_sensitive_node("push button", "Shopping cart"));
        assert!(!is_sensitive_node("spin button", "Font size"));
        assert!(!is_sensitive_node("entry", "Search files"));
    }

    #[test]
    fn sanitize_snapshot_scrubs_bounds_and_caps_at_collected_limit() {
        let mut elements = vec![
            elem(1, "password-text", "Login"),
            elem(2, "entry", "API Token"),
            elem(3, "push button", "Save\nNow\x07"),
            A11yElement {
                r#ref: 4,
                role: "push button".into(),
                label: "Zero size".into(),
                x: 10.0,
                y: 10.0,
                width: 0.0,
                height: 20.0,
                window_address: "0xabc".into(),
            },
        ];
        for i in 5..=(MAX_COLLECTED_A11Y_NODES as u32 + 40) {
            elements.push(elem(i, "push button", &format!("Button {i}")));
        }
        // Sensitive node past index 120 must also be scrubbed before caching.
        elements[150] = elem(999, "entry", "Master Password");

        let snap = A11ySnapshot {
            window_address: "0xold".into(),
            app_name: "Demo\nApp".into(),
            elements,
            truncated: false,
            note: None,
            coords_normalized: false,
        };
        let clean = sanitize_snapshot(snap, Some("0xdeadbeef"));
        assert_eq!(clean.window_address, "0xdeadbeef");
        assert_eq!(clean.app_name, "Demo App");
        assert_eq!(clean.elements.len(), MAX_COLLECTED_A11Y_NODES);
        assert!(clean.truncated);
        assert_eq!(clean.elements[0].label, "Save Now");
        assert_eq!(clean.elements[0].window_address, "0xdeadbeef");
        assert!(
            !clean
                .elements
                .iter()
                .any(|e| e.role.contains("password") || e.label.contains("Token") || e.label.contains("Password"))
        );
    }

    #[test]
    fn format_snapshot_view_paginates_filters_and_preserves_stable_refs() {
        let elements: Vec<A11yElement> = (1..=160)
            .map(|i| {
                if i == 145 {
                    elem(i, "check box", "Enable Telemetry")
                } else if i % 10 == 0 {
                    elem(i, "entry", &format!("Field {i}"))
                } else {
                    elem(i, "push button", &format!("Item {i}"))
                }
            })
            .collect();
        let snap = A11ySnapshot {
            window_address: "0x1234".into(),
            app_name: "Settings".into(),
            elements,
            truncated: false,
            note: None,
            coords_normalized: false,
        };

        // Default view returns only MAX_A11Y_NODES (120) elements and hints offset 120.
        let page1 = format_snapshot_for_model(&snap, None);
        assert!(page1.contains("showing 120 of 160 interactive elements, offset=0"), "{page1}");
        assert!(page1.contains("[1] push button \"Item 1\""), "{page1}");
        assert!(page1.contains("[120] entry \"Field 120\""), "{page1}");
        assert!(!page1.contains("[121]"), "default view must stay capped at 120: {page1}");
        assert!(page1.contains("\"offset\": 120"), "{page1}");

        // Page 2 from cache starts at offset 120 and preserves ref 145.
        let page2 = format_snapshot_view(
            &snap,
            None,
            &SnapshotViewOptions {
                query: None,
                offset: 120,
                limit: 50,
                from_cache: true,
            },
        );
        assert!(page2.contains("[cached]"), "{page2}");
        assert!(page2.contains("showing 40 of 160 interactive elements, offset=120"), "{page2}");
        assert!(page2.contains("[145] check box \"Enable Telemetry\""), "{page2}");
        assert!(!page2.contains("More elements remain"), "{page2}");

        // Query matches case-insensitively on label or role and preserves original ref IDs.
        let by_label = format_snapshot_view(
            &snap,
            None,
            &SnapshotViewOptions {
                query: Some("telemetry"),
                offset: 0,
                limit: 10,
                from_cache: true,
            },
        );
        assert!(by_label.contains("[145] check box \"Enable Telemetry\""), "{by_label}");
        assert!(by_label.contains("showing 1 of 1 matching \"telemetry\""), "{by_label}");

        let by_role = format_snapshot_view(
            &snap,
            None,
            &SnapshotViewOptions {
                query: Some("ENTRY"),
                offset: 10,
                limit: 3,
                from_cache: false,
            },
        );
        assert!(by_role.contains("showing 3 of 16 matching \"ENTRY\", total 160, offset=10"), "{by_role}");
        assert!(by_role.contains("[110] entry \"Field 110\""), "{by_role}");
        assert!(by_role.contains("[130] entry \"Field 130\""), "{by_role}");
        assert!(by_role.contains("\"offset\": 13"), "{by_role}");

        // Zero matches and out-of-range offset produce clear summaries.
        let none = format_snapshot_view(
            &snap,
            None,
            &SnapshotViewOptions {
                query: Some("nonexistent"),
                offset: 0,
                limit: 10,
                from_cache: true,
            },
        );
        assert!(none.contains("0 matching elements"), "{none}");

        let past_end = format_snapshot_view(
            &snap,
            None,
            &SnapshotViewOptions {
                query: None,
                offset: 500,
                limit: 10,
                from_cache: true,
            },
        );
        assert!(past_end.contains("0 elements at offset 500"), "{past_end}");
    }

    #[test]
    fn maps_element_center_to_virtual_desktop_abs_point() {
        let mons = vec![
            MonitorInfo {
                name: "DP-1".into(),
                x: -1920,
                y: 0,
                width: 1920,
                height: 1080,
                scale: 1.0,
                transform: 0,
                focused: false,
                active_workspace: String::new(),
                special_workspace: String::new(),
            },
            MonitorInfo {
                name: "DP-2".into(),
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
                scale: 1.0,
                transform: 0,
                focused: true,
                active_workspace: String::new(),
                special_workspace: String::new(),
            },
        ];
        let el = A11yElement {
            r#ref: 1,
            role: "push button".into(),
            label: "OK".into(),
            x: 100.0,
            y: 200.0,
            width: 80.0,
            height: 40.0,
            window_address: "0x1".into(),
        };
        let (pt, mon) = element_center_to_abs(&el, &mons).unwrap();
        assert_eq!(mon, "DP-2");
        assert_eq!(pt, AbsPoint { x: 1920 + 140, y: 220, extent_x: 3840, extent_y: 1080 });
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn atspi2_backend_handles_missing_binary_and_timeout_gracefully() {
        let missing = AtSpi2Backend::with_binary("/nonexistent/python3-atspi", Duration::from_millis(200));
        let snap = missing.snapshot(None).await.unwrap();
        assert!(snap.elements.is_empty());
        assert!(snap.note.is_some());

        let dir = tempfile::tempdir().unwrap();
        let slow = dir.path().join("slow-atspi");
        omakai_testkit::write_executable(&slow, "#!/bin/sh\nsleep 5\n");
        let backend = AtSpi2Backend::with_binary(slow.to_str().unwrap(), Duration::from_millis(120));
        let started = std::time::Instant::now();
        let snap2 = backend.snapshot(None).await.unwrap();
        assert!(started.elapsed() < Duration::from_millis(400));
        assert!(snap2.elements.is_empty());
        assert!(snap2.truncated);
    }

    #[test]
    fn normalizes_native_wayland_window_relative_coords_without_double_offsetting_xwayland() {
        // Right-half tiled window on a 1920x1080 display below a 26px bar.
        let right_half = WindowInfo {
            address: "0xabc".into(),
            class: "firefox".into(),
            title: "Docs".into(),
            workspace: "1".into(),
            x: 960,
            y: 26,
            width: 960,
            height: 1054,
            focused: true,
            floating: false,
        };

        // 1. Native Wayland with root_origin (0, 0): element at (40, 60) shifts to (1000, 86).
        let mut wayland_els = vec![A11yElement {
            r#ref: 1,
            role: "push button".into(),
            label: "Save".into(),
            x: 40.0,
            y: 60.0,
            width: 80.0,
            height: 30.0,
            window_address: "0xabc".into(),
        }];
        normalize_a11y_coords(&mut wayland_els, &right_half, Some((0.0, 0.0)));
        assert_eq!((wayland_els[0].x, wayland_els[0].y), (1000.0, 86.0));
        assert!(element_within_window(&wayland_els[0], &right_half));

        // 2. Native Wayland without root_origin: x=40 < 960 still detects window-relative and shifts.
        let mut wayland_no_root = vec![A11yElement {
            r#ref: 1,
            role: "push button".into(),
            label: "Save".into(),
            x: 40.0,
            y: 60.0,
            width: 80.0,
            height: 30.0,
            window_address: "0xabc".into(),
        }];
        normalize_a11y_coords(&mut wayland_no_root, &right_half, None);
        assert_eq!((wayland_no_root[0].x, wayland_no_root[0].y), (1000.0, 86.0));

        // 3. XWayland already reporting global coords (root_origin=(960, 26)): MUST NOT double-offset!
        let mut xwayland_els = vec![A11yElement {
            r#ref: 1,
            role: "push button".into(),
            label: "Save".into(),
            x: 1000.0,
            y: 86.0,
            width: 80.0,
            height: 30.0,
            window_address: "0xabc".into(),
        }];
        normalize_a11y_coords(&mut xwayland_els, &right_half, Some((960.0, 26.0)));
        assert_eq!((xwayland_els[0].x, xwayland_els[0].y), (1000.0, 86.0));

        // 4. XWayland without root_origin: already in global bounds, MUST NOT double-offset!
        normalize_a11y_coords(&mut xwayland_els, &right_half, None);
        assert_eq!((xwayland_els[0].x, xwayland_els[0].y), (1000.0, 86.0));

        // 5. Multi-monitor second monitor at x=1920, y=0 AND negative left monitor at x=-1920, y=0.
        let second_mon_win = WindowInfo { x: 1920, y: 0, width: 1920, height: 1080, ..right_half.clone() };
        let mut mon2_els = vec![A11yElement { x: 100.0, y: 200.0, ..wayland_els[0].clone() }];
        normalize_a11y_coords(&mut mon2_els, &second_mon_win, Some((0.0, 0.0)));
        assert_eq!((mon2_els[0].x, mon2_els[0].y), (2020.0, 200.0));
        assert!(element_within_window(&mon2_els[0], &second_mon_win));

        let neg_mon_win = WindowInfo { x: -1920, y: 0, width: 1920, height: 1080, ..right_half };
        let mut neg_els = vec![A11yElement { x: 100.0, y: 200.0, ..wayland_els[0].clone() }];
        normalize_a11y_coords(&mut neg_els, &neg_mon_win, Some((0.0, 0.0)));
        assert_eq!((neg_els[0].x, neg_els[0].y), (-1820.0, 200.0));
        assert!(element_within_window(&neg_els[0], &neg_mon_win));

        // Element completely outside active window bounds is rejected by element_within_window.
        let outside = A11yElement { x: 50.0, y: 50.0, width: 40.0, height: 20.0, ..wayland_els[0].clone() };
        assert!(!element_within_window(&outside, &second_mon_win));
    }

    #[test]
    fn sanitize_snapshot_for_window_is_idempotent_and_never_double_offsets() {
        // Window at y=100; native Wayland element partially above wy (y=-20 relative to window,
        // height=20 -> center y=-10; after first shift +100 -> y=80, center=90 which is < wy=100).
        // A second sanitize_snapshot_for_window(..., None) call MUST NOT heuristically double-shift
        // it to y=180 because `coords_normalized` is already true!
        let win = WindowInfo {
            address: "0xabc".into(),
            class: "firefox".into(),
            title: "Docs".into(),
            workspace: "1".into(),
            x: 0,
            y: 100,
            width: 800,
            height: 600,
            focused: true,
            floating: false,
        };
        let raw = A11ySnapshot {
            window_address: "0xabc".into(),
            app_name: "Firefox".into(),
            elements: vec![A11yElement {
                r#ref: 1,
                role: "push button".into(),
                label: "Tab".into(),
                x: 40.0,
                y: -20.0,
                width: 80.0,
                height: 20.0,
                window_address: "0xabc".into(),
            }],
            truncated: false,
            note: None,
            coords_normalized: false,
        };
        let once = sanitize_snapshot_for_window(raw, Some(&win), Some((0.0, 0.0)));
        assert!(once.coords_normalized);
        assert_eq!((once.elements[0].x, once.elements[0].y), (40.0, 80.0));

        let twice = sanitize_snapshot_for_window(once, Some(&win), None);
        assert!(twice.coords_normalized);
        assert_eq!(
            (twice.elements[0].x, twice.elements[0].y),
            (40.0, 80.0),
            "second sanitize_snapshot_for_window must not double-offset"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn python_score_candidate_matches_target_window_and_rejects_empty_app_name() {
        // Extract and directly exercise `score_candidate` from `ATSPI2_COLLECTOR_SCRIPT`
        // so regressions in the embedded Python collector are caught by `cargo test`.
        let start = ATSPI2_COLLECTOR_SCRIPT
            .find("def score_candidate(")
            .expect("score_candidate missing from collector script");
        let end = ATSPI2_COLLECTOR_SCRIPT[start..]
            .find("\ndef find_target_root(")
            .expect("find_target_root missing from collector script");
        let fn_src = &ATSPI2_COLLECTOR_SCRIPT[start..start + end];
        let test_script = format!(
            "{fn_src}\n\
             # Empty app_name must NEVER match a non-empty win_class (no `\"\" in win_class` bug).\n\
             assert score_candidate(\"\", \"Random\", False, \"firefox\", \"Docs\") == 0\n\
             assert score_candidate(\"\", \"Random\", True, \"firefox\", \"Docs\") == 0\n\
             # Unrelated stale ACTIVE app must NEVER beat the Hyprland-active window.\n\
             s_other_active = score_candidate(\"discord\", \"General\", True, \"firefox\", \"Docs\")\n\
             s_target_inactive = score_candidate(\"firefox\", \"Docs - Mozilla Firefox\", False, \"firefox\", \"Docs\")\n\
             assert s_other_active == 0\n\
             assert s_target_inactive > s_other_active\n\
             # Active target window outscores inactive target window.\n\
             s_target_active = score_candidate(\"firefox\", \"Docs\", True, \"firefox\", \"Docs\")\n\
             assert s_target_active > s_target_inactive\n\
             # With no win_class/win_title hints, ACTIVE window still gets selected.\n\
             assert score_candidate(\"app\", \"win\", True, \"\", \"\") == 1\n\
             assert score_candidate(\"app\", \"win\", False, \"\", \"\") == 0\n"
        );
        let status = std::process::Command::new("python3")
            .args(["-c", &test_script])
            .status()
            .expect("python3 should be available to test embedded AT-SPI2 collector");
        assert!(status.success(), "embedded Python score_candidate assertions failed");
    }
}
