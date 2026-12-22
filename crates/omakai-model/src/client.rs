//! Streaming client for any OpenAI-compatible `/chat/completions` endpoint.
//!
//! The request carries only standard OpenAI fields. Keystone rejects llama.cpp's own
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

/// Bounded pre-stream retry policy for transient HTTP statuses (`408`, `429`, `502`,
/// `503`, `504`) and pre-response transport drops.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetryPolicy {
    /// Maximum number of retries after the initial attempt (`0` disables retries).
    pub max_retries: usize,
    /// Backoff before the first retry; doubles on each subsequent retry up to `max_backoff`.
    pub initial_backoff: Duration,
    /// Upper bound on exponential backoff. An explicit numeric `Retry-After` header may
    /// exceed this, capped instead to the remaining `total_budget`.
    pub max_backoff: Duration,
    /// Total elapsed window from the start of the call within which retries may be scheduled.
    pub total_budget: Duration,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            max_retries: 3,
            initial_backoff: Duration::from_millis(500),
            max_backoff: Duration::from_secs(4),
            total_budget: Duration::from_secs(15),
        }
    }
}

impl RetryPolicy {
    /// Delay before retry `attempt` (`0` = first retry). Returns `None` once retries are
    /// exhausted or `total_budget` has elapsed.
    pub fn next_delay(&self, attempt: usize, elapsed: Duration, retry_after: Option<Duration>) -> Option<Duration> {
        if attempt >= self.max_retries {
            return None;
        }
        let remaining = self.total_budget.checked_sub(elapsed)?;
        if remaining.is_zero() {
            return None;
        }
        let shift = u32::try_from(attempt).unwrap_or(u32::MAX);
        let factor = 1u32.checked_shl(shift).unwrap_or(u32::MAX);
        let exp = self.initial_backoff.saturating_mul(factor).min(self.max_backoff);
        let desired = retry_after.unwrap_or(exp);
        Some(desired.min(remaining))
    }
}

pub struct OpenAiClient {
    url: String,
    api_key: Option<String>,
    model: String,
    http: Result<reqwest::Client, String>,
    /// The thinking level this model takes in place of the one asked for, once it has
    /// refused that one: `(asked, used)`.
    effort: std::sync::Mutex<Option<(String, String)>>,
    retry: RetryPolicy,
    /// Cancelled by `ModelManager` when the model is stopped or switched away so an
    /// in-flight client fails fast instead of retrying against a stopped server.
    retry_stop: CancellationToken,
}

/// Thinking levels, least first. A model's chat template may accept only some of them.
const EFFORTS: [&str; 7] = ["none", "minimal", "low", "medium", "high", "xhigh", "max"];

/// When `error` is a model refusing the thinking level `asked` and naming the ones it
/// takes, the nearest of those: the next one up, or else the highest below.
pub fn nearest_effort(error: &str, asked: &str) -> Option<String> {
    if !error.contains("reasoning_effort") {
        return None;
    }
    let listed = error.split_once("supported levels:")?.1;
    let rank = |level: &str| EFFORTS.iter().position(|e| *e == level);
    let mut supported: Vec<(usize, String)> = listed
        .split(|c: char| c == ',' || c.is_whitespace())
        .map(|w| w.trim_matches(|c: char| !c.is_ascii_alphabetic()).to_ascii_lowercase())
        .filter_map(|w| rank(&w).map(|r| (r, w)))
        .collect();
    supported.sort();
    let asked_rank = rank(asked.trim())?;
    let level = supported.iter().find(|(r, _)| *r >= asked_rank).or(supported.last())?;
    (level.1 != asked).then(|| level.1.clone())
}

