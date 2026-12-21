//! Security & path-resolution regression tests for inbound images:
//! - `POST /t/<token>/api/ask` must NEVER auto-detect or read host image paths from prompt text.
//! - Remote channels (`Origin::Channel`) must NEVER auto-detect or read host image paths from prompt text.
//! - Unattended triggers (`Origin::Trigger`) must NEVER auto-detect or read host image paths from prompt text.
//! - Direct Unix-socket desktop `Call::Prompt` turns resolve relative dropped paths and
//!   relative `ImageInput.path` values against `params.cwd`, not `omakaid`'s process cwd.

use omakai_proto::{Call, Frame, ImageInput, PromptParams, Reply, Request, Unattended};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream, UnixStream};

const PNG_TINY: &[u8] = &[
    0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D,
];

/// Reads one HTTP request and returns its path and body.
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

/// Fake OpenAI endpoint that records every `/chat/completions` JSON body and answers "ok".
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

const CHAT_ID: i64 = 5151;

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

    async fn call(&mut self, call: Call) -> Reply {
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
                Frame::Result { id: got, result } if got == id => return result,
                Frame::Error { error, .. } => panic!("daemon error: {error:?}"),
                _ => {}
            }
        }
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
async fn image_path_autodetect_is_restricted_to_desktop_socket_and_uses_client_cwd() {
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
    let secret_png = sub.join("secret.png");
    std::fs::write(&secret_png, PNG_TINY).unwrap();
    let png_b64 = omakai_core::image::encode_base64(PNG_TINY);
    let secret_path_str = secret_png.display().to_string();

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

    // 1. Web Preview (`POST /t/<token>/api/ask`): sending a valid host image path string
    //    must NOT attach or read the local file.
    recorded.lock().unwrap().clear();
    let web_body = serde_json::json!({ "text": secret_path_str, "images": [] }).to_string();
    let web_resp = post_api_ask(&artifacts_url, &web_body).await;
    assert!(web_resp.starts_with("HTTP/1.1 200 OK"), "{web_resp}");
    {
        let reqs = recorded.lock().unwrap();
        assert!(!reqs.is_empty(), "expected model call from web ask");
        let last = reqs.last().unwrap();
        assert!(!last.contains("image_url"), "web ask must not auto-attach local files: {last}");
        assert!(!last.contains(&png_b64), "web ask must not read local PNG bytes: {last}");
        assert!(last.contains(&secret_path_str), "web ask should pass text verbatim: {last}");
    }

    // 2. Remote channel (`Origin::Channel`): sending a valid host image path string
    //    must NOT attach or read the local file.
    recorded.lock().unwrap().clear();
    chat.say(&secret_path_str).await;
    {
        let reqs = recorded.lock().unwrap();
        assert!(!reqs.is_empty(), "expected model call from channel");
        let last = reqs.last().unwrap();
        assert!(!last.contains("image_url"), "channel must not auto-attach local files: {last}");
        assert!(!last.contains(&png_b64), "channel must not read local PNG bytes: {last}");
        assert!(last.contains(&secret_path_str), "channel should pass text verbatim: {last}");
    }

    // 3. Unattended trigger (`Origin::Trigger`): must NOT attach or read the local file.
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
        assert!(!last.contains("image_url"), "trigger must not auto-attach local files: {last}");
        assert!(!last.contains(&png_b64), "trigger must not read local PNG bytes: {last}");
    }

    // 4. Direct Unix-socket desktop `Call::Prompt` with a relative dropped path resolves
    //    against `params.cwd` (not `omakaid`'s process cwd) and attaches the image.
    recorded.lock().unwrap().clear();
    let _ = client
        .call(Call::Prompt(PromptParams {
            text: "./secret.png".into(),
            cwd: Some(sub.display().to_string()),
            ..PromptParams::default()
        }))
        .await;
    {
        let reqs = recorded.lock().unwrap();
        assert!(!reqs.is_empty(), "expected model call from desktop relative drop");
        let last = reqs.last().unwrap();
        assert!(last.contains("image_url"), "desktop relative drop should attach image: {last}");
        assert!(last.contains(&png_b64), "desktop relative drop should encode PNG bytes: {last}");
    }

    // 5. Explicit relative `ImageInput { path: Some("secret.png") }` also resolves against `params.cwd`.
    recorded.lock().unwrap().clear();
    let _ = client
        .call(Call::Prompt(PromptParams {
            text: "inspect".into(),
            images: vec![ImageInput { path: Some("secret.png".into()), data_base64: None, mime: None }],
            cwd: Some(sub.display().to_string()),
            ..PromptParams::default()
        }))
        .await;
    {
        let reqs = recorded.lock().unwrap();
        assert!(!reqs.is_empty(), "expected model call from desktop relative attachment");
        let last = reqs.last().unwrap();
        assert!(last.contains("image_url"), "relative ImageInput should attach image: {last}");
        assert!(last.contains(&png_b64), "relative ImageInput should encode PNG bytes: {last}");
    }

    assert_eq!(client.call(Call::Shutdown).await, Reply::Ok);
    serving.await.unwrap().unwrap();
}
