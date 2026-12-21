//! Deferred read-only `session__recall` tool over dropped SQLite turns (`seq < cut_seq`).
//!
//! Exposed strictly as a deferred tool behind `find_tools` / `call_tool` (never in the
//! fixed 6-tool prompt), scoped strictly to `ctx.session`, returning bounded paginated
//! slices marked untrusted with base64 images and `vault__*` calls/outputs omitted.

use crate::prompt;
use crate::store::Store;
use async_trait::async_trait;
use omakai_core::{Message, RiskDecision, Role, Tool, ToolCall, ToolCtx, ToolOutput, ToolProvider, ToolSpec};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

const DEFAULT_LIMIT: usize = 5;
const MIN_LIMIT: usize = 1;
const MAX_LIMIT: usize = 20;
/// Maximum formatted body characters returned per page (keeps total response within 4,000..=6,000 chars).
const MAX_PAGE_CHARS: usize = 4_800;
const SUMMARY_QUERY_CHARS: usize = 60;
const IMAGE_OMITTED: &str = "[image omitted]";
const VAULT_OMITTED: &str = "[vault output omitted]";

/// Built-in deferred tool provider exposing `session__recall` over the SQLite session store.
#[derive(Clone)]
pub struct SessionRecallProvider {
    store: Arc<Store>,
}

impl SessionRecallProvider {
    pub fn new(store: Arc<Store>) -> Self {
        Self { store }
    }
}

#[async_trait]
impl ToolProvider for SessionRecallProvider {
    async fn tools(&self) -> Vec<Arc<dyn Tool>> {
        vec![Arc::new(SessionRecallTool(self.store.clone()))]
    }
}

struct SessionRecallTool(Arc<Store>);

struct RecallArgs {
    query: Option<String>,
    before_seq: Option<i64>,
    offset: usize,
    limit: usize,
}

impl RecallArgs {
    fn parse(args: &Value) -> Result<Self, String> {
        let map = match args {
            Value::Object(map) => map,
            Value::Null => {
                return Ok(Self { query: None, before_seq: None, offset: 0, limit: DEFAULT_LIMIT });
            }
            _ => return Err("Arguments for session__recall must be a JSON object.".into()),
        };

        let query = match map.get("query") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) => {
                let trimmed = s.trim();
                (!trimmed.is_empty()).then(|| trimmed.to_string())
            }
            Some(_) => return Err("`query` must be a string.".into()),
        };

        let before_seq = match map.get("before_seq") {
            None | Some(Value::Null) => None,
            Some(Value::Number(n)) => match n.as_i64() {
                Some(v) => Some(v),
                None => return Err("`before_seq` must be an integer.".into()),
            },
            Some(_) => return Err("`before_seq` must be an integer.".into()),
        };

        let offset = match map.get("offset") {
            None | Some(Value::Null) => 0,
            Some(Value::Number(n)) => match n.as_u64() {
                Some(v) => usize::try_from(v).unwrap_or(usize::MAX),
                None => return Err("`offset` must be a non-negative integer.".into()),
            },
            Some(_) => return Err("`offset` must be a non-negative integer.".into()),
        };

        let limit = match map.get("limit") {
            None | Some(Value::Null) => DEFAULT_LIMIT,
            Some(Value::Number(n)) => match n.as_i64() {
                Some(v) => v.clamp(MIN_LIMIT as i64, MAX_LIMIT as i64) as usize,
                None => return Err("`limit` must be an integer.".into()),
            },
            Some(_) => return Err("`limit` must be an integer.".into()),
        };

        Ok(Self { query, before_seq, offset, limit })
    }
}

fn is_vault_tool_name(name: &str) -> bool {
    name.get(..7).is_some_and(|prefix| prefix.eq_ignore_ascii_case("vault__"))
}

/// Resolve the effective tool name of a `ToolCall` (unwrapping `call_tool`) and whether it
/// targets a `vault__*` tool.
fn inspect_tool_call(tc: &ToolCall) -> (String, bool) {
    if is_vault_tool_name(&tc.name) {
        return (tc.name.clone(), true);
    }
    if tc.name == "call_tool" {
        if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(&tc.arguments)
            && let Some(inner) = map.get("name").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty())
        {
            return (inner.to_string(), is_vault_tool_name(inner));
        }
        if tc.arguments.to_ascii_lowercase().contains("vault__") {
            return ("vault".to_string(), true);
        }
    }
    (tc.name.clone(), false)
}

/// Replace any inline `data:image/<type>;base64,<payload>` sequences with `[image omitted]`.
fn scrub_inline_data_images(text: &str) -> String {
    let lower = text.to_ascii_lowercase();
    if !lower.contains("data:image/") {
        return text.to_string();
    }
    let bytes = lower.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0;
    while let Some(rel) = lower[cursor..].find("data:image/") {
        let start = cursor + rel;
        let mut search_end = (start + 80).min(lower.len());
        while search_end > start && !lower.is_char_boundary(search_end) {
            search_end -= 1;
        }
        if let Some(b64_rel) = lower[start..search_end].find(";base64,") {
            let mut end = start + b64_rel + ";base64,".len();
            while end < bytes.len()
                && (bytes[end].is_ascii_alphanumeric() || matches!(bytes[end], b'+' | b'/' | b'=' | b'-' | b'_'))
            {
                end += 1;
            }
            out.push_str(&text[cursor..start]);
            out.push_str(IMAGE_OMITTED);
            cursor = end;
        } else {
            let next = start + "data:image/".len();
            out.push_str(&text[cursor..next]);
            cursor = next;
        }
    }
    out.push_str(&text[cursor..]);
    out
}

