//! Dynamic `model = "auto"` discovery, capability filtering, ranking, and bounded `/models`
//! pool management for OpenAI-compatible endpoints (including Shardio `/v1/models` extensions
//! and generic `llama-server` / `vllm` / `ollama` / OpenRouter catalogs).

use crate::client::AttemptFailure;
use anyhow::anyhow;
use futures::StreamExt;
use omakai_core::is_auto_model;
use serde_json::Value;
use std::cmp::Ordering;
use std::collections::{BTreeSet, HashMap, VecDeque};
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;

/// Maximum `/models` payload size read from an endpoint (`8 MiB`).
pub const MAX_MODELS_BYTES: usize = 8 * 1024 * 1024;
/// Maximum error body size sampled from a non-2xx `/models` response (`16 KiB`).
const MAX_ERROR_BYTES: usize = 16 * 1024;
/// Cache lifetime for a discovered `/models` snapshot during normal operation.
pub const AUTO_MODELS_TTL: Duration = Duration::from_secs(60);
/// Minimum interval between mid-failover forced `/models` refreshes so concurrent
/// callers never stampede a metered endpoint.
pub const MIN_FORCE_REFRESH_AGE: Duration = Duration::from_secs(2);
/// Per-candidate cooldown after a pre-first-token failure inside an `"auto"` pool.
pub const AUTO_CANDIDATE_COOLDOWN: Duration = Duration::from_secs(30);
/// Maximum distinct model candidates attempted within a single `chat()` call.
pub const MAX_AUTO_CANDIDATE_ATTEMPTS: usize = 4;
/// Per-fetch ceiling for `GET {base_url}/models` during chat execution.
pub const MODELS_FETCH_TIMEOUT: Duration = Duration::from_secs(10);
/// Shorter timeout used by background `ModelClient::warm_auto()`.
pub const WARM_MODELS_FETCH_TIMEOUT: Duration = Duration::from_secs(5);
/// Maximum session-to-model stickiness entries retained per client.
pub const MAX_AUTO_STICKY_SESSIONS: usize = 64;

/// One auto-eligible chat/tool model discovered from `GET {base_url}/models`.
#[derive(Debug, Clone, PartialEq)]
pub struct AutoCandidate {
    pub id: String,
    pub context_tokens: Option<u32>,
    pub image_context_tokens: Option<u32>,
    pub supports_tools: Option<bool>,
    pub supports_vision: Option<bool>,
    /// `3` = reasoning/large/flagship, `2` = mid/chat/code/general/unknown, `1` = small/mini/nano/flash.
    pub class_rank: u8,
    pub tps_p50: Option<f64>,
}

impl AutoCandidate {
    /// Effective context window for a request, choosing `image_context_tokens` on vision turns
    /// and falling back to `default_context_tokens` when `/models` states no window.
    pub fn effective_context_tokens(&self, has_images: bool, default_context_tokens: u32) -> u32 {
        let discovered = if has_images {
            self.image_context_tokens.or(self.context_tokens)
        } else {
            self.context_tokens
        };
        discovered.unwrap_or(default_context_tokens)
    }
}

/// Parsed `/models` catalog: eligible tool-capable chat candidates plus raw entry count.
#[derive(Debug, Clone, PartialEq)]
pub struct ParsedAutoModels {
    pub candidates: Vec<AutoCandidate>,
    pub raw_count: usize,
}

#[derive(Debug, Clone)]
pub(crate) struct AutoModelsSnapshot {
    pub candidates: Vec<AutoCandidate>,
    pub raw_count: usize,
    pub fetched_at: Instant,
}

#[derive(Default)]
pub(crate) struct AutoPoolState {
    pub snapshot: Option<AutoModelsSnapshot>,
    pub last_force_refresh_at: Option<Instant>,
    pub cooldowns: HashMap<String, Instant>,
    pub sticky_by_session: VecDeque<(String, String)>,
    pub last_resolved: Option<(String, Option<u32>)>,
}

impl AutoPoolState {
    pub fn prune_expired_cooldowns(&mut self, now: Instant) {
        self.cooldowns.retain(|_, until| *until > now);
    }

    pub fn sticky_for(&self, session_key: Option<&str>, continuing_turn: bool) -> Option<String> {
        if let Some(key) = session_key.map(str::trim).filter(|s| !s.is_empty()) {
            return self
                .sticky_by_session
                .iter()
                .find(|(k, _)| k == key)
                .map(|(_, model_id)| model_id.clone());
        }
        if continuing_turn {
            return self.last_resolved.as_ref().map(|(id, _)| id.clone());
        }
        None
    }

