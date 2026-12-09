//! One MCP tool, seen as an `omakai_core::Tool`.

use async_trait::async_trait;
use omakai_core::{RiskDecision, Tool, ToolCtx, ToolOutput, ToolSpec};
use rmcp::model::{CallToolRequestParams, CallToolResult, ContentBlock, ResourceContents};
use rmcp::{Peer, RoleClient};
use serde_json::Value;
use std::time::Duration;

/// Per-server approval overrides from `mcp.toml`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct ToolOverrides {
    pub(crate) always_ask: Vec<String>,
    pub(crate) deny: Vec<String>,
}

impl ToolOverrides {
    fn matches(patterns: &[String], server: &str, tool: &str) -> bool {
        let full = format!("{server}__{tool}");
        patterns.iter().any(|p| {
            let p = p.trim();
            p == "*" || p == tool || p == full
        })
    }

    pub(crate) fn is_denied(&self, server: &str, tool: &str) -> bool {
        Self::matches(&self.deny, server, tool)
    }

    pub(crate) fn is_always_ask(&self, server: &str, tool: &str) -> bool {
        Self::matches(&self.always_ask, server, tool)
    }
}

pub(crate) struct McpTool {
    server: String,
    tool: String,
    spec: ToolSpec,
    read_only: bool,
    overrides: ToolOverrides,
    peer: Peer<RoleClient>,
    timeout: Duration,
    output_bytes: usize,
}

impl McpTool {
    pub(crate) fn new(
        server: &str,
        tool: rmcp::model::Tool,
        peer: Peer<RoleClient>,
        overrides: ToolOverrides,
        timeout: Duration,
        output_bytes: usize,
    ) -> Self {
        let read_only = tool.annotations.as_ref().and_then(|a| a.read_only_hint).unwrap_or(false);
        let description = tool
            .description
            .as_deref()
            .or(tool.title.as_deref())
            .map(str::trim)
            .filter(|d| !d.is_empty())
            .unwrap_or("(no description)")
            .to_string();
        let spec = ToolSpec {
            name: format!("{server}__{}", tool.name),
            description,
            parameters: Value::Object((*tool.input_schema).clone()),
        };
        Self {
            server: server.to_string(),
            tool: tool.name.to_string(),
            spec,
            read_only,
            overrides,
            peer,
            timeout,
            output_bytes,
        }
    }

    pub(crate) fn name(&self) -> &str {
        &self.spec.name
    }
}

#[async_trait]
impl Tool for McpTool {
    fn spec(&self) -> ToolSpec {
        self.spec.clone()
    }

    fn risk(&self, args: &Value) -> RiskDecision {
        let summary = format!("{} {} {}", self.server, self.tool, one_line(args, 160));
        if self.overrides.is_denied(&self.server, &self.tool) {
            return RiskDecision::deny(
                summary,
                format!("MCP tool `{}` on `{}` is denied by mcp.toml.", self.tool, self.server),
            );
        }
        if self.overrides.is_always_ask(&self.server, &self.tool) {
            return RiskDecision::ask_always(
                summary,
                format!("MCP tool `{}` on `{}` requires approval per mcp.toml.", self.tool, self.server),
            );
        }
        if self.read_only {
            RiskDecision::read_only(summary)
        } else {
            RiskDecision::ask(
                summary,
                format!("MCP server `{}` does not mark `{}` as read-only, so it may change something.", self.server, self.tool),
            )
        }
    }

    async fn call(&self, args: Value, ctx: &ToolCtx) -> ToolOutput {
        let mut params = CallToolRequestParams::new(self.tool.clone());
        match args {
            Value::Object(map) => params = params.with_arguments(map),
            Value::Null => {}
            other => {
                return ToolOutput::error(format!(
                    "{} takes a JSON object of arguments, got: {}",
                    self.spec.name,
                    one_line(&other, 80)
                ));
            }
        }
        let call = tokio::time::timeout(self.timeout, self.peer.call_tool(params));
        let result = tokio::select! {
            _ = ctx.cancel.cancelled() => return ToolOutput::error(format!("{} was cancelled.", self.spec.name)),
            result = call => result,
        };
        match result {
            Err(_) => ToolOutput::error(format!(
                "{} did not answer within {} s and was abandoned. Try again, or raise `call_timeout_secs` under [mcp] in config.toml.",
                self.spec.name,
                self.timeout.as_secs()
            )),
            Ok(Err(e)) if e.is_authorization_required() => ToolOutput::error(format!(
                "MCP server `{0}` needs a new login. Ask the user to run: omakai mcp login {0}",
                self.server
            )),
            Ok(Err(e)) => ToolOutput::error(cap(
                &format!("{} failed: {e}. If the server stopped, restart it with: omakai mcp enable {}", self.spec.name, self.server),
                self.output_bytes,
            )),
            Ok(Ok(result)) => {
                let is_error = result.is_error.unwrap_or(false);
                let content = cap(&flatten(&result), self.output_bytes);
                ToolOutput { content, is_error, untrusted: true }
            }
        }
    }
}

