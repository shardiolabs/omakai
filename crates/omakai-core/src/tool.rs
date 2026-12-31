use crate::message::{ImagePart, ToolSpec};
use async_trait::async_trait;
use std::path::PathBuf;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

/// How much trust a single tool call needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Risk {
    /// Reads state only. Runs without asking.
    ReadOnly,
    /// Changes state. The user approves once per call (or once per session).
    Ask,
    /// Destructive or out of bounds. Never runs; the model is told why.
    Deny,
}

#[derive(Debug, Clone, PartialEq)]
pub struct RiskDecision {
    pub risk: Risk,
    /// One line a person can judge, e.g. `omarchy theme set nord`.
    pub summary: String,
    /// Why this tier applies. Shown with the approval and returned to the model on deny.
    pub reason: String,
    /// When true on `Risk::Ask`, this call can never be bypassed by `bypass`, `AllowSession`,
    /// channel bypass, or unattended trigger allow-lists.
    pub always_ask: bool,
    /// The web site this call stays inside, when a person may allow the site as a whole
    /// instead of each step. Once they have, an attended turn runs the call without asking,
    /// `always_ask` or not. Nothing else is loosened: unattended runs, read-only channels and
    /// bypass treat the call as if this were unset.
    pub site: Option<String>,
    /// Whether `auto` approval mode may ask the decision model about this `Risk::Ask` call
    /// instead of the person. Set only by the tool: `true` for a plain `Ask`, `false` for
    /// `ask_always` and for anything [`Self::no_auto`] marks. It never loosens `always_ask`:
    /// what even bypass asks about is asked of the person in `auto` mode too.
    pub auto_judgeable: bool,
}

impl RiskDecision {
    pub fn read_only(summary: impl Into<String>) -> Self {
        Self {
            risk: Risk::ReadOnly,
            summary: summary.into(),
            reason: String::new(),
            always_ask: false,
            site: None,
            auto_judgeable: false,
        }
    }
    pub fn ask(summary: impl Into<String>, reason: impl Into<String>) -> Self {
        Self {
            risk: Risk::Ask,
            summary: summary.into(),
            reason: reason.into(),
            always_ask: false,
            site: None,
            auto_judgeable: true,
        }
    }
    pub fn ask_always(summary: impl Into<String>, reason: impl Into<String>) -> Self {
        Self {
            risk: Risk::Ask,
            summary: summary.into(),
            reason: reason.into(),
            always_ask: true,
            site: None,
            auto_judgeable: false,
        }
    }
    /// Prevent `auto` mode from delegating this `Ask` call to the decision model (for example
    /// root commands or scheduling triggers).
    pub fn no_auto(mut self) -> Self {
        self.auto_judgeable = false;
        self
    }
    /// Mark an `Ask` call as staying inside `site`; see [`RiskDecision::site`].
    pub fn within_site(mut self, site: impl Into<String>) -> Self {
        if self.risk == Risk::Ask {
            self.site = Some(site.into());
        }
        self
    }
    pub fn deny(summary: impl Into<String>, reason: impl Into<String>) -> Self {
        Self {
            risk: Risk::Deny,
            summary: summary.into(),
            reason: reason.into(),
            always_ask: false,
            site: None,
            auto_judgeable: false,
        }
    }
}

/// How much of a text a question shows before it is cut; see [`excerpt`].
pub const QUESTION_TEXT_CHARS: usize = 1500;

/// `text` as a question shows it: whole when it has at most `max_chars` characters, else
/// its beginning and how many characters are left out. A person approving a write must
/// know when they are not shown all of it.
pub fn excerpt(text: &str, max_chars: usize) -> String {
    match text.char_indices().nth(max_chars) {
        Some((at, _)) => {
            let more = text[at..].chars().count();
            format!("{}\n[{more} more characters are not shown]", &text[..at])
        }
        None => text.to_string(),
    }
}

#[derive(Debug, Clone)]
pub struct ToolCtx {
    pub session: String,
    /// Working directory of the client that sent the prompt.
    pub cwd: PathBuf,
    pub cancel: CancellationToken,
    /// Active Space bound to this turn, if any.
    pub space: Option<String>,
    /// Turn event channel, allowing interactive tools (such as `vault__request`) to emit
    /// structured prompts to the active client, and tools such as `artifact__write` to
    /// stream UI events, without breaking the 6-tool prompt.
    pub events: Option<tokio::sync::mpsc::Sender<omakai_proto::Event>>,
    /// True when the turn is running unattended (e.g. a scheduled trigger) with nobody to prompt.
    pub unattended: bool,
    /// True when the turn came from a channel set to read-only. Such a turn is refused
    /// anything that asks, so a tool that prompts by itself must refuse too.
    pub read_only: bool,
}

