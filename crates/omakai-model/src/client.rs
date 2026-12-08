//! Streaming client for any OpenAI-compatible `/chat/completions` endpoint.
//!
//! The request carries only standard OpenAI fields. CapyCTL rejects llama.cpp's own
//! (`cache_prompt`, `id_slot`, `slot_id`, `n_probs`) with HTTP 400, and cache hits need
//! none of them: they only need the prompt prefix to be byte-identical between calls.
//! So the body is built from structs with a fixed field order and nothing optional that
//! could come and go between turns.

use anyhow::{Result, anyhow, bail};
use async_trait::async_trait;
use futures::StreamExt;
use omakai_core::{ChatOutcome, ChatRequest, Message, ModelClient, ModelEvent, Role, ToolCall, Usage};
use serde::Serialize;
use serde_json::Value;
use std::collections::BTreeMap;
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

pub struct OpenAiClient {
    url: String,
    api_key: Option<String>,
    model: String,
    http: Result<reqwest::Client, String>,
}

/// Idle read timeout for a single streaming chunk (long enough for cold local prompt prefill).
const READ_TIMEOUT: Duration = Duration::from_secs(180);
/// Cap on a single SSE line buffer (8 MiB) and on non-2xx error response bodies (64 KiB).
const MAX_SSE_LINE_BYTES: usize = 8 * 1024 * 1024;
const MAX_ERROR_BYTES: usize = 64 * 1024;

impl OpenAiClient {
    /// `base_url` ends in `/v1` (a trailing slash is fine); `model` is sent as `model`.
    pub fn new(base_url: &str, api_key: Option<String>, model: &str) -> Self {
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .read_timeout(READ_TIMEOUT)
            .tcp_keepalive(Duration::from_secs(30))
            .build()
            .map_err(|e| e.to_string());
        Self {
            url: format!("{}/chat/completions", base_url.trim_end_matches('/')),
            api_key: api_key.map(|k| k.trim().to_string()).filter(|k| !k.is_empty()),
            model: model.to_string(),
            http,
        }
    }

    /// The exact JSON sent for `request`. Same request, same bytes; appending messages
    /// keeps the earlier bytes as a prefix.
    pub fn request_body(&self, request: &ChatRequest) -> String {
        let body = Body {
            model: &self.model,
            messages: request.messages.iter().map(WireMessage::from).collect(),
            tools: request
                .tools
                .iter()
                .map(|t| WireTool { kind: "function", function: WireToolFn { name: &t.name, description: &t.description, parameters: &t.parameters } })
                .collect(),
            stream: true,
            stream_options: StreamOptions { include_usage: true },
            max_tokens: request.max_tokens,
            temperature: request.temperature,
            reasoning_effort: request.reasoning_effort.as_deref().filter(|e| !e.is_empty()),
        };
        // These types hold only strings, numbers and JSON values: serializing cannot fail.
        serde_json::to_string(&body).unwrap_or_default()
    }

    async fn run(&self, request: ChatRequest, events: mpsc::Sender<ModelEvent>) -> Result<ChatOutcome> {
        let http = self.http.as_ref().map_err(|e| anyhow!("cannot set up the HTTP client: {e}"))?;
        let started = Instant::now();
        let mut call = http.post(&self.url).header("Content-Type", "application/json").header("Accept", "text/event-stream");
        if let Some(key) = &self.api_key {
            call = call.bearer_auth(key);
        }
        let response = call.body(self.request_body(&request)).send().await.map_err(|e| {
            anyhow!(
                "cannot reach the model endpoint at {} ({}). Is a model running? Check with `omakai status`, start one with `omakai model use <recipe>`.",
                self.url,
                root_cause(&e)
            )
        })?;

        let status = response.status();
        let is_json_body = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|ct| ct.to_ascii_lowercase().starts_with("application/json"));
        if !status.is_success() {
            let text = read_capped_text(response, MAX_ERROR_BYTES).await;
            bail!("the model endpoint returned HTTP {}: {}", status.as_u16(), server_message(&text));
        }
        if is_json_body {
            // Some OpenAI proxies return HTTP 200 with `Content-Type: application/json` for errors.
            let text = read_capped_text(response, MAX_ERROR_BYTES).await;
            if let Ok(v) = serde_json::from_str::<Value>(&text)
                && v.get("error").is_some_and(|e| !e.is_null())
            {
                bail!("the model endpoint reported an error: {}", server_message(&text));
            }
            bail!("the model endpoint returned JSON instead of an event stream: {}", server_message(&text));
        }

