mod common;

use common::{Resp, Step, serve, text_chunk};
use omakai_core::{CancellationToken, ChatRequest, Message, ModelClient, ModelEvent, ToolCall, ToolSpec};
use omakai_model::OpenAiClient;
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
    let fake = serve(vec![Resp::sse(&[role, reasoning, &text_chunk("Hel"), &text_chunk("lo ✓"), STOP, DONE])]).await;
    let (out, events) = run(&fake.url, request()).await;
    let out = out.unwrap();
    assert_eq!(out.message, Message::assistant("Hello ✓", vec![]));
    assert_eq!(out.finish_reason, "stop");
    assert!(out.usage.ttft_ms.is_some());
    assert_eq!(
        events,
        vec![ModelEvent::ReasoningDelta("hmm".into()), ModelEvent::TextDelta("Hel".into()), ModelEvent::TextDelta("lo ✓".into())]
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
        steps: vec![
            Step::Bytes(bytes[..cut].to_vec()), Step::Bytes(bytes[cut..].to_vec())
        ],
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
    let (out, _) = run(&url, request()).await;
    let err = format!("{:#}", out.unwrap_err());
    assert!(err.contains("cannot reach") && err.contains("omakai model"), "{err}");
}

#[tokio::test]
async fn cancel_aborts_mid_stream() {
    let fake = serve(vec![Resp { status: 200, content_type: "text/event-stream", steps: vec![Step::Send(text_chunk("first")), Step::Hang] }]).await;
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
    let body = client.request_body(&ChatRequest { messages: vec![Message::user("x")], tools: vec![], max_tokens: None, temperature: None, reasoning_effort: None });
    assert_eq!(body, r#"{"model":"m","messages":[{"role":"user","content":"x"}],"stream":true,"stream_options":{"include_usage":true}}"#);
}

#[tokio::test]
async fn multimodal_user_message_serializes_openai_image_url_parts() {
    let client = OpenAiClient::new("http://127.0.0.1:1/v1", None, "vision-model");
    let img = omakai_core::ImagePart { mime: "image/png".into(), data_base64: "iVBORw0=".into() };
    let body = client.request_body(&ChatRequest {
        messages: vec![Message::system("be brief"), Message::user_with_images("what is this?", vec![img])],
        tools: vec![],
        max_tokens: None,
        temperature: None,
        reasoning_effort: None,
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
        steps: vec![Step::Send(r#"{"error":{"message":"image input is not supported"}}"#.into())],
    }])
    .await;
    let img = omakai_core::ImagePart { mime: "image/png".into(), data_base64: "iVBORw0=".into() };
    let req = ChatRequest {
        messages: vec![Message::user_with_images("describe", vec![img])],
        tools: vec![],
        max_tokens: Some(32),
        temperature: None,
        reasoning_effort: None,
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
        tools: vec![],
        max_tokens: None,
        temperature: None,
        reasoning_effort: None,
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
        steps: vec![Step::Send(r#"{"error":{"message":"input_audio is not supported"}}"#.into())],
    }])
    .await;
    let clip = omakai_core::AudioPart { format: "wav".into(), data_base64: "UklGRg==".into() };
    let req = ChatRequest {
        messages: vec![Message::user_with_audio("listen", vec![clip])],
        tools: vec![],
        max_tokens: Some(32),
        temperature: None,
        reasoning_effort: None,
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
