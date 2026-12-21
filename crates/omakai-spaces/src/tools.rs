//! Deferred tools exposed by [`crate::SpacesHost`]:
//! `space__list`, `space__read`, `space__create`, `space__remove`,
//! `artifact__list`, `artifact__read`, `artifact__diff`, `artifact__write`,
//! `artifact__remove`, `artifact__open`.

use crate::open::{open_default, open_webapp};
use crate::serve::{PanelAction, PanelMode, request_launch_ticket, request_panel_action};
use crate::store::{DEFAULT_SPACE, Spaces, check_slug, normalize_format};
use async_trait::async_trait;
use omakai_core::{QUESTION_TEXT_CHARS, RiskDecision, Tool, ToolCtx, ToolOutput, ToolSpec, excerpt};
use omakai_proto::Event;
use serde_json::{Value, json};
use std::sync::Arc;

const READ_CAP_BYTES: usize = 16_000;

/// Output that echoes text kept in a Space: file contents, titles, instructions.
///
/// Any earlier session may have put that text there, including one that had already read
/// untrusted content, so reading it back must taint the reading session just as the original
/// source would have. The specs still answer `returns_untrusted() -> Some(false)`: the tool names
/// and descriptions are ours, so listing them in `find_tools` taints nothing.
fn stored_text(text: impl Into<String>) -> ToolOutput {
    ToolOutput::ok(text).with_untrusted(true)
}

/// The Space a session is bound to, by session id. The daemon supplies it, so a question
/// can name the Space a call without a `space` argument would act on.
pub type SessionSpaceFn = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;

pub fn all_tools(spaces: Arc<Spaces>, base_url: Option<String>, session_space: Option<SessionSpaceFn>) -> Vec<Arc<dyn Tool>> {
    vec![
        Arc::new(SpaceListTool { spaces: spaces.clone() }),
        Arc::new(SpaceReadTool { spaces: spaces.clone() }),
        Arc::new(SpaceCreateTool { spaces: spaces.clone() }),
        Arc::new(SpaceRemoveTool { spaces: spaces.clone() }),
        Arc::new(ArtifactListTool { spaces: spaces.clone() }),
        Arc::new(ArtifactReadTool { spaces: spaces.clone() }),
        Arc::new(ArtifactDiffTool { spaces: spaces.clone() }),
        Arc::new(ArtifactWriteTool { spaces: spaces.clone() }),
        Arc::new(ArtifactRemoveTool { spaces: spaces.clone(), session_space: session_space.clone() }),
        Arc::new(ArtifactOpenTool { spaces, base_url, session_space }),
    ]
}

fn resolve_space(args: &Value, ctx: &ToolCtx) -> String {
    args.get("space")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| ctx.space.clone())
        .unwrap_or_else(|| DEFAULT_SPACE.to_string())
}

/// The Space a call names, as the question shows it: the `space` argument, else the
/// session's active Space, else the default one, exactly as [`resolve_space`] picks it when
/// the call runs. `None` when the session is not known and the call names no Space.
fn space_for_question(
    args: &Value,
    session: Option<&str>,
    session_space: Option<&SessionSpaceFn>,
) -> Option<String> {
    if let Some(sp) = args.get("space").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) {
        return Some(sp.to_string());
    }
    let (session, lookup) = (session?, session_space?);
    Some(lookup(session).unwrap_or_else(|| DEFAULT_SPACE.to_string()))
}

/// `verb <space>/<name>`, or `verb <name> in the active Space` when the Space is not known.
fn artifact_target(verb: &str, space: Option<&str>, name: &str) -> String {
    match space {
        Some(sp) => format!("{verb} {sp}/{name}"),
        None => format!("{verb} {name} in the active Space"),
    }
}

struct SpaceListTool {
    spaces: Arc<Spaces>,
}