        let mut acc = Accumulator::default();
        let mut buf: Vec<u8> = Vec::new();
        let mut stream = response.bytes_stream();
        'read: while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|e| anyhow!("the model stream broke off: {}", root_cause(&e)))?;
            buf.extend_from_slice(&chunk);
            // Lines are cut on the newline byte before decoding, so a multi-byte character
            // split across two network chunks is never decoded in halves.
            let mut offset = 0;
            while let Some(rel) = buf[offset..].iter().position(|b| *b == b'\n') {
                let end = offset + rel;
                let line = String::from_utf8_lossy(&buf[offset..end]);
                offset = end + 1;
                let events_out = acc.feed_line(line.trim_end_matches('\r'))?;
                if acc.first_token && acc.ttft_ms.is_none() {
                    acc.ttft_ms = Some(u32::try_from(started.elapsed().as_millis()).unwrap_or(u32::MAX));
                }
                for event in events_out {
                    let _ = events.send(event).await;
                }
                if acc.done {
                    buf.clear();
                    break 'read;
                }
            }
            if offset > 0 {
                buf.drain(..offset);
            }
            if buf.len() > MAX_SSE_LINE_BYTES {
                bail!("the model endpoint sent a line longer than {} bytes without a newline", MAX_SSE_LINE_BYTES);
            }
        }
        if !buf.is_empty() && !acc.done {
            let line = String::from_utf8_lossy(&buf).to_string();
            let events_out = acc.feed_line(line.trim_end_matches(['\n', '\r']))?;
            if acc.first_token && acc.ttft_ms.is_none() {
                acc.ttft_ms = Some(u32::try_from(started.elapsed().as_millis()).unwrap_or(u32::MAX));
            }
            for event in events_out {
                let _ = events.send(event).await;
            }
        }
        acc.finish(u32::try_from(started.elapsed().as_millis()).unwrap_or(u32::MAX))
    }
}

async fn read_capped_text(response: reqwest::Response, max_bytes: usize) -> String {
    let mut stream = response.bytes_stream();
    let mut bytes = Vec::new();
    while let Some(Ok(chunk)) = stream.next().await {
        let take = max_bytes.saturating_sub(bytes.len()).min(chunk.len());
        bytes.extend_from_slice(&chunk[..take]);
        if bytes.len() >= max_bytes {
            break;
        }
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

#[async_trait]
impl ModelClient for OpenAiClient {
    async fn chat(&self, request: ChatRequest, events: mpsc::Sender<ModelEvent>, cancel: CancellationToken) -> Result<ChatOutcome> {
        tokio::select! {
            biased;
            // Dropping `run` drops the response, which closes the connection: the server
            // stops generating.
            _ = cancel.cancelled() => bail!("the model call was cancelled"),
            out = self.run(request, events) => out,
        }
    }
}

#[derive(Serialize)]
struct Body<'a> {
    model: &'a str,
    messages: Vec<WireMessage<'a>>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tools: Vec<WireTool<'a>>,
    stream: bool,
    stream_options: StreamOptions,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_tokens: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    temperature: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning_effort: Option<&'a str>,
}

#[derive(Serialize)]
struct StreamOptions {
    include_usage: bool,
}

/// Field order is the wire order. `content` is always a string, never null, so a message
/// serializes the same way every time it is replayed.
#[derive(Serialize)]
struct WireMessage<'a> {
    role: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_call_id: Option<&'a str>,
    content: &'a str,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tool_calls: Vec<WireCall<'a>>,
}