fn image_marker(count: usize) -> String {
    if count <= 1 {
        IMAGE_OMITTED.to_string()
    } else {
        format!("{IMAGE_OMITTED} ({count} images)")
    }
}

/// Format one dropped message into a sanitized entry, omitting base64 image payloads and
/// `vault__*` tool arguments/outputs.
fn format_dropped_message(
    seq: i64,
    msg: &Message,
    call_tools: &HashMap<String, String>,
    vault_call_ids: &HashSet<String>,
) -> Option<String> {
    match msg.role {
        Role::System => None,
        Role::User => {
            let clean = scrub_inline_data_images(prompt::strip_context(&msg.content).trim());
            let mut parts = Vec::new();
            if !clean.is_empty() {
                parts.push(clean);
            }
            if !msg.images.is_empty() {
                parts.push(image_marker(msg.images.len()));
            }
            let body = if parts.is_empty() { "(empty)".to_string() } else { parts.join("\n") };
            Some(format!("[seq {seq}] user:\n{body}"))
        }
        Role::Assistant => {
            let mut parts = Vec::new();
            let clean = scrub_inline_data_images(msg.content.trim());
            if !clean.is_empty() {
                parts.push(clean);
            }
            if !msg.images.is_empty() {
                parts.push(image_marker(msg.images.len()));
            }
            for tc in &msg.tool_calls {
                let (effective, is_vault) = inspect_tool_call(tc);
                if is_vault {
                    parts.push(format!("tool_call {effective}: {VAULT_OMITTED}"));
                } else {
                    let args = scrub_inline_data_images(tc.arguments.trim());
                    parts.push(format!("tool_call {}: {args}", tc.name));
                }
            }
            let body = if parts.is_empty() { "(empty)".to_string() } else { parts.join("\n") };
            Some(format!("[seq {seq}] assistant:\n{body}"))
        }
        Role::Tool => {
            let tool_name = msg.tool_call_id.as_deref().and_then(|id| call_tools.get(id)).map(String::as_str);
            let is_vault = msg.tool_call_id.as_deref().is_some_and(|id| vault_call_ids.contains(id))
                || tool_name.is_some_and(is_vault_tool_name);
            let body = if is_vault {
                VAULT_OMITTED.to_string()
            } else {
                let mut parts = Vec::new();
                let clean = scrub_inline_data_images(msg.content.trim());
                if !clean.is_empty() {
                    parts.push(clean);
                }
                if !msg.images.is_empty() {
                    parts.push(image_marker(msg.images.len()));
                }
                if parts.is_empty() { "(empty)".to_string() } else { parts.join("\n") }
            };
            let header = match tool_name {
                Some(name) if !name.is_empty() => format!("[seq {seq}] tool ({name}):"),
                _ => format!("[seq {seq}] tool:"),
            };
            Some(format!("{header}\n{body}"))
        }
    }
}

fn matches_query(formatted: &str, tokens: &[String]) -> bool {
    if tokens.is_empty() {
        return true;
    }
    let hay = formatted.to_lowercase();
    tokens.iter().all(|tok| hay.contains(tok.as_str()))
}

fn slice_chars(text: &str, offset: usize, max_chars: usize) -> (&str, usize, usize) {
    let total_chars = text.chars().count();
    if offset >= total_chars {
        return ("", total_chars, total_chars);
    }
    let start = text.char_indices().nth(offset).map_or(text.len(), |(i, _)| i);
    let end = text[start..].char_indices().nth(max_chars).map_or(text.len(), |(i, _)| start + i);
    let slice = &text[start..end];
    let next_offset = offset + slice.chars().count();
    (slice, next_offset, total_chars)
}

fn cut_summary(text: &str, max: usize) -> String {
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    match flat.char_indices().nth(max) {
        Some((at, _)) => format!("{}...", &flat[..at]),
        None => flat,
    }
}