impl OpenAiClient {
    /// `base_url` ends in `/v1` (a trailing slash is fine); `model` is sent as `model`.
    pub fn new(base_url: &str, api_key: Option<String>, model: &str) -> Self {
        let http = reqwest::Client::builder().connect_timeout(Duration::from_secs(10)).build().map_err(|e| e.to_string());
        Self {
            url: format!("{}/chat/completions", base_url.trim_end_matches('/')),
            api_key: api_key.filter(|k| !k.is_empty()),
            model: model.to_string(),
            http,
            effort: std::sync::Mutex::new(None),
            retry: RetryPolicy::default(),
            retry_stop: CancellationToken::new(),
        }
    }

    /// Override the pre-stream retry policy (for example shorter delays in tests).
    pub fn with_retry_policy(mut self, retry: RetryPolicy) -> Self {
        self.retry = retry;
        self
    }

    /// Stop pre-stream retries whenever `stop` is cancelled (for example when
    /// `ModelManager` stops or replaces the active model).
    pub fn with_retry_stop(mut self, stop: CancellationToken) -> Self {
        self.retry_stop = stop;
        self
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

    /// Swap in the level this model was found to take, when the one asked for was refused before.
    fn adapt(&self, request: &mut ChatRequest) {
        let known = self.effort.lock().unwrap_or_else(|p| p.into_inner()).clone();
        if let (Some((asked, used)), Some(effort)) = (known, request.reasoning_effort.as_mut())
            && *effort == asked
        {
            *effort = used;
        }
    }

    /// Send `body` and wait for a 2xx response, retrying transient HTTP statuses and
    /// pre-response transport drops within `self.retry`. Once a 2xx response is returned,
    /// streaming begins and no further retries happen.
    async fn send_with_retry(
        &self,
        http: &reqwest::Client,
        body: &str,
        has_images: bool,
        has_audio: bool,
        started: Instant,
        cancel: &CancellationToken,
    ) -> Result<reqwest::Response> {
        let mut attempt = 0usize;
        loop {
            if cancel.is_cancelled() {
                bail!("the model call was cancelled");
            }
            let mut call = http
                .post(&self.url)
                .header("Content-Type", "application/json")
                .header("Accept", "text/event-stream");
            if let Some(key) = &self.api_key {
                call = call.bearer_auth(key);
            }
            let sent = tokio::select! {
                biased;
                _ = cancel.cancelled() => bail!("the model call was cancelled"),
                res = call.body(body.to_owned()).send() => res,
            };

            let (err, retryable, retry_after, reason) = match sent {
                Ok(response) => {
                    let status = response.status();
                    if status.is_success() {
                        return Ok(response);
                    }
                    let retry_after = parse_retry_after(response.headers());
                    let text = tokio::select! {
                        biased;
                        _ = cancel.cancelled() => bail!("the model call was cancelled"),
                        res = response.text() => res.unwrap_or_default(),
                    };
                    let detail = server_message(&text);
                    let err = if status.as_u16() == 400 && has_images && has_audio {
                        anyhow!(
                            "the model endpoint returned HTTP 400: {detail}. The active model may not support both image and native `input_audio` input; switch models with `omakai model list`."
                        )
                    } else if status.as_u16() == 400 && has_images {
                        anyhow!(
                            "the model endpoint returned HTTP 400: {detail}. The active model may not support image input; switch to a vision-capable model with `omakai model list`."
                        )
                    } else if status.as_u16() == 400 && has_audio {
                        anyhow!(
                            "the model endpoint returned HTTP 400: {detail}. The active model may not support native `input_audio`; switch to an audio-capable model (such as Fish Audio Realtime1-Mini Thinker via `omakai model browse --match fish`)."
                        )
                    } else {
                        anyhow!("the model endpoint returned HTTP {}: {detail}", status.as_u16())
                    };
                    let retryable = is_transient_status(status) && !is_context_length_error(&detail);
                    (err, retryable, retry_after, format!("HTTP {}", status.as_u16()))
                }
                Err(e) => {
                    let retryable = is_transient_transport_error(&e);
                    let cause = root_cause(&e);
                    let err = anyhow!(
                        "cannot reach the model endpoint at {} ({}). Is a model running? Check with `omakai status`, start one with `omakai model use <recipe>`.",
                        self.url,
                        cause
                    );
                    (err, retryable, None, cause)
                }
            };

            if !retryable || self.retry_stop.is_cancelled() {
                return Err(err);
            }
            let Some(delay) = self.retry.next_delay(attempt, started.elapsed(), retry_after) else {
                return Err(err);
            };
            attempt += 1;
            tracing::warn!(
                model = %self.model,
                attempt,
                max_retries = self.retry.max_retries,
                delay_ms = delay.as_millis() as u64,
                reason = %reason,
                "transient model endpoint error before stream start; retrying"
            );
            if !delay.is_zero() {
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => bail!("the model call was cancelled"),
                    _ = self.retry_stop.cancelled() => return Err(err),
                    _ = tokio::time::sleep(delay) => {}
                }
            }
        }
    }