#[async_trait]
impl Tool for SpaceListTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "space__list".into(),
            description: "List persistent local Spaces (project workspaces with instructions and versioned artifacts).".into(),
            parameters: json!({
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }),
        }
    }

    fn risk(&self, _args: &Value) -> RiskDecision {
        RiskDecision::read_only("space list")
    }

    fn returns_untrusted(&self) -> Option<bool> {
        Some(false)
    }

    async fn call(&self, _args: Value, _ctx: &ToolCtx) -> ToolOutput {
        let list = match self.spaces.list_spaces() {
            Ok(list) => list,
            Err(e) => return ToolOutput::error(format!("cannot list spaces: {e:#}")),
        };
        if list.is_empty() {
            return ToolOutput::ok("No spaces exist yet. Create one with `space__create` or write an artifact with `artifact__write` (which creates its space automatically).");
        }
        let lines: Vec<String> = list
            .into_iter()
            .map(|s| {
                let mut line = format!("{} ({} artifacts)", s.name, s.artifacts);
                if !s.description.is_empty() {
                    line.push_str(&format!(" - {}", s.description));
                }
                if let Some(cwd) = s.cwd {
                    line.push_str(&format!(" [cwd: {cwd}]"));
                }
                line
            })
            .collect();
        ToolOutput::ok(lines.join("\n"))
    }
}

struct SpaceReadTool {
    spaces: Arc<Spaces>,
}

#[async_trait]
impl Tool for SpaceReadTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "space__read".into(),
            description: "Read a Space's description, INSTRUCTIONS.md, and list of sibling artifacts.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "space": {
                        "type": "string",
                        "description": "Space name (defaults to the active session Space)"
                    }
                },
                "additionalProperties": false
            }),
        }
    }

    fn risk(&self, args: &Value) -> RiskDecision {
        let space = args.get("space").and_then(Value::as_str).unwrap_or("active");
        RiskDecision::read_only(format!("space read {space}"))
    }

    fn returns_untrusted(&self) -> Option<bool> {
        Some(false)
    }

    async fn call(&self, args: Value, ctx: &ToolCtx) -> ToolOutput {
        let space = resolve_space(&args, ctx);
        let detail = match self.spaces.get_space(&space) {
            Ok(Some(d)) => d,
            Ok(None) => return ToolOutput::error(format!("Space `{space}` was not found. List spaces with `space__list`.")),
            Err(e) => return ToolOutput::error(format!("{e:#}")),
        };
        let mut out = format!("Space: {}", detail.info.name);
        if !detail.info.description.is_empty() {
            out.push_str(&format!(" — {}", detail.info.description));
        }
        out.push_str(&format!("\nPath: {}", detail.info.path));
        if let Some(cwd) = detail.info.cwd {
            out.push_str(&format!("\nDefault cwd: {cwd}"));
        }
        if !detail.instructions.trim().is_empty() {
            out.push_str("\n\nInstructions:\n");
            out.push_str(detail.instructions.trim());
        }
        if detail.artifacts.is_empty() {
            out.push_str("\n\nArtifacts: (none yet)");
        } else {
            out.push_str("\n\nArtifacts (sibling files can reference each other by relative filename, e.g. `./data.json`):");
            for a in detail.artifacts {
                out.push_str(&format!("\n- {}.{} (v{}, {} bytes) — {}", a.name, a.format, a.version, a.bytes, a.title));
            }
        }
        // Instructions and artifact titles are stored text.
        stored_text(cap_text(&out, READ_CAP_BYTES))
    }
}

struct SpaceCreateTool {
    spaces: Arc<Spaces>,
}

