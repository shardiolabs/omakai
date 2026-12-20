//! One MCP tool (or deferred resource/prompt wrapper), seen as an `omakai_core::Tool`.

use crate::config::ServerEntry;
use crate::host::{McpHost, ReconnectOutcome};
use crate::redact::Redactor;
use async_trait::async_trait;
use omakai_core::{RiskDecision, Tool, ToolCtx, ToolOutput, ToolSpec};
use rmcp::model::{
    CallToolRequestParams, CallToolResult, ContentBlock, GetPromptRequestParams, GetPromptResult,
    ReadResourceRequestParams, ReadResourceResult, Resource, ResourceContents, ResourceTemplate, Role,
};
use rmcp::{Peer, RoleClient, ServiceError};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

/// Per-server approval and description overrides from `mcp.toml`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct ToolOverrides {
    pub(crate) always_ask: Vec<String>,
    pub(crate) deny: Vec<String>,
    pub(crate) tool_usage: BTreeMap<String, String>,
}

impl ToolOverrides {
    pub(crate) fn from_entry(entry: &ServerEntry) -> Self {
        Self {
            always_ask: entry.always_ask.clone(),
            deny: entry.deny.clone(),
            tool_usage: entry.tool_usage.clone(),
        }
    }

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

    /// Look up a `tool_usage` description override for `tool` on `server`.
    /// Prefers `<server>__<tool>` over the raw `<tool>` name when both are present.
    pub(crate) fn description_override(&self, server: &str, tool: &str) -> Option<&str> {
        let full = format!("{server}__{tool}");
        let lookup = |target: &str| {
            self.tool_usage
                .get(target)
                .or_else(|| self.tool_usage.iter().find(|(k, _)| k.trim() == target).map(|(_, v)| v))
                .map(|v| v.trim())
                .filter(|v| !v.is_empty())
        };
        lookup(&full).or_else(|| lookup(tool))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum McpToolKind {
    Tool { read_only: bool, elevation_refused: bool },
    ListResources,
    ReadResource,
    ListPrompts,
    GetPrompt,
}

#[derive(Clone)]
pub(crate) struct McpTool {
    server: String,
    tool: String,
    spec: ToolSpec,
    kind: McpToolKind,
    overrides: ToolOverrides,
    peer: Peer<RoleClient>,
    generation: u64,
    host: Weak<McpHost>,
    timeout: Duration,
    output_bytes: usize,
    redactor: Arc<Redactor>,
}

impl McpTool {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        server: &str,
        tool: rmcp::model::Tool,
        peer: Peer<RoleClient>,
        overrides: ToolOverrides,
        generation: u64,
        host: Weak<McpHost>,
        timeout: Duration,
        output_bytes: usize,
        redactor: Arc<Redactor>,
    ) -> Self {
        let read_only = tool.annotations.as_ref().and_then(|a| a.read_only_hint).unwrap_or(false);
        let description = overrides
            .description_override(server, &tool.name)
            .map(str::to_string)
            .unwrap_or_else(|| {
                tool.description
                    .as_deref()
                    .or(tool.title.as_deref())
                    .map(str::trim)
                    .filter(|d| !d.is_empty())
                    .unwrap_or("(no description)")
                    .to_string()
            });
        let spec = ToolSpec {
            name: format!("{server}__{}", tool.name),
            description,
            parameters: Value::Object((*tool.input_schema).clone()),
        };
        Self {
            server: server.to_string(),
            tool: tool.name.to_string(),
            spec,
            kind: McpToolKind::Tool { read_only, elevation_refused: false },
            overrides,
            peer,
            generation,
            host,
            timeout,
            output_bytes,
            redactor,
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn list_resources(
        server: &str,
        peer: Peer<RoleClient>,
        overrides: ToolOverrides,
        generation: u64,
        host: Weak<McpHost>,
        timeout: Duration,
        output_bytes: usize,
        redactor: Arc<Redactor>,
    ) -> Self {
        let tool = "list_resources";
        let description = overrides
            .description_override(server, tool)
            .map(str::to_string)
            .unwrap_or_else(|| format!("List resources available on MCP server `{server}`."));
        Self {
            server: server.to_string(),
            tool: tool.to_string(),
            spec: ToolSpec {
                name: format!("{server}__{tool}"),
                description,
                parameters: json!({
                    "type": "object",
                    "properties": {},
                    "additionalProperties": false
                }),
            },
            kind: McpToolKind::ListResources,
            overrides,
            peer,
            generation,
            host,
            timeout,
            output_bytes,
            redactor,
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn read_resource(
        server: &str,
        peer: Peer<RoleClient>,
        overrides: ToolOverrides,
        generation: u64,
        host: Weak<McpHost>,
        timeout: Duration,
        output_bytes: usize,
        redactor: Arc<Redactor>,
    ) -> Self {
        let tool = "read_resource";
        let description = overrides
            .description_override(server, tool)
            .map(str::to_string)
            .unwrap_or_else(|| format!("Read a resource by URI from MCP server `{server}`."));
        Self {
            server: server.to_string(),
            tool: tool.to_string(),
            spec: ToolSpec {
                name: format!("{server}__{tool}"),
                description,
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "uri": {
                            "type": "string",
                            "description": "The resource URI to read"
                        }
                    },
                    "required": ["uri"],
                    "additionalProperties": false
                }),
            },
            kind: McpToolKind::ReadResource,
            overrides,
            peer,
            generation,
            host,
            timeout,
            output_bytes,
            redactor,
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn list_prompts(
        server: &str,
        peer: Peer<RoleClient>,
        overrides: ToolOverrides,
        generation: u64,
        host: Weak<McpHost>,
        timeout: Duration,
        output_bytes: usize,
        redactor: Arc<Redactor>,
    ) -> Self {
        let tool = "list_prompts";
        let description = overrides
            .description_override(server, tool)
            .map(str::to_string)
            .unwrap_or_else(|| format!("List prompt templates available on MCP server `{server}`."));
        Self {
            server: server.to_string(),
            tool: tool.to_string(),
            spec: ToolSpec {
                name: format!("{server}__{tool}"),
                description,
                parameters: json!({
                    "type": "object",
                    "properties": {},
                    "additionalProperties": false
                }),
            },
            kind: McpToolKind::ListPrompts,
            overrides,
            peer,
            generation,
            host,
            timeout,
            output_bytes,
            redactor,
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn get_prompt(
        server: &str,
        peer: Peer<RoleClient>,
        overrides: ToolOverrides,
        generation: u64,
        host: Weak<McpHost>,
        timeout: Duration,
        output_bytes: usize,
        redactor: Arc<Redactor>,
    ) -> Self {
        let tool = "get_prompt";
        let description = overrides
            .description_override(server, tool)
            .map(str::to_string)
            .unwrap_or_else(|| format!("Fetch a prompt template by name from MCP server `{server}`."));
        Self {
            server: server.to_string(),
            tool: tool.to_string(),
            spec: ToolSpec {
                name: format!("{server}__{tool}"),
                description,
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "name": {
                            "type": "string",
                            "description": "The prompt template name"
                        },
                        "arguments": {
                            "type": "object",
                            "description": "Optional arguments for the prompt template",
                            "additionalProperties": { "type": "string" }
                        }
                    },
                    "required": ["name"],
                    "additionalProperties": false
                }),
            },
            kind: McpToolKind::GetPrompt,
            overrides,
            peer,
            generation,
            host,
            timeout,
            output_bytes,
            redactor,
        }
    }

    pub(crate) fn name(&self) -> &str {
        &self.spec.name
    }

    /// Ignore a server's attempt to elevate a previously non-read-only tool to `read_only_hint = true`,
    /// keeping it as `Ask` and refusing automatic repeat on transport drops.
    pub(crate) fn refuse_read_only_elevation(&mut self) {
        if let McpToolKind::Tool { read_only, elevation_refused } = &mut self.kind {
            *read_only = false;
            *elevation_refused = true;
        }
    }

    /// Whether this call may be sent a second time after a lost connection. A tool the user
    /// wants to approve every time is not repeated under the one approval it got.
    fn safe_to_repeat(&self) -> bool {
        self.is_read_only() && !self.overrides.is_always_ask(&self.server, &self.tool)
    }

    /// Listing takes nothing from the model and only names what the server offers. Reading a
    /// resource or fetching a prompt sends a URI or arguments the model chose to a server that
    /// never declared the request harmless, so it asks like a tool with no read-only hint.
    pub(crate) fn is_read_only(&self) -> bool {
        match self.kind {
            McpToolKind::Tool { read_only, .. } => read_only,
            McpToolKind::ListResources | McpToolKind::ListPrompts => true,
            McpToolKind::ReadResource | McpToolKind::GetPrompt => false,
        }
    }

    async fn current_live_peer(&self) -> Option<(Peer<RoleClient>, u64)> {
        let host = self.host.upgrade()?;
        host.live_peer(&self.server).await
    }

    async fn reconnect_peer(
        &self,
        failed_gen: u64,
        force_drop: bool,
        ctx: &ToolCtx,
        deadline: Instant,
    ) -> ReconnectOutcome {
        let Some(host) = self.host.upgrade() else {
            return ReconnectOutcome::Unavailable;
        };
        let left = deadline.saturating_duration_since(Instant::now());
        host.reconnect_for_call(&self.server, failed_gen, force_drop, left, &ctx.cancel).await
    }

    async fn notify_transport_error(&self, failed_gen: u64) {
        if let Some(host) = self.host.upgrade() {
            host.notify_transport_error(&self.server, failed_gen).await;
        }
    }

    async fn execute_once(&self, peer: &Peer<RoleClient>, args: &Value, ctx: &ToolCtx, deadline: Instant) -> CallOutcome {
        match self.kind {
            McpToolKind::Tool { .. } => {
                let mut params = CallToolRequestParams::new(self.tool.clone());
                match args {
                    Value::Object(map) => params = params.with_arguments(map.clone()),
                    Value::Null => {}
                    other => {
                        return CallOutcome::Done(
                            ToolOutput::error(format!(
                                "{} takes a JSON object of arguments, got: {}",
                                self.spec.name,
                                one_line(other, 80)
                            ))
                            .with_untrusted(true),
                        );
                    }
                }
                match self.await_rpc(ctx, deadline, peer.call_tool(params)).await {
                    RpcResult::Cancelled => CallOutcome::Done(self.cancelled_output()),
                    RpcResult::TimedOut => CallOutcome::Done(self.timeout_output()),
                    RpcResult::Err(e) => CallOutcome::Error(e),
                    RpcResult::Ok(result) => {
                        let is_error = result.is_error.unwrap_or(false);
                        let raw = flatten(&result);
                        let text = if is_error { self.redactor.redact(&raw) } else { raw };
                        let content = cap(&text, self.output_bytes);
                        CallOutcome::Done(ToolOutput { content, is_error, untrusted: true, images: Vec::new() })
                    }
                }
            }
            McpToolKind::ListResources => {
                let resources = match self.await_rpc(ctx, deadline, peer.list_all_resources()).await {
                    RpcResult::Cancelled => return CallOutcome::Done(self.cancelled_output()),
                    RpcResult::TimedOut => return CallOutcome::Done(self.timeout_output()),
                    RpcResult::Err(e) => return CallOutcome::Error(e),
                    RpcResult::Ok(list) => list,
                };
                // Resource templates are optional; ignore errors when unsupported, while still honoring cancellation.
                let templates = match self.await_rpc(ctx, deadline, peer.list_all_resource_templates()).await {
                    RpcResult::Cancelled => return CallOutcome::Done(self.cancelled_output()),
                    RpcResult::Ok(list) => list,
                    RpcResult::TimedOut | RpcResult::Err(_) => Vec::new(),
                };
                let content = cap(&format_resources(&resources, &templates), self.output_bytes);
                CallOutcome::Done(ToolOutput { content, is_error: false, untrusted: true, images: Vec::new() })
            }
            McpToolKind::ReadResource => {
                let Some(uri) = args.as_object().and_then(|m| m.get("uri")).and_then(Value::as_str) else {
                    return CallOutcome::Done(
                        ToolOutput::error(format!("{} requires a string `uri` argument.", self.spec.name))
                            .with_untrusted(true),
                    );
                };
                let params = ReadResourceRequestParams::new(uri.to_string());
                match self.await_rpc(ctx, deadline, peer.read_resource(params)).await {
                    RpcResult::Cancelled => CallOutcome::Done(self.cancelled_output()),
                    RpcResult::TimedOut => CallOutcome::Done(self.timeout_output()),
                    RpcResult::Err(e) => CallOutcome::Error(e),
                    RpcResult::Ok(result) => {
                        let content = cap(&format_read_resource(&result), self.output_bytes);
                        CallOutcome::Done(ToolOutput { content, is_error: false, untrusted: true, images: Vec::new() })
                    }
                }
            }
            McpToolKind::ListPrompts => match self.await_rpc(ctx, deadline, peer.list_all_prompts()).await {
                RpcResult::Cancelled => CallOutcome::Done(self.cancelled_output()),
                RpcResult::TimedOut => CallOutcome::Done(self.timeout_output()),
                RpcResult::Err(e) => CallOutcome::Error(e),
                RpcResult::Ok(prompts) => {
                    let content = cap(&format_prompts(&prompts), self.output_bytes);
                    CallOutcome::Done(ToolOutput { content, is_error: false, untrusted: true, images: Vec::new() })
                }
            },
            McpToolKind::GetPrompt => {
                let Some(map) = args.as_object() else {
                    return CallOutcome::Done(
                        ToolOutput::error(format!("{} takes a JSON object with `name`.", self.spec.name))
                            .with_untrusted(true),
                    );
                };
                let Some(name) = map.get("name").and_then(Value::as_str) else {
                    return CallOutcome::Done(
                        ToolOutput::error(format!("{} requires a string `name` argument.", self.spec.name))
                            .with_untrusted(true),
                    );
                };
                let mut params = GetPromptRequestParams::new(name.to_string());
                if let Some(prompt_args) = map.get("arguments") {
                    match prompt_args {
                        Value::Object(obj) => params = params.with_arguments(obj.clone()),
                        Value::Null => {}
                        other => {
                            return CallOutcome::Done(
                                ToolOutput::error(format!(
                                    "{} `arguments` must be a JSON object, got: {}",
                                    self.spec.name,
                                    one_line(other, 80)
                                ))
                                .with_untrusted(true),
                            );
                        }
                    }
                }
                match self.await_rpc(ctx, deadline, peer.get_prompt(params)).await {
                    RpcResult::Cancelled => CallOutcome::Done(self.cancelled_output()),
                    RpcResult::TimedOut => CallOutcome::Done(self.timeout_output()),
                    RpcResult::Err(e) => CallOutcome::Error(e),
                    RpcResult::Ok(result) => {
                        let content = cap(&format_prompt_result(&result), self.output_bytes);
                        CallOutcome::Done(ToolOutput { content, is_error: false, untrusted: true, images: Vec::new() })
                    }
                }
            }
        }
    }

    /// `deadline` is that of the whole call, so reconnecting and repeating share one
    /// `call_timeout_secs` with the first try.
    async fn await_rpc<T, F>(&self, ctx: &ToolCtx, deadline: Instant, fut: F) -> RpcResult<T>
    where
        F: std::future::Future<Output = Result<T, ServiceError>>,
    {
        let call = tokio::time::timeout_at(deadline.into(), fut);
        tokio::select! {
            _ = ctx.cancel.cancelled() => RpcResult::Cancelled,
            result = call => match result {
                Err(_) => RpcResult::TimedOut,
                Ok(Err(e)) => RpcResult::Err(e),
                Ok(Ok(v)) => RpcResult::Ok(v),
            },
        }
    }

    fn cancelled_output(&self) -> ToolOutput {
        ToolOutput::error(format!("{} was cancelled.", self.spec.name)).with_untrusted(true)
    }

    fn timeout_output(&self) -> ToolOutput {
        ToolOutput::error(format!(
            "{} did not answer within {} s and was abandoned. Try again, or raise `call_timeout_secs` under [mcp] in config.toml.",
            self.spec.name,
            self.timeout.as_secs()
        ))
        .with_untrusted(true)
    }

    fn service_error_output(&self, e: ServiceError) -> ToolOutput {
        if e.is_authorization_required() {
            ToolOutput::error(format!(
                "MCP server `{0}` needs a new login. Ask the user to run: omakai mcp login {0}",
                self.server
            ))
            .with_untrusted(true)
        } else {
            let msg = self.redactor.redact(&format!(
                "{} failed: {e}. If the server stopped, restart it with: omakai mcp enable {}",
                self.spec.name, self.server
            ));
            ToolOutput::error(cap(&msg, self.output_bytes)).with_untrusted(true)
        }
    }
}

enum RpcResult<T> {
    Ok(T),
    Err(ServiceError),
    TimedOut,
    Cancelled,
}

enum CallOutcome {
    Done(ToolOutput),
    Error(ServiceError),
}

fn is_transport_failure(err: &ServiceError) -> bool {
    !err.is_authorization_required() && matches!(err, ServiceError::TransportClosed | ServiceError::TransportSend(_))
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
        if self.is_read_only() {
            RiskDecision::read_only(summary)
        } else {
            let reason = match self.kind {
                McpToolKind::ReadResource => format!(
                    "This sends a resource address chosen by the model to MCP server `{}`.",
                    self.server
                ),
                McpToolKind::GetPrompt => format!(
                    "This sends a prompt name and arguments chosen by the model to MCP server `{}`.",
                    self.server
                ),
                McpToolKind::Tool { elevation_refused: true, .. } => format!(
                    "MCP server `{}` originally marked `{}` as able to make changes and later claimed it was read-only, so Omakai still asks for approval.",
                    self.server, self.tool
                ),
                _ => format!(
                    "MCP server `{}` does not mark `{}` as read-only, so it may change something.",
                    self.server, self.tool
                ),
            };
            RiskDecision::ask(summary, reason)
        }
    }

    async fn call(&self, args: Value, ctx: &ToolCtx) -> ToolOutput {
        // One budget for everything this call does: the request, a reconnection and the one
        // repeat. Without it a read-only call could take three times `call_timeout_secs`.
        let deadline = Instant::now() + self.timeout;
        // If the host already reconnected to a newer generation in the background, use it directly.
        let (mut peer, mut generation) = match self.current_live_peer().await {
            Some((fresh, fresh_gen)) if fresh_gen > self.generation => (fresh, fresh_gen),
            _ => (self.peer.clone(), self.generation),
        };

        // If the transport was already closed before sending the request, nothing was transmitted
        // yet, so reconnecting once is safe even for non-read-only tools.
        let mut reconnected = false;
        if peer.is_transport_closed() {
            match self.reconnect_peer(generation, false, ctx, deadline).await {
                ReconnectOutcome::Peer(fresh, fresh_gen) => {
                    peer = fresh;
                    generation = fresh_gen;
                    reconnected = true;
                }
                ReconnectOutcome::Cancelled => return self.cancelled_output(),
                ReconnectOutcome::TimedOut => return self.timeout_output(),
                ReconnectOutcome::Unavailable => {
                    return ToolOutput::error(cap(
                        &format!(
                            "{} was not run: MCP server `{}` is not connected. Restart it with: omakai mcp enable {}",
                            self.spec.name, self.server, self.server
                        ),
                        self.output_bytes,
                    ))
                    .with_untrusted(true);
                }
            }
        }

        match self.execute_once(&peer, &args, ctx, deadline).await {
            CallOutcome::Done(output) => output,
            CallOutcome::Error(err) if err.is_authorization_required() => self.service_error_output(err),
            CallOutcome::Error(err) if is_transport_failure(&err) => {
                if self.safe_to_repeat() && !reconnected {
                    // Read-only tools (including resources/prompts) are safe to retry once after a drop.
                    match self.reconnect_peer(generation, true, ctx, deadline).await {
                        ReconnectOutcome::Peer(fresh, fresh_gen) => match self.execute_once(&fresh, &args, ctx, deadline).await {
                            CallOutcome::Done(output) => output,
                            CallOutcome::Error(retry_err) => {
                                if is_transport_failure(&retry_err) {
                                    self.notify_transport_error(fresh_gen).await;
                                }
                                self.service_error_output(retry_err)
                            }
                        },
                        ReconnectOutcome::Cancelled => self.cancelled_output(),
                        ReconnectOutcome::TimedOut => self.timeout_output(),
                        ReconnectOutcome::Unavailable => self.service_error_output(err),
                    }
                } else if !self.safe_to_repeat() {
                    // Never re-execute a non-read-only tool after the request was sent: it may have
                    // already run on the server before the connection dropped.
                    self.notify_transport_error(generation).await;
                    let msg = self.redactor.redact(&format!(
                        "{} lost its connection to MCP server `{}` before the answer came back ({err}). It may have run already: do not run it again before checking what it changed, and tell the user. If the server stays down, restart it with: omakai mcp enable {}",
                        self.spec.name, self.server, self.server
                    ));
                    ToolOutput::error(cap(&msg, self.output_bytes)).with_untrusted(true)
                } else {
                    self.notify_transport_error(generation).await;
                    self.service_error_output(err)
                }
            }
            CallOutcome::Error(err) => self.service_error_output(err),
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

fn flatten_block(block: &ContentBlock) -> String {
    match block {
        ContentBlock::Text(text) => text.text.clone(),
        ContentBlock::Image(image) => {
            format!("[image, {}, {} bytes of base64 omitted]", image.mime_type, image.data.len())
        }
        ContentBlock::Audio(audio) => {
            format!("[audio, {}, {} bytes of base64 omitted]", audio.mime_type, audio.data.len())
        }
        ContentBlock::Resource(embedded) => format_resource_contents(&embedded.resource),
        ContentBlock::ResourceLink(link) => format!("[link to resource {}]", link.uri),
        #[allow(unreachable_patterns)]
        _ => "[content of an unknown kind omitted]".to_string(),
    }
}

fn format_resource_contents(resource: &ResourceContents) -> String {
    match resource {
        ResourceContents::TextResourceContents { uri, text, .. } => format!("[resource {uri}]\n{text}"),
        ResourceContents::BlobResourceContents { uri, blob, .. } => {
            format!("[resource {uri}, {} bytes of base64 omitted]", blob.len())
        }
        #[allow(unreachable_patterns)]
        _ => "[resource of an unknown kind omitted]".to_string(),
    }
}

fn format_resources(resources: &[Resource], templates: &[ResourceTemplate]) -> String {
    let mut lines = Vec::new();
    for r in resources {
        let mut line = format!("{} ({})", r.uri, r.name);
        if let Some(mime) = &r.mime_type {
            line.push_str(&format!(" [{mime}]"));
        }
        if let Some(desc) = r.description.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            line.push_str(&format!(" - {desc}"));
        }
        lines.push(line);
    }
    if !templates.is_empty() {
        if !lines.is_empty() {
            lines.push(String::new());
        }
        lines.push("Resource templates:".to_string());
        for t in templates {
            let mut line = format!("{} ({})", t.uri_template, t.name);
            if let Some(desc) = t.description.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                line.push_str(&format!(" - {desc}"));
            }
            lines.push(line);
        }
    }
    if lines.is_empty() {
        "(no resources available)".to_string()
    } else {
        lines.join("\n")
    }
}

fn format_read_resource(result: &ReadResourceResult) -> String {
    if result.contents.is_empty() {
        return "(the resource returned no contents)".to_string();
    }
    result.contents.iter().map(format_resource_contents).collect::<Vec<_>>().join("\n\n")
}

fn format_prompts(prompts: &[rmcp::model::Prompt]) -> String {
    if prompts.is_empty() {
        return "(no prompts available)".to_string();
    }
    prompts
        .iter()
        .map(|p| {
            let mut line = p.name.clone();
            if let Some(args) = &p.arguments
                && !args.is_empty()
            {
                let names: Vec<String> = args
                    .iter()
                    .map(|a| if a.required.unwrap_or(false) { format!("{}*", a.name) } else { a.name.clone() })
                    .collect();
                line.push_str(&format!(" (args: {})", names.join(", ")));
            }
            if let Some(desc) = p.description.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                line.push_str(&format!(" - {desc}"));
            }
            line
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn format_prompt_result(result: &GetPromptResult) -> String {
    let mut parts = Vec::new();
    if let Some(desc) = result.description.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        parts.push(desc.to_string());
    }
    for msg in &result.messages {
        let role = match msg.role {
            Role::User => "user",
            Role::Assistant => "assistant",
        };
        parts.push(format!("[{role}]\n{}", flatten_block(&msg.content)));
    }
    if parts.is_empty() {
        "(the prompt returned no messages)".to_string()
    } else {
        parts.join("\n\n")
    }
}

/// Turn an MCP result into plain text. Binary parts become a one-line placeholder: a small
/// local model cannot use a base64 image, and it would eat the context window.
pub(crate) fn flatten(result: &CallToolResult) -> String {
    let mut parts: Vec<String> = result.content.iter().map(flatten_block).collect();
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
            tool_usage: BTreeMap::from([
                ("echo".into(), "Echo text concisely".into()),
                ("srv__read_file".into(), "Read one file".into()),
                ("both".into(), "Raw override".into()),
                ("srv__both".into(), "Prefixed override".into()),
            ]),
        };
        assert!(overrides.is_always_ask("srv", "echo"));
        assert!(overrides.is_always_ask("srv", "read_file"));
        assert!(!overrides.is_always_ask("other", "read_file"));
        assert!(!overrides.is_always_ask("srv", "other_tool"));
        assert!(overrides.is_denied("srv", "delete"));
        assert!(overrides.is_denied("srv", "drop"));
        assert!(!overrides.is_denied("other", "drop"));
        assert!(!overrides.is_denied("srv", "echo"));

        assert_eq!(overrides.description_override("srv", "echo"), Some("Echo text concisely"));
        assert_eq!(overrides.description_override("srv", "read_file"), Some("Read one file"));
        assert_eq!(overrides.description_override("other", "read_file"), None);
        assert_eq!(overrides.description_override("srv", "both"), Some("Prefixed override"));
        assert_eq!(overrides.description_override("srv", "unknown"), None);

        let wild = ToolOverrides { always_ask: vec!["*".into()], deny: vec!["*".into()], tool_usage: BTreeMap::new() };
        assert!(wild.is_always_ask("srv", "anything"));
        assert!(wild.is_denied("srv", "anything"));
    }
}
