//! Streaming client for any OpenAI-compatible `/chat/completions` endpoint.
//!
//! The request carries only standard OpenAI fields. Keystone rejects llama.cpp's own
//! (`cache_prompt`, `id_slot`, `slot_id`, `n_probs`) with HTTP 400, and cache hits need
//! none of them: they only need the prompt prefix to be byte-identical between calls.
//! So the body is built from structs with a fixed field order and nothing optional that
//! could come and go between turns.

use crate::auto_models::{
    AUTO_CANDIDATE_COOLDOWN, AutoCandidate, AutoModelsSnapshot, AutoPool, FetchModelsCtx,
    MAX_AUTO_CANDIDATE_ATTEMPTS, MODELS_FETCH_TIMEOUT, WARM_FAILURE_COOLDOWN,
    WARM_MODELS_FETCH_TIMEOUT, parse_max_context_from_error, rank_candidates,
};
use anyhow::{Result, anyhow, bail};
use async_trait::async_trait;
use futures::StreamExt;
use omakai_core::{ChatOutcome, ChatRequest, Message, ModelClient, ModelEvent, Role, ToolCall, Usage, is_auto_model};
use serde::Serialize;
use serde_json::Value;
use std::collections::{BTreeMap, HashSet, VecDeque};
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
    models_url: String,
    api_key: Option<String>,
    model: String,
    prefer_models: Vec<String>,
    default_context_tokens: u32,
    auto_pool: Option<AutoPool>,
    http: Result<reqwest::Client, String>,
    /// Thinking level adaptations keyed by `(model_id, asked_effort) -> used_effort` so
    /// adaptation on one model never bleeds into another candidate in `model = "auto"` pools.
    effort: std::sync::Mutex<BTreeMap<(String, String), String>>,
    retry: RetryPolicy,
    /// Optional deadline covering connection, headers, and SSE wait up to the first
    /// valid `choices` delta. Inactive (`None`) on standalone endpoints so slow local
    /// prefill never times out; set on multi-leg fallback chains.
    first_token_timeout: Option<Duration>,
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

/// Default pre-token deadline applied to `FallbackClient` background `prime_only` calls
/// when the primary leg has no shorter `first_token_timeout` configured.
const DEFAULT_PRIME_FIRST_TOKEN_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Clone, Copy)]
struct AttemptOptions {
    allow_retries: bool,
    retry_override: Option<RetryPolicy>,
    max_first_token_timeout: Option<Duration>,
}

impl AttemptOptions {
    const DEFAULT: Self = Self {
        allow_retries: true,
        retry_override: None,
        max_first_token_timeout: None,
    };
}