    pub fn record_success(&mut self, session_key: Option<&str>, cand: &AutoCandidate) {
        self.cooldowns.remove(&cand.id);
        if let Some(key) = session_key.map(str::trim).filter(|s| !s.is_empty()) {
            self.sticky_by_session.retain(|(k, _)| k != key);
            if self.sticky_by_session.len() >= MAX_AUTO_STICKY_SESSIONS {
                self.sticky_by_session.pop_front();
            }
            self.sticky_by_session.push_back((key.to_string(), cand.id.clone()));
        }
        self.last_resolved = Some((cand.id.clone(), cand.context_tokens));
    }

    pub fn sync_warm_resolved(
        &mut self,
        snap: &AutoModelsSnapshot,
        prefer_models: &[String],
        default_context_tokens: u32,
        now: Instant,
    ) {
        self.prune_expired_cooldowns(now);
        if let Some((prev_id, _)) = &self.last_resolved
            && let Some(existing) = snap.candidates.iter().find(|c| c.id == *prev_id)
            && self.cooldowns.get(&existing.id).is_none_or(|&until| now >= until)
        {
            self.last_resolved = Some((existing.id.clone(), existing.context_tokens));
            return;
        }
        let ranked = rank_candidates(
            &snap.candidates,
            prefer_models,
            None,
            &self.cooldowns,
            now,
            0,
            default_context_tokens,
            false,
        );
        if let Some(top) = ranked.first()
            && self.cooldowns.get(&top.id).is_none_or(|&until| now >= until)
        {
            self.last_resolved = Some((top.id.clone(), top.context_tokens));
        } else {
            self.last_resolved = None;
        }
    }
}

pub(crate) struct AutoPool {
    refresh_lock: tokio::sync::Mutex<()>,
    pub state: std::sync::Mutex<AutoPoolState>,
}

pub(crate) struct FetchModelsCtx<'a> {
    pub http: &'a reqwest::Client,
    pub models_url: &'a str,
    pub api_key: Option<&'a str>,
    pub prefer_models: &'a [String],
    pub default_context_tokens: u32,
    pub max_timeout: Duration,
    pub call_deadline: Option<(Duration, Instant)>,
    pub cancel: &'a CancellationToken,
    pub retry_stop: &'a CancellationToken,
}

impl AutoPool {
    pub fn new() -> Self {
        Self {
            refresh_lock: tokio::sync::Mutex::new(()),
            state: std::sync::Mutex::new(AutoPoolState::default()),
        }
    }

    pub fn resolved_model(&self) -> Option<(String, Option<u32>)> {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .last_resolved
            .clone()
    }

    /// Return a cached `/models` snapshot when fresh, or fetch `/models` under `refresh_lock`
    /// so concurrent callers never stampede the endpoint. Returns `(snapshot, fetched_in_this_call)`.
    pub async fn ensure_snapshot(
        &self,
        force: bool,
        ctx: &FetchModelsCtx<'_>,
    ) -> std::result::Result<(AutoModelsSnapshot, bool), AttemptFailure> {
        if ctx.cancel.is_cancelled() || ctx.retry_stop.is_cancelled() {
            return Err(AttemptFailure::Cancelled(anyhow!("the model call was cancelled")));
        }
        if !force {
            let state = self.state.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(snap) = &state.snapshot
                && snap.fetched_at.elapsed() < AUTO_MODELS_TTL
            {
                return Ok((snap.clone(), false));
            }
        }

        let requested_at = Instant::now();
        let (label_timeout, lock_deadline) = compute_fetch_deadline(
            requested_at,
            ctx.models_url,
            ctx.max_timeout,
            ctx.call_deadline,
            ctx.cancel,
            ctx.retry_stop,
        )?;

        let _refresh_guard = tokio::select! {
            biased;
            _ = ctx.cancel.cancelled() => return Err(AttemptFailure::Cancelled(anyhow!("the model call was cancelled"))),
            _ = ctx.retry_stop.cancelled() => return Err(AttemptFailure::Cancelled(anyhow!("the model call was cancelled"))),
            _ = tokio::time::sleep_until(lock_deadline.into()) => {
                return Err(models_timeout_failure(ctx.models_url, label_timeout, ctx.cancel, ctx.retry_stop));
            }
            guard = self.refresh_lock.lock() => guard,
        };

        {
            let state = self.state.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(snap) = &state.snapshot {
                let recently_completed = snap.fetched_at >= requested_at;
                let fresh_enough = if force {
                    recently_completed
                        || state
                            .last_force_refresh_at
                            .is_some_and(|t| t.elapsed() < MIN_FORCE_REFRESH_AGE)
                } else {
                    snap.fetched_at.elapsed() < AUTO_MODELS_TTL
                };
                if fresh_enough {
                    return Ok((snap.clone(), true));
                }
            }
        }

        let snap = fetch_models_bounded(ctx).await?;
        {
            let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
            if force {
                state.last_force_refresh_at = Some(snap.fetched_at);
            }
            state.snapshot = Some(snap.clone());
            if state.last_resolved.is_none() {
                state.sync_warm_resolved(
                    &snap,
                    ctx.prefer_models,
                    ctx.default_context_tokens,
                    snap.fetched_at,
                );
            }
        }
        Ok((snap, true))
    }
}

