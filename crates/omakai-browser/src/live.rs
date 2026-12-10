//! Live browser preview and remote takeover server for chat clients (Telegram, WhatsApp).
//!
//! Serves a mobile viewer page (`/s/<token>`) that long-polls `/s/<token>/frame?seq=N` for live
//! JPEG frames captured from the managed browser while a viewer is connected, and lets the user
//! tap "Take control" (to pause the agent and tap/scroll/type directly on the page) or "Stop task"
//! (to cancel the active turn).
//!
//! - Off by default: enabled via `omakaid --tailscale` (`[browser] tailscale = true`), which
//!   exposes a loopback server over Tailscale Serve HTTPS, or by explicitly setting both
//!   `live_bind` and `live_public_url`.
//! - Zero overhead when idle: frames are captured only while a viewer holds an active lease.
//! - Never captures or controls an attached user browser (`attach_existing`); managed browser only.

use crate::cdp::CdpClient;
use crate::preview::{self, Preview};
use crate::tailscale::TailscaleServe;
use anyhow::{Context, Result, bail};
use omakai_core::CancellationToken;
use omakai_core::config::BrowserConfig;
use rustls::ServerConfig;
use rustls_pki_types::pem::PemObject;
use rustls_pki_types::{CertificateDer, PrivateKeyDer};
use serde_json::{Value, json};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::{Notify, watch};
use tokio_rustls::TlsAcceptor;

/// Default loopback bind address used when `tailscale = true` and `live_bind` is empty.
const DEFAULT_TAILSCALE_BIND: &str = "127.0.0.1:18443";
/// How long an issued viewer token stays valid.
const TOKEN_TTL: Duration = Duration::from_secs(15 * 60);
/// Keep capturing live frames for this long after the last `/frame` request.
const VIEWER_LEASE: Duration = Duration::from_secs(12);
/// Capture cadence while at least one viewer is watching (~4 fps for smooth transitions).
const FRAME_INTERVAL: Duration = Duration::from_millis(250);
/// Maximum long-poll wait for a newer frame before returning 204.
const FRAME_POLL_WAIT: Duration = Duration::from_secs(4);
/// Maximum HTTP request head we will read.
const MAX_REQ_BYTES: usize = 8192;
/// Maximum HTTP POST body for control/input commands.
const MAX_BODY_BYTES: usize = 4096;

#[derive(Clone)]
struct FrameState {
    seq: u64,
    preview: Option<Preview>,
    activity: String,
    control: bool,
    running: bool,
}

struct TokenSlot {
    token: String,
    expires_at: Instant,
}

struct Shared {
    public_url: String,
    cdp: Arc<CdpClient>,
    stop: CancellationToken,
    token: Mutex<Option<TokenSlot>>,
    viewer_until: Mutex<Option<Instant>>,
    activity: Mutex<String>,
    active_cancel: Mutex<Option<CancellationToken>>,
    wake_pump: Notify,
    frames_tx: watch::Sender<FrameState>,
    frames_rx: watch::Receiver<FrameState>,
}

impl Shared {
    fn is_running(&self) -> bool {
        self.active_cancel
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
            .is_some_and(|c| !c.is_cancelled())
    }

    fn broadcast_meta(&self) {
        let cur = self.frames_rx.borrow().clone();
        let activity = self.activity.lock().unwrap_or_else(|p| p.into_inner()).clone();
        let control = self.cdp.is_taken_over();
        let running = self.is_running();
        let _ = self.frames_tx.send(FrameState {
            seq: cur.seq.saturating_add(1),
            preview: cur.preview,
            activity,
            control,
            running,
        });
    }
}

pub(crate) struct LiveServer {
    shared: Arc<Shared>,
    stop: CancellationToken,
    tailscale: Option<TailscaleServe>,
}