impl OpenAiClient {
    /// `base_url` ends in `/v1` (a trailing slash is fine); `model` is sent as `model`
    /// (or `"auto"` for dynamic `/models` discovery).
    pub fn new(base_url: &str, api_key: Option<String>, model: &str) -> Self {
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|e| e.to_string());
        let base = base_url.trim_end_matches('/');
        Self {
            url: format!("{base}/chat/completions"),
            models_url: format!("{base}/models"),
            api_key: api_key.filter(|k| !k.is_empty()),
            model: model.to_string(),
            prefer_models: Vec::new(),
            default_context_tokens: crate::provider::FALLBACK_CONTEXT,
            auto_pool: is_auto_model(model).then(AutoPool::new),
            http,
            effort: std::sync::Mutex::new(BTreeMap::new()),
            retry: RetryPolicy::default(),
            first_token_timeout: None,
            retry_stop: CancellationToken::new(),
        }
    }

    /// True when this client resolves models dynamically from `GET {base_url}/models`.
    pub fn is_auto(&self) -> bool {
        self.auto_pool.is_some()
    }

    /// Preferred concrete model IDs consulted in order when `model = "auto"`.
    pub fn with_prefer_models(mut self, prefer_models: Vec<String>) -> Self {
        self.prefer_models = prefer_models;
        self
    }

    /// Fallback context window assumed for `model = "auto"` candidates when `/models`
    /// does not report one.
    pub fn with_default_context_tokens(mut self, context_tokens: u32) -> Self {
        self.default_context_tokens = context_tokens;
        self
    }

    /// Override the pre-stream retry policy (for example shorter delays in tests).
    pub fn with_retry_policy(mut self, retry: RetryPolicy) -> Self {
        self.retry = retry;
        self
    }

    /// Enforce a pre-commitment deadline from call start until the first SSE `choices`
    /// delta arrives. Once the first delta arrives, the stream is committed and this
    /// deadline no longer applies.
    pub fn with_first_token_timeout(mut self, timeout: Duration) -> Self {
        self.first_token_timeout = Some(timeout);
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
        self.request_body_for_model(&self.model, request)
    }

    fn request_body_for_model(&self, model_id: &str, request: &ChatRequest) -> String {
        let body = Body {
            model: model_id,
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

    /// Swap in the level `model_id` was found to take, when the one asked for was refused before.
    fn adapt_for_model(&self, model_id: &str, request: &mut ChatRequest) {
        let Some(effort) = request.reasoning_effort.as_mut() else {
            return;
        };
        let map = self.effort.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(used) = map.get(&(model_id.to_string(), effort.clone())) {
            *effort = used.clone();
        }
    }

    fn timeout_failure(&self, timeout: Duration, cancel: &CancellationToken) -> AttemptFailure {
        if cancel.is_cancelled() || self.retry_stop.is_cancelled() {
            return AttemptFailure::Cancelled(anyhow!("the model call was cancelled"));
        }
        let secs = timeout.as_secs();
        let label = if secs > 0 {
            format!("{secs} s")
        } else {
            format!("{} ms", timeout.as_millis())
        };
        AttemptFailure::FailoverEligible {
            error: anyhow!("the model endpoint at {} did not send a first token within {label}", self.url),
            auth_rejected: false,
        }
    }

    /// Send `body` and wait for a 2xx response, retrying transient HTTP statuses and
    /// pre-response transport drops within `retry_policy`. Once a 2xx response is returned,
    /// streaming begins and no further retries happen.
    #[allow(clippy::too_many_arguments)]
    async fn send_with_retry(
        &self,
        model_id: &str,
        http: &reqwest::Client,
        body: &str,
        media: (bool, bool),
        timing: (Instant, Option<(Duration, Instant)>, bool, RetryPolicy),
        cancel: &CancellationToken,
    ) -> std::result::Result<reqwest::Response, AttemptFailure> {
        let (has_images, has_audio) = media;
        let (started, pre_token, allow_retries, retry_policy) = timing;
        let mut attempt = 0usize;
        loop {
            if cancel.is_cancelled() || self.retry_stop.is_cancelled() {
                return Err(AttemptFailure::Cancelled(anyhow!("the model call was cancelled")));
            }
            if let Some((timeout, deadline)) = pre_token
                && Instant::now() >= deadline
            {
                return Err(self.timeout_failure(timeout, cancel));
            }
            let mut call = http
                .post(&self.url)
                .header("Content-Type", "application/json")
                .header("Accept", "text/event-stream");
            if let Some(key) = &self.api_key {
                call = call.bearer_auth(key);
            }
            let send_fut = call.body(body.to_owned()).send();
            let sent = if let Some((timeout, deadline)) = pre_token {
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => return Err(AttemptFailure::Cancelled(anyhow!("the model call was cancelled"))),
                    _ = self.retry_stop.cancelled() => return Err(AttemptFailure::Cancelled(anyhow!("the model call was cancelled"))),
                    _ = tokio::time::sleep_until(deadline.into()) => return Err(self.timeout_failure(timeout, cancel)),
                    res = send_fut => res,
                }
            } else {
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => return Err(AttemptFailure::Cancelled(anyhow!("the model call was cancelled"))),
                    _ = self.retry_stop.cancelled() => return Err(AttemptFailure::Cancelled(anyhow!("the model call was cancelled"))),
                    res = send_fut => res,
                }
            };

            let (failure, retryable, retry_after, reason) = match sent {
                Ok(response) => {
                    let status = response.status();
                    if status.is_success() {
                        return Ok(response);
                    }
                    let retry_after = parse_retry_after(response.headers());
                    let text = if let Some((timeout, deadline)) = pre_token {
                        tokio::select! {
                            biased;
                            _ = cancel.cancelled() => return Err(AttemptFailure::Cancelled(anyhow!("the model call was cancelled"))),
                            _ = self.retry_stop.cancelled() => return Err(AttemptFailure::Cancelled(anyhow!("the model call was cancelled"))),
                            _ = tokio::time::sleep_until(deadline.into()) => return Err(self.timeout_failure(timeout, cancel)),
                            res = response.text() => res.unwrap_or_default(),
                        }
                    } else {
                        tokio::select! {
                            biased;
                            _ = cancel.cancelled() => return Err(AttemptFailure::Cancelled(anyhow!("the model call was cancelled"))),
                            _ = self.retry_stop.cancelled() => return Err(AttemptFailure::Cancelled(anyhow!("the model call was cancelled"))),
                            res = response.text() => res.unwrap_or_default(),
                        }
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
                    let context_overflow = is_context_length_error(&detail);
                    let retryable = is_transient_status(status) && !context_overflow;
                    let failure = classify_http_failure(status, context_overflow, err);
                    (failure, retryable, retry_after, format!("HTTP {}", status.as_u16()))
                }
                Err(e) => {
                    let retryable = is_transient_transport_error(&e);
                    let cause = root_cause(&e);
                    let err = anyhow!(
                        "cannot reach the model endpoint at {} ({}). Is a model running? Check with `omakai status`, start one with `omakai model use <recipe>`.",
                        self.url,
                        cause
                    );
                    let failure = if e.is_builder() {
                        AttemptFailure::PermanentRequest(err)
                    } else {
                        AttemptFailure::FailoverEligible { error: err, auth_rejected: false }
                    };
                    (failure, retryable, None, cause)
                }
            };

            if cancel.is_cancelled() || self.retry_stop.is_cancelled() {
                return Err(AttemptFailure::Cancelled(failure.into_error()));
            }
            if !allow_retries || !retryable {
                return Err(failure);
            }
            let Some(delay) = retry_policy.next_delay(attempt, started.elapsed(), retry_after) else {
                return Err(failure);
            };
            if let Some((_, deadline)) = pre_token
                && Instant::now() + delay >= deadline
            {
                return Err(failure);
            }
            attempt += 1;
            tracing::warn!(
                model = %model_id,
                attempt,
                max_retries = retry_policy.max_retries,
                delay_ms = delay.as_millis() as u64,
                reason = %reason,
                "transient model endpoint error before stream start; retrying"
            );
            if !delay.is_zero() {
                if let Some((timeout, deadline)) = pre_token {
                    tokio::select! {
                        biased;
                        _ = cancel.cancelled() => return Err(AttemptFailure::Cancelled(anyhow!("the model call was cancelled"))),
                        _ = self.retry_stop.cancelled() => return Err(AttemptFailure::Cancelled(failure.into_error())),
                        _ = tokio::time::sleep_until(deadline.into()) => return Err(self.timeout_failure(timeout, cancel)),
                        _ = tokio::time::sleep(delay) => {}
                    }
                } else {
                    tokio::select! {
                        biased;
                        _ = cancel.cancelled() => return Err(AttemptFailure::Cancelled(anyhow!("the model call was cancelled"))),
                        _ = self.retry_stop.cancelled() => return Err(AttemptFailure::Cancelled(failure.into_error())),
                        _ = tokio::time::sleep(delay) => {}
                    }
                }
            }
        }
    }

    async fn run_classified(
        &self,
        model_id: &str,
        request: &ChatRequest,
        events: mpsc::Sender<ModelEvent>,
        opts: AttemptOptions,
        cancel: &CancellationToken,
    ) -> std::result::Result<ChatOutcome, AttemptFailure> {
        let http = self
            .http
            .as_ref()
            .map_err(|e| AttemptFailure::PermanentRequest(anyhow!("cannot set up the HTTP client: {e}")))?;
        let started = Instant::now();
        let effective_timeout = match (self.first_token_timeout, opts.max_first_token_timeout) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        };
        let pre_token = effective_timeout.map(|d| (d, started + d));
        let retry_policy = opts.retry_override.unwrap_or(self.retry);
        // Serialize once so every pre-stream retry transmits byte-identical JSON, preserving
        // the server's prompt cache.
        let body = self.request_body_for_model(model_id, request);
        let has_images = request.messages.iter().any(|m| !m.images.is_empty());
        let has_audio = request.messages.iter().any(|m| !m.audio.is_empty());
        let response = self
            .send_with_retry(
                model_id,
                http,
                &body,
                (has_images, has_audio),
                (started, pre_token, opts.allow_retries, retry_policy),
                cancel,
            )
            .await?;

        let mut acc = Accumulator::default();
        let mut buf: Vec<u8> = Vec::new();
        let mut stream = response.bytes_stream();
        'read: loop {
            let next_chunk = if !acc.first_token
                && let Some((timeout, deadline)) = pre_token
            {
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => return Err(AttemptFailure::Cancelled(anyhow!("the model call was cancelled"))),
                    _ = self.retry_stop.cancelled() => return Err(AttemptFailure::Cancelled(anyhow!("the model call was cancelled"))),
                    _ = tokio::time::sleep_until(deadline.into()) => return Err(self.timeout_failure(timeout, cancel)),
                    item = stream.next() => item,
                }
            } else if !acc.first_token {
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => return Err(AttemptFailure::Cancelled(anyhow!("the model call was cancelled"))),
                    _ = self.retry_stop.cancelled() => return Err(AttemptFailure::Cancelled(anyhow!("the model call was cancelled"))),
                    item = stream.next() => item,
                }
            } else {
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => return Err(AttemptFailure::Cancelled(anyhow!("the model call was cancelled"))),
                    item = stream.next() => item,
                }
            };
            let Some(chunk) = next_chunk else { break };
            let chunk = match chunk {
                Ok(c) => c,
                Err(e) => {
                    let err = anyhow!("the model stream broke off: {}", root_cause(&e));
                    return Err(classify_stream_failure(err, acc.first_token, cancel, &self.retry_stop));
                }
            };
            buf.extend_from_slice(&chunk);
            // Lines are cut on the newline byte before decoding, so a multi-byte character
            // split across two network chunks is never decoded in halves.
            while let Some(pos) = buf.iter().position(|b| *b == b'\n') {
                let line: Vec<u8> = buf.drain(..=pos).collect();
                let line = String::from_utf8_lossy(&line);
                let events_out = match acc.feed_line(line.trim_end_matches(['\n', '\r'])) {
                    Ok(ev) => ev,
                    Err(e) => return Err(classify_stream_failure(e, acc.first_token, cancel, &self.retry_stop)),
                };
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
            let events_out = match acc.feed_line(line.trim_end_matches(['\n', '\r'])) {
                Ok(ev) => ev,
                Err(e) => return Err(classify_stream_failure(e, acc.first_token, cancel, &self.retry_stop)),
            };
            if acc.first_token && acc.ttft_ms.is_none() {
                acc.ttft_ms = Some(started.elapsed().as_millis() as u32);
            }
            for event in events_out {
                let _ = events.send(event).await;
            }
        }
        let committed = acc.first_token;
        acc.finish(started.elapsed().as_millis() as u32)
            .map_err(|e| classify_stream_failure(e, committed, cancel, &self.retry_stop))
    }

    pub(crate) async fn attempt_chat(
        &self,
        request: ChatRequest,
        events: mpsc::Sender<ModelEvent>,
        cancel: &CancellationToken,
    ) -> std::result::Result<ChatOutcome, AttemptFailure> {
        self.attempt_chat_opts(request, events, cancel, AttemptOptions::DEFAULT).await
    }

    async fn attempt_chat_opts(
        &self,
        request: ChatRequest,
        events: mpsc::Sender<ModelEvent>,
        cancel: &CancellationToken,
        opts: AttemptOptions,
    ) -> std::result::Result<ChatOutcome, AttemptFailure> {
        if cancel.is_cancelled() || self.retry_stop.is_cancelled() {
            return Err(AttemptFailure::Cancelled(anyhow!("the model call was cancelled")));
        }
        if self.auto_pool.is_some() {
            self.attempt_auto_chat(request, events, cancel, opts).await
        } else {
            self.attempt_single_model_chat(&self.model, request, events, cancel, opts).await
        }
    }

    async fn attempt_single_model_chat(
        &self,
        model_id: &str,
        mut request: ChatRequest,
        events: mpsc::Sender<ModelEvent>,
        cancel: &CancellationToken,
        opts: AttemptOptions,
    ) -> std::result::Result<ChatOutcome, AttemptFailure> {
        if cancel.is_cancelled() || self.retry_stop.is_cancelled() {
            return Err(AttemptFailure::Cancelled(anyhow!("the model call was cancelled")));
        }
        self.adapt_for_model(model_id, &mut request);
        let attempt = async {
            let first = self
                .run_classified(model_id, &request, events.clone(), opts, cancel)
                .await;
            // A model whose chat template does not know the thinking level refuses the call
            // before writing anything, and says which levels it takes: use the nearest one,
            // for this call and every later one, so the prompt it has read stays the same.
            let (Err(failure), Some(asked)) = (&first, request.reasoning_effort.clone()) else {
                return first;
            };
            if matches!(failure, AttemptFailure::Cancelled(_) | AttemptFailure::CommittedStream(_))
                || cancel.is_cancelled()
                || self.retry_stop.is_cancelled()
            {
                return first;
            }
            let Some(level) = nearest_effort(&format!("{:#}", failure.error()), &asked) else {
                return first;
            };
            tracing::info!(model = %model_id, asked = %asked, using = %level, "the model does not take this thinking level; using the nearest it supports");
            self.effort
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .insert((model_id.to_string(), asked), level.clone());
            if !opts.allow_retries {
                return first;
            }
            request.reasoning_effort = Some(level);
            self.run_classified(model_id, &request, events, opts, cancel)
                .await
        };
        tokio::select! {
            biased;
            // Dropping the call drops the response, which closes the connection: the server
            // stops generating.
            _ = cancel.cancelled() => Err(AttemptFailure::Cancelled(anyhow!("the model call was cancelled"))),
            out = attempt => out,
        }
    }

    async fn attempt_auto_chat(
        &self,
        request: ChatRequest,
        events: mpsc::Sender<ModelEvent>,
        cancel: &CancellationToken,
        opts: AttemptOptions,
    ) -> std::result::Result<ChatOutcome, AttemptFailure> {
        let pool = self.auto_pool.as_ref().expect("auto_pool exists when auto");
        let http = self
            .http
            .as_ref()
            .map_err(|e| AttemptFailure::PermanentRequest(anyhow!("cannot set up the HTTP client: {e}")))?;

        let call_started = Instant::now();
        let effective_call_timeout = match (self.first_token_timeout, opts.max_first_token_timeout) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        };
        let call_deadline = effective_call_timeout.map(|d| (d, call_started + d));

        let fetch_ctx = FetchModelsCtx {
            http,
            models_url: &self.models_url,
            api_key: self.api_key.as_deref(),
            prefer_models: &self.prefer_models,
            default_context_tokens: self.default_context_tokens,
            max_timeout: MODELS_FETCH_TIMEOUT,
            call_deadline,
            cancel,
            retry_stop: &self.retry_stop,
        };

        let (mut snap, mut fetched_in_call) = pool.ensure_snapshot(false, &fetch_ctx).await?;
        let mut refreshed_in_call = false;

        let estimated_tokens = estimate_request_tokens(&request);
        let has_images = request.messages.iter().any(|m| !m.images.is_empty());
        let session_key = request.session_key.as_deref().map(str::trim).filter(|s| !s.is_empty());
        let continuing_turn = request.messages.last().is_some_and(|m| m.role == Role::Tool);
        let sticky_model = {
            let mut st = pool.state.lock().unwrap_or_else(|p| p.into_inner());
            st.prune_expired_cooldowns(Instant::now());
            st.sticky_for(session_key, continuing_turn)
        };

        let max_attempts = if request.prime_only {
            1
        } else {
            MAX_AUTO_CANDIDATE_ATTEMPTS
        };
        let fast_candidate_retry = RetryPolicy {
            max_retries: 1,
            initial_backoff: Duration::from_millis(250),
            max_backoff: Duration::from_secs(1),
            total_budget: Duration::from_secs(2),
        };

        let mut tried: HashSet<String> = HashSet::new();
        let mut min_context_exclusive: Option<u32> = None;
        let mut last_failover_error: Option<anyhow::Error> = None;
        let mut last_permanent_overflow: Option<(AutoCandidate, anyhow::Error)> = None;

        let pick_candidate = |snap: &AutoModelsSnapshot,
                              tried: &HashSet<String>,
                              allow_cooling: bool,
                              min_ctx: Option<u32>|
         -> Option<(AutoCandidate, bool)> {
            let now = Instant::now();
            let cooldowns = pool.state.lock().unwrap_or_else(|p| p.into_inner()).cooldowns.clone();
            let ranked = rank_candidates(
                &snap.candidates,
                &self.prefer_models,
                sticky_model.as_deref(),
                &cooldowns,
                now,
                estimated_tokens,
                self.default_context_tokens,
                has_images,
            );
            let mut eligible = ranked.into_iter().filter(|c| {
                !tried.contains(&c.id)
                    && min_ctx.is_none_or(|floor| {
                        c.effective_context_tokens(has_images, self.default_context_tokens) > floor
                    })
            });
            let first = eligible.next()?;
            let first_healthy = cooldowns.get(&first.id).is_none_or(|&until| now >= until);
            if !first_healthy && !allow_cooling {
                return None;
            }
            let has_other_healthy =
                eligible.any(|c| cooldowns.get(&c.id).is_none_or(|&until| now >= until));
            Some((first, has_other_healthy))
        };

        for attempt_idx in 0..max_attempts {
            if cancel.is_cancelled() || self.retry_stop.is_cancelled() {
                return Err(AttemptFailure::Cancelled(anyhow!("the model call was cancelled")));
            }
            if let Some((total_timeout, deadline)) = call_deadline
                && Instant::now() >= deadline
            {
                return Err(self.timeout_failure(total_timeout, cancel));
            }

            let mut picked = pick_candidate(
                &snap,
                &tried,
                fetched_in_call || refreshed_in_call,
                min_context_exclusive,
            );
            if picked.is_none() && !refreshed_in_call && (!fetched_in_call || attempt_idx > 0) {
                let (fresh_snap, _) = pool.ensure_snapshot(true, &fetch_ctx).await?;
                snap = fresh_snap;
                refreshed_in_call = true;
                fetched_in_call = true;
                picked = pick_candidate(&snap, &tried, true, min_context_exclusive);
            }

            let Some((mut cand, has_other_healthy)) = picked else {
                break;
            };
            tried.insert(cand.id.clone());

            let is_non_final = has_other_healthy && (attempt_idx + 1 < max_attempts);
            let retry_override = if opts.allow_retries && is_non_final {
                Some(fast_candidate_retry)
            } else {
                opts.retry_override
            };
            let max_first_token_timeout = match call_deadline {
                Some((total_timeout, deadline)) => {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        return Err(self.timeout_failure(total_timeout, cancel));
                    }
                    if is_non_final {
                        Some((remaining / 2).max(Duration::from_secs(2)).min(remaining))
                    } else {
                        Some(remaining)
                    }
                }
                None => opts.max_first_token_timeout,
            };
            let cand_opts = AttemptOptions {
                allow_retries: opts.allow_retries,
                retry_override,
                max_first_token_timeout,
            };

            match self
                .attempt_single_model_chat(&cand.id, request.clone(), events.clone(), cancel, cand_opts)
                .await
            {
                Ok(outcome) => {
                    let mut st = pool.state.lock().unwrap_or_else(|p| p.into_inner());
                    st.record_success(session_key, &cand, has_images);
                    return Ok(outcome);
                }
                Err(AttemptFailure::Cancelled(err)) => {
                    return Err(AttemptFailure::Cancelled(err));
                }
                Err(AttemptFailure::CommittedStream(err)) => {
                    return Err(AttemptFailure::CommittedStream(err));
                }
                Err(AttemptFailure::PermanentRequest(err)) => {
                    let err_str = format!("{err:#}");
                    let is_ctx_err = is_context_length_error(&err_str);
                    if is_ctx_err && let Some(srv_ctx) = parse_max_context_from_error(&err_str) {
                        cand.context_tokens =
                            Some(cand.context_tokens.map_or(srv_ctx, |c| c.min(srv_ctx)));
                        cand.image_context_tokens =
                            Some(cand.image_context_tokens.map_or(srv_ctx, |c| c.min(srv_ctx)));
                        let mut st = pool.state.lock().unwrap_or_else(|p| p.into_inner());
                        st.note_context_ceiling(&cand.id, srv_ctx);
                        if let Some(ref updated) = st.snapshot {
                            snap = updated.clone();
                        }
                    }
                    let cand_eff_ctx =
                        cand.effective_context_tokens(has_images, self.default_context_tokens);
                    if !request.prime_only && (attempt_idx + 1 < max_attempts) && is_ctx_err {
                        let now = Instant::now();
                        let has_larger_healthy = {
                            let st = pool.state.lock().unwrap_or_else(|p| p.into_inner());
                            snap.candidates.iter().any(|other| {
                                !tried.contains(&other.id)
                                    && st
                                        .cooldowns
                                        .get(&other.id)
                                        .is_none_or(|&until| now >= until)
                                    && other.effective_context_tokens(
                                        has_images,
                                        self.default_context_tokens,
                                    ) > cand_eff_ctx
                            })
                        };
                        if has_larger_healthy {
                            tracing::warn!(
                                model = %cand.id,
                                candidate_context_tokens = cand_eff_ctx,
                                "auto model candidate rejected request for context length; failing over to larger-context candidate"
                            );
                            min_context_exclusive = Some(cand_eff_ctx);
                            last_permanent_overflow = Some((cand, err));
                            continue;
                        }
                    }
                    {
                        let mut st = pool.state.lock().unwrap_or_else(|p| p.into_inner());
                        st.record_resolved(session_key, &cand, has_images);
                    }
                    return Err(AttemptFailure::PermanentRequest(err));
                }
                Err(AttemptFailure::FailoverEligible { error, auth_rejected }) => {
                    if auth_rejected {
                        return Err(AttemptFailure::FailoverEligible {
                            error,
                            auth_rejected: true,
                        });
                    }
                    if !request.prime_only {
                        let now = Instant::now();
                        let mut st = pool.state.lock().unwrap_or_else(|p| p.into_inner());
                        st.cooldowns
                            .insert(cand.id.clone(), now + AUTO_CANDIDATE_COOLDOWN);
                    }
                    tracing::warn!(
                        model = %cand.id,
                        reason = %format!("{error:#}"),
                        "auto model candidate failed before first token; cooling down and trying next candidate"
                    );
                    last_failover_error = Some(error);
                    if !refreshed_in_call && !request.prime_only && (attempt_idx + 1 < max_attempts) {
                        match pool.ensure_snapshot(true, &fetch_ctx).await {
                            Ok((fresh_snap, _)) => snap = fresh_snap,
                            Err(AttemptFailure::Cancelled(c)) => {
                                return Err(AttemptFailure::Cancelled(c));
                            }
                            Err(AttemptFailure::FailoverEligible {
                                error: e,
                                auth_rejected: true,
                            }) => {
                                return Err(AttemptFailure::FailoverEligible {
                                    error: e,
                                    auth_rejected: true,
                                });
                            }
                            Err(_) => {}
                        }
                        refreshed_in_call = true;
                        fetched_in_call = true;
                    }
                }
            }
        }

        if let Some(err) = last_failover_error {
            return Err(AttemptFailure::FailoverEligible {
                error: err,
                auth_rejected: false,
            });
        }
        if let Some((cand, err)) = last_permanent_overflow {
            let mut st = pool.state.lock().unwrap_or_else(|p| p.into_inner());
            st.record_resolved(session_key, &cand, has_images);
            return Err(AttemptFailure::PermanentRequest(err));
        }

        Err(AttemptFailure::FailoverEligible {
            error: anyhow!(
                "no tool-capable chat model is currently available at {} ({} model(s) listed)",
                self.models_url,
                snap.raw_count
            ),
            auth_rejected: false,
        })
    }

    /// Test-only hook to simulate TTL expiry on a cached `/models` snapshot without sleeping 60s.
    #[doc(hidden)]
    pub fn expire_auto_snapshot_for_test(&self, age: Duration) {
        if let Some(pool) = &self.auto_pool {
            let mut state = pool.state.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(snap) = &mut state.snapshot {
                snap.fetched_at = Instant::now().checked_sub(age).unwrap_or(snap.fetched_at);
            }
        }
    }
}

