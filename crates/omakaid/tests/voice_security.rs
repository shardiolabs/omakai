//! Security, cancellation, and tainting regression tests for voice notes:
//! - `POST /t/<token>/api/ask`, `Origin::Channel`, and `Origin::Trigger` must NEVER auto-detect
//!   or transcribe host audio file paths from prompt text or `audio_path`.
//! - Direct Unix-socket desktop `Call::Prompt` turns resolve relative dropped audio paths and
//!   relative `PromptParams.audio_path` values against `params.cwd`, not `omakaid`'s process cwd.
//! - Dropping an HTTP `POST /t/<token>/api/ask` connection cancels the in-flight daemon turn
//!   (and clears any pending approval).
//! - Unanswerable approvals in `prompt_from_web` (`notify = false`, no interactive watcher)
//!   fail fast instead of hanging.
//! - Inbound channel voice notes (`[Voice note] ...`) taint the session so subsequent changes
//!   ask for approval even in bypass mode.

use omakai_proto::{Call, Frame, PromptParams, Reply, Request, State, Unattended};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream, UnixStream};

async fn read_request(stream: &mut TcpStream) -> Option<(String, String)> {
    let mut buf = Vec::new();
    let mut tmp = [0u8; 8192];
    loop {
        let n = stream.read(&mut tmp).await.ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&tmp[..n]);
        let text = String::from_utf8_lossy(&buf).to_string();
        if let Some(end) = text.find("\r\n\r\n") {
            let length = text[..end]
                .lines()
                .find_map(|l| {
                    l.to_ascii_lowercase()
                        .strip_prefix("content-length:")
                        .and_then(|v| v.trim().parse::<usize>().ok())
                })
                .unwrap_or(0);
            if buf.len() >= end + 4 + length {
                let path = text
                    .lines()
                    .next()
                    .and_then(|l| l.split_whitespace().nth(1))
                    .unwrap_or("")
                    .to_string();
                return Some((path, String::from_utf8_lossy(&buf[end + 4..end + 4 + length]).to_string()));
            }
        }
    }
}