#[async_trait]
impl Tool for SpaceCreateTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "space__create".into(),
            description: "Create a persistent local Space (or update its INSTRUCTIONS.md). Use this instead of running `omakai space new` in the shell.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "name": {
                        "type": "string",
                        "description": "Short lowercase slug (e.g. `volleyball`, `japan-trip`)"
                    },
                    "instructions": {
                        "type": "string",
                        "description": "Optional pinned instructions or summary saved to INSTRUCTIONS.md"
                    }
                },
                "required": ["name"],
                "additionalProperties": false
            }),
        }
    }

    fn risk(&self, args: &Value) -> RiskDecision {
        let name = args.get("name").and_then(Value::as_str).map(str::trim).unwrap_or("");
        if name.is_empty() {
            return RiskDecision::deny("space create", "missing `name`: choose a short lowercase slug (e.g. `volleyball`)");
        }
        if let Err(e) = check_slug(name) {
            return RiskDecision::deny(format!("space create {name}"), format!("{e:#}"));
        }
        let exists = self.spaces.space_info(name).ok().flatten().is_some();
        match args.get("instructions").and_then(Value::as_str) {
            // The instructions go into every later turn bound to this Space, so the
            // person is shown the text and asked every time, bypass or not.
            Some(inst) => {
                let replaces = if self.spaces.instructions(name).trim().is_empty() {
                    ""
                } else {
                    " (replaces the existing instructions)"
                };
                let verb = if exists { "space update" } else { "space create" };
                RiskDecision::ask_always(
                    format!(
                        "{verb} {name}, setting its instructions{replaces}:\n{}",
                        excerpt(inst, QUESTION_TEXT_CHARS)
                    ),
                    "it writes the instructions every later turn in this Space is given",
                )
            }
            // Nothing to do, so nothing to ask.
            None if exists => RiskDecision::read_only(format!("space create {name} (it already exists)")),
            None => RiskDecision::ask(format!("space create {name}"), "it creates an empty Omakai Space"),
        }
    }

    fn returns_untrusted(&self) -> Option<bool> {
        Some(false)
    }

    async fn call(&self, args: Value, _ctx: &ToolCtx) -> ToolOutput {
        let name = args.get("name").and_then(Value::as_str).map(str::trim).unwrap_or("");
        if name.is_empty() {
            return ToolOutput::error("missing `name`: choose a short lowercase slug");
        }
        if let Err(e) = check_slug(name) {
            return ToolOutput::error(format!("{e:#}"));
        }
        let instructions = args.get("instructions").and_then(Value::as_str);
        // Preserve any user-set description and cwd; only create the Space and optionally write
        // `INSTRUCTIONS.md` (which `space__read` already marks untrusted), so `space__list`
        // stays free of model-written free text.
        let existed = self.spaces.space_info(name).ok().flatten().is_some();
        let Some(inst) = instructions else {
            if existed {
                return ToolOutput::ok(format!(
                    "Space `{name}` already exists. Nothing was changed. Pass `instructions` to set its instructions."
                ));
            }
            return match self.spaces.ensure_space(name) {
                Ok(info) => ToolOutput::ok(format!("Created space `{}`\nPath: {}", info.name, info.path)),
                Err(e) => ToolOutput::error(format!("{e:#}")),
            };
        };
        // Marked as written by a tool: later turns in this Space are given these
        // instructions as context, and must then count as having read untrusted text.
        match self.spaces.set_instructions_from_tool(name, inst) {
            Ok(info) => {
                let verb = if existed { "Updated" } else { "Created" };
                ToolOutput::ok(format!("{verb} space `{}` (saved INSTRUCTIONS.md)\nPath: {}", info.name, info.path))
            }
            Err(e) => ToolOutput::error(format!("{e:#}")),
        }
    }
}

struct SpaceRemoveTool {
    spaces: Arc<Spaces>,
}

#[async_trait]
impl Tool for SpaceRemoveTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "space__remove".into(),
            description: "Delete a Space and all of its artifacts permanently.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "name": {
                        "type": "string",
                        "description": "Space slug to delete"
                    }
                },
                "required": ["name"],
                "additionalProperties": false
            }),
        }
    }

    fn risk(&self, args: &Value) -> RiskDecision {
        let name = args.get("name").and_then(Value::as_str).map(str::trim).unwrap_or("");
        if name.is_empty() {
            return RiskDecision::deny("space remove", "missing `name`: pass the Space slug to delete");
        }
        if let Err(e) = check_slug(name) {
            return RiskDecision::deny(format!("space remove {name}"), format!("{e:#}"));
        }
        RiskDecision::ask_always(
            format!("space remove {name}"),
            "it permanently deletes the Space and all of its artifacts",
        )
    }

    fn returns_untrusted(&self) -> Option<bool> {
        Some(false)
    }

    async fn call(&self, args: Value, _ctx: &ToolCtx) -> ToolOutput {
        let name = args.get("name").and_then(Value::as_str).map(str::trim).unwrap_or("");
        if name.is_empty() {
            return ToolOutput::error("missing `name`");
        }
        match self.spaces.remove_space(name) {
            Ok(true) => ToolOutput::ok(format!("Removed space `{name}`.")),
            Ok(false) => ToolOutput::error(format!("Space `{name}` was not found. List spaces with `space__list`.")),
            Err(e) => ToolOutput::error(format!("{e:#}")),
        }
    }
}

struct ArtifactListTool {
    spaces: Arc<Spaces>,
}