#[async_trait]
impl ModelClient for OpenAiClient {
    async fn chat(&self, request: ChatRequest, events: mpsc::Sender<ModelEvent>, cancel: CancellationToken) -> Result<ChatOutcome> {
        self.attempt_chat(request, events, &cancel).await.map_err(AttemptFailure::into_error)
    }

    async fn warm_auto(&self) {
        let Some(pool) = &self.auto_pool else {
            return;
        };
        {
            let now = Instant::now();
            let state = pool.state.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(snap) = &state.snapshot
                && snap.fetched_at.elapsed() < crate::auto_models::AUTO_MODELS_TTL
                && state.last_resolved.is_some()
            {
                return;
            }
            if state.warm_backoff_until.is_some_and(|until| now < until) {
                return;
            }
        }
        let Ok(http) = &self.http else {
            return;
        };
        let cancel = CancellationToken::new();
        let ctx = FetchModelsCtx {
            http,
            models_url: &self.models_url,
            api_key: self.api_key.as_deref(),
            prefer_models: &self.prefer_models,
            default_context_tokens: self.default_context_tokens,
            max_timeout: WARM_MODELS_FETCH_TIMEOUT,
            call_deadline: None,
            cancel: &cancel,
            retry_stop: &self.retry_stop,
        };
        match pool.ensure_snapshot(false, &ctx).await {
            Ok((snap, refreshed)) => {
                let mut state = pool.state.lock().unwrap_or_else(|p| p.into_inner());
                if refreshed {
                    state.warm_backoff_until = None;
                } else if snap.fetched_at.elapsed() >= crate::auto_models::AUTO_MODELS_TTL {
                    state.warm_backoff_until = Some(Instant::now() + WARM_FAILURE_COOLDOWN);
                }
                state.sync_warm_resolved(
                    &snap,
                    &self.prefer_models,
                    self.default_context_tokens,
                    Instant::now(),
                );
            }
            Err(_) => {
                let mut state = pool.state.lock().unwrap_or_else(|p| p.into_inner());
                state.warm_backoff_until = Some(Instant::now() + WARM_FAILURE_COOLDOWN);
            }
        }
    }