#[async_trait]
impl Tool for SessionRecallTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "session__recall".into(),
            description: "Recall earlier turns from the current session's history that were dropped by context compaction. Read-only, paginated, and scoped strictly to this session. Supports optional query, before_seq cursor, char offset, and limit.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "query": {
                        "type": "string",
                        "description": "Optional case-insensitive substring or keyword filter over dropped messages"
                    },
                    "before_seq": {
                        "type": "integer",
                        "description": "Optional cursor: only consider dropped messages with seq < before_seq"
                    },
                    "offset": {
                        "type": "integer",
                        "description": "Character offset into the formatted output for paginating long slices (default 0)"
                    },
                    "limit": {
                        "type": "integer",
                        "description": "Maximum number of dropped messages to return (default 5, clamped to 1..=20)"
                    }
                },
                "additionalProperties": false
            }),
        }
    }

    fn risk(&self, args: &Value) -> RiskDecision {
        let query = args.get("query").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty());
        match query {
            Some(q) => RiskDecision::read_only(format!("session recall \"{}\"", cut_summary(q, SUMMARY_QUERY_CHARS))),
            None => RiskDecision::read_only("session recall"),
        }
    }

    fn returns_untrusted(&self) -> Option<bool> {
        Some(true)
    }

    async fn call(&self, args: Value, ctx: &ToolCtx) -> ToolOutput {
        let parsed = match RecallArgs::parse(&args) {
            Ok(parsed) => parsed,
            Err(e) => return ToolOutput::error(e),
        };

        // Strictly scoped to `ctx.session`; never accepts a session argument from the model.
        let dropped = match self.0.dropped_messages(&ctx.session) {
            Ok(rows) => rows,
            Err(e) => return ToolOutput::error(format!("Cannot read dropped session history: {e:#}")),
        };
        if dropped.is_empty() {
            return ToolOutput::untrusted(
                "No earlier turns have been dropped in this session; the full conversation is still in context.",
            );
        }

        // Scan all dropped messages first so `vault__*` call IDs are always redacted even when
        // `before_seq` or `query` filters out the assistant message that issued the call.
        let mut call_tools: HashMap<String, String> = HashMap::new();
        let mut vault_call_ids: HashSet<String> = HashSet::new();
        for (_, msg) in &dropped {
            if msg.role == Role::Assistant {
                for tc in &msg.tool_calls {
                    let (effective, is_vault) = inspect_tool_call(tc);
                    if is_vault {
                        vault_call_ids.insert(tc.id.clone());
                    }
                    call_tools.insert(tc.id.clone(), effective);
                }
            }
        }

        let query_tokens: Vec<String> = parsed
            .query
            .as_deref()
            .map(|q| q.split_whitespace().map(str::to_lowercase).collect())
            .unwrap_or_default();

        // Format and sanitize BEFORE matching `query` so hidden vault or image payloads can never be matched.
        let matching: Vec<(i64, String)> = dropped
            .iter()
            .filter(|(seq, _)| parsed.before_seq.is_none_or(|cursor| *seq < cursor))
            .filter_map(|(seq, msg)| {
                let text = format_dropped_message(*seq, msg, &call_tools, &vault_call_ids)?;
                matches_query(&text, &query_tokens).then_some((*seq, text))
            })
            .collect();

        if matching.is_empty() {
            let note = match (&parsed.query, parsed.before_seq) {
                (Some(q), Some(before)) => format!("No dropped messages matched query \"{q}\" before seq {before}."),
                (Some(q), None) => format!("No dropped messages matched query \"{q}\"."),
                (None, Some(before)) => format!("No dropped messages exist before seq {before}."),
                (None, None) => "No dropped messages matched.".to_string(),
            };
            return ToolOutput::untrusted(note);
        }

        // Take the newest `limit` matching messages while displaying them in chronological order.
        let total_matching = matching.len();
        let start_idx = total_matching.saturating_sub(parsed.limit);
        let page = &matching[start_idx..];
        let has_earlier = start_idx > 0;
        let first_seq = page.first().map_or(0, |(seq, _)| *seq);
        let last_seq = page.last().map_or(0, |(seq, _)| *seq);

        let body = page.iter().map(|(_, text)| text.as_str()).collect::<Vec<_>>().join("\n\n");
        let (slice, next_offset, total_chars) = slice_chars(&body, parsed.offset, MAX_PAGE_CHARS);
        if parsed.offset >= total_chars {
            return ToolOutput::untrusted(format!(
                "Offset {} is past the end of this recalled slice ({total_chars} chars, seq {first_seq}..={last_seq}). Pass offset 0 to read from the start.",
                parsed.offset
            ));
        }

        let mut out = format!(
            "Recalled dropped messages (seq {first_seq}..={last_seq}, {} of {total_matching} matching; chars {}..{next_offset} of {total_chars}):\n\n{slice}",
            page.len(),
            parsed.offset
        );
        if next_offset < total_chars {
            out.push_str(&format!("\n\n[Truncated: pass offset {next_offset} to read the rest of this slice.]"));
        }
        if has_earlier {
            out.push_str(&format!("\n\n[Earlier dropped messages exist: pass before_seq {first_seq} to step backward.]"));
        }
        ToolOutput::untrusted(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn multibyte_tool_name_straddles_vault_prefix_boundary() {
        assert!(!is_vault_tool_name("abcdef界"));
        assert!(is_vault_tool_name("VaUlT__界"));
    }

    #[test]
    fn image_search_ends_inside_a_multibyte_character() {
        let prefix = "data:image/png;base64,";
        let text = format!("前{prefix}{}界", "a".repeat(79 - prefix.len()));
        assert_eq!(scrub_inline_data_images(&text), format!("前{IMAGE_OMITTED}界"));
    }
}
