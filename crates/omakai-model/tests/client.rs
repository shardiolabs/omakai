mod common;

use common::{Resp, Step, serve, text_chunk};
use omakai_core::{CancellationToken, ChatRequest, Message, ModelClient, ModelEvent, ToolCall, ToolSpec};
use omakai_model::{FallbackClient, FallbackLeg, OpenAiClient, RetryPolicy};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

fn request() -> ChatRequest {
    ChatRequest {
        messages: vec![Message::system("be brief"), Message::user("hi")],
        tools: vec![ToolSpec {
            name: "shell".into(),
            description: "Run a command".into(),
            parameters: serde_json::json!({"type":"object","properties":{"command":{"type":"string"}},"required":["command"]}),
        }],
        max_tokens: Some(64),
        temperature: None,
        reasoning_effort: None,
        session_key: None,
        prime_only: false,
    }
}

async fn run(url: &str, req: ChatRequest) -> (anyhow::Result<omakai_core::ChatOutcome>, Vec<ModelEvent>) {
    let client = OpenAiClient::new(url, None, "test-model");
    let (tx, mut rx) = mpsc::channel(256);
    let out = client.chat(req, tx, CancellationToken::new()).await;
    let mut events = vec![];
    while let Ok(e) = rx.try_recv() {
        events.push(e);
    }
    (out, events)
}

const STOP: &str = "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n";
const DONE: &str = "data: [DONE]\n\n";

#[tokio::test]
async fn text_only_stream() {
    let role = "data: {\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":null}}]}\n\n";
    let reasoning = "data: {\"choices\":[{\"index\":0,\"delta\":{\"reasoning_content\":\"hmm\"}}]}\n\n";
    let null_reasoning_content =
        "data: {\"choices\":[{\"index\":0,\"delta\":{\"reasoning_content\":null,\"reasoning\":\"!\"}}]}\n\n";
    let fake = serve(vec![Resp::sse(&[
        role,
        reasoning,
        null_reasoning_content,
        &text_chunk("Hel"),
        &text_chunk("lo ✓"),
        STOP,
        DONE,
    ])])
    .await;
    let (out, events) = run(&fake.url, request()).await;
    let out = out.unwrap();
    assert_eq!(out.message, Message::assistant("Hello ✓", vec![]));
    assert_eq!(out.finish_reason, "stop");
    assert!(out.usage.ttft_ms.is_some());
    assert_eq!(
        events,
        vec![
            ModelEvent::ReasoningDelta("hmm".into()),
            ModelEvent::ReasoningDelta("!".into()),
            ModelEvent::TextDelta("Hel".into()),
            ModelEvent::TextDelta("lo ✓".into()),
        ]
    );
}

#[tokio::test]
async fn sse_lines_split_at_arbitrary_bytes() {
    // The server may cut a line, even a multi-byte character, anywhere.
    let whole = format!("{}{}{STOP}{DONE}", text_chunk("naïve ✓"), text_chunk(" done")).replace("\n\n", "\r\n\r\n");
    let bytes = whole.as_bytes();
    let cut = whole.find('✓').unwrap() + 1; // inside the 3-byte character
    let fake = serve(vec![Resp {
        status: 200,
        content_type: "text/event-stream",
        headers: vec![],
        steps: vec![Step::Bytes(bytes[..cut].to_vec()), Step::Bytes(bytes[cut..].to_vec())],
        drop_before_headers: false,
    }])
    .await;
    let (out, _) = run(&fake.url, request()).await;
    assert_eq!(out.unwrap().message.content, "naïve ✓ done");
}

#[tokio::test]
async fn one_tool_call_split_across_chunks() {
    let chunks = [
        r#"data: {"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call_abc","type":"function","function":{"name":"shell","arguments":""}}]}}]}"#,
        r#"data: {"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"arguments":"{\"comm"}}]}}]}"#,
        r#"data: {"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"arguments":"and\":  \"ls -la\" }"}}]}}]}"#,
        r#"data: {"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}"#,
        "data: [DONE]",
    ]
    .map(|c| format!("{c}\n\n"));
    let refs: Vec<&str> = chunks.iter().map(String::as_str).collect();
    let fake = serve(vec![Resp::sse(&refs)]).await;
    let (out, events) = run(&fake.url, request()).await;
    let out = out.unwrap();
    assert!(events.is_empty());
    assert_eq!(out.finish_reason, "tool_calls");
    // Arguments are the exact text received, odd spacing included.
    assert_eq!(
        out.message.tool_calls,
        vec![ToolCall { id: "call_abc".into(), name: "shell".into(), arguments: "{\"command\":  \"ls -la\" }".into() }]
    );
    assert_eq!(out.message.content, "");
}

#[tokio::test]
async fn two_tool_calls_accumulate_by_index() {
    let chunks = [
        r#"data: {"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"a","function":{"name":"shell","arguments":"{\"command\":"}}]}}]}"#,
        r#"data: {"choices":[{"index":0,"delta":{"tool_calls":[{"index":1,"id":"b","function":{"name":"hyprctl","arguments":"{\"args\":"}}]}}]}"#,
        r#"data: {"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"arguments":"\"ls\"}"}},{"index":1,"function":{"arguments":"\"clients\"}"}}]}}]}"#,
        r#"data: {"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}"#,
        "data: [DONE]",
    ]
    .map(|c| format!("{c}\n\n"));
    let refs: Vec<&str> = chunks.iter().map(String::as_str).collect();
    let fake = serve(vec![Resp::sse(&refs)]).await;
    let (out, _) = run(&fake.url, request()).await;
    assert_eq!(
        out.unwrap().message.tool_calls,
        vec![
            ToolCall { id: "a".into(), name: "shell".into(), arguments: "{\"command\":\"ls\"}".into() },
            ToolCall { id: "b".into(), name: "hyprctl".into(), arguments: "{\"args\":\"clients\"}".into() },
        ]
    );
}

#[tokio::test]
async fn usage_in_the_last_chunk() {
    let usage = "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":3200,\"completion_tokens\":17,\"total_tokens\":3217,\"prompt_tokens_details\":{\"cached_tokens\":3150}}}\n\n";
    let fake = serve(vec![Resp::sse(&[&text_chunk("ok"), STOP, usage, DONE])]).await;
    let (out, _) = run(&fake.url, request()).await;
    let u = out.unwrap().usage;
    assert_eq!((u.prompt_tokens, u.cached_tokens, u.completion_tokens), (3200, 3150, 17));
}

#[tokio::test]
async fn llamacpp_timings_give_cached_tokens() {
    // Usage without cache details: fall back to timings.cache_n.
    let last = "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":3200,\"completion_tokens\":9},\"timings\":{\"cache_n\":3132,\"prompt_n\":68,\"predicted_n\":9}}\n\n";
    let fake = serve(vec![Resp::sse(&[&text_chunk("ok"), last, DONE])]).await;
    let (out, _) = run(&fake.url, request()).await;
    let u = out.unwrap().usage;
    assert_eq!((u.prompt_tokens, u.cached_tokens, u.completion_tokens), (3200, 3132, 9));

    // No usage object at all: timings alone.
    let last = "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}],\"timings\":{\"cache_n\":100,\"prompt_n\":20,\"predicted_n\":5}}\n\n";
    let fake = serve(vec![Resp::sse(&[&text_chunk("ok"), last, DONE])]).await;
    let (out, _) = run(&fake.url, request()).await;
    let u = out.unwrap().usage;
    assert_eq!((u.prompt_tokens, u.cached_tokens, u.completion_tokens), (120, 100, 5));
}

