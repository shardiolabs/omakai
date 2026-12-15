//! Security & path-resolution regression tests for native audio input (`input_audio`):
//! - `POST /t/<token>/api/ask` must NEVER auto-detect or read host audio paths from prompt text.
//! - Remote channels (`Origin::Channel`) must NEVER auto-detect or read host audio paths from prompt text.
//! - Unattended triggers (`Origin::Trigger`) must NEVER auto-detect or read host audio paths,
//!   and must reject explicit `AudioInput.path` values.
//! - Direct Unix-socket desktop `Call::Prompt` turns resolve relative dropped paths (when
//!   `[voice] native_audio = true`) and relative `AudioInput.path` values against `params.cwd`.

use omakai_proto::{AudioInput, Call, Frame, PromptParams, Reply, Request, Unattended};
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

async fn recording_fake_model() -> (String, Arc<Mutex<Vec<String>>>) {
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
                    recorded_srv.lock().unwrap().push(body);
                }
                let mut reply = String::new();
                for chunk in [
                    serde_json::json!({"choices":[{"index":0,"delta":{"role":"assistant","content":"ok"}}]}),
                    serde_json::json!({"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}),
                ] {
                    reply.push_str(&format!("data: {chunk}\n\n"));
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

const CHAT_ID: i64 = 6262;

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
    async fn say(&self, text: &str) {
        let before = self.answers.lock().unwrap().len();
        *self.waiting.lock().unwrap() = Some(text.to_string());
        for _ in 0..400 {
            if self.answers.lock().unwrap().len() > before {
                return;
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
                let (read, write) = stream.into_split();
                return Self { lines: BufReader::new(read).lines(), write, next_id: 1 };
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        panic!("daemon socket never appeared");
    }

    async fn call_result(&mut self, call: Call) -> Result<Reply, omakai_proto::ErrorBody> {
        let id = self.next_id;
        self.next_id += 1;
        self.write
            .write_all(omakai_proto::encode(&Request { id, call }).as_bytes())
            .await
            .unwrap();
        loop {
            let line = tokio::time::timeout(std::time::Duration::from_secs(20), self.lines.next_line())
                .await
                .expect("timed out waiting for a frame")
                .unwrap()
                .unwrap();
            match serde_json::from_str(&line).unwrap() {
                Frame::Result { id: got, result } if got == id => return Ok(result),
                Frame::Error { id: got, error } if got == id => return Err(error),
                _ => {}
            }
        }
    }

    async fn call(&mut self, call: Call) -> Reply {
        self.call_result(call).await.expect("daemon returned error")
    }
}

async fn post_api_ask(base_url: &str, body: &str) -> String {
    let rest = base_url.strip_prefix("http://").unwrap();
    let (host_port, prefix) = rest.split_once('/').unwrap();
    let token = prefix.strip_prefix("t/").unwrap();
    let mut stream = TcpStream::connect(host_port).await.unwrap();
    let req = format!(
        "POST /{prefix}/api/ask HTTP/1.1\r\nHost: {host_port}\r\nX-Omakai-Token: {token}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(req.as_bytes()).await.unwrap();
    let mut resp = Vec::new();
    stream.read_to_end(&mut resp).await.unwrap();
    String::from_utf8_lossy(&resp).into_owned()
}

#[tokio::test(flavor = "multi_thread")]
async fn audio_path_autodetect_and_loading_are_restricted_to_desktop_socket_and_use_client_cwd() {
    let home = tempfile::tempdir().unwrap();
    let (model_url, recorded) = recording_fake_model().await;
    let (chat_url, chat) = fake_chat().await;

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

    let sub = home.path().join("client-cwd");
    std::fs::create_dir_all(&sub).unwrap();
    let wav_bytes = omakai_core::audio::pcm16_to_wav(&[1, 2, 3, 4, 5, 6, 7, 8], 16000, 1);
    let wav_b64 = omakai_core::audio::encode_base64(&wav_bytes);
    let secret_wav = sub.join("secret.wav");
    std::fs::write(&secret_wav, &wav_bytes).unwrap();
    let secret_path_str = secret_wav.display().to_string();

    let channels = home.path().join("config/channels");
    std::fs::create_dir_all(&channels).unwrap();
    std::fs::write(
        channels.join("telegram.toml"),
        format!("kind = \"telegram\"\nchat_id = {CHAT_ID}\nbase_url = \"{chat_url}\"\n"),
    )
    .unwrap();
    std::fs::write(channels.join("telegram.key"), "TEST_KEY\n").unwrap();

    let mut config = omakai_core::Config::default();
    config.model.provider = "endpoint".into();
    config.model.endpoint.base_url = model_url;
    config.approvals.notify = false;
    config.spaces.artifact_server = true;
    config.voice.native_audio = true;

    let built = omakaid::build(config).await.unwrap();
    let socket = omakai_proto::paths::socket();
    let daemon = built.daemon.clone();
    let serving = {
        let socket = socket.clone();
        tokio::spawn(async move { daemon.serve(&socket).await })
    };
    built.daemon.start_channels();
    let mut client = Client::connect(&socket).await;

    let Reply::Status { status } = client.call(Call::Status).await else {
        panic!("expected status reply");
    };
    let artifacts_url = status.artifacts_url.expect("artifact server must be running");

    // 1. Web Preview (`POST /t/<token>/api/ask`): sending a valid host WAV path string
    //    must NEVER attach or exfiltrate the local audio file.
    recorded.lock().unwrap().clear();
    let web_body = serde_json::json!({ "text": secret_path_str, "images": [] }).to_string();
    let web_resp = post_api_ask(&artifacts_url, &web_body).await;
    assert!(web_resp.starts_with("HTTP/1.1 200 OK"), "{web_resp}");
    {
        let reqs = recorded.lock().unwrap();
        assert!(!reqs.is_empty(), "expected model call from web ask");
        let last = reqs.last().unwrap();
        assert!(!last.contains("input_audio"), "web ask must not auto-attach local audio: {last}");
        assert!(!last.contains(&wav_b64), "web ask must not read local WAV bytes: {last}");
        assert!(last.contains(&secret_path_str), "web ask should pass text verbatim: {last}");
    }

    // 2. Remote channel (`Origin::Channel`): sending a valid host WAV path string
    //    must NEVER attach or exfiltrate the local audio file.
    recorded.lock().unwrap().clear();
    chat.say(&secret_path_str).await;
    {
        let reqs = recorded.lock().unwrap();
        assert!(!reqs.is_empty(), "expected model call from channel");
        let last = reqs.last().unwrap();
        assert!(!last.contains("input_audio"), "channel must not auto-attach local audio: {last}");
        assert!(!last.contains(&wav_b64), "channel must not read local WAV bytes: {last}");
        assert!(last.contains(&secret_path_str), "channel should pass text verbatim: {last}");
    }

    // 3. Unattended trigger (`Origin::Trigger`): must NEVER auto-attach local audio paths,
    //    and explicit `AudioInput.path` must be rejected with `bad_request`.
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
        assert!(!last.contains("input_audio"), "trigger must not auto-attach local audio: {last}");
        assert!(!last.contains(&wav_b64), "trigger must not read local WAV bytes: {last}");
    }
    let err = client
        .call_result(Call::Prompt(PromptParams {
            text: "listen".into(),
            audio: vec![AudioInput { path: Some(secret_path_str.clone()), data_base64: None, format: None }],
            unattended: Some(Unattended::default()),
            ..PromptParams::default()
        }))
        .await
        .unwrap_err();
    assert_eq!(err.code, "bad_request");

    // 4. Direct Unix-socket desktop `Call::Prompt` with a relative dropped WAV path resolves
    //    against `params.cwd` (not `omakaid`'s process cwd) and attaches the audio.
    recorded.lock().unwrap().clear();
    let _ = client
        .call(Call::Prompt(PromptParams {
            text: "./secret.wav".into(),
            cwd: Some(sub.display().to_string()),
            ..PromptParams::default()
        }))
        .await;
    {
        let reqs = recorded.lock().unwrap();
        assert!(!reqs.is_empty(), "expected model call from desktop relative drop");
        let last = reqs.last().unwrap();
        assert!(last.contains("input_audio"), "desktop relative drop should attach audio: {last}");
        assert!(last.contains(&wav_b64), "desktop relative drop should encode WAV bytes: {last}");
    }

    // 5. Explicit relative `AudioInput { path: Some("secret.wav") }` also resolves against `params.cwd`.
    recorded.lock().unwrap().clear();
    let _ = client
        .call(Call::Prompt(PromptParams {
            text: "listen".into(),
            audio: vec![AudioInput { path: Some("secret.wav".into()), data_base64: None, format: None }],
            cwd: Some(sub.display().to_string()),
            ..PromptParams::default()
        }))
        .await;
    {
        let reqs = recorded.lock().unwrap();
        assert!(!reqs.is_empty(), "expected model call from desktop relative attachment");
        let last = reqs.last().unwrap();
        assert!(last.contains("input_audio"), "relative AudioInput should attach audio: {last}");
        assert!(last.contains(&wav_b64), "relative AudioInput should encode WAV bytes: {last}");
    }

    assert_eq!(client.call(Call::Shutdown).await, Reply::Ok);
    serving.await.unwrap().unwrap();
}