#[async_trait]
impl Tool for ArtifactListTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "artifact__list".into(),
            description: "List versioned artifacts in a Space (filenames, versions, titles, and sizes). Sibling artifacts live in the same directory and can load each other via relative paths.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "space": {
                        "type": "string",
                        "description": "Space name (defaults to the active session Space or `inbox`)"
                    }
                },
                "additionalProperties": false
            }),
        }
    }

    fn risk(&self, args: &Value) -> RiskDecision {
        let space = args.get("space").and_then(Value::as_str).unwrap_or("active");
        RiskDecision::read_only(format!("artifact list {space}"))
    }

    fn returns_untrusted(&self) -> Option<bool> {
        Some(false)
    }

    async fn call(&self, args: Value, ctx: &ToolCtx) -> ToolOutput {
        let space = resolve_space(&args, ctx);
        let list = match self.spaces.list_artifacts(&space) {
            Ok(list) => list,
            Err(e) => return ToolOutput::error(format!("{e:#}")),
        };
        if list.is_empty() {
            return ToolOutput::ok(format!("No artifacts in space `{space}` yet. Create one with `artifact__write`."));
        }
        let lines: Vec<String> = list
            .into_iter()
            .map(|a| format!("{}.{} (v{}, {} bytes) — {} [{}]", a.name, a.format, a.version, a.bytes, a.title, a.path))
            .collect();
        // Titles are free text set by whoever wrote the artifact.
        stored_text(lines.join("\n"))
    }
}

struct ArtifactReadTool {
    spaces: Arc<Spaces>,
}

#[async_trait]
impl Tool for ArtifactReadTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "artifact__read".into(),
            description: "Read an artifact's text content (current version or an earlier revision) from a Space.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "space": {
                        "type": "string",
                        "description": "Space name (defaults to the active session Space or `inbox`)"
                    },
                    "name": {
                        "type": "string",
                        "description": "Artifact slug or filename (e.g. `itinerary` or `budget.json`)"
                    },
                    "version": {
                        "type": "integer",
                        "description": "Optional historical version number (defaults to latest)"
                    }
                },
                "required": ["name"],
                "additionalProperties": false
            }),
        }
    }

    fn risk(&self, args: &Value) -> RiskDecision {
        let name = args.get("name").and_then(Value::as_str).unwrap_or("");
        RiskDecision::read_only(format!("artifact read {name}"))
    }

    fn returns_untrusted(&self) -> Option<bool> {
        Some(false)
    }

    async fn call(&self, args: Value, ctx: &ToolCtx) -> ToolOutput {
        let space = resolve_space(&args, ctx);
        let name = args.get("name").and_then(Value::as_str).map(str::trim).unwrap_or("");
        if name.is_empty() {
            return ToolOutput::error("missing `name`: pass the artifact name from `artifact__list`");
        }
        let version = args.get("version").and_then(Value::as_u64).map(|v| v as u32);
        let art = match self.spaces.read_artifact(&space, name, version) {
            Ok(a) => a,
            Err(e) => return ToolOutput::error(format!("{e:#}")),
        };
        let versions: Vec<String> = art.versions.iter().map(|v| format!("v{v}")).collect();
        let header = format!(
            "Artifact: {}/{}.{} (v{}; versions: {})\nTitle: {}\nPath: {}\n\n",
            art.info.space,
            art.info.name,
            art.info.format,
            art.info.version,
            versions.join(", "),
            art.info.title,
            art.info.path
        );
        stored_text(cap_text(&format!("{header}{}", art.content), READ_CAP_BYTES))
    }
}

struct ArtifactDiffTool {
    spaces: Arc<Spaces>,
}