    fn resolved_model(&self) -> Option<(String, Option<u32>)> {
        self.auto_pool.as_ref().and_then(AutoPool::resolved_model)
    }

    fn resolved_model_for(&self, session_key: Option<&str>) -> Option<(String, Option<u32>)> {
        self.auto_pool
            .as_ref()
            .and_then(|pool| pool.resolved_model_for(session_key))
    }
}

/// Default cooldown applied to a failed leg in [`FallbackClient`].
pub const DEFAULT_FALLBACK_COOLDOWN: Duration = Duration::from_secs(60);

/// Default consecutive pre-token failures required before [`FallbackClient`] opens a leg's cooldown breaker.
pub const DEFAULT_FAILURE_THRESHOLD: u32 = 3;

const MAX_STICKY_SESSIONS: usize = 64;

pub(crate) enum AttemptFailure {
    Cancelled(anyhow::Error),
    PermanentRequest(anyhow::Error),
    CommittedStream(anyhow::Error),
    FailoverEligible {
        error: anyhow::Error,
        auth_rejected: bool,
    },
}

impl AttemptFailure {
    fn error(&self) -> &anyhow::Error {
        match self {
            Self::Cancelled(e)
            | Self::PermanentRequest(e)
            | Self::CommittedStream(e)
            | Self::FailoverEligible { error: e, .. } => e,
        }
    }