fn compute_fetch_deadline(
    now: Instant,
    models_url: &str,
    max_timeout: Duration,
    call_deadline: Option<(Duration, Instant)>,
    cancel: &CancellationToken,
    retry_stop: &CancellationToken,
) -> std::result::Result<(Duration, Instant), AttemptFailure> {
    match call_deadline {
        Some((total_timeout, deadline)) => {
            if now >= deadline {
                return Err(models_timeout_failure(models_url, total_timeout, cancel, retry_stop));
            }
            let remaining = deadline.saturating_duration_since(now);
            if remaining <= max_timeout {
                Ok((total_timeout, deadline))
            } else {
                Ok((max_timeout, now + max_timeout))
            }
        }
        None => Ok((max_timeout, now + max_timeout)),
    }
}

fn models_timeout_failure(
    models_url: &str,
    timeout: Duration,
    cancel: &CancellationToken,
    retry_stop: &CancellationToken,
) -> AttemptFailure {
    if cancel.is_cancelled() || retry_stop.is_cancelled() {
        return AttemptFailure::Cancelled(anyhow!("the model call was cancelled"));
    }
    let secs = timeout.as_secs();
    let label = if secs > 0 {
        format!("{secs} s")
    } else {
        format!("{} ms", timeout.as_millis())
    };
    AttemptFailure::FailoverEligible {
        error: anyhow!("the model endpoint at {models_url} did not answer within {label}"),
        auth_rejected: false,
    }
}

