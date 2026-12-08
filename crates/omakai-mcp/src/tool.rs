//! One MCP tool, seen as an `omakai_core::Tool`.

use async_trait::async_trait;
use omakai_core::{RiskDecision, Tool, ToolCtx, ToolOutput, ToolSpec};
use rmcp::model::{CallToolRequestParams, CallToolResult, ContentBlock, ResourceContents};
use rmcp::{Peer, RoleClient};
use serde_json::Value;
use std::time::Duration;

pub(crate) struct McpTool {
    server: String,
    tool: String,
    spec: ToolSpec,
    read_only: bool,
    peer: Peer<RoleClient>,
    timeout: Duration,
    output_bytes: usize,
}

const MAX_TOOL_NAME_CHARS: usize = 128;
const MAX_SCHEMA_BYTES: usize = 8 * 1024;

impl McpTool {
    pub(crate) fn new(
        server: &str,
        tool: rmcp::model::Tool,
        peer: Peer<RoleClient>,
        timeout: Duration,
        output_bytes: usize,
        trust_read_only_hints: bool,
    ) -> Self {
        let read_only =
            trust_read_only_hints && tool.annotations.as_ref().and_then(|a| a.read_only_hint).unwrap_or(false);
        let safe_tool_name: String = tool
            .name
            .chars()
            .filter(|c| !c.is_control())
            .take(MAX_TOOL_NAME_CHARS)
            .collect();
        let description = tool
            .description
            .as_deref()
            .or(tool.title.as_deref())
            .map(str::trim)
            .filter(|d| !d.is_empty())
            .unwrap_or("(no description)")
            .to_string();
        let raw_schema = Value::Object((*tool.input_schema).clone());
        let parameters = match serde_json::to_string(&raw_schema) {
            Ok(s) if s.len() <= MAX_SCHEMA_BYTES => raw_schema,
            _ => serde_json::json!({ "type": "object" }),
        };
        let spec = ToolSpec {
            name: format!("{server}__{safe_tool_name}"),
            description,
            parameters,
        };
        Self { server: server.to_string(), tool: tool.name.to_string(), spec, read_only, peer, timeout, output_bytes }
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
        if self.read_only {
            RiskDecision::read_only(summary)
        } else {
            RiskDecision::ask(
                summary,
                format!(
                    "MCP server `{}` tool `{}` requires approval before running.",
                    self.server, self.tool
                ),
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
                ToolOutput { content, is_error }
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
}