    fn into_error(self) -> anyhow::Error {
        match self {
            Self::Cancelled(e)
            | Self::PermanentRequest(e)
            | Self::CommittedStream(e)
            | Self::FailoverEligible { error: e, .. } => e,
        }
    }
}

fn classify_http_failure(status: reqwest::StatusCode, context_overflow: bool, err: anyhow::Error) -> AttemptFailure {
    if context_overflow {
        return AttemptFailure::PermanentRequest(err);
    }
    match status.as_u16() {
        401 | 403 => AttemptFailure::FailoverEligible { error: err, auth_rejected: true },
        402 | 404 | 408 | 429 | 500 | 502 | 503 | 504 => {
            AttemptFailure::FailoverEligible { error: err, auth_rejected: false }
        }
        s if (300..400).contains(&s) => {
            AttemptFailure::FailoverEligible { error: err, auth_rejected: false }
        }
        _ => AttemptFailure::PermanentRequest(err),
    }
}

fn classify_stream_failure(
    err: anyhow::Error,
    committed: bool,
    cancel: &CancellationToken,
    retry_stop: &CancellationToken,
) -> AttemptFailure {
    if cancel.is_cancelled() || retry_stop.is_cancelled() {
        return AttemptFailure::Cancelled(err);
    }
    if committed {
        return AttemptFailure::CommittedStream(err);
    }
    if is_context_length_error(&format!("{err:#}")) {
        return AttemptFailure::PermanentRequest(err);
    }
    AttemptFailure::FailoverEligible { error: err, auth_rejected: false }
}

/// One leg in an ordered [`FallbackClient`] chain.
pub struct FallbackLeg {
    pub name: String,
    pub context_tokens: u32,
    pub is_local: bool,
    pub client: OpenAiClient,
}

#[derive(Default)]
struct LegHealth {
    consecutive_failures: u32,
    cooled_until: Option<Instant>,
    probe_in_flight: bool,
    key_rejected: bool,
}

impl LegHealth {
    fn is_actively_cooling(&self, now: Instant) -> bool {
        self.probe_in_flight || self.cooled_until.is_some_and(|until| now < until)
    }

    fn is_available(&self, now: Instant) -> bool {
        !self.is_actively_cooling(now)
    }
}

struct FallbackState {
    legs: Vec<LegHealth>,
    sticky_by_session: VecDeque<(String, usize)>,
    last_served_leg: Option<usize>,
}

impl FallbackState {
    fn sticky_for(&self, session_key: Option<&str>) -> usize {
        let Some(key) = session_key.filter(|s| !s.is_empty()) else {
            return 0;
        };
        self.sticky_by_session
            .iter()
            .find(|(k, _)| k == key)
            .map_or(0, |(_, idx)| *idx)
    }

