//! The chat's state reducer: keys and protocol frames go in, requests and a view model
//! come out. No terminal and no socket here, so all of it is unit tested.

use std::collections::VecDeque;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use omakai_proto::{
    ActiveModel, Approval, ArtifactInfo, AudioInput, Call, Decision, EndpointParams, Event, Frame, ImageInput, PromptParams, Reply,
    Request, SecretRequest, SessionInfo, State, Status, StopReason, TranscriptEntry,
};

use super::connect::{ConnectModal, ConnectOutcome, RedactedSecret};
use super::mcp::{McpModal, McpOutcome};
use super::picker::{Outcome, Picker};
use super::schedule::{ScheduleOutcome, ScheduleOverlay};
use super::skills::{SkillsModal, SkillsOutcome};
use super::vault::{AddForm, SecretPromptModal, SecretPromptOutcome, VaultOutcome, VaultOverlay, detect_pasted_secret};
use super::spaces::{ArtifactOutcome, ArtifactOverlay, SpaceOutcome, SpaceOverlay};
use crate::client::LOST;
use crate::render;

const HELP: &str = "/help  /model  /vault  /new  /sessions  /quit";

/// Every slash command: `(name, what it does, how it runs)`. `Native` ones are handled by
/// the chat itself; the rest are the `omakai` command of the same name, run as it is with
/// whatever was typed after it, and its output shown in the transcript.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Runs {
    Native,
    Cli,
    /// A shorter way to type another command: these words go in front of the arguments.
    Alias(&'static [&'static str]),
}

const COMMANDS: &[(&str, &str, Runs)] = &[
    ("help", "this list", Runs::Native),
    ("model", "pick a model; or: /model list, /model use <name>, /model connect, /model stop, /model browse", Runs::Native),
    ("new", "start a new session", Runs::Native),
    ("sessions", "open an earlier session", Runs::Native),
    ("quit", "leave the chat", Runs::Native),
    ("status", "what is running", Runs::Cli),
    ("mode", "/mode ask, /mode auto, or /mode bypass: choose how approvals work", Runs::Cli),
    ("bypass", "/bypass on or /bypass off: stop or resume asking for approval", Runs::Cli),
    ("keep", "/keep always or /keep smart: keep the model loaded, or let it sleep", Runs::Alias(&["model", "keep"])),
    ("skill", "/skill list, show, enable, disable, install, remove, new, reload", Runs::Cli),
    ("skills", "manage skills; or /skills <subcommand>", Runs::Native),
    ("trigger", "/trigger list, run, log, show, enable, disable, remove <name>", Runs::Cli),
    ("triggers", "manage schedules, reminders and watches", Runs::Native),
    ("mcp", "manage the MCP servers; or: /mcp list, catalog, add, remove, enable, disable, login, secret list|clear", Runs::Native),
    ("connectors", "the same as /mcp", Runs::Native),
    ("vault", "open credential vault; or: /vault add [name], list, check, remove", Runs::Native),
    ("space", "switch or create a Space; or: /space <name>, /space off", Runs::Native),
    ("spaces", "browse and switch Spaces", Runs::Native),
    ("artifacts", "browse artifacts in the active Space (Ctrl+A toggles pane)", Runs::Native),
    ("artifact", "/artifact list, show, diff, history, open, remove", Runs::Cli),
    ("channel", "/channel list, enable, disable, remove, approvals <name> ask|auto|bypass|read-only", Runs::Cli),
    ("voice", "/voice <audio-file>: transcribe an audio file and send it", Runs::Native),
    ("site", "/site list, remove <site>: web sites the browser works in without asking", Runs::Cli),
    ("audit", "/audit [session] [--limit N]: recent tool approval decisions", Runs::Cli),
    ("schedule", "see active schedules, reminders and file watches; pause, run or cancel them", Runs::Native),
    ("schedules", "the same as /schedule", Runs::Native),
    ("doctor", "check the setup", Runs::Cli),
    ("cancel", "stop every running turn", Runs::Cli),
    ("stop", "emergency stop: pause desktop control and cancel running turns", Runs::Cli),
    ("resume", "resume desktop control after a pause or emergency stop", Runs::Cli),
    ("daemon", "/daemon status or /daemon restart", Runs::Cli),
    ("image", "/image <file> [question]: send an image to the model", Runs::Native),
    ("audio", "/audio <file> [question]: send an audio clip to a native-audio model", Runs::Native),
    ("speak", "/speak <text>: synthesize speech with `[voice.tts]`", Runs::Cli),
    ("connect", "connect to any OpenAI-compatible endpoint; or: /connect <url>", Runs::Native),
    ("clear", "start a new session (same as /new)", Runs::Native),
];
/// The words that may follow a command, for the menu: `(command, [(word, what it does)])`.
/// Only the ones that work from the chat; a test checks each against the `omakai` command.
const SKILL_WORDS: &[(&str, &str)] = &[
    ("list", "every skill and where it comes from"),
    ("show", "one skill in full: show <name>"),
    ("enable", "enable <name>"),
    ("disable", "disable <name>"),
    ("install", "install <file, directory or URL>"),
    ("remove", "remove <name>"),
    ("new", "new <name>: start one from a template"),
    ("reload", "read the skill files again"),
];
const MCP_WORDS: &[(&str, &str)] = &[
    ("list", "servers and their state"),
    ("catalog", "ready-made servers to add"),
    ("add", "add <name> <URL or command>, or add --preset <id>"),
    ("remove", "remove <name>"),
    ("enable", "enable <name>"),
    ("disable", "disable <name>"),
    ("login", "login <name>: sign in in the browser"),
    ("secret", "secret list <server>, secret clear <server> <key>"),
];
const SPACE_WORDS: &[(&str, &str)] = &[
    ("list", "every Space and how many artifacts it holds"),
    ("new", "new <name>: create one; --description and --instructions say more"),
    ("show", "show <name>: its instructions and artifacts"),
    ("instructions", "instructions <name>: print them, or replace them with the words after"),
    ("remove", "remove <name> and its artifacts"),
];
const TRIGGER_WORDS: &[(&str, &str)] = &[
    ("list", "every scheduled task and its next run"),
    ("run", "run <name> now"),
    ("log", "log <name>: what the last runs printed"),
    ("show", "show <name> in full"),
    ("enable", "enable <name>"),
    ("disable", "disable <name>: pause it"),
    ("remove", "remove <name>"),
];
const SUBCOMMANDS: &[(&str, &[(&str, &str)])] = &[
    ("model", &[("list", "every model"), ("use", "use <name>: switch to it"), ("connect", "connect [url]: connect to any OpenAI-compatible endpoint"), ("stop", "stop the running model"), ("keep", "keep always or keep smart"), ("browse", "browse [source]: recipes to add"), ("add", "add <source> <name>: add a recipe"), ("remove", "remove <name>: remove a recipe you added"), ("setup", "what a local model still needs; set it up in a terminal with: omakai model setup")]),
    (
        "vault",
        &[
            ("add", "add [name]: type a secret into a masked form"),
            ("list", "every entry, without its secret"),
            ("check", "check <name> --origin <URL>: whether the entry is bound to that site"),
            ("remove", "remove <name> and its secret"),
        ],
    ),
    ("space", SPACE_WORDS),
    ("spaces", SPACE_WORDS),
    (
        "artifact",
        &[
            ("list", "list [space]: artifacts in one Space, or in all"),
            ("show", "show <space> <name>: print it"),
            ("history", "history <space> <name>: its saved versions"),
            ("diff", "diff <space> <name>: what the last change did"),
            ("open", "open <space> <name> in the preview panel"),
            ("remove", "remove <space> <name> and its history"),
        ],
    ),
    (
        "mode",
        &[
            ("ask", "ask before every state-changing action"),
            ("auto", "let the Keystone decision model decide when to ask"),
            ("bypass", "stop asking for approval"),
        ],
    ),
    ("bypass", &[("on", "stop asking for approval"), ("off", "ask again")]),
    ("keep", &[("always", "keep the model loaded"), ("smart", "let it sleep while unused")]),
    ("skill", SKILL_WORDS),
    ("skills", SKILL_WORDS),
    ("trigger", TRIGGER_WORDS),
    ("schedule", TRIGGER_WORDS),
    ("schedules", TRIGGER_WORDS),
    ("mcp", MCP_WORDS),
    ("connectors", MCP_WORDS),
    (
        "site",
        &[("list", "the sites you allowed with \"always\""), ("remove", "remove <site>: ask again before each step there")],
    ),
    (
        "channel",
        &[
            ("list", "every channel and whether it is connected"),
            ("enable", "enable <name>"),
            ("disable", "disable <name>"),
            ("remove", "remove <name>: disconnect and delete its key"),
            ("approvals", "approvals <name> ask, auto, bypass or read-only"),
        ],
    ),
    ("daemon", &[("status", "is the service running"), ("restart", "restart the service")]),
];
/// Most rows the command menu takes above the input.
pub const MENU_ROWS: usize = 8;
const SCROLL_STEP: usize = 8;
/// How many commands and messages wait behind a running turn at most.
const MAX_QUEUED: usize = 16;
/// How long a new approval ignores the keyboard. None in tests, which press at once.
const APPROVAL_GRACE: std::time::Duration = std::time::Duration::from_millis(if cfg!(test) { 0 } else { 800 });