#[async_trait]
impl Tool for ArtifactDiffTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "artifact__diff".into(),
            description: "Show a unified diff between two saved versions of an artifact (defaults to previous version vs latest).".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "space": {
                        "type": "string",
                        "description": "Space name (defaults to the active session Space or `inbox`)"
                    },
                    "name": {
                        "type": "string",
                        "description": "Artifact slug or filename (e.g. `itinerary` or `budget.json`)"
                    },
                    "from": {
                        "type": "integer",
                        "description": "Optional earlier version number"
                    },
                    "to": {
                        "type": "integer",
                        "description": "Optional later version number (defaults to latest)"
                    }
                },
                "required": ["name"],
                "additionalProperties": false
            }),
        }
    }

    fn risk(&self, args: &Value) -> RiskDecision {
        let name = args.get("name").and_then(Value::as_str).unwrap_or("");
        RiskDecision::read_only(format!("artifact diff {name}"))
    }

    fn returns_untrusted(&self) -> Option<bool> {
        Some(false)
    }

    async fn call(&self, args: Value, ctx: &ToolCtx) -> ToolOutput {
        let space = resolve_space(&args, ctx);
        let name = args.get("name").and_then(Value::as_str).map(str::trim).unwrap_or("");
        if name.is_empty() {
            return ToolOutput::error("missing `name`: pass the artifact name from `artifact__list`");
        }
        let from = args.get("from").and_then(Value::as_u64).map(|v| v as u32);
        let to = args.get("to").and_then(Value::as_u64).map(|v| v as u32);
        match self.spaces.diff_artifact(&space, name, from, to) {
            Ok(diff) => stored_text(cap_text(&diff, READ_CAP_BYTES)),
            Err(e) => ToolOutput::error(format!("{e:#}")),
        }
    }
}

struct ArtifactWriteTool {
    spaces: Arc<Spaces>,
}

struct ParsedWrite {
    space: Option<String>,
    name: String,
    format: &'static str,
    title: Option<String>,
    content: String,
    summary: Option<String>,
}

impl ArtifactWriteTool {
    fn parse(&self, args: &Value) -> std::result::Result<ParsedWrite, (String, String)> {
        let space = args
            .get("space")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let raw_name = args.get("name").and_then(Value::as_str).map(str::trim).unwrap_or("");
        let raw_fmt = args.get("format").and_then(Value::as_str).map(str::trim).unwrap_or("");
        let summary_label = match (&space, raw_name.is_empty()) {
            (Some(s), false) => format!("artifact write {s}/{raw_name}"),
            (None, false) => format!("artifact write {raw_name}"),
            _ => "artifact write".into(),
        };
        if let Some(ref sp) = space
            && let Err(e) = check_slug(sp)
        {
            return Err((summary_label, format!("{e:#}")));
        }
        if raw_name.is_empty() {
            return Err((summary_label, "missing `name`: choose a short lowercase slug (e.g. `itinerary` or `budget`)".into()));
        }
        // Allow `name: "budget.json"` to imply `format: "json"` when `format` is omitted.
        let (stem, inferred_fmt) = match raw_name.rsplit_once('.') {
            Some((s, ext)) if normalize_format(ext).is_ok() => (s, Some(ext)),
            _ => (raw_name, None),
        };
        if let Err(e) = check_slug(stem) {
            return Err((summary_label, format!("{e:#}")));
        }
        let fmt_str = if !raw_fmt.is_empty() { raw_fmt } else { inferred_fmt.unwrap_or("md") };
        let format = match normalize_format(fmt_str) {
            Ok(f) => f,
            Err(e) => return Err((summary_label, format!("{e:#}"))),
        };
        let Some(content) = args.get("content").and_then(Value::as_str) else {
            return Err((summary_label, "missing `content`: pass the full artifact text".into()));
        };
        let title = args
            .get("title")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let summary = args
            .get("summary")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        Ok(ParsedWrite {
            space,
            name: stem.to_string(),
            format,
            title,
            content: content.to_string(),
            summary,
        })
    }
}