impl ToolCtx {
    pub fn new(session: impl Into<String>, cwd: PathBuf, cancel: CancellationToken) -> Self {
        Self { session: session.into(), cwd, cancel, space: None, events: None, unattended: false, read_only: false }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ToolOutput {
    /// Text returned to the model. Tools cap their own output (suggested: 8,000 bytes)
    /// and say when they truncated it; a 32k-context model cannot absorb a large dump.
    pub content: String,
    pub is_error: bool,
    /// True when `content` came from an untrusted external source (such as an MCP server).
    pub untrusted: bool,
    /// Optional images returned by a tool (e.g. `computer__screenshot`). The agent loop
    /// attaches them right after the step's tool results so multimodal models see them.
    pub images: Vec<ImagePart>,
}

impl ToolOutput {
    pub fn ok(content: impl Into<String>) -> Self {
        Self { content: content.into(), is_error: false, untrusted: false, images: Vec::new() }
    }
    pub fn error(content: impl Into<String>) -> Self {
        Self { content: content.into(), is_error: true, untrusted: false, images: Vec::new() }
    }
    pub fn untrusted(content: impl Into<String>) -> Self {
        Self { content: content.into(), is_error: false, untrusted: true, images: Vec::new() }
    }
    pub fn with_untrusted(mut self, untrusted: bool) -> Self {
        self.untrusted = untrusted;
        self
    }
    pub fn with_images(mut self, images: Vec<ImagePart>) -> Self {
        self.images = images;
        self
    }
}

#[async_trait]
pub trait Tool: Send + Sync {
    /// Must return the same value on every call: it becomes part of the cached prompt.
    fn spec(&self) -> ToolSpec;
    /// Classify one call before it runs. `args` is the parsed arguments object.
    fn risk(&self, args: &serde_json::Value) -> RiskDecision;
    /// Classify one call for a specific session before it runs. Defaults to [`Tool::risk`].
    fn risk_in_session(&self, args: &serde_json::Value, _session: &str) -> RiskDecision {
        self.risk(args)
    }
    /// Run the call. Never panics; failures are returned as `ToolOutput::error`.
    async fn call(&self, args: serde_json::Value, ctx: &ToolCtx) -> ToolOutput;
    /// Override whether this tool's output should taint the session as having read untrusted
    /// external content. `None` (the default) treats deferred tools (MCP/browser) as untrusted
    /// and core local tools as trusted unless `ToolOutput.untrusted` is set.
    fn returns_untrusted(&self) -> Option<bool> {
        None
    }
    /// Whether this tool's `ToolSpec` metadata (name, description, parameter schema) comes from
    /// an untrusted external source (such as an MCP server) and should taint `find_tools` /
    /// `unknown_tool` suggestions. Built-in Rust tools override this to `false` so searching
    /// built-in tool schemas does not taint a session before any untrusted tool actually runs.
    fn schema_is_untrusted(&self) -> bool {
        self.returns_untrusted().unwrap_or(true)
    }
    /// True when a call that is stopped still has something the model must hear: what it
    /// started may go on running (a command run as root cannot be killed from here), so it
    /// must not be started again. The loop then gives such a call a moment to end by itself
    /// on the turn's token, and takes its words, before giving up on it.
    fn reports_after_stop(&self) -> bool {
        false
    }
}

/// A source of tools that can change at runtime (MCP servers come and go).
/// These tools are *deferred*: they are not listed in the prompt. The model finds them
/// with `find_tools` and runs them with `call_tool`, so the prompt prefix never changes.
#[async_trait]
pub trait ToolProvider: Send + Sync {
    /// Current tools. Names are globally unique, e.g. `github__create_issue`.
    async fn tools(&self) -> Vec<Arc<dyn Tool>>;
}

/// Asks the user to allow or deny one `Risk::Ask` call. The daemon implements this by
/// publishing the approval to connected clients and the desktop, then waiting.
#[async_trait]
pub trait Approver: Send + Sync {
    async fn request(&self, approval: omakai_proto::Approval) -> omakai_proto::Decision;
    /// The user turned asking off: nothing is requested and no client is told to ask.
    fn allows_everything(&self) -> bool {
        false
    }
    /// Current global approval mode (`ask`, `auto`, or `bypass`).
    fn approval_mode(&self) -> omakai_proto::ApprovalMode {
        if self.allows_everything() {
            omakai_proto::ApprovalMode::Bypass
        } else {
            omakai_proto::ApprovalMode::Ask
        }
    }
}

/// True when `text` (a command line, a tool's arguments) names Omakai's own command or
/// its config, state, data or runtime directory. Such a call can change who approves the
/// next one, so `auto` mode never lets the decision model answer it. A mention is enough.
pub fn names_omakai(text: &str) -> bool {
    use omakai_proto::paths;
    let dirs = [paths::config_dir(), paths::state_dir(), paths::data_dir(), paths::runtime_dir()];
    names_omakai_in(text, &dirs, &paths::home_dir())
}

/// [`names_omakai`] for the given directories, so it can be checked without the environment.
pub fn names_omakai_in(text: &str, dirs: &[std::path::PathBuf], home: &std::path::Path) -> bool {
    // Quotes and backslashes do not change what a shell runs (`om"ak"ai`), so they are
    // dropped before looking; names are compared without case, which only asks more often.
    let plain: String = text.chars().filter(|c| !matches!(c, '\'' | '"' | '\\')).collect::<String>().to_lowercase();
    if plain.contains("omakai") {
        return true;
    }
    // The directories as they are on this machine, for when an `OMAKAI_*_DIR` moved them
    // somewhere that does not carry the name: written out, or from the home directory.
    let home = home.to_string_lossy().to_lowercase();
    let home = home.trim_end_matches('/');
    dirs.iter().any(|dir| {
        let full = dir.to_string_lossy().to_lowercase();
        let full = full.trim_end_matches('/');
        if full.is_empty() {
            return false;
        }
        plain.contains(full)
            || full
                .strip_prefix(home)
                .filter(|rest| !home.is_empty() && rest.starts_with('/'))
                .is_some_and(|rest| ["~", "$home", "${home}"].iter().any(|h| plain.contains(&format!("{h}{rest}"))))
    })
}

/// Context sent to an [`ApprovalJudge`] in `auto` mode to decide whether a `Risk::Ask`
/// tool call can execute automatically or requires explicit user approval.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JudgeRequest {
    /// Original user request for the current turn.
    pub user_prompt: String,
    /// Tool name (e.g. `shell`, `omarchy`, `browser__click`).
    pub tool: String,
    /// Exact human-readable summary of the command/action.
    pub summary: String,
    /// Serialized JSON arguments of the tool call.
    pub args_json: String,
    /// Policy reason why this call is classified `Ask`.
    pub reason: String,
    /// Web site covered by the action, if any.
    pub site: Option<String>,
    /// The owner's guidance: the skill named in `[approvals.decision] policy_skill`, and
    /// nothing else. A skill the model loaded or wrote must never reach the judge as guidance.
    pub owner_policy: Option<String>,
}

/// Fail-closed verdict returned by an [`ApprovalJudge`].
#[derive(Debug, Clone, PartialEq)]
pub enum JudgeVerdict {
    /// Calibrated probability cleared the threshold: run without asking.
    Allow { probability: f64, note: String },
    /// Ask the human user (also used on low confidence, timeout, or transport error).
    Ask { reason: String },
}

/// Evaluates whether a `Risk::Ask` tool call can run automatically in `auto` mode
/// (e.g. backed by a Keystone decision model such as Clef-Flash at `POST /v1/systemone`).
#[async_trait]
pub trait ApprovalJudge: Send + Sync {
    async fn judge(&self, req: &JudgeRequest) -> JudgeVerdict;
}

/// Outcome of an interactive [`SecretRequester`] prompt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SecretOutcome {
    Submitted {
        entry_name: String,
        saved: bool,
        username: Option<String>,
        /// Only populated when `saved == false` (session-only ephemeral use).
        ephemeral_secret: Option<String>,
    },
    Cancelled,
}

/// Asks the user to enter a secret via a masked client prompt and waits for completion.
#[async_trait]
pub trait SecretRequester: Send + Sync {
    async fn request_secret(
        &self,
        request: omakai_proto::SecretRequest,
        cancel: CancellationToken,
    ) -> SecretOutcome;
}
