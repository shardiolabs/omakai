//! Strict allowlisted keyboard input over Wayland via `wtype` (never through a shell).

use crate::wayland::StopToken;
use anyhow::{Context, Result, bail};
use omakai_core::config::PointerSpeed;
use std::process::Stdio;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;

/// Maximum text length accepted in a single `computer__type` call.
pub const MAX_TYPE_CHARS: usize = 2000;

/// Validated key combination ready to send via `wtype`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyCombo {
    pub modifiers: Vec<&'static str>,
    pub key: String,
    pub canonical: String,
}

/// Validate text for `computer__type`. Rejects NUL bytes, unexpected control characters, and empty input.
pub fn validate_type_text(text: &str) -> Result<()> {
    if text.is_empty() {
        bail!("`text` must not be empty.");
    }
    let count = text.chars().count();
    if count > MAX_TYPE_CHARS {
        bail!("`text` is too long ({count} characters; limit is {MAX_TYPE_CHARS}).");
    }
    for ch in text.chars() {
        if ch == '\0' {
            bail!("`text` must not contain NUL bytes.");
        }
        if ch.is_control() && ch != '\n' && ch != '\t' {
            bail!("`text` contains an unsupported control character (U+{:04X}). Use `computer__key` for special keys.", ch as u32);
        }
    }
    Ok(())
}

/// Parse and strictly validate a key combo such as `Return`, `ctrl+l`, `ctrl+shift+t`, `alt+F4`.
pub fn parse_key_combo(raw: &str) -> Result<KeyCombo> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        bail!("`combo` must not be empty (for example `Return`, `Escape`, `ctrl+l`, `alt+Tab`).");
    }
    let parts: Vec<&str> = trimmed.split('+').map(str::trim).filter(|p| !p.is_empty()).collect();
    if parts.is_empty() {
        bail!("Invalid key combo `{raw}`.");
    }

    let mut modifiers: Vec<&'static str> = Vec::new();
    for &part in &parts[..parts.len() - 1] {
        let m = canonical_modifier(part).ok_or_else(|| {
            anyhow::anyhow!(
                "Unsupported modifier `{part}` in `{raw}`. Allowed modifiers: ctrl, shift, alt, logo (super)."
            )
        })?;
        if !modifiers.contains(&m) {
            modifiers.push(m);
        }
    }

    let raw_key = parts[parts.len() - 1];
    let key = canonical_key(raw_key).ok_or_else(|| {
        anyhow::anyhow!(
            "Unsupported key `{raw_key}` in `{raw}`. Use a single ASCII character or a standard XKB key name (Return, Tab, Escape, BackSpace, Delete, space, Up, Down, Left, Right, Home, End, Page_Up, Page_Down, F1..F12)."
        )
    })?;

    let mut labels: Vec<&str> = modifiers.clone();
    labels.push(&key);
    let canonical = labels.join("+");
    Ok(KeyCombo { modifiers, key, canonical })
}

fn canonical_modifier(raw: &str) -> Option<&'static str> {
    match raw.to_ascii_lowercase().as_str() {
        "ctrl" | "control" => Some("ctrl"),
        "shift" => Some("shift"),
        "alt" | "meta" => Some("alt"),
        "logo" | "super" | "win" | "mod4" => Some("logo"),
        _ => None,
    }
}

