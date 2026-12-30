//! Regression test proving background `Agent::prime` never stalls `model_slot` when primary leg 0
//! accepts TCP and hangs without sending any SSE token.

use async_trait::async_trait;
use omakai_agent::{Agent, AgentDeps, Store};
use omakai_core::proto::{ActiveModel, Approval, Decision, PromptParams, RecipeInfo, Reply};
use omakai_core::{
    Approver, CancellationToken, Config, ModelClient, ModelManager, SkillMeta, SkillSource, SwitchProgress,
};
use omakai_model::{FallbackClient, FallbackLeg, OpenAiClient, RetryPolicy};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::mpsc;

struct StaticManager {
    client: Arc<dyn ModelClient>,
}

#[async_trait]
impl ModelManager for StaticManager {
    async fn list(&self) -> anyhow::Result<Vec<RecipeInfo>> {
        Ok(vec![])
    }
    async fn active(&self) -> Option<ActiveModel> {
        Some(ActiveModel {
            recipe: "local-primary".into(),
            model: "local-m".into(),
            context_tokens: 32768,
            location: "local".into(),
        })
    }
    async fn client(&self) -> anyhow::Result<Arc<dyn ModelClient>> {
        Ok(self.client.clone())
    }
    async fn use_recipe(&self, _: &str, _: mpsc::Sender<SwitchProgress>) -> anyhow::Result<ActiveModel> {
        anyhow::bail!("unused")
    }
    async fn stop(&self) -> anyhow::Result<()> {
        Ok(())
    }
    async fn add(&self, _: &str) -> anyhow::Result<()> {
        Ok(())
    }
}

struct EmptySkills;

impl SkillSource for EmptySkills {
    fn index(&self) -> Vec<SkillMeta> {
        vec![]
    }
    fn load(&self, _: &str) -> anyhow::Result<String> {
        anyhow::bail!("none")
    }
    fn reload(&self) -> anyhow::Result<()> {
        Ok(())
    }
}

struct DenyApprover;

#[async_trait]
impl Approver for DenyApprover {
    async fn request(&self, _: Approval) -> Decision {
        Decision::Deny
    }
}

async fn spawn_hanging_primary() -> (String, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/v1", listener.local_addr().unwrap());
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_bg = hits.clone();
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let hits_conn = hits_bg.clone();
            tokio::spawn(async move {
                let mut tmp = [0u8; 4096];
                let mut buf = Vec::new();
                while let Ok(n) = sock.read(&mut tmp).await {
                    if n == 0 {
                        return;
                    }
                    buf.extend_from_slice(&tmp[..n]);
                    if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                        break;
                    }
                }
                hits_conn.fetch_add(1, Ordering::SeqCst);
                let _ = sock
                    .write_all(b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n\r\n: keep-alive\n\n")
                    .await;
                // Hold the TCP stream open forever without emitting any token delta.
                tokio::time::sleep(Duration::from_secs(3600)).await;
            });
        }
    });
    (url, hits)
}

async fn spawn_working_fallback() -> (String, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/v1", listener.local_addr().unwrap());
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_bg = hits.clone();
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let hits_conn = hits_bg.clone();
            tokio::spawn(async move {
                let mut tmp = [0u8; 4096];
                let mut buf = Vec::new();
                let (head_end, content_len) = loop {
                    let Ok(n) = sock.read(&mut tmp).await else { return };
                    if n == 0 {
                        return;
                    }
                    buf.extend_from_slice(&tmp[..n]);
                    if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        let head = String::from_utf8_lossy(&buf[..pos]).to_ascii_lowercase();
                        let len = head
                            .lines()
                            .find_map(|l| l.strip_prefix("content-length:"))
                            .and_then(|v| v.trim().parse::<usize>().ok())
                            .unwrap_or(0);
                        break (pos + 4, len);
                    }
                };
                while buf.len() < head_end + content_len {
                    let Ok(n) = sock.read(&mut tmp).await else { return };
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&tmp[..n]);
                }
                let turn_n = hits_conn.fetch_add(1, Ordering::SeqCst) + 1;
                let text = format!("fallback-turn-{turn_n}");
                let body = format!(
                    "data: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
                    serde_json::json!({"choices":[{"index":0,"delta":{"content":text},"finish_reason":null}]}),
                    serde_json::json!({"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]})
                );
                let head = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                    body.len()
                );
                let _ = sock.write_all(head.as_bytes()).await;
                let _ = sock.write_all(body.as_bytes()).await;
            });
        }
    });
    (url, hits)
}

