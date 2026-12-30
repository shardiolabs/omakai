//! Integration tests for `/d/<token>` live desktop + voice routes wired against a real `omakaid`:
//! - Switching mode via `POST /d/<token>/mode` updates ONLY that channel's mode in-place,
//!   leaves global desktop `Hub` mode untouched, keeps `/d/<token>` alive (subsequent `/frame`
//!   returns 200), and rejects read-only channels with 403.
//! - Revoking a desktop link cancels an in-flight `/d/<token>/voice` turn that is blocked on a
//!   pending approval, clearing `Hub` pending approvals and releasing `computer.is_approval_pending()`.
//! - `/clear` via `prompt_from_desktop_view` refuses while a turn is active on that channel, and
//!   when idle clears vault session-only secrets and revokes browser/artifact links.

use omakai_browser::{DesktopApproval, DesktopProvider, DesktopVoiceReply};
use omakai_channels::store::{self, ChannelFile};
use omakai_core::CancellationToken;
use omakai_proto::ApprovalMode;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

fn free_addr() -> SocketAddr {
    let probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    probe.local_addr().unwrap()
}

struct HttpResp {
    status: u16,
    body: String,
}

async fn http_req(
    addr: SocketAddr,
    origin: &str,
    method: &str,
    path: &str,
    json_body: Option<&str>,
) -> HttpResp {
    let mut stream = TcpStream::connect(addr).await.unwrap();
    let req = if let Some(body) = json_body {
        format!(
            "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nOrigin: {origin}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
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
    let status = head
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(0);
    HttpResp { status, body: body.to_string() }
}

fn sse_shell_call() -> String {
    let usage = serde_json::json!({
        "prompt_tokens": 50,
        "completion_tokens": 5,
        "prompt_tokens_details": {"cached_tokens": 40}
    });
    let chunks = [
        serde_json::json!({"choices":[{"index":0,"delta":{"role":"assistant","tool_calls":[{"index":0,"id":"c1","type":"function","function":{"name":"shell","arguments":"{\"command\":\"echo should-not-run\"}"}}]}}]}),
        serde_json::json!({"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}),
        serde_json::json!({"choices":[],"usage":usage}),
    ];
    let mut body = String::new();
    for c in chunks {
        body.push_str(&format!("data: {c}\n\n"));
    }
    body.push_str("data: [DONE]\n\n");
    body
}

async fn fake_approval_model() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/v1", listener.local_addr().unwrap());
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else { break };
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut tmp = [0u8; 4096];
                loop {
                    let Ok(n) = stream.read(&mut tmp).await else { return };
                    if n == 0 {
                        return;
                    }
                    buf.extend_from_slice(&tmp[..n]);
                    let text = String::from_utf8_lossy(&buf);
                    if let Some(end) = text.find("\r\n\r\n") {
                        let length = text[..end]
                            .lines()
                            .find_map(|l| {
                                l.to_ascii_lowercase()
                                    .strip_prefix("content-length:")
                                    .map(|v| v.trim().parse::<usize>().unwrap())
                            })
                            .unwrap_or(0);
                        if buf.len() >= end + 4 + length {
                            break;
                        }
                    }
                }
                if buf.starts_with(b"GET ") {
                    let _ = stream
                        .write_all(
                            b"HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: 11\r\nconnection: close\r\n\r\n{\"data\":[]}",
                        )
                        .await;
                    return;
                }
                let reply = sse_shell_call();
                let head = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                    reply.len()
                );
                let _ = stream.write_all(head.as_bytes()).await;
                let _ = stream.write_all(reply.as_bytes()).await;
            });
        }
    });
    url
}

async fn fake_whatsapp() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else { break };
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                if n == 0 {
                    return;
                }
                let head = String::from_utf8_lossy(&buf[..n]);
                let body = if head.contains("GET /updates") {
                    tokio::time::sleep(Duration::from_millis(80)).await;
                    r#"{"next_offset":1,"entry":[]}"#
                } else {
                    r#"{"ok":true}"#
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes()).await;
            });
        }
    });
    url
}

/// Headless desktop provider backed by the real `Daemon`, `Hub`, and `ComputerHost`, returning
/// a static JPEG from `capture_jpeg` so `/d/<token>/frame` returns 200 without a Wayland compositor.
struct HeadlessDaemonDesktop {
    daemon: Arc<omakaid::Daemon>,
    hub: Arc<omakaid::Hub>,
    computer: Arc<omakai_computer::ComputerHost>,
}