fn canonical_key(raw: &str) -> Option<String> {
    match raw.to_ascii_lowercase().as_str() {
        "return" | "enter" => return Some("Return".into()),
        "tab" => return Some("Tab".into()),
        "escape" | "esc" => return Some("Escape".into()),
        "backspace" | "bs" => return Some("BackSpace".into()),
        "delete" | "del" => return Some("Delete".into()),
        "space" => return Some("space".into()),
        "up" => return Some("Up".into()),
        "down" => return Some("Down".into()),
        "left" => return Some("Left".into()),
        "right" => return Some("Right".into()),
        "home" => return Some("Home".into()),
        "end" => return Some("End".into()),
        "page_up" | "pageup" | "pgup" => return Some("Page_Up".into()),
        "page_down" | "pagedown" | "pgdn" => return Some("Page_Down".into()),
        "minus" => return Some("minus".into()),
        "plus" => return Some("plus".into()),
        "equal" | "equals" => return Some("equal".into()),
        "slash" => return Some("slash".into()),
        "period" => return Some("period".into()),
        "comma" => return Some("comma".into()),
        "f1" => return Some("F1".into()),
        "f2" => return Some("F2".into()),
        "f3" => return Some("F3".into()),
        "f4" => return Some("F4".into()),
        "f5" => return Some("F5".into()),
        "f6" => return Some("F6".into()),
        "f7" => return Some("F7".into()),
        "f8" => return Some("F8".into()),
        "f9" => return Some("F9".into()),
        "f10" => return Some("F10".into()),
        "f11" => return Some("F11".into()),
        "f12" => return Some("F12".into()),
        _ => {}
    }

    let mut chars = raw.chars();
    let ch = chars.next()?;
    if chars.next().is_some() {
        return None;
    }
    if ch.is_ascii_alphanumeric() {
        return Some(ch.to_string());
    }
    // Common printable ASCII punctuation mapped to XKB keysyms.
    let sym = match ch {
        '-' => "minus",
        '=' => "equal",
        '/' => "slash",
        '.' => "period",
        ',' => "comma",
        ';' => "semicolon",
        ':' => "colon",
        '[' => "bracketleft",
        ']' => "bracketright",
        '\\' => "backslash",
        '\'' => "apostrophe",
        '`' => "grave",
        ' ' => "space",
        _ => return None,
    };
    Some(sym.into())
}

/// Build the `wtype` argument vector for a validated [`KeyCombo`].
pub fn key_combo_argv(combo: &KeyCombo) -> Vec<String> {
    let mut args = Vec::new();
    for m in &combo.modifiers {
        args.push("-M".into());
        args.push((*m).into());
    }
    args.push("-k".into());
    args.push(combo.key.clone());
    for m in combo.modifiers.iter().rev() {
        args.push("-m".into());
        args.push((*m).into());
    }
    args
}

/// Split text into chunks containing at most `max_unique` distinct characters.
///
/// `wtype` synthesizes sequential evdev keycodes (1, 2, 3, ...) for each distinct character
/// in one invocation. Keeping each chunk <= 10 distinct characters guarantees synthetic
/// keycodes never reach 14 (`KEY_BACKSPACE`), 15 (`KEY_TAB`), or 28 (`KEY_ENTER`), which
/// Chromium/Electron's Ozone Wayland backend otherwise misinterprets as editing keys.
pub fn chunk_by_unique_chars(text: &str, max_unique: usize) -> Vec<String> {
    let limit = max_unique.max(1);
    let mut chunks = Vec::new();
    let mut current = String::new();
    let mut seen: Vec<char> = Vec::with_capacity(limit);

    for ch in text.chars() {
        if !seen.contains(&ch) {
            if seen.len() >= limit {
                chunks.push(std::mem::take(&mut current));
                seen.clear();
            }
            seen.push(ch);
        }
        current.push(ch);
    }
    if !current.is_empty() {
        chunks.push(current);
    }
    chunks
}

/// Inject text into the focused Wayland window via `wtype -` (stdin avoids argv exposure and leading `-` bugs).
/// Respects `speed` cadence and aborts cleanly (killing `wtype`) if `stop` triggers or the future is dropped.
pub async fn send_text(text: &str, speed: PointerSpeed, stop: &StopToken) -> Result<()> {
    validate_type_text(text)?;
    let (delay_ms, hold_ms) = match speed {
        PointerSpeed::Human => ("52", "60"),
        PointerSpeed::Fast => ("18", "40"),
        PointerSpeed::Instant => ("10", "40"),
    };
    send_text_with_binary("wtype", text, delay_ms, hold_ms, stop).await
}

