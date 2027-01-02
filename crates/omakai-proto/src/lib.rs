//! Wire protocol between `omakaid` and its clients (`omakai` CLI/TUI, the shell widget).
//!
//! Transport: a unix stream socket at [`paths::socket`], newline-delimited JSON.
//! The client sends one [`Request`] per line. For each request the daemon sends zero or
//! more [`Frame::Event`] lines and then exactly one [`Frame::Result`] or [`Frame::Error`]
//! line, all carrying the request's `id`. Several requests may be in flight on one
//! connection. This crate has no async or IO code so every client can depend on it.

pub mod paths;

use serde::{Deserialize, Serialize};

pub const PROTOCOL_VERSION: u32 = 1;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Request {
    pub id: u64,
    #[serde(flatten)]
    pub call: Call,
}

/// Every method the daemon accepts. Serialized as `{"method": "...", "params": {...}}`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "method", content = "params", rename_all = "snake_case")]
pub enum Call {
    /// -> `Reply::Status`
    Status,
    /// Stream `Event::Status` on every change until the client disconnects. -> `Reply::Ok` at close.
    Subscribe,
    /// Run one user turn. Streams turn events. -> `Reply::Turn`
    Prompt(PromptParams),
    /// The user is about to ask (a popup opened, a chat got focus): have the local model
    /// read everything up to their words now. Returns at once. -> `Reply::Ok`
    Prime { session: Option<String> },
    /// Set the approval mode (`ask`, `auto`, or `bypass`). -> `Reply::Status`
    Mode { mode: ApprovalMode },
    /// Answer a pending approval. -> `Reply::Ok`
    Approve { approval_id: String, decision: Decision },
    /// Answer a pending `Event::SecretRequested` prompt. When `saved` is true, the client
    /// wrote the secret straight into the local vault so the secret never crosses the socket.
    /// -> `Reply::Ok`
    SecretRespond {
        request_id: String,
        submitted: bool,
        #[serde(default)]
        saved: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        entry_name: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        username: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ephemeral_secret: Option<String>,
    },
    /// Stop the running turn of a session. -> `Reply::Ok`
    Cancel { session: String },
    /// Immediately halt desktop automation: enter emergency stop, pause computer input,
    /// and cancel all active turns until `DesktopResume`. -> `Reply::Status`
    EmergencyStop,
    /// Clear desktop emergency stop or pause and resume computer input. -> `Reply::Status`
    DesktopResume,
    /// Hand a follow-up message to the running turn of a session, which reads it before its
    /// next step. -> `Reply::Ok`; `not_found` when no desktop turn is running there and
    /// `busy` when that turn already holds as many messages as it takes. Either way the
    /// message was not taken and is still the client's to send.
    Steer { session: String, text: String },
    /// Sessions started at the desktop, newest first; with `all`, also the ones channels
    /// and triggers started. A daemon from before `all` lists every session. -> `Reply::Sessions`
    SessionsList {
        limit: u32,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        all: bool,
    },
    /// -> `Reply::Transcript`
    SessionGet { session: String },
    /// Recent privacy-preserving tool approval/execution audit entries. -> `Reply::Audit`
    Audit {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        limit: Option<usize>,
    },
    /// -> `Reply::Models`
    ModelList,
    /// Switch recipe. Streams `Event::Progress`. -> `Reply::Model`
    ModelUse {
        name: String,
        /// The download command of a recipe that did not ship with Omakai, exactly as the
        /// person read it and agreed to it in a terminal. The daemon runs such a command
        /// only when this is the command it is about to run. Absent from every client
        /// that cannot show the command and ask: then nothing of the kind is run.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        download_ok: Option<String>,
        /// The digest of the custom engine (its program and its manifest) that a recipe
        /// which did not ship with Omakai registers with Keystone, as the person was shown it
        /// and agreed in a terminal. Absent: no such engine is registered.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        engine_ok: Option<String>,
    },
    /// Stop the running recipe. -> `Reply::Ok`
    ModelStop,
    /// Choose whether the local model sleeps while unused. -> `Reply::Status`
    ModelKeep { mode: KeepMode },
    /// Add a recipe directory, file or git URL. A source holding many recipes is refused
    /// here: the CLI adds by name itself (`omakai model add <source> <name>`), without the
    /// daemon. Kept for clients from before that. -> `Reply::Models`
    ModelAdd { source: String },
    /// Remember an OpenAI-compatible endpoint as a model to switch to. -> `Reply::Models`
    ModelEndpointAdd(EndpointParams),
    /// Forget an endpoint added with `model_endpoint_add`. -> `Reply::Models`
    ModelEndpointRemove { name: String },
    /// -> `Reply::McpServers`
    McpList,
    /// -> `Reply::McpServers`
    McpAdd(McpAddParams),
    /// -> `Reply::McpServers`
    McpRemove { name: String },
    /// -> `Reply::McpServers`
    McpSetEnabled { name: String, enabled: bool },
    /// Run the OAuth login for a remote server. Streams `Event::AuthUrl`. -> `Reply::McpServers`
    McpLogin { name: String },
    /// Store a named secret for an MCP server. -> `Reply::Ok`
    McpSecretSet { server: String, key: String, value: String },
    /// List stored secret key names (never values) for an MCP server. -> `Reply::McpSecrets`
    McpSecretList { server: String },
    /// Forget a stored secret for an MCP server. -> `Reply::McpSecretCleared`
    McpSecretClear { server: String, key: String },
    /// Every skill found. -> `Reply::Skills`
    SkillsList,
    /// Show metadata, companion files and full body of one skill. -> `Reply::Skill`
    SkillShow { name: String },
    /// Enable or disable one skill by name. -> `Reply::Skills`
    SkillSetEnabled { name: String, enabled: bool },
    /// Remove a user skill from `config_dir()/skills/<name>`. -> `Reply::Skills`
    SkillRemove { name: String },
    /// Install a skill from a local file, local directory or raw `SKILL.md` URL. -> `Reply::Skill`
    SkillInstall(SkillInstallParams),
    /// The channels in `~/.config/omakai/channels` and what each is doing. -> `Reply::Channels`
    ChannelsList,
    /// The web sites the person allowed with "always". -> `Reply::Sites`
    SitesList,
    /// Stop allowing a web site. -> `Reply::Sites`, the ones still allowed
    SiteRemove { site: String },
    /// Transcribe an audio file or base64 audio payload into text using the local transcriber.
    /// -> `Reply::Transcribed`
    Transcribe(TranscribeParams),
    /// Re-read config, skills and MCP servers from disk. -> `Reply::Ok`
    Reload,
    /// -> `Reply::Ok`
    Shutdown,
}

/// One image attached to a prompt, either as a local file path or inline base64 data.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ImageInput {
    /// Local path on the machine running the daemon (used by CLI and TUI).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// Raw base64 or `data:<mime>;base64,...` payload (used by channels and the loopback web UI).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data_base64: Option<String>,
    /// Optional declared MIME hint; the daemon always verifies magic bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mime: Option<String>,
}

/// One audio clip attached to a prompt, either as a local file path or inline base64 data.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct AudioInput {
    /// Local audio path on the machine running the daemon (used by CLI and TUI).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// Raw base64 or `data:<mime>;base64,...` audio bytes (used by channels).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data_base64: Option<String>,
    /// Optional format hint (e.g. `wav`, `ogg`); the daemon always verifies magic bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub format: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct PromptParams {
    /// Continue this session; `None` starts a new one.
    pub session: Option<String>,
    pub text: String,
    /// Optional images attached to this turn (PNG, JPEG, WebP, or GIF).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<ImageInput>,
    /// Optional audio clips attached to this turn (normalized to WAV for native audio models).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub audio: Vec<AudioInput>,
    /// Working directory of the client, for the shell tool.
    pub cwd: Option<String>,
    /// Optional Space name to attach to this turn/session (injects space instructions & artifacts).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub space: Option<String>,
    /// Optional local audio file path to transcribe before running the turn.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio_path: Option<String>,
    /// Nobody is there to approve (a trigger): only these commands may run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unattended: Option<Unattended>,
    /// Set by the daemon for turns that come in over a channel; never read from a client,
    /// so a client cannot switch asking off for itself.
    #[serde(skip)]
    pub asking: Option<Asking>,
}