    async fn run(&self, request: &ChatRequest, events: mpsc::Sender<ModelEvent>, cancel: &CancellationToken) -> Result<ChatOutcome> {
        let http = self.http.as_ref().map_err(|e| anyhow!("cannot set up the HTTP client: {e}"))?;
        let started = Instant::now();
        // Serialize once so every pre-stream retry transmits byte-identical JSON, preserving
        // the server's prompt cache.
        let body = self.request_body(request);
        let has_images = request.messages.iter().any(|m| !m.images.is_empty());
        let has_audio = request.messages.iter().any(|m| !m.audio.is_empty());
        let response = self.send_with_retry(http, &body, has_images, has_audio, started, cancel).await?;

        let mut acc = Accumulator::default();
        let mut buf: Vec<u8> = Vec::new();
        let mut stream = response.bytes_stream();
        'read: while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|e| anyhow!("the model stream broke off: {}", root_cause(&e)))?;
            buf.extend_from_slice(&chunk);
            // Lines are cut on the newline byte before decoding, so a multi-byte character
            // split across two network chunks is never decoded in halves.
            while let Some(pos) = buf.iter().position(|b| *b == b'\n') {
                let line: Vec<u8> = buf.drain(..=pos).collect();
                let line = String::from_utf8_lossy(&line);
                let events_out = acc.feed_line(line.trim_end_matches(['\n', '\r']))?;
                if acc.first_token && acc.ttft_ms.is_none() {
                    acc.ttft_ms = Some(started.elapsed().as_millis() as u32);
                }
                for event in events_out {
                    let _ = events.send(event).await;
                }
                if acc.done {
                    break 'read;
                }
            }
        }
        if !buf.is_empty() && !acc.done {
            let line = String::from_utf8_lossy(&buf).to_string();
            for event in acc.feed_line(line.trim_end_matches(['\n', '\r']))? {
                let _ = events.send(event).await;
            }
        }
        acc.finish(started.elapsed().as_millis() as u32)
    }
}