async fn fetch_models_bounded(
    ctx: &FetchModelsCtx<'_>,
) -> std::result::Result<AutoModelsSnapshot, AttemptFailure> {
    let now = Instant::now();
    if ctx.cancel.is_cancelled() || ctx.retry_stop.is_cancelled() {
        return Err(AttemptFailure::Cancelled(anyhow!("the model call was cancelled")));
    }
    let (label_timeout, deadline) = compute_fetch_deadline(
        now,
        ctx.models_url,
        ctx.max_timeout,
        ctx.call_deadline,
        ctx.cancel,
        ctx.retry_stop,
    )?;

    let mut req = ctx.http.get(ctx.models_url).header("Accept", "application/json");
    if let Some(key) = ctx.api_key.filter(|k| !k.is_empty()) {
        req = req.bearer_auth(key);
    }

    let sent = tokio::select! {
        biased;
        _ = ctx.cancel.cancelled() => return Err(AttemptFailure::Cancelled(anyhow!("the model call was cancelled"))),
        _ = ctx.retry_stop.cancelled() => return Err(AttemptFailure::Cancelled(anyhow!("the model call was cancelled"))),
        _ = tokio::time::sleep_until(deadline.into()) => {
            return Err(models_timeout_failure(ctx.models_url, label_timeout, ctx.cancel, ctx.retry_stop));
        }
        res = req.send() => res,
    };

    let response = match sent {
        Ok(resp) => resp,
        Err(e) => {
            if ctx.cancel.is_cancelled() || ctx.retry_stop.is_cancelled() {
                return Err(AttemptFailure::Cancelled(anyhow!("the model call was cancelled")));
            }
            return Err(AttemptFailure::FailoverEligible {
                error: anyhow!(
                    "cannot reach the model endpoint at {} ({})",
                    ctx.models_url,
                    crate::client::root_cause(&e)
                ),
                auth_rejected: false,
            });
        }
    };

    let status = response.status();
    if !status.is_success() {
        let mut err_buf = Vec::new();
        let mut stream = response.bytes_stream();
        while err_buf.len() < MAX_ERROR_BYTES {
            let next = tokio::select! {
                biased;
                _ = ctx.cancel.cancelled() => return Err(AttemptFailure::Cancelled(anyhow!("the model call was cancelled"))),
                _ = ctx.retry_stop.cancelled() => return Err(AttemptFailure::Cancelled(anyhow!("the model call was cancelled"))),
                _ = tokio::time::sleep_until(deadline.into()) => break,
                item = stream.next() => item,
            };
            let Some(Ok(chunk)) = next else { break };
            let take = (MAX_ERROR_BYTES - err_buf.len()).min(chunk.len());
            err_buf.extend_from_slice(&chunk[..take]);
        }
        let detail = crate::client::server_message(&String::from_utf8_lossy(&err_buf));
        let auth_rejected = matches!(status.as_u16(), 401 | 403);
        return Err(AttemptFailure::FailoverEligible {
            error: anyhow!(
                "the model endpoint at {} returned HTTP {}: {detail}",
                ctx.models_url,
                status.as_u16()
            ),
            auth_rejected,
        });
    }

    if let Some(content_len) = response.content_length()
        && content_len > MAX_MODELS_BYTES as u64
    {
        return Err(AttemptFailure::FailoverEligible {
            error: anyhow!(
                "the /models response from {} exceeded {MAX_MODELS_BYTES} bytes",
                ctx.models_url
            ),
            auth_rejected: false,
        });
    }

    let mut buf = Vec::new();
    let mut stream = response.bytes_stream();
    loop {
        let next = tokio::select! {
            biased;
            _ = ctx.cancel.cancelled() => return Err(AttemptFailure::Cancelled(anyhow!("the model call was cancelled"))),
            _ = ctx.retry_stop.cancelled() => return Err(AttemptFailure::Cancelled(anyhow!("the model call was cancelled"))),
            _ = tokio::time::sleep_until(deadline.into()) => {
                return Err(models_timeout_failure(ctx.models_url, label_timeout, ctx.cancel, ctx.retry_stop));
            }
            item = stream.next() => item,
        };
        let Some(item) = next else { break };
        let chunk = match item {
            Ok(c) => c,
            Err(e) => {
                if ctx.cancel.is_cancelled() || ctx.retry_stop.is_cancelled() {
                    return Err(AttemptFailure::Cancelled(anyhow!("the model call was cancelled")));
                }
                return Err(AttemptFailure::FailoverEligible {
                    error: anyhow!(
                        "reading /models from {} failed: {}",
                        ctx.models_url,
                        crate::client::root_cause(&e)
                    ),
                    auth_rejected: false,
                });
            }
        };
        if buf.len().saturating_add(chunk.len()) > MAX_MODELS_BYTES {
            return Err(AttemptFailure::FailoverEligible {
                error: anyhow!(
                    "the /models response from {} exceeded {MAX_MODELS_BYTES} bytes",
                    ctx.models_url
                ),
                auth_rejected: false,
            });
        }
        buf.extend_from_slice(&chunk);
    }

    let text = String::from_utf8_lossy(&buf);
    let Some(parsed) = parse_auto_candidates(&text) else {
        return Err(AttemptFailure::FailoverEligible {
            error: anyhow!(
                "the /models endpoint at {} did not return a valid model list",
                ctx.models_url
            ),
            auth_rejected: false,
        });
    };

    Ok(AutoModelsSnapshot {
        candidates: parsed.candidates,
        raw_count: parsed.raw_count,
        fetched_at: Instant::now(),
    })
}

