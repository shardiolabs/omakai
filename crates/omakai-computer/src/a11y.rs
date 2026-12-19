//! Bounded, read-only Linux AT-SPI2 accessibility tree grounding (`computer__snapshot`).
//!
//! Security contract:
//! - Read-only: never invokes AT-SPI2 actions or mutates widget state.
//! - Never reads `Value`, `Text`, `EditableText`, or clipboard interfaces.
//! - Conservatively suppresses password fields (`password-text`, `password text`) and any
//!   subtree whose role or accessible name suggests secrets, passwords, PINs, tokens, or cards.
//! - Bounded: `<= 800 ms` timeout, max 120 interactive nodes, max depth 12, with cycle detection.

use crate::capture::{MonitorInfo, WindowInfo, desktop_bounds};
use crate::wayland::AbsPoint;
use anyhow::{Result, bail};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use std::process::Stdio;
use std::time::Duration;
use tokio::process::Command;

/// Maximum number of interactive accessibility nodes returned in one snapshot.
pub const MAX_A11Y_NODES: usize = 120;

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

    let mut clean = Vec::with_capacity(snap.elements.len().min(MAX_A11Y_NODES));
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
        if clean.len() >= MAX_A11Y_NODES {
            saw_extra = true;
            break;
        }
        let assigned_ref = if elem.r#ref > 0 && !clean.iter().any(|e: &A11yElement| e.r#ref == elem.r#ref) {
            next_ref = next_ref.max(elem.r#ref + 1);
            elem.r#ref
        } else {
            let r = next_ref;
            next_ref += 1;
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

/// Format an [`A11ySnapshot`] compactly for small VLMs without leaking raw pixel coordinates.
pub fn format_snapshot_for_model(snap: &A11ySnapshot, active_window: Option<&WindowInfo>) -> String {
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

    let mut lines = Vec::with_capacity(snap.elements.len() + 3);
    let trunc = if snap.truncated { ", truncated" } else { "" };
    lines.push(format!(
        "Accessibility snapshot for {header_win} ({} interactive elements{trunc}):",
        snap.elements.len()
    ));
    for el in &snap.elements {
        if el.label.is_empty() {
            lines.push(format!("[{}] {}", el.r#ref, el.role));
        } else {
            lines.push(format!("[{}] {} {:?}", el.r#ref, el.role, el.label));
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
/// - Caps depth at 12, collected nodes at 120, tracks visited object identities for cycles,
///   and stops before the 800 ms deadline.
const ATSPI2_COLLECTOR_SCRIPT: &str = r#"
import json, re, sys, time

DEADLINE = time.monotonic() + 0.68
MAX_NODES = 120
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
    print(json.dumps({"window_address": addr, "app_name": "", "elements": [], "truncated": False, "note": note}))
    sys.exit(0)

win_addr = sys.argv[1] if len(sys.argv) > 1 else ""
win_class = (sys.argv[2] if len(sys.argv) > 2 else "").lower()
win_title = (sys.argv[3] if len(sys.argv) > 3 else "").lower()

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

def find_target_root():
    best = None
    best_app = ""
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
        app_low = app_name.lower()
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
            if has_state(w, Atspi.StateType.ACTIVE):
                return w, app_name
            w_name = safe_name(w).lower()
            if win_title and win_title in w_name:
                best, best_app = w, app_name
            elif win_class and (win_class in app_low or app_low in win_class) and best is None:
                best, best_app = w, app_name
    return best, best_app

root, app_name = find_target_root()
if root is None:
    empty(win_addr, "No focused AT-SPI2 application window found; fall back to computer__screenshot.")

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
}))
"#;

#[async_trait]
impl A11yBackend for AtSpi2Backend {
    async fn snapshot(&self, active_window: Option<&WindowInfo>) -> Result<A11ySnapshot> {
        let win_addr = active_window.map(|w| w.address.clone()).unwrap_or_default();
        let win_class = active_window.map(|w| w.class.clone()).unwrap_or_default();
        let win_title = active_window.map(|w| w.title.clone()).unwrap_or_default();

        #[cfg(not(target_os = "linux"))]
        {
            let _ = (&self.python_bin, self.timeout, win_class, win_title);
            return Ok(A11ySnapshot {
                window_address: win_addr,
                app_name: String::new(),
                elements: Vec::new(),
                truncated: false,
                note: Some(
                    "AT-SPI2 accessibility snapshots are only supported on Linux; use computer__screenshot.".into(),
                ),
            });
        }

        #[cfg(target_os = "linux")]
        {
            let mut cmd = Command::new(&self.python_bin);
            cmd.args(["-c", ATSPI2_COLLECTOR_SCRIPT, &win_addr, &win_class, &win_title])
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
                });
            }

            let parsed: A11ySnapshot = match serde_json::from_slice(&out.stdout) {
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
                    });
                }
            };

            Ok(sanitize_snapshot(parsed, active_window.map(|w| w.address.as_str())))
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
    fn sanitize_snapshot_scrubs_bounds_and_caps_at_120_nodes() {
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
        for i in 5..=140 {
            elements.push(elem(i, "push button", &format!("Button {i}")));
        }

        let snap = A11ySnapshot {
            window_address: "0xold".into(),
            app_name: "Demo\nApp".into(),
            elements,
            truncated: false,
            note: None,
        };
        let clean = sanitize_snapshot(snap, Some("0xdeadbeef"));
        assert_eq!(clean.window_address, "0xdeadbeef");
        assert_eq!(clean.app_name, "Demo App");
        assert_eq!(clean.elements.len(), MAX_A11Y_NODES);
        assert!(clean.truncated);
        assert_eq!(clean.elements[0].label, "Save Now");
        assert_eq!(clean.elements[0].window_address, "0xdeadbeef");
        assert!(!clean.elements.iter().any(|e| e.role.contains("password") || e.label.contains("Token")));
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
}