#[async_trait]
impl ModelClient for OpenAiClient {
    async fn chat(&self, mut request: ChatRequest, events: mpsc::Sender<ModelEvent>, cancel: CancellationToken) -> Result<ChatOutcome> {
        self.adapt(&mut request);
        let attempt = async {
            let first = self.run(&request, events.clone(), &cancel).await;
            // A model whose chat template does not know the thinking level refuses the call
            // before writing anything, and says which levels it takes: use the nearest one,
            // for this call and every later one, so the prompt it has read stays the same.
            let (Err(e), Some(asked)) = (&first, request.reasoning_effort.clone()) else { return first };
            let Some(level) = nearest_effort(&format!("{e:#}"), &asked) else { return first };
            tracing::info!(model = %self.model, asked = %asked, using = %level, "the model does not take this thinking level; using the nearest it supports");
            *self.effort.lock().unwrap_or_else(|p| p.into_inner()) = Some((asked, level.clone()));
            request.reasoning_effort = Some(level);
            self.run(&request, events, &cancel).await
        };
        tokio::select! {
            biased;
            // Dropping the call drops the response, which closes the connection: the server
            // stops generating.
            _ = cancel.cancelled() => bail!("the model call was cancelled"),
            out = attempt => out,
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

/// Field order is the wire order. For text-only messages, `content` is always a plain
/// JSON string (never null, never an array), so existing prompt prefixes stay byte-identical.
/// When a user message carries images and/or audio clips, `content` is an OpenAI multimodal
/// parts array with the text first, then any `image_url` parts, then any `input_audio` parts.
#[derive(Serialize)]
struct WireMessage<'a> {
    role: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_call_id: Option<&'a str>,
    content: WireContent<'a>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tool_calls: Vec<WireCall<'a>>,
}

#[derive(Serialize)]
#[serde(untagged)]
enum WireContent<'a> {
    Text(&'a str),
    Parts(Vec<WireContentPart<'a>>),
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum WireContentPart<'a> {
    Text { text: &'a str },
    ImageUrl { image_url: WireImageUrl },
    InputAudio { input_audio: WireInputAudio<'a> },
}

#[derive(Serialize)]
struct WireImageUrl {
    url: String,
}

#[derive(Serialize)]
struct WireInputAudio<'a> {
    data: &'a str,
    format: &'a str,
}

impl<'a> From<&'a Message> for WireMessage<'a> {
    fn from(m: &'a Message) -> Self {
        let content = if m.images.is_empty() && m.audio.is_empty() {
            WireContent::Text(&m.content)
        } else {
            let mut parts = Vec::with_capacity(m.images.len() + m.audio.len() + 1);
            parts.push(WireContentPart::Text { text: &m.content });
            for img in &m.images {
                parts.push(WireContentPart::ImageUrl {
                    image_url: WireImageUrl {
                        url: format!("data:{};base64,{}", img.mime, img.data_base64),
                    },
                });
            }
            for clip in &m.audio {
                parts.push(WireContentPart::InputAudio {
                    input_audio: WireInputAudio { data: &clip.data_base64, format: &clip.format },
                });
            }
            WireContent::Parts(parts)
        };
        Self {
            role: match m.role {
                Role::System => "system",
                Role::User => "user",
                Role::Assistant => "assistant",
                Role::Tool => "tool",
            },
            tool_call_id: m.tool_call_id.as_deref(),
            content,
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
            let index = call.get("index").and_then(Value::as_u64).unwrap_or(pos as u64);
            let entry = self.calls.entry(index).or_default();
            if let Some(id) = call.get("id").and_then(Value::as_str).filter(|s| !s.is_empty())
                && entry.id.is_empty()
            {
                entry.id = id.to_string();
            }
            if let Some(f) = call.get("function") {
                if let Some(name) = f.get("name").and_then(Value::as_str).filter(|s| !s.is_empty())
                    && entry.name.is_empty()
                {
                    entry.name = name.to_string();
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
            cur.as_u64().map(|n| n as u32)
        };
        // llama.cpp: `prompt_n` counts the prompt tokens it had to process, `cache_n` the reused ones.
        let cache_n = num(&self.timings, &["cache_n"]);
        let usage = Usage {
            prompt_tokens: num(&self.usage, &["prompt_tokens"])
                .or_else(|| Some(num(&self.timings, &["prompt_n"])? + cache_n.unwrap_or(0)))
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

fn is_transient_status(status: reqwest::StatusCode) -> bool {
    matches!(status.as_u16(), 408 | 429 | 502 | 503 | 504)
}

fn is_context_length_error(detail: &str) -> bool {
    let lower = detail.to_ascii_lowercase();
    lower.contains("context")
        && ["exceed", "too long", "too large", "maximum context", "context length", "context size"]
            .iter()
            .any(|needle| lower.contains(needle))
}

fn parse_retry_after(headers: &reqwest::header::HeaderMap) -> Option<Duration> {
    let raw = headers.get(reqwest::header::RETRY_AFTER)?.to_str().ok()?.trim();
    let secs: u64 = raw.parse().ok()?;
    Some(Duration::from_secs(secs))
}

fn is_transient_transport_error(err: &reqwest::Error) -> bool {
    if err.is_builder() || err.is_redirect() || err.is_decode() {
        return false;
    }
    if err.is_timeout() {
        return true;
    }
    let mut saw_io = false;
    let mut cur: Option<&(dyn std::error::Error + 'static)> = std::error::Error::source(err);
    while let Some(source) = cur {
        if let Some(io) = source.downcast_ref::<std::io::Error>() {
            match io.kind() {
                std::io::ErrorKind::ConnectionReset
                | std::io::ErrorKind::ConnectionAborted
                | std::io::ErrorKind::BrokenPipe
                | std::io::ErrorKind::UnexpectedEof
                | std::io::ErrorKind::TimedOut
                | std::io::ErrorKind::Interrupted => return true,
                std::io::ErrorKind::ConnectionRefused => return false,
                std::io::ErrorKind::Other if source.source().is_some() => {}
                _ => saw_io = true,
            }
        }
        cur = source.source();
    }
    if saw_io {
        return false;
    }
    // A peer closing the socket before writing an HTTP status line (e.g. hyper's
    // `IncompleteMessage` / closed pooled connection) surfaces as a non-connect request error.
    !err.is_connect() && err.is_request()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retry_policy_backoff_doubles_and_honors_budget_and_retry_after() {
        let p = RetryPolicy {
            max_retries: 3,
            initial_backoff: Duration::from_millis(500),
            max_backoff: Duration::from_secs(4),
            total_budget: Duration::from_secs(15),
        };
        assert_eq!(p.next_delay(0, Duration::ZERO, None), Some(Duration::from_millis(500)));
        assert_eq!(p.next_delay(1, Duration::from_millis(500), None), Some(Duration::from_secs(1)));
        assert_eq!(p.next_delay(2, Duration::from_millis(1500), None), Some(Duration::from_secs(2)));
        assert_eq!(p.next_delay(3, Duration::from_millis(3500), None), None, "retries exhausted");

        // Retry-After overrides exponential backoff and is capped to the remaining budget.
        assert_eq!(p.next_delay(0, Duration::from_secs(1), Some(Duration::from_secs(6))), Some(Duration::from_secs(6)));
        assert_eq!(p.next_delay(0, Duration::from_secs(10), Some(Duration::from_secs(60))), Some(Duration::from_secs(5)));
        assert_eq!(p.next_delay(0, Duration::from_secs(1), Some(Duration::ZERO)), Some(Duration::ZERO));
        assert_eq!(p.next_delay(0, Duration::from_secs(15), Some(Duration::ZERO)), None, "budget elapsed");
    }

    #[test]
    fn parse_retry_after_accepts_numeric_seconds_only() {
        let mut headers = reqwest::header::HeaderMap::new();
        assert_eq!(parse_retry_after(&headers), None);

        headers.insert(reqwest::header::RETRY_AFTER, " 12 ".parse().unwrap());
        assert_eq!(parse_retry_after(&headers), Some(Duration::from_secs(12)));

        headers.insert(reqwest::header::RETRY_AFTER, "0".parse().unwrap());
        assert_eq!(parse_retry_after(&headers), Some(Duration::ZERO));

        headers.insert(reqwest::header::RETRY_AFTER, "Wed, 21 Oct 2015 07:28:00 GMT".parse().unwrap());
        assert_eq!(parse_retry_after(&headers), None);

        headers.insert(reqwest::header::RETRY_AFTER, "-5".parse().unwrap());
        assert_eq!(parse_retry_after(&headers), None);
    }
}
