//! The whole daemon over its real socket, with a scripted model endpoint standing in for the model.

use omakai_proto::{Call, Decision, Event, Frame, PromptParams, Reply, Request, State, StopReason};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, UnixStream};

fn sse(chunks: &[serde_json::Value]) -> String {
    let mut body = String::new();
    for c in chunks {
        body.push_str(&format!("data: {c}\n\n"));
    }
    body.push_str("data: [DONE]\n\n");
    body
}

/// Answers the first chat request with a `shell` tool call and every later one with text.
/// Returns the base URL and the request bodies it received.
async fn fake_model() -> (String, Arc<std::sync::Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/v1", listener.local_addr().unwrap());
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let count = Arc::new(AtomicUsize::new(0));
    let bodies = seen.clone();
    tokio::spawn(async move {
        loop {
            let (mut stream, _) = listener.accept().await.unwrap();
            let bodies = bodies.clone();
            let count = count.clone();
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut tmp = [0u8; 8192];
                let body = loop {
                    let n = stream.read(&mut tmp).await.unwrap();
                    if n == 0 {
                        return;
                    }
                    buf.extend_from_slice(&tmp[..n]);
                    let text = String::from_utf8_lossy(&buf).to_string();
                    if let Some(end) = text.find("\r\n\r\n") {
                        let length = text[..end]
                            .lines()
                            .find_map(|l| l.to_ascii_lowercase().strip_prefix("content-length:").map(|v| v.trim().parse::<usize>().unwrap()))
                            .unwrap_or(0);
                        if buf.len() >= end + 4 + length {
                            break String::from_utf8_lossy(&buf[end + 4..end + 4 + length]).to_string();
                        }
                    }
                };
                // The daemon asking whether the server is there: not one of the model calls.
                if buf.starts_with(b"GET ") {
                    let _ = stream.write_all(b"HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: 11\r\nconnection: close\r\n\r\n{\"data\":[]}").await;
                    return;
                }
                bodies.lock().unwrap().push(body);
                let usage = serde_json::json!({"prompt_tokens": 100, "completion_tokens": 5, "prompt_tokens_details": {"cached_tokens": 90}});
                let reply = if count.fetch_add(1, Ordering::SeqCst) == 0 {
                    sse(&[
                        serde_json::json!({"choices":[{"index":0,"delta":{"role":"assistant","tool_calls":[{"index":0,"id":"call_1","type":"function","function":{"name":"shell","arguments":"{\"command\":"}}]}}]}),
                        serde_json::json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"arguments":"\"echo omakai-e2e\"}"}}]}}]}),
                        serde_json::json!({"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}),
                        serde_json::json!({"choices":[],"usage":usage}),
                    ])
                } else {
                    sse(&[
                        serde_json::json!({"choices":[{"index":0,"delta":{"role":"assistant","content":"All "}}]}),
                        serde_json::json!({"choices":[{"index":0,"delta":{"content":"done."}}]}),
                        serde_json::json!({"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}),
                        serde_json::json!({"choices":[],"usage":usage}),
                    ])
                };
                let head = format!("HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n", reply.len());
                let _ = stream.write_all(head.as_bytes()).await;
                let _ = stream.write_all(reply.as_bytes()).await;
            });
        }
    });
    (url, seen)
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
        let line = tokio::time::timeout(std::time::Duration::from_secs(20), self.lines.next_line()).await.expect("timed out waiting for a frame").unwrap().unwrap();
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
async fn a_turn_with_an_approved_tool_call_runs_end_to_end() {
    let home = tempfile::tempdir().unwrap();
    let (url, seen) = fake_model().await;
    // SAFETY: this is the only test in this binary, so nothing else reads the environment concurrently.
    unsafe {
        for (key, dir) in [("OMAKAI_CONFIG_DIR", "config"), ("OMAKAI_DATA_DIR", "data"), ("OMAKAI_STATE_DIR", "state"), ("OMAKAI_RUNTIME_DIR", "run"), ("OMAKAI_SHARE_DIR", "share")] {
            std::env::set_var(key, home.path().join(dir));
        }
        std::env::set_var("HOME", home.path());
    }
    let skill = home.path().join("config/skills/demo");
    std::fs::create_dir_all(&skill).unwrap();
    std::fs::write(skill.join("SKILL.md"), "---\nname: demo\ndescription: A demo skill.\n---\nDo the demo.\n").unwrap();

    let mut config = omakai_core::Config::default();
    config.system.profile = omakai_core::SystemProfileSetting::Omarchy;
    config.model.provider = "endpoint".into();
    config.model.endpoint.base_url = url.clone();
    config.approvals.notify = false;

    let built = omakaid::build(config).await.unwrap();
    let socket = omakai_proto::paths::socket();
    let daemon = built.daemon.clone();
    let serving = { let socket = socket.clone(); tokio::spawn(async move { daemon.serve(&socket).await }) };

    let mut client = Client::connect(&socket).await;
    let mut approver = Client::connect(&socket).await;

    let Reply::Status { status } = client.call(1, Call::Status).await else { panic!("expected status") };
    // The instructions and the tool list are there before any message, and never nothing.
    assert!(status.fixed_prompt_tokens.is_some_and(|n| n > 100), "{:?}", status.fixed_prompt_tokens);
    assert_eq!(status.state, State::Idle);
    let Reply::Skills { skills, .. } = client.call(2, Call::SkillsList).await else { panic!("expected skills") };
    assert!(skills.iter().any(|s| s.name == "demo"));

    client.send(3, Call::Prompt(PromptParams { session: None, text: "say hi".into(), images: vec![], audio: vec![], cwd: Some(home.path().display().to_string()), space: None, audio_path: None, unattended: None, asking: None })).await;
    let mut text = String::new();
    let mut tool_ok = None;
    let mut cached = 0;
    let reply = loop {
        match client.next().await {
            Frame::Event { event, .. } => match event {
                Event::ApprovalRequested { approval } => {
                    assert_eq!(approval.tool, "shell");
                    let Reply::Status { status } = approver.call(10, Call::Status).await else { panic!() };
                    assert_eq!(status.state, State::WaitingApproval);
                    assert_eq!(status.pending_approvals.len(), 1);
                    assert_eq!(approver.call(11, Call::Approve { approval_id: approval.id, decision: Decision::Allow }).await, Reply::Ok);
                }
                Event::ToolFinished { ok, preview, .. } => {
                    assert!(preview.contains("omakai-e2e"), "tool output was: {preview}");
                    tool_ok = Some(ok);
                }
                Event::TextDelta { text: t } => text.push_str(&t),
                Event::Metrics { metrics } => cached = metrics.cached_tokens,
                _ => {}
            },
            Frame::Result { result, .. } => break result,
            Frame::Error { error, .. } => panic!("turn failed: {error:?}"),
        }
    };
    let Reply::Turn { session, text: final_text, stopped, .. } = reply else { panic!("expected a turn reply") };
    assert_eq!(stopped, StopReason::Done);
    assert_eq!(final_text, "All done.");
    assert_eq!(text, "All done.");
    assert_eq!(tool_ok, Some(true));
    assert_eq!(cached, 90);

    // The second model request must extend the first one byte for byte (prompt cache).
    let bodies = seen.lock().unwrap().clone();
    assert_eq!(bodies.len(), 2);
    let first: serde_json::Value = serde_json::from_str(&bodies[0]).unwrap();
    let second: serde_json::Value = serde_json::from_str(&bodies[1]).unwrap();
    let names: Vec<_> = first["tools"].as_array().unwrap().iter().map(|t| t["function"]["name"].as_str().unwrap().to_string()).collect();
    assert_eq!(names, ["omarchy", "hyprctl", "shell", "load_skill", "find_tools", "call_tool"]);
    assert_eq!(first["tools"], second["tools"]);
    let (m1, m2) = (first["messages"].as_array().unwrap(), second["messages"].as_array().unwrap());
    assert_eq!(&m2[..m1.len()], &m1[..]);
    assert!(m1[0]["content"].as_str().unwrap().contains("demo: A demo skill."));

    let Reply::Sessions { sessions } = client.call(4, Call::SessionsList { limit: 5, all: false }).await else { panic!() };
    assert_eq!(sessions[0].id, session);
    let Reply::Status { status } = client.call(5, Call::Status).await else { panic!() };
    assert_eq!(status.state, State::Idle);

    // Call::Audit returns the privacy-preserving decision record for the tool call above.
    let Reply::Audit { entries } = client.call(9, Call::Audit { session: Some(session.clone()), limit: Some(10) }).await else {
        panic!("expected Reply::Audit")
    };
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].session_id, session);
    assert_eq!(entries[0].tool, "shell");
    assert_eq!(entries[0].risk, "ask");
    assert_eq!(entries[0].decided_by, "person_allow");
    assert_eq!(entries[0].outcome, "ok");
    assert_eq!(entries[0].args_sha256.len(), 64);
    let audit_json = serde_json::to_string(&entries).unwrap();
    assert!(!audit_json.contains("omakai-e2e"), "raw command must not appear in Call::Audit output");
    // Unfiltered Call::Audit with default limit returns the same entry.
    let Reply::Audit { entries: all_entries } = client.call(10, Call::Audit { session: None, limit: None }).await else {
        panic!("expected Reply::Audit")
    };
    assert_eq!(all_entries, entries);

    // No site was allowed, and taking back one that is not there says so and what to run.
    assert_eq!(client.call(6, Call::SitesList).await, Reply::Sites { sites: vec![] });
    client.send(7, Call::SiteRemove { site: "shop.example".into() }).await;
    let refused = loop {
        match client.next().await {
            Frame::Error { id: 7, error } => break error,
            Frame::Result { id: 7, result } => panic!("removed a site that was never allowed: {result:?}"),
            _ => {}
        }
    };
    assert_eq!(refused.code, "not_found");
    assert_eq!(refused.message, "`shop.example` is not an allowed site. See the allowed ones with: omakai site list");

    assert_eq!(client.call(8, Call::Shutdown).await, Reply::Ok);
    serving.await.unwrap().unwrap();
    assert!(!socket.exists());

    // Restarting under the `generic` profile serves 4 core tools, clean generic instructions,
    // and advises `/new` without mutating the stored 6-tool Omarchy session.
    let (generic_url, generic_seen) = fake_model().await;
    let mut generic_cfg = omakai_core::Config::default();
    generic_cfg.system.profile = omakai_core::SystemProfileSetting::Generic;
    generic_cfg.model.provider = "endpoint".into();
    generic_cfg.model.endpoint.base_url = generic_url;
    generic_cfg.approvals.notify = false;

    let built_generic = omakaid::build(generic_cfg).await.unwrap();
    let daemon_generic = built_generic.daemon.clone();
    let serving_generic = {
        let socket = socket.clone();
        tokio::spawn(async move { daemon_generic.serve(&socket).await })
    };
    let mut g_client = Client::connect(&socket).await;
    let mut g_approver = Client::connect(&socket).await;

    // Resuming the Omarchy 6-tool session on Generic returns a plain error advising `/new`.
    g_client
        .send(
            20,
            Call::Prompt(PromptParams {
                session: Some(session.clone()),
                text: "resume old session".into(),
                cwd: Some(home.path().display().to_string()),
                ..PromptParams::default()
            }),
        )
        .await;
    let resume_err = loop {
        match g_client.next().await {
            Frame::Error { id: 20, error } => break error,
            Frame::Result { id: 20, result } => panic!("expected incompatible session error, got {result:?}"),
            _ => {}
        }
    };
    assert!(resume_err.message.contains("/new"), "{}", resume_err.message);
    assert!(resume_err.message.contains("omarchy"), "{}", resume_err.message);

    // Starting a new session on Generic sends 4 core tools and zero Omarchy/Hyprland instructions.
    g_client
        .send(
            21,
            Call::Prompt(PromptParams {
                session: None,
                text: "say hi".into(),
                cwd: Some(home.path().display().to_string()),
                ..PromptParams::default()
            }),
        )
        .await;
    let g_reply = loop {
        match g_client.next().await {
            Frame::Event { event: Event::ApprovalRequested { approval }, .. } => {
                assert_eq!(
                    g_approver.call(22, Call::Approve { approval_id: approval.id, decision: Decision::Allow }).await,
                    Reply::Ok
                );
            }
            Frame::Result { id: 21, result } => break result,
            Frame::Error { id: 21, error } => panic!("generic turn failed: {error:?}"),
            _ => {}
        }
    };
    let Reply::Turn { stopped: g_stopped, .. } = g_reply else { panic!("expected turn") };
    assert_eq!(g_stopped, StopReason::Done);

    let g_bodies = generic_seen.lock().unwrap().clone();
    assert_eq!(g_bodies.len(), 2);
    let g_first: serde_json::Value = serde_json::from_str(&g_bodies[0]).unwrap();
    let g_names: Vec<_> = g_first["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["function"]["name"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(g_names, ["shell", "load_skill", "find_tools", "call_tool"]);
    let g_sys = g_first["messages"][0]["content"].as_str().unwrap().to_lowercase();
    assert!(!g_sys.contains("omarchy") && !g_sys.contains("hyprland"), "{g_sys}");

    assert_eq!(g_client.call(23, Call::Shutdown).await, Reply::Ok);
    serving_generic.await.unwrap().unwrap();
    assert!(!socket.exists());
}