/// Whether a turn asks before changing the system, when that is not left to the bypass setting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Asking {
    /// Ask in the chat the turn came from, unless bypass or auto is on.
    Ask,
    /// Use the configured decision model (Keystone `/v1/systemone`) to decide whether an
    /// `Ask` action can run automatically or requires explicit approval.
    Auto,
    /// Ask nothing, as bypass does, for this turn only.
    Never,
    /// Refuse every state-changing action without asking, even if allowed earlier in the session.
    ReadOnly,
}

/// How Omakai decides whether state-changing tool calls ask the user first.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalMode {
    /// Ask before every state-changing action (the default).
    #[default]
    Ask,
    /// Consult the configured decision model (e.g. Clef-Flash via Keystone) to decide
    /// whether a state-changing action can run automatically or needs user approval.
    Auto,
    /// Allow every `Ask` action without prompting (hard-denied and `always_ask` actions stay protected).
    Bypass,
}

impl ApprovalMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ask => "ask",
            Self::Auto => "auto",
            Self::Bypass => "bypass",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "ask" => Some(Self::Ask),
            "auto" => Some(Self::Auto),
            "bypass" => Some(Self::Bypass),
            _ => None,
        }
    }
}

/// The rules of a turn that runs with nobody watching.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Unattended {
    /// Commands that may run although they would normally ask, `*` standing for anything:
    /// `gio trash *`. Everything else that would ask is refused; nothing is asked.
    pub allow: Vec<String>,
    /// For the benchmark: a command that would be refused is not run either, but the
    /// model is told it was accepted, so a request of several steps carries on and can
    /// be graded by what it tried. Nothing runs that would not have run without this.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub pretend: bool,
    /// Allow `--allow`-matched state-changing calls to run during this unattended turn even
    /// after the session has read untrusted tool output. Off by default.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub allow_tainted_writes: bool,
}

impl Unattended {
    /// Whether a call of `tool` whose approval would show `summary` (the command) is
    /// covered by a pattern. `tool:<name>` covers every call of that tool: only for a
    /// daemon that runs where the tool can do no harm (the benchmark's sandbox).
    pub fn allows(&self, tool: &str, summary: &str) -> bool {
        self.allow.iter().map(|p| p.trim()).any(|pattern| match pattern.strip_prefix("tool:") {
            Some(name) => name == tool,
            None => glob(pattern, summary.trim()),
        })
    }
}

/// Return a per-character mask marking characters strictly inside a closed POSIX
/// single-quoted literal (`'...'`), or `None` when `t` contains any non-ASCII character
/// (preventing legacy multibyte locale quote/backslash swallowing such as GBK `0x5C` trail
/// bytes or GB18030 / EUC-TW incomplete sequences swallowing a closing `'`), multiline or
/// control characters, unclosed quotes, comments, or unquoted/double-quoted shell expansions
/// that could alter quote boundaries. Returning `None` fails closed to strict unquoted
/// matching (so non-ASCII text without shell metacharacters continues to match as before).
fn single_quoted_mask(t: &[char]) -> Option<Vec<bool>> {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum QuoteState {
        Unquoted,
        Single,
        Double,
    }

    if !t.iter().all(|&c| c.is_ascii() && (!c.is_control() || c == '\t')) {
        return None;
    }

    let mut mask = vec![false; t.len()];
    let mut state = QuoteState::Unquoted;
    let mut i = 0;
    while i < t.len() {
        let c = t[i];
        match state {
            QuoteState::Unquoted => match c {
                '\\' => {
                    if i + 1 >= t.len() {
                        return None;
                    }
                    i += 2;
                }
                '\'' => {
                    state = QuoteState::Single;
                    i += 1;
                }
                '"' => {
                    state = QuoteState::Double;
                    i += 1;
                }
                '`' | '#' => return None,
                '$' if matches!(t.get(i + 1), Some('\'' | '"' | '(' | '{' | '[')) => {
                    return None;
                }
                _ => {
                    i += 1;
                }
            },
            QuoteState::Single => {
                if c == '\'' {
                    state = QuoteState::Unquoted;
                } else {
                    mask[i] = true;
                }
                i += 1;
            }
            QuoteState::Double => match c {
                '\\' => {
                    if i + 1 >= t.len() {
                        return None;
                    }
                    i += 2;
                }
                '"' => {
                    state = QuoteState::Unquoted;
                    i += 1;
                }
                '`' => return None,
                '$' if matches!(t.get(i + 1), Some('(' | '{' | '[')) => {
                    return None;
                }
                _ => {
                    i += 1;
                }
            },
        }
    }

    (state == QuoteState::Unquoted).then_some(mask)
}

/// `*` matches any run of characters that cannot start another command: a pattern like
/// `gio trash *` must not also cover `gio trash x; rm -rf ~` or `gio trash ${ (rm -rf ~) }`,
/// while inert punctuation strictly inside a closed POSIX single-quoted argument
/// (`--body '{"reason":"a; b"}'`) is allowed. Everything else matches itself.
/// Uses O(P * T) dynamic programming so multi-wildcard patterns cannot trigger backtracking DoS.
fn glob(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let n = t.len();
    let single_quoted = single_quoted_mask(&t);
    let is_single_quoted = |j: usize| -> bool { single_quoted.as_ref().is_some_and(|m| m[j]) };
    // Can a wildcard step over `t[j]` (and not form unquoted `$(`, `${`, or `$[` with `t[j-1]`)?
    let wild_ok = |j: usize| -> bool {
        if is_single_quoted(j) {
            return true;
        }
        let c = t[j];
        if matches!(c, ';' | '&' | '|' | '`' | '\n' | '>' | '<') {
            return false;
        }
        if matches!(c, '(' | '{' | '[') && j > 0 && t[j - 1] == '$' && !is_single_quoted(j - 1) {
            return false;
        }
        true
    };
    let mut dp = vec![false; n + 1];
    dp[0] = true;
    for &pc in &p {
        let mut next = vec![false; n + 1];
        if pc == '*' {
            // Zero chars matched by `*`.
            next[0] = dp[0];
            for j in 0..n {
                // Either `*` matched empty at `j + 1`, or extended a prior match by `t[j]`.
                // Also reject a wildcard that splits unquoted `$(`, `${`, or `$[` by matching `$` at the boundary.
                let splits_dollar_subst = !is_single_quoted(j)
                    && t[j] == '$'
                    && matches!(t.get(j + 1), Some('(' | '{' | '['));
                let extends = next[j] && wild_ok(j) && !splits_dollar_subst;
                next[j + 1] = dp[j + 1] || extends;
            }
        } else {
            for j in 0..n {
                if dp[j] && pc == t[j] {
                    next[j + 1] = true;
                }
            }
        }
        dp = next;
    }
    dp[n]
}

/// Input for `Call::Transcribe`: either a local audio file `path` or raw `audio_base64` bytes.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct TranscribeParams {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub audio_base64: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mime: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub filename: Option<String>,
}

