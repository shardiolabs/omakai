//! A model that asks to be replaced (`model__use`): the switch runs after its answer, and
//! the conversation goes on. Over the daemon's real socket, with a scripted model endpoint
//! and a stand-in for Keystone that keeps its deployments in files.

use omakai_proto::{Call, Frame, PromptParams, Reply, Request, TranscriptEntry};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, UnixStream};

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

/// The scripted model. A request with the `ping` tool is the check after a switch, which
/// passes while `check_passes` is set. Otherwise it answers the last message: a user
/// message "please switch to X" calls `model__use` for X; the note after a switch calls
/// `model__use` for `again` when that is set, else says it continued; a tool result is
/// answered with "done".
#[derive(Default)]
struct Model {
    check_passes: AtomicBool,
    again: Mutex<Option<String>>,
    /// Every chat request of a turn, as sent.
    requests: Mutex<Vec<serde_json::Value>>,
}

fn sse(delta: serde_json::Value, finish: &str) -> String {
    let mut reply = format!("data: {}\n\n", serde_json::json!({"choices":[{"index":0,"delta":delta}]}));
    reply.push_str(&format!("data: {}\n\n", serde_json::json!({"choices":[{"index":0,"delta":{},"finish_reason":finish}]})));
    reply.push_str("data: [DONE]\n\n");
    reply
}

fn call(name: &str, args: serde_json::Value) -> String {
    sse(serde_json::json!({"tool_calls":[{"index":0,"id":"call_1","type":"function","function":{"name":name,"arguments":args.to_string()}}]}), "tool_calls")
}

fn text(t: &str) -> String {
    sse(serde_json::json!({"role":"assistant","content":t}), "stop")
}

impl Model {
    fn answer(&self, body: &str) -> String {
        let Ok(request) = serde_json::from_str::<serde_json::Value>(body) else { return text("ok") };
        let tools = request["tools"].as_array().cloned().unwrap_or_default();
        if tools.iter().any(|t| t["function"]["name"] == "ping") {
            return if self.check_passes.load(Ordering::SeqCst) { call("ping", serde_json::json!({"message":"ok"})) } else { text("Sure, ping ok") };
        }
        // A read-ahead asks for one token; it is no turn.
        if request["max_tokens"] == 1 {
            return text("o");
        }
        self.requests.lock().unwrap().push(request.clone());
        let last = request["messages"].as_array().and_then(|m| m.last()).cloned().unwrap_or_default();
        if last["role"] == "tool" {
            return text("done");
        }
        let said = last["content"].as_str().unwrap_or_default().to_string();
        let switch = |name: &str| call("call_tool", serde_json::json!({"name":"model__use","arguments":{"name":name}}));
        if let Some(rest) = said.split("please switch to ").nth(1) {
            return switch(rest.split_whitespace().next().unwrap_or_default());
        }
        if said.contains("[You are now running on") {
            return match self.again.lock().unwrap().clone() {
                Some(name) => switch(&name),
                None => text("continued"),
            };
        }
        text("ok")
    }
}

