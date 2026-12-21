//! Where a session came from, decided by the daemon: over its real socket, with a scripted
//! model endpoint standing in for the model and a fake chat service standing in for Telegram.

use omakai_proto::{Call, Frame, PromptParams, Reply, Request, SessionInfo, Unattended};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, UnixStream};

/// Reads one HTTP request and returns its path and body.
async fn read_request(stream: &mut tokio::net::TcpStream) -> Option<(String, String)> {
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
                .find_map(|l| l.to_ascii_lowercase().strip_prefix("content-length:").and_then(|v| v.trim().parse::<usize>().ok()))
                .unwrap_or(0);
            if buf.len() >= end + 4 + length {
                let path = text.lines().next().and_then(|l| l.split_whitespace().nth(1)).unwrap_or("").to_string();
                return Some((path, String::from_utf8_lossy(&buf[end + 4..end + 4 + length]).to_string()));
            }
        }
    }
}

async fn respond(stream: &mut tokio::net::TcpStream, content_type: &str, body: &str) {
    let head = format!("HTTP/1.1 200 OK\r\ncontent-type: {content_type}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n", body.len());
    let _ = stream.write_all(head.as_bytes()).await;
    let _ = stream.write_all(body.as_bytes()).await;
}

/// Answers every chat request with the text "ok".
async fn fake_model() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/v1", listener.local_addr().unwrap());
    tokio::spawn(async move {
        loop {
            let (mut stream, _) = listener.accept().await.unwrap();
            tokio::spawn(async move {
                if read_request(&mut stream).await.is_none() {
                    return;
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
    url
}

/// A chat service that speaks enough of the Telegram Bot API for one chat: the test puts
/// a message in, and reads how many answers were sent back.
#[derive(Default)]
struct FakeChat {
    waiting: Mutex<Option<String>>,
    answers: Mutex<Vec<String>>,
}

const CHAT_ID: i64 = 4242;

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
                    // The first poll of a new channel (`offset: -1`) only skips what came before.
                    let message = if body.contains("\"offset\":-1") { None } else { state.waiting.lock().unwrap().take() };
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
    /// Write a message in the chat and wait for the answer.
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
    /// Send `{"id": .., <rest>}` exactly as written, as any program on the socket could.
    async fn raw(&mut self, rest: &str) -> Reply {
        let id = self.next_id;
        self.next_id += 1;
        self.write.write_all(format!("{{\"id\":{id},{rest}}}\n").as_bytes()).await.unwrap();
        loop {
            let line = tokio::time::timeout(std::time::Duration::from_secs(20), self.lines.next_line()).await.expect("timed out waiting for a frame").unwrap().unwrap();
            match serde_json::from_str(&line).unwrap() {
                Frame::Result { id: got, result } if got == id => return result,
                Frame::Error { error, .. } => panic!("daemon error: {error:?}"),
                _ => {}
            }
        }
    }
    async fn call(&mut self, call: Call) -> Reply {
        let line = omakai_proto::encode(&Request { id: 0, call });
        let rest = line.trim_end().strip_prefix("{\"id\":0,").and_then(|l| l.strip_suffix('}')).expect("a request line starts with its id").to_string();
        self.raw(&rest).await
    }
    /// Send a call the daemon is expected to refuse, and return the code and the message.
    async fn refused(&mut self, call: Call) -> (String, String) {
        let id = self.next_id;
        self.next_id += 1;
        self.write.write_all(omakai_proto::encode(&Request { id, call }).as_bytes()).await.unwrap();
        loop {
            let line = tokio::time::timeout(std::time::Duration::from_secs(20), self.lines.next_line()).await.expect("timed out waiting for a frame").unwrap().unwrap();
            match serde_json::from_str(&line).unwrap() {
                Frame::Error { id: got, error } if got == id => return (error.code, error.message),
                Frame::Result { id: got, result } if got == id => panic!("the daemon accepted it: {result:?}"),
                _ => {}
            }
        }
    }
    /// Run a turn and return its session.
    async fn turn(&mut self, params: PromptParams) -> String {
        let Reply::Turn { session, .. } = self.call(Call::Prompt(params)).await else { panic!("expected a turn reply") };
        session
    }
    /// Each listed session as (id, origin), newest first.
    async fn list(&mut self, limit: u32, all: bool) -> Vec<(String, String)> {
        let Reply::Sessions { sessions } = self.call(Call::SessionsList { limit, all }).await else { panic!("expected sessions") };
        sessions.into_iter().map(|s| (s.id, s.origin)).collect()
    }
}

fn pair(id: &str, origin: &str) -> (String, String) {
    (id.to_string(), origin.to_string())
}

#[tokio::test(flavor = "multi_thread")]
async fn the_daemon_decides_where_a_session_came_from() {
    let home = tempfile::tempdir().unwrap();
    let model_url = fake_model().await;
    let (chat_url, chat) = fake_chat().await;
    // SAFETY: this is the only test in this binary, so nothing else reads the environment concurrently.
    unsafe {
        for (key, dir) in [("OMAKAI_CONFIG_DIR", "config"), ("OMAKAI_DATA_DIR", "data"), ("OMAKAI_STATE_DIR", "state"), ("OMAKAI_RUNTIME_DIR", "run"), ("OMAKAI_SHARE_DIR", "share")] {
            std::env::set_var(key, home.path().join(dir));
        }
        std::env::set_var("HOME", home.path());
    }
    // A channel named `telegram`, talking to the fake chat service with a made-up key.
    let channels = home.path().join("config/channels");
    std::fs::create_dir_all(&channels).unwrap();
    std::fs::write(channels.join("telegram.toml"), format!("kind = \"telegram\"\nchat_id = {CHAT_ID}\nbase_url = \"{chat_url}\"\n")).unwrap();
    std::fs::write(channels.join("telegram.key"), "TEST_KEY\n").unwrap();

    let mut config = omakai_core::Config::default();
    config.model.provider = "endpoint".into();
    config.model.endpoint.base_url = model_url;
    config.approvals.notify = false;

    let built = omakaid::build(config).await.unwrap();
    let socket = omakai_proto::paths::socket();
    let daemon = built.daemon.clone();
    let serving = { let socket = socket.clone(); tokio::spawn(async move { daemon.serve(&socket).await }) };
    built.daemon.start_channels();
    let mut client = Client::connect(&socket).await;

    // 1. The user's own conversation, then newer sessions of every other kind.
    let mine = client.turn(PromptParams { text: "mine".into(), ..PromptParams::default() }).await;

    // 2. A client that claims to be a channel: every field it could try is ignored, and the
    //    session is the desktop's. (It also could not switch asking off this way.)
    let forged = client
        .raw(r#""method":"prompt","params":{"session":null,"text":"forged","cwd":null,"origin":"channel:telegram","channel":"telegram","asking":"never"}"#)
        .await;
    let Reply::Turn { session: forged, .. } = forged else { panic!("expected a turn reply") };

    // 3. A message that really came in over the channel.
    chat.say("from the chat").await;
    let all = client.list(10, true).await;
    let from_chat = all.iter().find(|(_, origin)| origin == "channel:telegram").expect("the channel's session is listed with --all").0.clone();
    let session_file = home.path().join("state/channels/telegram.session");
    assert_eq!(std::fs::read_to_string(&session_file).unwrap().trim(), from_chat);

    // 4. A trigger: a client that says nobody is there to approve.
    let trigger = client.turn(PromptParams { text: "tidy up".into(), unattended: Some(Unattended::default()), ..PromptParams::default() }).await;

    // By default only desktop sessions are listed, so `-c` (limit 1) continues the newest
    // desktop one although a channel and a trigger were used after it.
    assert_eq!(client.list(1, false).await, [pair(&forged, "desktop")]);
    assert_eq!(client.list(10, false).await, [pair(&forged, "desktop"), pair(&mine, "desktop")]);
    assert_eq!(
        client.list(10, true).await,
        [pair(&trigger, "trigger"), pair(&from_chat, "channel:telegram"), pair(&forged, "desktop"), pair(&mine, "desktop")]
    );
    // A client from before `all` existed sends no such field and gets the desktop list.
    let Reply::Sessions { sessions } = client.raw(r#""method":"sessions_list","params":{"limit":10}"#).await else { panic!("expected sessions") };
    assert_eq!(sessions.iter().map(|s| s.id.as_str()).collect::<Vec<_>>(), [forged.as_str(), mine.as_str()]);

    // Any session still opens by its id, and continuing it from the desktop does not make
    // it a desktop session.
    let Reply::Transcript { session: SessionInfo { origin, .. }, .. } = client.call(Call::SessionGet { session: from_chat.clone() }).await else { panic!("expected a transcript") };
    assert_eq!(origin, "channel:telegram");
    assert_eq!(client.turn(PromptParams { session: Some(from_chat.clone()), text: "and from here".into(), ..PromptParams::default() }).await, from_chat);
    assert_eq!(client.turn(PromptParams { session: Some(trigger.clone()), text: "what did you do?".into(), ..PromptParams::default() }).await, trigger);

    // The channel goes on in its own session, never in a desktop one.
    chat.say("again").await;
    assert_eq!(std::fs::read_to_string(&session_file).unwrap().trim(), from_chat);
    assert_eq!(
        client.list(10, true).await,
        [pair(&from_chat, "channel:telegram"), pair(&trigger, "trigger"), pair(&forged, "desktop"), pair(&mine, "desktop")]
    );
    assert_eq!(client.list(1, false).await, [pair(&forged, "desktop")]);

    // A message for a running turn is refused when none is running, in words that say what
    // to do with it. The channel's session is no different: a socket message is the
    // desktop's, and no desktop turn runs there.
    for session in [&mine, &from_chat] {
        let (code, message) = client.refused(Call::Steer { session: session.clone(), text: "one more thing".into() }).await;
        assert_eq!(code, "not_found");
        assert!(message.contains("no running turn") && message.contains("Send it as a new message"), "{message}");
    }

    // A web viewer must not change the global mode when its channel cannot be saved.
    use omakai_proto::ApprovalMode;
    let path = channels.join("telegram.toml");
    let original = std::fs::read_to_string(&path).unwrap();
    assert!(built.daemon.set_web_approval_mode(Some("missing"), true, "bypass").is_err());
    std::fs::write(&path, format!("{original}approvals = \"read_only\"\n")).unwrap();
    assert!(built.daemon.set_web_approval_mode(Some("telegram"), true, "bypass").is_err());
    std::fs::write(&path, original.replace(&chat_url, "http://example.invalid")).unwrap();
    assert!(built.daemon.set_web_approval_mode(Some("telegram"), true, "bypass").is_err());
    assert_eq!(built.hub.approval_mode(), ApprovalMode::Ask);
    assert!(session_file.exists());
    std::fs::write(&path, original).unwrap();
    built.daemon.set_web_approval_mode(Some("telegram"), true, "auto").unwrap();
    assert_eq!(built.hub.approval_mode(), ApprovalMode::Ask);
    assert!(!session_file.exists());
    chat.say("/mode").await;
    assert!(chat.answers.lock().unwrap().last().unwrap().contains("Mode: auto"));
    for cmd in ["/new", "/clear"] {
        std::fs::write(&session_file, &from_chat).unwrap();
        built.daemon.prompt_from_desktop_view("telegram", true, cmd.into(), omakai_core::CancellationToken::new()).await.unwrap();
        assert!(!session_file.exists());
    }
    std::fs::create_dir(&session_file).unwrap();
    assert!(built.daemon.prompt_from_desktop_view("telegram", true, "/new".into(), omakai_core::CancellationToken::new()).await.is_err());

    assert_eq!(client.call(Call::Shutdown).await, Reply::Ok);
    serving.await.unwrap().unwrap();
}