async fn send_text_with_binary(
    binary: &str,
    text: &str,
    delay_ms: &str,
    hold_ms: &str,
    stop: &StopToken,
) -> Result<()> {
    for chunk in chunk_by_unique_chars(text, 10) {
        stop.check_async().await?;
        let mut cmd = Command::new(binary);
        // Small inter-key delay + trailing hold prevents clients from dropping the last key on virtual-keyboard teardown.
        cmd.args(["-d", delay_ms, "-", "-s", hold_ms])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        apply_wayland_env(&mut cmd);

        let mut child = cmd
            .spawn()
            .context("Could not run `wtype`. Install `wtype` to send Wayland keyboard input.")?;
        let stderr_pipe = child.stderr.take();
        let stderr_task = tokio::spawn(async move {
            let mut buf = Vec::new();
            if let Some(mut s) = stderr_pipe {
                let _ = s.read_to_end(&mut buf).await;
            }
            buf
        });

        if let Some(mut stdin) = child.stdin.take() {
            let write_res = tokio::select! {
                biased;
                _ = stop.wait_stopped() => {
                    drop(stdin);
                    let _ = child.kill().await;
                    stderr_task.abort();
                    stop.check_async().await?;
                    bail!("Desktop typing was cancelled.");
                }
                res = stdin.write_all(chunk.as_bytes()) => res,
            };
            drop(stdin);
            if let Err(e) = write_res {
                let _ = child.kill().await;
                stderr_task.abort();
                return Err(e).context("Failed to pass text to `wtype`.");
            }
        }

        let status = tokio::select! {
            biased;
            _ = stop.wait_stopped() => {
                let _ = child.kill().await;
                stderr_task.abort();
                stop.check()?;
                bail!("Desktop typing was cancelled.");
            }
            res = child.wait() => res.context("Failed waiting for `wtype`.")?,
        };
        let stderr_bytes = stderr_task.await.unwrap_or_default();
        if !status.success() {
            let stderr = String::from_utf8_lossy(&stderr_bytes).trim().to_string();
            bail!("`wtype` failed ({}): {}", status, stderr);
        }
    }
    Ok(())
}

/// Inject a validated key combo into the focused Wayland window via `wtype`.
/// Aborts cleanly (killing `wtype`) if `stop` triggers or the future is dropped.
pub async fn send_key(combo: &KeyCombo, stop: &StopToken) -> Result<()> {
    send_key_with_binary("wtype", combo, stop).await
}