impl LiveServer {
    /// Start the live preview server when `tailscale = true` or when both `live_bind` and
    /// `live_public_url` are set. Logs a warning and returns `None` on setup failure so the
    /// daemon still starts.
    pub(crate) fn maybe_start(config: &BrowserConfig, cdp: Arc<CdpClient>) -> Option<Arc<Self>> {
        let explicit_bind = config.live_bind.trim();
        let explicit_public = config.live_public_url.trim().trim_end_matches('/');

        let bind = if !explicit_bind.is_empty() {
            explicit_bind
        } else if config.tailscale {
            DEFAULT_TAILSCALE_BIND
        } else {
            return None;
        };

        if !config.tailscale && explicit_public.is_empty() {
            return None;
        }

        let tls = match (&config.live_tls_cert, &config.live_tls_key) {
            (Some(cert), Some(key)) => match load_tls_acceptor(cert, key) {
                Ok(acceptor) => Some(acceptor),
                Err(e) => {
                    tracing::warn!("live browser preview disabled: cannot load TLS cert/key: {e:#}");
                    return None;
                }
            },
            (None, None) => None,
            _ => {
                tracing::warn!("live browser preview disabled: set both live_tls_cert and live_tls_key, or neither");
                return None;
            }
        };

        let std_listener = match std::net::TcpListener::bind(bind) {
            Ok(l) => l,
            Err(e) => {
                tracing::warn!("live browser preview disabled: cannot bind {bind}: {e}");
                return None;
            }
        };
        if let Err(e) = std_listener.set_nonblocking(true) {
            tracing::warn!("live browser preview disabled: cannot configure socket on {bind}: {e}");
            return None;
        }
        let bound_addr = std_listener.local_addr().ok().map(|a| a.to_string()).unwrap_or_else(|| bind.to_string());

        let (public_url, tailscale) = if !explicit_public.is_empty() {
            (explicit_public.to_string(), None)
        } else {
            match TailscaleServe::start(&bound_addr, config.tailscale_port) {
                Ok(ts) => {
                    let url = ts.public_url().to_string();
                    (url, Some(ts))
                }
                Err(e) => {
                    tracing::warn!("live browser preview disabled: {e:#}");
                    return None;
                }
            }
        };

        let stop = CancellationToken::new();
        let (frames_tx, frames_rx) = watch::channel(FrameState {
            seq: 0,
            preview: None,
            activity: "Completed".into(),
            control: false,
            running: false,
        });
        let shared = Arc::new(Shared {
            public_url,
            cdp: cdp.clone(),
            stop: stop.clone(),
            token: Mutex::new(None),
            viewer_until: Mutex::new(None),
            activity: Mutex::new("Completed".into()),
            active_cancel: Mutex::new(None),
            wake_pump: Notify::new(),
            frames_tx: frames_tx.clone(),
            frames_rx,
        });

        let accept_shared = shared.clone();
        let accept_stop = stop.clone();
        let has_tls = tls.is_some();
        let has_tailscale = tailscale.is_some();
        tokio::spawn(async move {
            let listener = match TcpListener::from_std(std_listener) {
                Ok(l) => l,
                Err(e) => {
                    tracing::warn!("live browser preview accept loop failed: {e}");
                    return;
                }
            };
            tracing::info!(
                bind = %bound_addr,
                public_url = %accept_shared.public_url,
                tls = has_tls,
                tailscale = has_tailscale,
                "live browser preview server listening"
            );
            loop {
                tokio::select! {
                    _ = accept_stop.cancelled() => break,
                    accepted = listener.accept() => {
                        let Ok((stream, _)) = accepted else { continue };
                        let shared = accept_shared.clone();
                        let tls = tls.clone();
                        tokio::spawn(async move {
                            if let Some(acceptor) = tls {
                                match tokio::time::timeout(Duration::from_secs(5), acceptor.accept(stream)).await {
                                    Ok(Ok(tls_stream)) => handle_conn(tls_stream, shared).await,
                                    Ok(Err(e)) => tracing::debug!("live preview TLS handshake failed: {e}"),
                                    Err(_) => tracing::debug!("live preview TLS handshake timed out"),
                                }
                            } else {
                                handle_conn(stream, shared).await;
                            }
                        });
                    }
                }
            }
        });

        let pump_shared = shared.clone();
        let pump_stop = stop.clone();
        tokio::spawn(async move {
            frame_pump(cdp, pump_shared, frames_tx, pump_stop).await;
        });

        Some(Arc::new(Self { shared, stop, tailscale }))
    }

    /// Return a live viewer URL with a fresh (or still-valid) short-lived session token.
    pub(crate) fn viewer_url(&self) -> String {
        let now = Instant::now();
        let mut slot = self.shared.token.lock().unwrap_or_else(|p| p.into_inner());
        let token = match slot.as_ref() {
            Some(existing) if existing.expires_at > now + Duration::from_secs(60) => existing.token.clone(),
            _ => {
                let fresh = random_hex(16);
                *slot = Some(TokenSlot { token: fresh.clone(), expires_at: now + TOKEN_TTL });
                fresh
            }
        };
        format!("{}/s/{token}", self.shared.public_url)
    }

    /// Update the short status label shown in the live viewer header (e.g. "Opening example.org...").
    pub(crate) fn set_activity(&self, status: &str) {
        let clean = sanitize_header_value(status);
        let label = if clean.is_empty() { "Completed".to_string() } else { clean };
        {
            let mut guard = self.shared.activity.lock().unwrap_or_else(|p| p.into_inner());
            if *guard == label {
                return;
            }
            *guard = label;
        }
        self.shared.broadcast_meta();
    }