#[async_trait]
impl Tool for ArtifactWriteTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "artifact__write".into(),
            description: "Create or update a versioned artifact inside a Space (snapshots previous versions automatically). Sibling artifacts in the same Space share one directory so HTML artifacts can load sibling JSON/CSS/JS/SVG files by relative path (e.g. `./data.json`).".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "space": {
                        "type": "string",
                        "description": "Space name (defaults to the active session Space or `inbox`)"
                    },
                    "name": {
                        "type": "string",
                        "description": "Short lowercase artifact slug (e.g. `itinerary`, `budget`, `data`)"
                    },
                    "format": {
                        "type": "string",
                        "description": "File format/extension: md, html, svg, json, csv, txt, css, js, ts, py, sh, rs, sql, yaml, toml (default: md)"
                    },
                    "title": {
                        "type": "string",
                        "description": "Short human-readable title"
                    },
                    "content": {
                        "type": "string",
                        "description": "Full text content of the artifact"
                    },
                    "summary": {
                        "type": "string",
                        "description": "Optional one-line note describing what changed in this revision"
                    }
                },
                "required": ["name", "content"],
                "additionalProperties": false
            }),
        }
    }

    fn risk(&self, args: &Value) -> RiskDecision {
        match self.parse(args) {
            Ok(p) => {
                let target = match &p.space {
                    Some(sp) => format!("{sp}/{}.{}", p.name, p.format),
                    None => format!("{}.{}", p.name, p.format),
                };
                RiskDecision::ask(
                    format!("artifact write {target} ({} bytes)", p.content.len()),
                    "it writes a versioned artifact file inside your Omakai Space (previous versions are kept in .history/)",
                )
            }
            Err((summary, why)) => RiskDecision::deny(summary, why),
        }
    }

    fn returns_untrusted(&self) -> Option<bool> {
        Some(false)
    }

    async fn call(&self, args: Value, ctx: &ToolCtx) -> ToolOutput {
        let parsed = match self.parse(&args) {
            Ok(p) => p,
            Err((_, why)) => return ToolOutput::error(why),
        };
        let space = parsed.space.or_else(|| ctx.space.clone()).unwrap_or_else(|| DEFAULT_SPACE.to_string());
        let res = match self.spaces.write_artifact(
            &space,
            &parsed.name,
            parsed.format,
            parsed.title.as_deref(),
            &parsed.content,
            parsed.summary.as_deref(),
        ) {
            Ok(r) => r,
            Err(e) => return ToolOutput::error(format!("{e:#}")),
        };
        if let Some(events) = &ctx.events {
            let _ = events.send(Event::ArtifactUpdated { artifact: res.info.clone() }).await;
        }
        let verb = match res.previous_version {
            Some(prev) => format!("Updated (v{prev} -> v{}, +{} / -{} lines)", res.info.version, res.added_lines, res.removed_lines),
            None => format!("Created (v1, {} lines)", res.added_lines),
        };
        ToolOutput::ok(format!(
            "{verb}: {}/{}.{} ({} bytes)\nPath: {}",
            res.info.space, res.info.name, res.info.format, res.info.bytes, res.info.path
        ))
    }
}

struct ArtifactRemoveTool {
    spaces: Arc<Spaces>,
    session_space: Option<SessionSpaceFn>,
}

impl ArtifactRemoveTool {
    fn decide(&self, args: &Value, session: Option<&str>) -> RiskDecision {
        let name = args.get("name").and_then(Value::as_str).map(str::trim).unwrap_or("");
        if name.is_empty() {
            return RiskDecision::deny("artifact remove", "missing `name`: pass the artifact name to delete");
        }
        let stem = name.rsplit_once('.').map(|(s, _)| s).unwrap_or(name);
        if let Err(e) = check_slug(stem) {
            return RiskDecision::deny(format!("artifact remove {name}"), format!("{e:#}"));
        }
        // The Space is named, also when the call left it out: what is deleted depends on it.
        let space = space_for_question(args, session, self.session_space.as_ref());
        let summary = artifact_target("artifact remove", space.as_deref(), name);
        if let Some(sp) = &space
            && let Err(e) = check_slug(sp)
        {
            return RiskDecision::deny(summary, format!("{e:#}"));
        }
        RiskDecision::ask_always(summary, "it permanently deletes the artifact and its revision history")
    }
}

#[async_trait]
impl Tool for ArtifactRemoveTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "artifact__remove".into(),
            description: "Delete an artifact and its saved revision history from a Space permanently.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "space": {
                        "type": "string",
                        "description": "Space name (defaults to the active session Space or `inbox`)"
                    },
                    "name": {
                        "type": "string",
                        "description": "Artifact slug or filename to delete"
                    }
                },
                "required": ["name"],
                "additionalProperties": false
            }),
        }
    }

    fn risk(&self, args: &Value) -> RiskDecision {
        self.decide(args, None)
    }

    fn risk_in_session(&self, args: &Value, session: &str) -> RiskDecision {
        self.decide(args, Some(session))
    }

    fn returns_untrusted(&self) -> Option<bool> {
        Some(false)
    }

    async fn call(&self, args: Value, ctx: &ToolCtx) -> ToolOutput {
        let space = resolve_space(&args, ctx);
        let name = args.get("name").and_then(Value::as_str).map(str::trim).unwrap_or("");
        if name.is_empty() {
            return ToolOutput::error("missing `name`");
        }
        match self.spaces.remove_artifact(&space, name) {
            Ok(true) => ToolOutput::ok(format!("Removed `{name}` from space `{space}`.")),
            Ok(false) => ToolOutput::error(format!("No artifact `{name}` in space `{space}`.")),
            Err(e) => ToolOutput::error(format!("{e:#}")),
        }
    }
}