#[async_trait::async_trait]
impl DesktopProvider for HeadlessDaemonDesktop {
    async fn capture_jpeg(&self) -> Result<Vec<u8>, String> {
        Ok(vec![0xFF, 0xD8, 0xFF, 0xE0, 0xFF, 0xD9])
    }
    fn active_window(&self) -> String {
        "Alacritty".into()
    }
    fn is_paused(&self) -> bool {
        self.hub.is_desktop_paused() || self.computer.is_paused()
    }
    fn is_emergency_stopped(&self) -> bool {
        self.hub.is_desktop_emergency_stopped()
    }
    fn can_viewer_inject(&self, owner: &str) -> bool {
        self.hub.can_viewer_inject(owner)
    }
    fn take_viewer_control(&self, owner: &str) -> Result<(), String> {
        self.hub.take_viewer_control(owner).map(|_| ())
    }
    fn release_viewer_control(&self, owner: &str) -> Result<(), String> {
        self.hub.release_viewer_control(owner).map(|_| ())
    }
    fn emergency_stop(&self) {
        self.daemon.emergency_stop();
    }
    fn resume_emergency_stop(&self) {
        self.daemon.desktop_resume();
    }
    async fn dispatch_click(&self, _owner: &str, _nx: f64, _ny: f64, _btn: &str, _dbl: bool) -> Result<(), String> {
        Ok(())
    }
    async fn dispatch_scroll(&self, _owner: &str, _nx: f64, _ny: f64, _dx: f64, _dy: f64) -> Result<(), String> {
        Ok(())
    }
    async fn dispatch_text(&self, _owner: &str, _text: &str) -> Result<(), String> {
        Ok(())
    }
    async fn dispatch_key(&self, _owner: &str, _combo: &str) -> Result<(), String> {
        Ok(())
    }
    fn pending_approvals(&self, owner: Option<&str>) -> Vec<DesktopApproval> {
        let Some(owner) = owner else { return Vec::new() };
        self.hub
            .pending_approvals_for_channel(owner)
            .into_iter()
            .map(|a| {
                let allow_always = a.allows_always();
                DesktopApproval {
                    id: a.id,
                    tool: a.tool,
                    summary: a.summary,
                    always_ask: a.always_ask,
                    allow_always,
                    site: a.site,
                }
            })
            .collect()
    }
    fn resolve_approval(
        &self,
        owner: Option<&str>,
        id: &str,
        decision: omakai_proto::Decision,
    ) -> Result<(), String> {
        let Some(owner) = owner else { return Err("not pending".into()) };
        self.hub.resolve_for_channel(owner, id, decision)
    }
    async fn submit_voice(
        &self,
        channel: &str,
        may_control: bool,
        _audio: Option<(Vec<u8>, String)>,
        text: Option<String>,
        _want_tts: bool,
        cancel: CancellationToken,
    ) -> Result<DesktopVoiceReply, String> {
        let transcript = text.ok_or_else(|| "missing text".to_string())?;
        let (reply, steered) = self
            .daemon
            .prompt_from_desktop_view(channel, may_control, transcript.clone(), cancel)
            .await?;
        Ok(DesktopVoiceReply {
            transcript,
            reply,
            steered,
            audio_base64: None,
            audio_mime: None,
            tts_source: None,
            tts_error: None,
        })
    }
    fn stop_channel(&self, _channel: &str) {
        if !self.is_emergency_stopped() {
            self.emergency_stop();
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn desktop_mode_switch_is_channel_scoped_and_revoke_cancels_voice_turn_and_clear_cleans_vault() {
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

    let model_url = fake_approval_model().await;
    let wa_url = fake_whatsapp().await;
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
    let public_origin = format!("https://localhost:{}", live_addr.port());
    let mut config = omakai_core::Config::default();
    config.model.provider = "endpoint".into();
    config.model.endpoint.base_url = model_url;
    config.approvals.notify = false;
    config.approvals.timeout_secs = 0;
    config.approvals.channel_timeout_secs = 0;
    config.browser.enabled = true;
    config.browser.cdp_url = format!("http://{dead_cdp}");
    config.browser.live_bind = live_addr.to_string();
    config.browser.live_public_url = public_origin.clone();
    config.computer.enabled = true;
    config.computer.remote_view = true;
    config.spaces.remote_view = true;

    let built = omakaid::build(config).await.unwrap();
    built.daemon.start_channels();
    built.browser.set_desktop_provider(Arc::new(HeadlessDaemonDesktop {
        daemon: built.daemon.clone(),
        hub: built.hub.clone(),
        computer: built.computer.clone(),
    }));
    assert_eq!(built.hub.approval_mode(), ApprovalMode::Ask);

    let desk_url = built.browser.desktop_view_url("phone", true).expect("desktop URL minted");
    let desk_path = desk_url.strip_prefix(&public_origin).unwrap().to_string();

    // 1. Switch mode via `/d/<token>/mode` from `ask` -> `auto` -> `ask`:
    //    global desktop Hub mode stays `ask`, `/d/<token>` stays alive, and `/frame` returns 200!
    let sw = http_req(live_addr, &public_origin, "POST", &format!("{desk_path}/mode"), Some(r#"{"mode":"auto"}"#)).await;
    assert_eq!(sw.status, 200, "body: {}", sw.body);
    assert_eq!(serde_json::from_str::<serde_json::Value>(&sw.body).unwrap()["mode"], "auto");
    assert_eq!(
        built.hub.approval_mode(),
        ApprovalMode::Ask,
        "/d/<token>/mode must NOT mutate global desktop Hub mode"
    );
    assert_eq!(store::load(&ch_dir.join("phone.toml")).unwrap().approvals, "auto");

    let frame = http_req(live_addr, &public_origin, "GET", &format!("{desk_path}/frame"), None).await;
    assert_eq!(frame.status, 200, "/d/<token> must stay alive after mode switch");
    let state = http_req(live_addr, &public_origin, "GET", &format!("{desk_path}/state"), None).await;
    assert_eq!(state.status, 200);
    assert_eq!(serde_json::from_str::<serde_json::Value>(&state.body).unwrap()["approval_mode"], "auto");

    // Read-only channel `/d/<token>/mode` is rejected with 403 and leaves Hub & disk untouched.
    let ro_url = built.browser.desktop_view_url("readonly", false).expect("ro desktop URL minted");
    let ro_path = ro_url.strip_prefix(&public_origin).unwrap().to_string();
    let ro_sw = http_req(live_addr, &public_origin, "POST", &format!("{ro_path}/mode"), Some(r#"{"mode":"bypass"}"#)).await;
    assert_eq!(ro_sw.status, 403);
    assert_eq!(built.hub.approval_mode(), ApprovalMode::Ask);
    assert_eq!(store::load(&ch_dir.join("readonly.toml")).unwrap().approvals, "read_only");

    // Switch `phone` back to `ask` so the next voice turn raises a pending approval.
    let back = http_req(live_addr, &public_origin, "POST", &format!("{desk_path}/mode"), Some(r#"{"mode":"ask"}"#)).await;
    assert_eq!(back.status, 200);

    // 2. Start an async `/d/<token>/voice` turn that blocks on a `shell` approval.
    let v = http_req(
        live_addr,
        &public_origin,
        "POST",
        &format!("{desk_path}/voice"),
        Some(r#"{"text":"run echo","async":true,"speak":false}"#),
    )
    .await;
    assert_eq!(v.status, 202, "body: {}", v.body);

    // Wait until the approval is pending on `Hub` and visible on `/d/<token>/state`.
    let mut saw_pending = false;
    for _ in 0..80 {
        if !built.hub.pending_approvals_for_channel("phone").is_empty() && built.computer.is_approval_pending() {
            saw_pending = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(saw_pending, "voice turn should raise a channel-scoped approval and set computer.is_approval_pending()");

    // `/clear` while a turn is active on `phone` MUST be refused!
    let clear_busy = built
        .daemon
        .prompt_from_desktop_view("phone", true, "/clear".into(), CancellationToken::new())
        .await;
    assert!(clear_busy.is_err(), "/clear while a turn is active must be refused");

    // 3. Revoking the desktop link immediately cancels the in-flight voice turn and clears
    //    both the pending approval and `computer.is_approval_pending()`!
    built.browser.revoke_desktop_links("phone");
    let mut cleared = false;
    for _ in 0..80 {
        if built.hub.pending_approvals_for_channel("phone").is_empty()
            && !built.computer.is_approval_pending()
            && !built.hub.has_active_turn_for_channel("phone")
        {
            cleared = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(cleared, "revoking /d/<token> must cancel the in-flight voice turn and release approval_pending");

    // 4. When idle, `/clear` cleans up vault session-only secrets and revokes browser/artifact links.
    let session_dir = omakai_proto::paths::state_dir().join("channels");
    std::fs::create_dir_all(&session_dir).unwrap();
    let session_file = session_dir.join("phone.session");
    let old_sid = "sess-phone-clear";
    std::fs::write(&session_file, old_sid).unwrap();
    built
        .vault
        .set_ephemeral(
            old_sid,
            "temp_token",
            omakai_vault::VaultEntry {
                kind: omakai_vault::VaultKind::Token,
                origin: None,
                username: None,
                env_var: None,
                description: "test".into(),
            },
            "super-secret".into(),
        )
        .unwrap();
    assert_eq!(built.vault.list_ephemeral(old_sid).len(), 1);

    let clear_ok = built
        .daemon
        .prompt_from_desktop_view("phone", true, "/clear".into(), CancellationToken::new())
        .await
        .unwrap();
    assert!(clear_ok.0.contains("Started a new conversation"));
    assert!(!session_file.exists(), "session file should be removed on /clear");
    assert!(
        built.vault.list_ephemeral(old_sid).is_empty(),
        "/clear must end vault session-only secrets for the old session"
    );

    built.browser.shutdown().await;
}