#[derive(Debug, Clone, PartialEq)]
pub enum Entry {
    User(String),
    Assistant(String),
    /// `agent`: the number of the sub-agent that ran it, when one did.
    Tool { call_id: String, tool: String, summary: String, done: Option<bool>, preview: String, agent: Option<u32> },
    Artifact(ArtifactInfo),
    Notice(String),
    Error(String),
    /// What an `omakai` command run from a slash command printed.
    Output(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    User,
    Assistant,
    Tool,
    ToolFailed,
    Artifact,
    Notice,
    Error,
    Blank,
}

/// One row of the transcript, already wrapped to the width.
#[derive(Debug, Clone, PartialEq)]
pub struct Row {
    pub kind: Kind,
    pub text: String,
}

/// The commands that fit what is typed, shown above the input.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Menu {
    /// `(what Tab puts in the input, what it does)`.
    pub items: Vec<(String, &'static str)>,
    /// The highlighted row. None after a command name until a word is typed or an arrow is
    /// pressed, so Enter can still run the command alone.
    pub selected: Option<usize>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct SessionList {
    pub sessions: Vec<SessionInfo>,
    pub selected: usize,
}

#[derive(Debug, Clone, PartialEq)]
pub enum VaultAction {
    Open { add_name: Option<String> },
    Refresh,
    Save { name: String, entry: omakai_vault::VaultEntry, secret: String },
    SaveForRequest { request_id: String, name: String, entry: omakai_vault::VaultEntry, secret: String },
    Remove { name: String },
}

#[derive(Debug, Clone, PartialEq)]
pub enum VaultEvent {
    Loaded { entries: Vec<(String, omakai_vault::VaultEntry)>, enabled: bool, add_name: Option<String> },
    Refreshed { entries: Vec<(String, omakai_vault::VaultEntry)>, enabled: bool },
    Saved { name: String, entries: Vec<(String, omakai_vault::VaultEntry)>, enabled: bool },
    SavedForRequest {
        request_id: String,
        name: String,
        username: Option<String>,
        entries: Vec<(String, omakai_vault::VaultEntry)>,
        enabled: bool,
    },
    Removed { name: String, entries: Vec<(String, omakai_vault::VaultEntry)>, enabled: bool },
    Error(String),
}

#[derive(Debug, Clone, PartialEq)]
pub enum ConnectAction {
    Probe { seq: u64, url: String, api_key: Option<RedactedSecret> },
}

#[derive(Debug, Clone, PartialEq)]
pub enum ConnectEvent {
    Probed { seq: u64, result: Result<omakai_model::endpoint_connect::ProbeOutcome, omakai_model::endpoint_connect::ProbeError> },
}

#[derive(Debug, Clone, Default, PartialEq)]
pub enum Overlay {
    #[default]
    None,
    Models(Picker),
    Connect(ConnectModal),
    Sessions(SessionList),
    Mcp(McpModal),
    Schedule(ScheduleOverlay),
    Skills(SkillsModal),
    Vault(VaultOverlay),
    SecretPrompt(SecretPromptModal),
    Spaces(SpaceOverlay),
    Artifacts(ArtifactOverlay),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PanelRequest {
    pub space: String,
    pub name: String,
    /// `true` for `Ctrl+O` toggle (collapse if already open); `false` for explicit artifact selection (focus in place).
    pub toggle: bool,
}

#[derive(Debug, Clone)]
struct PendingSteer {
    session: Option<String>,
    text: String,
}

#[derive(Debug, Default)]
pub struct App {
    pub session: Option<String>,
    pub entries: Vec<Entry>,
    pub input: String,
    pub overlay: Overlay,
    pub approvals: VecDeque<Approval>,
    pub secret_requests: VecDeque<SecretRequest>,
    /// Rows scrolled up from the bottom; 0 follows the newest text.
    pub scroll: usize,
    pub quit: bool,
    pub model: Option<ActiveModel>,
    pub state: Option<State>,
    /// `(cached, prompt)` tokens of the last model call.
    pub cache: Option<(u32, u32)>,
    /// Tokens the conversation holds after the last model call: what was sent and the answer.
    pub context_used: Option<u32>,
    /// The rest of the daemon's status, for the header.
    pub approval_mode: omakai_proto::ApprovalMode,
    pub keep: omakai_proto::KeepMode,
    pub asleep: Option<String>,
    pub skills: Option<usize>,
    /// MCP servers: `(connected, configured)`.
    pub mcp: Option<(usize, usize)>,
    /// Vault summary for the header: `(entry_count, tools_enabled)`.
    pub vault_status: Option<(usize, bool)>,
    cwd: Option<String>,
    next_id: u64,
    /// Request id of the running turn.
    turn: Option<u64>,
    switch: Option<u64>,
    /// In-flight `ModelList` sent when opening `/connect` directly so `existing_names` is current.
    connect_names_req: Option<u64>,
    /// In-flight `ModelEndpointAdd` started from `Overlay::Connect`: `(req_id, name, managed_key_file, attached_to_modal)`.
    connect_add: Option<(u64, String, Option<std::path::PathBuf>, bool)>,
    /// In-flight `ModelUse` started right after `connect_add` succeeded: `(req_id, name, attached_to_modal)`.
    connect_use: Option<(u64, String, bool)>,
    /// Async endpoint probe operations run in the CLI process (API keys never cross the socket).
    pub connect_actions: Vec<ConnectAction>,
    /// Optional config-dir override for tests (managed endpoint key files).
    config_dir: Option<std::path::PathBuf>,
    /// Request id of a `/mcp` or modal action so its reply updates the modal (unlike startup `McpList`).
    mcp_req: Option<u64>,
    /// Request id of an interactive `/skills` modal call (`SkillsList`, `SkillSetEnabled`, `SkillShow`).
    skills_req: Option<u64>,
    /// Request id of a `Reload` issued from the `/skills` modal.
    skills_reload: Option<u64>,
    /// In-flight `Call::Transcribe` requests, storing any optional caption typed alongside `/voice`.
    transcribe_reqs: std::collections::HashMap<u64, Option<String>>,
    /// The turn streamed text, so the final reply's text is not shown again.
    streamed: bool,
    /// `-c`: the first session list loads its newest session instead of opening the list.
    continue_last: bool,
    /// `omakai` commands asked for with a slash command, for the terminal loop to run.
    pub to_run: Vec<Vec<String>>,
    /// Local vault operations run inside the CLI process (secrets never cross the socket).
    pub vault_actions: Vec<VaultAction>,
    /// Active Space attached to this chat, if any.
    pub space: Option<String>,
    /// Sibling artifacts in the active Space, displayed in the slim Muse-style sidebar list.
    pub sidebar_artifacts: Vec<ArtifactInfo>,
    /// Whether the slim right-hand Space & Artifact list sidebar is shown (`Ctrl+A`).
    pub sidebar_open: bool,
    /// Selected artifact row inside the slim sidebar.
    pub sidebar_selected: usize,
    /// Most recently viewed or updated artifact `(space, name)` so `Ctrl+O` opens it directly.
    last_artifact: Option<(String, String)>,
    /// Built-in loopback base URL reported by `omakaid` (`Status.artifacts_url`).
    pub artifacts_url: Option<String>,
    /// Preview Panel requests queued for the terminal loop (`Ctrl+O` toggle or `/artifacts` open).
    pub to_open_artifact: Vec<PanelRequest>,
    /// Override spaces root in unit tests.
    spaces_root: Option<std::path::PathBuf>,
    /// `--resume`: the session to open at the start.
    pub resume: Option<String>,
    /// The daemon closed the connection; the next request tries to connect again.
    lost: bool,
    /// When the approval now shown appeared. Keys pressed in the moment after are for
    /// whatever the user was doing, not an answer.
    approval_shown: Option<std::time::Instant>,
    /// Set by the last draw: the always-ask approval now shown did not fit the window.
    pub approval_hidden: bool,
    /// The menu row chosen with the arrows. Any edit of the input forgets it.
    menu_pick: Option<usize>,
    /// What was sent from the input, oldest first, for Up to bring back. A conversation
    /// opened again starts with its own prompts.
    history: Vec<String>,
    /// Where Up and Down stand in `history`. Any edit of the input forgets it.
    history_at: Option<usize>,
    /// What was typed before Up was pressed, for Down to give back.
    draft: String,
    /// Follow-up plain messages submitted before `Event::Session` arrived for the running turn.
    pending_steers: Vec<String>,
    /// True once `Event::Session` confirmed the daemon accepted this client's active turn.
    turn_confirmed: bool,
    /// `Call::Steer` requests not yet answered, with the session each was for. One the
    /// daemon does not take runs as the next prompt of that session, and never in another.
    steer_reqs: std::collections::HashMap<u64, PendingSteer>,
    /// Plain messages whose live steer raced turn completion and should run next.
    fallback_prompts: Vec<String>,
    /// Slash commands (and any prompts submitted after them) queued while a turn is running.
    queued_commands: VecDeque<String>,
    /// True while a queued CLI slash command is running, so later queued commands/prompts wait for it.
    waiting_cli: bool,
    /// When true (`[voice] native_audio = true`), dropped audio paths attach natively via `input_audio`
    /// instead of transcribing with `/voice` (`superwhisper`).
    native_audio: bool,
}

impl App {
    pub fn new(continue_last: bool, cwd: Option<String>) -> Self {
        Self { continue_last, cwd, next_id: 1, ..Self::default() }
    }

    pub fn set_native_audio(&mut self, enabled: bool) {
        self.native_audio = enabled;
    }

    pub fn with_space(mut self, space: Option<String>) -> Self {
        self.space = space.map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
        self
    }

    #[cfg(test)]
    pub fn with_spaces_root(mut self, root: std::path::PathBuf) -> Self {
        self.spaces_root = Some(root);
        self
    }

    fn spaces_store(&self) -> omakai_spaces::Spaces {
        match &self.spaces_root {
            Some(root) => omakai_spaces::Spaces::new(root.clone()),
            None => omakai_spaces::Spaces::default_dir(),
        }
    }

    /// The requests to send right after connecting.
    pub fn start(&mut self) -> Vec<Request> {
        let mut out = vec![self.request(Call::Status), self.request(Call::Subscribe)];
        if !self.continue_last && self.resume.is_none() {
            // A question is coming: a sleeping model loads and reads ahead meanwhile.
            out.push(self.request(Call::Prime { session: None }));
        }
        if self.continue_last {
            // The newest session started at the desktop, not a channel's or a trigger's.
            out.push(self.request(Call::SessionsList { limit: 1, all: false }));
        }
        if let Some(session) = self.resume.take() {
            out.push(self.request(Call::SessionGet { session }));
        }
        // For the header.
        out.push(self.request(Call::SkillsList));
        out.push(self.request(Call::McpList));
        out
    }

    pub fn busy(&self) -> bool {
        self.turn.is_some()
    }

    pub fn set_vault_status(&mut self, count: usize, enabled: bool) {
        self.vault_status = Some((count, enabled));
    }

    pub fn on_connect_event(&mut self, event: ConnectEvent) {
        match event {
            ConnectEvent::Probed { seq, result } => {
                if let Overlay::Connect(modal) = &mut self.overlay {
                    modal.on_probed(seq, result);
                }
            }
        }
    }

    pub fn on_vault_event(&mut self, event: VaultEvent) -> Vec<Request> {
        match event {
            VaultEvent::Loaded { entries, enabled, add_name } => {
                self.set_vault_status(entries.len(), enabled);
                self.overlay = Overlay::Vault(match add_name {
                    Some(name) => VaultOverlay::open_add(entries, enabled, AddForm::with_name(name)),
                    None => VaultOverlay::new(entries, enabled),
                });
            }
            VaultEvent::Refreshed { entries, enabled } => {
                self.set_vault_status(entries.len(), enabled);
                if let Overlay::Vault(overlay) = &mut self.overlay {
                    overlay.enabled = enabled;
                    overlay.set_entries(entries);
                }
            }
            VaultEvent::Saved { name, entries, enabled } => {
                self.set_vault_status(entries.len(), enabled);
                if let Overlay::Vault(overlay) = &mut self.overlay {
                    overlay.enabled = enabled;
                    overlay.on_saved(&name, entries);
                } else {
                    self.notice(format!("Stored `{name}` in the vault."));
                }
            }
            VaultEvent::SavedForRequest { request_id, name, username, entries, enabled } => {
                self.set_vault_status(entries.len(), enabled);
                self.secret_requests.retain(|r| r.id != request_id);
                if matches!(self.overlay, Overlay::SecretPrompt(_)) {
                    self.overlay = Overlay::None;
                }
                self.notice(format!("Stored `{name}` in the secure vault (hidden from the model). Resuming…"));
                return vec![self.request(Call::SecretRespond {
                    request_id,
                    submitted: true,
                    saved: true,
                    entry_name: Some(name),
                    username,
                    ephemeral_secret: None,
                })];
            }
            VaultEvent::Removed { name, entries, enabled } => {
                self.set_vault_status(entries.len(), enabled);
                if let Overlay::Vault(overlay) = &mut self.overlay {
                    overlay.enabled = enabled;
                    overlay.on_removed(&name, entries);
                } else {
                    self.notice(format!("Removed `{name}` from the vault."));
                }
            }
            VaultEvent::Error(msg) => match &mut self.overlay {
                Overlay::Vault(overlay) => overlay.on_error(msg),
                Overlay::SecretPrompt(modal) => {
                    modal.saving = false;
                    modal.error = Some(msg);
                }
                _ => self.entries.push(Entry::Error(msg)),
            },
        }
        vec![]
    }

    fn request(&mut self, call: Call) -> Request {
        let id = self.next_id;
        self.next_id += 1;
        Request { id, call }
    }

    fn notice(&mut self, text: impl Into<String>) {
        self.entries.push(Entry::Notice(text.into()));
    }

    // ---- keys ----

    pub fn on_key(&mut self, key: KeyEvent) -> Vec<Request> {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if ctrl && key.code == KeyCode::Char('c') || ctrl && key.code == KeyCode::Char('d') && self.input.is_empty() {
            self.quit = true;
            return self.cancel_turn();
        }
        match &mut self.overlay {
            Overlay::Models(picker) => {
                return match picker.on_key(key) {
                    Outcome::Stay => vec![],
                    Outcome::Close => {
                        self.overlay = Overlay::None;
                        vec![]
                    }
                    Outcome::Connect => {
                        let names: Vec<String> = picker.recipes.iter().map(|r| r.name.clone()).collect();
                        self.overlay = Overlay::Connect(ConnectModal::new(names, true));
                        vec![]
                    }
                    Outcome::Use(name) => {
                        let request = self.request(Call::ModelUse { name, download_ok: None, engine_ok: None });
                        self.switch = Some(request.id);
                        vec![request]
                    }
                };
            }
            Overlay::Connect(modal) => {
                let return_to_picker = modal.return_to_picker;
                return match modal.on_key(key) {
                    ConnectOutcome::Stay => vec![],
                    ConnectOutcome::Close => {
                        // Keep `connect_names_req`, `connect_add`, and `connect_use` tracked so
                        // late replies are absorbed cleanly without popping open `/model` or
                        // interfering with a freshly re-opened `/connect` modal.
                        if let Some((_, _, _, attached)) = &mut self.connect_add {
                            *attached = false;
                        }
                        if let Some((_, _, attached)) = &mut self.connect_use {
                            *attached = false;
                        }
                        self.overlay = Overlay::None;
                        if return_to_picker {
                            vec![self.request(Call::ModelList)]
                        } else {
                            vec![]
                        }
                    }
                    ConnectOutcome::Probe { seq, url, api_key } => {
                        self.connect_actions.push(ConnectAction::Probe { seq, url, api_key });
                        vec![]
                    }
                    ConnectOutcome::Connect { name, base_url, model, api_key, context_tokens } => {
                        let cfg_dir = self.config_dir.clone().unwrap_or_else(omakai_proto::paths::config_dir);
                        let mut managed_key = None;
                        let api_key_file = if let Some(secret) = api_key {
                            match omakai_model::endpoint_connect::write_managed_key(&cfg_dir, &name, secret.as_str()) {
                                Ok(path) => {
                                    managed_key = Some(path.clone());
                                    Some(path.to_string_lossy().to_string())
                                }
                                Err(e) => {
                                    if let Overlay::Connect(modal) = &mut self.overlay {
                                        modal.on_connect_error(format!("{e:#}"));
                                    }
                                    return vec![];
                                }
                            }
                        } else {
                            None
                        };
                        let params = EndpointParams {
                            name: name.clone(),
                            base_url,
                            model,
                            api_key_env: None,
                            api_key_file,
                            context_tokens,
                        };
                        let request = self.request(Call::ModelEndpointAdd(params));
                        self.connect_add = Some((request.id, name, managed_key, true));
                        vec![request]
                    }
                };
            }
            Overlay::Sessions(list) => {
                let n = list.sessions.len().max(1);
                match key.code {
                    KeyCode::Up | KeyCode::Char('k') => list.selected = (list.selected + n - 1) % n,
                    KeyCode::Down | KeyCode::Char('j') => list.selected = (list.selected + 1) % n,
                    KeyCode::Esc | KeyCode::Char('q') => self.overlay = Overlay::None,
                    KeyCode::Enter => {
                        let chosen = list.sessions.get(list.selected).map(|s| s.id.clone());
                        self.overlay = Overlay::None;
                        if let Some(session) = chosen {
                            return vec![self.request(Call::SessionGet { session })];
                        }
                    }
                    _ => {}
                }
                return vec![];
            }
            Overlay::Spaces(ov) => {
                match ov.on_key(key) {
                    SpaceOutcome::Stay => {}
                    SpaceOutcome::Close => self.overlay = Overlay::None,
                    SpaceOutcome::Select(name) => {
                        self.activate_space(&name);
                        self.overlay = Overlay::None;
                        self.notice(format!("Active space: {name}."));
                    }
                    SpaceOutcome::ClearActive => {
                        self.space = None;
                        self.sidebar_artifacts.clear();
                        self.sidebar_open = false;
                        self.sidebar_selected = 0;
                        self.overlay = Overlay::None;
                        self.notice("Cleared active space.");
                    }
                    SpaceOutcome::Create { name, description, instructions } => {
                        let store = self.spaces_store();
                        let inst = (!instructions.is_empty()).then_some(instructions.as_str());
                        match store.create_space(&name, &description, None, inst) {
                            Ok(_) => {
                                self.activate_space(&name);
                                self.overlay = Overlay::None;
                                self.notice(format!("Created and switched to space `{name}`."));
                            }
                            Err(e) => {
                                if let Overlay::Spaces(ov) = &mut self.overlay
                                    && let super::spaces::SpaceMode::New(ref mut form) = ov.mode
                                {
                                    form.error = Some(format!("{e:#}"));
                                }
                            }
                        }
                    }
                    SpaceOutcome::Delete(name) => {
                        let store = self.spaces_store();
                        let _ = store.remove_space(&name);
                        if self.space.as_deref() == Some(name.as_str()) {
                            self.space = None;
                            self.sidebar_artifacts.clear();
                            self.sidebar_open = false;
                        }
                        let list = store.list_spaces().unwrap_or_default();
                        self.overlay = Overlay::Spaces(SpaceOverlay::new(list, self.space.clone()));
                        self.notice(format!("Deleted space `{name}`."));
                    }
                }
                return vec![];
            }
            Overlay::Mcp(modal) => {
                return match modal.on_key(key) {
                    McpOutcome::Stay => vec![],
                    McpOutcome::Close => {
                        self.overlay = Overlay::None;
                        self.mcp_req = None;
                        vec![]
                    }
                    McpOutcome::SetEnabled { name, enabled } => {
                        let req = self.request(Call::McpSetEnabled { name, enabled });
                        self.mcp_req = Some(req.id);
                        vec![req]
                    }
                    // Enabling a server that is enabled connects it again, and touches nothing else.
                    McpOutcome::Reconnect(name) => {
                        let req = self.request(Call::McpSetEnabled { name, enabled: true });
                        self.mcp_req = Some(req.id);
                        vec![req]
                    }
                    McpOutcome::Login(name) => {
                        let req = self.request(Call::McpLogin { name });
                        self.mcp_req = Some(req.id);
                        vec![req]
                    }
                    McpOutcome::Remove(name) => {
                        let req = self.request(Call::McpRemove { name });
                        self.mcp_req = Some(req.id);
                        vec![req]
                    }
                    McpOutcome::AddPreset(params) => {
                        let req = self.request(Call::McpAdd(params));
                        self.mcp_req = Some(req.id);
                        vec![req]
                    }
                    McpOutcome::Prefill(text) => {
                        self.overlay = Overlay::None;
                        self.mcp_req = None;
                        self.input = text;
                        vec![]
                    }
                };
            }
            Overlay::Schedule(ov) => {
                match ov.on_key(key) {
                    ScheduleOutcome::Stay => {}
                    ScheduleOutcome::Close => self.overlay = Overlay::None,
                    // Each change is the `omakai trigger` command itself, so the timer is looked
                    // after as it is from a terminal. The list is read again when it has answered.
                    ScheduleOutcome::Toggle { name, enabled } => {
                        let verb = if enabled { "enable" } else { "disable" };
                        self.run_cli(&format!("trigger {verb} {name}"), vec!["trigger".into(), verb.into(), name]);
                    }
                    ScheduleOutcome::Run(name) => {
                        self.overlay = Overlay::None;
                        self.run_cli(&format!("trigger run {name}"), vec!["trigger".into(), "run".into(), name]);
                    }
                    ScheduleOutcome::Remove(name) => {
                        self.run_cli(&format!("trigger remove {name}"), vec!["trigger".into(), "remove".into(), name]);
                    }
                }
                return vec![];
            }
            Overlay::Vault(vault) => {
                match vault.on_key(key) {
                    VaultOutcome::Stay => {}
                    VaultOutcome::Close => self.overlay = Overlay::None,
                    VaultOutcome::Save { name, entry, secret } => {
                        self.vault_actions.push(VaultAction::Save { name, entry, secret });
                    }
                    VaultOutcome::Remove { name } => {
                        self.vault_actions.push(VaultAction::Remove { name });
                    }
                    VaultOutcome::UseInChat { reference } => {
                        self.overlay = Overlay::None;
                        if !self.input.is_empty() && !self.input.ends_with(' ') {
                            self.input.push(' ');
                        }
                        self.input.push_str(&reference);
                    }
                }
                return vec![];
            }
            Overlay::Artifacts(ov) => {
                match ov.on_key(key) {
                    ArtifactOutcome::Stay => {}
                    ArtifactOutcome::Close => self.overlay = Overlay::None,
                    ArtifactOutcome::Preview { space, name } | ArtifactOutcome::OpenExternal { space, name } => {
                        self.last_artifact = Some((space.clone(), name.clone()));
                        self.to_open_artifact.push(PanelRequest { space, name, toggle: false });
                        self.overlay = Overlay::None;
                    }
                    ArtifactOutcome::Delete { space, name } => {
                        let store = self.spaces_store();
                        let _ = store.remove_artifact(&space, &name);
                        if let Some(ref sp) = self.space {
                            self.sidebar_artifacts = store.list_artifacts(sp).unwrap_or_default();
                            self.sidebar_selected = self.sidebar_selected.min(self.sidebar_artifacts.len().saturating_sub(1));
                        }
                        self.open_artifacts_overlay();
                        self.notice(format!("Removed artifact `{space}/{name}`."));
                    }
                }
                return vec![];
            }
            Overlay::SecretPrompt(modal) => {
                return match modal.on_key(key) {
                    SecretPromptOutcome::Stay => vec![],
                    SecretPromptOutcome::Cancel { request_id } => {
                        self.overlay = Overlay::None;
                        self.secret_requests.retain(|r| r.id != request_id);
                        vec![self.request(Call::SecretRespond {
                            request_id,
                            submitted: false,
                            saved: false,
                            entry_name: None,
                            username: None,
                            ephemeral_secret: None,
                        })]
                    }
                    SecretPromptOutcome::SaveAndRespond { request_id, name, entry, secret } => {
                        self.vault_actions.push(VaultAction::SaveForRequest { request_id, name, entry, secret });
                        vec![]
                    }
                    SecretPromptOutcome::UseOnce { request_id, name, username, secret } => {
                        self.overlay = Overlay::None;
                        self.secret_requests.retain(|r| r.id != request_id);
                        self.notice(format!("Provided `{name}` for this session only (not saved to disk). Resuming…"));
                        vec![self.request(Call::SecretRespond {
                            request_id,
                            submitted: true,
                            saved: false,
                            entry_name: Some(name),
                            username,
                            ephemeral_secret: Some(secret),
                        })]
                    }
                };
            }
            Overlay::Skills(modal) => {
                return match modal.on_key(key) {
                    SkillsOutcome::Stay => vec![],
                    SkillsOutcome::Close => {
                        self.overlay = Overlay::None;
                        self.skills_req = None;
                        self.skills_reload = None;
                        vec![]
                    }
                    SkillsOutcome::Toggle { name, enabled } => {
                        let req = self.request(Call::SkillSetEnabled { name, enabled });
                        self.skills_req = Some(req.id);
                        vec![req]
                    }
                    SkillsOutcome::Inspect(name) => {
                        let req = self.request(Call::SkillShow { name });
                        self.skills_req = Some(req.id);
                        vec![req]
                    }
                    SkillsOutcome::Reload => {
                        let reload = self.request(Call::Reload);
                        let list = self.request(Call::SkillsList);
                        self.skills_reload = Some(reload.id);
                        self.skills_req = Some(list.id);
                        vec![reload, list]
                    }
                };
            }
            Overlay::None => {}
        }
        // Inline Secure Store card: Enter/a opens the masked modal; Esc/n cancels the request.
        if let Some(req) = self.secret_requests.front().filter(|_| self.input.is_empty() && self.approvals.is_empty()).cloned() {
            match key.code {
                KeyCode::Enter | KeyCode::Char('a' | 'A' | 'y' | 'Y') => {
                    self.overlay = Overlay::SecretPrompt(SecretPromptModal::new(req));
                    return vec![];
                }
                KeyCode::Esc | KeyCode::Char('n' | 'N') => {
                    self.secret_requests.pop_front();
                    return vec![self.request(Call::SecretRespond {
                        request_id: req.id,
                        submitted: false,
                        saved: false,
                        entry_name: None,
                        username: None,
                        ephemeral_secret: None,
                    })];
                }
                _ => {}
            }
        }
        // Only with an empty input, and not in the instant it appears: a letter typed ahead
        // must never answer an approval.
        let settled = self.approval_shown.is_none_or(|shown| shown.elapsed() >= APPROVAL_GRACE);
        if let Some(approval) = self.approvals.front().filter(|_| self.input.is_empty() && settled) {
            let allow_always = approval_allows_always(approval);
            let decision = match key.code {
                // An always-ask command the window was too small to show whole cannot be allowed.
                KeyCode::Char('y' | 'Y') if !(approval.always_ask && self.approval_hidden) => Some(Decision::Allow),
                // What always asks cannot be allowed for the session, except a web site.
                // Accept both `s` and `a` ("always").
                KeyCode::Char('s' | 'S' | 'a' | 'A')
                    if allow_always && !(approval.always_ask && self.approval_hidden) =>
                {
                    Some(Decision::AllowSession)
                }
                KeyCode::Char('n' | 'N') => Some(Decision::Deny),
                _ => None,
            };
            if let Some(decision) = decision {
                let approval_id = approval.id.clone();
                self.approvals.pop_front();
                // The next one in line appears now.
                self.approval_shown = Some(std::time::Instant::now());
                return vec![self.request(Call::Approve { approval_id, decision })];
            }
        }
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        match key.code {
            KeyCode::Char('a') if ctrl => self.toggle_artifact_sidebar(),
            KeyCode::Char('o') if ctrl => {
                if self.sidebar_open
                    && let Some(art) = self.sidebar_artifacts.get(self.sidebar_selected)
                {
                    self.last_artifact = Some((art.space.clone(), art.name.clone()));
                    self.to_open_artifact.push(PanelRequest {
                        space: art.space.clone(),
                        name: art.name.clone(),
                        toggle: true,
                    });
                } else if let Some((ref sp, ref name)) = self.last_artifact {
                    self.to_open_artifact.push(PanelRequest {
                        space: sp.clone(),
                        name: name.clone(),
                        toggle: true,
                    });
                } else if let Some(first) = self.sidebar_artifacts.first() {
                    self.last_artifact = Some((first.space.clone(), first.name.clone()));
                    self.to_open_artifact.push(PanelRequest {
                        space: first.space.clone(),
                        name: first.name.clone(),
                        toggle: true,
                    });
                } else {
                    // Still allow Ctrl+O to collapse an already-open Preview Panel even when no artifact is selected.
                    self.to_open_artifact.push(PanelRequest { space: String::new(), name: String::new(), toggle: true });
                }
            }
            KeyCode::Char(']') if ctrl => self.cycle_sidebar_artifact(1),
            KeyCode::Up if alt => self.cycle_sidebar_artifact(-1),
            KeyCode::Down if alt => self.cycle_sidebar_artifact(1),
            KeyCode::Up | KeyCode::Down => self.arrow(key.code == KeyCode::Down),
            KeyCode::Esc => return self.cancel_turn(),
            KeyCode::Enter => return self.enter(),
            KeyCode::Tab => self.complete(),
            KeyCode::Backspace => {
                self.input.pop();
                self.history_at = None;
                self.menu_pick = None;
            }
            KeyCode::PageUp => self.scroll += SCROLL_STEP,
            KeyCode::PageDown => self.scroll = self.scroll.saturating_sub(SCROLL_STEP),
            KeyCode::Char('u') if ctrl => {
                self.input.clear();
                self.history_at = None;
                self.menu_pick = None;
            }
            // While an approval or secret card waits, the keyboard answers it; do not type into the box.
            KeyCode::Char(c)
                if !ctrl
                    && !key.modifiers.contains(KeyModifiers::ALT)
                    && self.approvals.is_empty()
                    && self.secret_requests.is_empty() =>
            {
                self.input.push(c);
                self.history_at = None;
                self.menu_pick = None;
            }
            _ => {}
        }
        vec![]
    }

    /// Pasted text goes in as typed; line breaks become spaces so a paste never submits.
    /// High-confidence standalone secrets pasted into the chat input are intercepted into
    /// the masked Vault overlay instead of leaking into the prompt or SQLite transcript.
    pub fn on_paste(&mut self, text: &str) {
        if let Overlay::Connect(modal) = &mut self.overlay {
            modal.on_paste(text);
            return;
        }
        if let Overlay::Vault(vault) = &mut self.overlay {
            vault.on_paste(text);
            return;
        }
        if let Overlay::SecretPrompt(modal) = &mut self.overlay {
            modal.on_paste(text);
            return;
        }
        if matches!(self.overlay, Overlay::None) && self.approvals.is_empty() && self.secret_requests.is_empty() {
            if let Some((suggested_name, suggested_env)) = detect_pasted_secret(text) {
                let enabled = self.vault_status.map(|(_, on)| on).unwrap_or(false);
                let form = AddForm::with_intercepted_secret(text.trim().to_string(), suggested_name, suggested_env);
                self.overlay = Overlay::Vault(VaultOverlay::open_add(vec![], enabled, form));
                self.vault_actions.push(VaultAction::Refresh);
                return;
            }
            self.input.extend(text.chars().map(|c| if c == '\n' || c == '\r' { ' ' } else { c }));
            self.history_at = None;
            self.menu_pick = None;
        }
    }

    fn cancel_turn(&mut self) -> Vec<Request> {
        self.pending_steers.clear();
        self.steer_reqs.clear();
        self.fallback_prompts.clear();
        self.queued_commands.clear();
        self.transcribe_reqs.clear();
        self.waiting_cli = false;
        match (&self.turn, &self.session) {
            (Some(_), Some(session)) => {
                let session = session.clone();
                vec![self.request(Call::Cancel { session })]
            }
            _ => vec![],
        }
    }

    fn start_prompt(&mut self, text: String, append_user: bool) -> Vec<Request> {
        let display = text.clone();
        self.start_prompt_with_media(text, Vec::new(), Vec::new(), display, append_user)
    }

    fn start_prompt_with_images(
        &mut self,
        text: String,
        images: Vec<ImageInput>,
        display: String,
        append_user: bool,
    ) -> Vec<Request> {
        self.start_prompt_with_media(text, images, Vec::new(), display, append_user)
    }

    fn start_prompt_with_audio(
        &mut self,
        text: String,
        audio: Vec<AudioInput>,
        display: String,
        append_user: bool,
    ) -> Vec<Request> {
        self.start_prompt_with_media(text, Vec::new(), audio, display, append_user)
    }

    fn start_prompt_with_media(
        &mut self,
        text: String,
        images: Vec<ImageInput>,
        audio: Vec<AudioInput>,
        display: String,
        append_user: bool,
    ) -> Vec<Request> {
        self.scroll = 0;
        self.streamed = false;
        self.turn_confirmed = false;
        if append_user {
            self.entries.push(Entry::User(display));
        }
        let request = self.request(Call::Prompt(PromptParams {
            session: self.session.clone(),
            text,
            images,
            audio,
            cwd: self.cwd.clone(),
            space: self.space.clone(),
            audio_path: None,
            unattended: None,
            asking: None,
        }));
        self.turn = Some(request.id);
        vec![request]
    }

    fn drain_queued(&mut self) -> Vec<Request> {
        if self.waiting_cli {
            return vec![];
        }
        if !self.fallback_prompts.is_empty() {
            let follow_up = std::mem::take(&mut self.fallback_prompts).join("\n");
            return self.start_prompt(follow_up, false);
        }
        let mut out = Vec::new();
        while !self.busy() && !self.waiting_cli {
            let Some(next) = self.queued_commands.pop_front() else {
                break;
            };
            if let Some(cmd) = next.strip_prefix('/') {
                let cli_before = self.to_run.len();
                out.extend(self.slash(cmd.trim()));
                if self.to_run.len() > cli_before {
                    // Wait for this CLI command to finish before running queued commands/prompts behind it.
                    self.waiting_cli = true;
                    break;
                }
            } else {
                let mut combined = next;
                while let Some(front) = self.queued_commands.front() {
                    if front.starts_with('/') {
                        break;
                    }
                    if let Some(more) = self.queued_commands.pop_front() {
                        combined.push('\n');
                        combined.push_str(&more);
                    }
                }
                out.extend(self.start_prompt(combined, true));
            }
        }
        out
    }

    /// Keep `text` to run after what is waiting, and say so with `note`. When too many
    /// are waiting it stays in the input, so nothing typed is lost without a word.
    fn queue(&mut self, text: String, note: String) {
        self.scroll = 0;
        if self.queued_commands.len() < MAX_QUEUED {
            self.input.clear();
            self.queued_commands.push_back(text);
            self.notice(note);
        } else {
            self.input = text;
            self.notice("Not queued: too many are waiting. Send it again when this turn finishes.");
        }
    }

    /// The daemon did not take a message meant for the running turn: that turn had ended,
    /// or holds as many as it takes. It runs as the next prompt of the same conversation,
    /// behind whatever is running by now.
    fn steer_not_taken(&mut self, pending: PendingSteer) -> Vec<Request> {
        if self.session != pending.session {
            self.notice(format!("Not sent, because the conversation changed first: {}", pending.text));
            return vec![];
        }
        if self.busy() || self.waiting_cli {
            self.fallback_prompts.push(pending.text);
            return vec![];
        }
        self.start_prompt(pending.text, false)
    }

    fn submit(&mut self) -> Vec<Request> {
        let text = self.input.trim().to_string();
        if text.is_empty() {
            return vec![];
        }
        self.remember(text.clone());
        if let Some(command) = text.strip_prefix('/') {
            let name = command.split_whitespace().next().unwrap_or_default();
            let known = COMMANDS.iter().any(|(n, _, _)| *n == name) || matches!(name, "models" | "q" | "exit");
            if known {
                self.input.clear();
                let has_args = command.trim().contains(char::is_whitespace);
                let immediate = matches!(name, "quit" | "q" | "exit" | "cancel" | "stop" | "resume" | "help" | "status" | "doctor" | "artifacts" | "voice")
                    || (!has_args && matches!(name, "space" | "spaces" | "schedule" | "schedules" | "triggers" | "vault"));
                if (self.busy() || self.waiting_cli) && !immediate {
                    let note = format!("Queued {text} for when this turn finishes.");
                    self.queue(text, note);
                    return vec![];
                }
                return self.slash(command.trim());
            }
            // "/etc/hosts, what is this?" is a question, not a command.
            if !name.contains('/') && !name.contains('.') {
                self.notice(format!("Unknown command /{name}. See /help."));
                return vec![];
            }
        }
        let base_dir = self.cwd.as_deref().filter(|c| !c.is_empty()).map(std::path::Path::new);
        if let Some(dropped_path) = omakai_core::image::detect_image_path_in(&text, base_dir) {
            if self.busy() || self.waiting_cli {
                let queued = format!("/image {}", dropped_path.display());
                self.queue(queued, "Queued image for when this turn finishes.".into());
                return vec![];
            }
            self.input.clear();
            return self.send_image_turn(dropped_path, String::new());
        }
        if self.native_audio
            && let Some(dropped_path) = omakai_core::audio::detect_audio_path_in(&text, base_dir)
        {
            if self.busy() || self.waiting_cli {
                let queued = format!("/audio {}", dropped_path.display());
                self.queue(queued, "Queued audio clip for when this turn finishes.".into());
                return vec![];
            }
            self.input.clear();
            return self.send_audio_turn(dropped_path, String::new());
        }
        if let Some(audio) = omakai_core::voice::detect_audio_path_in(&text, base_dir) {
            self.input.clear();
            return self.start_transcribe(audio.display().to_string(), None);
        }
        self.dispatch_user_text(text)
    }

    fn start_transcribe(&mut self, path: String, caption: Option<String>) -> Vec<Request> {
        let resolved = match omakai_core::voice::normalize_audio_path(&path) {
            Some(mut p) => {
                if p.is_relative()
                    && let Some(base) = self.cwd.as_deref().filter(|c| !c.is_empty())
                {
                    p = std::path::Path::new(base).join(p);
                }
                p.display().to_string()
            }
            None => path,
        };
        self.scroll = 0;
        self.notice("Transcribing voice note...");
        let req = self.request(Call::Transcribe(omakai_proto::TranscribeParams { path: Some(resolved), ..Default::default() }));
        self.transcribe_reqs.insert(req.id, caption);
        vec![req]
    }

    fn dispatch_user_text(&mut self, text: String) -> Vec<Request> {
        if self.waiting_cli {
            self.queue(text, "Queued message for after the pending command.".into());
            return vec![];
        }
        if self.busy() {
            self.input.clear();
            self.scroll = 0;
            // If a slash command (like `/new`) is already queued ahead, keep ordering by
            // queueing this follow-up behind it instead of steering the old turn.
            if !self.queued_commands.is_empty() {
                self.queue(text, "Queued message for after the pending command.".into());
                return vec![];
            }
            self.entries.push(Entry::User(text.clone()));
            if self.turn_confirmed
                && let Some(session) = self.session.clone()
            {
                let req = self.request(Call::Steer { session: session.clone(), text: text.clone() });
                self.steer_reqs.insert(req.id, PendingSteer { session: Some(session), text });
                return vec![req];
            }
            // Held only until the daemon names the session, which is a moment: no limit.
            self.pending_steers.push(text);
            return vec![];
        }
        self.input.clear();
        self.start_prompt(text, true)
    }

    /// The commands, or the words after one, that start with what is typed so far.
    pub fn menu(&self) -> Option<Menu> {
        // An approval or a secret card has the keyboard: the menu would only cover it.
        if !matches!(self.overlay, Overlay::None) || !self.approvals.is_empty() || !self.secret_requests.is_empty() {
            return None;
        }
        let typed = self.input.strip_prefix('/')?;
        let (items, default): (Vec<(String, &'static str)>, Option<usize>) = match typed.split_once(' ') {
            None => {
                let items: Vec<_> = COMMANDS.iter().filter(|(name, _, _)| name.starts_with(typed)).map(|(name, what, _)| (format!("/{name}"), *what)).collect();
                // `/skill` is complete as it is, although `/skills` also starts with it.
                let exact = items.iter().position(|(text, _)| text[1..] == *typed);
                (items, Some(exact.unwrap_or(0)))
            }
            Some((name, word)) if !word.contains(' ') => {
                let words = SUBCOMMANDS.iter().find(|(command, _)| *command == name).map_or(&[][..], |(_, words)| *words);
                let items = words.iter().filter(|(w, _)| w.starts_with(word)).map(|(w, what)| (format!("/{name} {w}"), *what)).collect();
                (items, (!word.is_empty()).then_some(0))
            }
            Some(_) => return None,
        };
        if items.is_empty() {
            return None;
        }
        let selected = self.menu_pick.map(|pick| pick.min(items.len() - 1)).or(default);
        Some(Menu { items, selected })
    }

    /// Keep what was sent for Up to bring back. Sending the same thing twice keeps one.
    fn remember(&mut self, text: String) {
        self.history_at = None;
        self.draft.clear();
        if self.history.last() != Some(&text) {
            self.history.push(text);
        }
    }

    /// Up and Down walk the command menu when it is open, and what was sent before otherwise.
    /// A command brought back opens the menu; the arrows stay with the history until an edit.
    fn arrow(&mut self, down: bool) {
        if self.history_at.is_none() && self.menu().is_some() {
            return self.move_in_menu(down);
        }
        // An approval or a secret card has the keyboard: filling the input would hide its keys.
        if !self.approvals.is_empty() || !self.secret_requests.is_empty() {
            return;
        }
        let at = match (self.history_at, down) {
            (None, true) => return,
            (None, false) if self.history.is_empty() => return,
            (None, false) => {
                self.draft = std::mem::take(&mut self.input);
                self.history.len() - 1
            }
            (Some(at), false) => at.saturating_sub(1),
            (Some(at), true) if at + 1 < self.history.len() => at + 1,
            // Past the newest: back to what was being typed.
            (Some(_), true) => {
                self.input = std::mem::take(&mut self.draft);
                self.history_at = None;
                self.menu_pick = None;
                return;
            }
        };
        self.input = self.history[at].clone();
        self.history_at = Some(at);
        self.menu_pick = None;
    }

    /// Up and Down walk the menu, round and round.
    fn move_in_menu(&mut self, down: bool) {
        let Some(menu) = self.menu() else { return };
        let n = menu.items.len();
        self.menu_pick = Some(match (menu.selected, down) {
            (None, true) => 0,
            (None, false) => n - 1,
            (Some(at), true) => (at + 1) % n,
            (Some(at), false) => (at + n - 1) % n,
        });
    }

    /// Tab: put the highlighted row in the input, ready for what comes after it.
    fn complete(&mut self) {
        if let Some(Menu { items, selected: Some(at) }) = self.menu() {
            self.input = format!("{} ", items[at].0);
            self.menu_pick = None;
        }
    }

    /// Enter: run what is typed. A half-typed command becomes the highlighted one first; when
    /// that one takes more words, it is only filled in, so nothing runs half said.
    fn enter(&mut self) -> Vec<Request> {
        if let Some(Menu { items, selected: Some(at) }) = self.menu() {
            let chosen = &items[at].0;
            if self.input.trim_end() != chosen {
                let alone = !chosen.contains(' ') && !SUBCOMMANDS.iter().any(|(command, _)| *command == &chosen[1..]);
                if !alone {
                    return {
                        self.complete();
                        vec![]
                    };
                }
                self.input = chosen.clone();
            }
        }
        self.menu_pick = None;
        self.submit()
    }

    /// The loop ran an `omakai` command for a slash command: show what it printed,
    /// and resume draining any queued commands/prompts waiting behind it.
    pub fn on_command_output(&mut self, output: String) -> Vec<Request> {
        let output = output.trim_end();
        // A command the schedule window started has answered: show its triggers as they are now.
        if let Overlay::Schedule(overlay) = &mut self.overlay {
            overlay.refresh(ScheduleOverlay::read_items(), output.lines().next().map(str::to_string));
        }
        self.entries.push(Entry::Output(if output.is_empty() { "Done.".to_string() } else { output.to_string() }));
        self.scroll = 0;
        if self.waiting_cli {
            self.waiting_cli = false;
            return self.drain_queued();
        }
        vec![]
    }

    fn slash(&mut self, command: &str) -> Vec<Request> {
        let mut words = command.split_whitespace();
        let name = words.next().unwrap_or_default();
        let args: Vec<String> = words.map(str::to_string).collect();
        let known = COMMANDS.iter().find(|(n, _, _)| *n == name).map(|(_, _, runs)| *runs);
        let cli = |front: &[&str]| front.iter().map(|w| w.to_string()).chain(args.iter().cloned()).collect::<Vec<_>>();
        match (name, known) {
            ("help", _) => {
                let width = COMMANDS.iter().map(|(n, _, _)| n.len()).max().unwrap_or(0);
                let lines: Vec<String> = COMMANDS.iter().map(|(n, what, _)| format!("/{n:<width$}  {what}")).collect();
                self.entries.push(Entry::User("/help".into()));
                self.entries.push(Entry::Output(lines.join("\n")));
                return vec![];
            }
            // `/connect [url]` opens the native endpoint connect dialog and fetches existing model names.
            ("connect", _) => {
                let initial = args.join(" ");
                self.overlay = Overlay::Connect(ConnectModal::with_url(initial, vec![], false));
                let req = self.request(Call::ModelList);
                self.connect_names_req = Some(req.id);
                return vec![req];
            }
            // `/model connect [url]` (without extra CLI flags) opens the native connect dialog.
            ("model" | "models", _)
                if args.first().map(String::as_str) == Some("connect")
                    && args.len() <= 2
                    && args.get(1).is_none_or(|a| !a.starts_with('-')) =>
            {
                let initial = args.get(1).cloned().unwrap_or_default();
                self.overlay = Overlay::Connect(ConnectModal::with_url(initial, vec![], false));
                let req = self.request(Call::ModelList);
                self.connect_names_req = Some(req.id);
                return vec![req];
            }
            // `/model` alone opens the picker; with words after it, it is the command.
            ("model" | "models", _) if !args.is_empty() => {
                self.run_cli(command, cli(&["model"]));
                return vec![];
            }
            // `/vault` and `/vault add [name]` open the native masked overlay; other subcommands run the CLI.
            ("vault", _) => {
                match args.first().map(String::as_str) {
                    None => self.vault_actions.push(VaultAction::Open { add_name: None }),
                    Some("add") => {
                        let add_name = args.get(1).cloned().unwrap_or_default();
                        self.vault_actions.push(VaultAction::Open { add_name: Some(add_name) });
                    }
                    Some(_) => self.run_cli(command, cli(&["vault"])),
                }
                return vec![];
            }
            // `/skills` alone opens the modal; with words after it, it runs `omakai skill ...`.
            ("skills", _) if !args.is_empty() => {
                self.run_cli(command, cli(&["skill"]));
                return vec![];
            }
            // `/mcp secret set` needs a terminal to read a secret securely without echoing.
            ("mcp" | "connectors", _) if args.first().map(String::as_str) == Some("secret") && args.get(1).map(String::as_str) == Some("set") => {
                let server = args.get(2).map(String::as_str).unwrap_or("<server>");
                let key = args.get(3).map(String::as_str).unwrap_or("<key>");
                self.entries.push(Entry::User(format!("/{command}")));
                self.notice(format!(
                    "Cannot read a secret interactively in the chat. Run this in a terminal so the secret can be read securely without echoing: omakai mcp secret set {server} {key}"
                ));
                self.scroll = 0;
                return vec![];
            }
            // `/mcp` or `/connectors` alone opens the interactive modal; with args it runs `omakai mcp ...`.
            ("mcp" | "connectors", _) if !args.is_empty() => {
                self.run_cli(command, cli(&["mcp"]));
                return vec![];
            }
            ("cancel", _) if self.busy() => {
                return self.cancel_turn();
            }
            (_, Some(Runs::Cli)) => {
                self.run_cli(command, cli(&[name]));
                return vec![];
            }
            (_, Some(Runs::Alias(front))) => {
                self.run_cli(command, cli(front));
                return vec![];
            }
            _ => {}
        }
        match name {
            "image" => {
                let rest = command.strip_prefix("image").unwrap_or("").trim();
                let Some((raw_path, caption)) = split_path_and_caption(rest) else {
                    self.notice("Usage: /image <file> [question]");
                    return vec![];
                };
                let Some(mut path) = omakai_core::image::normalize_image_path(&raw_path) else {
                    self.entries.push(Entry::Error(format!("Invalid image path `{raw_path}`.")));
                    return vec![];
                };
                if path.is_relative()
                    && let Some(ref cwd) = self.cwd
                {
                    path = std::path::PathBuf::from(cwd).join(path);
                }
                if let Err(e) = omakai_core::image::load_image_file(&path) {
                    self.entries.push(Entry::Error(format!("{e:#}")));
                    return vec![];
                }
                self.send_image_turn(path, caption)
            }
            "audio" => {
                let rest = command.strip_prefix("audio").unwrap_or("").trim();
                let Some((raw_path, caption)) = split_path_and_caption(rest) else {
                    self.notice("Usage: /audio <file> [question]");
                    return vec![];
                };
                let Some(mut path) = omakai_core::audio::normalize_audio_path(&raw_path) else {
                    self.entries.push(Entry::Error(format!("Invalid audio path `{raw_path}`.")));
                    return vec![];
                };
                if path.is_relative()
                    && let Some(ref cwd) = self.cwd
                {
                    path = std::path::PathBuf::from(cwd).join(path);
                }
                if !path.is_file() {
                    self.entries.push(Entry::Error(format!("Cannot read audio file `{}`.", path.display())));
                    return vec![];
                }
                self.send_audio_turn(path, caption)
            }
            "model" | "models" => vec![self.request(Call::ModelList)],
            "mcp" | "connectors" => {
                let req = self.request(Call::McpList);
                self.mcp_req = Some(req.id);
                vec![req]
            }
            "skills" => {
                let req = self.request(Call::SkillsList);
                self.skills_req = Some(req.id);
                vec![req]
            }
            "sessions" => vec![self.request(Call::SessionsList { limit: 20, all: args.iter().any(|a| a == "--all") })],
            "voice" => {
                let raw_arg = command.strip_prefix("voice").unwrap_or_default().trim();
                if raw_arg.is_empty() {
                    self.notice("Usage: /voice <audio-file> (or paste/drop an audio file path).");
                    vec![]
                } else {
                    self.start_transcribe(raw_arg.to_string(), None)
                }
            }
            "space" | "spaces" => {
                if let Some(arg) = args.first().map(String::as_str) {
                    match arg {
                        "off" | "none" | "clear" => {
                            self.space = None;
                            self.sidebar_artifacts.clear();
                            self.sidebar_open = false;
                            self.sidebar_selected = 0;
                            self.notice("Cleared active space.");
                        }
                        "list" | "new" | "show" | "instructions" | "remove" => {
                            self.run_cli(command, cli(&["space"]));
                        }
                        slug => {
                            if let Err(e) = omakai_spaces::check_slug(slug) {
                                self.entries.push(Entry::Error(format!("{e:#}")));
                            } else {
                                let store = self.spaces_store();
                                let _ = store.ensure_space(slug);
                                self.activate_space(slug);
                                self.notice(format!("Active space: {slug}."));
                            }
                        }
                    }
                } else {
                    let list = self.spaces_store().list_spaces().unwrap_or_default();
                    self.overlay = Overlay::Spaces(SpaceOverlay::new(list, self.space.clone()));
                }
                vec![]
            }
            "artifacts" => {
                self.open_artifacts_overlay();
                vec![]
            }
            "triggers" | "schedule" | "schedules" => {
                if args.is_empty() {
                    self.overlay = Overlay::Schedule(ScheduleOverlay::load());
                } else {
                    self.run_cli(command, cli(&["trigger"]));
                }
                vec![]
            }
            "quit" | "q" | "exit" => {
                self.quit = true;
                self.cancel_turn()
            }
            "new" | "clear" if self.busy() => {
                self.notice("A turn is still running. Press Esc to stop it, then /new or /clear.");
                vec![]
            }
            "new" | "clear" => {
                self.session = None;
                self.steer_reqs.clear();
                self.entries.clear();
                self.approvals.clear();
                self.cache = None;
                self.context_used = None;
                self.scroll = 0;
                self.notice("New session.");
                vec![]
            }
            other => {
                self.notice(format!("Unknown command /{other}. See /help."));
                vec![]
            }
        }
    }

    fn send_image_turn(&mut self, path: std::path::PathBuf, caption: String) -> Vec<Request> {
        let filename = path.file_name().and_then(|n| n.to_str()).unwrap_or("image");
        let display = if caption.trim().is_empty() {
            format!("[Image: {filename}]")
        } else {
            format!("[Image: {filename}] {}", caption.trim())
        };
        let image = ImageInput { path: Some(path.display().to_string()), data_base64: None, mime: None };
        self.start_prompt_with_images(caption, vec![image], display, true)
    }

    fn send_audio_turn(&mut self, path: std::path::PathBuf, caption: String) -> Vec<Request> {
        let filename = path.file_name().and_then(|n| n.to_str()).unwrap_or("audio");
        let display = if caption.trim().is_empty() {
            format!("[Audio: {filename}]")
        } else {
            format!("[Audio: {filename}] {}", caption.trim())
        };
        let clip = AudioInput { path: Some(path.display().to_string()), data_base64: None, format: None };
        self.start_prompt_with_audio(caption, vec![clip], display, true)
    }

    fn run_cli(&mut self, typed: &str, argv: Vec<String>) {
        self.entries.push(Entry::User(format!("/{typed}")));
        self.scroll = 0;
        self.to_run.push(argv);
    }

    fn open_artifacts_overlay(&mut self) {
        let store = self.spaces_store();
        let items = match &self.space {
            Some(sp) => store.list_artifacts(sp).unwrap_or_default(),
            None => {
                let mut all = Vec::new();
                for sp in store.list_spaces().unwrap_or_default() {
                    all.extend(store.list_artifacts(&sp.name).unwrap_or_default());
                }
                all.sort_by(|a, b| b.updated_at.cmp(&a.updated_at).then_with(|| a.name.cmp(&b.name)));
                all
            }
        };
        self.overlay = Overlay::Artifacts(ArtifactOverlay::new(self.space.clone(), items));
    }

    fn activate_space(&mut self, name: &str) {
        self.space = Some(name.to_string());
        let store = self.spaces_store();
        self.sidebar_artifacts = store.list_artifacts(name).unwrap_or_default();
        self.sidebar_selected = 0;
        if let Some(first) = self.sidebar_artifacts.first() {
            self.last_artifact = Some((first.space.clone(), first.name.clone()));
        }
    }

    fn cycle_sidebar_artifact(&mut self, delta: isize) {
        let store = self.spaces_store();
        if let Some(ref sp) = self.space {
            self.sidebar_artifacts = store.list_artifacts(sp).unwrap_or_default();
        }
        if self.sidebar_artifacts.is_empty() {
            return;
        }
        let n = self.sidebar_artifacts.len() as isize;
        self.sidebar_selected = ((self.sidebar_selected as isize + delta).rem_euclid(n)) as usize;
        if let Some(art) = self.sidebar_artifacts.get(self.sidebar_selected) {
            self.last_artifact = Some((art.space.clone(), art.name.clone()));
        }
    }

    fn toggle_artifact_sidebar(&mut self) {
        if self.sidebar_open {
            self.sidebar_open = false;
            return;
        }
        let store = self.spaces_store();
        if let Some(ref sp) = self.space {
            self.sidebar_artifacts = store.list_artifacts(sp).unwrap_or_default();
        } else {
            let mut all = Vec::new();
            for sp in store.list_spaces().unwrap_or_default() {
                all.extend(store.list_artifacts(&sp.name).unwrap_or_default());
            }
            self.sidebar_artifacts = all;
        }
        self.sidebar_selected = self.sidebar_selected.min(self.sidebar_artifacts.len().saturating_sub(1));
        self.sidebar_open = true;
    }

    // ---- frames ----

    pub fn on_frame(&mut self, frame: Frame) -> Vec<Request> {
        match frame {
            Frame::Event { event, .. } => return self.on_event(event),
            Frame::Result { id, result } => return self.on_reply(id, result),
            Frame::Error { id, error } => {
                if self.transcribe_reqs.remove(&id).is_some() {
                    self.entries.push(Entry::Error(error.message));
                    return vec![];
                }
                if let Some(pending) = self.steer_reqs.remove(&id) {
                    // No running turn, a full one, or a daemon from before steering.
                    if matches!(error.code.as_str(), "not_found" | "busy" | "bad_request") {
                        return self.steer_not_taken(pending);
                    }
                    self.entries.push(Entry::Error(error.message));
                    return vec![];
                }
                if self.connect_names_req == Some(id) {
                    self.connect_names_req = None;
                    return vec![];
                }
                if let Some((req_id, name, managed_key, attached)) = self.connect_add.take() {
                    if req_id == id {
                        if let Some(key_path) = managed_key {
                            let cfg_dir = self.config_dir.clone().unwrap_or_else(omakai_proto::paths::config_dir);
                            omakai_model::endpoint_connect::remove_managed_key(&cfg_dir, &key_path);
                        }
                        if attached && let Overlay::Connect(modal) = &mut self.overlay {
                            modal.on_connect_error(error.message);
                        } else {
                            self.entries.push(Entry::Error(error.message));
                        }
                        return vec![];
                    } else {
                        self.connect_add = Some((req_id, name, managed_key, attached));
                    }
                }
                if let Some((req_id, name, attached)) = self.connect_use.take() {
                    if req_id == id {
                        let msg = format!("Saved `{name}`, but switching failed: {}", error.message);
                        if attached && let Overlay::Connect(modal) = &mut self.overlay {
                            modal.on_connect_error(msg);
                        } else {
                            self.entries.push(Entry::Error(msg));
                        }
                        return vec![];
                    } else {
                        self.connect_use = Some((req_id, name, attached));
                    }
                }
                if self.switch == Some(id) {
                    self.switch = None;
                    if let Overlay::Models(picker) = &mut self.overlay {
                        picker.on_error(error.message);
                        return vec![];
                    }
                }
                if self.mcp_req == Some(id) {
                    self.mcp_req = None;
                    if let Overlay::Mcp(modal) = &mut self.overlay {
                        modal.on_error(error.message);
                        return vec![];
                    }
                }
                if self.skills_req == Some(id) || self.skills_reload == Some(id) {
                    if self.skills_req == Some(id) {
                        self.skills_req = None;
                    }
                    if self.skills_reload == Some(id) {
                        self.skills_reload = None;
                    }
                    if let Overlay::Skills(modal) = &mut self.overlay {
                        modal.on_error(error.message);
                        return vec![];
                    }
                }
                let mut waiting = false;
                if self.turn == Some(id) {
                    self.end_turn();
                    // Whatever failed would most likely fail again, so nothing more is run.
                    waiting = !(self.pending_steers.is_empty()
                        && self.fallback_prompts.is_empty()
                        && self.queued_commands.is_empty()
                        && self.steer_reqs.is_empty());
                    self.pending_steers.clear();
                    self.fallback_prompts.clear();
                    self.queued_commands.clear();
                    self.steer_reqs.clear();
                }
                self.entries.push(Entry::Error(error.message));
                if waiting {
                    self.notice("What you sent while that was running was not taken up. Send it again.");
                }
            }
        }
        vec![]
    }

    /// The daemon closed the connection.
    pub fn on_disconnect(&mut self) {
        self.end_turn();
        self.pending_steers.clear();
        self.steer_reqs.clear();
        self.fallback_prompts.clear();
        self.queued_commands.clear();
        self.transcribe_reqs.clear();
        self.waiting_cli = false;
        self.state = None;
        if self.mcp_req.take().is_some()
            && let Overlay::Mcp(modal) = &mut self.overlay
        {
            modal.on_error(format!("{LOST} (or /daemon start here)."));
        }
        // Say it once per outage, not on every key.
        if !self.lost || !matches!(self.entries.last(), Some(Entry::Error(text)) if text.starts_with(LOST)) {
            self.entries.push(Entry::Error(format!("{LOST} (or /daemon start here), then ask again.")));
        }
        self.lost = true;
    }

    /// Connected again: what to send first, as at the start.
    pub fn on_reconnect(&mut self) -> Vec<Request> {
        self.lost = false;
        self.notice("Connected to the daemon again.");
        vec![self.request(Call::Status), self.request(Call::Subscribe)]
    }

    fn end_turn(&mut self) {
        self.turn = None;
        self.turn_confirmed = false;
        self.approvals.clear();
        self.secret_requests.clear();
        if matches!(self.overlay, Overlay::SecretPrompt(_)) {
            self.overlay = Overlay::None;
        }
        for entry in &mut self.entries {
            if let Entry::Tool { done: done @ None, .. } = entry {
                *done = Some(false);
            }
        }
    }

    fn on_status(&mut self, status: Status) {
        self.state = Some(status.state);
        self.model = status.model;
        self.approval_mode = status.approval_mode;
        self.keep = status.keep;
        self.asleep = status.asleep;
        if status.artifacts_url.is_some() {
            self.artifacts_url = status.artifacts_url;
        }
        // Surface pending secret requests from other sessions (for example a WhatsApp channel turn)
        // so opening `omakai` on the desktop lets the user answer them immediately.
        for req in &status.pending_secrets {
            if !self.secret_requests.iter().any(|r| r.id == req.id) {
                self.secret_requests.push_back(req.clone());
            }
        }
        let active_ids: std::collections::HashSet<&str> =
            status.pending_secrets.iter().map(|r| r.id.as_str()).collect();
        self.secret_requests.retain(|r| active_ids.contains(r.id.as_str()));
        if matches!(&self.overlay, Overlay::SecretPrompt(m) if !active_ids.contains(m.request.id.as_str())) {
            self.overlay = Overlay::None;
        }
    }

    fn on_event(&mut self, event: Event) -> Vec<Request> {
        match event {
            Event::Session { session } => {
                self.session = Some(session.clone());
                if self.turn.is_some() {
                    self.turn_confirmed = true;
                    let pending = std::mem::take(&mut self.pending_steers);
                    if !pending.is_empty() {
                        let mut out = Vec::with_capacity(pending.len());
                        for text in pending {
                            let req = self.request(Call::Steer { session: session.clone(), text: text.clone() });
                            self.steer_reqs.insert(req.id, PendingSteer { session: Some(session.clone()), text });
                            out.push(req);
                        }
                        return out;
                    }
                }
            }
            Event::Steered { .. } => {
                self.streamed = false;
            }
            // The turn accepted it and never read it: it runs when the turn ends.
            Event::SteerReturned { text } => self.fallback_prompts.push(text),
            Event::TextDelta { text } => {
                self.streamed = true;
                match self.entries.last_mut() {
                    Some(Entry::Assistant(existing)) => existing.push_str(&text),
                    _ => self.entries.push(Entry::Assistant(text)),
                }
            }
            // Reasoning is not shown; the status line says "thinking".
            Event::ReasoningDelta { .. } => {}
            Event::ToolStarted { call_id, tool, summary, agent } => {
                self.entries.push(Entry::Tool { call_id, tool, summary, done: None, preview: String::new(), agent });
            }
            Event::ToolFinished { call_id, ok, preview, .. } => {
                for entry in self.entries.iter_mut().rev() {
                    if let Entry::Tool { call_id: id, done, preview: p, .. } = entry
                        && *id == call_id
                    {
                        *done = Some(ok);
                        *p = preview;
                        break;
                    }
                }
            }
            Event::ApprovalRequested { approval } => {
                if !self.approvals.iter().any(|a| a.id == approval.id) {
                    if self.approvals.is_empty() {
                        self.approval_shown = Some(std::time::Instant::now());
                    }
                    self.approvals.push_back(approval);
                }
            }
            Event::ApprovalResolved { approval_id, .. } => self.approvals.retain(|a| a.id != approval_id),
            Event::SecretRequested { request } => {
                if !self.secret_requests.iter().any(|r| r.id == request.id) {
                    self.secret_requests.push_back(request);
                }
            }
            Event::SecretResolved { request_id, .. } => {
                self.secret_requests.retain(|r| r.id != request_id);
                if matches!(&self.overlay, Overlay::SecretPrompt(m) if m.request.id == request_id) {
                    self.overlay = Overlay::None;
                }
            }
            Event::Metrics { metrics } => {
                self.cache = Some((metrics.cached_tokens, metrics.prompt_tokens));
                self.context_used = Some(metrics.prompt_tokens.saturating_add(metrics.completion_tokens));
            }
            Event::Progress { stage, message } => match &mut self.overlay {
                Overlay::Models(picker) => picker.on_progress(&stage, &message),
                Overlay::Connect(modal) => modal.on_progress(&stage, &message),
                _ => self.notice(format!("{stage}: {message}")),
            },
            Event::AuthUrl { url } => {
                if let Overlay::Mcp(modal) = &mut self.overlay {
                    modal.on_auth_url(&url);
                }
                self.notice(format!("Open to sign in: {url}"));
            }
            Event::ArtifactUpdated { artifact } => {
                let store = self.spaces_store();
                self.sidebar_artifacts = store.list_artifacts(&artifact.space).unwrap_or_default();
                self.last_artifact = Some((artifact.space.clone(), artifact.name.clone()));
                if let Some(pos) = self.sidebar_artifacts.iter().position(|a| a.name == artifact.name && a.space == artifact.space) {
                    self.sidebar_selected = pos;
                }
                self.entries.push(Entry::Artifact(artifact));
            }
            Event::Status { status } => self.on_status(status),
        }
        vec![]
    }

    fn on_reply(&mut self, id: u64, reply: Reply) -> Vec<Request> {
        match reply {
            Reply::Status { status } => self.on_status(status),
            Reply::Turn { session, text, stopped, .. } => {
                if self.turn != Some(id) {
                    return vec![];
                }
                if !self.streamed && !text.is_empty() {
                    self.entries.push(Entry::Assistant(text));
                }
                self.end_turn();
                self.session = Some(session);
                match stopped {
                    StopReason::Done => {
                        let leftover = std::mem::take(&mut self.pending_steers);
                        self.fallback_prompts.extend(leftover);
                        return self.drain_queued();
                    }
                    StopReason::Cancelled => {
                        self.steer_reqs.clear();
                        self.pending_steers.clear();
                        self.fallback_prompts.clear();
                        self.queued_commands.clear();
                        self.notice("Stopped.");
                    }
                    StopReason::StepLimit => {
                        self.notice("Stopped at the step limit. Send a message to continue.");
                        return self.drain_queued();
                    }
                }
            }
            Reply::Models { models } => {
                if self.connect_names_req == Some(id) {
                    self.connect_names_req = None;
                    if let Overlay::Connect(modal) = &mut self.overlay {
                        modal.existing_names = models.into_iter().map(|m| m.name).collect();
                    }
                    return vec![];
                }
                if let Some((req_id, name, _, attached)) = self.connect_add.as_ref().cloned()
                    && req_id == id
                {
                    self.connect_add = None;
                    if attached && let Overlay::Connect(modal) = &mut self.overlay {
                        modal.existing_names = models.into_iter().map(|m| m.name).collect();
                        modal.note_saved_name(name.clone());
                        modal.on_progress("switch", &format!("Starting {name}…"));
                        let req = self.request(Call::ModelUse { name: name.clone(), download_ok: None, engine_ok: None });
                        self.connect_use = Some((req.id, name, true));
                        return vec![req];
                    }
                    self.notice(format!("Saved endpoint `{name}`. Switch to it with: /model use {name}"));
                    return vec![];
                }
                match &mut self.overlay {
                    Overlay::Models(picker) => picker.set_recipes(models),
                    _ => self.overlay = Overlay::Models(Picker::new(models)),
                }
            }
            Reply::Model { model } => {
                self.switch = None;
                let (from_connect, close_connect) = match &self.connect_use {
                    Some((req_id, _, attached)) if *req_id == id => (true, *attached),
                    _ => (false, false),
                };
                if from_connect {
                    self.connect_use = None;
                }
                if matches!(self.overlay, Overlay::Models(_)) || (close_connect && matches!(self.overlay, Overlay::Connect(_))) {
                    self.overlay = Overlay::None;
                }
                if from_connect {
                    self.notice(format!("Connected and switched to {}.", render::model(&model)));
                } else {
                    self.notice(format!("Now using {}.", render::model(&model)));
                }
                self.model = Some(model);
                self.cache = None;
                self.context_used = None;
            }
            Reply::Sessions { sessions } => {
                if std::mem::take(&mut self.continue_last) {
                    return match sessions.into_iter().next() {
                        Some(last) => vec![self.request(Call::SessionGet { session: last.id })],
                        None => {
                            self.notice("No earlier session; this is a new one.");
                            vec![]
                        }
                    };
                }
                if sessions.is_empty() {
                    self.notice("No sessions yet.");
                } else {
                    self.overlay = Overlay::Sessions(SessionList { sessions, selected: 0 });
                }
            }
            Reply::Transcript { session, entries } => {
                if self.busy() {
                    self.notice("A turn is still running. Press Esc to stop it, then /sessions.");
                    return vec![];
                }
                self.session = Some(session.id);
                if self.space.is_none() && session.space.is_some() {
                    self.space = session.space;
                }
                self.entries = entries.into_iter().map(from_transcript).collect();
                // Up reaches this conversation's prompts first, then what was sent since the chat opened.
                let mut history: Vec<String> =
                    self.entries.iter().filter_map(|e| if let Entry::User(text) = e { Some(text.clone()) } else { None }).collect();
                let sent: Vec<String> = std::mem::take(&mut self.history).into_iter().filter(|text| !history.contains(text)).collect();
                history.extend(sent);
                self.history = history;
                self.history_at = None;
                self.approvals.clear();
                self.cache = None;
                self.context_used = None;
                self.scroll = 0;
            }
            Reply::Skills { skills, disabled } => {
                let skills = crate::client::all_skills(skills, disabled);
                self.skills = Some(skills.iter().filter(|s| s.enabled).count());
                if self.skills_req == Some(id) {
                    self.skills_req = None;
                    self.skills_reload = None;
                    match &mut self.overlay {
                        Overlay::Skills(modal) => modal.set_skills(skills),
                        _ => self.overlay = Overlay::Skills(SkillsModal::new(skills)),
                    }
                }
            }
            Reply::Skill { skill } => {
                if self.skills_req == Some(id) {
                    self.skills_req = None;
                    if let Overlay::Skills(modal) = &mut self.overlay {
                        modal.set_detail(skill);
                    }
                }
            }
            // The chat shows channels through `/channel` and allowed sites through `/site`,
            // which print the CLI's own lists.
            Reply::Channels { .. } | Reply::Sites { .. } => {}
            Reply::Transcribed { text } => {
                if let Some(caption) = self.transcribe_reqs.remove(&id) {
                    let prompt = omakai_core::voice::format_voice_inbound(&text, caption.as_deref());
                    return self.dispatch_user_text(prompt);
                }
            }
            Reply::McpServers { servers } => {
                self.mcp = Some((servers.iter().filter(|s| s.state == "connected").count(), servers.len()));
                let open_or_update = self.mcp_req == Some(id) || matches!(self.overlay, Overlay::Mcp(_));
                if self.mcp_req == Some(id) {
                    self.mcp_req = None;
                }
                if open_or_update {
                    match &mut self.overlay {
                        Overlay::Mcp(modal) => modal.set_servers(servers),
                        _ => self.overlay = Overlay::Mcp(McpModal::new(servers)),
                    }
                }
            }
            Reply::McpSecrets { .. } | Reply::McpSecretCleared { .. } | Reply::Audit { .. } => {}
            Reply::Ok => {
                self.steer_reqs.remove(&id);
                if self.skills_reload == Some(id) {
                    self.skills_reload = None;
                }
            }
        }
        vec![]
    }

    // ---- view model ----

    /// The transcript as wrapped rows, oldest first.
    pub fn rows(&self, width: usize) -> Vec<Row> {
        let width = width.max(8);
        let mut rows: Vec<Row> = Vec::new();
        let mut push = |kind: Kind, text: String| rows.push(Row { kind, text });
        for (i, entry) in self.entries.iter().enumerate() {
            // A blank row separates blocks, but consecutive tool lines stay together.
            let tool = matches!(entry, Entry::Tool { .. });
            if i > 0 && !(tool && matches!(self.entries[i - 1], Entry::Tool { .. })) {
                push(Kind::Blank, String::new());
            }
            match entry {
                Entry::User(text) => {
                    for (n, line) in render::wrap(text, width - 2).into_iter().enumerate() {
                        push(Kind::User, format!("{}{line}", if n == 0 { "> " } else { "  " }));
                    }
                }
                Entry::Assistant(text) => {
                    for line in render::wrap(text.trim_end(), width) {
                        push(Kind::Assistant, line);
                    }
                }
                Entry::Tool { tool, summary, done, preview, agent, .. } => {
                    // The summary usually starts with the tool's name already.
                    let what = if summary.starts_with(tool.as_str()) { summary.clone() } else { format!("{tool} {summary}") };
                    // A summary may hold several lines (a skill's whole text): the row names
                    // the step, and the approval question is where all of it is read.
                    let what = format!("{}{}", render::agent_mark(*agent), render::one_line(&what));
                    let (kind, mark, tail) = match done {
                        None => (Kind::Tool, '…', String::new()),
                        Some(true) => (Kind::Tool, '✓', String::new()),
                        Some(false) => (Kind::ToolFailed, '✗', render::first_line(preview).to_string()),
                    };
                    let line = if tail.is_empty() { format!("{mark} {what}") } else { format!("{mark} {what} — {tail}") };
                    push(kind, render::truncate(&line, width));
                }
                Entry::Artifact(art) => {
                    let line = format!(
                        "◆ Artifact: {}/{}.{} (v{}) — {}  [Ctrl+O toggle preview · /artifacts]",
                        art.space, art.name, art.format, art.version, art.title
                    );
                    push(Kind::Artifact, render::truncate(&line, width));
                }
                Entry::Notice(text) => {
                    for line in render::wrap(text, width) {
                        push(Kind::Notice, line);
                    }
                }
                Entry::Output(text) => {
                    // Tables: cut long lines instead of wrapping them into a muddle.
                    for line in text.lines() {
                        push(Kind::Assistant, render::truncate(line, width));
                    }
                }
                Entry::Error(text) => {
                    for line in render::wrap(text, width) {
                        push(Kind::Error, line);
                    }
                }
            }
        }
        rows
    }

    /// Keep the scroll position inside the transcript, so PgDn works right after PgUp.
    pub fn clamp_scroll(&mut self, width: usize, height: usize) {
        self.scroll = self.scroll.min(self.rows(width).len().saturating_sub(height));
    }

    /// The rows that fit a window of `height`, honouring the scroll position.
    pub fn visible(&self, width: usize, height: usize) -> Vec<Row> {
        let rows = self.rows(width);
        let max_scroll = rows.len().saturating_sub(height);
        let end = rows.len() - self.scroll.min(max_scroll);
        rows[end.saturating_sub(height)..end].to_vec()
    }

    /// Two lines above the transcript: what is loaded, and how Omakai is set to behave.
    pub fn header(&self) -> [String; 2] {
        let model = match (&self.model, &self.asleep, self.state) {
            (Some(m), _, _) => format!("{} · {} context · {}", m.recipe, render::tokens(m.context_tokens), m.location),
            (None, Some(name), Some(State::Loading)) => format!("{name} · loading…"),
            // It was tried and could not be loaded: "asleep" would promise it loads when asked.
            (None, Some(name), Some(State::ModelDown)) => format!("{name} · not running, `omakai status` says why"),
            (None, Some(name), _) => format!("{name} · asleep, loads when you ask"),
            (None, None, None) => "not connected to the daemon".into(),
            (None, None, _) => "no model · choose one with /model".into(),
        };
        let mut second = vec![
            match self.approval_mode {
                omakai_proto::ApprovalMode::Bypass => "approvals: bypass, protected actions still ask".to_string(),
                omakai_proto::ApprovalMode::Auto => "approvals: auto (decision model)".to_string(),
                omakai_proto::ApprovalMode::Ask => "approvals: asks first".to_string(),
            },
            match self.keep {
                omakai_proto::KeepMode::Smart => "model: sleeps while unused".to_string(),
                omakai_proto::KeepMode::AlwaysOn => "model: always on".to_string(),
            },
        ];
        if let Some(skills) = self.skills {
            second.push(format!("{skills} skills"));
        }
        match self.mcp {
            Some((_, 0)) | None => {}
            Some((connected, total)) => second.push(format!("MCP {connected}/{total} connected")),
        }
        if let Some(ref sp) = self.space {
            second.push(format!("◆ space: {sp}"));
        }
        match self.vault_status {
            Some((0, _)) | None => {}
            Some((count, true)) => second.push(format!("vault {count}")),
            Some((count, false)) => second.push(format!("vault {count} (off)")),
        }
        second.push(match &self.session {
            Some(id) => format!("session {id}"),
            None => "new session".to_string(),
        });
        [format!("Omakai · {model}"), second.join(" · ")]
    }

    /// One-line summary of messages steering the current turn or queued to run after it.
    /// Shown above the input box while non-empty; clears on cancel or once drained.
    pub fn queue_banner(&self) -> Option<String> {
        let steers = self.pending_steers.len() + self.steer_reqs.len();
        let queued = self.fallback_prompts.len() + self.queued_commands.len();
        if steers == 0 && queued == 0 {
            return None;
        }
        let mut parts = Vec::new();
        if steers > 0 {
            parts.push(if steers == 1 { "steering: 1".into() } else { format!("steering: {steers}") });
        }
        if queued > 0 {
            let preview: Vec<String> = self
                .fallback_prompts
                .iter()
                .chain(self.queued_commands.iter())
                .take(3)
                .map(|s| render::truncate(s.trim(), 28))
                .collect();
            let suffix = if queued > 3 { format!(", +{}", queued - 3) } else { String::new() };
            parts.push(format!("queued ({queued}): {}{suffix}", preview.join(", ")));
        }
        Some(parts.join(" · "))
    }

    /// Model, state and cache use of the last call.
    pub fn status_line(&self) -> String {
        let mut parts = vec![self.model.as_ref().map_or("no model".to_string(), |m| m.recipe.clone())];
        parts.push(
            match (self.busy(), self.state) {
                (_, None) => "disconnected",
                (_, Some(State::ModelDown)) => render::state(State::ModelDown),
                (false, Some(State::Asleep)) => render::state(State::Asleep),
                (_, Some(State::Loading)) => render::state(State::Loading),
                (true, _) if !self.approvals.is_empty() || !self.secret_requests.is_empty() => render::state(State::WaitingApproval),
                (true, _) => render::state(State::Thinking),
                // Another client's turn may be running; this chat itself is idle.
                (false, Some(_)) => render::state(State::Idle),
            }
            .to_string(),
        );
        if let Some(ref sp) = self.space {
            parts.push(format!("◆ {sp}"));
        }
        if let (Some(used), Some(model)) = (self.context_used, &self.model) {
            parts.push(format!("context {}", render::context_used(used, model.context_tokens)));
        }
        if let Some((cached, prompt)) = self.cache {
            parts.push(format!("cache {cached}/{prompt}"));
        }
        if self.scroll > 0 {
            parts.push("scrolled · PgDn".into());
        }
        let queued = self.pending_steers.len() + self.steer_reqs.len() + self.fallback_prompts.len() + self.queued_commands.len();
        if queued > 0 {
            parts.push(format!("{queued} queued"));
        }
        parts.push(if self.busy() {
            "Esc stops".into()
        } else if self.menu().is_some() {
            "↑↓ choose · Tab fills in · Enter runs".into()
        } else {
            HELP.into()
        });
        parts.join(" · ")
    }

    /// The inline Secure Store card, when a running tool asks for a secret.
    pub fn secret_card(&self) -> Option<(String, String)> {
        if !self.approvals.is_empty() {
            return None;
        }
        let req = self.secret_requests.front()?;
        let mut meta = Vec::new();
        if let Some(origin) = &req.origin {
            meta.push(origin.clone());
        }
        if let Some(var) = &req.env_var {
            meta.push(format!("${var}"));
        }
        if let Some(user) = &req.username {
            meta.push(user.clone());
        }
        let detail = if meta.is_empty() {
            req.prompt.clone()
        } else {
            format!("{}  ·  {}", req.prompt, meta.join(" · "))
        };
        let keys = if self.input.is_empty() {
            "[Enter] Add secret   [Esc] Cancel".to_string()
        } else {
            "Clear what you typed (Ctrl+U), then: [Enter] Add secret   [Esc] Cancel".to_string()
        };
        Some((detail, keys))
    }

    /// Whether the active inline approval requires one-time confirmation (e.g. `vault__exec`).
    pub fn approval_always_ask(&self) -> bool {
        self.approvals.front().is_some_and(|a| a.always_ask)
    }

    /// The inline approval prompt, when one is waiting.
    pub fn approval_prompt(&self) -> Option<(String, String)> {
        let approval = self.approvals.front()?;
        let more = match self.approvals.len() - 1 {
            0 => String::new(),
            n => format!("  (+{n} more)"),
        };
        // A question about a web site can be answered for good; any other question that
        // is once-only is for this once.
        let choices = if !approval.allows_always() {
            "[y]es (once)  [n]o"
        } else if approval.site.is_some() || approval.tool.starts_with("computer__") {
            "[y]es  [s] always  [n]o"
        } else {
            "[y]es  [s]ession  [n]o"
        };
        let keys = if self.input.is_empty() {
            format!("{choices}{more}")
        } else {
            format!("Clear what you typed (Ctrl+U), then: {choices}{more}")
        };
        let tag = if approval.tool == "vault__exec" {
            "[VAULT · always asks] "
        } else if approval.always_ask {
            "[always asks] "
        } else {
            ""
        };
        Some((format!("{tag}Allow {}?  {}", approval.summary, approval.reason), keys))
    }
}

/// Split `/image` or `/audio` arguments into `(path, remaining_caption)`, supporting single-
/// or double-quoted paths with spaces (e.g. `"/tmp/my shot.png" what is this?`).
fn split_path_and_caption(rest: &str) -> Option<(String, String)> {
    let rest = rest.trim();
    if rest.is_empty() {
        return None;
    }
    let first = rest.as_bytes()[0];
    if first == b'"' || first == b'\'' {
        let quote = first as char;
        let inner = &rest[1..];
        let end = inner.find(quote)?;
        let path = inner[..end].to_string();
        let caption = inner[end + 1..].trim().to_string();
        if path.is_empty() {
            return None;
        }
        return Some((path, caption));
    }
    match rest.split_once(char::is_whitespace) {
        Some((p, c)) => Some((p.to_string(), c.trim().to_string())),
        None => Some((rest.to_string(), String::new())),
    }
}

/// Whether an inline approval supports "Allow always" (`Decision::AllowSession`).
fn approval_allows_always(approval: &Approval) -> bool {
    approval.allows_always()
}
fn from_transcript(entry: TranscriptEntry) -> Entry {
    match entry.role.as_str() {
        "user" => Entry::User(entry.text),
        "tool" => Entry::Tool {
            call_id: String::new(),
            tool: entry.tool.unwrap_or_else(|| "tool".into()),
            summary: render::first_line(&entry.text).to_string(),
            done: Some(!entry.failed),
            preview: String::new(),
            agent: None,
        },
        _ => Entry::Assistant(entry.text),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use omakai_proto::{ErrorBody, RecipeInfo, TurnMetrics};

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn type_text(app: &mut App, text: &str) -> Vec<Request> {
        for c in text.chars() {
            assert!(app.on_key(key(KeyCode::Char(c))).is_empty());
        }
        app.on_key(key(KeyCode::Enter))
    }

    fn event(app: &mut App, id: u64, event: Event) {
        assert!(app.on_frame(Frame::Event { id, event }).is_empty());
    }

    fn status(state: State) -> Status {
        Status {
            protocol: 1,
            version: "0.1.0".into(),
            state,
            model: Some(ActiveModel { recipe: "fast".into(), model: "fast".into(), context_tokens: 32768, location: "local".into() }),
            pending_approvals: vec![],
            pending_secrets: vec![],
            busy_sessions: vec![],
            keep: Default::default(),
            approval_mode: Default::default(),
            asleep: None,
            model_problem: None,
            artifacts_url: None,
            fixed_prompt_tokens: None,
            computer_enabled: false,
            desktop_paused: false,
            desktop_emergency_stopped: false,
            desktop_overlay: None,
        }
    }

    fn approval(id: &str) -> Approval {
        Approval { id: id.into(), session: "s1".into(), tool: "shell".into(), summary: "shell rm x".into(), reason: "deletes a file".into(), always_ask: false, once_only: false, site: None, channel: None }
    }

    /// An app with a turn in flight; returns the turn's request id.
    fn running() -> (App, u64) {
        let mut app = App::new(false, Some("/home/me".into()));
        app.start();
        app.on_frame(Frame::Result { id: 1, result: Reply::Status { status: status(State::Idle) } });
        let sent = type_text(&mut app, "set the theme");
        let id = sent[0].id;
        event(&mut app, id, Event::Session { session: "s1".into() });
        (app, id)
    }

    fn texts(app: &App, width: usize) -> Vec<String> {
        app.rows(width).into_iter().map(|r| r.text).collect()
    }

    #[test]
    fn start_asks_for_status_and_subscribes() {
        let mut app = App::new(false, None);
        let calls: Vec<Call> = app.start().into_iter().map(|r| r.call).collect();
        assert_eq!(calls, [Call::Status, Call::Subscribe, Call::Prime { session: None }, Call::SkillsList, Call::McpList]);
        assert_eq!(app.header(), ["Omakai · not connected to the daemon".to_string(), "approvals: asks first · model: sleeps while unused · new session".to_string()]);
        assert_eq!(app.status_line(), format!("no model · disconnected · {HELP}"));
        app.on_frame(Frame::Result { id: 1, result: Reply::Status { status: Status { approval_mode: omakai_proto::ApprovalMode::Bypass, ..status(State::Idle) } } });
        assert_eq!(app.status_line(), format!("fast · idle · {HELP}"));
        app.on_frame(Frame::Result { id: 4, result: Reply::Skills { skills: vec![], disabled: vec![] } });
        assert_eq!(app.header(), ["Omakai · fast · 32k context · local".to_string(), "approvals: bypass, protected actions still ask · model: sleeps while unused · 0 skills · new session".to_string()]);
    }

    #[test]
    fn enter_sends_a_prompt_with_session_and_cwd() {
        let mut app = App::new(false, Some("/home/me".into()));
        let sent = type_text(&mut app, "  hello  ");
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].call, Call::Prompt(PromptParams { session: None, text: "hello".into(), images: vec![], audio: vec![], cwd: Some("/home/me".into()), space: None, audio_path: None, unattended: None, asking: None }));
        assert!(app.busy());
        assert_eq!(app.input, "");
        assert_eq!(app.entries, [Entry::User("hello".into())]);
        // An empty line sends nothing.
        let mut idle = App::new(false, None);
        assert!(idle.on_key(key(KeyCode::Enter)).is_empty());
        assert!(!idle.busy());
    }

    #[test]
    fn a_long_summary_of_several_lines_is_one_clipped_row() {
        let (mut app, id) = running();
        let summary = format!("skill write helper\ndescription: Help.\nbody (3000 characters):\n{}", "x".repeat(3000));
        event(&mut app, id, Event::ToolStarted { call_id: "c1".into(), tool: "skill__write".into(), summary, agent: None });
        assert_eq!(texts(&app, 60), ["> set the theme", "", "… skill__write skill write helper …"]);
        let long = format!("shell {}", "y".repeat(500));
        event(&mut app, id, Event::ToolStarted { call_id: "c2".into(), tool: "shell".into(), summary: long, agent: None });
        let rows = texts(&app, 60);
        assert_eq!(rows.len(), 4);
        assert!(rows[3].ends_with('…') && !rows[3].contains('\n') && rows[3].chars().count() <= 60, "{}", rows[3]);
    }

    #[test]
    fn a_turn_streams_into_one_assistant_entry_and_tools_collapse() {
        let (mut app, id) = running();
        event(&mut app, id, Event::ReasoningDelta { text: "secret thoughts".into() });
        event(&mut app, id, Event::ToolStarted { call_id: "c1".into(), tool: "omarchy".into(), summary: "omarchy theme set nord".into(), agent: None });
        assert_eq!(texts(&app, 60), ["> set the theme", "", "… omarchy theme set nord"]);
        event(&mut app, id, Event::ToolFinished { call_id: "c1".into(), ok: true, preview: "many\nlines".into(), agent: None });
        event(&mut app, id, Event::ToolStarted { call_id: "c2".into(), tool: "shell".into(), summary: "ls /nope".into(), agent: None });
        event(&mut app, id, Event::ToolFinished { call_id: "c2".into(), ok: false, preview: "No such file\nexit 1".into(), agent: None });
        event(&mut app, id, Event::TextDelta { text: "The theme ".into() });
        event(&mut app, id, Event::TextDelta { text: "is nord.".into() });
        app.on_frame(Frame::Result { id, result: Reply::Turn { session: "s1".into(), text: "The theme is nord.".into(), stopped: StopReason::Done, refused_calls: 0, failed_calls: 0 } });

        assert_eq!(
            texts(&app, 60),
            ["> set the theme", "", "✓ omarchy theme set nord", "✗ shell ls /nope — No such file", "", "The theme is nord."]
        );
        let kinds: Vec<Kind> = app.rows(60).into_iter().map(|r| r.kind).collect();
        assert_eq!(kinds, [Kind::User, Kind::Blank, Kind::Tool, Kind::ToolFailed, Kind::Blank, Kind::Assistant]);
        assert!(!app.busy());
        assert_eq!(app.session.as_deref(), Some("s1"));
        assert!(!texts(&app, 60).join("\n").contains("secret"));
    }

    #[test]
    fn the_next_prompt_continues_the_session() {
        let (mut app, id) = running();
        app.on_frame(Frame::Result { id, result: Reply::Turn { session: "s1".into(), text: "ok".into(), stopped: StopReason::Done, refused_calls: 0, failed_calls: 0 } });
        // Nothing was streamed, so the reply's text is shown.
        assert_eq!(app.entries.last(), Some(&Entry::Assistant("ok".into())));
        let sent = type_text(&mut app, "again");
        let Call::Prompt(p) = &sent[0].call else { panic!() };
        assert_eq!(p.session.as_deref(), Some("s1"));
    }

    #[test]
    fn enter_while_busy_steers_the_running_turn_and_falls_back_on_race() {
        let (mut app, id) = running();
        let sent = type_text(&mut app, "next thing");
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].call, Call::Steer { session: "s1".into(), text: "next thing".into() });
        assert_eq!(app.input, "");
        assert_eq!(app.entries.last(), Some(&Entry::User("next thing".into())));

        // If the turn finished just before the steer arrived (`not_found`), it falls back to
        // starting a new prompt as soon as the turn finishes without duplicating the user row.
        let steer_id = sent[0].id;
        let retry = app.on_frame(Frame::Error {
            id: steer_id,
            error: ErrorBody { code: "not_found".into(), message: "Session s1 has no running turn.".into() },
        });
        assert!(retry.is_empty(), "waits for the active turn result");
        let after = app.on_frame(Frame::Result {
            id,
            result: Reply::Turn { session: "s1".into(), text: "first done".into(), stopped: StopReason::Done, refused_calls: 0, failed_calls: 0 },
        });
        assert_eq!(after.len(), 1);
        let Call::Prompt(p) = &after[0].call else { panic!("expected fallback Prompt, got {:?}", after[0].call) };
        assert_eq!(p.text, "next thing");
        assert_eq!(p.session.as_deref(), Some("s1"));
    }

    #[test]
    fn approvals_are_answered_inline_with_y_s_n() {
        for (c, decision) in [('y', Decision::Allow), ('s', Decision::AllowSession), ('n', Decision::Deny)] {
            let (mut app, id) = running();
            event(&mut app, id, Event::ApprovalRequested { approval: approval("a1") });
            let (question, keys) = app.approval_prompt().unwrap();
            assert_eq!(question, "Allow shell rm x?  deletes a file");
            assert_eq!(keys, "[y]es  [s]ession  [n]o");
            assert!(app.status_line().contains("waiting for approval"));
            // Other letters neither answer nor leak into the input box.
            assert!(app.on_key(key(KeyCode::Char('x'))).is_empty());
            assert_eq!(app.input, "");
            let sent = app.on_key(key(KeyCode::Char(c)));
            assert_eq!(sent[0].call, Call::Approve { approval_id: "a1".into(), decision });
            assert_eq!(app.approval_prompt(), None);
            assert_eq!(app.input, "");
        }
    }

    #[test]
    fn approvals_queue_and_can_be_resolved_elsewhere() {
        let (mut app, id) = running();
        event(&mut app, id, Event::ApprovalRequested { approval: approval("a1") });
        event(&mut app, id, Event::ApprovalRequested { approval: approval("a1") });
        event(&mut app, id, Event::ApprovalRequested { approval: approval("a2") });
        assert_eq!(app.approvals.len(), 2);
        assert!(app.approval_prompt().unwrap().1.ends_with("(+1 more)"));
        event(&mut app, id, Event::ApprovalResolved { approval_id: "a1".into(), decision: Decision::Allow });
        assert_eq!(app.approvals.front().unwrap().id, "a2");
        // The end of the turn drops whatever is left.
        app.on_frame(Frame::Result { id, result: Reply::Turn { session: "s1".into(), text: String::new(), stopped: StopReason::Cancelled, refused_calls: 0, failed_calls: 0 } });
        assert_eq!(app.approval_prompt(), None);
        assert_eq!(app.entries.last(), Some(&Entry::Notice("Stopped.".into())));
    }

    #[test]
    fn esc_cancels_the_running_turn_only() {
        let mut idle = App::new(false, None);
        assert!(idle.on_key(key(KeyCode::Esc)).is_empty());
        let (mut app, _) = running();
        let sent = app.on_key(key(KeyCode::Esc));
        assert_eq!(sent[0].call, Call::Cancel { session: "s1".into() });
        assert!(app.busy(), "busy until the daemon confirms");
        assert!(!app.quit);
    }

    #[test]
    fn a_turn_error_ends_the_turn_and_is_shown() {
        let (mut app, id) = running();
        event(&mut app, id, Event::ToolStarted { call_id: "c1".into(), tool: "shell".into(), summary: "sleep 9".into(), agent: None });
        app.on_frame(Frame::Error { id, error: ErrorBody { code: "model_down".into(), message: "No model is running.".into() } });
        assert!(!app.busy());
        assert_eq!(app.entries.last(), Some(&Entry::Error("No model is running.".into())));
        assert!(texts(&app, 60).contains(&"✗ shell sleep 9".to_string()), "a tool left running is marked failed");
        // An error for another request does not end a turn.
        let (mut app, _) = running();
        app.on_frame(Frame::Error { id: 999, error: ErrorBody { code: "not_found".into(), message: "No such approval.".into() } });
        assert!(app.busy());
    }

    #[test]
    fn step_limit_says_how_to_go_on() {
        let (mut app, id) = running();
        app.on_frame(Frame::Result { id, result: Reply::Turn { session: "s1".into(), text: String::new(), stopped: StopReason::StepLimit, refused_calls: 0, failed_calls: 0 } });
        let Some(Entry::Notice(text)) = app.entries.last() else { panic!() };
        assert!(text.contains("step limit"));
    }

    #[test]
    fn metrics_and_status_events_feed_the_status_line() {
        let (mut app, id) = running();
        event(&mut app, id, Event::Metrics { metrics: TurnMetrics { prompt_tokens: 3200, cached_tokens: 3100, ..Default::default() } });
        assert_eq!(app.status_line(), "fast · thinking · context 3k/32k (9%) · cache 3100/3200 · Esc stops");
        // What the answer added counts too: it is in the conversation from then on.
        event(&mut app, id, Event::Metrics { metrics: TurnMetrics { prompt_tokens: 15_000, cached_tokens: 3100, completion_tokens: 1400, ..Default::default() } });
        assert!(app.status_line().contains("context 16k/32k (50%)"), "{}", app.status_line());
        event(&mut app, 2, Event::Status { status: Status { model: None, ..status(State::ModelDown) } });
        assert!(app.status_line().starts_with("no model · model not running"));
    }

    #[test]
    fn queue_banner_and_status_line_reflect_steers_and_queued_commands() {
        let (mut app, id) = running();
        assert_eq!(app.queue_banner(), None);
        // Submitting a plain message while thinking steers the turn; a slash command queues behind it.
        event(&mut app, id, Event::Session { session: "s1".into() });
        let _ = type_text(&mut app, "also check memory");
        assert_eq!(app.queue_banner().as_deref(), Some("steering: 1"));
        assert!(app.status_line().contains("1 queued"), "{}", app.status_line());

        let _ = type_text(&mut app, "/new");
        let banner = app.queue_banner().expect("banner shown");
        assert!(banner.contains("steering: 1") && banner.contains("queued (1): /new"), "{banner}");
        assert!(app.status_line().contains("2 queued"), "{}", app.status_line());

        // Cancelling clears both pending steers and queued commands.
        let _ = app.on_key(key(KeyCode::Esc));
        assert_eq!(app.queue_banner(), None);
        assert!(!app.status_line().contains("queued"), "{}", app.status_line());
    }

    #[test]
    fn slash_model_opens_the_picker_and_switches() {
        let mut app = App::new(false, None);
        let sent = type_text(&mut app, "/model");
        assert_eq!(sent[0].call, Call::ModelList);
        assert!(app.entries.is_empty(), "slash commands are not transcript");
        let recipes = vec![
            RecipeInfo { name: "fast".into(), active: true, ..Default::default() },
            RecipeInfo { name: "long".into(), ..Default::default() },
        ];
        app.on_frame(Frame::Result { id: sent[0].id, result: Reply::Models { models: recipes } });
        assert!(matches!(app.overlay, Overlay::Models(_)));
        // Keys go to the picker, not the input box.
        app.on_key(key(KeyCode::Down));
        let sent = app.on_key(key(KeyCode::Enter));
        assert_eq!(sent[0].call, Call::ModelUse { name: "long".into(), download_ok: None, engine_ok: None });
        assert_eq!(app.input, "");
        event(&mut app, sent[0].id, Event::Progress { stage: "start".into(), message: "Starting long".into() });
        let Overlay::Models(picker) = &app.overlay else { panic!() };
        assert_eq!(picker.footer(), "start: Starting long");
        let model = ActiveModel { recipe: "long".into(), model: "long".into(), context_tokens: 80000, location: "local".into() };
        app.on_frame(Frame::Result { id: sent[0].id, result: Reply::Model { model } });
        assert_eq!(app.overlay, Overlay::None);
        assert_eq!(app.entries.last(), Some(&Entry::Notice("Now using long (80k context, local).".into())));
        assert!(app.status_line().starts_with("long"));
    }

    #[test]
    fn a_failed_switch_stays_in_the_picker() {
        let mut app = App::new(false, None);
        app.on_frame(Frame::Result { id: 1, result: Reply::Models { models: vec![RecipeInfo { name: "fast".into(), ..Default::default() }] } });
        let sent = app.on_key(key(KeyCode::Enter));
        app.on_frame(Frame::Error { id: sent[0].id, error: ErrorBody { code: "model_down".into(), message: "fast failed its check.".into() } });
        let Overlay::Models(picker) = &app.overlay else { panic!() };
        assert_eq!(picker.footer(), "fast failed its check.");
        assert!(app.entries.is_empty());
        app.on_key(key(KeyCode::Esc));
        assert_eq!(app.overlay, Overlay::None);
    }

    #[test]
    fn slash_new_queues_during_a_turn_and_runs_after() {
        let (mut app, id) = running();
        // `/new` while busy is queued; a prompt typed after it waits behind `/new`.
        assert!(type_text(&mut app, "/new").is_empty());
        assert_eq!(app.session.as_deref(), Some("s1"));
        assert!(type_text(&mut app, "fresh question").is_empty());

        let after = app.on_frame(Frame::Result { id, result: Reply::Turn { session: "s1".into(), text: "ok".into(), stopped: StopReason::Done, refused_calls: 0, failed_calls: 0 } });
        assert_eq!(app.session, None, "/new ran after the turn finished");
        assert_eq!(after.len(), 1);
        let Call::Prompt(p) = &after[0].call else { panic!("expected Prompt after /new, got {:?}", after[0].call) };
        assert_eq!(p.session, None, "follow-up after queued /new starts a fresh session");
        assert_eq!(p.text, "fresh question");
    }

    fn sessions() -> Vec<SessionInfo> {
        vec![
            SessionInfo { id: "s2".into(), title: "Newest".into(), updated_at: 2, turns: 1, origin: "desktop".into(), space: None },
            SessionInfo { id: "s1".into(), title: "Older".into(), updated_at: 1, turns: 4, origin: "desktop".into(), space: None },
        ]
    }

    fn transcript(id: &str) -> Reply {
        Reply::Transcript {
            session: SessionInfo { id: id.into(), title: "t".into(), updated_at: 1, turns: 1, origin: "desktop".into(), space: None },
            entries: vec![
                TranscriptEntry { role: "user".into(), text: "theme?".into(), tool: None, failed: false },
                TranscriptEntry { role: "tool".into(), text: "omarchy theme current\nnord".into(), tool: Some("omarchy".into()), failed: false },
                TranscriptEntry { role: "assistant".into(), text: "nord".into(), tool: None, failed: false },
            ],
        }
    }

    #[test]
    fn up_reaches_the_prompts_of_a_conversation_opened_again() {
        let mut app = App::new(false, None);
        let sent = type_text(&mut app, "/sessions");
        app.on_frame(Frame::Result { id: sent[0].id, result: Reply::Sessions { sessions: sessions() } });
        let sent = app.on_key(key(KeyCode::Enter));
        app.on_frame(Frame::Result { id: sent[0].id, result: transcript("s2") });
        app.on_key(key(KeyCode::Up));
        assert_eq!(app.input, "/sessions");
        app.on_key(key(KeyCode::Up));
        assert_eq!(app.input, "theme?");
    }

    #[test]
    fn slash_sessions_lists_and_loads_one() {
        let mut app = App::new(false, None);
        let sent = type_text(&mut app, "/sessions");
        assert_eq!(sent[0].call, Call::SessionsList { limit: 20, all: false }, "the picker lists desktop sessions");
        assert_eq!(type_text(&mut App::new(false, None), "/sessions --all")[0].call, Call::SessionsList { limit: 20, all: true });
        app.on_frame(Frame::Result { id: sent[0].id, result: Reply::Sessions { sessions: sessions() } });
        app.on_key(key(KeyCode::Down));
        let sent = app.on_key(key(KeyCode::Enter));
        assert_eq!(sent[0].call, Call::SessionGet { session: "s1".into() });
        assert_eq!(app.overlay, Overlay::None);
        app.on_frame(Frame::Result { id: sent[0].id, result: transcript("s1") });
        assert_eq!(app.session.as_deref(), Some("s1"));
        assert_eq!(texts(&app, 60), ["> theme?", "", "✓ omarchy theme current", "", "nord"]);
        // An empty list is a notice, not an empty popup.
        let mut app = App::new(false, None);
        app.on_frame(Frame::Result { id: 9, result: Reply::Sessions { sessions: vec![] } });
        assert_eq!(app.overlay, Overlay::None);
        assert_eq!(app.entries, [Entry::Notice("No sessions yet.".into())]);
    }

    #[test]
    fn a_question_about_a_site_says_that_s_is_for_good() {
        let mut app = App::new(false, None);
        app.on_frame(Frame::Event { id: 1, event: Event::ApprovalRequested { approval: approval("a") } });
        assert_eq!(app.approval_prompt().map(|(_, keys)| keys).as_deref(), Some("[y]es  [s]ession  [n]o"));
        let mut app = App::new(false, None);
        let about_a_site = Approval { site: Some("shop.example".into()), ..approval("a") };
        app.on_frame(Frame::Event { id: 1, event: Event::ApprovalRequested { approval: about_a_site } });
        assert_eq!(app.approval_prompt().map(|(_, keys)| keys).as_deref(), Some("[y]es  [s] always  [n]o"));
        // A site question always asks, and `s` still answers it; any other question that
        // always asks ignores `s`.
        let (mut app, id) = running();
        let about_a_site = Approval { site: Some("shop.example".into()), always_ask: true, ..approval("a") };
        event(&mut app, id, Event::ApprovalRequested { approval: about_a_site });
        std::thread::sleep(APPROVAL_GRACE);
        let sent = app.on_key(key(KeyCode::Char('s')));
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].call, Call::Approve { approval_id: "a".into(), decision: Decision::AllowSession });

