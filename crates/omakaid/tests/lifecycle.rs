//! Daemon lifecycle & pending-approval cleanup integration tests.

use omakai_proto::{Call, Event, Frame, PromptParams, Reply, Request, State};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, UnixStream};

fn sse_shell_call() -> String {
    let usage = serde_json::json!({"prompt_tokens": 50, "completion_tokens": 5, "prompt_tokens_details": {"cached_tokens": 40}});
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
                            .find_map(|l| l.to_ascii_lowercase().strip_prefix("content-length:").map(|v| v.trim().parse::<usize>().unwrap()))
                            .unwrap_or(0);
                        if buf.len() >= end + 4 + length {
                            break;
                        }
                    }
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

struct Client {
    lines: tokio::io::Lines<BufReader<tokio::net::unix::OwnedReadHalf>>,
    write: tokio::net::unix::OwnedWriteHalf,
}

impl Client {
    async fn connect(socket: &std::path::Path) -> Self {
        for _ in 0..100 {
            if let Ok(stream) = UnixStream::connect(socket).await {
                let (read, write) = stream.into_split();
                return Self { lines: BufReader::new(read).lines(), write };
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        panic!("daemon socket never appeared");
    }
    async fn send(&mut self, id: u64, call: Call) {
        self.write.write_all(omakai_proto::encode(&Request { id, call }).as_bytes()).await.unwrap();
    }
    async fn next(&mut self) -> Frame {
        let line = tokio::time::timeout(std::time::Duration::from_secs(10), self.lines.next_line())
            .await
            .expect("timed out waiting for frame")
            .unwrap()
            .unwrap();
        serde_json::from_str(&line).unwrap()
    }
    async fn call(&mut self, id: u64, call: Call) -> Reply {
        self.send(id, call).await;
        loop {
            match self.next().await {
                Frame::Result { id: got, result } if got == id => return result,
                Frame::Error { error, .. } => panic!("daemon error: {error:?}"),
                _ => {}
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn disconnect_mid_approval_clears_pending_and_lock_prevents_second_daemon() {
    let home = tempfile::tempdir().unwrap();
    let url = fake_approval_model().await;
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

    let mut config = omakai_core::Config::default();
    config.model.provider = "endpoint".into();
    config.model.endpoint.base_url = url;
    config.approvals.notify = false;

    let built = omakaid::build(config.clone()).await.unwrap();
    let socket = omakai_proto::paths::socket();

    // 1. Verify the exclusive lockfile itself blocks binding even when NO daemon socket exists.
    {
        let dir = socket.parent().unwrap();
        std::fs::create_dir_all(dir).unwrap();
        let lock_file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(dir.join("omakaid.lock"))
            .unwrap();
        lock_file.try_lock().expect("acquire exclusive test lock");
        assert!(!socket.exists(), "socket must not exist so rejection comes purely from try_lock");
        let lock_err = built.daemon.serve(&socket).await.expect_err("lockfile alone must reject bind");
        assert!(lock_err.to_string().contains("already running"), "unexpected error: {lock_err:#}");
    }

    let daemon = built.daemon.clone();
    let serving = {
        let socket = socket.clone();
        tokio::spawn(async move { daemon.serve(&socket).await })
    };

    let mut observer = Client::connect(&socket).await;

    // 2. Verify a subscribed client (bar widget / chat) does NOT keep `hub.busy()` true,
    //    so smart sleep still runs while the widget is connected.
    let mut subscriber = Client::connect(&socket).await;
    subscriber.send(99, Call::Subscribe).await;
    match subscriber.next().await {
        Frame::Event { id: 99, event: Event::Status { .. } } => {}
        other => panic!("expected initial Subscribe status frame, got {other:?}"),
    }
    assert!(!built.hub.busy(), "Call::Subscribe must not keep hub.busy() true");

    // 3. Trigger an approval from a client, then disconnect that client without answering.
    let mut requester = Client::connect(&socket).await;
    requester
        .send(
            1,
            Call::Prompt(PromptParams {
                session: None,
                text: "trigger approval".into(),
                images: vec![], audio: vec![], cwd: Some(home.path().display().to_string()),
                space: None,
                audio_path: None,
                unattended: None,
                asking: None,
            }),
        )
        .await;

    loop {
        if let Frame::Event { event: Event::ApprovalRequested { .. }, .. } = requester.next().await {
            break;
        }
    }

    let Reply::Status { status } = observer.call(2, Call::Status).await else { panic!() };
    assert_eq!(status.state, State::WaitingApproval);
    assert_eq!(status.pending_approvals.len(), 1);

    // Drop the requester connection mid-approval; PendingGuard must clear the approval.
    drop(requester);

    let mut cleared = false;
    for _ in 0..40 {
        let Reply::Status { status } = observer.call(3, Call::Status).await else { panic!() };
        if status.state == State::Idle && status.pending_approvals.is_empty() {
            cleared = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert!(cleared, "daemon remained wedged in WaitingApproval after client disconnected");

    assert_eq!(observer.call(4, Call::Shutdown).await, Reply::Ok);
    serving.await.unwrap().unwrap();
}