async fn send_key_with_binary(binary: &str, combo: &KeyCombo, stop: &StopToken) -> Result<()> {
    stop.check_async().await?;
    let mut cmd = Command::new(binary);
    cmd.args(key_combo_argv(combo))
        .args(["-s", "50"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    apply_wayland_env(&mut cmd);

    let mut child = cmd
        .spawn()
        .context("Could not run `wtype`. Install `wtype` to send Wayland keyboard input.")?;
    let stderr_pipe = child.stderr.take();
    let stderr_task = tokio::spawn(async move {
        let mut buf = Vec::new();
        if let Some(mut s) = stderr_pipe {
            let _ = s.read_to_end(&mut buf).await;
        }
        buf
    });

    let status = tokio::select! {
        biased;
        _ = stop.wait_stopped() => {
            let _ = child.kill().await;
            stderr_task.abort();
            stop.check_async().await?;
            bail!("Desktop key press was cancelled.");
        }
        res = child.wait() => res.context("Failed waiting for `wtype`.")?,
    };
    let stderr_bytes = stderr_task.await.unwrap_or_default();
    if !status.success() {
        let stderr = String::from_utf8_lossy(&stderr_bytes).trim().to_string();
        bail!("`wtype` failed ({}): {}", status, stderr);
    }
    Ok(())
}

/// Ensure `WAYLAND_DISPLAY` is populated when `omakaid` started before the compositor exported it.
pub(crate) fn apply_wayland_env(cmd: &mut Command) {
    if std::env::var_os("WAYLAND_DISPLAY").filter(|v| !v.is_empty()).is_some() {
        return;
    }
    if let Ok(sock) = crate::wayland::resolve_wayland_socket()
        && let Some(name) = sock.file_name()
    {
        cmd.env("WAYLAND_DISPLAY", name);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_valid_combos_and_builds_argv() {
        let c = parse_key_combo("ctrl+shift+t").unwrap();
        assert_eq!(c.canonical, "ctrl+shift+t");
        assert_eq!(
            key_combo_argv(&c),
            vec!["-M", "ctrl", "-M", "shift", "-k", "t", "-m", "shift", "-m", "ctrl"]
        );

        let enter = parse_key_combo("enter").unwrap();
        assert_eq!(enter.canonical, "Return");
        assert_eq!(key_combo_argv(&enter), vec!["-k", "Return"]);

        let win = parse_key_combo("super+F4").unwrap();
        assert_eq!(win.canonical, "logo+F4");
    }

    #[test]
    fn rejects_invalid_combos_and_control_chars() {
        assert!(parse_key_combo("").is_err());
        assert!(parse_key_combo("ctrl+$(id)").is_err());
        assert!(parse_key_combo("hyper+a").is_err());
        assert!(validate_type_text("").is_err());
        assert!(validate_type_text("hi\x00there").is_err());
        assert!(validate_type_text("hi\x1b[31m").is_err());
        assert!(validate_type_text("hello\nworld\t123").is_ok());
    }

    #[test]
    fn chunks_text_by_unique_character_limit() {
        let chunks = chunk_by_unique_chars("Hello from Wayland!", 10);
        assert_eq!(chunks.concat(), "Hello from Wayland!");
        assert!(chunks.len() >= 2);
        for chunk in chunks {
            let mut uniq: Vec<char> = chunk.chars().collect();
            uniq.sort_unstable();
            uniq.dedup();
            assert!(uniq.len() <= 10, "chunk `{chunk}` had {} unique chars", uniq.len());
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn send_text_and_send_key_abort_and_kill_child_promptly() {
        use omakai_core::CancellationToken;
        use std::time::{Duration, Instant};

        let dir = tempfile::tempdir().unwrap();
        let stub = dir.path().join("fake-wtype");
        let log = dir.path().join("calls.log");
        // Stub logs each invocation and sleeps 5s so cancellation must kill it immediately.
        omakai_testkit::write_executable(
            &stub,
            &format!("#!/bin/sh\necho chunk >> \"{}\"\nsleep 5\n", log.display()),
        );

        let cancel = CancellationToken::new();
        let stop = StopToken::from_cancel(cancel.clone());

        let cancel_bg = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(30)).await;
            cancel_bg.cancel();
        });

        let started = Instant::now();
        // Multi-chunk text (> 10 unique chars) so second chunk must never run.
        let res = send_text_with_binary(
            stub.to_str().unwrap(),
            "abcdefghijklmnopqrstuv",
            "10",
            "40",
            &stop,
        )
        .await;
        let elapsed = started.elapsed();

        assert!(res.is_err(), "expected cancellation error");
        assert!(elapsed < Duration::from_millis(300), "wtype was not killed promptly: {elapsed:?}");
        let lines = std::fs::read_to_string(&log).unwrap_or_default();
        assert_eq!(lines.lines().count(), 1, "subsequent chunks must not spawn after cancel");

        // Pre-cancelled token refuses send_key before even spawning.
        let combo = parse_key_combo("Return").unwrap();
        assert!(send_key_with_binary(stub.to_str().unwrap(), &combo, &stop).await.is_err());
        let lines_after = std::fs::read_to_string(&log).unwrap_or_default();
        assert_eq!(lines_after.lines().count(), 1, "pre-cancelled send_key must not spawn");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn interference_guard_blocks_typing_and_keys_before_spawning_wtype() {
        use crate::wayland::{INTERFERENCE_ERROR_MSG, InterferenceGuard};
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};

        let dir = tempfile::tempdir().unwrap();
        let stub = dir.path().join("fake-wtype");
        let log = dir.path().join("calls.log");
        omakai_testkit::write_executable(
            &stub,
            &format!("#!/bin/sh\necho ran >> \"{}\"\n", log.display()),
        );

        let paused = Arc::new(AtomicBool::new(false));
        let paused_cb = paused.clone();
        let guard = InterferenceGuard::new(
            Arc::new(|| Some((400.0, 400.0))),
            Arc::new(move || paused_cb.store(true, Ordering::SeqCst)),
        );
        guard.record_virtual(100.0, 100.0);
        let stop = StopToken::from_atomic(paused.clone()).with_interference(guard);

        let err1 = send_text_with_binary(stub.to_str().unwrap(), "hello", "10", "40", &stop)
            .await
            .unwrap_err();
        assert_eq!(err1.to_string(), INTERFERENCE_ERROR_MSG);
        assert!(paused.load(Ordering::SeqCst));

        let combo = parse_key_combo("Return").unwrap();
        let err2 = send_key_with_binary(stub.to_str().unwrap(), &combo, &stop)
            .await
            .unwrap_err();
        assert_eq!(err2.to_string(), INTERFERENCE_ERROR_MSG);
        assert!(!log.exists(), "wtype must not spawn after interference detection");
    }
}