/// Compact JSON on one line, cut to `max` bytes.
fn one_line(value: &Value, max: usize) -> String {
    let text = match value {
        Value::Null => String::new(),
        other => other.to_string(),
    };
    if text.len() <= max {
        return text;
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &text[..end])
}

/// Turn an MCP result into plain text. Binary parts become a one-line placeholder: a small
/// local model cannot use a base64 image, and it would eat the context window.
pub(crate) fn flatten(result: &CallToolResult) -> String {
    let mut parts: Vec<String> = Vec::new();
    for block in &result.content {
        match block {
            ContentBlock::Text(text) => parts.push(text.text.clone()),
            ContentBlock::Image(image) => {
                parts.push(format!("[image, {}, {} bytes of base64 omitted]", image.mime_type, image.data.len()))
            }
            ContentBlock::Audio(audio) => {
                parts.push(format!("[audio, {}, {} bytes of base64 omitted]", audio.mime_type, audio.data.len()))
            }
            ContentBlock::Resource(embedded) => match &embedded.resource {
                ResourceContents::TextResourceContents { uri, text, .. } => parts.push(format!("[resource {uri}]\n{text}")),
                ResourceContents::BlobResourceContents { uri, blob, .. } => {
                    parts.push(format!("[resource {uri}, {} bytes of base64 omitted]", blob.len()))
                }
                #[allow(unreachable_patterns)]
                _ => parts.push("[resource of an unknown kind omitted]".to_string()),
            },
            ContentBlock::ResourceLink(link) => parts.push(format!("[link to resource {}]", link.uri)),
            #[allow(unreachable_patterns)]
            _ => parts.push("[content of an unknown kind omitted]".to_string()),
        }
    }
    if parts.is_empty()
        && let Some(structured) = &result.structured_content
    {
        parts.push(structured.to_string());
    }
    if parts.is_empty() {
        return "(the tool returned nothing)".to_string();
    }
    parts.join("\n")
}

/// Keep the head of `text` so the result, note included, is at most `max` bytes.
pub(crate) fn cap(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_string();
    }
    let note = format!("\n[output cut: {} bytes in total, only the first part is shown]", text.len());
    let mut end = max.saturating_sub(note.len());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    let mut out = String::with_capacity(max);
    out.push_str(&text[..end]);
    out.push_str(&note);
    if out.len() > max {
        // A cap smaller than the note itself: the head alone is the best we can do.
        let mut end = max;
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        return text[..end].to_string();
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cap_keeps_short_text_and_cuts_long_text() {
        assert_eq!(cap("short", 100), "short");
        let long = "a".repeat(5000);
        let cut = cap(&long, 500);
        assert!(cut.len() <= 500, "{}", cut.len());
        assert!(cut.starts_with("aaaa"));
        assert!(cut.contains("5000 bytes in total"), "{cut}");
    }

    #[test]
    fn cap_respects_char_boundaries() {
        let long = "é".repeat(1000);
        let cut = cap(&long, 301);
        assert!(cut.len() <= 301);
        assert!(cut.starts_with('é'));
        assert_eq!(cap(&long, 5), "éé");
    }

    #[test]
    fn flatten_joins_text_and_hides_binary() {
        let result = CallToolResult::success(vec![
            ContentBlock::text("one"),
            ContentBlock::Image(rmcp::model::ImageContent::new("QUJD", "image/png")),
            ContentBlock::text("two"),
        ]);
        assert_eq!(flatten(&result), "one\n[image, image/png, 4 bytes of base64 omitted]\ntwo");
        assert_eq!(flatten(&CallToolResult::success(vec![])), "(the tool returned nothing)");
        let structured = CallToolResult::structured(serde_json::json!({"n": 1}));
        assert!(flatten(&structured).contains("\"n\":1"), "{}", flatten(&structured));
    }

    #[test]
    fn tool_overrides_match_raw_prefixed_and_wildcard() {
        let overrides = ToolOverrides {
            always_ask: vec!["echo".into(), "srv__read_file".into()],
            deny: vec!["delete".into(), "srv__drop".into()],
        };
        assert!(overrides.is_always_ask("srv", "echo"));
        assert!(overrides.is_always_ask("srv", "read_file"));
        assert!(!overrides.is_always_ask("other", "read_file"));
        assert!(!overrides.is_always_ask("srv", "other_tool"));
        assert!(overrides.is_denied("srv", "delete"));
        assert!(overrides.is_denied("srv", "drop"));
        assert!(!overrides.is_denied("other", "drop"));
        assert!(!overrides.is_denied("srv", "echo"));

        let wild = ToolOverrides { always_ask: vec!["*".into()], deny: vec!["*".into()] };
        assert!(wild.is_always_ask("srv", "anything"));
        assert!(wild.is_denied("srv", "anything"));
    }
}