/// An endpoint to add. The key is never sent: only where the daemon finds it.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct EndpointParams {
    pub name: String,
    pub base_url: String,
    /// Sent as `model` in chat requests.
    pub model: String,
    /// Environment variable (of the daemon) holding the key.
    #[serde(default)]
    pub api_key_env: Option<String>,
    /// File holding the key: the bare key, or JSON with an `api_key` field.
    #[serde(default)]
    pub api_key_file: Option<String>,
    #[serde(default)]
    pub context_tokens: Option<u32>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct McpAddParams {
    pub name: String,
    /// A URL (`https://...`) for a remote server, or a command line for a local one.
    pub target: String,
    #[serde(default)]
    pub env: Vec<(String, String)>,
    /// Extra HTTP headers for a remote server (`KEY=VALUE`). Values may reference `${env:VAR}` or `${secret:key}`.
    #[serde(default)]
    pub headers: Vec<(String, String)>,
    /// Run a local stdio server inside Linux `bwrap` (bubblewrap). Off by default.
    #[serde(default)]
    pub sandbox: bool,
    /// Paths mounted read-write inside the `bwrap` sandbox.
    #[serde(default)]
    pub sandbox_rw: Vec<String>,
    /// Paths mounted read-only inside the `bwrap` sandbox.
    #[serde(default)]
    pub sandbox_ro: Vec<String>,
    /// Drop network access (`--unshare-net`) inside the `bwrap` sandbox.
    #[serde(default)]
    pub sandbox_no_net: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct SkillInstallParams {
    /// Local path to a `SKILL.md` file or skill directory, or an `http(s)://` URL to a raw `SKILL.md`.
    pub source: String,
    /// Optional skill name override.
    #[serde(default)]
    pub name: Option<String>,
    /// Overwrite an existing skill of the same name.
    #[serde(default)]
    pub force: bool,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Decision {
    Allow,
    /// Allow this and identical later requests for the rest of the session.
    AllowSession,
    Deny,
}

/// One line from daemon to client.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(untagged)]
pub enum Frame {
    Event { id: u64, event: Event },
    Result { id: u64, result: Reply },
    Error { id: u64, error: ErrorBody },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ErrorBody {
    /// Stable machine code, e.g. `model_down`, `not_found`, `bad_request`, `internal`.
    pub code: String,
    pub message: String,
}

// `Status` stays inline to avoid breaking callers matching `Event::Status { status }`.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Event {
    /// First event of a `prompt`: the session the turn runs in.
    Session { session: String },
    /// A follow-up message sent while the turn was running was appended to the conversation.
    /// When the model had just finished an answer, `answer` is that answer: the turn goes
    /// on and its reply holds only the last one. Empty when the message was read between
    /// two steps.
    Steered {
        text: String,
        #[serde(default)]
        answer: String,
    },
    /// A follow-up message the turn had accepted was not read after all (the turn failed,
    /// or reached its last step). It is the client's again: send it as the next prompt or
    /// tell the person.
    SteerReturned { text: String },
    TextDelta { text: String },
    ReasoningDelta { text: String },
    /// `agent` is set when a sub-agent of the turn (`agent__run`) runs the tool: its number,
    /// from 1. Absent for the turn's own steps, so a client from before it reads every
    /// event as before.
    ToolStarted {
        call_id: String,
        tool: String,
        summary: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        agent: Option<u32>,
    },
    ToolFinished {
        call_id: String,
        ok: bool,
        preview: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        agent: Option<u32>,
    },
    ApprovalRequested { approval: Approval },
    ApprovalResolved { approval_id: String, decision: Decision },
    SecretRequested { request: SecretRequest },
    SecretResolved { request_id: String, submitted: bool, saved: bool },
    /// One per model call inside the turn.
    Metrics { metrics: TurnMetrics },
    Progress { stage: String, message: String },
    AuthUrl { url: String },
    /// An artifact inside a Space was created or updated during the turn.
    ArtifactUpdated { artifact: ArtifactInfo },
    Status { status: Status },
}

// `Status` stays inline to avoid breaking callers matching `Reply::Status { status }`.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Reply {
    Ok,
    Status { status: Status },
    Turn {
        session: String,
        text: String,
        stopped: StopReason,
        /// Tool calls refused by policy, unattended allow-list, read-only channel, or user denial.
        #[serde(default)]
        refused_calls: u32,
        /// Tool calls that ran and returned an error (or could not be dispatched).
        #[serde(default)]
        failed_calls: u32,
    },
    Sessions { sessions: Vec<SessionInfo> },
    Transcript { session: SessionInfo, entries: Vec<TranscriptEntry> },
    Audit {
        #[serde(default)]
        entries: Vec<AuditEntry>,
    },
    Models { models: Vec<RecipeInfo> },
    Model { model: ActiveModel },
    McpServers { servers: Vec<McpServerInfo> },
    McpSecrets { keys: Vec<String> },
    McpSecretCleared { removed: bool },
    /// `skills` holds the enabled skills only, as it did before a skill could be disabled: a
    /// client that predates `disabled` reads every entry of `skills` as in use. The skills
    /// that are turned off come in `disabled`; both lists are sorted by name.
    Skills {
        skills: Vec<SkillInfo>,
        #[serde(default)]
        disabled: Vec<SkillInfo>,
    },
    Skill { skill: SkillDetail },
    Channels { channels: Vec<ChannelInfo> },
    Sites { sites: Vec<SiteInfo> },
    Transcribed { text: String },
}

/// A web site the person allowed with "always": the agent works inside it without asking.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct SiteInfo {
    /// What was allowed, as the question named it: `shop.example`, or `http://shop.example`
    /// and `shop.example:8443` for a page that is not encrypted or on another port.
    pub site: String,
    /// Unix seconds.
    pub allowed_at: i64,
}

/// One channel: a way to reach Omakai from outside the desktop.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct ChannelInfo {
    pub name: String,
    /// `whatsapp`.
    pub kind: String,
    pub enabled: bool,
    /// `ask`, `auto`, `bypass` or `read_only`.
    pub approvals: String,
    /// `connected`, `connecting`, `unreachable`, `key rejected`, `disabled`, `not running` or `broken`.
    pub state: String,
    /// What is wrong and what to do, when something is.
    pub detail: Option<String>,
    /// Messages received since the daemon started.
    pub messages: u64,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum StopReason {
    Done,
    Cancelled,
    /// The per-turn step limit was reached.
    StepLimit,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum State {
    Idle,
    Thinking,
    WaitingApproval,
    ModelDown,
    /// The model was put to sleep to free its memory; it loads when a question is coming.
    Asleep,
    /// The model is being loaded.
    Loading,
}

/// Whether the local model may be put to sleep while nobody uses it.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum KeepMode {
    /// Sleep when idle, locked or when the GPU is wanted; load when a question is coming.
    #[default]
    Smart,
    /// Never put to sleep.
    AlwaysOn,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Status {
    pub protocol: u32,
    pub version: String,
    pub state: State,
    pub model: Option<ActiveModel>,
    pub pending_approvals: Vec<Approval>,
    /// Secrets currently requested by a running tool.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pending_secrets: Vec<SecretRequest>,
    /// Sessions with a turn in progress.
    pub busy_sessions: Vec<String>,
    /// Active approval mode (ask, auto or bypass).
    #[serde(default)]
    pub approval_mode: ApprovalMode,
    #[serde(default)]
    pub keep: KeepMode,
    /// The model that is asleep and loads on demand, when one is.
    #[serde(default)]
    pub asleep: Option<String>,
    /// Why the model that should be running is not, when loading it failed: what the
    /// person reads instead of "asleep" or "none running", with what to do about it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_problem: Option<String>,
    /// Loopback base URL (`http://127.0.0.1:<port>`) served by `omakaid` for Space artifacts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artifacts_url: Option<String>,
    /// About how many tokens a conversation holds before its first message: the
    /// instructions and the tool list. An estimate (bytes / 4), sent in answer to
    /// `Call::Status` only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fixed_prompt_tokens: Option<u32>,
    /// True when desktop computer-use (`[computer] enabled = true`) is turned on.
    #[serde(default)]
    pub computer_enabled: bool,
    /// True while desktop computer-use mutations are paused (pointer interference, takeover, or emergency stop).
    #[serde(default)]
    pub desktop_paused: bool,
    /// True while an explicit emergency stop is active.
    #[serde(default)]
    pub desktop_emergency_stopped: bool,
    /// Live desktop overlay state for the full-screen overlay and floating capsule.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub desktop_overlay: Option<DesktopOverlay>,
}

/// One numbered marker drawn by the desktop overlay in normalized `0..1000` monitor coordinates.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OverlayMarker {
    pub index: u32,
    pub x: f64,
    pub y: f64,
    #[serde(default)]
    pub width: Option<f64>,
    #[serde(default)]
    pub height: Option<f64>,
}