impl<'a> From<&'a Message> for WireMessage<'a> {
    fn from(m: &'a Message) -> Self {
        Self {
            role: match m.role {
                Role::System => "system",
                Role::User => "user",
                Role::Assistant => "assistant",
                Role::Tool => "tool",
            },
            tool_call_id: m.tool_call_id.as_deref(),
            content: &m.content,
            tool_calls: m
                .tool_calls
                .iter()
                .map(|c| WireCall { id: &c.id, kind: "function", function: WireCallFn { name: &c.name, arguments: &c.arguments } })
                .collect(),
        }
    }
}

#[derive(Serialize)]
struct WireCall<'a> {
    id: &'a str,
    #[serde(rename = "type")]
    kind: &'static str,
    function: WireCallFn<'a>,
}

#[derive(Serialize)]
struct WireCallFn<'a> {
    name: &'a str,
    arguments: &'a str,
}

#[derive(Serialize)]
struct WireTool<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    function: WireToolFn<'a>,
}

#[derive(Serialize)]
struct WireToolFn<'a> {
    name: &'a str,
    description: &'a str,
    parameters: &'a Value,
}

#[derive(Default)]
struct PartialCall {
    id: String,
    name: String,
    arguments: String,
}

/// Folds SSE lines into the final message.
#[derive(Default)]
struct Accumulator {
    text: String,
    calls: BTreeMap<u64, PartialCall>,
    finish_reason: Option<String>,
    usage: Option<Value>,
    timings: Option<Value>,
    done: bool,
    /// Set when the first generated token of any kind arrived (tool-call deltas included).
    first_token: bool,
    ttft_ms: Option<u32>,
}

impl Accumulator {
    /// Handle one line of the stream. Returns the deltas to forward.
    fn feed_line(&mut self, line: &str) -> Result<Vec<ModelEvent>> {
        let Some(data) = line.strip_prefix("data:") else {
            return Ok(vec![]); // blank separators, `event:` lines, `: keep-alive` comments
        };
        let data = data.trim();
        if data == "[DONE]" {
            self.done = true;
            return Ok(vec![]);
        }
        if data.is_empty() {
            return Ok(vec![]);
        }
        let v: Value = serde_json::from_str(data).map_err(|e| anyhow!("the model endpoint sent a line that is not JSON ({e}): {}", clip(data, 200)))?;
        if v.get("error").is_some_and(|e| !e.is_null()) {
            bail!("the model endpoint reported an error mid-stream: {}", server_message(&v.to_string()));
        }
        if let Some(u) = v.get("usage").filter(|u| u.is_object()) {
            self.usage = Some(u.clone());
        }
        if let Some(t) = v.get("timings").filter(|t| t.is_object()) {
            self.timings = Some(t.clone());
        }
        let mut events = vec![];
        let Some(choice) = v.get("choices").and_then(|c| c.get(0)) else {
            return Ok(events);
        };
        if let Some(reason) = choice.get("finish_reason").and_then(Value::as_str) {
            self.finish_reason = Some(reason.to_string());
        }
        let Some(delta) = choice.get("delta") else {
            return Ok(events);
        };
        if let Some(r) = delta.get("reasoning_content").and_then(Value::as_str).filter(|s| !s.is_empty()) {
            self.first_token = true;
            events.push(ModelEvent::ReasoningDelta(r.to_string()));
        }
        if let Some(t) = delta.get("content").and_then(Value::as_str).filter(|s| !s.is_empty()) {
            self.first_token = true;
            self.text.push_str(t);
            events.push(ModelEvent::TextDelta(t.to_string()));
        }
        for (pos, call) in delta.get("tool_calls").and_then(Value::as_array).into_iter().flatten().enumerate() {
            self.first_token = true;
            let incoming_id = call.get("id").and_then(Value::as_str).filter(|s| !s.is_empty());
            let index = match call.get("index").and_then(Value::as_u64) {
                Some(idx) => idx,
                None => {
                    // Some OpenAI-compatible servers omit `index` across separate chunks.
                    // If this chunk carries a brand-new `id`, allocate a new slot rather than
                    // merging its arguments into index 0.
                    let candidate = pos as u64;
                    let collision = incoming_id.is_some_and(|id| {
                        self.calls.get(&candidate).is_some_and(|c| !c.id.is_empty() && c.id != id)
                    });
                    if collision {
                        self.calls.keys().next_back().map_or(0, |k| k.saturating_add(1))
                    } else {
                        candidate
                    }
                }
            };
            let entry = self.calls.entry(index).or_default();
            if let Some(id) = incoming_id
                && entry.id.is_empty()
            {
                entry.id = id.to_string();
            }
            if let Some(f) = call.get("function") {
                if let Some(name) = f.get("name").and_then(Value::as_str).filter(|s| !s.is_empty())
                    && entry.name != name
                {
                    entry.name.push_str(name);
                }
                if let Some(args) = f.get("arguments").and_then(Value::as_str) {
                    entry.arguments.push_str(args);
                }
            }
        }
        Ok(events)
    }