    fn set_sticky(&mut self, session_key: Option<&str>, leg: usize) {
        let Some(key) = session_key.filter(|s| !s.is_empty()) else {
            return;
        };
        self.sticky_by_session.retain(|(k, _)| k != key);
        if leg == 0 {
            return;
        }
        if self.sticky_by_session.len() >= MAX_STICKY_SESSIONS {
            self.sticky_by_session.pop_front();
        }
        self.sticky_by_session.push_back((key.to_string(), leg));
    }
}

struct LegAttemptGuard<'a> {
    client: &'a FallbackClient,
    idx: usize,
    is_probe: bool,
    settled: bool,
}

impl LegAttemptGuard<'_> {
    fn succeed(mut self, session_key: Option<&str>) {
        self.settled = true;
        let mut state = self.client.state.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(health) = state.legs.get_mut(self.idx) {
            health.consecutive_failures = 0;
            health.cooled_until = None;
            health.probe_in_flight = false;
            health.key_rejected = false;
        }
        state.last_served_leg = Some(self.idx);
        state.set_sticky(session_key, self.idx);
    }

    fn fail(mut self, now: Instant, auth_rejected: bool) {
        self.settled = true;
        let mut state = self.client.state.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(health) = state.legs.get_mut(self.idx) {
            health.probe_in_flight = false;
            health.consecutive_failures = health.consecutive_failures.saturating_add(1);
            if auth_rejected {
                health.key_rejected = true;
            }
            let trip_breaker =
                self.is_probe || auth_rejected || health.consecutive_failures >= self.client.failure_threshold;
            if trip_breaker && !self.client.cooldown.is_zero() {
                health.cooled_until = Some(now + self.client.cooldown);
            }
        }
    }

    fn rearm_probe(mut self, now: Instant) {
        self.settled = true;
        if !self.is_probe {
            return;
        }
        let mut state = self.client.state.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(health) = state.legs.get_mut(self.idx) {
            health.probe_in_flight = false;
            if !self.client.cooldown.is_zero() {
                health.cooled_until = Some(now + self.client.cooldown);
            }
        }
    }
}

impl Drop for LegAttemptGuard<'_> {
    fn drop(&mut self) {
        if self.is_probe && !self.settled {
            let mut state = self.client.state.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(health) = state.legs.get_mut(self.idx) {
                health.probe_in_flight = false;
            }
        }
    }
}

/// Ordered multi-endpoint client that fails over strictly before any SSE `choices`
/// delta commits the stream.
pub struct FallbackClient {
    legs: Vec<FallbackLeg>,
    cooldown: Duration,
    failure_threshold: u32,
    retry_stop: CancellationToken,
    skipped_fallbacks: Vec<String>,
    state: std::sync::Mutex<FallbackState>,
}

impl FallbackClient {
    pub fn new(legs: Vec<FallbackLeg>) -> Self {
        let count = legs.len();
        Self {
            legs,
            cooldown: DEFAULT_FALLBACK_COOLDOWN,
            failure_threshold: DEFAULT_FAILURE_THRESHOLD,
            retry_stop: CancellationToken::new(),
            skipped_fallbacks: Vec::new(),
            state: std::sync::Mutex::new(FallbackState {
                legs: (0..count).map(|_| LegHealth::default()).collect(),
                sticky_by_session: VecDeque::new(),
                last_served_leg: None,
            }),
        }
    }

    /// Override the per-leg cooldown duration (used in tests).
    pub fn with_cooldown(mut self, cooldown: Duration) -> Self {
        self.cooldown = cooldown;
        self
    }

    /// Override the consecutive pre-token failures required before opening cooldown.
    pub fn with_failure_threshold(mut self, n: u32) -> Self {
        self.failure_threshold = n.max(1);
        self
    }

    /// Stop failover and pre-stream attempts whenever `stop` is cancelled.
    pub fn with_retry_stop(mut self, stop: CancellationToken) -> Self {
        self.retry_stop = stop;
        self
    }

    /// Record configured fallback legs that were skipped at build time (e.g. missing credentials).
    pub fn with_skipped_fallbacks(mut self, skipped: Vec<String>) -> Self {
        self.skipped_fallbacks = skipped;
        self
    }

    /// Names of legs whose credentials were most recently rejected with HTTP 401/403.
    pub fn key_rejected_legs(&self) -> Vec<String> {
        let state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        self.legs
            .iter()
            .zip(state.legs.iter())
            .filter(|(_, h)| h.key_rejected)
            .map(|(leg, _)| leg.name.clone())
            .collect()
    }

    /// Name of the fallback leg currently serving traffic when the primary is degraded, if any.
    pub fn active_fallback_leg(&self) -> Option<String> {
        let state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        state
            .last_served_leg
            .filter(|&idx| idx > 0)
            .and_then(|idx| self.legs.get(idx))
            .map(|leg| leg.name.clone())
    }

    fn shortest_remaining_secs(state: &FallbackState, now: Instant) -> u64 {
        state
            .legs
            .iter()
            .map(|h| match h.cooled_until {
                Some(until) if until > now => (until.saturating_duration_since(now).as_millis().div_ceil(1000)).max(1) as u64,
                _ => 1,
            })
            .min()
            .unwrap_or(1)
    }

    fn shortest_cooldown_secs(&self, now: Instant) -> u64 {
        let state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        Self::shortest_remaining_secs(&state, now)
    }

    fn candidate_order(
        &self,
        now: Instant,
        continuing_turn: bool,
        session_key: Option<&str>,
    ) -> std::result::Result<Vec<usize>, u64> {
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let n = self.legs.len();
        if n == 0 {
            return Ok(Vec::new());
        }
        if !continuing_turn && state.legs[0].is_available(now) {
            state.set_sticky(session_key, 0);
        }
        let sticky = state.sticky_for(session_key);
        let mut order = Vec::with_capacity(n);
        if sticky < n && state.legs[sticky].is_available(now) {
            order.push(sticky);
        }
        for (idx, health) in state.legs.iter().enumerate().take(n) {
            if idx != sticky && health.is_available(now) {
                order.push(idx);
            }
        }
        if order.is_empty() {
            return Err(Self::shortest_remaining_secs(&state, now));
        }
        Ok(order)
    }