/// Live visual overlay state reported on [`Status`] while desktop automation is active or paused.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct DesktopOverlay {
    /// `"acting"` | `"approval"` | `"show_me"` | `"paused"`
    #[serde(default)]
    pub mode: String,
    #[serde(default)]
    pub x: Option<f64>,
    #[serde(default)]
    pub y: Option<f64>,
    #[serde(default)]
    pub from_x: Option<f64>,
    #[serde(default)]
    pub from_y: Option<f64>,
    #[serde(default)]
    pub label: Option<String>,
    #[serde(default)]
    pub app: Option<String>,
    #[serde(default)]
    pub approval_id: Option<String>,
    /// Target compositor output/monitor name (e.g. `"DP-1"`, `"HDMI-A-1"`) so multi-monitor
    /// overlays anchor on the right screen.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<String>,
    #[serde(default)]
    pub markers: Vec<OverlayMarker>,
    #[serde(default)]
    pub hide_for_capture: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Approval {
    pub id: String,
    pub session: String,
    pub tool: String,
    /// One line a person can judge, e.g. `omarchy theme set nord`.
    pub summary: String,
    /// Why approval is needed.
    pub reason: String,
    /// Bypass and notification buttons may never approve this call.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub always_ask: bool,
    /// A single-use approval cannot grant permission for the session.
    #[serde(default)]
    pub once_only: bool,
    /// Set when the question is about a whole web site: allowing covers the agent's later
    /// steps inside it for this request, and `Decision::AllowSession` covers them in every
    /// conversation until the site is removed (`Call::SiteRemove`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub site: Option<String>,
    /// Name of the async channel (`whatsapp`, `telegram`, …) that owns this approval's turn,
    /// when it did not originate at the desktop. Omitted for desktop turns.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channel: Option<String>,
}

impl Approval {
    /// Whether this approval offers and accepts "Always" (`Decision::AllowSession`).
    pub fn allows_always(&self) -> bool {
        self.site.is_some() || (!self.always_ask && !self.once_only)
    }
}