        // `a` ("always") also answers site approvals, and `/clear` resets the session like `/new`.
        let (mut app, id) = running();
        let about_a_site = Approval { site: Some("shop.example".into()), always_ask: true, ..approval("b") };
        event(&mut app, id, Event::ApprovalRequested { approval: about_a_site });
        std::thread::sleep(APPROVAL_GRACE);
        let sent = app.on_key(key(KeyCode::Char('a')));
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].call, Call::Approve { approval_id: "b".into(), decision: Decision::AllowSession });
        let mut app = App::new(false, None);
        app.session = Some("s1".into());
        type_text(&mut app, "/clear");
        assert_eq!(app.session, None);
    }

    #[test]
    fn continue_loads_the_newest_session_without_a_list() {
        let mut app = App::new(true, None);
        let start = app.start();
        assert_eq!(start[2].call, Call::SessionsList { limit: 1, all: false }, "never a channel's or a trigger's session");
        let next = app.on_frame(Frame::Result { id: start[2].id, result: Reply::Sessions { sessions: sessions() } });
        assert_eq!(next[0].call, Call::SessionGet { session: "s2".into() });
        assert_eq!(app.overlay, Overlay::None);
        app.on_frame(Frame::Result { id: next[0].id, result: transcript("s2") });
        assert_eq!(app.session.as_deref(), Some("s2"));
        // With no earlier session it just says so.
        let mut app = App::new(true, None);
        let start = app.start();
        assert!(app.on_frame(Frame::Result { id: start[2].id, result: Reply::Sessions { sessions: vec![] } }).is_empty());
        assert!(matches!(app.entries.last(), Some(Entry::Notice(_))));
    }

    #[test]
    fn quit_by_command_and_by_ctrl_c() {
        let mut app = App::new(false, None);
        type_text(&mut app, "/quit");
        assert!(app.quit);
        let (mut app, _) = running();
        let sent = app.on_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
        assert!(app.quit);
        assert_eq!(sent[0].call, Call::Cancel { session: "s1".into() }, "do not leave a turn running behind");
        let mut app = App::new(false, None);
        type_text(&mut app, "/bogus");
        assert!(!app.quit);
        let Some(Entry::Notice(text)) = app.entries.last() else { panic!() };
        assert!(text.contains("/bogus") && text.contains("/help"));
    }

    #[test]
    fn editing_and_paste() {
        let mut app = App::new(false, None);
        for c in "héllo".chars() {
            app.on_key(key(KeyCode::Char(c)));
        }
        app.on_key(key(KeyCode::Backspace));
        assert_eq!(app.input, "héll");
        app.on_paste("a\nb");
        assert_eq!(app.input, "hélla b");
        app.on_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
        assert_eq!(app.input, "");
    }

    #[test]
    fn rows_wrap_to_the_width() {
        let mut app = App::new(false, None);
        app.entries.push(Entry::User("one two three four".into()));
        app.entries.push(Entry::Assistant("alpha beta gamma\n\ndelta".into()));
        assert_eq!(texts(&app, 12), ["> one two", "  three four", "", "alpha beta", "gamma", "", "delta"]);
        app.entries.push(Entry::Tool { call_id: "c".into(), tool: "shell".into(), summary: "a very long command line".into(), done: Some(true), preview: String::new(), agent: None });
        assert_eq!(texts(&app, 12).last().unwrap(), "✓ shell a v…");
    }

    #[test]
    fn the_view_follows_the_bottom_until_scrolled() {
        let mut app = App::new(false, None);
        for i in 0..30 {
            app.entries.push(Entry::Notice(format!("n{i}")));
        }
        // 30 notices and 29 blank rows between them.
        let last = |app: &App| app.visible(40, 5).last().unwrap().text.clone();
        assert_eq!(app.visible(40, 5).len(), 5);
        assert_eq!(last(&app), "n29");
        app.on_key(key(KeyCode::PageUp));
        assert_eq!(last(&app), "n25");
        assert!(app.status_line().contains("scrolled"));
        for _ in 0..20 {
            app.on_key(key(KeyCode::PageUp));
        }
        assert_eq!(app.visible(40, 5)[0].text, "n0", "scrolling stops at the top");
        for _ in 0..40 {
            app.on_key(key(KeyCode::PageDown));
        }
        assert_eq!(last(&app), "n29");
        // Fewer rows than the window: all of them.
        let mut small = App::new(false, None);
        small.entries.push(Entry::Notice("only".into()));
        assert_eq!(small.visible(40, 5).len(), 1);
        assert!(App::new(false, None).visible(40, 5).is_empty());
    }

    #[test]
    fn a_lost_connection_ends_the_turn() {
        let (mut app, _) = running();
        app.on_disconnect();
        assert!(!app.busy());
        assert_eq!(app.entries.last(), Some(&Entry::Error(format!("{LOST} (or /daemon start here), then ask again."))));
        assert!(app.status_line().contains("disconnected"));
    }

    #[test]
    fn a_slash_command_runs_the_omakai_command_of_that_name() {
        let mut app = App::new(false, None);
        assert!(type_text(&mut app, "/bypass on").is_empty());
        assert!(type_text(&mut app, "/keep always").is_empty());
        assert!(type_text(&mut app, "/triggers list").is_empty());
        assert!(type_text(&mut app, "/model use fast").is_empty());
        let argv = |words: &[&str]| words.iter().map(|w| w.to_string()).collect::<Vec<_>>();
        assert_eq!(app.to_run, [argv(&["bypass", "on"]), argv(&["model", "keep", "always"]), argv(&["trigger", "list"]), argv(&["model", "use", "fast"])]);
        assert_eq!(app.entries.first(), Some(&Entry::User("/bypass on".into())));
        app.on_command_output("Bypass is on.\n".into());
        assert_eq!(app.entries.last(), Some(&Entry::Output("Bypass is on.".into())));
        // Unknown ones run nothing.
        let before = app.to_run.len();
        type_text(&mut app, "/rm -rf");
        assert_eq!(app.to_run.len(), before);
        assert!(matches!(app.entries.last(), Some(Entry::Notice(text)) if text.contains("/help")));
    }

    fn menu_names(app: &App) -> Vec<String> {
        app.menu().map(|m| m.items.into_iter().map(|(text, _)| text).collect()).unwrap_or_default()
    }

    #[test]
    fn up_brings_back_what_was_sent_and_down_returns_to_what_was_typed() {
        let mut app = App::new(false, None);
        // Nothing sent yet: the arrows leave the input alone.
        app.on_key(key(KeyCode::Up));
        assert_eq!(app.input, "");
        type_text(&mut app, "first");
        type_text(&mut app, "/bypass on");
        type_text(&mut app, "/bypass on");
        for c in "half".chars() {
            app.on_key(key(KeyCode::Char(c)));
        }
        app.on_key(key(KeyCode::Up));
        assert_eq!(app.input, "/bypass on");
        // A command brought back opens the menu, and the arrows still walk the history.
        assert!(app.menu().is_some());
        app.on_key(key(KeyCode::Up));
        assert_eq!(app.input, "first", "the same line sent twice is kept once");
        app.on_key(key(KeyCode::Up));
        assert_eq!(app.input, "first", "the oldest is where it stops");
        app.on_key(key(KeyCode::Down));
        assert_eq!(app.input, "/bypass on");
        app.on_key(key(KeyCode::Down));
        assert_eq!(app.input, "half");
        app.on_key(key(KeyCode::Down));
        assert_eq!(app.input, "half");
        // An edit of a line brought back makes it the line being typed.
        app.on_key(key(KeyCode::Up));
        app.on_key(key(KeyCode::Up));
        app.on_key(key(KeyCode::Char('!')));
        assert_eq!(app.input, "first!");
        app.on_key(key(KeyCode::Up));
        assert_eq!(app.input, "/bypass on");
        app.on_key(key(KeyCode::Down));
        assert_eq!(app.input, "first!");
    }

    #[test]
    fn up_does_not_fill_the_input_while_an_approval_waits() {
        let mut app = App::new(false, None);
        type_text(&mut app, "first");
        app.approvals.push_back(approval("a"));
        app.on_key(key(KeyCode::Up));
        assert_eq!(app.input, "", "the keys must still answer the approval");
    }

    #[test]
    fn typing_a_slash_opens_a_menu_and_tab_fills_in_the_highlighted_row() {
        let mut app = App::new(false, None);
        app.input = "/".into();
        assert_eq!(menu_names(&app).len(), COMMANDS.len());
        app.input = "/tr".into();
        assert_eq!(menu_names(&app), ["/trigger", "/triggers"]);
        assert_eq!(app.menu().unwrap().selected, Some(0));
        assert!(app.status_line().contains("Tab fills in"), "{}", app.status_line());
        // The arrows go round, and typing starts from the top again.
        app.on_key(key(KeyCode::Down));
        assert_eq!(app.menu().unwrap().selected, Some(1));
        app.on_key(key(KeyCode::Down));
        assert_eq!(app.menu().unwrap().selected, Some(0));
        app.on_key(key(KeyCode::Up));
        assert_eq!(app.menu().unwrap().selected, Some(1));
        app.on_key(key(KeyCode::Tab));
        assert_eq!(app.input, "/triggers ");
        assert_eq!(app.menu(), None);
        app.input = "/tr".into();
        app.on_key(key(KeyCode::Down));
        app.on_key(key(KeyCode::Char('i')));
        assert_eq!(app.menu().unwrap().selected, Some(0));

        app.input = "/by".into();
        app.on_key(key(KeyCode::Tab));
        assert_eq!(app.input, "/bypass ");
        app.input.clear();
        type_text(&mut app, "/help");
        assert!(matches!(app.entries.last(), Some(Entry::Output(text)) if text.contains("/doctor") && text.contains("/keep")));
        // Not a command: no menu, and the arrows do nothing.
        app.input = "hello /tr".into();
        assert_eq!(app.menu(), None);
        app.on_key(key(KeyCode::Down));
        assert_eq!(app.input, "hello /tr");
    }

    #[test]
    fn after_a_command_the_menu_offers_its_words() {
        let mut app = App::new(false, None);
        app.input = "/bypass ".into();
        assert_eq!(menu_names(&app), ["/bypass on", "/bypass off"]);
        // Nothing is highlighted yet, so Enter still runs the command alone.
        assert_eq!(app.menu().unwrap().selected, None);
        app.on_key(key(KeyCode::Enter));
        assert_eq!(app.to_run, [vec!["bypass".to_string()]]);
        app.to_run.clear();

        app.input = "/trigger r".into();
        assert_eq!(menu_names(&app), ["/trigger run", "/trigger remove"]);
        app.on_key(key(KeyCode::Down));
        app.on_key(key(KeyCode::Tab));
        assert_eq!(app.input, "/trigger remove ");
        // The name of the trigger is the user's to type.
        assert_eq!(app.menu(), None);

        app.input = "/skills ".into();
        app.on_key(key(KeyCode::Up));
        assert_eq!(app.menu().unwrap().selected, Some(SKILL_WORDS.len() - 1));
        app.input = "/status ".into();
        assert_eq!(app.menu(), None);
        app.input = "/bogus x".into();
        assert_eq!(app.menu(), None);
    }

    #[test]
    fn enter_runs_a_half_typed_command_only_when_it_needs_nothing_more() {
        let mut app = App::new(false, None);
        // `/doctor` takes no words: it runs.
        app.input = "/doc".into();
        app.on_key(key(KeyCode::Enter));
        assert_eq!(app.to_run, [vec!["doctor".to_string()]]);
        assert_eq!(app.entries.first(), Some(&Entry::User("/doctor".into())));
        app.to_run.clear();
        // `/trigger` takes more: it is filled in and its words are offered.
        app.input = "/tri".into();
        assert!(app.on_key(key(KeyCode::Enter)).is_empty());
        assert_eq!(app.input, "/trigger ");
        assert!(app.to_run.is_empty());
        app.on_key(key(KeyCode::Down));
        app.on_key(key(KeyCode::Down));
        assert!(app.on_key(key(KeyCode::Enter)).is_empty());
        assert_eq!(app.input, "/trigger run ");
        assert!(app.to_run.is_empty());
        // A whole command runs as typed, also when a longer one starts the same way.
        app.input = "/trigger l".into();
        app.on_key(key(KeyCode::Enter));
        assert_eq!(app.input, "/trigger list ");
        app.on_key(key(KeyCode::Enter));
        assert_eq!(app.to_run, [vec!["trigger".to_string(), "list".to_string()]]);
        app.to_run.clear();
        app.input = "/skill".into();
        app.on_key(key(KeyCode::Enter));
        assert_eq!(app.to_run, [vec!["skill".to_string()]]);
    }

    #[test]
    fn the_menu_stays_away_while_an_approval_or_a_window_is_open() {
        let (mut app, id) = running();
        app.input = "/yo".into();
        event(&mut app, id, Event::ApprovalRequested { approval: approval("a") });
        assert_eq!(app.menu(), None);
        let mut app = App::new(false, None);
        app.input = "/yo".into();
        app.overlay = Overlay::Sessions(SessionList::default());
        assert_eq!(app.menu(), None);
    }

    #[test]
    fn every_word_in_the_menu_is_a_word_of_the_omakai_command() {
        use clap::CommandFactory;
        let cli = crate::Cli::command();
        for (name, words) in SUBCOMMANDS {
            let (_, _, runs) = COMMANDS.iter().find(|(n, _, _)| n == name).unwrap_or_else(|| panic!("/{name} is not a command"));
            let path: Vec<&str> = match runs {
                Runs::Alias(front) => front.to_vec(),
                _ if *name == "skills" => vec!["skill"],
                _ if *name == "connectors" => vec!["mcp"],
                _ if *name == "spaces" => vec!["space"],
                _ if *name == "schedule" || *name == "schedules" => vec!["trigger"],
                _ => vec![*name],
            };
            let command = path.iter().fold(&cli, |at, word| at.find_subcommand(word).unwrap_or_else(|| panic!("omakai has no `{}`", path.join(" "))));
            // `bypass on` and `keep always` are values, not commands of their own.
            if command.has_subcommands() {
                for (word, _) in *words {
                    assert!(command.find_subcommand(word).is_some(), "omakai {} has no `{word}`", path.join(" "));
                }
            }
        }
    }

    #[test]
    fn a_letter_typed_ahead_never_answers_an_approval() {
        let mut app = App::new(false, None);
        app.input = "ye".into();
        let approval = Approval { id: "a".into(), session: "s".into(), tool: "shell".into(), summary: "rm x".into(), reason: "deletes".into(), always_ask: false, once_only: false, site: None, channel: None };
        app.on_frame(Frame::Event { id: 1, event: Event::ApprovalRequested { approval } });
        assert!(app.on_key(key(KeyCode::Char('s'))).is_empty());
        assert_eq!(app.approvals.len(), 1);
        assert!(app.approval_prompt().unwrap().1.contains("Ctrl+U"));
        app.on_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
        let sent = app.on_key(key(KeyCode::Char('y')));
        assert!(matches!(sent[0].call, Call::Approve { decision: Decision::Allow, .. }));
    }

    #[test]
    fn a_path_is_a_question_and_a_mistyped_command_keeps_what_was_typed() {
        let mut app = App::new(false, None);
        let sent = type_text(&mut app, "/etc/hosts what is this file?");
        assert!(matches!(&sent[0].call, Call::Prompt(p) if p.text.starts_with("/etc/hosts")));
        let mut app = App::new(false, None);
        assert!(type_text(&mut app, "/yoll on").is_empty());
        assert_eq!(app.input, "/yoll on");
        assert!(app.to_run.is_empty());
        app.input = "/skill".into();
        app.on_key(key(KeyCode::Tab));
        assert_eq!(app.input, "/skill ");
    }

    #[test]
    fn after_a_lost_connection_the_chat_asks_to_connect_again() {
        let mut app = App::new(false, None);
        app.on_disconnect();
        app.on_disconnect();
        assert_eq!(app.entries.iter().filter(|e| matches!(e, Entry::Error(_))).count(), 1, "said once");
        let first = app.on_reconnect();
        assert_eq!(first.iter().map(|r| r.call.clone()).collect::<Vec<_>>(), [Call::Status, Call::Subscribe]);
        assert!(matches!(app.entries.last(), Some(Entry::Notice(text)) if text.contains("again")));
    }

    #[test]
    fn space_overlay_artifact_events_and_drawer_revisions() {
        let dir = tempfile::tempdir().unwrap();
        let store = omakai_spaces::Spaces::new(dir.path().to_path_buf());
        store
            .create_space("japan-trip", "Tokyo + Kyoto", None, Some("Use USD & JPY."))
            .unwrap();
        let w1 = store
            .write_artifact("japan-trip", "itinerary", "md", Some("Itinerary"), "# Day 1\nTokyo\n", None)
            .unwrap();
        let w2 = store
            .write_artifact("japan-trip", "itinerary", "md", Some("Itinerary"), "# Day 1\nTokyo\n# Day 2\nKyoto\n", None)
            .unwrap();
        assert_eq!(w1.info.version, 1);
        assert_eq!(w2.info.version, 2);

        let mut app = App::new(false, None).with_spaces_root(dir.path().to_path_buf());

        // `/space` opens the Space switcher overlay and Enter selects `japan-trip` without crowding chat.
        assert!(type_text(&mut app, "/space").is_empty());
        assert!(matches!(app.overlay, Overlay::Spaces(_)));
        assert!(app.on_key(key(KeyCode::Enter)).is_empty());
        assert_eq!(app.overlay, Overlay::None);
        assert_eq!(app.space.as_deref(), Some("japan-trip"));
        assert!(app.header()[1].contains("◆ space: japan-trip"));
        assert!(!app.sidebar_open, "chat stays full-width unless user toggles Ctrl+A");

        // Sending a prompt attaches `space: Some("japan-trip")`.
        let sent = type_text(&mut app, "update itinerary");
        assert!(matches!(&sent[0].call, Call::Prompt(p) if p.space.as_deref() == Some("japan-trip")));

        // `Event::ArtifactUpdated` adds an inline Artifact card without popping a raw text box over chat.
        event(&mut app, sent[0].id, Event::ArtifactUpdated { artifact: w2.info.clone() });
        assert!(matches!(app.entries.last(), Some(Entry::Artifact(a)) if a.name == "itinerary" && a.version == 2));
        assert!(!app.sidebar_open);

        // Ctrl+O toggles the artifact in the right-side Preview Panel; `/artifacts` Enter focuses in place; Ctrl+A toggles the slim sidebar list.
        app.on_key(KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL));
        assert_eq!(
            app.to_open_artifact,
            vec![PanelRequest { space: "japan-trip".to_string(), name: "itinerary".to_string(), toggle: true }]
        );
        app.to_open_artifact.clear();

        assert!(type_text(&mut app, "/artifacts").is_empty());
        assert!(matches!(app.overlay, Overlay::Artifacts(_)));
        assert!(app.on_key(key(KeyCode::Enter)).is_empty());
        assert_eq!(
            app.to_open_artifact,
            vec![PanelRequest { space: "japan-trip".to_string(), name: "itinerary".to_string(), toggle: false }]
        );

        app.on_key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL));
        assert!(app.sidebar_open);
        assert_eq!(app.sidebar_artifacts.len(), 1);
        app.on_key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL));
        assert!(!app.sidebar_open);
    }

    #[test]
    fn slash_mcp_and_connectors_open_modal_while_subcommands_run_cli() {
        let mut app = App::new(false, None);
        let start = app.start();
        let startup_mcp_id = start.iter().find(|r| r.call == Call::McpList).unwrap().id;
        let sample = vec![omakai_proto::McpServerInfo {
            name: "files".into(),
            target: "npx -y files-server".into(),
            transport: "stdio".into(),
            enabled: true,
            state: "connected".into(),
            detail: None,
            tools: 3,
        }];
        // Startup `McpList` updates header counter without opening the modal.
        app.on_frame(Frame::Result { id: startup_mcp_id, result: Reply::McpServers { servers: sample.clone() } });
        assert_eq!(app.overlay, Overlay::None);
        assert_eq!(app.mcp, Some((1, 1)));

        // `/mcp` and `/connectors` with args run the CLI command instead of opening the modal.
        assert!(type_text(&mut app, "/mcp list").is_empty());
        assert!(type_text(&mut app, "/mcp catalog").is_empty());
        assert!(type_text(&mut app, "/connectors catalog").is_empty());
        assert_eq!(app.to_run, [vec!["mcp", "list"], vec!["mcp", "catalog"], vec!["mcp", "catalog"]]);
        assert_eq!(app.overlay, Overlay::None);

        // `/connectors` (or `/mcp` with no args) opens the modal.
        let sent = type_text(&mut app, "/connectors");
        assert_eq!(sent[0].call, Call::McpList);
        app.on_frame(Frame::Result { id: sent[0].id, result: Reply::McpServers { servers: sample.clone() } });
        assert!(matches!(app.overlay, Overlay::Mcp(_)));

        // Space toggles enabled -> false.
        let sent = app.on_key(key(KeyCode::Char(' ')));
        assert_eq!(sent[0].call, Call::McpSetEnabled { name: "files".into(), enabled: false });
        // Error on modal action stays inside the modal.
        app.on_frame(Frame::Error { id: sent[0].id, error: ErrorBody { code: "internal".into(), message: "failed".into() } });
        let Overlay::Mcp(modal) = &app.overlay else { panic!() };
        assert_eq!(modal.footer(), "failed");

        // Tab to Catalog, Enter on `filesystem` closes modal and prefills input.
        app.on_key(key(KeyCode::Tab));
        let sent = app.on_key(key(KeyCode::Enter));
        assert!(sent.is_empty());
        assert_eq!(app.overlay, Overlay::None);
        assert_eq!(app.input, "/mcp add --preset filesystem ");
    }

    #[test]
    fn mcp_modal_adds_a_preset_only_after_y_and_updates_on_reply() {
        let mut app = App::new(false, None);
        let sent = type_text(&mut app, "/mcp");
        assert_eq!(sent[0].call, Call::McpList);
        app.on_frame(Frame::Result { id: sent[0].id, result: Reply::McpServers { servers: vec![] } });
        // With nothing configured, `r` has nothing to connect: no request, and no reload.
        assert!(app.on_key(key(KeyCode::Char('r'))).is_empty());
        app.on_key(key(KeyCode::Tab));

        // `memory` runs a downloaded program: Enter, pressed any number of times, sends
        // nothing; `n` drops the question; only `y` sends the add.
        let memory = omakai_mcp::find_preset("memory").unwrap();
        let memory_idx = omakai_mcp::catalog().iter().position(|p| p.id == "memory").unwrap();
        for _ in 0..memory_idx {
            app.on_key(key(KeyCode::Down));
        }
        assert!(app.on_key(key(KeyCode::Enter)).is_empty());
        assert!(app.on_key(key(KeyCode::Enter)).is_empty());
        let Overlay::Mcp(modal) = &app.overlay else { panic!() };
        assert!(modal.footer().contains(memory.target), "{}", modal.footer());
        assert!(app.on_key(key(KeyCode::Char('n'))).is_empty());
        assert!(app.on_key(key(KeyCode::Char('y'))).is_empty());
        assert!(matches!(app.overlay, Overlay::Mcp(_)));
        assert!(app.on_key(key(KeyCode::Enter)).is_empty());
        let sent = app.on_key(key(KeyCode::Char('y')));
        let [req] = sent.as_slice() else { panic!("{sent:?}") };
        assert_eq!(req.call, Call::McpAdd(omakai_proto::McpAddParams { name: "memory".into(), target: memory.target.into(), ..Default::default() }));
        app.on_frame(Frame::Error { id: req.id, error: ErrorBody { code: "internal".into(), message: "npx not found".into() } });

        // Select `linear` (no extra args required).
        let linear_idx = omakai_mcp::catalog().iter().position(|p| p.id == "linear").unwrap();
        for _ in memory_idx..linear_idx {
            app.on_key(key(KeyCode::Down));
        }
        assert!(app.on_key(key(KeyCode::Enter)).is_empty());
        let sent = app.on_key(key(KeyCode::Char('y')));
        let [req] = sent.as_slice() else { panic!("{sent:?}") };
        assert!(matches!(&req.call, Call::McpAdd(p) if p.name == "linear" && p.target == "https://mcp.linear.app/mcp"));

        let added = vec![omakai_proto::McpServerInfo {
            name: "linear".into(),
            target: "https://mcp.linear.app/mcp".into(),
            transport: "http".into(),
            enabled: true,
            state: "needs_login".into(),
            detail: Some("log in with: omakai mcp login linear".into()),
            tools: 0,
        }];
        app.on_frame(Frame::Result { id: req.id, result: Reply::McpServers { servers: added } });
        let Overlay::Mcp(modal) = &app.overlay else { panic!() };
        assert_eq!(modal.tab, super::super::mcp::McpTab::Configured);
        assert!(modal.footer().contains("omakai mcp login linear"), "{}", modal.footer());
    }

    #[test]
    fn protected_keyboard_input_cannot_be_allowed_for_the_session() {
        let (mut app, id) = running();
        let approval = Approval { tool: "computer__key".into(), always_ask: true, ..approval("key") };
        event(&mut app, id, Event::ApprovalRequested { approval });
        assert_eq!(app.approval_prompt().unwrap().1, "[y]es (once)  [n]o");
        assert!(app.on_key(key(KeyCode::Char('s'))).is_empty());
        assert!(app.on_key(key(KeyCode::Char('a'))).is_empty());
        assert_eq!(app.approvals.len(), 1);
    }

    #[test]
    fn always_ask_approval_hides_and_ignores_session_allow() {
        let (mut app, id) = running();
        let vault_approval = Approval {
            id: "v1".into(),
            session: "s1".into(),
            tool: "vault__exec".into(),
            summary: "vault exec [github -> $GITHUB_TOKEN] curl ...".into(),
            reason: "injects secret".into(),
            always_ask: true,
            once_only: true,
            site: None,
            channel: None,
        };
        event(&mut app, id, Event::ApprovalRequested { approval: vault_approval });
        let (question, keys) = app.approval_prompt().unwrap();
        assert!(question.starts_with("[VAULT · always asks] Allow vault exec"));
        assert_eq!(keys, "[y]es (once)  [n]o");
        // Pressing `s` or `a` must be ignored for always_ask vault approvals.
        assert!(app.on_key(key(KeyCode::Char('s'))).is_empty());
        assert!(app.on_key(key(KeyCode::Char('a'))).is_empty());
        assert_eq!(app.approvals.len(), 1);
        let sent = app.on_key(key(KeyCode::Char('y')));
        assert_eq!(sent[0].call, Call::Approve { approval_id: "v1".into(), decision: Decision::Allow });
    }

    #[test]
    fn slash_vault_opens_overlay_inserts_safe_reference_and_runs_subcommands() {
        let mut app = App::new(false, None);
        assert!(type_text(&mut app, "/vault").is_empty());
        assert_eq!(app.vault_actions, [VaultAction::Open { add_name: None }]);
        app.vault_actions.clear();

        let entry = omakai_vault::VaultEntry {
            kind: omakai_vault::VaultKind::Token,
            origin: Some("https://api.github.com".into()),
            username: None,
            env_var: Some("GITHUB_TOKEN".into()),
            description: String::new(),
        };
        app.on_vault_event(VaultEvent::Loaded {
            entries: vec![("github".into(), entry)],
            enabled: true,
            add_name: None,
        });
        assert!(matches!(app.overlay, Overlay::Vault(_)));
        assert!(app.header()[1].contains("vault 1"));

        // Pressing Enter inserts a non-secret reference into the chat input and closes the overlay.
        app.on_key(key(KeyCode::Enter));
        assert_eq!(app.overlay, Overlay::None);
        assert_eq!(app.input, "Use vault entry `github` ($GITHUB_TOKEN) ");

        // `/vault add mykey` opens directly into the Add form.
        app.input.clear();
        assert!(type_text(&mut app, "/vault add mykey").is_empty());
        assert_eq!(app.vault_actions, [VaultAction::Open { add_name: Some("mykey".into()) }]);

        // `/vault check ...` runs via CLI.
        assert!(type_text(&mut app, "/vault check github --origin https://api.github.com").is_empty());
        assert_eq!(
            app.to_run.last().unwrap(),
            &vec!["vault", "check", "github", "--origin", "https://api.github.com"]
                .into_iter()
                .map(str::to_string)
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn pasting_a_secret_into_chat_intercepts_into_masked_vault_overlay() {
        let mut app = App::new(false, None);
        app.set_vault_status(0, true);
        let secret = "ghp_1234567890abcdef1234567890";
        app.on_paste(secret);
        assert!(app.input.is_empty(), "secret must never land in the chat input box");
        assert_eq!(app.vault_actions, [VaultAction::Refresh]);
        let Overlay::Vault(ref overlay) = app.overlay else { panic!("expected vault overlay") };
        let super::super::vault::VaultMode::Add(ref form) = overlay.mode else { panic!("expected add form") };
        assert_eq!(form.name, "github");
        assert_eq!(form.env_var, "GITHUB_TOKEN");
        assert_eq!(form.value(super::super::vault::AddField::Secret), "•".repeat(secret.len()));
    }

    #[test]
    fn secret_request_card_opens_masked_modal_saves_locally_and_resumes_turn() {
        let (mut app, id) = running();
        let req = SecretRequest {
            id: "sec-1".into(),
            session: "s1".into(),
            name: "hotmail".into(),
            kind: "login".into(),
            origin: Some("https://login.live.com".into()),
            username: Some("alice@example.com".into()),
            env_var: None,
            prompt: "Sign in to login.live.com".into(),
        };
        event(&mut app, id, Event::SecretRequested { request: req });
        let (detail, keys) = app.secret_card().unwrap();
        assert!(detail.contains("Sign in to login.live.com"));
        assert!(detail.contains("https://login.live.com"));
        assert!(keys.contains("[Enter] Add secret"));

        // Press Enter on the card -> opens SecretPrompt modal focused immediately on Password.
        assert!(app.on_key(key(KeyCode::Enter)).is_empty());
        assert!(matches!(app.overlay, Overlay::SecretPrompt(_)));

        // Type password directly and hit Enter (default: Save checked -> stored locally, never sent over socket).
        for c in "MySecretPass123!".chars() {
            assert!(app.on_key(key(KeyCode::Char(c))).is_empty());
        }
        assert!(app.on_key(key(KeyCode::Enter)).is_empty());
        assert_eq!(app.vault_actions.len(), 1);
        let VaultAction::SaveForRequest { request_id, name, entry, secret } = app.vault_actions.pop().unwrap() else {
            panic!("expected SaveForRequest");
        };
        assert_eq!(request_id, "sec-1");
        assert_eq!(name, "hotmail");
        assert_eq!(entry.origin.as_deref(), Some("https://login.live.com"));
        assert_eq!(secret, "MySecretPass123!");

        // Once saved locally, TUI sends SecretRespond with ephemeral_secret = None.
        let sent = app.on_vault_event(VaultEvent::SavedForRequest {
            request_id: "sec-1".into(),
            name: "hotmail".into(),
            username: Some("alice@example.com".into()),
            entries: vec![("hotmail".into(), entry)],
            enabled: true,
        });
        assert_eq!(app.overlay, Overlay::None);
        assert!(app.secret_requests.is_empty());
        assert_eq!(
            sent[0].call,
            Call::SecretRespond {
                request_id: "sec-1".into(),
                submitted: true,
                saved: true,
                entry_name: Some("hotmail".into()),
                username: Some("alice@example.com".into()),
                ephemeral_secret: None,
            }
        );
    }

    #[test]
    fn secret_request_can_be_used_once_without_saving_or_cancelled() {
        let (mut app, id) = running();
        let req = SecretRequest {
            id: "sec-2".into(),
            session: "s1".into(),
            name: "api".into(),
            kind: "token".into(),
            origin: Some("https://api.example.com".into()),
            username: None,
            env_var: Some("API_TOKEN".into()),
            prompt: "API token".into(),
        };
        event(&mut app, id, Event::SecretRequested { request: req });
        app.on_key(key(KeyCode::Enter));
        // Toggle save off with Ctrl+T, type token, press Enter.
        app.on_key(KeyEvent::new(KeyCode::Char('t'), KeyModifiers::CONTROL));
        for c in "one-time-tok".chars() {
            app.on_key(key(KeyCode::Char(c)));
        }
        let sent = app.on_key(key(KeyCode::Enter));
        assert_eq!(app.overlay, Overlay::None);
        assert_eq!(
            sent[0].call,
            Call::SecretRespond {
                request_id: "sec-2".into(),
                submitted: true,
                saved: false,
                entry_name: Some("api".into()),
                username: None,
                ephemeral_secret: Some("one-time-tok".into()),
            }
        );
    }

    #[test]
    fn pending_secrets_from_status_surface_in_chat_for_other_sessions() {
        let mut app = App::new(false, None);
        app.start();
        let req = SecretRequest {
            id: "sec-chan-1".into(),
            session: "whatsapp-sess".into(),
            name: "github".into(),
            kind: "token".into(),
            origin: Some("https://api.github.com".into()),
            username: None,
            env_var: Some("GITHUB_TOKEN".into()),
            prompt: "GitHub API token".into(),
        };
        let mut st = status(State::WaitingApproval);
        st.pending_secrets = vec![req];
        app.on_frame(Frame::Result { id: 1, result: Reply::Status { status: st } });
        assert_eq!(app.secret_requests.len(), 1);
        assert_eq!(app.secret_requests[0].id, "sec-chan-1");

        // Pressing Enter opens the Secure Store modal for that remote channel's request.
        app.on_key(key(KeyCode::Enter));
        assert!(matches!(app.overlay, Overlay::SecretPrompt(_)));

        // When another client resolves it and Status clears pending_secrets, the TUI clears it too.
        app.on_frame(Frame::Event { id: 2, event: Event::Status { status: status(State::Idle) } });
        assert!(app.secret_requests.is_empty());
        assert_eq!(app.overlay, Overlay::None);
    }

    #[test]
    fn slash_skills_opens_modal_toggles_inspects_reloads_and_closes() {
        use omakai_proto::{SkillDetail, SkillInfo};

        // As the daemon sends it: the disabled skills in their own field.
        fn skills_reply(all: &[SkillInfo]) -> Reply {
            let (skills, disabled) = all.iter().cloned().partition(|s| s.enabled);
            Reply::Skills { skills, disabled }
        }

        let mut app = App::new(false, None);
        let startup = app.start();
        let startup_skills_id = startup.iter().find(|r| r.call == Call::SkillsList).unwrap().id;
        let initial = vec![
            SkillInfo { name: "alpha".into(), description: "Alpha skill".into(), path: "/u/alpha/SKILL.md".into(), enabled: true, source: "user".into() },
            SkillInfo { name: "beta".into(), description: "Beta skill".into(), path: "/b/beta/SKILL.md".into(), enabled: false, source: "bundled".into() },
        ];
        // Startup SkillsList updates the header count only; it must not open the modal.
        app.on_frame(Frame::Result { id: startup_skills_id, result: skills_reply(&initial) });
        assert_eq!(app.overlay, Overlay::None);
        assert_eq!(app.skills, Some(1), "header counts enabled skills");

        // `/skills` with no args opens the interactive modal.
        let sent = type_text(&mut app, "/skills");
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].call, Call::SkillsList);
        app.on_frame(Frame::Result { id: sent[0].id, result: skills_reply(&initial) });
        assert!(matches!(app.overlay, Overlay::Skills(_)));

        // Navigate down to `beta`, toggle it on with Space.
        assert!(app.on_key(key(KeyCode::Char('j'))).is_empty());
        let sent = app.on_key(key(KeyCode::Char(' ')));
        assert_eq!(sent[0].call, Call::SkillSetEnabled { name: "beta".into(), enabled: true });
        let mut updated = initial.clone();
        updated[1].enabled = true;
        app.on_frame(Frame::Result { id: sent[0].id, result: skills_reply(&updated) });
        assert_eq!(app.skills, Some(2));

        // Inspect with Enter -> shows detail view -> Backspace returns to list.
        let sent = app.on_key(key(KeyCode::Enter));
        assert_eq!(sent[0].call, Call::SkillShow { name: "beta".into() });
        app.on_frame(Frame::Result {
            id: sent[0].id,
            result: Reply::Skill {
                skill: SkillDetail { info: updated[1].clone(), files: vec!["ref.md".into()], body: "# Beta\n".into() },
            },
        });
        assert!(matches!(app.overlay, Overlay::Skills(ref m) if matches!(m.view, crate::tui::skills::SkillsView::Detail { .. })));
        assert!(app.on_key(key(KeyCode::Backspace)).is_empty());
        assert!(matches!(app.overlay, Overlay::Skills(ref m) if m.view == crate::tui::skills::SkillsView::List));

        // Press `r` to reload.
        let sent = app.on_key(key(KeyCode::Char('r')));
        assert_eq!(sent.len(), 2);
        assert_eq!(sent[0].call, Call::Reload);
        assert_eq!(sent[1].call, Call::SkillsList);
        app.on_frame(Frame::Result { id: sent[0].id, result: Reply::Ok });
        app.on_frame(Frame::Result { id: sent[1].id, result: skills_reply(&updated) });

        // Errors stay inside the modal.
        let sent = app.on_key(key(KeyCode::Char('e')));
        app.on_frame(Frame::Error { id: sent[0].id, error: ErrorBody { code: "bad_request".into(), message: "cannot save".into() } });
        assert!(matches!(app.overlay, Overlay::Skills(ref m) if m.error.as_deref() == Some("cannot save")));

        // Esc closes the modal.
        assert!(app.on_key(key(KeyCode::Esc)).is_empty());
        assert_eq!(app.overlay, Overlay::None);

        // `/skill` subcommands and `/skills <subcommand>` run the CLI.
        assert!(type_text(&mut app, "/skill disable alpha").is_empty());
        assert!(type_text(&mut app, "/skills list").is_empty());
        assert_eq!(app.to_run[0], ["skill", "disable", "alpha"]);
        assert_eq!(app.to_run[1], ["skill", "list"]);
    }

    #[test]
    fn slash_mcp_secret_set_is_refused_with_terminal_command() {
        let mut app = App::new(false, None);
        assert!(type_text(&mut app, "/mcp secret set docs api_key").is_empty());
        assert!(app.to_run.is_empty(), "must not spawn CLI with no stdin");
        let Some(Entry::Notice(text)) = app.entries.last() else { panic!("{:?}", app.entries) };
        assert!(text.contains("omakai mcp secret set docs api_key"), "{text}");
        assert!(text.contains("terminal"), "{text}");

        // Without arguments it still shows placeholders for the terminal command.
        assert!(type_text(&mut app, "/mcp secret set").is_empty());
        assert!(app.to_run.is_empty());
        let Some(Entry::Notice(text)) = app.entries.last() else { panic!("{:?}", app.entries) };
        assert!(text.contains("omakai mcp secret set <server> <key>"), "{text}");

        // Non-interactive secret subcommands still run through the CLI.
        assert!(type_text(&mut app, "/mcp secret list docs").is_empty());
        assert!(type_text(&mut app, "/mcp secret clear docs api_key").is_empty());
        let argv = |words: &[&str]| words.iter().map(|w| w.to_string()).collect::<Vec<_>>();
        assert_eq!(app.to_run, [argv(&["mcp", "secret", "list", "docs"]), argv(&["mcp", "secret", "clear", "docs", "api_key"])]);
    }

    #[test]
    fn slash_schedule_opens_overlay_and_runs_pause_run_and_cancel() {
        use crate::tui::schedule::{ScheduleItem, ScheduleOverlay};
        let mut app = App::new(false, None);
        assert!(type_text(&mut app, "/triggers").is_empty());
        assert!(matches!(app.overlay, Overlay::Schedule(_)));
        app.overlay = Overlay::None;
        assert!(type_text(&mut app, "/schedule").is_empty());
        assert!(matches!(app.overlay, Overlay::Schedule(_)));

        let sample = || {
            ScheduleOverlay::new(vec![ScheduleItem {
                name: "nonexistent-test-schedule-xyz".into(),
                schedule: "daily at 09:00".into(),
                action: "asks Omakai: list my tasks".into(),
                condition: Some("if there is a task with my name".into()),
                next: "in 5h 10m".into(),
                enabled: true,
                done_once: false,
                last: "not run yet".into(),
            }])
        };

        let argv = |words: &[&str]| Some(words.iter().map(|w| w.to_string()).collect::<Vec<_>>());
        app.to_run.clear();

        // Space pauses through `omakai trigger disable`; the window stays open and shows the answer.
        app.overlay = Overlay::Schedule(sample());
        assert!(app.on_key(key(KeyCode::Char(' '))).is_empty());
        assert_eq!(app.to_run.pop(), argv(&["trigger", "disable", "nonexistent-test-schedule-xyz"]));
        app.on_command_output("nonexistent-test-schedule-xyz is paused.\n".into());
        assert!(matches!(app.overlay, Overlay::Schedule(ref ov) if ov.message.as_deref() == Some("nonexistent-test-schedule-xyz is paused.")));

        // `d` alone removes nothing; after a `y` it is `omakai trigger remove`.
        app.overlay = Overlay::Schedule(sample());
        assert!(app.on_key(key(KeyCode::Char('d'))).is_empty());
        assert!(matches!(app.overlay, Overlay::Schedule(ref ov) if ov.confirm.is_some()));
        assert!(app.to_run.is_empty());
        assert!(app.on_key(key(KeyCode::Char('y'))).is_empty());
        assert_eq!(app.to_run.pop(), argv(&["trigger", "remove", "nonexistent-test-schedule-xyz"]));

        // `r` alone runs nothing, and neither does Enter; after a `y` the window closes and
        // `omakai trigger run <name>` is queued.
        app.overlay = Overlay::Schedule(sample());
        assert!(app.on_key(key(KeyCode::Enter)).is_empty());
        assert!(app.on_key(key(KeyCode::Char('r'))).is_empty());
        assert!(app.to_run.is_empty());
        assert!(app.on_key(key(KeyCode::Char('y'))).is_empty());
        assert_eq!(app.overlay, Overlay::None);
        assert_eq!(app.to_run.pop(), argv(&["trigger", "run", "nonexistent-test-schedule-xyz"]));

        // Esc closes.
        app.overlay = Overlay::Schedule(sample());
        assert!(app.on_key(key(KeyCode::Esc)).is_empty());
        assert_eq!(app.overlay, Overlay::None);

        // `/schedule log <name>` forwards to `omakai trigger log <name>`.
        assert!(type_text(&mut app, "/schedule log my-tasks-9am").is_empty());
        assert_eq!(app.to_run.pop(), Some(vec!["trigger".into(), "log".into(), "my-tasks-9am".into()]));
    }

    #[test]
    fn tui_steering_respects_turn_confirmation_cancel_cli_order_and_old_daemon() {
        let mut app = App::new(false, None);
        app.session = Some("resumed-s1".into());

        // Start a turn on a resumed session: before Event::Session confirms our turn,
        // typing buffers in pending_steers instead of firing Call::Steer prematurely.
        let reqs = type_text(&mut app, "first question");
        assert_eq!(reqs.len(), 1);
        let turn_id = reqs[0].id;
        assert!(type_text(&mut app, "before confirm").is_empty());

        // Once Event::Session arrives, buffered steers flush with Call::Steer.
        let flushed = app.on_frame(Frame::Event {
            id: turn_id,
            event: Event::Session { session: "resumed-s1".into() },
        });
        assert_eq!(flushed.len(), 1);
        assert!(matches!(flushed[0].call, Call::Steer { ref text, .. } if text == "before confirm"));

        // Older daemon returning `bad_request` falls back to running after the turn ends.
        assert!(app
            .on_frame(Frame::Error {
                id: flushed[0].id,
                error: ErrorBody { code: "bad_request".into(), message: "unknown call".into() },
            })
            .is_empty());

        // `/cancel` while busy sends Call::Cancel immediately and drops pending work.
        let cancel_reqs = type_text(&mut app, "/cancel");
        assert_eq!(cancel_reqs.len(), 1);
        assert!(matches!(cancel_reqs[0].call, Call::Cancel { ref session } if session == "resumed-s1"));
        assert!(app.on_frame(Frame::Result {
            id: turn_id,
            result: Reply::Turn { session: "resumed-s1".into(), text: String::new(), stopped: StopReason::Cancelled, refused_calls: 0, failed_calls: 0 },
        }).is_empty());

        // Queued CLI command (`/bypass off`) waits for on_command_output before starting a prompt queued behind it.
        let reqs2 = type_text(&mut app, "second question");
        let turn2_id = reqs2[0].id;
        assert!(type_text(&mut app, "/bypass off").is_empty());
        assert!(type_text(&mut app, "after bypass").is_empty());
        let after_turn = app.on_frame(Frame::Result {
            id: turn2_id,
            result: Reply::Turn { session: "resumed-s1".into(), text: "ok".into(), stopped: StopReason::Done, refused_calls: 0, failed_calls: 0 },
        });
        assert!(after_turn.is_empty(), "must wait for queued CLI command before starting prompt");
        assert_eq!(app.to_run.pop(), Some(vec!["bypass".into(), "off".into()]));

        // Once CLI command finishes, the follow-up prompt starts.
        let resumed = app.on_command_output("Bypass is off.".into());
        assert_eq!(resumed.len(), 1);
        assert!(matches!(resumed[0].call, Call::Prompt(ref p) if p.text == "after bypass"));
    }

    #[test]
    fn a_steer_refused_after_the_next_turn_began_runs_after_that_turn() {
        let (mut app, id) = running();
        let steer = type_text(&mut app, "one more thing");
        assert!(matches!(steer[0].call, Call::Steer { .. }));
        // A command and a message behind it are queued, so the next turn starts by itself.
        assert!(type_text(&mut app, "/bypass off").is_empty());
        assert!(type_text(&mut app, "after the command").is_empty());
        app.on_frame(Frame::Result { id, result: Reply::Turn { session: "s1".into(), text: "ok".into(), stopped: StopReason::Done, refused_calls: 0, failed_calls: 0 } });
        let next = app.on_command_output("Bypass is off.".into());
        let Call::Prompt(p) = &next[0].call else { panic!("{:?}", next[0].call) };
        assert_eq!(p.text, "after the command");

        // Only now the daemon says the steer found no running turn. It is not dropped: it
        // waits for the turn that is running by now, and never goes into it.
        let refused = app.on_frame(Frame::Error {
            id: steer[0].id,
            error: ErrorBody { code: "not_found".into(), message: "Session s1 has no running turn to add this to.".into() },
        });
        assert!(refused.is_empty());
        let after = app.on_frame(Frame::Result {
            id: next[0].id,
            result: Reply::Turn { session: "s1".into(), text: "ok".into(), stopped: StopReason::Done, refused_calls: 0, failed_calls: 0 },
        });
        let Call::Prompt(p) = &after[0].call else { panic!("{:?}", after[0].call) };
        assert_eq!((p.text.as_str(), p.session.as_deref()), ("one more thing", Some("s1")));
    }

    #[test]
    fn a_steer_refused_because_the_turn_is_full_runs_next() {
        let (mut app, id) = running();
        let steer = type_text(&mut app, "one more thing");
        let refused = app.on_frame(Frame::Error {
            id: steer[0].id,
            error: ErrorBody { code: "busy".into(), message: "Session s1 has too many messages waiting.".into() },
        });
        assert!(refused.is_empty());
        assert!(!app.entries.iter().any(|e| matches!(e, Entry::Error(_))), "it will run, so it is not an error");
        let after = app.on_frame(Frame::Result { id, result: Reply::Turn { session: "s1".into(), text: "ok".into(), stopped: StopReason::Done, refused_calls: 0, failed_calls: 0 } });
        assert!(matches!(&after[0].call, Call::Prompt(p) if p.text == "one more thing"));
    }

    #[test]
    fn a_message_the_turn_hands_back_runs_next_and_a_failed_turn_says_what_was_lost() {
        let (mut app, id) = running();
        app.on_frame(Frame::Event { id, event: Event::SteerReturned { text: "too late".into() } });
        let after = app.on_frame(Frame::Result { id, result: Reply::Turn { session: "s1".into(), text: "ok".into(), stopped: StopReason::Done, refused_calls: 0, failed_calls: 0 } });
        let Call::Prompt(p) = &after[0].call else { panic!("{:?}", after[0].call) };
        assert_eq!(p.text, "too late");

        // The turn that failed runs nothing more, and says so.
        let id = after[0].id;
        app.on_frame(Frame::Event { id, event: Event::SteerReturned { text: "again too late".into() } });
        let failed = app.on_frame(Frame::Error { id, error: ErrorBody { code: "internal".into(), message: "The model call failed.".into() } });
        assert!(failed.is_empty());
        let shown: Vec<&Entry> = app.entries.iter().rev().take(2).collect();
        assert!(matches!(shown[1], Entry::Error(m) if m.contains("model call failed")), "{shown:?}");
        assert!(matches!(shown[0], Entry::Notice(m) if m.contains("was not taken up") && m.contains("Send it again")), "{shown:?}");
    }

    #[test]
    fn a_command_past_the_queue_limit_stays_in_the_input() {
        let (mut app, _) = running();
        for _ in 0..MAX_QUEUED {
            assert!(type_text(&mut app, "/bypass off").is_empty());
            assert_eq!(app.input, "");
        }
        assert!(type_text(&mut app, "/bypass on").is_empty());
        assert_eq!(app.input, "/bypass on", "what did not fit is still there to send");
        assert!(matches!(app.entries.last(), Some(Entry::Notice(m)) if m.contains("too many are waiting")));
        assert_eq!(app.queued_commands.len(), MAX_QUEUED);
    }

    #[test]
    fn slash_image_and_dropped_image_path_attach_image_to_prompt() {
        let dir = tempfile::tempdir().unwrap();
        let img_path = dir.path().join("shot.png");
        std::fs::write(&img_path, b"\x89PNG\r\n\x1a\n\x00\x00\x00\x0D").unwrap();

        let mut app = App::new(false, None);
        let cmd = format!("/image {} what is in this?", img_path.display());
        let sent = type_text(&mut app, &cmd);
        assert_eq!(sent.len(), 1);
        let Call::Prompt(p) = &sent[0].call else { panic!("expected prompt") };
        assert_eq!(p.text, "what is in this?");
        assert_eq!(p.images.len(), 1);
        assert_eq!(p.images[0].path.as_deref(), Some(img_path.to_string_lossy().as_ref()));
        assert!(matches!(app.entries.last(), Some(Entry::User(u)) if u == "[Image: shot.png] what is in this?"));

        // Dropping a standalone local image path attaches it directly as well.
        let mut app2 = App::new(false, None);
        let sent2 = type_text(&mut app2, &format!("'{}'", img_path.display()));
        assert_eq!(sent2.len(), 1);
        let Call::Prompt(p2) = &sent2[0].call else { panic!("expected prompt") };
        assert_eq!(p2.text, "");
        assert_eq!(p2.images.len(), 1);
        assert_eq!(p2.images[0].path.as_deref(), Some(img_path.to_string_lossy().as_ref()));
        assert!(matches!(app2.entries.last(), Some(Entry::User(u)) if u == "[Image: shot.png]"));

        // Dropping a relative path resolves against the TUI's `cwd`, not process cwd.
        let mut app3 = App::new(false, None);
        app3.cwd = Some(dir.path().display().to_string());
        let sent3 = type_text(&mut app3, "./shot.png");
        assert_eq!(sent3.len(), 1);
        let Call::Prompt(p3) = &sent3[0].call else { panic!("expected prompt") };
        assert_eq!(p3.text, "");
        assert_eq!(p3.images.len(), 1);
        assert_eq!(p3.images[0].path.as_deref(), Some(dir.path().join("./shot.png").to_string_lossy().as_ref()));
    }

    #[test]
    fn voice_slash_command_and_dropped_audio_paths_transcribe_then_send() {
        let dir = tempfile::tempdir().unwrap();
        let ogg = dir.path().join("memo.ogg");
        std::fs::write(&ogg, b"OggS").unwrap();

        let mut app = App::new(false, Some("/tmp".into()));
        // 1. Explicit `/voice <file>` sends Call::Transcribe and forwards the transcript as a prompt.
        let reqs = type_text(&mut app, &format!("/voice {}", ogg.display()));
        assert_eq!(reqs.len(), 1);
        assert!(matches!(&reqs[0].call, Call::Transcribe(p) if p.path.as_deref() == Some(ogg.to_str().unwrap())));
        let next = app.on_frame(Frame::Result {
            id: reqs[0].id,
            result: Reply::Transcribed { text: "check disk usage".into() },
        });
        assert_eq!(next.len(), 1);
        assert!(matches!(&next[0].call, Call::Prompt(p) if p.text == "[Voice note] check disk usage"));

        // 2. Dropping/pasting a local audio file path while busy transcribes and steers live.
        let (mut app, _turn_id) = running();
        let reqs = type_text(&mut app, &format!("'{}'", ogg.display()));
        assert_eq!(reqs.len(), 1);
        assert!(matches!(&reqs[0].call, Call::Transcribe(_)));
        let steer = app.on_frame(Frame::Result {
            id: reqs[0].id,
            result: Reply::Transcribed { text: "make it shorter".into() },
        });
        assert_eq!(steer.len(), 1);
        assert!(matches!(&steer[0].call, Call::Steer { session, text } if session == "s1" && text == "[Voice note] make it shorter"));
    }

    #[test]
    fn slash_audio_and_dropped_wav_path_with_native_audio_attach_audio_to_prompt() {
        let dir = tempfile::tempdir().unwrap();
        let wav_path = dir.path().join("clip.wav");
        std::fs::write(&wav_path, omakai_core::audio::pcm16_to_wav(&[0u8; 16], 16000, 1)).unwrap();

        let mut app = App::new(false, None);
        let cmd = format!("/audio {} what did I say?", wav_path.display());
        let sent = type_text(&mut app, &cmd);
        assert_eq!(sent.len(), 1);
        let Call::Prompt(p) = &sent[0].call else { panic!("expected prompt") };
        assert_eq!(p.text, "what did I say?");
        assert_eq!(p.audio.len(), 1);
        assert_eq!(p.audio[0].path.as_deref(), Some(wav_path.to_string_lossy().as_ref()));
        assert!(matches!(app.entries.last(), Some(Entry::User(u)) if u == "[Audio: clip.wav] what did I say?"));

        let mut app2 = App::new(false, None);
        app2.set_native_audio(true);
        let sent2 = type_text(&mut app2, &format!("'{}'", wav_path.display()));
        assert_eq!(sent2.len(), 1);
        let Call::Prompt(p2) = &sent2[0].call else { panic!("expected prompt") };
        assert_eq!(p2.text, "");
        assert_eq!(p2.audio.len(), 1);
        assert!(matches!(app2.entries.last(), Some(Entry::User(u)) if u == "[Audio: clip.wav]"));
    }

    #[test]
    fn connect_modal_from_model_picker_saves_key_file_and_switches() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = App::new(false, None);
        app.config_dir = Some(dir.path().to_path_buf());
        app.overlay = Overlay::Models(Picker::new(vec![RecipeInfo {
            name: "qwen".into(),
            unfit_reason: Some("no GPU".into()),
            ..Default::default()
        }]));
        // Press `a` in `/model` to open Connect Endpoint.
        assert!(app.on_key(key(KeyCode::Char('a'))).is_empty());
        assert!(matches!(app.overlay, Overlay::Connect(_)));
        app.on_paste("http://127.0.0.1:8080");
        app.on_key(key(KeyCode::Tab));
        app.on_paste("sk-never-sent-over-socket");
        assert!(app.on_key(key(KeyCode::Enter)).is_empty());
        assert_eq!(app.connect_actions.len(), 1);
        let ConnectAction::Probe { seq, .. } = app.connect_actions[0];

        // Simulate successful `/v1/models` probe.
        app.on_connect_event(ConnectEvent::Probed {
            seq,
            result: Ok(omakai_model::endpoint_connect::ProbeOutcome {
                base_url: "http://127.0.0.1:8080/v1".into(),
                models: vec![omakai_model::endpoint_connect::DiscoveredModel {
                    id: "my-model".into(),
                    context_tokens: Some(65536),
                }],
                note: None,
            }),
        });
        let reqs = app.on_key(key(KeyCode::Enter));
        assert_eq!(reqs.len(), 1);
        let Call::ModelEndpointAdd(params) = &reqs[0].call else { panic!("expected ModelEndpointAdd") };
        assert_eq!(params.name, "my-model");
        assert_eq!(params.base_url, "http://127.0.0.1:8080/v1");
        assert_eq!(params.model, "my-model");
        assert_eq!(params.context_tokens, Some(65536));
        let key_path = params.api_key_file.as_ref().expect("managed key file path");
        assert!(!key_path.contains("sk-never-sent-over-socket"));
        assert_eq!(std::fs::read_to_string(key_path).unwrap().trim(), "sk-never-sent-over-socket");

        // Daemon confirms ModelEndpointAdd -> App automatically sends ModelUse.
        let use_reqs = app.on_frame(Frame::Result { id: reqs[0].id, result: Reply::Models { models: vec![] } });
        assert_eq!(use_reqs.len(), 1);
        assert_eq!(use_reqs[0].call, Call::ModelUse { name: "my-model".into(), download_ok: None, engine_ok: None });

        // Daemon confirms ModelUse -> overlay closes and model is active.
        app.on_frame(Frame::Result {
            id: use_reqs[0].id,
            result: Reply::Model {
                model: ActiveModel { recipe: "my-model".into(), model: "my-model".into(), context_tokens: 65536, location: "local".into() },
            },
        });
        assert!(matches!(app.overlay, Overlay::None));
        assert_eq!(app.model.as_ref().map(|m| m.recipe.as_str()), Some("my-model"));
    }
}