    fn finish(self, total_ms: u32) -> Result<ChatOutcome> {
        if !self.done && self.finish_reason.is_none() {
            bail!("the model stream ended before the answer was complete. The model server may have stopped; check `omakai status`.");
        }
        let tool_calls: Vec<ToolCall> = self
            .calls
            .into_iter()
            .map(|(index, c)| ToolCall { id: if c.id.is_empty() { format!("call_{index}") } else { c.id }, name: c.name, arguments: c.arguments })
            .collect();
        let finish_reason = self.finish_reason.unwrap_or_else(|| if tool_calls.is_empty() { "stop".into() } else { "tool_calls".into() });

        let num = |v: &Option<Value>, path: &[&str]| -> Option<u32> {
            let mut cur = v.as_ref()?;
            for key in path {
                cur = cur.get(key)?;
            }
            cur.as_u64().map(|n| u32::try_from(n).unwrap_or(u32::MAX))
        };
        // llama.cpp: `prompt_n` counts the prompt tokens it had to process, `cache_n` the reused ones.
        let cache_n = num(&self.timings, &["cache_n"]);
        let usage = Usage {
            prompt_tokens: num(&self.usage, &["prompt_tokens"])
                .or_else(|| Some(num(&self.timings, &["prompt_n"])?.saturating_add(cache_n.unwrap_or(0))))
                .unwrap_or(0),
            cached_tokens: num(&self.usage, &["prompt_tokens_details", "cached_tokens"]).or(cache_n).unwrap_or(0),
            completion_tokens: num(&self.usage, &["completion_tokens"]).or_else(|| num(&self.timings, &["predicted_n"])).unwrap_or(0),
            ttft_ms: self.ttft_ms,
            total_ms,
        };
        Ok(ChatOutcome { message: Message::assistant(self.text, tool_calls), usage, finish_reason })
    }
}

/// The human part of an error body: `error.message`, `message`, or the raw text.
fn server_message(body: &str) -> String {
    let parsed: Option<Value> = serde_json::from_str(body).ok();
    let message = parsed.as_ref().and_then(|v| {
        let err = v.get("error")?;
        err.get("message").and_then(Value::as_str).or_else(|| err.as_str()).map(str::to_string)
    });
    let message = message.or_else(|| parsed.as_ref()?.get("message")?.as_str().map(str::to_string));
    match message {
        Some(m) => m,
        None if body.trim().is_empty() => "(no message)".into(),
        None => clip(body.trim(), 500),
    }
}

fn clip(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_string();
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &text[..end])
}

fn root_cause(e: &dyn std::error::Error) -> String {
    let mut cur = e;
    while let Some(next) = cur.source() {
        cur = next;
    }
    cur.to_string()
}