/// A running tool needs a credential from the user (password, API key, or token).
/// The client collects it via a masked form and stores it locally when `save` is checked.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SecretRequest {
    pub id: String,
    pub session: String,
    /// Suggested vault entry name (e.g. `github`, `hotmail`).
    pub name: String,
    /// Credential kind: `token`, `api_key`, or `login`.
    #[serde(default)]
    pub kind: String,
    /// Exact canonical origin (`https://<host>[:port]`), when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<String>,
    /// Optional non-secret username or email.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub username: Option<String>,
    /// Optional environment variable name for `vault__exec`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env_var: Option<String>,
    /// Plain-English explanation shown in the in-chat card (e.g. `Sign in to login.live.com`).
    pub prompt: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct TurnMetrics {
    pub prompt_tokens: u32,
    /// Prompt tokens served from the model's cache.
    pub cached_tokens: u32,
    pub completion_tokens: u32,
    pub ttft_ms: Option<u32>,
    pub total_ms: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ActiveModel {
    pub recipe: String,
    /// Name sent as `model` in chat requests.
    pub model: String,
    pub context_tokens: u32,
    /// `local` or `cloud`.
    pub location: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct RecipeInfo {
    pub name: String,
    pub description: String,
    pub context_tokens: Option<u32>,
    pub tokens_per_second: Option<f32>,
    /// e.g. `28/30`.
    pub tool_call_score: Option<String>,
    pub gpu_mib: Option<u32>,
    pub ram_mib: Option<u32>,
    pub download_mib: Option<u32>,
    pub downloaded: bool,
    pub active: bool,
    /// `None` when the recipe fits this machine, else the reason it does not.
    pub unfit_reason: Option<String>,
    /// `shipped`, `community` or `user`.
    pub source: String,
    /// Who runs it: `keystone`, `omarchy` (Omarchy's local models) or `endpoint`.
    /// Empty in JSON written before providers existed.
    #[serde(default)]
    pub provider: String,
    /// The model Omakai suggests for this machine when none was chosen: at most one row.
    #[serde(default)]
    pub recommended: bool,
    /// A recipe its author marked as never to be suggested or started unasked.
    #[serde(default)]
    pub optional: bool,
    /// What must be set up before this model can be used, in plain words ("needs Keystone,
    /// which is not installed"). Not `unfit_reason`: the machine can run it, the program
    /// that runs it is missing or down.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub needs_setup: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct McpServerInfo {
    pub name: String,
    pub target: String,
    /// `stdio` or `http`.
    pub transport: String,
    pub enabled: bool,
    /// `connected`, `disabled`, `needs_login`, `error`.
    pub state: String,
    pub detail: Option<String>,
    pub tools: u32,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SkillInfo {
    pub name: String,
    pub description: String,
    #[serde(default)]
    pub path: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Where the skill comes from: `"user"`, `"agents"`, `"bundled"`, or `"omarchy"`.
    #[serde(default)]
    pub source: String,
}

impl Default for SkillInfo {
    fn default() -> Self {
        Self { name: String::new(), description: String::new(), path: String::new(), enabled: true, source: String::new() }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct SkillDetail {
    #[serde(flatten)]
    pub info: SkillInfo,
    /// Companion files inside the skill directory (excluding `SKILL.md`), sorted.
    #[serde(default)]
    pub files: Vec<String>,
    /// The `SKILL.md` body (without front matter).
    #[serde(default)]
    pub body: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SessionInfo {
    pub id: String,
    pub title: String,
    /// Unix seconds.
    pub updated_at: i64,
    pub turns: u32,
    /// Where the session was started: `desktop`, `channel:<name>` or `trigger`. Set by the
    /// daemon when the session is created and never changed. A daemon from before this
    /// field sends none, which reads as `desktop`.
    #[serde(default = "desktop_origin")]
    pub origin: String,
    /// Space bound to this session, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub space: Option<String>,
}

/// The origin of a session started at the desktop: the chat, a one-shot or the bar widget.
pub const ORIGIN_DESKTOP: &str = "desktop";

fn desktop_origin() -> String {
    ORIGIN_DESKTOP.into()
}

/// A named local project workspace (instructions, optional default cwd, and versioned artifacts).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct SpaceInfo {
    pub name: String,
    pub description: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    pub artifacts: u32,
    /// Unix seconds.
    pub updated_at: i64,
    pub path: String,
}

/// One versioned deliverable stored inside a Space (`artifacts/<name>.<format>`).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct ArtifactInfo {
    pub space: String,
    pub name: String,
    pub title: String,
    /// Normalized file extension, e.g. `md`, `html`, `svg`, `csv`, `txt`, `json`.
    pub format: String,
    pub version: u32,
    pub path: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub summary: String,
    /// Unix seconds.
    pub updated_at: i64,
    pub bytes: u64,
    /// Always `None` now: a preview URL carries the daemon's token, so it is never sent with an
    /// artifact. Kept so that older clients and daemons still parse each other's messages.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct TranscriptEntry {
    /// `user`, `assistant` or `tool`.
    pub role: String,
    pub text: String,
    pub tool: Option<String>,
    /// On a `tool` entry: the call was refused or ended in an error. A daemon from before
    /// this field sends none, which reads as done.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub failed: bool,
}

/// One privacy-preserving tool decision record from the daemon's SQLite `tool_audit` table.
/// Raw command text, typed desktop text, approval summaries, and secret values are never stored.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct AuditEntry {
    pub id: i64,
    pub session_id: String,
    pub seq: i64,
    pub call_id: String,
    pub tool: String,
    /// Lowercase hex SHA-256 of the serialized JSON arguments.
    pub args_sha256: String,
    /// `read_only`, `ask`, or `deny`.
    pub risk: String,
    /// Who authorized or refused the call (`read_only`, `deny`, `person_allow`,
    /// `person_allow_session`, `person_deny`, `bypass`, `auto_judge_allow`, `site_grant`,
    /// `session_allow`, `computer_session`, `unattended_allow`, `unattended_pretend`,
    /// `unattended_refuse`, `unattended_tainted_refuse`, `read_only_channel`, `cancelled`).
    pub decided_by: String,
    /// Calibrated probability when the `auto` decision model authorized the call.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub judge_prob: Option<f64>,
    /// True when the session was tainted by untrusted content at the time of the decision.
    pub tainted: bool,
    /// `ok`, `error`, `refused`, `denied`, or `cancelled`.
    pub outcome: String,
    pub duration_ms: u64,
    /// Unix seconds.
    pub created_at: i64,
}

/// Encode one protocol line, including the trailing newline.
pub fn encode<T: Serialize>(value: &T) -> String {
    let mut line = serde_json::to_string(value).expect("protocol types always serialize");
    line.push('\n');
    line
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_wire_shape() {
        let r = Request { id: 7, call: Call::Prompt(PromptParams { session: None, text: "hi".into(), images: vec![], audio: vec![], cwd: None, space: None, audio_path: None, unattended: None, asking: None }) };
        let v: serde_json::Value = serde_json::from_str(&encode(&r)).unwrap();
        assert_eq!(v["id"], 7);
        assert_eq!(v["method"], "prompt");
        assert_eq!(v["params"]["text"], "hi");
        assert_eq!(serde_json::from_value::<Request>(v).unwrap(), r);
    }

    #[test]
    fn a_tool_event_names_its_sub_agent_only_when_one_ran_it() {
        // The turn's own step goes out as it always did, so an older client reads it unchanged.
        let own = Event::ToolStarted { call_id: "c1".into(), tool: "shell".into(), summary: "ls".into(), agent: None };
        assert_eq!(serde_json::to_string(&own).unwrap(), r#"{"type":"tool_started","call_id":"c1","tool":"shell","summary":"ls"}"#);
        // A frame from an older daemon has no number and reads as the turn's own.
        let old: Event = serde_json::from_str(r#"{"type":"tool_finished","call_id":"c1","ok":true,"preview":"x"}"#).unwrap();
        assert_eq!(old, Event::ToolFinished { call_id: "c1".into(), ok: true, preview: "x".into(), agent: None });
        let sub = Event::ToolFinished { call_id: "a2-c1".into(), ok: false, preview: "x".into(), agent: Some(2) };
        let text = serde_json::to_string(&sub).unwrap();
        assert!(text.contains(r#""agent":2"#), "{text}");
        assert_eq!(serde_json::from_str::<Event>(&text).unwrap(), sub);
    }

    #[test]
    fn model_use_from_an_older_client_agrees_to_no_download_command() {
        let old = r#"{"id":1,"method":"model_use","params":{"name":"fast"}}"#;
        let r: Request = serde_json::from_str(old).unwrap();
        assert_eq!(r.call, Call::ModelUse { name: "fast".into(), download_ok: None, engine_ok: None });
        // Written as it always was when nothing was agreed to, so an older daemon reads it.
        assert_eq!(serde_json::to_value(&r).unwrap()["params"], serde_json::json!({"name": "fast"}));
        let agreed = Call::ModelUse { name: "fast".into(), download_ok: Some("bash download.sh".into()), engine_ok: Some("ab12".into()) };
        let text = serde_json::to_string(&Request { id: 2, call: agreed.clone() }).unwrap();
        assert_eq!(serde_json::from_str::<Request>(&text).unwrap().call, agreed);
    }

    #[test]
    fn recipe_info_without_a_provider_still_parses() {
        let old = r#"{"name":"fast","description":"","context_tokens":null,"tokens_per_second":null,"tool_call_score":null,
            "gpu_mib":null,"ram_mib":null,"download_mib":null,"downloaded":true,"active":false,"unfit_reason":null,"source":"user"}"#;
        let r: RecipeInfo = serde_json::from_str(old).unwrap();
        assert_eq!((r.name.as_str(), r.provider.as_str()), ("fast", ""));
        let new = RecipeInfo { provider: "omarchy".into(), ..r };
        assert_eq!(serde_json::to_value(&new).unwrap()["provider"], "omarchy");
    }

    #[test]
    fn recipe_info_says_what_needs_setting_up_only_when_something_does() {
        let old = r#"{"name":"fast","description":"","context_tokens":null,"tokens_per_second":null,"tool_call_score":null,
            "gpu_mib":null,"ram_mib":null,"download_mib":null,"downloaded":true,"active":false,"unfit_reason":null,"source":"user"}"#;
        let r: RecipeInfo = serde_json::from_str(old).unwrap();
        assert_eq!(r.needs_setup, None);
        // Absent when there is nothing to set up, so an older client reads what it always read.
        assert!(serde_json::to_value(&r).unwrap().get("needs_setup").is_none());
        let waiting = RecipeInfo { needs_setup: Some("needs Keystone, which is not installed".into()), ..r };
        let text = serde_json::to_string(&waiting).unwrap();
        assert_eq!(serde_json::from_str::<RecipeInfo>(&text).unwrap(), waiting);
    }

    #[test]
    fn endpoint_calls_wire_shape() {
        let r: Request = serde_json::from_str(
            r#"{"id":2,"method":"model_endpoint_add","params":{"name":"desk","base_url":"http://127.0.0.1:8080/v1","model":"qwen"}}"#,
        )
        .unwrap();
        let Call::ModelEndpointAdd(p) = &r.call else { panic!("{r:?}") };
        assert_eq!((p.name.as_str(), p.api_key_env.as_deref(), p.context_tokens), ("desk", None, None));
        let remove = Request { id: 3, call: Call::ModelEndpointRemove { name: "desk".into() } };
        assert_eq!(serde_json::to_value(&remove).unwrap()["method"], "model_endpoint_remove");
    }

    #[test]
    fn session_lists_and_origins_work_across_versions() {
        // An older client asks without `all`: it gets what a new one gets by default.
        let old: Request = serde_json::from_str(r#"{"id":4,"method":"sessions_list","params":{"limit":1}}"#).unwrap();
        assert_eq!(old.call, Call::SessionsList { limit: 1, all: false });
        // A new client that does not ask for all sends what an older daemon already knows.
        let plain = serde_json::to_value(Request { id: 4, call: Call::SessionsList { limit: 1, all: false } }).unwrap();
        assert_eq!(plain["params"], serde_json::json!({"limit": 1}));
        let all = serde_json::to_value(Request { id: 4, call: Call::SessionsList { limit: 1, all: true } }).unwrap();
        assert_eq!(all["params"], serde_json::json!({"limit": 1, "all": true}));
        assert_eq!(serde_json::from_value::<Request>(all).unwrap().call, Call::SessionsList { limit: 1, all: true });

        // An older daemon's session has no origin: it reads as a desktop session.
        let s: SessionInfo = serde_json::from_str(r#"{"id":"s1","title":"t","updated_at":1,"turns":2}"#).unwrap();
        assert_eq!(s.origin, ORIGIN_DESKTOP);
        let s = SessionInfo { origin: "channel:telegram".into(), ..s };
        let v = serde_json::to_value(&s).unwrap();
        assert_eq!(v["origin"], "channel:telegram");
        assert_eq!(serde_json::from_value::<SessionInfo>(v).unwrap(), s);
    }

    #[test]
    fn the_approval_mode_works_across_versions() {
        for (mode, word) in [(ApprovalMode::Ask, "ask"), (ApprovalMode::Auto, "auto"), (ApprovalMode::Bypass, "bypass")] {
            let request = Request { id: 9, call: Call::Mode { mode } };
            let wire = serde_json::to_value(&request).unwrap();
            assert_eq!(wire, serde_json::json!({"id": 9, "method": "mode", "params": {"mode": word}}));
            assert_eq!(serde_json::from_value::<Request>(wire).unwrap(), request);
            assert_eq!(ApprovalMode::parse(word), Some(mode));
            assert_eq!(mode.as_str(), word);
        }
        // A mode this version does not know is an error, never a guess at a looser one.
        assert!(serde_json::from_str::<Request>(r#"{"id":9,"method":"mode","params":{"mode":"anything"}}"#).is_err());
        assert_eq!(ApprovalMode::parse("anything"), None);

        let old = r#"{"protocol":1,"version":"0.1.0","state":"idle","model":null,"pending_approvals":[],"busy_sessions":[]}"#;
        let status: Status = serde_json::from_str(old).unwrap();
        assert_eq!(status.approval_mode, ApprovalMode::Ask);
        let new = Status { approval_mode: ApprovalMode::Auto, ..status };
        let wire = serde_json::to_value(&new).unwrap();
        assert_eq!(wire["approval_mode"], "auto");
        assert_eq!(serde_json::from_value::<Status>(wire).unwrap(), new);
    }

    #[test]
    fn a_client_cannot_name_where_its_turn_came_from() {
        // Whatever a client adds to a prompt, nothing about its origin or asking is read.
        let r: Request = serde_json::from_str(
            r#"{"id":1,"method":"prompt","params":{"session":null,"text":"hi","cwd":null,"origin":"channel:telegram","channel":"telegram","asking":"never"}}"#,
        )
        .unwrap();
        assert_eq!(r.call, Call::Prompt(PromptParams { text: "hi".into(), ..PromptParams::default() }));
    }

    #[test]
    fn mcp_headers_and_secret_calls_wire_shape() {
        let old = r#"{"id":4,"method":"mcp_add","params":{"name":"docs","target":"https://example.com/mcp"}}"#;
        let r: Request = serde_json::from_str(old).unwrap();
        let Call::McpAdd(p) = &r.call else { panic!("{r:?}") };
        assert_eq!(p.name, "docs");
        assert!(p.headers.is_empty());
        assert!(p.env.is_empty());

        let with_headers = Request {
            id: 5,
            call: Call::McpAdd(McpAddParams {
                name: "docs".into(),
                target: "https://example.com/mcp".into(),
                headers: vec![("X-Api-Key".into(), "${secret:api_key}".into())],
                ..Default::default()
            }),
        };
        assert_eq!(serde_json::from_str::<Request>(&encode(&with_headers)).unwrap(), with_headers);

        for call in [
            Call::McpSecretSet { server: "docs".into(), key: "api_key".into(), value: "val".into() },
            Call::McpSecretList { server: "docs".into() },
            Call::McpSecretClear { server: "docs".into(), key: "api_key".into() },
        ] {
            let req = Request { id: 6, call };
            assert_eq!(serde_json::from_str::<Request>(&encode(&req)).unwrap(), req);
        }

        for reply in [
            Reply::McpSecrets { keys: vec!["api_key".into()] },
            Reply::McpSecretCleared { removed: true },
        ] {
            let frame = Frame::Result { id: 6, result: reply };
            assert_eq!(serde_json::from_str::<Frame>(&encode(&frame)).unwrap(), frame);
        }
    }

    #[test]
    fn unit_method_needs_no_params() {
        let r: Request = serde_json::from_str(r#"{"id":1,"method":"status"}"#).unwrap();
        assert_eq!(r.call, Call::Status);
    }

    #[test]
    fn frames_round_trip() {
        for f in [
            Frame::Event { id: 1, event: Event::TextDelta { text: "a".into() } },
            Frame::Result { id: 1, result: Reply::Ok },
            Frame::Error { id: 1, error: ErrorBody { code: "x".into(), message: "y".into() } },
        ] {
            assert_eq!(serde_json::from_str::<Frame>(&encode(&f)).unwrap(), f);
        }
    }

    #[test]
    fn skill_info_without_new_fields_still_parses_and_new_calls_round_trip() {
        let old = r#"{"name":"themes","description":"Change themes","path":"/x/SKILL.md"}"#;
        let info: SkillInfo = serde_json::from_str(old).unwrap();
        assert_eq!(info.name, "themes");
        assert!(info.enabled, "older daemons omit enabled; default is true");
        assert_eq!(info.source, "");

        let minimal = r#"{"name":"themes","description":"Change themes"}"#;
        let info2: SkillInfo = serde_json::from_str(minimal).unwrap();
        assert_eq!(info2.path, "");
        assert!(info2.enabled);

        let detail = SkillDetail {
            info: SkillInfo { name: "demo".into(), description: "Desc".into(), path: "/p/SKILL.md".into(), enabled: false, source: "user".into() },
            files: vec!["scripts/run.sh".into()],
            body: "# Demo\n".into(),
        };
        let encoded = encode(&Reply::Skill { skill: detail.clone() });
        assert_eq!(serde_json::from_str::<Reply>(&encoded).unwrap(), Reply::Skill { skill: detail });

        let install_old = r#"{"id":4,"method":"skill_install","params":{"source":"/tmp/SKILL.md"}}"#;
        let req: Request = serde_json::from_str(install_old).unwrap();
        assert_eq!(
            req.call,
            Call::SkillInstall(SkillInstallParams { source: "/tmp/SKILL.md".into(), name: None, force: false })
        );

        for call in [
            Call::SkillShow { name: "demo".into() },
            Call::SkillSetEnabled { name: "demo".into(), enabled: false },
            Call::SkillRemove { name: "demo".into() },
            Call::SkillInstall(SkillInstallParams { source: "https://example.invalid/SKILL.md".into(), name: Some("alt".into()), force: true }),
        ] {
            let r = Request { id: 9, call };
            assert_eq!(serde_json::from_str::<Request>(&encode(&r)).unwrap(), r);
        }
    }

    #[test]
    fn a_skills_reply_keeps_disabled_skills_away_from_older_clients() {
        let skill = |name: &str, enabled: bool| SkillInfo {
            name: name.into(),
            description: "Desc".into(),
            path: format!("/s/{name}/SKILL.md"),
            enabled,
            source: "user".into(),
        };
        let reply = Reply::Skills { skills: vec![skill("on", true)], disabled: vec![skill("off", false)] };
        let encoded = encode(&reply);
        assert_eq!(serde_json::from_str::<Reply>(&encoded).unwrap(), reply);

        // A client from before `disabled` and `enabled` existed reads only `skills`, and counts
        // each entry as in use. The skill that is turned off must not be among them.
        #[derive(Deserialize)]
        struct OldSkill {
            name: String,
        }
        #[derive(Deserialize)]
        #[serde(tag = "type", rename_all = "snake_case")]
        enum OldReply {
            Skills { skills: Vec<OldSkill> },
        }
        let OldReply::Skills { skills } = serde_json::from_str(&encoded).unwrap();
        assert_eq!(skills.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(), ["on"]);

        // A daemon from before `disabled` leaves the field out; every skill it lists is enabled.
        let old = r#"{"type":"skills","skills":[{"name":"themes","description":"Change themes","path":"/x/SKILL.md"}]}"#;
        let Reply::Skills { skills, disabled } = serde_json::from_str(old).unwrap() else { panic!("expected skills") };
        assert_eq!(skills.len(), 1);
        assert!(skills[0].enabled);
        assert!(disabled.is_empty());
    }

    #[test]
    fn an_unattended_turn_allows_only_what_its_patterns_cover() {
        let u = Unattended {
            allow: vec!["gio trash *".into(), "fd *".into(), "uptime".into()],
            pretend: false,
            allow_tainted_writes: false,
        };
        assert!(u.allows("shell", "gio trash /tmp/a b"));
        assert!(u.allows("shell", "fd -t f . ~/Downloads"));
        assert!(u.allows("shell", "uptime"));
        assert!(!u.allows("shell", "uptime -p"));
        assert!(!u.allows("shell", "rm -rf ~"));
        assert!(!u.allows("shell", "echo gio trash x"));
        assert!(!u.allows("shell", "sudo gio trash x"));
        assert!(!Unattended::default().allows("shell", "ls"));
        // A pattern never reaches into a second command.
        for sneaky in ["gio trash x; rm -rf ~", "gio trash x && rm -rf ~", "gio trash x | sh", "gio trash $(rm -rf ~)", "gio trash `rm -rf ~`", "gio trash x > ~/.bashrc", "gio trash x\nrm -rf ~"] {
            assert!(!u.allows("shell", sneaky), "{sneaky}");
        }
        let whole_tool = Unattended {
            allow: vec!["tool:shell".into()],
            pretend: false,
            allow_tainted_writes: false,
        };
        assert!(whole_tool.allows("shell", "anything; at all") && !whole_tool.allows("omarchy", "theme set nord"));
        assert!(glob("a*c*e", "abcde") && !glob("a*c*e", "abcd") && glob("*", "anything") && glob("a*", "a") && !glob("*", "a;b"));
        // Reject `$(`, `${` (bash 5.3 `${ (cmd) }` / `${x@P}`), and `$[` even when `$` falls at the boundary.
        assert!(!glob("echo *(id)", "echo $(id)"));
        assert!(!glob("echo *{id}", "echo ${id}"));
        assert!(!glob("echo *[1]", "echo $[1]"));
        assert!(!u.allows("shell", "gio trash ${ (rm -rf ~) }"));
        assert!(!u.allows("shell", r#"gio trash ${x:=a["$"(cmd)]} $[x]"#));
        assert!(!u.allows("shell", r#"gio trash ${x:="$"(cmd)} ${x@P}"#));
        // Single-quoted ASCII arguments (such as JSON `--body '{...}'` payloads) may carry inert
        // punctuation (`;`, `&`, `|`, `>`, `<`, backticks, `$(...)`, `${...}`, `$[...]`)
        // without letting a second unquoted command, legacy-locale multibyte escape, or double-quoted expansion slip past.
        let ops = Unattended {
            allow: vec!["shardio-ops-responder *".into()],
            pretend: false,
            allow_tainted_writes: true,
        };
        assert!(ops.allows(
            "shell",
            r#"shardio-ops-responder proposals-create --body '{"action":"node.quarantine","targets":["node_kdxMWF","node_3f8fG7"],"reason":"demanded live model has 0 capacity; held-out pairs -> probe & check | <none> `ok` $(inert) ${HOME} $[1]"}'"#,
        ));
        assert!(ops.allows(
            "shell",
            r#"shardio-ops-responder proposals-create --body '{"note":"100\u00a0ms \u2014 cafe; ok"}'"#,
        ));
        // Non-ASCII text without shell metacharacters continues to pass via strict matching.
        assert!(ops.allows(
            "shell",
            "shardio-ops-responder proposals-create --body '{\"note\":\"Faro — Operations Lead\"}'",
        ));
        assert!(ops.allows(
            "shell",
            r#"shardio-ops-responder episode-claim mep_1 --body '{"note":"it'\''s flapping; check peer"}'"#,
        ));
        assert!(ops.allows("shell", r#"shardio-ops-responder list --note "cost is $" --body '{"a":"x;y"}'"#));
        assert!(glob("echo *(id)*", "echo '$(id)'") && !glob("echo *(id)*", "echo $(id)"));
        assert!(glob("echo *{id}*", "echo '${id}'") && !glob("echo *{id}*", "echo ${id}"));
        assert!(glob("echo *[1]*", "echo '$[1]'") && !glob("echo *[1]*", "echo $[1]"));
        for sneaky_quoted in [
            r#"shardio-ops-responder proposals-create --body '{"reason":"a; b"}'; rm -rf ~"#,
            r#"shardio-ops-responder proposals-create --body '{"reason":"a; b"}' && rm -rf ~"#,
            r#"shardio-ops-responder proposals-create --body '{"reason":"a; b"}' | sh"#,
            r#"shardio-ops-responder proposals-create --body '{"reason":"a\'; rm -rf ~"#,
            "shardio-ops-responder 'it'\\\\\\'; rm -rf ~",
            "shardio-ops-responder あ\\' 'x; rm -rf ~ #'",
            "shardio-ops-responder \"あ\\\"\" '; rm -rf ~ #'",
            "shardio-ops-responder proposals-create --body '{\"reason\":\"ok\"}' --note '第1' '; pwn #'",
            "shardio-ops-responder list --note '100\u{202f}5' '; pwn #'",
            "shardio-ops-responder list --note '𐎢' '; pwn #'",
            r#"shardio-ops-responder "foo '; rm -rf ~ ' bar""#,
            r#"shardio-ops-responder "foo \" '; rm -rf ~ ' bar""#,
            r#"shardio-ops-responder "$(echo '"') ; rm -rf ~ '""#,
            r#"shardio-ops-responder "${x#'}; rm -rf ~""#,
            r#"shardio-ops-responder ${ (rm -rf ~) }"#,
            r#"shardio-ops-responder $[1+1]"#,
            r#"shardio-ops-responder "`echo '` ; rm -rf ~ '""#,
            r#"shardio-ops-responder $'a\'; rm -rf ~'"#,
            r#"shardio-ops-responder $"a; rm -rf ~""#,
            "shardio-ops-responder # ' ; rm -rf ~ '",
            "shardio-ops-responder 'unclosed ; rm -rf ~",
            "shardio-ops-responder 'multiline\n; rm -rf ~'",
            "shardio-ops-responder 'trailing;ok' \\",
        ] {
            assert!(!ops.allows("shell", sneaky_quoted), "{sneaky_quoted}");
        }
        // Multi-wildcard mismatch must not backtrack exponentially.
        assert!(!glob("a*a*a*a*a*a*a*a*a*z", &"a".repeat(80)));

        // `allow_tainted_writes` is omitted when false and round-trips when true.
        let plain_wire = serde_json::to_value(&u).unwrap();
        assert!(plain_wire.get("allow_tainted_writes").is_none());
        let override_u = Unattended { allow_tainted_writes: true, ..u };
        let override_wire = serde_json::to_value(&override_u).unwrap();
        assert_eq!(override_wire["allow_tainted_writes"], true);
        assert_eq!(serde_json::from_value::<Unattended>(override_wire).unwrap(), override_u);
    }

    #[test]
    fn steering_works_across_versions() {
        let steer = Request { id: 9, call: Call::Steer { session: "s1".into(), text: "and tomorrow?".into() } };
        let v: serde_json::Value = serde_json::from_str(&encode(&steer)).unwrap();
        assert_eq!(v["method"], "steer");
        assert_eq!(v["params"], serde_json::json!({"session": "s1", "text": "and tomorrow?"}));
        assert_eq!(serde_json::from_value::<Request>(v).unwrap(), steer);

        for event in [
            Event::Steered { text: "and tomorrow?".into(), answer: "It is nord.".into() },
            Event::Steered { text: "and tomorrow?".into(), answer: String::new() },
            Event::SteerReturned { text: "too late".into() },
        ] {
            let frame = Frame::Event { id: 9, event };
            assert_eq!(serde_json::from_str::<Frame>(&encode(&frame)).unwrap(), frame);
        }
        let v: serde_json::Value = serde_json::to_value(Event::SteerReturned { text: "too late".into() }).unwrap();
        assert_eq!(v, serde_json::json!({"type": "steer_returned", "text": "too late"}));

        // A daemon from before `answer` sends the event without it: no answer to show.
        let old: Event = serde_json::from_str(r#"{"type":"steered","text":"and tomorrow?"}"#).unwrap();
        assert_eq!(old, Event::Steered { text: "and tomorrow?".into(), answer: String::new() });
        // And a peer that knows more than this one may add a field to either.
        let newer: Event = serde_json::from_str(r#"{"type":"steered","text":"t","answer":"a","later":1}"#).unwrap();
        assert_eq!(newer, Event::Steered { text: "t".into(), answer: "a".into() });
        let newer: Request = serde_json::from_str(r#"{"id":1,"method":"steer","params":{"session":"s1","text":"t","later":1}}"#).unwrap();
        assert_eq!(newer.call, Call::Steer { session: "s1".into(), text: "t".into() });
    }

    #[test]
    fn prompt_images_and_audio_roundtrip_and_stay_backwards_compatible() {
        // Older clients omit `images` and `audio`; deserializing defaults to empty.
        let old = r#"{"id":3,"method":"prompt","params":{"session":null,"text":"hi","cwd":null}}"#;
        let decoded: Request = serde_json::from_str(old).unwrap();
        let Call::Prompt(params) = decoded.call else { panic!("expected prompt") };
        assert!(params.images.is_empty());
        assert!(params.audio.is_empty());

        // Empty `images` and `audio` are omitted on the wire so older daemons keep accepting text turns.
        let text_only = Request {
            id: 4,
            call: Call::Prompt(PromptParams { text: "hello".into(), ..PromptParams::default() }),
        };
        let encoded_plain = encode(&text_only);
        assert!(!encoded_plain.contains("\"images\""));
        assert!(!encoded_plain.contains("\"audio\""));

        // Non-empty `images` and `audio` round-trip cleanly.
        let with_img = Request {
            id: 5,
            call: Call::Prompt(PromptParams {
                text: "what is this?".into(),
                images: vec![ImageInput { path: Some("/tmp/shot.png".into()), data_base64: None, mime: None }],
                ..PromptParams::default()
            }),
        };
        let encoded = encode(&with_img);
        assert!(encoded.contains("\"images\""));
        assert_eq!(serde_json::from_str::<Request>(&encoded).unwrap(), with_img);

        let with_audio = Request {
            id: 6,
            call: Call::Prompt(PromptParams {
                text: "summarize".into(),
                audio: vec![AudioInput { path: Some("/tmp/note.wav".into()), data_base64: None, format: None }],
                ..PromptParams::default()
            }),
        };
        let encoded_audio = encode(&with_audio);
        assert!(encoded_audio.contains("\"audio\""));
        assert_eq!(serde_json::from_str::<Request>(&encoded_audio).unwrap(), with_audio);
    }

    #[test]
    fn emergency_stop_and_desktop_resume_work_across_versions() {
        for (call, method) in [(Call::EmergencyStop, "emergency_stop"), (Call::DesktopResume, "desktop_resume")] {
            let req = Request { id: 12, call: call.clone() };
            let wire = serde_json::to_value(&req).unwrap();
            assert_eq!(wire, serde_json::json!({"id": 12, "method": method}));
            assert_eq!(serde_json::from_value::<Request>(wire).unwrap(), req);
        }

        // An older daemon's status omits `computer_enabled`, `desktop_paused`, and
        // `desktop_emergency_stopped`: all default to false.
        let old = r#"{"protocol":1,"version":"0.1.0","state":"idle","model":null,"pending_approvals":[],"busy_sessions":[]}"#;
        let status: Status = serde_json::from_str(old).unwrap();
        assert!(!status.computer_enabled);
        assert!(!status.desktop_paused);
        assert!(!status.desktop_emergency_stopped);

        // A new daemon's status round-trips these fields.
        let stopped = Status { computer_enabled: true, desktop_paused: true, desktop_emergency_stopped: true, ..status };
        let wire = serde_json::to_value(&stopped).unwrap();
        assert_eq!(wire["computer_enabled"], true);
        assert_eq!(wire["desktop_paused"], true);
        assert_eq!(wire["desktop_emergency_stopped"], true);
        assert_eq!(serde_json::from_value::<Status>(wire).unwrap(), stopped);
    }

    #[test]
    fn desktop_overlay_round_trips_and_stays_backward_compatible() {
        // An older daemon's status omits `desktop_overlay`: it reads as None.
        let old = r#"{"protocol":1,"version":"0.1.0","state":"idle","model":null,"pending_approvals":[],"busy_sessions":[]}"#;
        let status: Status = serde_json::from_str(old).unwrap();
        assert_eq!(status.desktop_overlay, None);
        // When absent, `desktop_overlay` is omitted on the wire so older clients see the same shape.
        assert!(serde_json::to_value(&status).unwrap().get("desktop_overlay").is_none());

        // Minimal overlay and marker payloads deserialize with defaults for omitted optional fields.
        let minimal_overlay: DesktopOverlay = serde_json::from_str(r#"{"mode":"paused"}"#).unwrap();
        assert_eq!(
            minimal_overlay,
            DesktopOverlay {
                mode: "paused".into(),
                ..DesktopOverlay::default()
            }
        );
        assert!(
            serde_json::to_value(&minimal_overlay).unwrap().get("output").is_none(),
            "output must be omitted when None"
        );
        let minimal_marker: OverlayMarker = serde_json::from_str(r#"{"index":1,"x":250.5,"y":750.0}"#).unwrap();
        assert_eq!(
            minimal_marker,
            OverlayMarker { index: 1, x: 250.5, y: 750.0, width: None, height: None }
        );

        // Full overlay with markers, coordinates, and monitor output round-trips cleanly inside Status.
        let overlay = DesktopOverlay {
            mode: "approval".into(),
            x: Some(512.0),
            y: Some(384.5),
            from_x: Some(120.0),
            from_y: Some(200.0),
            label: Some("Click Save".into()),
            app: Some("firefox".into()),
            approval_id: Some("a42".into()),
            output: Some("DP-2".into()),
            markers: vec![
                OverlayMarker { index: 1, x: 100.0, y: 200.0, width: Some(80.0), height: Some(24.0) },
                OverlayMarker { index: 2, x: 512.0, y: 384.5, width: None, height: None },
            ],
            hide_for_capture: true,
        };
        let with_overlay = Status { desktop_overlay: Some(overlay.clone()), ..status };
        let wire = serde_json::to_value(&with_overlay).unwrap();
        assert_eq!(wire["desktop_overlay"]["mode"], "approval");
        assert_eq!(wire["desktop_overlay"]["approval_id"], "a42");
        assert_eq!(wire["desktop_overlay"]["output"], "DP-2");
        assert_eq!(wire["desktop_overlay"]["hide_for_capture"], true);
        assert_eq!(wire["desktop_overlay"]["markers"][0]["width"], 80.0);
        assert_eq!(serde_json::from_value::<Status>(wire).unwrap(), with_overlay);

        // `Approval.channel` defaults to None and is omitted on the wire for desktop approvals.
        let desk_ap: Approval = serde_json::from_str(
            r#"{"id":"a1","session":"s1","tool":"computer__click","summary":"click","reason":"r"}"#,
        )
        .unwrap();
        assert_eq!(desk_ap.channel, None);
        assert!(serde_json::to_value(&desk_ap).unwrap().get("channel").is_none());
        let chan_ap = Approval { channel: Some("telegram".into()), ..desk_ap };
        let chan_wire = serde_json::to_value(&chan_ap).unwrap();
        assert_eq!(chan_wire["channel"], "telegram");
        assert_eq!(serde_json::from_value::<Approval>(chan_wire).unwrap(), chan_ap);
    }

    #[test]
    fn transcribe_and_audio_path_work_across_versions() {
        let req = Request {
            id: 11,
            call: Call::Transcribe(TranscribeParams { path: Some("/tmp/note.ogg".into()), ..Default::default() }),
        };
        let v: serde_json::Value = serde_json::from_str(&encode(&req)).unwrap();
        assert_eq!(v["method"], "transcribe");
        assert_eq!(v["params"], serde_json::json!({"path": "/tmp/note.ogg"}));
        assert_eq!(serde_json::from_value::<Request>(v).unwrap(), req);

        let reply = Frame::Result { id: 11, result: Reply::Transcribed { text: "hello".into() } };
        assert_eq!(serde_json::from_str::<Frame>(&encode(&reply)).unwrap(), reply);

        // Older clients omit `audio_path`; newer clients omit it when `None`.
        let old_prompt: Request = serde_json::from_str(r#"{"id":1,"method":"prompt","params":{"session":null,"text":"hi","cwd":null}}"#).unwrap();
        let Call::Prompt(p) = old_prompt.call else { panic!("expected prompt") };
        assert_eq!(p.audio_path, None);
        let serialized = serde_json::to_value(&p).unwrap();
        assert!(serialized.get("audio_path").is_none());
    }

    #[test]
    fn turn_counts_and_audit_calls_work_across_versions() {
        // An older daemon omits `refused_calls` and `failed_calls` on Reply::Turn; both default to 0.
        let old_turn = r#"{"type":"turn","session":"s1","text":"Done.","stopped":"done"}"#;
        let reply: Reply = serde_json::from_str(old_turn).unwrap();
        assert_eq!(
            reply,
            Reply::Turn { session: "s1".into(), text: "Done.".into(), stopped: StopReason::Done, refused_calls: 0, failed_calls: 0 }
        );

        let with_counts = Reply::Turn {
            session: "s1".into(),
            text: "Could not run.".into(),
            stopped: StopReason::Done,
            refused_calls: 2,
            failed_calls: 1,
        };
        let wire = serde_json::to_value(&with_counts).unwrap();
        assert_eq!(wire["refused_calls"], 2);
        assert_eq!(wire["failed_calls"], 1);
        assert_eq!(serde_json::from_value::<Reply>(wire).unwrap(), with_counts);

        // Call::Audit defaults omitted fields cleanly and round-trips.
        let bare: Request = serde_json::from_str(r#"{"id":10,"method":"audit","params":{}}"#).unwrap();
        assert_eq!(bare.call, Call::Audit { session: None, limit: None });
        let filtered = Request { id: 11, call: Call::Audit { session: Some("s1".into()), limit: Some(25) } };
        assert_eq!(serde_json::from_str::<Request>(&encode(&filtered)).unwrap(), filtered);

        let entry = AuditEntry {
            id: 7,
            session_id: "s1".into(),
            seq: 3,
            call_id: "c1".into(),
            tool: "shell".into(),
            args_sha256: "a".repeat(64),
            risk: "ask".into(),
            decided_by: "auto_judge_allow".into(),
            judge_prob: Some(0.94),
            tainted: false,
            outcome: "ok".into(),
            duration_ms: 15,
            created_at: 1_700_000_000,
        };
        let audit_reply = Frame::Result { id: 11, result: Reply::Audit { entries: vec![entry] } };
        assert_eq!(serde_json::from_str::<Frame>(&encode(&audit_reply)).unwrap(), audit_reply);
    }
}