struct ArtifactOpenTool {
    spaces: Arc<Spaces>,
    base_url: Option<String>,
    session_space: Option<SessionSpaceFn>,
}

impl ArtifactOpenTool {
    fn decide(&self, args: &Value, session: Option<&str>) -> RiskDecision {
        let name = args.get("name").and_then(Value::as_str).map(str::trim).unwrap_or("");
        if name.is_empty() {
            return RiskDecision::deny("artifact open", "missing `name`: pass the artifact name to open");
        }
        let stem = name.rsplit_once('.').map(|(s, _)| s).unwrap_or(name);
        if let Err(e) = check_slug(stem) {
            return RiskDecision::deny(format!("artifact open {name}"), format!("{e:#}"));
        }
        let space = space_for_question(args, session, self.session_space.as_ref());
        let summary = artifact_target("artifact open", space.as_deref(), name);
        if let Some(sp) = &space
            && let Err(e) = check_slug(sp)
        {
            return RiskDecision::deny(summary, format!("{e:#}"));
        }
        RiskDecision::ask(summary, "it opens the artifact in your desktop browser or default app")
    }
}

#[async_trait]
impl Tool for ArtifactOpenTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "artifact__open".into(),
            description: "Open an artifact on the user's desktop browser or viewer (uses omakaid's built-in loopback server for HTML/SVG artifacts so sibling files like ./data.json load automatically).".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "space": {
                        "type": "string",
                        "description": "Space name (defaults to the active session Space or `inbox`)"
                    },
                    "name": {
                        "type": "string",
                        "description": "Artifact slug or filename (e.g. `dashboard` or `dashboard.html`)"
                    }
                },
                "required": ["name"],
                "additionalProperties": false
            }),
        }
    }

    fn risk(&self, args: &Value) -> RiskDecision {
        self.decide(args, None)
    }

    fn risk_in_session(&self, args: &Value, session: &str) -> RiskDecision {
        self.decide(args, Some(session))
    }

    fn returns_untrusted(&self) -> Option<bool> {
        Some(false)
    }

    async fn call(&self, args: Value, ctx: &ToolCtx) -> ToolOutput {
        let space = resolve_space(&args, ctx);
        let name = args.get("name").and_then(Value::as_str).map(str::trim).unwrap_or("");
        if name.is_empty() {
            return ToolOutput::error("missing `name`");
        }
        let info = match self.spaces.find_artifact(&space, name) {
            Ok(Some(info)) => info,
            Ok(None) => return ToolOutput::error(format!("No artifact `{name}` in space `{space}`.")),
            Err(e) => return ToolOutput::error(format!("{e:#}")),
        };
        let filename = format!("{}.{}", info.name, info.format);
        let launched = if let Some(ref base) = self.base_url {
            match request_panel_action(base, &info.space, &filename, PanelMode::Focus).await {
                Ok(PanelAction::Navigated { .. }) => Ok(format!("Switched preview panel to {}/{filename}", info.space)),
                Ok(PanelAction::Open { url }) => {
                    open_webapp(&url).map(|via| format!("Opened {}/{filename} in chromeless artifact panel ({via})", info.space))
                }
                _ => match request_launch_ticket(base, &info.space, &filename).await {
                    Ok(ticket_url) => {
                        open_webapp(&ticket_url).map(|via| format!("Opened {}/{filename} in chromeless artifact panel ({via})", info.space))
                    }
                    Err(e) => Err(e),
                },
            }
        } else {
            open_default(&info.path).map(|via| format!("Opened {} ({via})", info.path))
        };
        match launched {
            Ok(msg) => ToolOutput::ok(msg),
            Err(e) => ToolOutput::error(format!("Could not open artifact: {e:#}")),
        }
    }
}

fn cap_text(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_string();
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}\n\n[Truncated at {} bytes of {}]", &text[..end], end, text.len())
}