/// Parse an OpenAI-compatible `/models` JSON payload (`{"data": [...]}`, `{"models": [...]}`,
/// or `[...]`) and filter to currently available, tool-capable chat candidates.
pub fn parse_auto_candidates(text: &str) -> Option<ParsedAutoModels> {
    let value: Value = serde_json::from_str(text).ok()?;
    let items = value
        .get("data")
        .and_then(Value::as_array)
        .or_else(|| value.get("models").and_then(Value::as_array))
        .or_else(|| value.as_array())?;

    let raw_count = items.len();
    let mut seen = BTreeSet::new();
    let mut candidates = Vec::new();

    for item in items {
        let id = match item {
            Value::String(s) => s.trim(),
            Value::Object(map) => map
                .get("id")
                .or_else(|| map.get("name"))
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or_default(),
            _ => continue,
        };
        if id.is_empty()
            || id.chars().any(char::is_control)
            || is_auto_model(id)
            || !seen.insert(id.to_string())
        {
            continue;
        }

        let shardio = item.get("shardio");

        // 1. Availability filter (`availability_state` and `status`).
        let availability = shardio
            .and_then(|s| s.get("availability_state"))
            .and_then(Value::as_str)
            .or_else(|| item.get("availability_state").and_then(Value::as_str));
        if let Some(avail) = availability
            && !avail.trim().eq_ignore_ascii_case("available")
        {
            continue;
        }

        let status = shardio
            .and_then(|s| s.get("status"))
            .and_then(Value::as_str)
            .or_else(|| item.get("status").and_then(Value::as_str));
        if let Some(st) = status
            && matches!(
                st.trim().to_ascii_lowercase().as_str(),
                "retired" | "disabled" | "offline" | "unavailable"
            )
        {
            continue;
        }

        // 2. Modality / class filter.
        let class_or_modality = shardio
            .and_then(|s| s.get("class"))
            .and_then(Value::as_str)
            .or_else(|| item.get("class").and_then(Value::as_str))
            .or_else(|| item.get("type").and_then(Value::as_str))
            .or_else(|| item.get("modality").and_then(Value::as_str));
        if let Some(kind) = class_or_modality
            && is_non_chat_class(kind)
        {
            continue;
        }

        if let Some(out_mods) = item
            .get("architecture")
            .and_then(|a| a.get("output_modalities"))
            .and_then(Value::as_array)
            && !out_mods.is_empty()
            && !out_mods
                .iter()
                .filter_map(Value::as_str)
                .any(|m| m.trim().eq_ignore_ascii_case("text"))
        {
            continue;
        }

        // 3. Tool-calling filter.
        let supports_tools = shardio
            .and_then(|s| s.get("supports_tools"))
            .and_then(Value::as_bool)
            .or_else(|| item.get("supports_tools").and_then(Value::as_bool))
            .or_else(|| {
                item.get("supported_parameters")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(Value::as_str)
                            .any(|p| p.trim().eq_ignore_ascii_case("tools"))
                    })
            });
        match supports_tools {
            Some(false) => continue,
            None if looks_like_non_chat_id(id) => continue,
            _ => {}
        }

        // 4. Vision capability.
        let supports_vision = shardio
            .and_then(|s| s.get("image_input"))
            .and_then(|img| img.get("availability_state"))
            .and_then(Value::as_str)
            .map(|s| s.trim().eq_ignore_ascii_case("available"))
            .or_else(|| shardio.and_then(|s| s.get("supports_vision")).and_then(Value::as_bool))
            .or_else(|| item.get("supports_vision").and_then(Value::as_bool))
            .or_else(|| {
                item.get("architecture")
                    .and_then(|a| a.get("input_modalities"))
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter().filter_map(Value::as_str).any(|m| {
                            matches!(m.trim().to_ascii_lowercase().as_str(), "image" | "vision")
                        })
                    })
            });

        // 5. Context window.
        let context_tokens = extract_auto_context_tokens(item);
        let image_context_tokens = shardio
            .and_then(|s| s.get("image_input"))
            .and_then(|img| img.get("context_limit"))
            .and_then(positive_clamped_u32)
            .or(context_tokens);

        // 6. Class & speed tie-breakers.
        let class_rank = match class_or_modality.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
            Some("reasoning" | "large" | "flagship") => 3,
            Some("mid" | "chat" | "code" | "general") => 2,
            Some("small" | "mini" | "nano" | "flash") => 1,
            _ => 2,
        };

        let tps_p50 = shardio
            .and_then(|s| s.get("tps_p50"))
            .and_then(Value::as_f64)
            .filter(|v| v.is_finite() && *v > 0.0);

        candidates.push(AutoCandidate {
            id: id.to_string(),
            context_tokens,
            image_context_tokens,
            supports_tools,
            supports_vision,
            class_rank,
            tps_p50,
        });
    }

    Some(ParsedAutoModels { candidates, raw_count })
}

pub(crate) fn extract_auto_context_tokens(item: &Value) -> Option<u32> {
    item.get("context_length")
        .and_then(positive_clamped_u32)
        .or_else(|| item.get("max_model_len").and_then(positive_clamped_u32))
        .or_else(|| item.get("context_window").and_then(positive_clamped_u32))
        .or_else(|| item.get("max_context_length").and_then(positive_clamped_u32))
        .or_else(|| item.get("input_token_limit").and_then(positive_clamped_u32))
        .or_else(|| {
            item.get("meta")
                .and_then(|m| m.get("n_ctx_train"))
                .and_then(positive_clamped_u32)
        })
        .or_else(|| {
            item.get("shardio")
                .and_then(|s| s.get("context_limit"))
                .and_then(positive_clamped_u32)
        })
}

