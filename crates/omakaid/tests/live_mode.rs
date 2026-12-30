//! Integration tests for channel-scoped `/s/<token>` mode switching:
//! - Switching mode from a channel's `/s/<token>` updates only that channel's mode
//! - Global desktop `Hub` approval mode is untouched
//! - The running channel `Runner` is updated in-place (not restarted), so any active turn is
//!   NOT aborted and `/s/<token>` stays alive (subsequent `/frame` returns 200/204 with the new
//!   `X-Mode`, never 403)
//! - Read-only channels are rejected before mutating anything.

use omakai_channels::store::{self, ChannelFile};
use omakai_core::CancellationToken;
use omakai_proto::ApprovalMode;
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

fn free_addr() -> SocketAddr {
    let probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    probe.local_addr().unwrap()
}

struct HttpResp {
    status: u16,
    headers: HashMap<String, String>,
    body: String,
}

async fn http_req(addr: SocketAddr, method: &str, path: &str, json_body: Option<&str>) -> HttpResp {
    let mut stream = TcpStream::connect(addr).await.unwrap();
    let req = if let Some(body) = json_body {
        format!(
            "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nOrigin: http://{addr}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
    } else {
        format!("{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n")
    };
    stream.write_all(req.as_bytes()).await.unwrap();
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).await.unwrap();
    let text = String::from_utf8_lossy(&raw).into_owned();
    let (head, body) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
    let mut lines = head.split("\r\n");
    let status = lines
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(0);
    let mut headers = HashMap::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }
    HttpResp { status, headers, body: body.to_string() }
}

/// Minimal mock WhatsApp bridge that records `/updates` polls so we can confirm the channel's
/// `Runner` actually started and stays running without being torn down.
async fn fake_whatsapp() -> (String, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let polls = Arc::new(AtomicUsize::new(0));
    let polls_bg = polls.clone();
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else { break };
            let polls_bg = polls_bg.clone();
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                if n == 0 {
                    return;
                }
                let head = String::from_utf8_lossy(&buf[..n]);
                if head.contains("GET /updates") {
                    polls_bg.fetch_add(1, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(80)).await;
                    let body = r#"{"next_offset":1,"entry":[]}"#;
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                } else {
                    let body = r#"{"ok":true}"#;
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                }
            });
        }
    });
    (url, polls)
}