fn no_retry() -> RetryPolicy {
    RetryPolicy {
        max_retries: 0,
        initial_backoff: Duration::ZERO,
        max_backoff: Duration::ZERO,
        total_budget: Duration::ZERO,
    }
}

fn prompt_params(session: Option<String>, text: &str) -> PromptParams {
    PromptParams {
        session,
        text: text.into(),
        images: vec![],
        audio: vec![],
        audio_path: None,
        cwd: None,
        space: None,
        unattended: None,
        asking: None,
    }
}

#[tokio::test]
async fn stalled_primary_failover_then_prime_then_turn_two_succeeds_without_hanging() {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(Store::open(&dir.path().join("omakai.db")).unwrap());
    let (primary_url, primary_hits) = spawn_hanging_primary().await;
    let (fallback_url, fallback_hits) = spawn_working_fallback().await;

    let chain = Arc::new(
        FallbackClient::new(vec![
            FallbackLeg {
                name: "local-primary".into(),
                context_tokens: 32768,
                is_local: true,
                client: OpenAiClient::new(&primary_url, None, "local-m")
                    .with_retry_policy(no_retry())
                    .with_first_token_timeout(Duration::from_millis(80)),
            },
            FallbackLeg {
                name: "backup".into(),
                context_tokens: 131072,
                is_local: false,
                client: OpenAiClient::new(&fallback_url, Some("sk-fb".into()), "fb-m")
                    .with_retry_policy(no_retry())
                    .with_first_token_timeout(Duration::from_secs(5)),
            },
        ])
        .with_failure_threshold(3),
    );

    let agent = Arc::new(Agent::new(AgentDeps {
        config: Config::default(),
        store,
        models: Arc::new(StaticManager { client: chain }),
        core_tools: vec![],
        deferred: vec![],
        skills: Arc::new(EmptySkills),
        approver: Arc::new(DenyApprover),
        hints: None,
        context: Arc::new(|| Box::pin(async { "date: today".to_string() })),
        space_context: None,
    }));

    // 1. Leg 0 accepts TCP and stalls without sending tokens -> Turn 1 fails over to leg 1 and succeeds.
    let (tx1, _rx1) = mpsc::channel(64);
    let reply1 = tokio::time::timeout(
        Duration::from_secs(3),
        agent.run_turn(prompt_params(None, "hello"), tx1, CancellationToken::new()),
    )
    .await
    .expect("turn 1 must fail over cleanly")
    .unwrap();
    let (session, text1) = match reply1 {
        Reply::Turn { session, text, .. } => (session, text),
        other => panic!("expected Reply::Turn, got {other:?}"),
    };
    assert_eq!(text1, "fallback-turn-1");
    assert_eq!(primary_hits.load(Ordering::SeqCst), 1);
    assert_eq!(fallback_hits.load(Ordering::SeqCst), 1);

    // 2. Post-turn `agent.prime(...)` runs: leg 0 is degraded (`consecutive_failures == 1`,
    // `last_served_leg == Some(1)`), so `prime` skips degraded leg 0 immediately with 0 TCP calls!
    tokio::time::timeout(
        Duration::from_millis(500),
        agent.prime(Some(&session), Duration::ZERO),
    )
    .await
    .expect("post-turn prime must never hang on degraded leg 0")
    .unwrap();
    assert_eq!(primary_hits.load(Ordering::SeqCst), 1, "prime must not dial degraded leg 0");
    assert_eq!(fallback_hits.load(Ordering::SeqCst), 1, "prime must not dial fallback leg 1");

    // 3. Turn 2 runs immediately and succeeds on leg 1 without hanging!
    let (tx2, _rx2) = mpsc::channel(64);
    let reply2 = tokio::time::timeout(
        Duration::from_secs(3),
        agent.run_turn(prompt_params(Some(session), "follow up"), tx2, CancellationToken::new()),
    )
    .await
    .expect("turn 2 must not be blocked by prime")
    .unwrap();
    match reply2 {
        Reply::Turn { text, .. } => assert_eq!(text, "fallback-turn-2"),
        other => panic!("expected Reply::Turn, got {other:?}"),
    }
    assert_eq!(fallback_hits.load(Ordering::SeqCst), 2);
}