fn positive_clamped_u32(v: &Value) -> Option<u32> {
    let n = v.as_u64()?;
    if n == 0 {
        return None;
    }
    Some(u32::try_from(n).unwrap_or(u32::MAX))
}

fn is_non_chat_class(raw: &str) -> bool {
    matches!(
        raw.trim().to_ascii_lowercase().as_str(),
        "embed"
            | "embedding"
            | "embeddings"
            | "rerank"
            | "reranker"
            | "moderation"
            | "tts"
            | "asr"
            | "speech"
            | "audio"
            | "image"
            | "image_generation"
    )
}

fn looks_like_non_chat_id(id: &str) -> bool {
    let lower = id.to_ascii_lowercase();
    [
        "embed",
        "bge-",
        "rerank",
        "whisper",
        "tts-",
        "-tts",
        "moderation",
        "dall-e",
        "stable-diffusion",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

/// Rank auto-eligible candidates highest priority first for a given request.
#[allow(clippy::too_many_arguments)]
pub fn rank_candidates(
    candidates: &[AutoCandidate],
    prefer_models: &[String],
    sticky_model: Option<&str>,
    cooldowns: &HashMap<String, Instant>,
    now: Instant,
    estimated_tokens: u32,
    default_context_tokens: u32,
    has_images: bool,
) -> Vec<AutoCandidate> {
    let mut ranked = candidates.to_vec();
    ranked.sort_by(|a, b| {
        cmp_candidates(
            a,
            b,
            prefer_models,
            sticky_model,
            cooldowns,
            now,
            estimated_tokens,
            default_context_tokens,
            has_images,
        )
    });
    ranked
}

#[allow(clippy::too_many_arguments)]
fn cmp_candidates(
    a: &AutoCandidate,
    b: &AutoCandidate,
    prefer_models: &[String],
    sticky_model: Option<&str>,
    cooldowns: &HashMap<String, Instant>,
    now: Instant,
    estimated_tokens: u32,
    default_context_tokens: u32,
    has_images: bool,
) -> Ordering {
    let a_healthy = cooldowns.get(&a.id).is_none_or(|&until| now >= until);
    let b_healthy = cooldowns.get(&b.id).is_none_or(|&until| now >= until);

    let vision_tier = |c: &AutoCandidate| -> u8 {
        if has_images {
            match c.supports_vision {
                Some(true) => 2,
                None => 1,
                Some(false) => 0,
            }
        } else {
            0
        }
    };
    let a_vision = vision_tier(a);
    let b_vision = vision_tier(b);

    let a_eff_ctx = a.effective_context_tokens(has_images, default_context_tokens);
    let b_eff_ctx = b.effective_context_tokens(has_images, default_context_tokens);

    let a_fits = a_eff_ctx == 0 || a_eff_ctx >= estimated_tokens;
    let b_fits = b_eff_ctx == 0 || b_eff_ctx >= estimated_tokens;

    let a_sticky = sticky_model == Some(a.id.as_str());
    let b_sticky = sticky_model == Some(b.id.as_str());

    let pref_idx = |c: &AutoCandidate| -> Option<usize> {
        prefer_models
            .iter()
            .position(|p| p.trim().eq_ignore_ascii_case(&c.id))
    };
    let a_pref = pref_idx(a);
    let b_pref = pref_idx(b);

    let a_tools = a.supports_tools == Some(true);
    let b_tools = b.supports_tools == Some(true);

    b_healthy
        .cmp(&a_healthy)
        .then_with(|| b_vision.cmp(&a_vision))
        .then_with(|| b_fits.cmp(&a_fits))
        .then_with(|| b_sticky.cmp(&a_sticky))
        .then_with(|| match (a_pref, b_pref) {
            (Some(ia), Some(ib)) => ia.cmp(&ib),
            (Some(_), None) => Ordering::Less,
            (None, Some(_)) => Ordering::Greater,
            (None, None) => Ordering::Equal,
        })
        .then_with(|| b_tools.cmp(&a_tools))
        .then_with(|| b.class_rank.cmp(&a.class_rank))
        .then_with(|| b_eff_ctx.cmp(&a_eff_ctx))
        .then_with(|| b.tps_p50.unwrap_or(0.0).total_cmp(&a.tps_p50.unwrap_or(0.0)))
        .then_with(|| a.id.cmp(&b.id))
}

#[cfg(test)]
mod tests {
    use super::*;

    const SHARDIO_MODELS_FIXTURE: &str = r#"{
        "object": "list",
        "data": [
            {
                "id": "muse-glimmer-1.5-30b",
                "object": "model",
                "context_length": 65536,
                "shardio": {
                    "availability_state": "temporarily_unavailable",
                    "class": "reasoning",
                    "supports_tools": true,
                    "supports_vision": false,
                    "context_limit": 65536,
                    "tps_p50": 85.0
                }
            },
            {
                "id": "bge-m3",
                "object": "model",
                "context_length": 8192,
                "shardio": {
                    "availability_state": "available",
                    "class": "embed",
                    "supports_tools": false,
                    "context_limit": 8192
                }
            },
            {
                "id": "qwen3-embedding-8b",
                "object": "model",
                "context_length": 32768,
                "shardio": {
                    "availability_state": "available",
                    "class": "embed",
                    "supports_tools": false,
                    "context_limit": 32768
                }
            },
            {
                "id": "clef-flash",
                "object": "model",
                "context_length": 16384,
                "shardio": {
                    "availability_state": "available",
                    "class": "small",
                    "supports_tools": false,
                    "context_limit": 16384,
                    "tps_p50": 240.0
                }
            },
            {
                "id": "qwen4-35b-a3b",
                "object": "model",
                "context_length": 32768,
                "shardio": {
                    "availability_state": "available",
                    "class": "reasoning",
                    "supports_tools": true,
                    "supports_vision": false,
                    "image_input": {
                        "availability_state": "temporarily_unavailable"
                    },
                    "context_limit": 32768,
                    "tps_p50": 112.5
                }
            }
        ]
    }"#;

    #[test]
    fn shardio_payload_filters_unavailable_embeddings_and_non_tool_models() {
        let parsed = parse_auto_candidates(SHARDIO_MODELS_FIXTURE).expect("valid /v1/models JSON");
        assert_eq!(parsed.raw_count, 5);
        assert_eq!(parsed.candidates.len(), 1);
        let only = &parsed.candidates[0];
        assert_eq!(only.id, "qwen4-35b-a3b");
        assert_eq!(only.context_tokens, Some(32768));
        assert_eq!(only.image_context_tokens, Some(32768));
        assert_eq!(only.supports_tools, Some(true));
        assert_eq!(only.supports_vision, Some(false));
        assert_eq!(only.class_rank, 3);
        assert_eq!(only.tps_p50, Some(112.5));
    }

    #[test]
    fn ranking_honors_stickiness_preferences_class_vision_and_context_window() {
        let payload = r#"{
            "data": [
                {
                    "id": "qwen3.5-9b",
                    "shardio": {
                        "availability_state": "available",
                        "class": "small",
                        "supports_tools": true,
                        "supports_vision": false,
                        "context_limit": 131072,
                        "tps_p50": 180.0
                    }
                },
                {
                    "id": "gemma4-26b-a4b",
                    "shardio": {
                        "availability_state": "available",
                        "class": "mid",
                        "supports_tools": true,
                        "image_input": {
                            "availability_state": "available",
                            "context_limit": 32768
                        },
                        "context_limit": 65536,
                        "tps_p50": 95.0
                    }
                },
                {
                    "id": "qwen4-35b-a3b",
                    "shardio": {
                        "availability_state": "available",
                        "class": "reasoning",
                        "supports_tools": true,
                        "supports_vision": false,
                        "context_limit": 32768,
                        "tps_p50": 110.0
                    }
                }
            ]
        }"#;

        let parsed = parse_auto_candidates(payload).unwrap();
        let now = Instant::now();
        let no_cooldowns = HashMap::new();

        // 1. Default new-session ranking: reasoning > mid > small.
        let default_order: Vec<String> = rank_candidates(
            &parsed.candidates,
            &[],
            None,
            &no_cooldowns,
            now,
            4000,
            32768,
            false,
        )
        .into_iter()
        .map(|c| c.id)
        .collect();
        assert_eq!(
            default_order,
            vec!["qwen4-35b-a3b", "gemma4-26b-a4b", "qwen3.5-9b"]
        );

        // 2. `prefer_models` overrides class tie-break on new sessions.
        let prefs = vec!["GEMMA4-26B-A4B".to_string(), "qwen3.5-9b".to_string()];
        let pref_order: Vec<String> = rank_candidates(
            &parsed.candidates,
            &prefs,
            None,
            &no_cooldowns,
            now,
            4000,
            32768,
            false,
        )
        .into_iter()
        .map(|c| c.id)
        .collect();
        assert_eq!(
            pref_order,
            vec!["gemma4-26b-a4b", "qwen3.5-9b", "qwen4-35b-a3b"]
        );

        // 3. Sticky session beats `prefer_models` and class rank to preserve KV prefix cache.
        let sticky_order: Vec<String> = rank_candidates(
            &parsed.candidates,
            &prefs,
            Some("qwen3.5-9b"),
            &no_cooldowns,
            now,
            4000,
            32768,
            false,
        )
        .into_iter()
        .map(|c| c.id)
        .collect();
        assert_eq!(sticky_order[0], "qwen3.5-9b");

        // 4. Vision turns prefer `supports_vision: true` (tier 2) while keeping `supports_vision: false`
        // at tier 0 fallback rather than dropping them.
        let vision_order: Vec<String> = rank_candidates(
            &parsed.candidates,
            &[],
            Some("qwen4-35b-a3b"),
            &no_cooldowns,
            now,
            4000,
            32768,
            true,
        )
        .into_iter()
        .map(|c| c.id)
        .collect();
        assert_eq!(
            vision_order,
            vec!["gemma4-26b-a4b", "qwen4-35b-a3b", "qwen3.5-9b"]
        );

        // 5. Large prompt (`80_000` estimated tokens) prefers models whose `context_tokens >= estimated_tokens`.
        let large_order: Vec<String> = rank_candidates(
            &parsed.candidates,
            &[],
            Some("qwen4-35b-a3b"),
            &no_cooldowns,
            now,
            80_000,
            32768,
            false,
        )
        .into_iter()
        .map(|c| c.id)
        .collect();
        assert_eq!(large_order[0], "qwen3.5-9b");

        // 6. Cooling models always rank behind healthy models.
        let mut cooldowns = HashMap::new();
        cooldowns.insert("qwen4-35b-a3b".to_string(), now + Duration::from_secs(30));
        let cooled_order: Vec<String> = rank_candidates(
            &parsed.candidates,
            &[],
            Some("qwen4-35b-a3b"),
            &cooldowns,
            now,
            4000,
            32768,
            false,
        )
        .into_iter()
        .map(|c| c.id)
        .collect();
        assert_eq!(
            cooled_order,
            vec!["gemma4-26b-a4b", "qwen3.5-9b", "qwen4-35b-a3b"]
        );
    }

    #[test]
    fn generic_openai_models_payload_works_and_skips_non_chat_ids_and_literal_auto() {
        let generic = r#"{
            "object": "list",
            "data": [
                {"id": "auto", "max_model_len": 32768},
                {"id": "BAAI/bge-large-en-v1.5", "max_model_len": 512},
                {"id": "nomic-embed-text:latest"},
                {"id": "whisper-large-v3"},
                {"id": "kokoro-tts-v1"},
                {"id": "tts-1-hd"},
                {"id": "jina-reranker-v2"},
                {"id": "omni-moderation-latest"},
                {"id": "dall-e-3"},
                {"id": "stable-diffusion-xl"},
                {"id": "retired-chat", "status": "retired"},
                {"id": "audio-only", "architecture": {"output_modalities": ["audio"]}},
                {"id": "Qwen/Qwen3-32B", "max_model_len": 65536},
                {"id": "local-llama.gguf", "meta": {"n_ctx_train": 32768}},
                {
                    "id": "openrouter/vision-coder",
                    "context_length": 131072,
                    "supported_parameters": ["temperature", "tools", "tool_choice"],
                    "architecture": {
                        "input_modalities": ["text", "image"],
                        "output_modalities": ["text"]
                    }
                }
            ]
        }"#;

        let parsed = parse_auto_candidates(generic).unwrap();
        assert_eq!(parsed.raw_count, 15);
        let ids: Vec<&str> = parsed.candidates.iter().map(|c| c.id.as_str()).collect();
        assert_eq!(
            ids,
            vec!["Qwen/Qwen3-32B", "local-llama.gguf", "openrouter/vision-coder"]
        );

        let ranked = rank_candidates(
            &parsed.candidates,
            &[],
            None,
            &HashMap::new(),
            Instant::now(),
            1000,
            32768,
            true,
        );
        // `openrouter/vision-coder` has explicit `supports_vision: Some(true)` and `supports_tools: Some(true)`.
        assert_eq!(ranked[0].id, "openrouter/vision-coder");
        assert_eq!(ranked[0].context_tokens, Some(131072));
        assert_eq!(ranked[0].supports_tools, Some(true));
        assert_eq!(ranked[0].supports_vision, Some(true));
    }
}