    fn try_acquire_leg(&self, idx: usize, now: Instant) -> Option<LegAttemptGuard<'_>> {
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let health = state.legs.get_mut(idx)?;
        if health.cooled_until.is_none() && !health.probe_in_flight {
            return Some(LegAttemptGuard { client: self, idx, is_probe: false, settled: false });
        }
        if !health.probe_in_flight && health.cooled_until.is_some_and(|until| now >= until) {
            health.probe_in_flight = true;
            return Some(LegAttemptGuard { client: self, idx, is_probe: true, settled: false });
        }
        None
    }

    fn try_acquire_context_rescue_leg(
        &self,
        now: Instant,
        estimated_tokens: u32,
    ) -> Option<(usize, LegAttemptGuard<'_>)> {
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let (idx, (_, health)) = self
            .legs
            .iter()
            .zip(state.legs.iter_mut())
            .enumerate()
            .find(|(_, (leg, health))| {
                health.cooled_until.is_some_and(|until| now < until)
                    && !health.probe_in_flight
                    && (leg.client.is_auto() || leg.context_tokens == 0 || leg.context_tokens >= estimated_tokens)
            })?;
        health.probe_in_flight = true;
        Some((idx, LegAttemptGuard { client: self, idx, is_probe: true, settled: false }))
    }

    fn request_for_leg(&self, leg: &FallbackLeg, request: &ChatRequest) -> ChatRequest {
        let mut req = request.clone();
        if !leg.is_local {
            req.reasoning_effort = None;
        }
        req
    }

    fn decorate_skipped_fallbacks(&self, err: anyhow::Error) -> anyhow::Error {
        if self.skipped_fallbacks.is_empty() {
            err
        } else {
            anyhow!("{err:#} (skipped unavailable fallback endpoints: {})", self.skipped_fallbacks.join(", "))
        }
    }

    fn serving_leg_index(&self) -> Option<usize> {
        self.serving_leg_index_for(None)
    }

    fn serving_leg_index_for(&self, session_key: Option<&str>) -> Option<usize> {
        if self.legs.is_empty() {
            return None;
        }
        let now = Instant::now();
        let state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(key) = session_key.map(str::trim).filter(|s| !s.is_empty()) {
            let sticky = state.sticky_for(Some(key));
            if sticky < self.legs.len()
                && state
                    .legs
                    .get(sticky)
                    .is_some_and(|h| h.is_available(now) && !h.key_rejected)
            {
                return Some(sticky);
            }
        }
        let preferred = state.last_served_leg.unwrap_or(0);
        if preferred < self.legs.len()
            && state
                .legs
                .get(preferred)
                .is_some_and(|h| h.is_available(now) && !h.key_rejected)
        {
            return Some(preferred);
        }
        if let Some((idx, _)) = state
            .legs
            .iter()
            .enumerate()
            .find(|(_, h)| h.is_available(now) && !h.key_rejected)
        {
            return Some(idx);
        }
        Some(0)
    }
}

fn estimate_request_tokens(request: &ChatRequest) -> u32 {
    let mut bytes = 0usize;
    for msg in &request.messages {
        bytes = bytes
            .saturating_add(32)
            .saturating_add(msg.content.len())
            .saturating_add(msg.images.len().saturating_mul(3072))
            .saturating_add(
                msg.audio
                    .iter()
                    .map(|a| (a.data_base64.len() / 24).max(2048))
                    .sum::<usize>(),
            )
            .saturating_add(
                msg.tool_calls
                    .iter()
                    .map(|c| 48 + c.id.len() + c.name.len() + c.arguments.len())
                    .sum::<usize>(),
            )
            .saturating_add(msg.tool_call_id.as_ref().map_or(0, |id| id.len() + 16));
    }
    for tool in &request.tools {
        bytes = bytes
            .saturating_add(32)
            .saturating_add(tool.name.len())
            .saturating_add(tool.description.len())
            .saturating_add(tool.parameters.to_string().len());
    }
    u32::try_from(bytes.div_ceil(4)).unwrap_or(u32::MAX)
}

#[async_trait]
impl ModelClient for FallbackClient {
    fn has_fallbacks(&self) -> bool {
        self.legs.len() > 1
    }

    async fn warm_auto(&self) {
        if let Some(idx) = self.serving_leg_index()
            && let Some(leg) = self.legs.get(idx)
        {
            leg.client.warm_auto().await;
        }
    }

    fn resolved_model(&self) -> Option<(String, Option<u32>)> {
        let idx = self.serving_leg_index()?;
        self.legs.get(idx)?.client.resolved_model()
    }

    fn resolved_model_for(&self, session_key: Option<&str>) -> Option<(String, Option<u32>)> {
        let idx = self.serving_leg_index_for(session_key)?;
        self.legs.get(idx)?.client.resolved_model_for(session_key)
    }

    fn health_notice(&self) -> Option<String> {
        let state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let mut parts = Vec::new();
        if let Some(idx) = state.last_served_leg.filter(|&i| i > 0)
            && let Some(leg) = self.legs.get(idx)
        {
            parts.push(format!("serving via fallback `{}`", leg.name));
        }
        let rejected: Vec<&str> = self
            .legs
            .iter()
            .zip(state.legs.iter())
            .filter(|(_, h)| h.key_rejected)
            .map(|(leg, _)| leg.name.as_str())
            .collect();
        if !rejected.is_empty() {
            parts.push(format!("API key rejected on {}", rejected.join(", ")));
        }
        if !self.skipped_fallbacks.is_empty() {
            parts.push(format!("skipped fallback {}", self.skipped_fallbacks.join(", ")));
        }
        (!parts.is_empty()).then(|| parts.join("; "))
    }