#[tokio::test(flavor = "multi_thread")]
async fn channel_web_mode_switch_is_channel_scoped_and_keeps_live_session_and_turn_alive() {
    let home = tempfile::tempdir().unwrap();
    // SAFETY: this is the only test in this integration test binary.
    unsafe {
        for (key, dir) in [
            ("OMAKAI_CONFIG_DIR", "config"),
            ("OMAKAI_DATA_DIR", "data"),
            ("OMAKAI_STATE_DIR", "state"),
            ("OMAKAI_RUNTIME_DIR", "run"),
            ("OMAKAI_SHARE_DIR", "share"),
        ] {
            std::env::set_var(key, home.path().join(dir));
        }
        std::env::set_var("HOME", home.path());
    }

    let (wa_url, polls) = fake_whatsapp().await;
    let ch_dir = store::dir();
    store::save(
        &ch_dir,
        "phone",
        &ChannelFile {
            kind: "whatsapp".into(),
            enabled: true,
            approvals: "ask".into(),
            chat_id: None,
            new_session_after_hours: 4,
            base_url: wa_url.clone(),
            previews: true,
            ..Default::default()
        },
    )
    .unwrap();
    store::save_key(&ch_dir, "phone", "test-wa-key").unwrap();

    store::save(
        &ch_dir,
        "readonly",
        &ChannelFile {
            kind: "whatsapp".into(),
            enabled: true,
            approvals: "read_only".into(),
            chat_id: None,
            new_session_after_hours: 4,
            base_url: wa_url,
            previews: true,
            ..Default::default()
        },
    )
    .unwrap();
    store::save_key(&ch_dir, "readonly", "test-ro-key").unwrap();

    let live_addr = free_addr();
    let dead_cdp = free_addr();
    let mut config = omakai_core::Config::default();
    config.approvals.notify = false;
    config.browser.enabled = true;
    config.browser.cdp_url = format!("http://{dead_cdp}");
    config.browser.live_bind = live_addr.to_string();
    config.browser.live_public_url = format!("http://{live_addr}");

    let built = omakaid::build(config).await.unwrap();
    built.daemon.start_channels();
    assert_eq!(built.hub.approval_mode(), ApprovalMode::Ask);

    // Wait for the live channel runner to poll once so we know it is actively running.
    for _ in 0..50 {
        if polls.load(Ordering::SeqCst) > 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(polls.load(Ordering::SeqCst) > 0, "channel runner should have started");

    // Simulate an active turn on `phone` with a live `/s/<token>` viewer link.
    let turn_cancel = CancellationToken::new();
    built.browser.live_turn_started("phone", turn_cancel.clone(), true);
    let live_url = built.browser.live_url("phone").expect("live viewer URL minted");
    let live_path = live_url.strip_prefix(&format!("http://{live_addr}")).unwrap().to_string();

    // Initial GET /s/<token>/mode reports `ask`.
    let res = http_req(live_addr, "GET", &format!("{live_path}/mode"), None).await;
    assert_eq!(res.status, 200);
    assert_eq!(serde_json::from_str::<serde_json::Value>(&res.body).unwrap()["mode"], "ask");

    // Switch mode from `/s/<token>` to `auto`.
    let res = http_req(live_addr, "POST", &format!("{live_path}/mode"), Some(r#"{"mode":"auto"}"#)).await;
    assert_eq!(res.status, 200, "body: {}", res.body);
    assert_eq!(serde_json::from_str::<serde_json::Value>(&res.body).unwrap()["mode"], "auto");

    // 1. Global desktop `Hub` approval mode MUST remain `ask`!
    assert_eq!(
        built.hub.approval_mode(),
        ApprovalMode::Ask,
        "switching mode in a channel /s/<token> must not mutate global desktop Hub mode"
    );

    // 2. Channel file on disk and live manager state reflect `auto`.
    let saved = store::load(&ch_dir.join("phone.toml")).unwrap();
    assert_eq!(saved.approvals, "auto");
    assert_eq!(built.daemon.web_approval_mode("phone", true), "auto");
    assert_eq!(built.daemon.channels().unwrap().channel_approvals("phone").as_deref(), Some("auto"));

    // 3. Active turn is NOT aborted!
    assert!(!turn_cancel.is_cancelled(), "mode switch must not abort active channel turn");

    // 4. `/s/<token>` session is STILL ALIVE: page returns 200 and `/frame` returns 200/204
    //    (never 403) with `X-Mode: auto` and `X-Running: 1`.
    let page = http_req(live_addr, "GET", &live_path, None).await;
    assert_eq!(page.status, 200, "/s/<token> page must remain alive after mode switch");

    let browser_wake = built.browser.clone();
    let frame_path = format!("{live_path}/frame?seq=0");
    let frame_task = tokio::spawn(async move { http_req(live_addr, "GET", &frame_path, None).await });
    tokio::time::sleep(Duration::from_millis(40)).await;
    browser_wake.set_live_activity("Still working...");
    let frame = frame_task.await.unwrap();
    assert!(
        matches!(frame.status, 200 | 204),
        "subsequent /frame must succeed (not 403), got {}",
        frame.status
    );
    assert_eq!(frame.headers.get("x-mode").map(String::as_str), Some("auto"));
    assert_eq!(frame.headers.get("x-running").map(String::as_str), Some("1"));

    // 4b. Even an explicit `Call::Reload` (`start_channels` / `Manager::reload`) after a writable
    //     mode change on disk updates in-place without restarting the runner or killing `/s/<token>`.
    let mut edited = store::load(&ch_dir.join("phone.toml")).unwrap();
    edited.approvals = "bypass".into();
    store::save(&ch_dir, "phone", &edited).unwrap();
    built.daemon.start_channels();
    tokio::time::sleep(Duration::from_millis(40)).await;
    assert_eq!(built.daemon.web_approval_mode("phone", true), "bypass");
    assert_eq!(built.hub.approval_mode(), ApprovalMode::Ask);
    assert!(!turn_cancel.is_cancelled());
    assert_eq!(http_req(live_addr, "GET", &live_path, None).await.status, 200);

    // 5. Read-only channel rejects mode switches BEFORE mutating disk or global Hub, even if
    //    `may_control` were somehow stale/true.
    let ro_err = built.daemon.set_web_approval_mode(Some("readonly"), true, "bypass").unwrap_err();
    assert!(ro_err.contains("read-only"), "{ro_err}");
    assert_eq!(store::load(&ch_dir.join("readonly.toml")).unwrap().approvals, "read_only");
    assert_eq!(built.daemon.web_approval_mode("readonly", true), "read-only");
    assert_eq!(built.hub.approval_mode(), ApprovalMode::Ask);

    // 6. Desktop (`channel: None`) mode switch still updates global `Hub` mode without touching
    //    the channel's own mode.
    assert_eq!(built.daemon.set_web_approval_mode(None, true, "auto").unwrap(), ApprovalMode::Auto);
    assert_eq!(built.hub.approval_mode(), ApprovalMode::Auto);
    assert_eq!(built.daemon.web_approval_mode("phone", true), "bypass");

    built.browser.shutdown().await;
    built.daemon.channels().unwrap().stop();
}