async fn fake_model(model: Arc<Model>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/v1", listener.local_addr().unwrap());
    tokio::spawn(async move {
        loop {
            let (mut stream, _) = listener.accept().await.unwrap();
            let model = model.clone();
            tokio::spawn(async move {
                let Some((path, body)) = read_request(&mut stream).await else { return };
                let (kind, reply) = if path.ends_with("/models") { ("application/json", r#"{"data":[]}"#.to_string()) } else { ("text/event-stream", model.answer(&body)) };
                let head = format!("HTTP/1.1 200 OK\r\ncontent-type: {kind}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n", reply.len());
                let _ = stream.write_all(head.as_bytes()).await;
                let _ = stream.write_all(reply.as_bytes()).await;
            });
        }
    });
    url
}

/// Keystone as far as a switch uses it: a file per deployment holds its state.
const KEYSTONE: &str = r#"#!/bin/sh
dir="$(dirname "$0")/deployments"
case "$1 $2" in
  "list deployments")
    printf '['; sep=''
    for f in "$dir"/*; do
      n=$(basename "$f"); s=$(cat "$f"); r=0; [ "$s" = running ] && r=1
      printf '%s{"name":"%s","observed_state":"%s","ready_instances":%s,"context":{"tokens":32768}}' "$sep" "$n" "$s" "$r"; sep=','
    done
    printf ']\n';;
  "list engines") echo '{"engines":[{"engine":"llamacpp"}]}';;
  "stop deployment") echo stopped > "$dir/$3";;
  "start deployment") echo running > "$dir/$3";;
  "deploy model") ;;
esac
"#;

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
        self.write.write_all(omakai_proto::encode(&Request { id, call }).as_bytes()).await.unwrap();
        loop {
            let line = tokio::time::timeout(std::time::Duration::from_secs(30), self.lines.next_line()).await.expect("timed out waiting for a frame").unwrap().unwrap();
            match serde_json::from_str(&line).unwrap() {
                Frame::Result { id: got, result } if got == id => return result,
                Frame::Error { id: got, error } if got == id => panic!("daemon error: {error:?}"),
                _ => {}
            }
        }
    }
    async fn turn(&mut self, session: Option<String>, text: &str) -> String {
        let Reply::Turn { session, .. } = self.call(Call::Prompt(PromptParams { session, text: text.into(), ..PromptParams::default() })).await else { panic!("expected a turn reply") };
        session
    }
    async fn transcript(&mut self, session: &str) -> (String, Vec<TranscriptEntry>) {
        let Reply::Transcript { session, entries } = self.call(Call::SessionGet { session: session.into() }).await else { panic!("expected a transcript") };
        (session.origin, entries)
    }
    async fn model(&mut self) -> Option<String> {
        let Reply::Status { status } = self.call(Call::Status).await else { panic!("expected a status") };
        status.model.map(|m| m.recipe)
    }
    /// Wait until the session's transcript has an entry that `wanted` accepts.
    async fn wait_for(&mut self, session: &str, wanted: impl Fn(&TranscriptEntry) -> bool) -> Vec<TranscriptEntry> {
        for _ in 0..300 {
            let (_, entries) = self.transcript(session).await;
            if entries.iter().any(&wanted) {
                return entries;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        panic!("the session never got the entry: {:?}", self.transcript(session).await.1);
    }
    /// Wait until no turn runs and no model loads.
    async fn settle(&mut self) {
        for _ in 0..300 {
            let Reply::Status { status } = self.call(Call::Status).await else { panic!("expected a status") };
            if status.model.is_some() && status.state == omakai_proto::State::Idle {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    }
}

fn user_texts(entries: &[TranscriptEntry]) -> Vec<&str> {
    entries.iter().filter(|e| e.role == "user").map(|e| e.text.as_str()).collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_model_that_asks_to_be_replaced_is_replaced_after_its_answer_and_the_work_goes_on() {
    let home = tempfile::tempdir().unwrap();
    let model = Arc::new(Model::default());
    model.check_passes.store(true, Ordering::SeqCst);
    let model_url = fake_model(model.clone()).await;
    // SAFETY: this is the only test in this binary, so nothing else reads the environment concurrently.
    unsafe {
        for (key, dir) in [("OMAKAI_CONFIG_DIR", "config"), ("OMAKAI_DATA_DIR", "data"), ("OMAKAI_STATE_DIR", "state"), ("OMAKAI_RUNTIME_DIR", "run"), ("OMAKAI_SHARE_DIR", "share"), ("OMAKAI_CACHE_DIR", "cache")] {
            std::env::set_var(key, home.path().join(dir));
        }
        std::env::set_var("HOME", home.path());
    }
    for name in ["current", "target"] {
        let dir = home.path().join("config/recipes").join(name);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("deployment.yaml"), format!("name: {name}\nengine: llamacpp\nmodel: {{hf: org/{name}@abc}}\nengine_config:\n  context_length: 32768\n")).unwrap();
    }
    let bin = home.path().join("bin");
    std::fs::create_dir_all(bin.join("deployments")).unwrap();
    std::fs::write(bin.join("deployments/current"), "running\n").unwrap();
    std::fs::write(bin.join("deployments/target"), "stopped\n").unwrap();
    omakai_testkit::write_executable(&bin.join("keystone"), KEYSTONE);
    let state = |name: &str| std::fs::read_to_string(bin.join("deployments").join(name)).unwrap().trim().to_string();

    let mut config = omakai_core::Config::default();
    config.keystone.binary = bin.join("keystone").to_string_lossy().to_string();
    config.keystone.base_url = model_url;
    config.approvals.notify = false;
    config.omarchy_models.binary = home.path().join("no-omarchy-models").to_string_lossy().to_string();

    let built = omakaid::build(config).await.unwrap();
    let socket = omakai_proto::paths::socket();
    let daemon = built.daemon.clone();
    let serving = {
        let socket = socket.clone();
        tokio::spawn(async move { daemon.serve(&socket).await })
    };
    let mut client = Client::connect(&socket).await;
    assert_eq!(client.model().await.as_deref(), Some("current"));
    // `model__use` asks like any change; nobody is here to answer, so the desktop allows all.
    client.call(Call::Mode { mode: omakai_proto::ApprovalMode::Bypass }).await;

    // 1. The switch runs after the answer, and one more turn in the same session goes on.
    let session = client.turn(None, "please switch to target and then summarize").await;
    let (_, entries) = client.transcript(&session).await;
    let asked = entries.iter().find(|e| e.role == "tool").expect("the tool result is there");
    assert!(asked.text.contains("Switching to target after this answer"), "{}", asked.text);
    let entries = client.wait_for(&session, |e| e.role == "assistant" && e.text == "continued").await;
    client.settle().await;
    assert_eq!(client.model().await.as_deref(), Some("target"));
    assert_eq!((state("current").as_str(), state("target").as_str()), ("stopped", "running"));
    let users = user_texts(&entries);
    assert_eq!(users.len(), 2, "{users:?}");
    assert!(users[0].contains("please switch to target") && users[1].contains("[You are now running on target. Continue the user's request"), "{users:?}");
    let (origin, _) = client.transcript(&session).await;
    assert_eq!(origin, "desktop", "the follow-up kept the session's origin");
    // The new model was sent the same conversation, only longer: what was sent before is a prefix.
    let sent = model.requests.lock().unwrap().clone();
    let follow_up = sent.iter().rev().find(|r| r.to_string().contains("[You are now running on target")).unwrap();
    let before = sent.iter().find(|r| r["messages"].as_array().unwrap().last().unwrap()["role"] == "tool").unwrap();
    let (old, new) = (before["messages"].as_array().unwrap(), follow_up["messages"].as_array().unwrap());
    assert!(new.len() > old.len() && new[..old.len()] == old[..], "the follow-up appends, it does not rewrite");
    assert_eq!(before["tools"], follow_up["tools"]);

    // 2. A switch that fails its check is rolled back; no model turn follows, and the next
    //    message of that conversation carries the news.
    model.check_passes.store(false, Ordering::SeqCst);
    let requests_before = model.requests.lock().unwrap().len();
    let failed = client.turn(None, "please switch to current").await;
    // The turn's own two requests, then nothing until the switch is over.
    for _ in 0..300 {
        if state("target") == "running" && state("current") == "stopped" && client.model().await.as_deref() == Some("target") {
            let (_, entries) = client.transcript(&failed).await;
            if entries.len() == 3 {
                break;
            }
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    // Give a wrongly started follow-up the time to show itself.
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    client.settle().await;
    assert_eq!(model.requests.lock().unwrap().len(), requests_before + 2, "no model turn follows a failed switch");
    assert_eq!(client.model().await.as_deref(), Some("target"));
    client.turn(Some(failed.clone()), "what happened?").await;
    let (_, entries) = client.transcript(&failed).await;
    let users = user_texts(&entries);
    assert!(users[1].contains("The switch to current did not work") && users[1].contains("Still running on target") && users[1].contains("what happened?"), "{users:?}");

    // 3. The turn after a switch may not ask for another: the switch happens once.
    model.check_passes.store(true, Ordering::SeqCst);
    *model.again.lock().unwrap() = Some("target".into());
    let third = client.turn(None, "please switch to current").await;
    let entries = client.wait_for(&third, |e| e.role == "tool" && e.text.contains("was just switched")).await;
    assert!(entries.iter().any(|e| e.role == "assistant" && e.text == "done"), "{entries:?}");
    tokio::time::sleep(std::time::Duration::from_millis(800)).await;
    client.settle().await;
    assert_eq!(client.model().await.as_deref(), Some("current"), "no second switch");
    assert_eq!((state("current").as_str(), state("target").as_str()), ("running", "stopped"));

    assert_eq!(client.call(Call::Shutdown).await, Reply::Ok);
    serving.await.unwrap().unwrap();
}