    async fn chat(&self, request: ChatRequest, events: mpsc::Sender<ModelEvent>, cancel: CancellationToken) -> Result<ChatOutcome> {
        if self.legs.is_empty() {
            bail!("no model endpoints are configured in the fallback chain");
        }
        if cancel.is_cancelled() || self.retry_stop.is_cancelled() {
            bail!("the model call was cancelled");
        }
        if request.prime_only {
            {
                let state = self.state.lock().unwrap_or_else(|p| p.into_inner());
                let skip = state.last_served_leg.is_some_and(|i| i != 0)
                    || state.legs.first().is_some_and(|health| {
                        health.consecutive_failures > 0
                            || health.cooled_until.is_some()
                            || health.probe_in_flight
                            || health.key_rejected
                    });
                if skip {
                    return Ok(ChatOutcome {
                        message: Message::assistant(String::new(), Vec::new()),
                        usage: Usage::default(),
                        finish_reason: "stop".into(),
                    });
                }
            }
            let leg = &self.legs[0];
            let req = self.request_for_leg(leg, &request);
            let max_first_token_timeout =
                (self.legs.len() > 1).then_some(DEFAULT_PRIME_FIRST_TOKEN_TIMEOUT);
            return leg
                .client
                .attempt_chat_opts(
                    req,
                    events,
                    &cancel,
                    AttemptOptions {
                        allow_retries: false,
                        retry_override: None,
                        max_first_token_timeout,
                    },
                )
                .await
                .map_err(AttemptFailure::into_error);
        }

        let session_key = request.session_key.as_deref().filter(|s| !s.is_empty());
        let continuing_turn = request.messages.last().is_some_and(|m| m.role == Role::Tool);
        let order = match self.candidate_order(Instant::now(), continuing_turn, session_key) {
            Ok(order) => order,
            Err(retry_secs) => {
                return Err(self.decorate_skipped_fallbacks(anyhow!(
                    "all model endpoints in the fallback chain are cooling down after repeated failures (retry in {retry_secs}s)"
                )));
            }
        };
        let estimated_tokens = estimate_request_tokens(&request);
        let mut last_error: Option<anyhow::Error> = None;
        let mut skipped_context: Vec<String> = Vec::new();
        let mut attempted = 0usize;

        for idx in order {
            if cancel.is_cancelled() || self.retry_stop.is_cancelled() {
                bail!("the model call was cancelled");
            }
            let leg = &self.legs[idx];
            if idx > 0 && !leg.client.is_auto() && leg.context_tokens > 0 && estimated_tokens > leg.context_tokens {
                tracing::warn!(
                    fallback = %leg.name,
                    estimated_tokens,
                    fallback_context_tokens = leg.context_tokens,
                    "skipping fallback endpoint whose context_tokens is smaller than the estimated prompt footprint"
                );
                skipped_context.push(format!("{} ({} tokens < ~{estimated_tokens})", leg.name, leg.context_tokens));
                continue;
            }
            let Some(guard) = self.try_acquire_leg(idx, Instant::now()) else {
                continue;
            };
            attempted += 1;
            let req = self.request_for_leg(leg, &request);

            match leg.client.attempt_chat(req, events.clone(), &cancel).await {
                Ok(outcome) => {
                    guard.succeed(session_key);
                    if idx > 0 {
                        tracing::warn!(
                            primary = %self.legs[0].name,
                            fallback = %leg.name,
                            "model call served via fallback endpoint"
                        );
                    }
                    return Ok(outcome);
                }
                Err(AttemptFailure::Cancelled(err)) => {
                    return Err(err);
                }
                Err(AttemptFailure::CommittedStream(err)) => {
                    guard.rearm_probe(Instant::now());
                    return Err(err);
                }
                Err(AttemptFailure::PermanentRequest(err)) => {
                    if idx > 0 {
                        tracing::warn!(
                            fallback = %leg.name,
                            reason = %format!("{err:#}"),
                            "fallback endpoint rejected request before first token; trying next fallback leg if available"
                        );
                        last_error = Some(match last_error.take() {
                            Some(prev) => anyhow!(
                                "{prev:#}; fallback `{}` rejected the request ({err:#})",
                                leg.name
                            ),
                            None => err,
                        });
                        continue;
                    }
                    return Err(err);
                }
                Err(AttemptFailure::FailoverEligible { error, auth_rejected }) => {
                    guard.fail(Instant::now(), auth_rejected);
                    if auth_rejected {
                        tracing::error!(
                            endpoint = %leg.name,
                            key_rejected = true,
                            "model endpoint rejected its API key (HTTP 401/403); marking key_rejected and failing over if a fallback leg is available"
                        );
                    } else {
                        tracing::warn!(
                            endpoint = %leg.name,
                            reason = %format!("{error:#}"),
                            "model endpoint unavailable before first token; trying next fallback leg if available"
                        );
                    }
                    last_error = Some(error);
                }
            }
        }

        if attempted == 0 && skipped_context.is_empty() {
            let retry_secs = self.shortest_cooldown_secs(Instant::now());
            return Err(self.decorate_skipped_fallbacks(anyhow!(
                "all model endpoints in the fallback chain are cooling down after repeated failures (retry in {retry_secs}s)"
            )));
        }

        // Small-fallback context rescue: when healthy/half-open legs existed (not a total
        // outage) and every one of them was skipped solely because its context window was
        // smaller than `estimated_tokens`, allow one single-shot attempt (without internal
        // retries) on the first cooling leg whose context window fits.
        if attempted == 0 && !skipped_context.is_empty() {
            if cancel.is_cancelled() || self.retry_stop.is_cancelled() {
                bail!("the model call was cancelled");
            }
            if let Some((rescue_idx, guard)) = self.try_acquire_context_rescue_leg(Instant::now(), estimated_tokens) {
                let leg = &self.legs[rescue_idx];
                tracing::warn!(
                    endpoint = %leg.name,
                    estimated_tokens,
                    "all healthy fallback endpoints had smaller context_tokens than prompt; attempting single-shot rescue on cooling leg"
                );
                let req = self.request_for_leg(leg, &request);
                match leg
                    .client
                    .attempt_chat_opts(
                        req,
                        events,
                        &cancel,
                        AttemptOptions {
                            allow_retries: false,
                            retry_override: None,
                            max_first_token_timeout: None,
                        },
                    )
                    .await
                {
                    Ok(outcome) => {
                        guard.succeed(session_key);
                        return Ok(outcome);
                    }
                    Err(AttemptFailure::Cancelled(err)) => {
                        return Err(err);
                    }
                    Err(AttemptFailure::CommittedStream(err)) => {
                        guard.rearm_probe(Instant::now());
                        return Err(err);
                    }
                    Err(AttemptFailure::PermanentRequest(err)) => {
                        return Err(err);
                    }
                    Err(AttemptFailure::FailoverEligible { error, auth_rejected }) => {
                        guard.fail(Instant::now(), auth_rejected);
                        last_error = Some(error);
                    }
                }
            }
        }

        let err = match (last_error, skipped_context.is_empty()) {
            (Some(err), true) => err,
            (Some(err), false) => anyhow!(
                "{err:#} (skipped undersized fallback endpoints: {})",
                skipped_context.join(", ")
            ),
            (None, false) => anyhow!(
                "no fallback endpoint had enough context window for this conversation (skipped: {})",
                skipped_context.join(", ")
            ),
            (None, true) => anyhow!("no model endpoint was available to serve the request"),
        };
        Err(self.decorate_skipped_fallbacks(err))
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
        if let Some(r) = delta
            .get("reasoning_content")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .or_else(|| delta.get("reasoning").and_then(Value::as_str).filter(|s| !s.is_empty()))
        {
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
pub(crate) fn server_message(body: &str) -> String {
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

pub(crate) fn root_cause(e: &dyn std::error::Error) -> String {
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
    if lower.contains("context deadline") || lower.contains("context cancel") {
        return false;
    }
    (lower.contains("context")
        && [
            "context_length_exceeded",
            "maximum context",
            "max context",
            "context length",
            "context size",
            "context window",
            "context limit",
            "exceeds the available context",
            "exceeds context",
            "too many tokens",
        ]
        .iter()
        .any(|needle| lower.contains(needle)))
        || (lower.contains("prompt") && (lower.contains("too long") || lower.contains("too large")))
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

    #[test]
    fn has_fallbacks_is_true_only_when_fallback_chain_has_multiple_legs() {
        let single = OpenAiClient::new("http://127.0.0.1:8080/v1", None, "m");
        assert!(!single.has_fallbacks());

        let one_leg = FallbackClient::new(vec![FallbackLeg {
            name: "primary".into(),
            context_tokens: 32768,
            is_local: true,
            client: OpenAiClient::new("http://127.0.0.1:8080/v1", None, "m"),
        }]);
        assert!(!one_leg.has_fallbacks());

        let two_legs = FallbackClient::new(vec![
            FallbackLeg {
                name: "primary".into(),
                context_tokens: 32768,
                is_local: true,
                client: OpenAiClient::new("http://127.0.0.1:8080/v1", None, "m"),
            },
            FallbackLeg {
                name: "backup".into(),
                context_tokens: 131072,
                is_local: false,
                client: OpenAiClient::new("http://127.0.0.1:8081/v1", Some("sk-test".into()), "m2"),
            },
        ]);
        assert!(two_legs.has_fallbacks());
    }
}