async fn respond(stream: &mut TcpStream, content_type: &str, body: &str) {
    let head = format!(
        "HTTP/1.1 200 OK\r\ncontent-type: {content_type}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(head.as_bytes()).await;
    let _ = stream.write_all(body.as_bytes()).await;
}

/// Fake OpenAI endpoint: records every `/chat/completions` body; if the prompt contains
/// `"TRIGGER_SHELL"` on the first round (no tool message yet), requests a `shell` tool call
/// (`rm -f /tmp/omakai-voice-test-noop`) so approval/taint/disconnect behavior can be verified.
async fn scriptable_fake_model() -> (String, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/v1", listener.local_addr().unwrap());
    let recorded = Arc::new(Mutex::new(Vec::<String>::new()));
    let recorded_srv = recorded.clone();
    tokio::spawn(async move {
        loop {
            let (mut stream, _) = listener.accept().await.unwrap();
            let recorded_srv = recorded_srv.clone();
            tokio::spawn(async move {
                let Some((path, body)) = read_request(&mut stream).await else { return };
                if path.ends_with("/chat/completions") {
                    recorded_srv.lock().unwrap().push(body.clone());
                }
                let already_has_tool_result = body.contains(r#""role":"tool""#);
                let wants_shell = body.contains("TRIGGER_SHELL") && !already_has_tool_result;
                let mut reply = String::new();
                if wants_shell {
                    let tool_chunk = serde_json::json!({
                        "choices": [{
                            "index": 0,
                            "delta": {
                                "role": "assistant",
                                "tool_calls": [{
                                    "index": 0,
                                    "id": "call_shell_1",
                                    "type": "function",
                                    "function": {
                                        "name": "shell",
                                        "arguments": r#"{"command":"touch /tmp/omakai-voice-sec-test"}"#
                                    }
                                }]
                            }
                        }]
                    });
                    reply.push_str(&format!("data: {tool_chunk}\n\n"));
                    reply.push_str(&format!(
                        "data: {}\n\n",
                        serde_json::json!({"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]})
                    ));
                } else {
                    for chunk in [
                        serde_json::json!({"choices":[{"index":0,"delta":{"role":"assistant","content":"ok"}}]}),
                        serde_json::json!({"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}),
                    ] {
                        reply.push_str(&format!("data: {chunk}\n\n"));
                    }
                }
                reply.push_str("data: [DONE]\n\n");
                respond(&mut stream, "text/event-stream", &reply).await;
            });
        }
    });
    (url, recorded)
}

#[derive(Default)]
struct FakeChat {
    waiting: Mutex<Option<String>>,
    answers: Mutex<Vec<String>>,
}

const CHAT_ID: i64 = 6161;

async fn fake_chat() -> (String, Arc<FakeChat>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let chat = Arc::new(FakeChat::default());
    let state = chat.clone();
    tokio::spawn(async move {
        let next_update = Arc::new(std::sync::atomic::AtomicI64::new(100));
        loop {
            let (mut stream, _) = listener.accept().await.unwrap();
            let (state, next_update) = (state.clone(), next_update.clone());
            tokio::spawn(async move {
                let Some((path, body)) = read_request(&mut stream).await else { return };
                let reply = if path.ends_with("/getUpdates") {
                    let message = if body.contains("\"offset\":-1") {
                        None
                    } else {
                        state.waiting.lock().unwrap().take()
                    };
                    match message {
                        Some(text) => {
                            let id = next_update.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                            serde_json::json!({"ok": true, "result": [{"update_id": id, "message": {"chat": {"id": CHAT_ID}, "from": {"id": CHAT_ID}, "text": text}}]}).to_string()
                        }
                        None => {
                            tokio::time::sleep(std::time::Duration::from_millis(30)).await;
                            r#"{"ok":true,"result":[]}"#.to_string()
                        }
                    }
                } else {
                    if path.ends_with("/sendMessage") {
                        state.answers.lock().unwrap().push(body);
                    }
                    r#"{"ok":true,"result":true}"#.to_string()
                };
                respond(&mut stream, "application/json", &reply).await;
            });
        }
    });
    (url, chat)
}

impl FakeChat {
    async fn say_and_wait(&self, text: &str) -> String {
        let before = self.answers.lock().unwrap().len();
        *self.waiting.lock().unwrap() = Some(text.to_string());
        for _ in 0..400 {
            if let Some(last) = {
                let answers = self.answers.lock().unwrap();
                (answers.len() > before).then(|| answers.last().unwrap().clone())
            } {
                return last;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        panic!("the channel never answered `{text}`");
    }
}

struct Client {
    lines: tokio::io::Lines<BufReader<tokio::net::unix::OwnedReadHalf>>,
    write: tokio::net::unix::OwnedWriteHalf,
    next_id: u64,
}

impl Client {
    async fn connect(socket: &std::path::Path) -> Self {
        for _ in 0..100 {
            if let Ok(stream) = UnixStream::connect(socket).await {
                let (r, write) = stream.into_split();
                return Self { lines: BufReader::new(r).lines(), write, next_id: 1 };
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        panic!("daemon did not listen on {}", socket.display());
    }

    async fn send(&mut self, call: Call) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        let line = omakai_proto::encode(&Request { id, call });
        self.write.write_all(line.as_bytes()).await.unwrap();
        id
    }

    async fn call_result(&mut self, call: Call) -> Result<Reply, omakai_proto::ErrorBody> {
        let id = self.send(call).await;
        loop {
            let line = self.lines.next_line().await.unwrap().expect("daemon closed");
            match serde_json::from_str::<Frame>(&line).unwrap() {
                Frame::Result { id: rid, result } if rid == id => return Ok(result),
                Frame::Error { id: rid, error } if rid == id => return Err(error),
                _ => {}
            }
        }
    }

    async fn call(&mut self, call: Call) -> Reply {
        self.call_result(call).await.expect("RPC succeeded")
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn voice_path_autodetect_is_desktop_only_and_web_ask_cancels_on_disconnect_and_channel_voice_taints() {
    let home = tempfile::tempdir().unwrap();
    let bin_dir = home.path().join("bin");
    std::fs::create_dir_all(&bin_dir).unwrap();

    // Stub `superwhisper` on PATH that records every invocation and returns a sentinel transcript.
    let marker = home.path().join("superwhisper-invoked");
    let stub = bin_dir.join("superwhisper");
    omakai_testkit::write_executable(
        &stub,
        &format!(
            "#!/bin/sh\necho \"$2\" >> '{}'\necho '{{\"text\":\"SECRET_AUDIO_TRANSCRIPT\"}}'\n",
            marker.display()
        ),
    );
    let old_path = std::env::var("PATH").unwrap_or_default();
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
        std::env::set_var("PATH", format!("{}:{old_path}", bin_dir.display()));
    }

    // Create a real host audio file in a subdirectory (distinct from process cwd).
    let sub = home.path().join("private");
    std::fs::create_dir_all(&sub).unwrap();
    let secret_ogg = sub.join("secret.ogg");
    std::fs::write(&secret_ogg, b"OggSfake-host-audio").unwrap();
    let secret_path_str = secret_ogg.display().to_string();

    // Register a fake Telegram channel in bypass mode so we can also test voice-note tainting.
    let (chat_url, chat) = fake_chat().await;
    let ch_dir = home.path().join("config/channels");
    omakai_channels::store::save(
        &ch_dir,
        "phone",
        &omakai_channels::store::ChannelFile {
            kind: "telegram".into(),
            enabled: true,
            approvals: "bypass".into(),
            new_session_after_hours: 4,
            base_url: chat_url,
            chat_id: Some(CHAT_ID),
            previews: false,
            ..Default::default()
        },
    )
    .unwrap();
    omakai_channels::store::save_key(&ch_dir, "phone", "test-bot-token").unwrap();

    let (model_url, recorded) = scriptable_fake_model().await;
    let mut config = omakai_core::Config::default();
    config.model.provider = "endpoint".into();
    config.model.endpoint.base_url = model_url;
    config.model.autostart = false;
    config.approvals.notify = false;
    config.approvals.ask_after_untrusted = true;
    config.spaces.artifact_server = true;

    let built = omakaid::build(config).await.unwrap();
    let daemon = built.daemon.clone();
    let socket = home.path().join("omakaid.sock");
    let serving = {
        let socket = socket.clone();
        tokio::spawn(async move { daemon.serve(&socket).await })
    };
    built.daemon.start_channels();

    let mut client = Client::connect(&socket).await;
    let Reply::Status { status } = client.call(Call::Status).await else { panic!("expected status") };
    let artifacts_url = status.artifacts_url.expect("artifact server enabled");
    let after_http = artifacts_url.strip_prefix("http://").unwrap();
    let (addr_part, tok_part) = after_http.split_once("/t/").unwrap();
    let token = tok_part.trim_end_matches('/').to_string();

    // 1. Web Preview (`POST /t/<token>/api/ask`): must NOT transcribe a host audio path in prompt text.
    {
        let mut s = TcpStream::connect(addr_part).await.unwrap();
        let body = serde_json::json!({ "text": secret_path_str }).to_string();
        let req = format!(
            "POST /t/{token}/api/ask HTTP/1.1\r\nHost: {addr_part}\r\nX-Omakai-Token: {token}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        s.write_all(req.as_bytes()).await.unwrap();
        let mut raw = Vec::new();
        s.read_to_end(&mut raw).await.unwrap();
        let resp = String::from_utf8_lossy(&raw);
        assert!(resp.starts_with("HTTP/1.1 200 OK"), "{resp}");
        let reqs = recorded.lock().unwrap();
        let last = reqs.last().unwrap();
        assert!(!last.contains("SECRET_AUDIO_TRANSCRIPT"), "web api/ask must not transcribe host paths: {last}");
        assert!(last.contains(&secret_path_str), "web api/ask should pass text verbatim: {last}");
    }

    // 2. Remote channel (`Origin::Channel`): must NOT transcribe a host audio path in text.
    recorded.lock().unwrap().clear();
    let _ = chat.say_and_wait(&secret_path_str).await;
    {
        let reqs = recorded.lock().unwrap();
        assert!(!reqs.is_empty(), "expected model call from channel");
        let last = reqs.last().unwrap();
        assert!(!last.contains("SECRET_AUDIO_TRANSCRIPT"), "channel must not transcribe host paths: {last}");
        assert!(last.contains(&secret_path_str), "channel should pass text verbatim: {last}");
    }

    // 3. Unattended trigger (`Origin::Trigger`): must NOT transcribe host audio path in text,
    //    AND must reject explicit `audio_path`.
    recorded.lock().unwrap().clear();
    let _ = client
        .call(Call::Prompt(PromptParams {
            text: secret_path_str.clone(),
            unattended: Some(Unattended::default()),
            ..PromptParams::default()
        }))
        .await;
    {
        let reqs = recorded.lock().unwrap();
        assert!(!reqs.is_empty(), "expected model call from trigger");
        let last = reqs.last().unwrap();
        assert!(!last.contains("SECRET_AUDIO_TRANSCRIPT"), "trigger must not transcribe host paths: {last}");
    }
    let err = client
        .call_result(Call::Prompt(PromptParams {
            text: "summarize".into(),
            audio_path: Some(secret_path_str.clone()),
            unattended: Some(Unattended::default()),
            ..PromptParams::default()
        }))
        .await
        .expect_err("trigger with audio_path must be rejected");
    assert_eq!(err.code, "bad_request");

    assert!(!marker.exists(), "superwhisper must NEVER have run for web/channel/trigger");

    // 4. Direct Unix-socket desktop `Call::Prompt` with relative `./secret.ogg` resolves
    //    against `params.cwd` and transcribes it; explicit relative `audio_path` does too.
    recorded.lock().unwrap().clear();
    let _ = client
        .call(Call::Prompt(PromptParams {
            text: "./secret.ogg".into(),
            cwd: Some(sub.display().to_string()),
            ..PromptParams::default()
        }))
        .await;
    {
        let reqs = recorded.lock().unwrap();
        let last = reqs.last().unwrap();
        assert!(last.contains("SECRET_AUDIO_TRANSCRIPT"), "desktop relative drop should transcribe: {last}");
    }
    recorded.lock().unwrap().clear();
    let _ = client
        .call(Call::Prompt(PromptParams {
            text: "extra note".into(),
            audio_path: Some("secret.ogg".into()),
            cwd: Some(sub.display().to_string()),
            ..PromptParams::default()
        }))
        .await;
    {
        let reqs = recorded.lock().unwrap();
        let last = reqs.last().unwrap();
        assert!(last.contains("SECRET_AUDIO_TRANSCRIPT") && last.contains("extra note"), "{last}");
    }

    // 5. `POST /t/<token>/api/ask` with `notify = false` and NO interactive watcher fails fast
    //    on a tool approval instead of hanging.
    {
        let mut s = TcpStream::connect(addr_part).await.unwrap();
        let body = serde_json::json!({ "text": "TRIGGER_SHELL please" }).to_string();
        let req = format!(
            "POST /t/{token}/api/ask HTTP/1.1\r\nHost: {addr_part}\r\nX-Omakai-Token: {token}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        s.write_all(req.as_bytes()).await.unwrap();
        let mut raw = Vec::new();
        tokio::time::timeout(std::time::Duration::from_secs(5), s.read_to_end(&mut raw))
            .await
            .expect("unanswerable web approval must fail fast, not hang")
            .unwrap();
        let resp = String::from_utf8_lossy(&raw);
        assert!(resp.starts_with("HTTP/1.1 200 OK"), "{resp}");
    }

    // 6. With a `Call::Subscribe` watcher attached, `POST /t/<token>/api/ask` waits for approval,
    //    and closing the HTTP socket immediately cancels the running daemon turn & clears approval.
    {
        let mut watcher = Client::connect(&socket).await;
        let _sub_id = watcher.send(Call::Subscribe).await;
        // Wait until watcher receives initial Status so Hub sees receiver_count() > 0.
        let _ = watcher.lines.next_line().await.unwrap().expect("initial status event");

        let mut s = TcpStream::connect(addr_part).await.unwrap();
        let body = serde_json::json!({ "text": "TRIGGER_SHELL wait for disconnect" }).to_string();
        let req = format!(
            "POST /t/{token}/api/ask HTTP/1.1\r\nHost: {addr_part}\r\nX-Omakai-Token: {token}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        s.write_all(req.as_bytes()).await.unwrap();

        // Wait until the daemon enters WaitingApproval.
        let mut saw_waiting = false;
        for _ in 0..100 {
            let Reply::Status { status } = client.call(Call::Status).await else { panic!() };
            if status.state == State::WaitingApproval && !status.pending_approvals.is_empty() {
                saw_waiting = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        }
        assert!(saw_waiting, "expected daemon to enter WaitingApproval for web ask");

        // Close the HTTP client connection (simulating browser tab close).
        drop(s);

        // The turn must cancel and return the daemon to Idle with no pending approvals.
        let mut cleared = false;
        for _ in 0..100 {
            let Reply::Status { status } = client.call(Call::Status).await else { panic!() };
            if status.state == State::Idle && status.pending_approvals.is_empty() {
                cleared = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        }
        assert!(cleared, "closing HTTP client must cancel prompt_from_web turn immediately");
        drop(watcher);
    }

    // 7. Inbound channel voice note (`[Voice note] ...`) taints the session even on a bypass
    //    channel, forcing a shell tool call to ask for approval in the chat!
    {
        let reply = chat.say_and_wait("[Voice note] TRIGGER_SHELL run command").await;
        assert!(
            reply.contains("Allow this?") || reply.contains("touch /tmp/omakai-voice-sec-test"),
            "channel voice note must taint session and require approval even in bypass mode: {reply}"
        );
        // Deny the pending approval so the channel turn exits cleanly before shutdown.
        let _ = chat.say_and_wait("no").await;
    }

    assert_eq!(client.call(Call::Shutdown).await, Reply::Ok);
    serving.await.unwrap().unwrap();
}