    /// Register or clear the currently running turn's cancel token so "Stop task" can cancel it.
    pub(crate) fn set_active_turn(&self, cancel: Option<CancellationToken>) {
        *self.shared.active_cancel.lock().unwrap_or_else(|p| p.into_inner()) = cancel;
        self.shared.broadcast_meta();
    }

    pub(crate) fn shutdown(&self) {
        self.shared.cdp.set_takeover(false);
        self.stop.cancel();
        if let Some(ts) = &self.tailscale {
            ts.stop();
        }
    }
}

async fn frame_pump(
    cdp: Arc<CdpClient>,
    shared: Arc<Shared>,
    tx: watch::Sender<FrameState>,
    stop: CancellationToken,
) {
    let mut seq = 0u64;
    loop {
        if stop.is_cancelled() {
            break;
        }
        let active = {
            let until = shared.viewer_until.lock().unwrap_or_else(|p| p.into_inner());
            until.is_some_and(|t| t > Instant::now())
        };
        if !active {
            tokio::select! {
                _ = stop.cancelled() => break,
                _ = shared.wake_pump.notified() => continue,
            }
        }
        if let Some(shot) = preview::capture(&cdp, &stop).await {
            let cur_seq = shared.frames_rx.borrow().seq;
            seq = seq.max(cur_seq).saturating_add(1);
            let activity = shared.activity.lock().unwrap_or_else(|p| p.into_inner()).clone();
            let control = cdp.is_taken_over();
            let running = shared.is_running();
            let _ = tx.send(FrameState { seq, preview: Some(shot), activity, control, running });
        }
        tokio::select! {
            _ = stop.cancelled() => break,
            _ = shared.wake_pump.notified() => {}
            _ = tokio::time::sleep(FRAME_INTERVAL) => {}
        }
    }
}

