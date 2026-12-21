//! Integration tests for `Call::EmergencyStop`, `Call::DesktopResume`, `Status.desktop_paused`,
//! `Status.desktop_emergency_stopped`, and active-turn cancellation over the daemon socket.

use omakai_proto::{Call, Event, Frame, PromptParams, Reply, Request, State, StopReason};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, UnixStream};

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
async fn emergency_stop_cancels_active_turn_pauses_computer_and_resume_restores_idle() {
    let home = tempfile::tempdir().unwrap();
    let url = fake_approval_model().await;
    omakai_testkit::write_executable(&home.path().join("hyprctl"), "#!/bin/sh\necho '[]'\n");
    let typed = home.path().join("typed");
    omakai_testkit::write_executable(
        &home.path().join("wtype"),
        "#!/bin/sh\n/bin/cat >> \"$HOME/typed\"\nexec /bin/sleep 10\n",
    );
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
        std::env::set_var("PATH", home.path());
        std::env::set_var("WAYLAND_DISPLAY", "test-wayland");
    }

    let mut config = omakai_core::Config::default();
    config.model.provider = "endpoint".into();
    config.model.endpoint.base_url = url;
    config.approvals.notify = false;
    config.approvals.timeout_secs = 0;

    let built = omakaid::build(config).await.unwrap();
    let socket = omakai_proto::paths::socket();
    let daemon = built.daemon.clone();
    let serving = {
        let socket = socket.clone();
        tokio::spawn(async move { daemon.serve(&socket).await })
    };

    let mut turn_client = Client::connect(&socket).await;
    let mut ctrl_client = Client::connect(&socket).await;

    // Initial status: not paused, not emergency stopped.
    let Reply::Status { status } = ctrl_client.call(1, Call::Status).await else {
        panic!("expected status")
    };
    assert!(!status.desktop_paused);
    assert!(!status.desktop_emergency_stopped);
    assert!(!built.computer.is_paused());

    // Start a turn that blocks waiting on a shell approval.
    turn_client
        .send(
            2,
            Call::Prompt(PromptParams {
                text: "run something".into(),
                ..PromptParams::default()
            }),
        )
        .await;

    loop {
        match turn_client.next().await {
            Frame::Event { event: Event::ApprovalRequested { .. }, .. } => break,
            Frame::Error { error, .. } => panic!("unexpected error: {error:?}"),
            _ => {}
        }
    }

    // Viewer takeover is active on `phone` before the local emergency stop fires.
    built.hub.take_viewer_control("phone").unwrap();
    assert!(built.hub.can_viewer_inject("phone"));

    // The first wtype chunk blocks. A stop must kill it and prevent all subsequent chunks.
    let computer = built.computer.clone();
    let lease = built.hub.viewer_input_token("phone").unwrap();
    let typing = tokio::spawn(async move { computer.dispatch_type("abcdefghijklmnopqrstuvwxyz", lease).await });
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        while std::fs::read(&typed).unwrap_or_default().is_empty() {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("remote typing never started");

    // Fire `Call::EmergencyStop` over the daemon socket.
    let Reply::Status { status } = ctrl_client.call(3, Call::EmergencyStop).await else {
        panic!("expected status from EmergencyStop")
    };
    assert!(status.desktop_paused);
    assert!(status.desktop_emergency_stopped);
    assert!(built.computer.is_paused());
    assert!(!built.hub.can_viewer_inject("phone"));

    let error = tokio::time::timeout(std::time::Duration::from_millis(500), typing)
        .await
        .expect("emergency stop did not interrupt remote typing")
        .unwrap()
        .unwrap_err();
    assert!(error.to_string().contains("cancelled"), "{error}");
    assert_eq!(std::fs::read_to_string(&typed).unwrap(), "abcdefghij");

    // Releasing viewer takeover MUST NOT clear EmergencyStopped.
    assert!(built.hub.release_viewer_control("phone").is_err());
    assert!(built.hub.is_desktop_emergency_stopped());
    assert!(built.computer.is_paused());

    // The active turn must finish cancelled (and its pending approval cleared).
    let stopped = loop {
        match turn_client.next().await {
            Frame::Result { id: 2, result: Reply::Turn { stopped, .. } } => break stopped,
            Frame::Error { error, .. } => panic!("unexpected turn error: {error:?}"),
            _ => {}
        }
    };
    assert_eq!(stopped, StopReason::Cancelled);

    // Wait briefly for hub busy/pending cleanup, then verify pending approvals are empty.
    for _ in 0..40 {
        let Reply::Status { status } = ctrl_client.call(4, Call::Status).await else {
            panic!("expected status")
        };
        if status.pending_approvals.is_empty() && status.busy_sessions.is_empty() {
            assert_eq!(status.state, State::Idle);
            assert!(status.desktop_paused);
            assert!(status.desktop_emergency_stopped);
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }

    // `Call::DesktopResume` clears EmergencyStopped and unpauses ComputerHost.
    let Reply::Status { status } = ctrl_client.call(5, Call::DesktopResume).await else {
        panic!("expected status from DesktopResume")
    };
    assert!(!status.desktop_paused);
    assert!(!status.desktop_emergency_stopped);
    assert!(!built.computer.is_paused());

    let Reply::Ok = ctrl_client.call(6, Call::Shutdown).await else {
        panic!("expected Ok from Shutdown")
    };
    serving.await.unwrap().unwrap();
}