#[tokio::test]
async fn http_400_returns_status_and_server_message() {
    let fake = serve(vec![Resp::json(400, r#"{"error":{"message":"unsupported field: cache_prompt","type":"invalid_request_error"}}"#)]).await;
    let (out, _) = run(&fake.url, request()).await;
    let err = format!("{:#}", out.unwrap_err());
    assert!(err.contains("400"), "{err}");
    assert!(err.contains("unsupported field: cache_prompt"), "{err}");
}

#[tokio::test]
async fn a_refused_thinking_level_is_replaced_by_the_nearest_supported_one() {
    let refusal = "data: {\"error\":{\"message\":\"reasoning_effort \\\"minimal\\\" is not supported by the chat template, supported levels: low, high, xhigh\"}}\n\n";
    let fake = serve(vec![Resp::sse(&[refusal]), Resp::sse(&[&text_chunk("ok"), STOP, DONE]), Resp::sse(&[&text_chunk("again"), STOP, DONE])]).await;
    let client = OpenAiClient::new(&fake.url, None, "test-model");
    let ask = || ChatRequest { reasoning_effort: Some("minimal".into()), ..request() };
    let (tx, _rx) = mpsc::channel(256);
    let out = client.chat(ask(), tx.clone(), CancellationToken::new()).await.unwrap();
    assert_eq!(out.message.content, "ok", "the call is repeated with a level the model takes");
    client.chat(ask(), tx, CancellationToken::new()).await.unwrap();

    let sent: Vec<String> = fake.requests.lock().unwrap().iter().map(|b| serde_json::from_str::<serde_json::Value>(b).unwrap()["reasoning_effort"].as_str().unwrap().to_string()).collect();
    assert_eq!(sent, ["minimal", "low", "low"], "and later calls use it at once, so the prompt the model has read stays the same");
}

#[test]
fn the_nearest_thinking_level_is_the_next_one_up() {
    use omakai_model::nearest_effort;
    let e = "reasoning_effort \"minimal\" is not supported by the chat template, supported levels: low, high, xhigh";
    assert_eq!(nearest_effort(e, "minimal").as_deref(), Some("low"));
    assert_eq!(nearest_effort(e, "medium").as_deref(), Some("high"));
    assert_eq!(nearest_effort(e, "max").as_deref(), Some("xhigh"), "nothing higher: the highest there is");
    assert_eq!(nearest_effort(e, "low"), None, "already supported: the error is about something else");
    assert_eq!(nearest_effort("the model endpoint returned HTTP 500: out of memory", "minimal"), None);
    assert_eq!(nearest_effort("reasoning_effort is not supported", "minimal"), None, "no levels named: nothing to pick");
}

#[tokio::test]
async fn stream_that_ends_early_is_an_error() {
    let fake = serve(vec![Resp::sse(&[&text_chunk("half")])]).await;
    let (out, _) = run(&fake.url, request()).await;
    assert!(format!("{:#}", out.unwrap_err()).contains("ended"));
}

#[tokio::test]
async fn unreachable_endpoint_says_what_to_do() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/v1", listener.local_addr().unwrap());
    drop(listener);
    let started = Instant::now();
    let (out, _) = run(&url, request()).await;
    let err = format!("{:#}", out.unwrap_err());
    assert!(err.contains("cannot reach") && err.contains("omakai model"), "{err}");
    assert!(started.elapsed() < Duration::from_millis(400), "ConnectionRefused must fail fast without retrying, elapsed={:?}", started.elapsed());
}

#[tokio::test]
async fn cancel_aborts_mid_stream() {
    let fake = serve(vec![Resp {
        status: 200,
        content_type: "text/event-stream",
        headers: vec![],
        steps: vec![Step::Send(text_chunk("first")), Step::Hang],
        drop_before_headers: false,
    }])
    .await;
    let client = OpenAiClient::new(&fake.url, None, "m");
    let (tx, mut rx) = mpsc::channel(16);
    let cancel = CancellationToken::new();
    let c2 = cancel.clone();
    let task = tokio::spawn(async move { client.chat(request(), tx, c2).await });
    assert_eq!(rx.recv().await, Some(ModelEvent::TextDelta("first".into())));
    let t = Instant::now();
    cancel.cancel();
    let out = tokio::time::timeout(Duration::from_secs(5), task).await.expect("chat did not stop").unwrap();
    assert!(format!("{:#}", out.unwrap_err()).contains("cancelled"));
    assert!(t.elapsed() < Duration::from_secs(2));
}

#[tokio::test]
async fn request_body_is_fixed_and_has_no_rejected_fields() {
    let fake = serve(vec![Resp::sse(&[&text_chunk("ok"), STOP, DONE])]).await;
    let mut req = request();
    req.messages.push(Message::assistant("", vec![ToolCall { id: "c1".into(), name: "shell".into(), arguments: "{\"command\": \"ls\"}".into() }]));
    req.messages.push(Message::tool_result("c1", "a\nb"));
    req.temperature = Some(0.5);
    let client = OpenAiClient::new(&format!("{}/", fake.url), Some("sekret".into()), "test-model");
    let (tx, _rx) = mpsc::channel(16);
    client.chat(req.clone(), tx, CancellationToken::new()).await.unwrap();

    let body = fake.requests.lock().unwrap()[0].clone();
    assert_eq!(
        body,
        concat!(
            r#"{"model":"test-model","messages":["#,
            r#"{"role":"system","content":"be brief"},"#,
            r#"{"role":"user","content":"hi"},"#,
            r#"{"role":"assistant","content":"","tool_calls":[{"id":"c1","type":"function","function":{"name":"shell","arguments":"{\"command\": \"ls\"}"}}]},"#,
            r#"{"role":"tool","tool_call_id":"c1","content":"a\nb"}],"#,
            r#""tools":[{"type":"function","function":{"name":"shell","description":"Run a command","parameters":{"type":"object","properties":{"command":{"type":"string"}},"required":["command"]}}}],"#,
            r#""stream":true,"stream_options":{"include_usage":true},"max_tokens":64,"temperature":0.5}"#
        )
    );
    for banned in ["cache_prompt", "id_slot", "slot_id", "n_probs"] {
        assert!(!body.contains(banned));
    }
    let head = fake.headers.lock().unwrap()[0].clone();
    assert!(head.starts_with("post /v1/chat/completions "), "{head}");
    assert!(head.contains("authorization: bearer sekret"));

    // Same request, same bytes; a longer history keeps the old bytes as a prefix.
    assert_eq!(client.request_body(&req), body);
    let prefix_end = body.find("],\"tools\"").unwrap();
    let mut longer = req.clone();
    longer.messages.push(Message::user("more"));
    assert!(client.request_body(&longer).starts_with(&body[..prefix_end]));
}

#[tokio::test]
async fn no_tools_omits_the_tools_field() {
    let client = OpenAiClient::new("http://127.0.0.1:1/v1", None, "m");
    let body = client.request_body(&ChatRequest {
        messages: vec![Message::user("x")],
        ..Default::default()
    });
    assert_eq!(body, r#"{"model":"m","messages":[{"role":"user","content":"x"}],"stream":true,"stream_options":{"include_usage":true}}"#);
}

#[tokio::test]
async fn multimodal_user_message_serializes_openai_image_url_parts() {
    let client = OpenAiClient::new("http://127.0.0.1:1/v1", None, "vision-model");
    let img = omakai_core::ImagePart { mime: "image/png".into(), data_base64: "iVBORw0=".into() };
    let body = client.request_body(&ChatRequest {
        messages: vec![Message::system("be brief"), Message::user_with_images("what is this?", vec![img])],
        ..Default::default()
    });
    let parsed: serde_json::Value = serde_json::from_str(&body).unwrap();
    // System message remains a plain string; multimodal user message uses OpenAI parts array.
    assert_eq!(parsed["messages"][0]["content"], "be brief");
    assert_eq!(
        parsed["messages"][1]["content"],
        serde_json::json!([
            { "type": "text", "text": "what is this?" },
            { "type": "image_url", "image_url": { "url": "data:image/png;base64,iVBORw0=" } }
        ])
    );

    // A non-vision model rejecting an image request with HTTP 400 gets a plain vision hint.
    let fake = serve(vec![Resp {
        status: 400,
        content_type: "application/json",
        headers: vec![],
        steps: vec![Step::Send(r#"{"error":{"message":"image input is not supported"}}"#.into())],
        drop_before_headers: false,
    }])
    .await;
    let img = omakai_core::ImagePart { mime: "image/png".into(), data_base64: "iVBORw0=".into() };
    let req = ChatRequest {
        messages: vec![Message::user_with_images("describe", vec![img])],
        max_tokens: Some(32),
        ..Default::default()
    };
    let (res, _) = run(&fake.url, req).await;
    let err = format!("{:#}", res.unwrap_err());
    assert!(err.contains("vision-capable model") && err.contains("omakai model list"), "{err}");
}

#[tokio::test]
async fn multimodal_user_audio_and_combined_media_serialize_and_tts_wraps_pcm16() {
    let client = OpenAiClient::new("http://127.0.0.1:1/v1", None, "fish-realtime1-mini-thinker");
    let img = omakai_core::ImagePart { mime: "image/png".into(), data_base64: "iVBORw0=".into() };
    let clip = omakai_core::AudioPart { format: "wav".into(), data_base64: "UklGRg==".into() };
    let body = client.request_body(&ChatRequest {
        messages: vec![
            Message::system("be brief"),
            Message::user_with_audio("listen", vec![clip.clone()]),
            Message::user_with_media("both", vec![img], vec![clip]),
        ],
        ..Default::default()
    });
    let parsed: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(parsed["messages"][0]["content"], "be brief");
    assert_eq!(
        parsed["messages"][1]["content"],
        serde_json::json!([
            { "type": "text", "text": "listen" },
            { "type": "input_audio", "input_audio": { "data": "UklGRg==", "format": "wav" } }
        ])
    );
    assert_eq!(
        parsed["messages"][2]["content"],
        serde_json::json!([
            { "type": "text", "text": "both" },
            { "type": "image_url", "image_url": { "url": "data:image/png;base64,iVBORw0=" } },
            { "type": "input_audio", "input_audio": { "data": "UklGRg==", "format": "wav" } }
        ])
    );

    // Non-audio model returning HTTP 400 gets a Fish Audio hint.
    let fake_err = serve(vec![Resp {
        status: 400,
        content_type: "application/json",
        headers: vec![],
        steps: vec![Step::Send(r#"{"error":{"message":"input_audio is not supported"}}"#.into())],
        drop_before_headers: false,
    }])
    .await;
    let clip = omakai_core::AudioPart { format: "wav".into(), data_base64: "UklGRg==".into() };
    let req = ChatRequest {
        messages: vec![Message::user_with_audio("listen", vec![clip])],
        max_tokens: Some(32),
        ..Default::default()
    };
    let (res, _) = run(&fake_err.url, req).await;
    let err = format!("{:#}", res.unwrap_err());
    assert!(err.contains("input_audio") && err.contains("omakai model browse --match fish"), "{err}");

    // TtsClient sends stream_format="audio" and wraps raw PCM16 from Fish Audio S2-Pro as WAV.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let seen = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
    let seen_srv = seen.clone();
    let srv = tokio::spawn(async move {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut buf = vec![0u8; 4096];
        let n = stream.read(&mut buf).await.unwrap();
        *seen_srv.lock().unwrap() = String::from_utf8_lossy(&buf[..n]).into_owned();
        let pcm = [0u8; 16];
        let head = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: audio/pcm\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            pcm.len()
        );
        stream.write_all(head.as_bytes()).await.unwrap();
        stream.write_all(&pcm).await.unwrap();
    });

    let cfg = omakai_core::config::TtsConfig {
        enabled: true,
        base_url: format!("http://{addr}/v1"),
        model: "fishaudio/s2-pro".into(),
        ..Default::default()
    };
    let tts = omakai_model::TtsClient::from_config_async(&cfg).await.unwrap().unwrap();
    let wav = tts.synthesize_wav("Hello from Fish Audio.").await.unwrap();
    let _ = srv.await;

    assert_eq!(omakai_core::audio::detect_audio_format(&wav), Some("wav"));
    assert_eq!(wav.len(), 44 + 16);
    let sent = seen.lock().unwrap();
    assert!(sent.contains("/v1/audio/speech"), "{sent}");
    assert!(sent.contains("\"stream_format\":\"audio\""), "{sent}");
    assert!(sent.contains("\"model\":\"fishaudio/s2-pro\""), "{sent}");
}

fn fast_retry() -> RetryPolicy {
    RetryPolicy {
        max_retries: 3,
        initial_backoff: Duration::from_millis(5),
        max_backoff: Duration::from_millis(20),
        total_budget: Duration::from_millis(500),
    }
}

async fn run_with_client(client: &OpenAiClient, req: ChatRequest, cancel: CancellationToken) -> (anyhow::Result<omakai_core::ChatOutcome>, Vec<ModelEvent>) {
    let (tx, mut rx) = mpsc::channel(256);
    let out = client.chat(req, tx, cancel).await;
    let mut events = vec![];
    while let Ok(e) = rx.try_recv() {
        events.push(e);
    }
    (out, events)
}

#[tokio::test]
async fn http_429_with_retry_after_succeeds_and_preserves_request_bytes() {
    // Retry-After: 5 exceeds the 60 ms test budget, so it overrides the 5 ms initial backoff
    // and is capped to the remaining retry window.
    let fake = serve(vec![
        Resp::json(429, r#"{"error":{"message":"rate limited"}}"#).with_header("Retry-After", "5"),
        Resp::sse(&[&text_chunk("recovered"), STOP, DONE]),
    ])
    .await;
    let policy = RetryPolicy {
        max_retries: 3,
        initial_backoff: Duration::from_millis(5),
        max_backoff: Duration::from_millis(20),
        total_budget: Duration::from_millis(60),
    };
    let client = OpenAiClient::new(&fake.url, None, "test-model").with_retry_policy(policy);
    let started = Instant::now();
    let (out, events) = run_with_client(&client, request(), CancellationToken::new()).await;
    let elapsed = started.elapsed();

    assert_eq!(out.unwrap().message.content, "recovered");
    assert_eq!(events, vec![ModelEvent::TextDelta("recovered".into())]);
    assert!(elapsed >= Duration::from_millis(45), "expected Retry-After to override 5ms initial backoff, elapsed={elapsed:?}");
    assert!(elapsed < Duration::from_millis(500), "expected Retry-After to be capped to remaining budget, elapsed={elapsed:?}");

    let reqs = fake.requests.lock().unwrap().clone();
    assert_eq!(reqs.len(), 2);
    assert_eq!(reqs[0], reqs[1], "retry must transmit byte-identical request JSON");

    // Numeric Retry-After: 0 retries immediately even when exponential backoff is long.
    let fake_zero = serve(vec![
        Resp::json(429, r#"{"error":{"message":"try again now"}}"#).with_header("Retry-After", "0"),
        Resp::sse(&[&text_chunk("instant"), STOP, DONE]),
    ])
    .await;
    let slow_backoff = RetryPolicy {
        max_retries: 2,
        initial_backoff: Duration::from_secs(10),
        max_backoff: Duration::from_secs(10),
        total_budget: Duration::from_secs(15),
    };
    let client = OpenAiClient::new(&fake_zero.url, None, "test-model").with_retry_policy(slow_backoff);
    let started = Instant::now();
    let (out, _) = run_with_client(&client, request(), CancellationToken::new()).await;
    assert_eq!(out.unwrap().message.content, "instant");
    assert!(started.elapsed() < Duration::from_millis(500), "Retry-After: 0 must not wait 10s backoff");
    assert_eq!(fake_zero.requests.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn http_503_and_other_transient_statuses_recover_on_retry() {
    let fake = serve(vec![
        Resp::json(503, r#"{"error":{"message":"Loading model"}}"#),
        Resp::json(503, r#"{"error":{"message":"Loading model"}}"#),
        Resp::sse(&[&text_chunk("ready"), STOP, DONE]),
    ])
    .await;
    let client = OpenAiClient::new(&fake.url, None, "test-model").with_retry_policy(fast_retry());
    let (out, _) = run_with_client(&client, request(), CancellationToken::new()).await;
    assert_eq!(out.unwrap().message.content, "ready");
    let reqs = fake.requests.lock().unwrap().clone();
    assert_eq!(reqs.len(), 3);
    assert_eq!(reqs[0], reqs[1]);
    assert_eq!(reqs[1], reqs[2]);

    for status in [408, 502, 504] {
        let fake = serve(vec![
            Resp::json(status, r#"{"error":{"message":"transient blip"}}"#),
            Resp::sse(&[&text_chunk("ok"), STOP, DONE]),
        ])
        .await;
        let client = OpenAiClient::new(&fake.url, None, "test-model").with_retry_policy(fast_retry());
        let (out, _) = run_with_client(&client, request(), CancellationToken::new()).await;
        assert_eq!(out.unwrap().message.content, "ok", "status {status} should recover");
        assert_eq!(fake.requests.lock().unwrap().len(), 2, "status {status} should retry once");
    }

    // Exhausting max_retries returns the last transient error.
    let fake = serve(vec![Resp::json(503, r#"{"error":{"message":"still loading"}}"#)]).await;
    let client = OpenAiClient::new(&fake.url, None, "test-model").with_retry_policy(RetryPolicy {
        max_retries: 2,
        initial_backoff: Duration::from_millis(5),
        max_backoff: Duration::from_millis(10),
        total_budget: Duration::from_secs(1),
    });
    let (out, _) = run_with_client(&client, request(), CancellationToken::new()).await;
    let err = format!("{:#}", out.unwrap_err());
    assert!(err.contains("503") && err.contains("still loading"), "{err}");
    assert_eq!(fake.requests.lock().unwrap().len(), 3, "1 initial + 2 retries");
}

#[tokio::test]
async fn pre_response_connection_drop_recovers_on_retry() {
    let fake = serve(vec![Resp::drop_connection(), Resp::sse(&[&text_chunk("back"), STOP, DONE])]).await;
    let client = OpenAiClient::new(&fake.url, None, "test-model").with_retry_policy(fast_retry());
    let (out, _) = run_with_client(&client, request(), CancellationToken::new()).await;
    assert_eq!(out.unwrap().message.content, "back");
    let reqs = fake.requests.lock().unwrap();
    assert_eq!(reqs.len(), 2);
    assert_eq!(reqs[0], reqs[1]);
}

#[tokio::test]
async fn cancel_interrupts_retry_backoff_immediately() {
    let fake = serve(vec![
        Resp::json(429, r#"{"error":{"message":"rate limited"}}"#).with_header("Retry-After", "30"),
        Resp::sse(&[&text_chunk("too late"), STOP, DONE]),
    ])
    .await;
    let policy = RetryPolicy {
        max_retries: 3,
        initial_backoff: Duration::from_secs(30),
        max_backoff: Duration::from_secs(30),
        total_budget: Duration::from_secs(60),
    };
    let client = OpenAiClient::new(&fake.url, None, "test-model").with_retry_policy(policy);
    let cancel = CancellationToken::new();
    let cancel_task = cancel.clone();
    let (tx, _rx) = mpsc::channel(16);
    let task = tokio::spawn(async move { client.chat(request(), tx, cancel_task).await });

    // Wait until the first request has reached the server and backoff has started.
    let deadline = Instant::now() + Duration::from_secs(2);
    while fake.requests.lock().unwrap().is_empty() {
        assert!(Instant::now() < deadline, "first request never reached the fake server");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    tokio::time::sleep(Duration::from_millis(20)).await;

    let t = Instant::now();
    cancel.cancel();
    let out = tokio::time::timeout(Duration::from_secs(2), task).await.expect("backoff did not stop on cancel").unwrap();
    assert!(format!("{:#}", out.unwrap_err()).contains("cancelled"));
    assert!(t.elapsed() < Duration::from_millis(500), "cancel took {:?}", t.elapsed());
    assert_eq!(fake.requests.lock().unwrap().len(), 1, "cancelled backoff must not issue a retry");
}

#[tokio::test]
async fn retry_stop_interrupts_backoff_when_model_is_stopped() {
    let fake = serve(vec![
        Resp::json(503, r#"{"error":{"message":"stopping"}}"#),
        Resp::sse(&[&text_chunk("should not retry"), STOP, DONE]),
    ])
    .await;
    let stop = CancellationToken::new();
    let policy = RetryPolicy {
        max_retries: 3,
        initial_backoff: Duration::from_secs(30),
        max_backoff: Duration::from_secs(30),
        total_budget: Duration::from_secs(60),
    };
    let client = OpenAiClient::new(&fake.url, None, "test-model").with_retry_policy(policy).with_retry_stop(stop.clone());
    let (tx, _rx) = mpsc::channel(16);
    let task = tokio::spawn(async move { client.chat(request(), tx, CancellationToken::new()).await });

    let deadline = Instant::now() + Duration::from_secs(2);
    while fake.requests.lock().unwrap().is_empty() {
        assert!(Instant::now() < deadline, "first request never reached the fake server");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    tokio::time::sleep(Duration::from_millis(20)).await;

    let t = Instant::now();
    stop.cancel();
    let out = tokio::time::timeout(Duration::from_secs(2), task).await.expect("retry_stop did not abort backoff").unwrap();
    let err = format!("{:#}", out.unwrap_err());
    assert!(err.contains("503") && err.contains("stopping"), "{err}");
    assert!(t.elapsed() < Duration::from_millis(500), "retry_stop took {:?}", t.elapsed());
    assert_eq!(fake.requests.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn no_retry_after_partial_sse_stream_emits_deltas() {
    // Premature EOF after emitting a delta must fail without retrying.
    let fake = serve(vec![
        Resp::sse(&[&text_chunk("partial")]),
        Resp::sse(&[&text_chunk("retried"), STOP, DONE]),
    ])
    .await;
    let client = OpenAiClient::new(&fake.url, None, "test-model").with_retry_policy(fast_retry());
    let (out, events) = run_with_client(&client, request(), CancellationToken::new()).await;
    assert!(out.is_err());
    assert_eq!(events, vec![ModelEvent::TextDelta("partial".into())]);
    assert_eq!(fake.requests.lock().unwrap().len(), 1, "must not retry after emitting SSE deltas");

    // Mid-stream transport break (truncated Content-Length after emitting a delta) must also never retry.
    let fake_broken = serve(vec![
        Resp::sse(&[&text_chunk("first")]).with_header("Content-Length", "10000"),
        Resp::sse(&[&text_chunk("retried"), STOP, DONE]),
    ])
    .await;
    let client = OpenAiClient::new(&fake_broken.url, None, "test-model").with_retry_policy(fast_retry());
    let (out, events) = run_with_client(&client, request(), CancellationToken::new()).await;
    let err = format!("{:#}", out.unwrap_err());
    assert!(err.contains("broke off"), "{err}");
    assert_eq!(events, vec![ModelEvent::TextDelta("first".into())]);
    assert_eq!(fake_broken.requests.lock().unwrap().len(), 1, "must not retry after mid-stream break");
}

#[tokio::test]
async fn no_retry_on_non_transient_errors() {
    for (status, body) in [
        (400, r#"{"error":{"message":"bad request"}}"#),
        (401, r#"{"error":{"message":"invalid api key"}}"#),
        (403, r#"{"error":{"message":"forbidden"}}"#),
        (404, r#"{"error":{"message":"model not found"}}"#),
        (422, r#"{"error":{"message":"unprocessable entity"}}"#),
        (500, r#"{"error":{"message":"internal error"}}"#),
        (503, r#"{"error":{"message":"request exceeds the available context size"}}"#),
    ] {
        let fake = serve(vec![
            Resp::json(status, body),
            Resp::sse(&[&text_chunk("should not retry"), STOP, DONE]),
        ])
        .await;
        let client = OpenAiClient::new(&fake.url, None, "test-model").with_retry_policy(fast_retry());
        let (out, _) = run_with_client(&client, request(), CancellationToken::new()).await;
        let err = format!("{:#}", out.unwrap_err());
        assert!(err.contains(&status.to_string()), "status {status}: {err}");
        assert_eq!(fake.requests.lock().unwrap().len(), 1, "status {status} with body {body} must fail fast");
    }
}

#[tokio::test]
async fn transient_503_before_reasoning_effort_fallback_still_adapts() {
    let refusal = "data: {\"error\":{\"message\":\"reasoning_effort \\\"minimal\\\" is not supported by the chat template, supported levels: low, high\"}}\n\n";
    let fake = serve(vec![
        Resp::json(503, r#"{"error":{"message":"Loading model"}}"#),
        Resp::sse(&[refusal]),
        Resp::sse(&[&text_chunk("adapted"), STOP, DONE]),
    ])
    .await;
    let client = OpenAiClient::new(&fake.url, None, "test-model").with_retry_policy(fast_retry());
    let req = ChatRequest { reasoning_effort: Some("minimal".into()), ..request() };
    let (out, _) = run_with_client(&client, req, CancellationToken::new()).await;
    assert_eq!(out.unwrap().message.content, "adapted");
    let sent: Vec<String> = fake
        .requests
        .lock()
        .unwrap()
        .iter()
        .map(|b| serde_json::from_str::<serde_json::Value>(b).unwrap()["reasoning_effort"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(sent, ["minimal", "minimal", "low"]);
}

async fn run_model_client(
    client: &dyn ModelClient,
    req: ChatRequest,
    cancel: CancellationToken,
) -> (anyhow::Result<omakai_core::ChatOutcome>, Vec<ModelEvent>) {
    let (tx, mut rx) = mpsc::channel(256);
    let out = client.chat(req, tx, cancel).await;
    let mut events = vec![];
    while let Ok(e) = rx.try_recv() {
        events.push(e);
    }
    (out, events)
}

fn no_retry() -> RetryPolicy {
    RetryPolicy {
        max_retries: 0,
        initial_backoff: Duration::from_millis(1),
        max_backoff: Duration::from_millis(1),
        total_budget: Duration::from_millis(10),
    }
}

#[tokio::test]
async fn fallback_client_fails_over_before_first_token_and_never_follows_redirects() {
    // 1. HTTP 503, 429, 402, 401 (records key_rejected), and 302 redirect (not followed).
    let redirect_target = serve(vec![Resp::sse(&[&text_chunk("wrong-redirect"), STOP, DONE])]).await;
    for (label, primary_resp, expect_key_rejected) in [
        ("503", Resp::json(503, r#"{"error":{"message":"overloaded"}}"#), false),
        ("429", Resp::json(429, r#"{"error":{"message":"rate limited"}}"#), false),
        ("402", Resp::json(402, r#"{"error":{"message":"insufficient credits"}}"#), false),
        ("401", Resp::json(401, r#"{"error":{"message":"invalid key"}}"#), true),
        (
            "302",
            Resp::json(302, "").with_header("Location", format!("{}/chat/completions", redirect_target.url)),
            false,
        ),
        ("pre-token-sse-drop", Resp::sse(&[": keep-alive\n\n"]), false),
    ] {
        let primary = serve(vec![primary_resp]).await;
        let secondary = serve(vec![Resp::sse(&[&text_chunk("from-secondary"), STOP, DONE])]).await;
        let chain = FallbackClient::new(vec![
            FallbackLeg {
                name: "primary".into(),
                context_tokens: 32768,
                is_local: true,
                client: OpenAiClient::new(&primary.url, Some("key-p".into()), "model-p").with_retry_policy(no_retry()),
            },
            FallbackLeg {
                name: "secondary".into(),
                context_tokens: 32768,
                is_local: true,
                client: OpenAiClient::new(&secondary.url, Some("key-s".into()), "model-s").with_retry_policy(no_retry()),
            },
        ]);
        let (out, events) = run_model_client(&chain, request(), CancellationToken::new()).await;
        assert_eq!(out.unwrap().message.content, "from-secondary", "case {label}");
        assert_eq!(events, vec![ModelEvent::TextDelta("from-secondary".into())], "case {label}");
        assert_eq!(primary.requests.lock().unwrap().len(), 1, "case {label}");
        assert_eq!(secondary.requests.lock().unwrap().len(), 1, "case {label}");
        assert!(secondary.headers.lock().unwrap()[0].contains("authorization: bearer key-s"), "case {label}");
        let sec_body: serde_json::Value = serde_json::from_str(&secondary.requests.lock().unwrap()[0]).unwrap();
        assert_eq!(sec_body["model"], "model-s", "case {label}");
        if expect_key_rejected {
            assert_eq!(chain.key_rejected_legs(), vec!["primary".to_string()]);
        } else {
            assert!(chain.key_rejected_legs().is_empty(), "case {label}");
        }
    }
    assert!(redirect_target.requests.lock().unwrap().is_empty(), "HTTP redirects must never be followed");

    // 2. ConnectionRefused and pre-first-token timeout after 200 SSE headers.
    let closed_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let closed_url = format!("http://{}/v1", closed_listener.local_addr().unwrap());
    drop(closed_listener);
    let stalled = serve(vec![Resp {
        status: 200,
        content_type: "text/event-stream",
        headers: vec![],
        steps: vec![Step::Send(": keep-alive\n\n".into()), Step::Hang],
        drop_before_headers: false,
    }])
    .await;
    let backup = serve(vec![Resp::sse(&[&text_chunk("rescued"), STOP, DONE])]).await;
    let chain = FallbackClient::new(vec![
        FallbackLeg {
            name: "dead".into(),
            context_tokens: 32768,
            is_local: true,
            client: OpenAiClient::new(&closed_url, None, "m0")
                .with_retry_policy(no_retry())
                .with_first_token_timeout(Duration::from_millis(60)),
        },
        FallbackLeg {
            name: "stalled".into(),
            context_tokens: 32768,
            is_local: true,
            client: OpenAiClient::new(&stalled.url, None, "m1")
                .with_retry_policy(no_retry())
                .with_first_token_timeout(Duration::from_millis(60)),
        },
        FallbackLeg {
            name: "backup".into(),
            context_tokens: 32768,
            is_local: true,
            client: OpenAiClient::new(&backup.url, None, "m2")
                .with_retry_policy(no_retry())
                .with_first_token_timeout(Duration::from_secs(2)),
        },
    ]);
    let (out, _) = run_model_client(&chain, request(), CancellationToken::new()).await;
    assert_eq!(out.unwrap().message.content, "rescued");
}

#[tokio::test]
async fn fallback_client_never_fails_over_after_first_token_or_partial_tool_delta() {
    let partial_tool = "data: {\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"type\":\"function\",\"function\":{\"name\":\"shell\",\"arguments\":\"\"}}]}}]}\n\n";
    let reasoning_delta = "data: {\"choices\":[{\"index\":0,\"delta\":{\"reasoning\":\"thinking\"}}]}\n\n";
    let text_delta = text_chunk("Hi");

    for (label, committed_chunk) in [
        ("partial-tool", partial_tool.to_string()),
        ("reasoning", reasoning_delta.to_string()),
        ("text", text_delta),
    ] {
        let primary = serve(vec![Resp::sse(&[&committed_chunk])]).await; // drops mid-stream without [DONE]
        let secondary = serve(vec![Resp::sse(&[&text_chunk("must-not-run"), STOP, DONE])]).await;
        let chain = FallbackClient::new(vec![
            FallbackLeg {
                name: "primary".into(),
                context_tokens: 32768,
                is_local: true,
                client: OpenAiClient::new(&primary.url, None, "m0").with_retry_policy(no_retry()),
            },
            FallbackLeg {
                name: "secondary".into(),
                context_tokens: 32768,
                is_local: true,
                client: OpenAiClient::new(&secondary.url, None, "m1").with_retry_policy(no_retry()),
            },
        ]);
        let (out, _) = run_model_client(&chain, request(), CancellationToken::new()).await;
        assert!(out.is_err(), "case {label} must fail when committed stream breaks");
        assert!(secondary.requests.lock().unwrap().is_empty(), "case {label} must never replay onto secondary");
    }

    // Once the first token arrives within `first_token_timeout`, slower subsequent generation is not cut off.
    let slow_tail = serve(vec![Resp {
        status: 200,
        content_type: "text/event-stream",
        headers: vec![],
        steps: vec![
            Step::Send(text_chunk("start ")),
            Step::Sleep(110),
            Step::Send(text_chunk("end")),
            Step::Send(STOP.into()),
            Step::Send(DONE.into()),
        ],
        drop_before_headers: false,
    }])
    .await;
    let client = OpenAiClient::new(&slow_tail.url, None, "m").with_first_token_timeout(Duration::from_millis(60));
    let (out, _) = run_with_client(&client, request(), CancellationToken::new()).await;
    assert_eq!(out.unwrap().message.content, "start end");
}

#[tokio::test]
async fn fallback_client_never_fails_over_on_permanent_errors_or_cancellation() {
    for (status, body) in [
        (400, r#"{"error":{"message":"invalid JSON schema"}}"#),
        (413, r#"{"error":{"message":"payload too large"}}"#),
        (422, r#"{"error":{"message":"unprocessable request"}}"#),
        (503, r#"{"error":{"message":"request exceeds maximum context length"}}"#),
    ] {
        let primary = serve(vec![Resp::json(status, body)]).await;
        let secondary = serve(vec![Resp::sse(&[&text_chunk("never"), STOP, DONE])]).await;
        let chain = FallbackClient::new(vec![
            FallbackLeg {
                name: "primary".into(),
                context_tokens: 32768,
                is_local: true,
                client: OpenAiClient::new(&primary.url, None, "m0").with_retry_policy(no_retry()),
            },
            FallbackLeg {
                name: "secondary".into(),
                context_tokens: 32768,
                is_local: true,
                client: OpenAiClient::new(&secondary.url, None, "m1").with_retry_policy(no_retry()),
            },
        ]);
        let (out, _) = run_model_client(&chain, request(), CancellationToken::new()).await;
        assert!(out.is_err(), "status {status} must fail");
        assert!(secondary.requests.lock().unwrap().is_empty(), "status {status} must not fail over");
    }

    // Cancellation and retry_stop both stop without failing over, including mid-first-token wait.
    let stop = CancellationToken::new();
    stop.cancel();
    let primary = serve(vec![Resp::json(503, r#"{"error":{"message":"down"}}"#)]).await;
    let secondary = serve(vec![Resp::sse(&[&text_chunk("never"), STOP, DONE])]).await;
    let chain = FallbackClient::new(vec![
        FallbackLeg {
            name: "primary".into(),
            context_tokens: 32768,
            is_local: true,
            client: OpenAiClient::new(&primary.url, None, "m0")
                .with_retry_policy(no_retry())
                .with_retry_stop(stop.clone()),
        },
        FallbackLeg {
            name: "secondary".into(),
            context_tokens: 32768,
            is_local: true,
            client: OpenAiClient::new(&secondary.url, None, "m1")
                .with_retry_policy(no_retry())
                .with_retry_stop(stop.clone()),
        },
    ])
    .with_retry_stop(stop);
    let (out, _) = run_model_client(&chain, request(), CancellationToken::new()).await;
    assert!(out.is_err());
    assert!(primary.requests.lock().unwrap().is_empty(), "pre-cancelled retry_stop must not send");
    assert!(secondary.requests.lock().unwrap().is_empty(), "retry_stop must prevent failover");

    // In-flight retry_stop during a hanging pre-token stream aborts immediately without trying leg 1.
    let stop_live = CancellationToken::new();
    let stalled_primary = serve(vec![Resp {
        status: 200,
        content_type: "text/event-stream",
        headers: vec![],
        steps: vec![Step::Send(": keep-alive\n\n".into()), Step::Hang],
        drop_before_headers: false,
    }])
    .await;
    let unused_secondary = serve(vec![Resp::sse(&[&text_chunk("never"), STOP, DONE])]).await;
    let chain = std::sync::Arc::new(
        FallbackClient::new(vec![
            FallbackLeg {
                name: "stalled".into(),
                context_tokens: 32768,
                is_local: true,
                client: OpenAiClient::new(&stalled_primary.url, None, "m0")
                    .with_retry_policy(no_retry())
                    .with_first_token_timeout(Duration::from_secs(10))
                    .with_retry_stop(stop_live.clone()),
            },
            FallbackLeg {
                name: "backup".into(),
                context_tokens: 32768,
                is_local: true,
                client: OpenAiClient::new(&unused_secondary.url, None, "m1")
                    .with_retry_policy(no_retry())
                    .with_retry_stop(stop_live.clone()),
            },
        ])
        .with_retry_stop(stop_live.clone()),
    );
    let chain_task = chain.clone();
    let task = tokio::spawn(async move {
        let (tx, _rx) = mpsc::channel(16);
        chain_task.chat(request(), tx, CancellationToken::new()).await
    });
    let deadline = Instant::now() + Duration::from_secs(2);
    while stalled_primary.requests.lock().unwrap().is_empty() {
        assert!(Instant::now() < deadline, "stalled primary never received request");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    stop_live.cancel();
    let out = tokio::time::timeout(Duration::from_secs(2), task).await.unwrap().unwrap();
    assert!(out.is_err());
    assert!(unused_secondary.requests.lock().unwrap().is_empty(), "in-flight retry_stop must never fail over");
}

#[tokio::test]
async fn fallback_client_skips_undersized_context_legs_and_maintains_per_session_stickiness() {
    // 1. Undersized fallback leg (context_tokens = 64) is skipped for a ~400-token prompt.
    let primary_down = serve(vec![Resp::json(503, r#"{"error":{"message":"down"}}"#)]).await;
    let tiny = serve(vec![Resp::sse(&[&text_chunk("tiny"), STOP, DONE])]).await;
    let large = serve(vec![Resp::sse(&[&text_chunk("large"), STOP, DONE])]).await;
    let chain = FallbackClient::new(vec![
        FallbackLeg {
            name: "primary".into(),
            context_tokens: 32768,
            is_local: true,
            client: OpenAiClient::new(&primary_down.url, None, "m0").with_retry_policy(no_retry()),
        },
        FallbackLeg {
            name: "tiny".into(),
            context_tokens: 64,
            is_local: true,
            client: OpenAiClient::new(&tiny.url, None, "m1").with_retry_policy(no_retry()),
        },
        FallbackLeg {
            name: "large".into(),
            context_tokens: 16384,
            is_local: true,
            client: OpenAiClient::new(&large.url, None, "m2").with_retry_policy(no_retry()),
        },
    ])
    .with_failure_threshold(1);
    let mut big_req = request();
    big_req.messages.push(Message::user("x".repeat(1600)));
    let (out, _) = run_model_client(&chain, big_req, CancellationToken::new()).await;
    assert_eq!(out.unwrap().message.content, "large");
    assert!(tiny.requests.lock().unwrap().is_empty(), "undersized fallback leg must be skipped");

    // 2. Cooldown stickiness + per-session isolation + post-cooldown primary recovery.
    let primary = serve(vec![
        Resp::json(503, r#"{"error":{"message":"brief outage"}}"#),
        Resp::sse(&[&text_chunk("primary-for-b"), STOP, DONE]),
        Resp::sse(&[&text_chunk("primary-recovered-a"), STOP, DONE]),
    ])
    .await;
    let secondary = serve(vec![
        Resp::sse(&[&text_chunk("sec-1"), STOP, DONE]),
        Resp::sse(&[&text_chunk("sec-2"), STOP, DONE]),
        Resp::sse(&[&text_chunk("sec-3-tool-step-a"), STOP, DONE]),
    ])
    .await;
    let chain = FallbackClient::new(vec![
        FallbackLeg {
            name: "primary".into(),
            context_tokens: 32768,
            is_local: true,
            client: OpenAiClient::new(&primary.url, None, "m0").with_retry_policy(no_retry()),
        },
        FallbackLeg {
            name: "secondary".into(),
            context_tokens: 32768,
            is_local: true,
            client: OpenAiClient::new(&secondary.url, None, "m1").with_retry_policy(no_retry()),
        },
    ])
    .with_failure_threshold(1)
    .with_cooldown(Duration::from_millis(80));

    let req_for = |sess: &str| ChatRequest {
        session_key: Some(sess.to_string()),
        ..request()
    };

    // Session A Turn 1 fails over to secondary and starts primary's 80ms cooldown.
    let (out1, _) = run_model_client(&chain, req_for("sess-a"), CancellationToken::new()).await;
    assert_eq!(out1.unwrap().message.content, "sec-1");
    assert_eq!(primary.requests.lock().unwrap().len(), 1);
    assert_eq!(chain.active_fallback_leg().as_deref(), Some("secondary"));

    // Immediate next user call during cooldown goes straight to secondary without probing primary.
    let (out2, _) = run_model_client(&chain, req_for("sess-a"), CancellationToken::new()).await;
    assert_eq!(out2.unwrap().message.content, "sec-2");
    assert_eq!(primary.requests.lock().unwrap().len(), 1);

    // Cooldown expires. Session B runs a fresh user turn (`!continuing_turn`), which probes and recovers primary.
    // Session B's fresh turn MUST NOT clobber Session A's in-flight tool-step stickiness on secondary!
    tokio::time::sleep(Duration::from_millis(100)).await;
    let (out_b, _) = run_model_client(&chain, req_for("sess-b"), CancellationToken::new()).await;
    assert_eq!(out_b.unwrap().message.content, "primary-for-b");
    assert_eq!(primary.requests.lock().unwrap().len(), 2);

    // Session A's in-flight multi-step tool continuation (Role::Tool) STILL stays sticky on secondary!
    let mut mid_turn_a = req_for("sess-a");
    mid_turn_a.messages.push(Message::assistant(
        "",
        vec![ToolCall { id: "c1".into(), name: "shell".into(), arguments: "{\"command\":\"pwd\"}".into() }],
    ));
    mid_turn_a.messages.push(Message::tool_result("c1", "/tmp"));
    let (out3, _) = run_model_client(&chain, mid_turn_a, CancellationToken::new()).await;
    assert_eq!(out3.unwrap().message.content, "sec-3-tool-step-a");
    assert_eq!(primary.requests.lock().unwrap().len(), 2, "Session A tool step must remain sticky on secondary");

    // Next fresh user turn on Session A returns to primary.
    let (out4, _) = run_model_client(&chain, req_for("sess-a"), CancellationToken::new()).await;
    assert_eq!(out4.unwrap().message.content, "primary-recovered-a");
    assert_eq!(primary.requests.lock().unwrap().len(), 3);
}

#[tokio::test]
async fn circuit_breaker_requires_three_consecutive_failures_resets_on_success_and_fast_fails_total_outage() {
    // (a) 3-consecutive-failures threshold + reset on success.
    let primary = serve(vec![
        Resp::json(503, r#"{"error":{"message":"blip 1"}}"#),
        Resp::json(503, r#"{"error":{"message":"blip 2"}}"#),
        Resp::sse(&[&text_chunk("primary-ok"), STOP, DONE]), // resets counter from 2 -> 0
        Resp::json(503, r#"{"error":{"message":"fail 1"}}"#),
        Resp::json(503, r#"{"error":{"message":"fail 2"}}"#),
        Resp::json(503, r#"{"error":{"message":"fail 3 -> trip"}}"#),
        Resp::sse(&[&text_chunk("must-not-hit-while-cooling"), STOP, DONE]),
    ])
    .await;
    let secondary = serve(vec![
        Resp::sse(&[&text_chunk("fb-1"), STOP, DONE]),
        Resp::sse(&[&text_chunk("fb-2"), STOP, DONE]),
        Resp::sse(&[&text_chunk("fb-3"), STOP, DONE]),
        Resp::sse(&[&text_chunk("fb-4"), STOP, DONE]),
        Resp::sse(&[&text_chunk("fb-5"), STOP, DONE]),
        Resp::sse(&[&text_chunk("fb-while-primary-cools"), STOP, DONE]),
    ])
    .await;
    let chain = FallbackClient::new(vec![
        FallbackLeg {
            name: "primary".into(),
            context_tokens: 32768,
            is_local: true,
            client: OpenAiClient::new(&primary.url, None, "m0").with_retry_policy(no_retry()),
        },
        FallbackLeg {
            name: "secondary".into(),
            context_tokens: 32768,
            is_local: true,
            client: OpenAiClient::new(&secondary.url, None, "m1").with_retry_policy(no_retry()),
        },
    ])
    .with_cooldown(Duration::from_secs(30));

    // Two blips do NOT open cooldown; call 3 tries primary and succeeds, resetting the counter.
    assert_eq!(run_model_client(&chain, request(), CancellationToken::new()).await.0.unwrap().message.content, "fb-1");
    assert_eq!(run_model_client(&chain, request(), CancellationToken::new()).await.0.unwrap().message.content, "fb-2");
    assert_eq!(run_model_client(&chain, request(), CancellationToken::new()).await.0.unwrap().message.content, "primary-ok");
    assert_eq!(primary.requests.lock().unwrap().len(), 3);

    // After reset, two more failures still do not trip; the third consecutive failure trips cooldown.
    assert_eq!(run_model_client(&chain, request(), CancellationToken::new()).await.0.unwrap().message.content, "fb-3");
    assert_eq!(run_model_client(&chain, request(), CancellationToken::new()).await.0.unwrap().message.content, "fb-4");
    assert_eq!(primary.requests.lock().unwrap().len(), 5);
    assert_eq!(run_model_client(&chain, request(), CancellationToken::new()).await.0.unwrap().message.content, "fb-5");
    assert_eq!(primary.requests.lock().unwrap().len(), 6);

    // Next call sees primary actively cooling and skips straight to secondary.
    assert_eq!(
        run_model_client(&chain, request(), CancellationToken::new()).await.0.unwrap().message.content,
        "fb-while-primary-cools"
    );
    assert_eq!(primary.requests.lock().unwrap().len(), 6, "cooling primary must not be called");

    // (b) Total-outage fast-fail: when ALL legs are actively cooling, make 0 network calls.
    let dead_a = serve(vec![Resp::json(503, r#"{"error":{"message":"down a"}}"#)]).await;
    let dead_b = serve(vec![Resp::json(503, r#"{"error":{"message":"down b"}}"#)]).await;
    let outage_chain = FallbackClient::new(vec![
        FallbackLeg {
            name: "a".into(),
            context_tokens: 32768,
            is_local: true,
            client: OpenAiClient::new(&dead_a.url, None, "ma").with_retry_policy(no_retry()),
        },
        FallbackLeg {
            name: "b".into(),
            context_tokens: 32768,
            is_local: true,
            client: OpenAiClient::new(&dead_b.url, None, "mb").with_retry_policy(no_retry()),
        },
    ])
    .with_failure_threshold(1)
    .with_cooldown(Duration::from_secs(20));

    // Trip both legs in call 1.
    let (first_err, _) = run_model_client(&outage_chain, request(), CancellationToken::new()).await;
    assert!(first_err.is_err());
    assert_eq!(dead_a.requests.lock().unwrap().len(), 1);
    assert_eq!(dead_b.requests.lock().unwrap().len(), 1);

    // Subsequent calls during total outage immediately fail with 0 network calls.
    let (outage_err, _) = run_model_client(&outage_chain, request(), CancellationToken::new()).await;
    let msg = format!("{:#}", outage_err.unwrap_err());
    assert!(
        msg.contains("all model endpoints in the fallback chain are cooling down after repeated failures (retry in"),
        "{msg}"
    );
    assert_eq!(dead_a.requests.lock().unwrap().len(), 1, "total outage must make 0 calls to dead_a");
    assert_eq!(dead_b.requests.lock().unwrap().len(), 1, "total outage must make 0 calls to dead_b");
}

#[tokio::test]
async fn half_open_probe_allows_single_concurrent_probe_and_context_skip_rescues_large_prompt() {
    // (c) Single half-open probe under concurrency + probe failure immediately re-arming cooldown + cancelled probe release.
    let primary = serve(vec![
        Resp::json(503, r#"{"error":{"message":"trip 1"}}"#),
        Resp::json(503, r#"{"error":{"message":"trip 2"}}"#),
        Resp::json(503, r#"{"error":{"message":"trip 3 -> open"}}"#),
        Resp::json(503, r#"{"error":{"message":"failed half-open probe -> immediate re-open"}}"#),
        Resp {
            status: 200,
            content_type: "text/event-stream",
            headers: vec![],
            steps: vec![Step::Send(": keep-alive\n\n".into()), Step::Hang],
            drop_before_headers: false,
        },
        Resp {
            status: 200,
            content_type: "text/event-stream",
            headers: vec![],
            steps: vec![
                Step::Sleep(120),
                Step::Send(text_chunk("probe-winner")),
                Step::Send(STOP.into()),
                Step::Send(DONE.into()),
            ],
            drop_before_headers: false,
        },
    ])
    .await;
    let secondary = serve(vec![
        Resp::sse(&[&text_chunk("fb-1"), STOP, DONE]),
        Resp::sse(&[&text_chunk("fb-2"), STOP, DONE]),
        Resp::sse(&[&text_chunk("fb-3"), STOP, DONE]),
        Resp::sse(&[&text_chunk("fb-after-failed-probe"), STOP, DONE]),
        Resp::sse(&[&text_chunk("fb-while-rearmed"), STOP, DONE]),
        Resp::sse(&[&text_chunk("concurrent-fb"), STOP, DONE]),
    ])
    .await;
    let chain = std::sync::Arc::new(
        FallbackClient::new(vec![
            FallbackLeg {
                name: "primary".into(),
                context_tokens: 32768,
                is_local: true,
                client: OpenAiClient::new(&primary.url, None, "m0").with_retry_policy(no_retry()),
            },
            FallbackLeg {
                name: "secondary".into(),
                context_tokens: 32768,
                is_local: true,
                client: OpenAiClient::new(&secondary.url, None, "m1").with_retry_policy(no_retry()),
            },
        ])
        .with_failure_threshold(3)
        .with_cooldown(Duration::from_millis(80)),
    );

    // 3 failures open primary's 80ms cooldown.
    for _ in 0..3 {
        assert!(run_model_client(chain.as_ref(), request(), CancellationToken::new()).await.0.is_ok());
    }
    assert_eq!(primary.requests.lock().unwrap().len(), 3);

    // Wait for cooldown to expire; a single failed half-open probe immediately re-arms cooldown!
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(
        run_model_client(chain.as_ref(), request(), CancellationToken::new()).await.0.unwrap().message.content,
        "fb-after-failed-probe"
    );
    assert_eq!(primary.requests.lock().unwrap().len(), 4);
    assert_eq!(
        run_model_client(chain.as_ref(), request(), CancellationToken::new()).await.0.unwrap().message.content,
        "fb-while-rearmed"
    );
    assert_eq!(primary.requests.lock().unwrap().len(), 4, "failed half-open probe must immediately re-arm cooldown");

    // Wait for cooldown to expire again; cancel an in-flight probe and verify it clears probe_in_flight without extending cooldown.
    tokio::time::sleep(Duration::from_millis(100)).await;
    let cancel_probe = CancellationToken::new();
    let c_cancel = chain.clone();
    let cancel_tok = cancel_probe.clone();
    let probe_task = tokio::spawn(async move {
        let (tx, _rx) = mpsc::channel(16);
        c_cancel.chat(request(), tx, cancel_tok).await
    });
    while primary.requests.lock().unwrap().len() < 5 {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    cancel_probe.cancel();
    assert!(probe_task.await.unwrap().is_err());

    // Immediately launch two concurrent calls without waiting another 80ms:
    // because user cancellation did NOT extend cooldown, ONE call probes primary while the concurrent call uses secondary.
    let c1 = chain.clone();
    let c2 = chain.clone();
    let t1 = tokio::spawn(async move {
        let (tx, _rx) = mpsc::channel(16);
        c1.chat(request(), tx, CancellationToken::new()).await.unwrap().message.content
    });
    while primary.requests.lock().unwrap().len() < 6 {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let t2 = tokio::spawn(async move {
        let (tx, _rx) = mpsc::channel(16);
        c2.chat(request(), tx, CancellationToken::new()).await.unwrap().message.content
    });
    let (ans1, ans2) = tokio::join!(t1, t2);
    let mut answers = vec![ans1.unwrap(), ans2.unwrap()];
    answers.sort();
    assert_eq!(answers, vec!["concurrent-fb".to_string(), "probe-winner".to_string()]);
    assert_eq!(primary.requests.lock().unwrap().len(), 6, "only one half-open probe request may hit primary");

    // (d) Small-fallback context rescue: cooling 64k primary + healthy 256-token fallback rescues a ~500-token prompt
    // with a single-shot attempt (0 internal retries even when OpenAiClient has fast_retry()).
    let small_backup = serve(vec![Resp::sse(&[&text_chunk("small-ok"), STOP, DONE])]).await;
    // First call uses 401 so big_primary fails without internal retries (401 is non-retryable) and opens 30s cooldown!
    let big_primary = serve(vec![
        Resp::json(401, r#"{"error":{"message":"expired token"}}"#),
        Resp::json(503, r#"{"error":{"message":"single-shot rescue fails without fast_retry"}}"#),
        Resp::sse(&[&text_chunk("rescued-by-big-primary"), STOP, DONE]),
    ])
    .await;
    let rescue_chain = FallbackClient::new(vec![
        FallbackLeg {
            name: "big-primary".into(),
            context_tokens: 65536,
            is_local: true,
            client: OpenAiClient::new(&big_primary.url, None, "m-big").with_retry_policy(fast_retry()),
        },
        FallbackLeg {
            name: "small-backup".into(),
            context_tokens: 256,
            is_local: false,
            client: OpenAiClient::new(&small_backup.url, None, "m-small").with_retry_policy(no_retry()),
        },
    ])
    .with_cooldown(Duration::from_secs(30));

    // Small prompt (< 256 tokens) fails over to small-backup and puts big-primary into 30s cooldown.
    let (s_out, _) = run_model_client(&rescue_chain, request(), CancellationToken::new()).await;
    assert_eq!(s_out.unwrap().message.content, "small-ok");
    assert_eq!(big_primary.requests.lock().unwrap().len(), 1);
    assert_eq!(small_backup.requests.lock().unwrap().len(), 1);

    // Large prompt (~500 tokens > 256) skips healthy small-backup and runs ONE single-shot rescue on cooling big-primary:
    // the 503 response does NOT trigger fast_retry's 3 internal retries!
    let mut large_prompt = request();
    large_prompt.messages.push(Message::user("y".repeat(1800)));
    let (failed_rescue, _) = run_model_client(&rescue_chain, large_prompt.clone(), CancellationToken::new()).await;
    assert!(failed_rescue.is_err());
    assert_eq!(big_primary.requests.lock().unwrap().len(), 2, "rescue attempt must be single-shot with 0 internal retries");

    // Next large prompt rescues cleanly once big-primary answers.
    let (rescued, _) = run_model_client(&rescue_chain, large_prompt, CancellationToken::new()).await;
    assert_eq!(rescued.unwrap().message.content, "rescued-by-big-primary");
    assert_eq!(small_backup.requests.lock().unwrap().len(), 1, "undersized backup must still be skipped");
    assert_eq!(big_primary.requests.lock().unwrap().len(), 3);
}

#[tokio::test]
async fn prime_only_calls_primary_without_timeout_failover_or_breaker_penalties() {
    // 1. Healthy primary within `first_token_timeout` primes leg 0 and never hits leg 1.
    let healthy_local = serve(vec![Resp {
        status: 200,
        content_type: "text/event-stream",
        headers: vec![],
        steps: vec![
            Step::Sleep(15),
            Step::Send(text_chunk("p")),
            Step::Send(STOP.into()),
            Step::Send(DONE.into()),
        ],
        drop_before_headers: false,
    }])
    .await;
    let cloud_fb = serve(vec![Resp::sse(&[&text_chunk("cloud-leak"), STOP, DONE])]).await;
    let chain = FallbackClient::new(vec![
        FallbackLeg {
            name: "local".into(),
            context_tokens: 32768,
            is_local: true,
            client: OpenAiClient::new(&healthy_local.url, None, "local-m")
                .with_retry_policy(no_retry())
                .with_first_token_timeout(Duration::from_millis(120)),
        },
        FallbackLeg {
            name: "cloud".into(),
            context_tokens: 131072,
            is_local: false,
            client: OpenAiClient::new(&cloud_fb.url, Some("sk-cloud".into()), "cloud-m")
                .with_retry_policy(no_retry()),
        },
    ])
    .with_failure_threshold(1);

    let mut prime_req = request();
    prime_req.prime_only = true;
    let (out, _) = run_model_client(&chain, prime_req.clone(), CancellationToken::new()).await;
    assert_eq!(out.unwrap().message.content, "p");
    assert!(cloud_fb.requests.lock().unwrap().is_empty(), "prime_only must never touch cloud fallback");

    // 2. Healthy primary that accepts TCP and stalls past `first_token_timeout` times out
    // quickly on `prime_only` without failing over or tripping leg 0's breaker.
    let stalled_then_live = serve(vec![
        Resp {
            status: 200,
            content_type: "text/event-stream",
            headers: vec![],
            steps: vec![Step::Hang],
            drop_before_headers: false,
        },
        Resp::sse(&[&text_chunk("recovered-on-local"), STOP, DONE]),
    ])
    .await;
    let chain_stall = FallbackClient::new(vec![
        FallbackLeg {
            name: "local".into(),
            context_tokens: 32768,
            is_local: true,
            client: OpenAiClient::new(&stalled_then_live.url, None, "local-m")
                .with_retry_policy(no_retry())
                .with_first_token_timeout(Duration::from_millis(50)),
        },
        FallbackLeg {
            name: "cloud".into(),
            context_tokens: 131072,
            is_local: false,
            client: OpenAiClient::new(&cloud_fb.url, Some("sk-cloud".into()), "cloud-m")
                .with_retry_policy(no_retry()),
        },
    ])
    .with_failure_threshold(1)
    .with_cooldown(Duration::from_secs(60));

    let started = Instant::now();
    let (stall_err, _) = run_model_client(&chain_stall, prime_req.clone(), CancellationToken::new()).await;
    assert!(stall_err.is_err(), "hanging leg 0 must time out on prime_only");
    assert!(started.elapsed() < Duration::from_secs(2), "prime_only must enforce bounded first_token_timeout");
    assert!(cloud_fb.requests.lock().unwrap().is_empty(), "timed-out prime_only must never fail over");
    let (next_turn, _) = run_model_client(&chain_stall, request(), CancellationToken::new()).await;
    assert_eq!(next_turn.unwrap().message.content, "recovered-on-local");

    // 3. Failing `prime_only` neither fails over to leg 1 nor trips leg 0's circuit breaker (even with threshold = 1).
    let flaky_local = serve(vec![
        Resp::json(503, r#"{"error":{"message":"warming"}}"#),
        Resp::sse(&[&text_chunk("real-turn-on-local"), STOP, DONE]),
    ])
    .await;
    let chain2 = FallbackClient::new(vec![
        FallbackLeg {
            name: "local".into(),
            context_tokens: 32768,
            is_local: true,
            client: OpenAiClient::new(&flaky_local.url, None, "local-m").with_retry_policy(fast_retry()),
        },
        FallbackLeg {
            name: "cloud".into(),
            context_tokens: 131072,
            is_local: false,
            client: OpenAiClient::new(&cloud_fb.url, Some("sk-cloud".into()), "cloud-m").with_retry_policy(no_retry()),
        },
    ])
    .with_failure_threshold(1)
    .with_cooldown(Duration::from_secs(60));

    let (prime_err, _) = run_model_client(&chain2, prime_req.clone(), CancellationToken::new()).await;
    assert!(prime_err.is_err());
    assert_eq!(flaky_local.requests.lock().unwrap().len(), 1, "prime_only must not retry");
    assert!(cloud_fb.requests.lock().unwrap().is_empty(), "failing prime_only must never fail over to cloud");

    // Next real user turn still hits leg 0 because prime_only did not open leg 0's breaker!
    let (turn_out, _) = run_model_client(&chain2, request(), CancellationToken::new()).await;
    assert_eq!(turn_out.unwrap().message.content, "real-turn-on-local");
    assert!(cloud_fb.requests.lock().unwrap().is_empty());

    // 4. Once leg 0 has failed or traffic is serving on a fallback leg, `prime_only` skips
    // immediately with 0 network calls so a hanging leg 0 never stalls post-turn priming.
    let hanging_primary = serve(vec![Resp {
        status: 200,
        content_type: "text/event-stream",
        headers: vec![],
        steps: vec![Step::Hang],
        drop_before_headers: false,
    }])
    .await;
    let live_fb = serve(vec![
        Resp::sse(&[&text_chunk("turn-1-fb"), STOP, DONE]),
        Resp::sse(&[&text_chunk("turn-2-fb"), STOP, DONE]),
    ])
    .await;
    let chain3 = FallbackClient::new(vec![
        FallbackLeg {
            name: "local".into(),
            context_tokens: 32768,
            is_local: true,
            client: OpenAiClient::new(&hanging_primary.url, None, "local-m")
                .with_retry_policy(no_retry())
                .with_first_token_timeout(Duration::from_millis(40)),
        },
        FallbackLeg {
            name: "cloud".into(),
            context_tokens: 131072,
            is_local: false,
            client: OpenAiClient::new(&live_fb.url, Some("sk-cloud".into()), "cloud-m")
                .with_retry_policy(no_retry()),
        },
    ])
    .with_failure_threshold(3);

    let (t1, _) = run_model_client(&chain3, request(), CancellationToken::new()).await;
    assert_eq!(t1.unwrap().message.content, "turn-1-fb");
    assert_eq!(hanging_primary.requests.lock().unwrap().len(), 1);

    let prime_started = Instant::now();
    let (prime_skipped, _) = run_model_client(&chain3, prime_req, CancellationToken::new()).await;
    assert!(prime_skipped.is_ok(), "degraded leg 0 prime_only must succeed as a no-op");
    assert!(prime_started.elapsed() < Duration::from_millis(20));
    assert_eq!(hanging_primary.requests.lock().unwrap().len(), 1, "prime_only must make 0 calls when leg 0 is degraded");
    assert_eq!(live_fb.requests.lock().unwrap().len(), 1, "prime_only must make 0 calls to fallback");
}

#[tokio::test]
async fn context_rescue_is_single_flight_during_cooldown_and_half_open_probe() {
    // (a) Delayed half-open probe on primary + concurrent oversized request:
    // only the half-open probe may hit primary; the concurrent oversized request must NOT stampede primary.
    let small_backup = serve(vec![
        Resp::sse(&[&text_chunk("small-1"), STOP, DONE]),
        Resp::sse(&[&text_chunk("small-2"), STOP, DONE]),
    ])
    .await;
    let delayed_primary = serve(vec![
        Resp::json(401, r#"{"error":{"message":"expired key"}}"#),
        Resp {
            status: 200,
            content_type: "text/event-stream",
            headers: vec![],
            steps: vec![
                Step::Sleep(120),
                Step::Send(text_chunk("probe-primary")),
                Step::Send(STOP.into()),
                Step::Send(DONE.into()),
            ],
            drop_before_headers: false,
        },
        Resp::sse(&[&text_chunk("stampede-bug"), STOP, DONE]),
    ])
    .await;

    let chain = std::sync::Arc::new(
        FallbackClient::new(vec![
            FallbackLeg {
                name: "big-primary".into(),
                context_tokens: 65536,
                is_local: true,
                client: OpenAiClient::new(&delayed_primary.url, None, "m-big").with_retry_policy(no_retry()),
            },
            FallbackLeg {
                name: "small-backup".into(),
                context_tokens: 256,
                is_local: false,
                client: OpenAiClient::new(&small_backup.url, None, "m-small").with_retry_policy(no_retry()),
            },
        ])
        .with_cooldown(Duration::from_millis(60)),
    );

    // Trip primary into 60ms cooldown.
    let (s1, _) = run_model_client(chain.as_ref(), request(), CancellationToken::new()).await;
    assert_eq!(s1.unwrap().message.content, "small-1");
    assert_eq!(delayed_primary.requests.lock().unwrap().len(), 1);

    // Let cooldown expire, then start a slow half-open probe on primary.
    tokio::time::sleep(Duration::from_millis(80)).await;
    let c_probe = chain.clone();
    let probe_task = tokio::spawn(async move {
        let (tx, _rx) = mpsc::channel(16);
        c_probe.chat(request(), tx, CancellationToken::new()).await
    });
    while delayed_primary.requests.lock().unwrap().len() < 2 {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }

    // While the half-open probe is in flight on primary, send an oversized request (> 256 tokens):
    // it skips small-backup for context AND must NOT launch a concurrent context_rescue on primary!
    let mut large_prompt = request();
    large_prompt.messages.push(Message::user("z".repeat(1800)));
    let (concurrent_large, _) = run_model_client(chain.as_ref(), large_prompt.clone(), CancellationToken::new()).await;
    assert!(concurrent_large.is_err(), "oversized call must fail fast while primary probe is already in flight");
    assert_eq!(
        delayed_primary.requests.lock().unwrap().len(),
        2,
        "only 1 concurrent request (the half-open probe) may hit primary"
    );
    assert_eq!(probe_task.await.unwrap().unwrap().message.content, "probe-primary");

    // (b) Two concurrent oversized requests while primary is actively cooling: only 1 rescue hits primary.
    let cooling_primary = serve(vec![
        Resp::json(401, r#"{"error":{"message":"expired key"}}"#),
        Resp {
            status: 200,
            content_type: "text/event-stream",
            headers: vec![],
            steps: vec![
                Step::Sleep(120),
                Step::Send(text_chunk("single-rescue")),
                Step::Send(STOP.into()),
                Step::Send(DONE.into()),
            ],
            drop_before_headers: false,
        },
        Resp::sse(&[&text_chunk("second-rescue-bug"), STOP, DONE]),
    ])
    .await;
    let chain2 = std::sync::Arc::new(
        FallbackClient::new(vec![
            FallbackLeg {
                name: "big-primary".into(),
                context_tokens: 65536,
                is_local: true,
                client: OpenAiClient::new(&cooling_primary.url, None, "m-big").with_retry_policy(no_retry()),
            },
            FallbackLeg {
                name: "small-backup".into(),
                context_tokens: 256,
                is_local: false,
                client: OpenAiClient::new(&small_backup.url, None, "m-small").with_retry_policy(no_retry()),
            },
        ])
        .with_cooldown(Duration::from_secs(30)),
    );

    // Open 30s cooldown on cooling_primary.
    let (s2, _) = run_model_client(chain2.as_ref(), request(), CancellationToken::new()).await;
    assert_eq!(s2.unwrap().message.content, "small-2");
    assert_eq!(cooling_primary.requests.lock().unwrap().len(), 1);

    let c_r1 = chain2.clone();
    let lp1 = large_prompt.clone();
    let r1 = tokio::spawn(async move {
        let (tx, _rx) = mpsc::channel(16);
        c_r1.chat(lp1, tx, CancellationToken::new()).await
    });
    while cooling_primary.requests.lock().unwrap().len() < 2 {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let (r2, _) = run_model_client(chain2.as_ref(), large_prompt, CancellationToken::new()).await;
    assert!(r2.is_err(), "second concurrent oversized request must not stampede cooling primary");
    assert_eq!(r1.await.unwrap().unwrap().message.content, "single-rescue");
    assert_eq!(
        cooling_primary.requests.lock().unwrap().len(),
        2,
        "only 1 concurrent context_rescue request may hit cooling primary"
    );
}

#[tokio::test]
async fn single_shot_attempts_do_not_retry_reasoning_effort_and_fallback_400_preserves_primary_error() {
    // 1. Single-shot `prime_only` and `context_rescue` (`allow_retries: false`) make at most 1 HTTP request
    // even when the endpoint refuses `reasoning_effort` with `supported levels: ...`.
    let effort_refusal = r#"{"error":{"message":"invalid reasoning_effort; supported levels: low, medium, high"}}"#;
    let primary_prime = serve(vec![
        Resp::json(400, effort_refusal),
        Resp::sse(&[&text_chunk("unexpected-second-request"), STOP, DONE]),
    ])
    .await;
    let backup = serve(vec![Resp::sse(&[&text_chunk("small-ok"), STOP, DONE])]).await;
    let prime_chain = FallbackClient::new(vec![
        FallbackLeg {
            name: "local".into(),
            context_tokens: 65536,
            is_local: true,
            client: OpenAiClient::new(&primary_prime.url, None, "local-m").with_retry_policy(fast_retry()),
        },
        FallbackLeg {
            name: "small-backup".into(),
            context_tokens: 256,
            is_local: false,
            client: OpenAiClient::new(&backup.url, None, "small-m").with_retry_policy(no_retry()),
        },
    ]);

    let mut prime_req = request();
    prime_req.prime_only = true;
    prime_req.reasoning_effort = Some("minimal".into());
    let (prime_res, _) = run_model_client(&prime_chain, prime_req, CancellationToken::new()).await;
    assert!(prime_res.is_err());
    assert_eq!(
        primary_prime.requests.lock().unwrap().len(),
        1,
        "prime_only must make at most 1 HTTP request without reasoning_effort retry"
    );

    // Same for single-shot `context_rescue`:
    let primary_rescue = serve(vec![
        Resp::json(401, r#"{"error":{"message":"auth down"}}"#),
        Resp::json(400, effort_refusal),
        Resp::sse(&[&text_chunk("unexpected-rescue-retry"), STOP, DONE]),
    ])
    .await;
    let rescue_chain = FallbackClient::new(vec![
        FallbackLeg {
            name: "local".into(),
            context_tokens: 65536,
            is_local: true,
            client: OpenAiClient::new(&primary_rescue.url, None, "local-m").with_retry_policy(fast_retry()),
        },
        FallbackLeg {
            name: "small-backup".into(),
            context_tokens: 256,
            is_local: false,
            client: OpenAiClient::new(&backup.url, None, "small-m").with_retry_policy(no_retry()),
        },
    ])
    .with_cooldown(Duration::from_secs(30));

    assert!(run_model_client(&rescue_chain, request(), CancellationToken::new()).await.0.is_ok());
    assert_eq!(primary_rescue.requests.lock().unwrap().len(), 1);

    let mut large_req = request();
    large_req.reasoning_effort = Some("minimal".into());
    large_req.messages.push(Message::user("w".repeat(1800)));
    let (rescue_res, _) = run_model_client(&rescue_chain, large_req, CancellationToken::new()).await;
    assert!(rescue_res.is_err());
    assert_eq!(
        primary_rescue.requests.lock().unwrap().len(),
        2,
        "single-shot context_rescue must make at most 1 HTTP request without reasoning_effort retry"
    );

    // 2. When primary fails with an outage error and the final fallback rejects with 400/413/422,
    // the returned error preserves the primary outage cause alongside the fallback rejection.
    let down_primary = serve(vec![Resp::json(503, r#"{"error":{"message":"primary gpu offline"}}"#)]).await;
    let incompatible_fb = serve(vec![Resp::json(422, r#"{"error":{"message":"unsupported tool schema"}}"#)]).await;
    let err_chain = FallbackClient::new(vec![
        FallbackLeg {
            name: "primary".into(),
            context_tokens: 32768,
            is_local: true,
            client: OpenAiClient::new(&down_primary.url, None, "m0").with_retry_policy(no_retry()),
        },
        FallbackLeg {
            name: "strict-fb".into(),
            context_tokens: 32768,
            is_local: false,
            client: OpenAiClient::new(&incompatible_fb.url, Some("k".into()), "m1").with_retry_policy(no_retry()),
        },
    ]);
    let err = run_model_client(&err_chain, request(), CancellationToken::new()).await.0.unwrap_err();
    let msg = format!("{err:#}");
    assert!(msg.contains("primary gpu offline"), "must preserve primary outage cause: {msg}");
    assert!(msg.contains("unsupported tool schema"), "must include fallback rejection context: {msg}");
}

#[tokio::test]
async fn cloud_fallback_strips_local_reasoning_effort_and_continues_past_fallback_400() {
    let local_primary = serve(vec![Resp::json(503, r#"{"error":{"message":"local down"}}"#)]).await;
    let strict_cloud_1 = serve(vec![Resp::json(422, r#"{"error":{"message":"tool schema unsupported on fb1"}}"#)]).await;
    let cloud_2 = serve(vec![Resp::sse(&[&text_chunk("from-cloud-2"), STOP, DONE])]).await;

    let chain = FallbackClient::new(vec![
        FallbackLeg {
            name: "local".into(),
            context_tokens: 32768,
            is_local: true,
            client: OpenAiClient::new(&local_primary.url, None, "local-m").with_retry_policy(no_retry()),
        },
        FallbackLeg {
            name: "cloud-1".into(),
            context_tokens: 131072,
            is_local: false,
            client: OpenAiClient::new(&strict_cloud_1.url, Some("k1".into()), "c1-m").with_retry_policy(no_retry()),
        },
        FallbackLeg {
            name: "cloud-2".into(),
            context_tokens: 131072,
            is_local: false,
            client: OpenAiClient::new(&cloud_2.url, Some("k2".into()), "c2-m").with_retry_policy(no_retry()),
        },
    ]);

    let mut req = request();
    req.reasoning_effort = Some("minimal".into());
    let (out, _) = run_model_client(&chain, req, CancellationToken::new()).await;
    assert_eq!(out.unwrap().message.content, "from-cloud-2");

    // Local leg received reasoning_effort="minimal"; non-local fallback legs had reasoning_effort stripped!
    let local_json: serde_json::Value = serde_json::from_str(&local_primary.requests.lock().unwrap()[0]).unwrap();
    let fb1_json: serde_json::Value = serde_json::from_str(&strict_cloud_1.requests.lock().unwrap()[0]).unwrap();
    let fb2_json: serde_json::Value = serde_json::from_str(&cloud_2.requests.lock().unwrap()[0]).unwrap();
    assert_eq!(local_json["reasoning_effort"], "minimal");
    assert!(fb1_json.get("reasoning_effort").is_none(), "cloud fallback 1 must omit reasoning_effort: {fb1_json}");
    assert!(fb2_json.get("reasoning_effort").is_none(), "cloud fallback 2 must omit reasoning_effort: {fb2_json}");
}

#[tokio::test]
async fn auto_model_discovers_v1_models_sticks_session_and_caches_within_ttl() {
    let models_json = r#"{
        "object": "list",
        "data": [
            {
                "id": "muse-glimmer-1.5-30b",
                "context_length": 65536,
                "shardio": {
                    "availability_state": "temporarily_unavailable",
                    "class": "reasoning",
                    "supports_tools": true
                }
            },
            {
                "id": "bge-m3",
                "context_length": 8192,
                "shardio": {
                    "availability_state": "available",
                    "class": "embed",
                    "supports_tools": false
                }
            },
            {
                "id": "clef-flash",
                "context_length": 16384,
                "shardio": {
                    "availability_state": "available",
                    "class": "small",
                    "supports_tools": false
                }
            },
            {
                "id": "gemma4-26b-a4b",
                "context_length": 65536,
                "shardio": {
                    "availability_state": "available",
                    "class": "mid",
                    "supports_tools": true
                }
            },
            {
                "id": "qwen4-35b-a3b",
                "context_length": 32768,
                "shardio": {
                    "availability_state": "available",
                    "class": "reasoning",
                    "supports_tools": true
                }
            }
        ]
    }"#;

    let fake = serve(vec![
        Resp::json(200, models_json),
        Resp::sse(&[&text_chunk("turn-1"), STOP, DONE]),
        Resp::sse(&[&text_chunk("turn-2"), STOP, DONE]),
    ])
    .await;

    let client = OpenAiClient::new(&fake.url, Some("sk-auto".into()), "auto")
        .with_retry_policy(no_retry());
    assert_eq!(client.resolved_model(), None);

    let mut req1 = request();
    req1.session_key = Some("sess-a".into());
    let (out1, _) = run_model_client(&client, req1, CancellationToken::new()).await;
    assert_eq!(out1.unwrap().message.content, "turn-1");
    assert_eq!(
        client.resolved_model(),
        Some(("qwen4-35b-a3b".to_string(), Some(32768)))
    );

    // Second turn with the same session_key reuses the cached snapshot (no extra GET /v1/models)
    // and keeps sticky session affinity even when `prefer_models` would prefer another model for new sessions.
    let mut req2 = request();
    req2.session_key = Some("sess-a".into());
    let (out2, _) = run_model_client(&client, req2, CancellationToken::new()).await;
    assert_eq!(out2.unwrap().message.content, "turn-2");

    let heads = fake.headers.lock().unwrap().clone();
    assert_eq!(heads.len(), 3, "expected 1 GET /models + 2 POST /chat/completions: {heads:?}");
    assert!(heads[0].starts_with("get /v1/models ") && heads[0].contains("authorization: bearer sk-auto"));
    assert!(heads[1].starts_with("post /v1/chat/completions ") && heads[1].contains("authorization: bearer sk-auto"));
    assert!(heads[2].starts_with("post /v1/chat/completions "));

    let reqs = fake.requests.lock().unwrap().clone();
    let chat1: serde_json::Value = serde_json::from_str(&reqs[1]).unwrap();
    let chat2: serde_json::Value = serde_json::from_str(&reqs[2]).unwrap();
    assert_eq!(chat1["model"], "qwen4-35b-a3b");
    assert_eq!(chat2["model"], "qwen4-35b-a3b");
}

#[tokio::test]
async fn auto_model_intra_endpoint_failover_cools_failed_candidate_refreshes_once_and_isolates_effort() {
    let models_initial = r#"{
        "data": [
            {"id": "qwen4-35b-a3b", "context_length": 32768, "shardio": {"availability_state": "available", "class": "reasoning", "supports_tools": true}},
            {"id": "gemma4-26b-a4b", "context_length": 65536, "shardio": {"availability_state": "available", "class": "mid", "supports_tools": true}}
        ]
    }"#;
    let effort_refusal = r#"{"error":{"message":"unsupported reasoning_effort 'minimal'; supported levels: low, medium, high"}}"#;

    let fake = serve(vec![
        // 1. Initial GET /v1/models
        Resp::json(200, models_initial),
        // 2. Candidate A (qwen4-35b-a3b) refuses `minimal` -> adapts per-model to `low`...
        Resp::json(400, effort_refusal),
        // 3. ...then fails with 503 on retry (`allow_retries: false` disables transient 503 retries here, or 1 fast retry)
        Resp::json(503, r#"{"error":{"message":"no warm workers for qwen4"}}"#),
        Resp::json(503, r#"{"error":{"message":"no warm workers for qwen4"}}"#),
        // 4. Mid-failover force-refresh GET /v1/models once!
        Resp::json(200, models_initial),
        // 5. Candidate B (gemma4-26b-a4b) receives original `reasoning_effort = "minimal"` (no bleed from A!) and succeeds!
        Resp::sse(&[&text_chunk("served-by-gemma4"), STOP, DONE]),
    ])
    .await;

    let client = OpenAiClient::new(&fake.url, None, "auto").with_retry_policy(fast_retry());
    let mut req = request();
    req.session_key = Some("sess-failover".into());
    req.reasoning_effort = Some("minimal".into());

    let (out, _) = run_model_client(&client, req, CancellationToken::new()).await;
    assert_eq!(out.unwrap().message.content, "served-by-gemma4");
    assert_eq!(
        client.resolved_model(),
        Some(("gemma4-26b-a4b".to_string(), Some(65536)))
    );

    let heads = fake.headers.lock().unwrap().clone();
    let get_count = heads.iter().filter(|h| h.starts_with("get /v1/models ")).count();
    assert_eq!(get_count, 2, "must fetch /v1/models initially and refresh once on 503: {heads:?}");

    let reqs = fake.requests.lock().unwrap().clone();
    let last_chat: serde_json::Value = serde_json::from_str(reqs.last().unwrap()).unwrap();
    assert_eq!(last_chat["model"], "gemma4-26b-a4b");
    assert_eq!(
        last_chat["reasoning_effort"], "minimal",
        "nearest_effort adaptation on candidate A must not bleed into candidate B"
    );
}

#[tokio::test]
async fn auto_model_cross_endpoint_fallback_on_empty_pool_or_401_sets_key_rejected() {
    // 1. Primary "auto" endpoint has 0 "available" models -> seamlessly fails over to `openrouter`.
    let zero_available = r#"{
        "data": [
            {"id": "muse-glimmer-1.5-30b", "shardio": {"availability_state": "temporarily_unavailable", "supports_tools": true}},
            {"id": "bge-m3", "shardio": {"availability_state": "available", "class": "embed", "supports_tools": false}}
        ]
    }"#;
    let primary_empty = serve(vec![Resp::json(200, zero_available)]).await;
    let openrouter = serve(vec![Resp::sse(&[&text_chunk("from-openrouter"), STOP, DONE])]).await;

    let chain = FallbackClient::new(vec![
        FallbackLeg {
            name: "shardio".into(),
            context_tokens: 32768,
            is_local: false,
            client: OpenAiClient::new(&primary_empty.url, Some("sk-shardio".into()), "auto")
                .with_retry_policy(no_retry()),
        },
        FallbackLeg {
            name: "openrouter".into(),
            context_tokens: 131072,
            is_local: false,
            client: OpenAiClient::new(&openrouter.url, Some("sk-or".into()), "qwen/qwen3-coder")
                .with_retry_policy(no_retry()),
        },
    ]);

    let (out, _) = run_model_client(&chain, request(), CancellationToken::new()).await;
    assert_eq!(out.unwrap().message.content, "from-openrouter");
    assert!(chain.key_rejected_legs().is_empty());
    assert_eq!(chain.active_fallback_leg().as_deref(), Some("openrouter"));
    assert_eq!(
        primary_empty.headers.lock().unwrap().len(),
        1,
        "cold primary with 0 available models should fetch /v1/models once and immediately fail over"
    );

    // 2. Auth failure (HTTP 401) on GET /v1/models sets `key_rejected` health notice on FallbackClient and fails over!
    let primary_401 = serve(vec![Resp::json(401, r#"{"error":{"message":"invalid bearer token"}}"#)]).await;
    let openrouter_2 = serve(vec![Resp::sse(&[&text_chunk("from-openrouter-after-401"), STOP, DONE])]).await;
    let auth_chain = FallbackClient::new(vec![
        FallbackLeg {
            name: "shardio".into(),
            context_tokens: 32768,
            is_local: false,
            client: OpenAiClient::new(&primary_401.url, Some("sk-bad".into()), "auto")
                .with_retry_policy(no_retry()),
        },
        FallbackLeg {
            name: "openrouter".into(),
            context_tokens: 131072,
            is_local: false,
            client: OpenAiClient::new(&openrouter_2.url, Some("sk-or".into()), "qwen/qwen3-coder")
                .with_retry_policy(no_retry()),
        },
    ]);

    let (out_auth, _) = run_model_client(&auth_chain, request(), CancellationToken::new()).await;
    assert_eq!(out_auth.unwrap().message.content, "from-openrouter-after-401");
    assert_eq!(auth_chain.key_rejected_legs(), vec!["shardio".to_string()]);
    let notice = auth_chain.health_notice().expect("health notice present");
    assert!(notice.contains("API key rejected on shardio"), "{notice}");
    assert!(notice.contains("serving via fallback `openrouter`"), "{notice}");
}

#[tokio::test]
async fn auto_model_context_overflow_rescues_on_larger_candidate_and_vision_keeps_tier_0_fallback() {
    // 1. Candidate A (32k) hits context-length HTTP 400 -> fails over to healthy Candidate B (131k) and succeeds.
    let models_two_windows = r#"{
        "data": [
            {"id": "qwen4-35b-a3b", "context_length": 32768, "shardio": {"availability_state": "available", "class": "reasoning", "supports_tools": true}},
            {"id": "qwen3.5-long", "context_length": 131072, "shardio": {"availability_state": "available", "class": "mid", "supports_tools": true}}
        ]
    }"#;
    let fake_rescue = serve(vec![
        Resp::json(200, models_two_windows),
        Resp::json(
            400,
            r#"{"error":{"message":"This model's maximum context length is 32768 tokens, and this request is 35000 tokens."}}"#,
        ),
        Resp::sse(&[&text_chunk("rescued-by-131k"), STOP, DONE]),
    ])
    .await;

    let client_rescue = OpenAiClient::new(&fake_rescue.url, None, "auto").with_retry_policy(no_retry());
    let (out, _) = run_model_client(&client_rescue, request(), CancellationToken::new()).await;
    assert_eq!(out.unwrap().message.content, "rescued-by-131k");
    assert_eq!(
        client_rescue.resolved_model(),
        Some(("qwen3.5-long".to_string(), Some(131072)))
    );

    // 2. When NO larger-context candidate exists, updates `resolved_model()` to the smaller candidate's real window
    // and returns `PermanentRequest` so `Agent` compacts immediately.
    let models_only_32k = r#"{
        "data": [
            {"id": "qwen4-35b-a3b", "context_length": 32768, "shardio": {"availability_state": "available", "class": "reasoning", "supports_tools": true}}
        ]
    }"#;
    let fake_perm = serve(vec![
        Resp::json(200, models_only_32k),
        Resp::json(
            400,
            r#"{"error":{"message":"This model's maximum context length is 32768 tokens, and this request is 40460 tokens."}}"#,
        ),
    ])
    .await;
    let client_perm = OpenAiClient::new(&fake_perm.url, None, "auto").with_retry_policy(no_retry());
    let err = run_model_client(&client_perm, request(), CancellationToken::new())
        .await
        .0
        .unwrap_err();
    assert!(format!("{err:#}").contains("maximum context length is 32768"));
    assert_eq!(
        client_perm.resolved_model(),
        Some(("qwen4-35b-a3b".to_string(), Some(32768)))
    );

    // 3. Vision turn when ONLY `supports_vision: false` models exist tries tier-0 text-only model and
    // returns HTTP 400 `PermanentRequest` rather than failing over to a 402 fallback leg.
    let text_only_pool = r#"{
        "data": [
            {"id": "qwen4-35b-a3b", "context_length": 32768, "shardio": {"availability_state": "available", "class": "reasoning", "supports_tools": true, "supports_vision": false}}
        ]
    }"#;
    let primary_text_only = serve(vec![
        Resp::json(200, text_only_pool),
        Resp::json(400, r#"{"error":{"message":"The model 'qwen4-35b-a3b' does not support image input."}}"#),
    ])
    .await;
    let broken_402_fb = serve(vec![Resp::json(402, r#"{"error":{"message":"insufficient credits"}}"#)]).await;
    let vision_chain = FallbackClient::new(vec![
        FallbackLeg {
            name: "shardio".into(),
            context_tokens: 32768,
            is_local: false,
            client: OpenAiClient::new(&primary_text_only.url, Some("sk-1".into()), "auto")
                .with_retry_policy(no_retry()),
        },
        FallbackLeg {
            name: "openrouter".into(),
            context_tokens: 131072,
            is_local: false,
            client: OpenAiClient::new(&broken_402_fb.url, Some("sk-2".into()), "vision-fb")
                .with_retry_policy(no_retry()),
        },
    ]);
    let mut img_req = request();
    img_req.messages.push(Message::user_with_images(
        "describe screenshot",
        vec![omakai_core::ImagePart {
            mime: "image/png".into(),
            data_base64: "iVBORw0KGgo=".into(),
        }],
    ));
    let vision_err = run_model_client(&vision_chain, img_req, CancellationToken::new())
        .await
        .0
        .unwrap_err();
    assert!(
        format!("{vision_err:#}").contains("does not support image input"),
        "expected HTTP 400 unsupported-image error from primary tier-0 model, got: {vision_err:#}"
    );
    assert!(
        broken_402_fb.requests.lock().unwrap().is_empty(),
        "PermanentRequest on primary leg must not fail over to 402 fallback"
    );
}

#[tokio::test]
async fn auto_model_learns_runtime_context_ceiling_per_session_context_and_stale_snapshot_fallback() {
    // 1. `/models` overstates `meta.n_ctx_train = 65536`, while `/chat/completions` returns HTTP 400
    // stating `maximum context length is 32,768 tokens`: `resolved_model` & `resolved_model_for` clamp to 32768
    // and retain that ceiling even after a fresh `/models` refresh!
    let overstated_models = r#"{
        "data": [
            {"id": "local.gguf", "meta": {"n_ctx_train": 65536}},
            {"id": "big-cloud", "context_length": 262144}
        ]
    }"#;
    let fake_ceil = serve(vec![
        Resp::json(200, overstated_models),
        // Large prompt (> 65536) picks `big-cloud` (262144) for sess-big
        Resp::sse(&[&text_chunk("big-ok"), STOP, DONE]),
        // Small prompt with `prefer_models = ["local.gguf"]` picks `local.gguf` (65536) for sess-small
        Resp::sse(&[&text_chunk("small-ok"), STOP, DONE]),
    ])
    .await;

    let per_session_client = OpenAiClient::new(&fake_ceil.url, None, "auto")
        .with_prefer_models(vec!["local.gguf".into()])
        .with_retry_policy(no_retry());
    let mut big_req = request();
    big_req.session_key = Some("sess-big".into());
    big_req.messages.push(Message::user("x".repeat(280_000)));
    let (big_out, _) = run_model_client(&per_session_client, big_req, CancellationToken::new()).await;
    assert_eq!(big_out.unwrap().message.content, "big-ok");
    assert_eq!(
        per_session_client.resolved_model_for(Some("sess-big")),
        Some(("big-cloud".into(), Some(262144)))
    );

    let mut small_req = request();
    small_req.session_key = Some("sess-small".into());
    let (small_out, _) = run_model_client(&per_session_client, small_req, CancellationToken::new()).await;
    assert_eq!(small_out.unwrap().message.content, "small-ok");
    assert_eq!(
        per_session_client.resolved_model_for(Some("sess-small")),
        Some(("local.gguf".into(), Some(65536)))
    );
    assert_eq!(
        per_session_client.resolved_model_for(Some("sess-big")),
        Some(("big-cloud".into(), Some(262144))),
        "Session A's smaller model must not overwrite Session B's 262k context window"
    );

    // Single-model overstated `/models` clamps `resolved_model_for` to 32768 on HTTP 400 and keeps 32768 across TTL refresh:
    let single_overstated = r#"{"data": [{"id": "local.gguf", "meta": {"n_ctx_train": 65536}}]}"#;
    let fake_single = serve(vec![
        Resp::json(200, single_overstated),
        Resp::json(
            400,
            r#"{"error":{"message":"This model's maximum context length is 32,768 tokens, and this request is 40,460 tokens (32,268 in the prompt, 8,192 for the completion)."}}"#,
        ),
        // 1st expired refresh (`warm_auto()`) returns 503 -> stale fallback + arms 10s warm backoff.
        Resp::json(503, r#"{"error":{"message":"catalog temporarily down"}}"#),
        // 2nd expired refresh (`run_model_client`) returns 503 -> stale fallback -> serves chat!
        Resp::json(503, r#"{"error":{"message":"catalog temporarily down"}}"#),
        Resp::sse(&[&text_chunk("retry-with-clamped-max-tokens"), STOP, DONE]),
        // 3rd expired refresh returns fresh 200 OK overstating 65536 -> `apply_ceilings_to_snapshot` keeps 32768!
        Resp::json(200, single_overstated),
        Resp::sse(&[&text_chunk("fresh-refresh-kept-ceiling"), STOP, DONE]),
    ])
    .await;

    let single_client = OpenAiClient::new(&fake_single.url, None, "auto").with_retry_policy(no_retry());
    let mut s_req = request();
    s_req.session_key = Some("sess-local".into());
    let err = run_model_client(&single_client, s_req.clone(), CancellationToken::new())
        .await
        .0
        .unwrap_err();
    assert!(format!("{err:#}").contains("32,768"));
    assert_eq!(
        single_client.resolved_model_for(Some("sess-local")),
        Some(("local.gguf".into(), Some(32768))),
        "HTTP 400 runtime ceiling must clamp overstated /models 65536 down to 32768"
    );

    // Expire snapshot past 60s TTL; warm_auto() hits 503 on GET /v1/models, falls back to stale snapshot, AND sets 10s warm backoff!
    single_client.expire_auto_snapshot_for_test(Duration::from_secs(120));
    let before_warm = fake_single.headers.lock().unwrap().len();
    single_client.warm_auto().await;
    single_client.warm_auto().await;
    assert_eq!(
        fake_single.headers.lock().unwrap().len(),
        before_warm + 1,
        "stale-snapshot fallback in warm_auto() must still arm the 10s negative-cache backoff"
    );
    let (ok_after_stale, _) = run_model_client(&single_client, s_req.clone(), CancellationToken::new()).await;
    assert_eq!(ok_after_stale.unwrap().message.content, "retry-with-clamped-max-tokens");
    assert_eq!(
        single_client.resolved_model_for(Some("sess-local")),
        Some(("local.gguf".into(), Some(32768)))
    );

    // Expire again and serve a fresh 200 OK `/models` that overstates 65536 -> learned 32768 ceiling must survive!
    single_client.expire_auto_snapshot_for_test(Duration::from_secs(120));
    let (ok_after_fresh, _) = run_model_client(&single_client, s_req, CancellationToken::new()).await;
    assert_eq!(ok_after_fresh.unwrap().message.content, "fresh-refresh-kept-ceiling");
    assert_eq!(
        single_client.resolved_model_for(Some("sess-local")),
        Some(("local.gguf".into(), Some(32768)))
    );
    assert_eq!(
        single_client.resolved_model_for(Some("other-session")),
        Some(("local.gguf".into(), Some(32768))),
        "apply_ceilings_to_snapshot must clamp candidates in newly fetched 200 OK /models snapshots"
    );
}

#[tokio::test]
async fn http_504_context_deadline_fails_over_and_auto_fallback_leg_is_not_skipped_on_static_context() {
    // 1. Primary returns `HTTP 504: context deadline exceeded` on a 40k-token prompt.
    // 2. Fallback leg is `model = "auto"` configured with static `context_tokens = 4096` (< 40k),
    //    whose `/v1/models` actually advertises a 262k model!
    // Must classify 504 as FailoverEligible (never PermanentRequest context overflow!) and must NOT skip the `auto` fallback leg.
    let primary_504 = serve(vec![Resp::json(504, r#"{"error":{"message":"context deadline exceeded"}}"#)]).await;
    let backup_auto = serve(vec![
        Resp::json(200, r#"{"data":[{"id":"qwen-262k","context_length":262144}]}"#),
        Resp::sse(&[&text_chunk("rescued-after-504"), STOP, DONE]),
    ])
    .await;

    let chain = FallbackClient::new(vec![
        FallbackLeg {
            name: "primary".into(),
            context_tokens: 131072,
            is_local: false,
            client: OpenAiClient::new(&primary_504.url, Some("sk-1".into()), "fixed-m")
                .with_retry_policy(no_retry()),
        },
        FallbackLeg {
            name: "auto-backup".into(),
            context_tokens: 4096, // intentionally tiny static default
            is_local: false,
            client: OpenAiClient::new(&backup_auto.url, Some("sk-2".into()), "auto")
                .with_retry_policy(no_retry()),
        },
    ]);

    let mut large_req = request();
    large_req.session_key = Some("sess-504".into());
    large_req.messages.push(Message::user("z".repeat(40_000)));
    let (out, _) = run_model_client(&chain, large_req, CancellationToken::new()).await;
    assert_eq!(out.unwrap().message.content, "rescued-after-504");
    assert_eq!(
        chain.resolved_model_for(Some("sess-504")),
        Some(("qwen-262k".into(), Some(262144)))
    );
}

#[tokio::test]
async fn warm_auto_negative_cache_and_non_final_candidate_timeout_slicing() {
    // 1. `warm_auto()` caches failures for 10s so back-to-back `warm_auto()` calls do not stampede or block repeatedly.
    let failing_models = serve(vec![
        Resp::json(503, r#"{"error":{"message":"down"}}"#),
        Resp::json(503, r#"{"error":{"message":"down"}}"#),
    ])
    .await;
    let warm_client = OpenAiClient::new(&failing_models.url, None, "auto");
    warm_client.warm_auto().await;
    warm_client.warm_auto().await;
    assert_eq!(
        failing_models.headers.lock().unwrap().len(),
        1,
        "second warm_auto() within 10s negative-cache window must not re-fetch /models"
    );

    // 2. With a 4s `first_token_timeout` and 2 healthy candidates, hung candidate A is sliced to ~2s (`remaining / 2`)
    // instead of consuming all 4s, leaving time for candidate B to answer within the 4s call deadline!
    let two_models = r#"{
        "data": [
            {"id": "cand-a", "shardio": {"availability_state": "available", "class": "reasoning", "supports_tools": true}},
            {"id": "cand-b", "shardio": {"availability_state": "available", "class": "mid", "supports_tools": true}}
        ]
    }"#;
    let hung_a_then_fast_b = serve(vec![
        Resp::json(200, two_models),
        // Cand A hangs after headers before sending any first token
        Resp {
            status: 200,
            content_type: "text/event-stream",
            headers: vec![],
            steps: vec![Step::Hang],
            drop_before_headers: false,
        },
        // Refresh GET /v1/models after Cand A times out at ~2s
        Resp::json(200, two_models),
        // Cand B answers immediately within the remaining ~2s!
        Resp::sse(&[&text_chunk("cand-b-within-budget"), STOP, DONE]),
    ])
    .await;

    let sliced_client = OpenAiClient::new(&hung_a_then_fast_b.url, None, "auto")
        .with_retry_policy(no_retry())
        .with_first_token_timeout(Duration::from_secs(4));
    let started = Instant::now();
    let (out, _) = run_model_client(&sliced_client, request(), CancellationToken::new()).await;
    assert_eq!(out.unwrap().message.content, "cand-b-within-budget");
    assert!(
        started.elapsed() < Duration::from_secs(4),
        "candidate A must be sliced at ~2s so candidate B finishes inside the 4s call deadline"
    );
}
