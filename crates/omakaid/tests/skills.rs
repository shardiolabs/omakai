//! End-to-end daemon tests for skill management RPCs, hot reload, prompt cache stability and
//! the skills of features that are turned off.

use omakai_proto::{Call, Frame, PromptParams, Reply, Request, SkillInstallParams, StopReason};
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, UnixStream};

fn sse_reply(text: &str) -> String {
    let usage = serde_json::json!({"prompt_tokens": 50, "completion_tokens": 5, "prompt_tokens_details": {"cached_tokens": 40}});
    let chunks = [
        serde_json::json!({"choices":[{"index":0,"delta":{"role":"assistant","content":text}}]}),
        serde_json::json!({"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}),
        serde_json::json!({"choices":[],"usage":usage}),
    ];
    let mut body = String::new();
    for c in chunks {
        body.push_str(&format!("data: {c}\n\n"));
    }
    body.push_str("data: [DONE]\n\n");
    body
}

async fn fake_model() -> (String, Arc<std::sync::Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/v1", listener.local_addr().unwrap());
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let bodies = seen.clone();
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else { break };
            let bodies = bodies.clone();
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut tmp = [0u8; 8192];
                let body = loop {
                    let Ok(n) = stream.read(&mut tmp).await else { return };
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
                let reply = sse_reply("ok");
                let head = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                    reply.len()
                );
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
        let line = tokio::time::timeout(std::time::Duration::from_secs(20), self.lines.next_line())
            .await
            .expect("timed out waiting for frame")
            .unwrap()
            .unwrap();
        serde_json::from_str(&line).unwrap()
    }
    async fn call_result(&mut self, id: u64, call: Call) -> Result<Reply, omakai_proto::ErrorBody> {
        self.send(id, call).await;
        loop {
            match self.next().await {
                Frame::Result { id: got, result } if got == id => return Ok(result),
                Frame::Error { id: got, error } if got == id => return Err(error),
                _ => {}
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn skills_rpc_hot_reload_and_prompt_cache_isolation() {
    let home = tempfile::tempdir().unwrap();
    let (model_url, seen) = fake_model().await;
    // SAFETY: only test in this integration binary.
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

    // Seed one user skill and one bundled skill.
    let user_demo = home.path().join("config/skills/demo");
    std::fs::create_dir_all(&user_demo).unwrap();
    std::fs::write(user_demo.join("SKILL.md"), "---\nname: demo\ndescription: User demo skill.\n---\nDemo body.\n").unwrap();
    std::fs::write(user_demo.join("notes.txt"), "companion note").unwrap();

    let bundled = home.path().join("share/skills/shipped");
    std::fs::create_dir_all(&bundled).unwrap();
    std::fs::write(bundled.join("SKILL.md"), "---\nname: shipped\ndescription: Shipped bundled skill.\n---\nShipped body.\n").unwrap();

    // The skill of a feature that is off by default: neither the model nor `omakai skill list` offers it.
    let vault_skill = home.path().join("share/skills/vault");
    std::fs::create_dir_all(&vault_skill).unwrap();
    std::fs::write(vault_skill.join("SKILL.md"), "---\nname: vault\ndescription: Vault test skill.\n---\nVault body.\n").unwrap();

    let mut config = omakai_core::Config::default();
    assert!(!config.vault.enabled, "the vault is opt-in");
    config.model.provider = "endpoint".into();
    config.model.endpoint.base_url = model_url;
    config.agent.warm_up = false;
    config.approvals.notify = false;

    let built = omakaid::build(config.clone()).await.unwrap();
    let socket = omakai_proto::paths::socket();
    let daemon = built.daemon.clone();
    let serving = {
        let socket = socket.clone();
        tokio::spawn(async move { daemon.serve(&socket).await })
    };

    let mut client = Client::connect(&socket).await;

    // 1. SkillsList reports source and enabled state; SkillShow returns companion files and body.
    let Reply::Skills { skills, disabled } = client.call_result(1, Call::SkillsList).await.unwrap() else { panic!() };
    assert!(disabled.is_empty());
    assert_eq!(skills.len(), 2);
    assert_eq!((skills[0].name.as_str(), skills[0].enabled, skills[0].source.as_str()), ("demo", true, "user"));
    assert_eq!((skills[1].name.as_str(), skills[1].enabled, skills[1].source.as_str()), ("shipped", true, "bundled"));

    let Reply::Skill { skill } = client.call_result(2, Call::SkillShow { name: "demo".into() }).await.unwrap() else { panic!() };
    assert_eq!(skill.files, ["notes.txt"]);
    assert_eq!(skill.body, "Demo body.\n");

    // 2. Start session S1 while both skills are enabled.
    let Reply::Turn { session: s1, stopped: StopReason::Done, .. } = client
        .call_result(3, Call::Prompt(PromptParams { session: None, text: "first turn".into(), images: vec![], audio: vec![], cwd: None, space: None, audio_path: None, unattended: None, asking: None }))
        .await
        .unwrap()
    else {
        panic!()
    };

    // 3. Disable `shipped` via RPC and drop a brand-new `hot-skill` on disk WITHOUT calling Reload.
    let Reply::Skills { skills, disabled } =
        client.call_result(4, Call::SkillSetEnabled { name: "shipped".into(), enabled: false }).await.unwrap()
    else {
        panic!()
    };
    // An older client reads only `skills` and counts each entry as in use.
    assert_eq!(skills.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(), ["demo"]);
    assert_eq!(disabled.iter().map(|s| (s.name.as_str(), s.enabled)).collect::<Vec<_>>(), [("shipped", false)]);
    let persisted = omakai_core::Config::load().unwrap();
    assert_eq!(persisted.skills.disabled, ["shipped"]);

    let hot = home.path().join("config/skills/hot-skill");
    std::fs::create_dir_all(&hot).unwrap();
    std::fs::write(hot.join("SKILL.md"), "---\nname: hot-skill\ndescription: Added directly on disk.\n---\nHot body.\n").unwrap();

    // SkillsList sees `hot-skill` automatically.
    let Reply::Skills { skills, disabled } = client.call_result(5, Call::SkillsList).await.unwrap() else { panic!() };
    assert!(skills.iter().any(|s| s.name == "hot-skill" && s.enabled && s.source == "user"));
    assert!(skills.iter().all(|s| s.enabled), "a disabled skill is never in `skills`");
    assert_eq!(disabled.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(), ["shipped"]);

    // 4. Continue existing session S1: system prompt MUST stay byte-identical (prompt cache untouched).
    let Reply::Turn { stopped: StopReason::Done, .. } = client
        .call_result(6, Call::Prompt(PromptParams { session: Some(s1), text: "second turn".into(), images: vec![], audio: vec![], cwd: None, space: None, audio_path: None, unattended: None, asking: None }))
        .await
        .unwrap()
    else {
        panic!()
    };

    // 5. Start new session S2: picks up `hot-skill` automatically and omits disabled `shipped`.
    let Reply::Turn { stopped: StopReason::Done, .. } = client
        .call_result(7, Call::Prompt(PromptParams { session: None, text: "new chat".into(), images: vec![], audio: vec![], cwd: None, space: None, audio_path: None, unattended: None, asking: None }))
        .await
        .unwrap()
    else {
        panic!()
    };

    let bodies = seen.lock().unwrap().clone();
    assert_eq!(bodies.len(), 3);
    let r1: serde_json::Value = serde_json::from_str(&bodies[0]).unwrap();
    let r2: serde_json::Value = serde_json::from_str(&bodies[1]).unwrap();
    let r3: serde_json::Value = serde_json::from_str(&bodies[2]).unwrap();
    assert_eq!(r1["messages"][0]["content"], r2["messages"][0]["content"], "existing session prompt cache must stay byte-identical");
    let sys1 = r1["messages"][0]["content"].as_str().unwrap();
    let sys3 = r3["messages"][0]["content"].as_str().unwrap();
    assert!(sys1.contains("shipped: Shipped bundled skill.") && !sys1.contains("hot-skill"));
    assert!(!sys1.contains("vault") && !sys3.contains("vault"), "a disabled vault adds nothing to the prompt");
    assert!(!sys3.contains("shipped: Shipped bundled skill."), "disabled skill must be omitted from new session");
    assert!(sys3.contains("hot-skill: Added directly on disk."), "hot-reloaded skill must appear in new session");

    // 6. Install a skill via RPC and verify remove refuses bundled but removes user skills.
    let src = home.path().join("incoming.md");
    std::fs::write(&src, "---\nname: installed-one\ndescription: Installed over RPC.\n---\nInstalled body.\n").unwrap();
    let Reply::Skill { skill } = client
        .call_result(8, Call::SkillInstall(SkillInstallParams { source: src.display().to_string(), name: None, force: false }))
        .await
        .unwrap()
    else {
        panic!()
    };
    assert_eq!(skill.info.name, "installed-one");

    let err = client.call_result(9, Call::SkillRemove { name: "shipped".into() }).await.unwrap_err();
    assert!(err.message.contains("omakai skill disable shipped"), "{}", err.message);

    let Reply::Skills { skills, disabled } =
        client.call_result(10, Call::SkillRemove { name: "installed-one".into() }).await.unwrap()
    else {
        panic!()
    };
    assert!(!skills.iter().chain(&disabled).any(|s| s.name == "installed-one"));

    assert_eq!(client.call_result(11, Call::Shutdown).await.unwrap(), Reply::Ok);
    serving.await.unwrap().unwrap();

    // 7. With `[vault] enabled = true` the same skill is offered, to the model and in the list.
    config.vault.enabled = true;
    let built = omakaid::build(config).await.unwrap();
    let daemon = built.daemon.clone();
    let serving = {
        let socket = socket.clone();
        tokio::spawn(async move { daemon.serve(&socket).await })
    };
    let mut client = Client::connect(&socket).await;
    let Reply::Skills { skills, .. } = client.call_result(1, Call::SkillsList).await.unwrap() else { panic!() };
    assert!(skills.iter().any(|s| s.name == "vault" && s.enabled && s.source == "bundled"), "{skills:?}");
    let Reply::Turn { stopped: StopReason::Done, .. } = client
        .call_result(2, Call::Prompt(PromptParams { session: None, text: "with the vault".into(), images: vec![], audio: vec![], cwd: None, space: None, audio_path: None, unattended: None, asking: None }))
        .await
        .unwrap()
    else {
        panic!()
    };
    let bodies = seen.lock().unwrap().clone();
    let last: serde_json::Value = serde_json::from_str(bodies.last().unwrap()).unwrap();
    assert!(last["messages"][0]["content"].as_str().unwrap().contains("vault: Vault test skill."), "an enabled vault offers its skill");
    assert_eq!(client.call_result(3, Call::Shutdown).await.unwrap(), Reply::Ok);
    serving.await.unwrap().unwrap();
}