async fn handle_conn<S>(mut stream: S, shared: Arc<Shared>)
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut buf = Vec::with_capacity(1024);
    let mut tmp = [0u8; 1024];
    let head_end = loop {
        let n = match tokio::time::timeout(Duration::from_secs(5), stream.read(&mut tmp)).await {
            Ok(Ok(0)) | Ok(Err(_)) | Err(_) => return,
            Ok(Ok(n)) => n,
        };
        buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos;
        }
        if buf.len() > MAX_REQ_BYTES {
            let _ = write_response(&mut stream, "413 Payload Too Large", "text/plain", &[], b"too large").await;
            return;
        }
    };
    let head = String::from_utf8_lossy(&buf[..head_end]).into_owned();
    let first = head.lines().next().unwrap_or("");
    let mut parts = first.split_whitespace();
    let method = parts.next().unwrap_or("");
    let target = parts.next().unwrap_or("");
    if !matches!(method, "GET" | "POST") {
        let _ = write_response(&mut stream, "405 Method Not Allowed", "text/plain", &[], b"method not allowed").await;
        return;
    }

    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let Some(rest) = path.strip_prefix("/s/") else {
        let _ = write_response(&mut stream, "404 Not Found", "text/plain", &[], b"not found").await;
        return;
    };
    let (token, sub) = match rest.split_once('/') {
        Some((t, s)) => (t, s),
        None => (rest, ""),
    };
    if !verify_token(&shared, token) {
        let _ = write_response(&mut stream, "403 Forbidden", "text/plain", &[], b"session expired or invalid").await;
        return;
    }

    let body = if method == "POST" {
        let content_len = parse_content_length(&head);
        if content_len > MAX_BODY_BYTES {
            let _ = write_response(&mut stream, "413 Payload Too Large", "text/plain", &[], b"body too large").await;
            return;
        }
        let body_start = head_end + 4;
        while buf.len().saturating_sub(body_start) < content_len {
            let n = match tokio::time::timeout(Duration::from_secs(3), stream.read(&mut tmp)).await {
                Ok(Ok(0)) | Ok(Err(_)) | Err(_) => break,
                Ok(Ok(n)) => n,
            };
            buf.extend_from_slice(&tmp[..n]);
        }
        let available = buf.len().saturating_sub(body_start).min(content_len);
        buf[body_start..body_start + available].to_vec()
    } else {
        Vec::new()
    };

    match (method, sub) {
        ("GET", "") => {
            touch_viewer(&shared);
            let html = viewer_html(token);
            let _ = write_response(&mut stream, "200 OK", "text/html; charset=utf-8", &[], html.as_bytes()).await;
        }
        ("GET", "frame") => {
            touch_viewer(&shared);
            let want_after = parse_seq(query);
            let mut rx = shared.frames_rx.clone();
            let frame = {
                let cur = rx.borrow().clone();
                if cur.seq > want_after && cur.preview.is_some() {
                    Some(cur)
                } else {
                    match tokio::time::timeout(FRAME_POLL_WAIT, rx.changed()).await {
                        Ok(Ok(())) => {
                            let next = rx.borrow().clone();
                            if next.seq > want_after && next.preview.is_some() { Some(next) } else { None }
                        }
                        _ => None,
                    }
                }
            };
            match frame {
                Some(FrameState { seq, preview: Some(p), activity, control, running }) => {
                    let seq_s = seq.to_string();
                    let title = sanitize_header_value(&p.title);
                    let host = sanitize_header_value(&p.host);
                    let act = sanitize_header_value(&activity);
                    let ctrl = if control { "1" } else { "0" };
                    let run = if running { "1" } else { "0" };
                    let extra = [
                        ("X-Seq", seq_s.as_str()),
                        ("X-Host", host.as_str()),
                        ("X-Title", title.as_str()),
                        ("X-Activity", act.as_str()),
                        ("X-Control", ctrl),
                        ("X-Running", run),
                    ];
                    let _ = write_response(&mut stream, "200 OK", "image/jpeg", &extra, &p.jpeg).await;
                }
                _ => {
                    let ctrl = if shared.cdp.is_taken_over() { "1" } else { "0" };
                    let run = if shared.is_running() { "1" } else { "0" };
                    let extra = [("X-Control", ctrl), ("X-Running", run)];
                    let _ = write_response(&mut stream, "204 No Content", "text/plain", &extra, b"").await;
                }
            }
        }
        ("POST", "control") => {
            touch_viewer(&shared);
            let parsed: Value = serde_json::from_slice(&body).unwrap_or_else(|_| json!({}));
            let active = parsed.get("active").and_then(Value::as_bool).unwrap_or(false);
            if active && shared.cdp.uses_external_browser() {
                let msg = json!({ "error": "Remote control is only available for Omakai's managed browser." }).to_string();
                let _ = write_response(&mut stream, "403 Forbidden", "application/json", &[], msg.as_bytes()).await;
                return;
            }
            shared.cdp.set_takeover(active);
            {
                let mut guard = shared.activity.lock().unwrap_or_else(|p| p.into_inner());
                *guard = if active {
                    "In control".to_string()
                } else if shared.is_running() {
                    "Resuming agent...".to_string()
                } else {
                    "Completed".to_string()
                };
            }
            shared.broadcast_meta();
            shared.wake_pump.notify_one();
            let resp = json!({ "control": active, "running": shared.is_running() }).to_string();
            let _ = write_response(&mut stream, "200 OK", "application/json", &[], resp.as_bytes()).await;
        }
        ("POST", "input") => {
            touch_viewer(&shared);
            if !shared.cdp.is_taken_over() {
                let msg = json!({ "error": "Tap Take control before interacting with the page." }).to_string();
                let _ = write_response(&mut stream, "409 Conflict", "application/json", &[], msg.as_bytes()).await;
                return;
            }
            let parsed: Value = match serde_json::from_slice(&body) {
                Ok(v) => v,
                Err(_) => {
                    let _ = write_response(&mut stream, "400 Bad Request", "application/json", &[], br#"{"error":"invalid json"}"#).await;
                    return;
                }
            };
            let kind = parsed.get("kind").and_then(Value::as_str).unwrap_or("");
            let res = match kind {
                "click" => {
                    let nx = parsed.get("nx").and_then(Value::as_f64).unwrap_or(0.5);
                    let ny = parsed.get("ny").and_then(Value::as_f64).unwrap_or(0.5);
                    shared.cdp.dispatch_click(nx, ny, &shared.stop).await
                }
                "scroll" => {
                    let dy = parsed.get("dy").and_then(Value::as_f64).unwrap_or(360.0);
                    shared.cdp.dispatch_scroll(dy, &shared.stop).await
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
                    let _ = write_response(&mut stream, "200 OK", "application/json", &[], br#"{"ok":true}"#).await;
                }
                Err(e) => {
                    let msg = json!({ "error": format!("{e:#}") }).to_string();
                    let _ = write_response(&mut stream, "400 Bad Request", "application/json", &[], msg.as_bytes()).await;
                }
            }
        }
        ("POST", "stop") => {
            touch_viewer(&shared);
            let stopped = {
                let guard = shared.active_cancel.lock().unwrap_or_else(|p| p.into_inner());
                if let Some(cancel) = guard.as_ref() {
                    cancel.cancel();
                    true
                } else {
                    false
                }
            };
            shared.cdp.set_takeover(false);
            {
                let mut guard = shared.activity.lock().unwrap_or_else(|p| p.into_inner());
                *guard = if stopped { "Stopped".to_string() } else { "Completed".to_string() };
            }
            shared.broadcast_meta();
            shared.wake_pump.notify_one();
            let resp = json!({ "stopped": stopped }).to_string();
            let _ = write_response(&mut stream, "200 OK", "application/json", &[], resp.as_bytes()).await;
        }
        _ => {
            let _ = write_response(&mut stream, "404 Not Found", "text/plain", &[], b"not found").await;
        }
    }
}

fn parse_content_length(head: &str) -> usize {
    for line in head.lines().skip(1) {
        if let Some((name, val)) = line.split_once(':')
            && name.trim().eq_ignore_ascii_case("content-length")
            && let Ok(n) = val.trim().parse::<usize>()
        {
            return n;
        }
    }
    0
}

fn touch_viewer(shared: &Shared) {
    let mut until = shared.viewer_until.lock().unwrap_or_else(|p| p.into_inner());
    *until = Some(Instant::now() + VIEWER_LEASE);
    shared.wake_pump.notify_one();
}

fn verify_token(shared: &Shared, candidate: &str) -> bool {
    let slot = shared.token.lock().unwrap_or_else(|p| p.into_inner());
    let Some(slot) = slot.as_ref() else { return false };
    if slot.expires_at <= Instant::now() {
        return false;
    }
    constant_time_eq(slot.token.as_bytes(), candidate.as_bytes())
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

fn sanitize_header_value(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_ascii() && !c.is_ascii_control())
        .take(120)
        .collect()
}

async fn write_response<S: AsyncWrite + Unpin>(
    stream: &mut S,
    status: &str,
    content_type: &str,
    extra: &[(&str, &str)],
    body: &[u8],
) -> std::io::Result<()> {
    let mut head = format!(
        "HTTP/1.1 {status}\r\n\
         Content-Type: {content_type}\r\n\
         Content-Length: {}\r\n\
         Cache-Control: no-store\r\n\
         Referrer-Policy: no-referrer\r\n\
         X-Content-Type-Options: nosniff\r\n\
         Content-Security-Policy: default-src 'none'; img-src 'self' blob:; style-src 'unsafe-inline'; script-src 'unsafe-inline'; connect-src 'self'\r\n\
         Connection: close\r\n",
        body.len()
    );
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

fn load_tls_acceptor(cert_path: &Path, key_path: &Path) -> Result<TlsAcceptor> {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let certs: Vec<CertificateDer<'static>> = CertificateDer::pem_file_iter(cert_path)
        .with_context(|| format!("cannot read TLS certificate {}", cert_path.display()))?
        .collect::<std::result::Result<Vec<_>, _>>()
        .with_context(|| format!("cannot parse PEM certificate {}", cert_path.display()))?;
    if certs.is_empty() {
        bail!("no certificates found in {}", cert_path.display());
    }
    let key = PrivateKeyDer::from_pem_file(key_path)
        .with_context(|| format!("cannot read TLS private key {}", key_path.display()))?;
    let cfg = ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .context("TLS certificate and private key do not match")?;
    Ok(TlsAcceptor::from(Arc::new(cfg)))
}

fn random_hex(bytes: usize) -> String {
    let mut buf = vec![0u8; bytes];
    let _ = getrandom::fill(&mut buf);
    let mut out = String::with_capacity(bytes * 2);
    for b in buf {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

fn viewer_html(token: &str) -> String {
    format!(
        r#"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1,maximum-scale=1,user-scalable=no,viewport-fit=cover">
<title>Omakai Browser</title>
<style>
  * {{ box-sizing: border-box; margin: 0; padding: 0; -webkit-tap-highlight-color: transparent; }}
  html, body {{ width: 100%; height: 100%; background: #000; color: #f5f7fa; font-family: -apple-system, BlinkMacSystemFont, "SF Pro Text", "Segoe UI", Roboto, sans-serif; overflow: hidden; display: flex; flex-direction: column; }}
  header {{ padding: max(12px, env(safe-area-inset-top)) 16px 10px; background: #000; text-align: center; flex-shrink: 0; }}
  .title {{ font-size: 16px; font-weight: 600; color: #f5f7fa; white-space: nowrap; overflow: hidden; text-overflow: ellipsis; }}
  .sub {{ margin-top: 2px; font-size: 12px; color: #8b919a; display: inline-flex; align-items: center; gap: 6px; max-width: 100%; }}
  .dot {{ width: 7px; height: 7px; border-radius: 50%; background: #25d366; flex-shrink: 0; }}
  .dot.wait {{ background: #eab308; }}
  .dot.idle {{ background: #6b7280; }}
  .subtext {{ white-space: nowrap; overflow: hidden; text-overflow: ellipsis; }}
  main {{ flex: 1; display: flex; align-items: center; justify-content: center; overflow: hidden; background: #0a0b0d; position: relative; }}
  .stage {{ position: relative; max-width: 100%; max-height: 100%; display: flex; align-items: center; justify-content: center; }}
  #screen {{ max-width: 100vw; max-height: 100%; object-fit: contain; display: none; user-select: none; -webkit-user-select: none; touch-action: none; }}
  #screen.interactive {{ cursor: crosshair; box-shadow: 0 0 0 2px #25d366; }}
  #ripple {{ position: absolute; width: 28px; height: 28px; border-radius: 50%; border: 2px solid #25d366; background: rgba(37,211,102,0.28); transform: translate(-50%, -50%) scale(0.4); opacity: 0; pointer-events: none; transition: transform 240ms ease-out, opacity 240ms ease-out; }}
  #ripple.show {{ transform: translate(-50%, -50%) scale(1.25); opacity: 1; }}
  #empty {{ color: #8b919a; font-size: 14px; text-align: center; padding: 24px; }}
  .controls {{ display: none; padding: 8px 12px; gap: 6px; background: #111317; border-top: 1px solid #22262e; align-items: center; flex-shrink: 0; }}
  .controls.open {{ display: flex; }}
  .cbtn {{ height: 34px; min-width: 34px; padding: 0 9px; border-radius: 10px; border: 1px solid #2c313c; background: #1b1e24; color: #f5f7fa; font-size: 13px; font-weight: 600; cursor: pointer; flex-shrink: 0; }}
  .cbtn:active {{ background: #2c313c; }}
  #typeInput {{ flex: 1; min-width: 0; height: 34px; padding: 0 11px; border-radius: 10px; border: 1px solid #2c313c; background: #0b0d10; color: #f5f7fa; font-size: 14px; outline: none; }}
  #typeInput:focus {{ border-color: #25d366; }}
  .actions {{ display: flex; gap: 10px; padding: 10px 14px max(12px, env(safe-area-inset-bottom)); background: #000; border-top: 1px solid #181a1f; flex-shrink: 0; }}
  .pill {{ flex: 1; height: 46px; border-radius: 999px; border: none; font-size: 15px; font-weight: 600; cursor: pointer; transition: opacity 150ms ease, transform 80ms ease; }}
  .pill:active {{ transform: scale(0.98); }}
  .pill:disabled {{ opacity: 0.45; cursor: default; transform: none; }}
  .pill.stop {{ background: #24262a; color: #f5f7fa; border: 1px solid #32353b; }}
  .pill.take {{ background: #25d366; color: #06140b; }}
  .pill.resume {{ background: #f5f7fa; color: #0b0d10; }}
  .hint {{ display: none; text-align: center; font-size: 11px; color: #25d366; background: #0a170f; padding: 4px 10px; border-top: 1px solid #163321; flex-shrink: 0; }}
  .hint.open {{ display: block; }}
</style>
</head>
<body>
<header>
  <div class="title" id="title">Connecting to browser...</div>
  <div class="sub"><span class="dot wait" id="dot"></span><span class="subtext" id="sub">Omakai live view</span></div>
</header>
<main>
  <div id="empty">Waiting for the browser page...</div>
  <div class="stage">
    <img id="screen" alt="Live browser view" draggable="false">
    <div id="ripple"></div>
  </div>
</main>
<div class="hint" id="hint">You are in control — tap the page to click, swipe to scroll, or type below.</div>
<div class="controls" id="controls">
  <button class="cbtn" id="btnBack" title="Back">&#8592;</button>
  <button class="cbtn" id="btnReload" title="Reload">&#8635;</button>
  <button class="cbtn" id="btnUp" title="Scroll up">&#9650;</button>
  <button class="cbtn" id="btnDown" title="Scroll down">&#9660;</button>
  <input id="typeInput" type="text" placeholder="Type text..." autocomplete="off" autocorrect="off" autocapitalize="off">
  <button class="cbtn" id="btnSend">Send</button>
  <button class="cbtn" id="btnEnter" title="Enter">&#8629;</button>
  <button class="cbtn" id="btnBksp" title="Backspace">&#9003;</button>
</div>
<div class="actions">
  <button class="pill stop" id="btnStop">Stop task</button>
  <button class="pill take" id="btnControl">Take control</button>
</div>
<script>
const base = "/s/{token}";
const img = document.getElementById("screen");
const ripple = document.getElementById("ripple");
const empty = document.getElementById("empty");
const dot = document.getElementById("dot");
const titleEl = document.getElementById("title");
const subEl = document.getElementById("sub");
const hintEl = document.getElementById("hint");
const controlsEl = document.getElementById("controls");
const typeInput = document.getElementById("typeInput");
const btnStop = document.getElementById("btnStop");
const btnControl = document.getElementById("btnControl");

let seq = 0, frames = 0, prevUrl = null, inControl = false, isRunning = false;
let touchStartY = null, touchMoved = false;

function updateUi(act, host) {{
  btnControl.textContent = inControl ? "Resume agent" : "Take control";
  btnControl.className = inControl ? "pill resume" : "pill take";
  controlsEl.classList.toggle("open", inControl);
  hintEl.classList.toggle("open", inControl);
  img.classList.toggle("interactive", inControl);
  btnStop.disabled = !isRunning && !inControl;
  if (act !== undefined) {{
    const status = inControl ? "In control" : (act || (isRunning ? "Live" : "Completed"));
    subEl.textContent = host ? (status + " · " + host) : status;
    dot.className = inControl ? "dot" : (isRunning ? "dot" : "dot idle");
  }}
}}

async function post(path, payload) {{
  return fetch(base + path, {{
    method: "POST",
    headers: {{ "Content-Type": "application/json" }},
    body: JSON.stringify(payload || {{}}),
    cache: "no-store",
  }});
}}

async function sendInput(payload) {{
  if (!inControl) return;
  try {{ await post("/input", payload); }} catch (_) {{}}
}}

btnControl.addEventListener("click", async () => {{
  const next = !inControl;
  btnControl.disabled = true;
  try {{
    const res = await post("/control", {{ active: next }});
    if (res.ok) {{
      const data = await res.json();
      inControl = !!data.control;
      isRunning = !!data.running;
      updateUi(inControl ? "In control" : (isRunning ? "Resuming agent..." : "Completed"), "");
    }}
  }} finally {{
    btnControl.disabled = false;
  }}
}});

btnStop.addEventListener("click", async () => {{
  btnStop.disabled = true;
  try {{
    await post("/stop", {{}});
    inControl = false;
    isRunning = false;
    updateUi("Stopped", "");
  }} catch (_) {{}}
}});

function sendTapAt(clientX, clientY) {{
  if (!inControl) return;
  const rect = img.getBoundingClientRect();
  if (!rect.width || !rect.height) return;
  const nx = Math.max(0, Math.min(1, (clientX - rect.left) / rect.width));
  const ny = Math.max(0, Math.min(1, (clientY - rect.top) / rect.height));
  ripple.style.left = (clientX - rect.left) + "px";
  ripple.style.top = (clientY - rect.top) + "px";
  ripple.classList.remove("show");
  void ripple.offsetWidth;
  ripple.classList.add("show");
  setTimeout(() => ripple.classList.remove("show"), 260);
  sendInput({{ kind: "click", nx, ny }});
}}

img.addEventListener("click", (e) => {{
  if (touchMoved) {{ touchMoved = false; return; }}
  sendTapAt(e.clientX, e.clientY);
}});

img.addEventListener("touchstart", (e) => {{
  if (!inControl || e.touches.length !== 1) return;
  touchStartY = e.touches[0].clientY;
  touchMoved = false;
}}, {{ passive: true }});

img.addEventListener("touchmove", (e) => {{
  if (!inControl || touchStartY === null || e.touches.length !== 1) return;
  const y = e.touches[0].clientY;
  const dy = touchStartY - y;
  if (Math.abs(dy) > 28) {{
    touchMoved = true;
    touchStartY = y;
    sendInput({{ kind: "scroll", dy: dy * 2.5 }});
  }}
}}, {{ passive: true }});

img.addEventListener("touchend", () => {{ touchStartY = null; }}, {{ passive: true }});

document.getElementById("btnBack").addEventListener("click", () => sendInput({{ kind: "back" }}));
document.getElementById("btnReload").addEventListener("click", () => sendInput({{ kind: "reload" }}));
document.getElementById("btnUp").addEventListener("click", () => sendInput({{ kind: "scroll", dy: -420 }}));
document.getElementById("btnDown").addEventListener("click", () => sendInput({{ kind: "scroll", dy: 420 }}));
document.getElementById("btnEnter").addEventListener("click", () => sendInput({{ kind: "key", key: "Enter" }}));
document.getElementById("btnBksp").addEventListener("click", () => sendInput({{ kind: "key", key: "Backspace" }}));

async function submitText() {{
  const val = typeInput.value;
  if (!val) return;
  typeInput.value = "";
  await sendInput({{ kind: "text", text: val }});
}}
document.getElementById("btnSend").addEventListener("click", submitText);
typeInput.addEventListener("keydown", async (e) => {{
  if (e.key === "Enter") {{
    e.preventDefault();
    if (typeInput.value) {{
      await submitText();
    }} else {{
      await sendInput({{ kind: "key", key: "Enter" }});
    }}
  }}
}});

async function poll() {{
  while (true) {{
    try {{
      const res = await fetch(base + "/frame?seq=" + seq, {{ cache: "no-store" }});
      if (res.status === 403) {{
        dot.className = "dot idle";
        subEl.textContent = "Session expired";
        empty.textContent = "Preview link expired. Send another message to get a fresh link.";
        empty.style.display = "block";
        img.style.display = "none";
        return;
      }}
      const ctrlHdr = res.headers.get("X-Control");
      const runHdr = res.headers.get("X-Running");
      if (ctrlHdr !== null) inControl = ctrlHdr === "1";
      if (runHdr !== null) isRunning = runHdr === "1";
      if (res.status === 200) {{
        const nextSeq = Number(res.headers.get("X-Seq") || "0");
        const host = res.headers.get("X-Host") || "";
        const title = res.headers.get("X-Title") || host || "Browser";
        const act = res.headers.get("X-Activity") || "Completed";
        const blob = await res.blob();
        const url = URL.createObjectURL(blob);
        img.onload = () => {{
          if (prevUrl) URL.revokeObjectURL(prevUrl);
          prevUrl = url;
        }};
        img.src = url;
        img.style.display = "block";
        empty.style.display = "none";
        titleEl.textContent = title;
        updateUi(act, host);
        if (nextSeq > seq) seq = nextSeq;
        frames++;
      }} else if (res.status === 204) {{
        updateUi(undefined, "");
        if (frames === 0) subEl.textContent = "Waiting for browser...";
      }}
    }} catch (_) {{
      dot.className = "dot wait";
      subEl.textContent = "Reconnecting...";
      await new Promise(r => setTimeout(r, 1000));
    }}
  }}
}}
updateUi("Connecting", "");
poll();
</script>
</body>
</html>
"#
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_seq_content_length_and_constant_time_compares_tokens() {
        assert_eq!(parse_seq("seq=42"), 42);
        assert_eq!(parse_seq("a=1&seq=9&b=2"), 9);
        assert_eq!(parse_seq("other=1"), 0);
        assert_eq!(parse_content_length("POST /s/x/control HTTP/1.1\r\nContent-Length: 17\r\n"), 17);
        assert!(constant_time_eq(b"abcdef", b"abcdef"));
        assert!(!constant_time_eq(b"abcdef", b"abcdeg"));
        assert!(!constant_time_eq(b"abc", b"abcd"));
    }

    #[test]
    fn sanitizes_non_ascii_and_control_header_bytes() {
        assert_eq!(sanitize_header_value("Example\r\nX-Inject: 1 — Test"), "ExampleX-Inject: 1  Test");
    }

    #[tokio::test]
    async fn live_server_enforces_token_takeover_and_stop_task() {
        let dir = tempfile::tempdir().unwrap();
        let probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = probe.local_addr().unwrap();
        drop(probe);

        let cfg = BrowserConfig {
            enabled: true,
            live_bind: addr.to_string(),
            live_public_url: format!("http://{addr}"),
            ..BrowserConfig::default()
        };
        let cdp = Arc::new(CdpClient::new(cfg.clone(), dir.path().to_path_buf()));
        let server = LiveServer::maybe_start(&cfg, cdp.clone()).expect("live server started");
        let url = server.viewer_url();
        let http = reqwest::Client::new();

        // Unknown token is rejected.
        let bad = http.get(format!("http://{addr}/s/invalid")).send().await.unwrap();
        assert_eq!(bad.status(), reqwest::StatusCode::FORBIDDEN);

        // Valid token serves viewer HTML with strict headers.
        let ok = http.get(&url).send().await.unwrap();
        assert_eq!(ok.status(), reqwest::StatusCode::OK);
        assert!(ok.text().await.unwrap().contains("Take control"));

        // Input before Take control returns 409 Conflict.
        let denied = http
            .post(format!("{url}/input"))
            .json(&json!({ "kind": "click", "nx": 0.5, "ny": 0.5 }))
            .send()
            .await
            .unwrap();
        assert_eq!(denied.status(), reqwest::StatusCode::CONFLICT);

        // Taking control flips CdpClient takeover flag; resuming clears it.
        let take = http.post(format!("{url}/control")).json(&json!({ "active": true })).send().await.unwrap();
        assert_eq!(take.status(), reqwest::StatusCode::OK);
        assert!(cdp.is_taken_over());

        let turn_cancel = CancellationToken::new();
        server.set_active_turn(Some(turn_cancel.clone()));
        let stop = http.post(format!("{url}/stop")).json(&json!({})).send().await.unwrap();
        assert_eq!(stop.status(), reqwest::StatusCode::OK);
        assert!(turn_cancel.is_cancelled(), "Stop task must cancel active turn");
        assert!(!cdp.is_taken_over(), "Stop task releases takeover");

        server.shutdown();
    }
}
