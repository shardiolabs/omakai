//! The chat's state reducer: keys and protocol frames go in, requests and a view model
//! come out. No terminal and no socket here, so all of it is unit tested.

use std::collections::VecDeque;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use omakai_proto::{
    ActiveModel, Approval, ArtifactInfo, Call, Decision, Event, Frame, PromptParams, Reply, Request, SessionInfo, State,
    Status, StopReason, TranscriptEntry,
};

use super::picker::{Outcome, Picker};
use super::spaces::{ArtifactDrawer, ArtifactOutcome, ArtifactOverlay, SpaceOutcome, SpaceOverlay};
use crate::client::LOST;
use crate::render;

const HELP: &str = "/help  /model  /new  /sessions  /quit";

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
    ("model", "pick a model; or: /model list, /model use <name>, /model stop", Runs::Native),
    ("new", "start a new session", Runs::Native),
    ("sessions", "open an earlier session", Runs::Native),
    ("space", "switch or create a Space; or: /space <name>, /space off", Runs::Native),
    ("spaces", "browse and switch Spaces", Runs::Native),
    ("artifacts", "browse artifacts in the active Space (Ctrl+A toggles pane)", Runs::Native),
    ("artifact", "/artifact list, show, diff, history, open, serve, remove", Runs::Cli),
    ("quit", "leave the chat", Runs::Native),
    ("status", "what is running", Runs::Cli),
    ("yolo", "/yolo on or /yolo off: stop or resume asking for approval", Runs::Cli),
    ("keep", "/keep always or /keep smart: keep the model loaded, or let it sleep", Runs::Alias(&["model", "keep"])),
    ("skill", "/skill list, /skill reload, /skill new <name>", Runs::Cli),
    ("skills", "list the skills", Runs::Alias(&["skill", "list"])),
    ("trigger", "/trigger list, run, log, show, enable, disable, remove <name>", Runs::Cli),
    ("triggers", "list the triggers", Runs::Alias(&["trigger", "list"])),
    ("mcp", "/mcp list, add, remove, enable, disable, login", Runs::Cli),
    ("channel", "/channel list, enable, disable, remove, approvals <name> ask|yolo|read-only", Runs::Cli),
    ("doctor", "check the setup", Runs::Cli),
    ("cancel", "stop every running turn", Runs::Cli),
    ("daemon", "/daemon status or /daemon restart", Runs::Cli),
];
const SCROLL_STEP: usize = 8;
/// How long a new approval ignores the keyboard. None in tests, which press at once.
const APPROVAL_GRACE: std::time::Duration = std::time::Duration::from_millis(if cfg!(test) { 0 } else { 800 });

#[derive(Debug, Clone, PartialEq)]
pub enum Entry {
    User(String),
    Assistant(String),
    Tool { call_id: String, tool: String, summary: String, done: Option<bool>, preview: String },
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

#[derive(Debug, Clone, Default, PartialEq)]
pub struct SessionList {
    pub sessions: Vec<SessionInfo>,
    pub selected: usize,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub enum Overlay {
    #[default]
    None,
    Models(Picker),
    Sessions(SessionList),
    Spaces(SpaceOverlay),
    Artifacts(ArtifactOverlay),
}

#[derive(Debug, Default)]
pub struct App {
    pub session: Option<String>,
    pub entries: Vec<Entry>,
    pub input: String,
    pub overlay: Overlay,
    pub approvals: VecDeque<Approval>,
    /// Rows scrolled up from the bottom; 0 follows the newest text.
    pub scroll: usize,
    pub quit: bool,
    pub model: Option<ActiveModel>,
    pub state: Option<State>,
    /// `(cached, prompt)` tokens of the last model call.
    pub cache: Option<(u32, u32)>,
    /// The rest of the daemon's status, for the header.
    pub yolo: bool,
    pub keep: omakai_proto::KeepMode,
    pub asleep: Option<String>,
    pub skills: Option<usize>,
    /// MCP servers: `(connected, configured)`.
    pub mcp: Option<(usize, usize)>,
    cwd: Option<String>,
    next_id: u64,
    /// Request id of the running turn.
    turn: Option<u64>,
    switch: Option<u64>,
    /// The turn streamed text, so the final reply's text is not shown again.
    streamed: bool,
    /// `-c`: the first session list loads its newest session instead of opening the list.
    continue_last: bool,
    /// `omakai` commands asked for with a slash command, for the terminal loop to run.
    pub to_run: Vec<Vec<String>>,
    /// Active Space attached to this chat, if any.
    pub space: Option<String>,
    /// Sibling artifacts in the active Space, displayed in the Muse-style sidebar.
    pub sidebar_artifacts: Vec<ArtifactInfo>,
    /// Collapsible right-hand Space & Artifact Sidebar.
    pub drawer: Option<ArtifactDrawer>,
    /// Most recently viewed or updated artifact `(space, name)` so `Ctrl+A` / `Ctrl+O` can act on it.
    last_artifact: Option<(String, String)>,
    /// Built-in loopback base URL reported by `omakaid` (`Status.artifacts_url`).
    pub artifacts_url: Option<String>,
    /// Artifacts queued to open in browser or desktop app.
    pub to_open_artifact: Vec<(String, String)>,
    /// Override spaces root in unit tests.
    spaces_root: Option<std::path::PathBuf>,
    /// `--resume`: the session to open at the start.
    pub resume: Option<String>,
    /// The daemon closed the connection; the next request tries to connect again.
    lost: bool,
    /// When the approval now shown appeared. Keys pressed in the moment after are for
    /// whatever the user was doing, not an answer.
    approval_shown: Option<std::time::Instant>,
}

impl App {
    pub fn new(continue_last: bool, cwd: Option<String>) -> Self {
        Self { continue_last, cwd, next_id: 1, ..Self::default() }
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
            out.push(self.request(Call::SessionsList { limit: 1 }));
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
                    Outcome::Use(name) => {
                        let request = self.request(Call::ModelUse { name });
                        self.switch = Some(request.id);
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
                        self.drawer = None;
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
                        }
                        if self.drawer.as_ref().is_some_and(|d| d.info.space == name) {
                            self.drawer = None;
                        }
                        let list = store.list_spaces().unwrap_or_default();
                        self.overlay = Overlay::Spaces(SpaceOverlay::new(list, self.space.clone()));
                        self.notice(format!("Deleted space `{name}`."));
                    }
                }
                return vec![];
            }
            Overlay::Artifacts(ov) => {
                match ov.on_key(key) {
                    ArtifactOutcome::Stay => {}
                    ArtifactOutcome::Close => self.overlay = Overlay::None,
                    ArtifactOutcome::Preview { space, name } => {
                        let store = self.spaces_store();
                        match ArtifactDrawer::load(&store, &space, &name, None) {
                            Ok(drawer) => {
                                self.last_artifact = Some((space, name));
                                self.drawer = Some(drawer);
                                self.overlay = Overlay::None;
                            }
                            Err(e) => {
                                self.overlay = Overlay::None;
                                self.entries.push(Entry::Error(format!("{e:#}")));
                            }
                        }
                    }
                    ArtifactOutcome::OpenExternal { space, name } => {
                        self.to_open_artifact.push((space, name));
                        self.overlay = Overlay::None;
                    }
                    ArtifactOutcome::Delete { space, name } => {
                        let store = self.spaces_store();
                        let _ = store.remove_artifact(&space, &name);
                        if self.drawer.as_ref().is_some_and(|d| d.info.space == space && d.info.name == name) {
                            self.drawer = None;
                        }
                        self.open_artifacts_overlay();
                        self.notice(format!("Removed artifact `{space}/{name}`."));
                    }
                }
                return vec![];
            }
            Overlay::None => {}
        }
        // Only with an empty input, and not in the instant it appears: a letter typed ahead
        // must never answer an approval.
        let settled = self.approval_shown.is_none_or(|shown| shown.elapsed() >= APPROVAL_GRACE);
        if let Some(approval) = self.approvals.front().filter(|_| self.input.is_empty() && settled) {
            let decision = match key.code {
                KeyCode::Char('y' | 'Y') => Some(Decision::Allow),
                KeyCode::Char('s' | 'S') => Some(Decision::AllowSession),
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
            KeyCode::Char('a') if ctrl => self.toggle_artifact_drawer(),
            KeyCode::Char('o') if ctrl => {
                if let Some(ref drawer) = self.drawer {
                    self.to_open_artifact.push((drawer.info.space.clone(), drawer.info.name.clone()));
                } else if let Some((ref sp, ref name)) = self.last_artifact {
                    self.to_open_artifact.push((sp.clone(), name.clone()));
                } else if let Some(first) = self.sidebar_artifacts.first() {
                    self.to_open_artifact.push((first.space.clone(), first.name.clone()));
                }
            }
            KeyCode::Char(']') if ctrl => self.cycle_sidebar_artifact(1),
            KeyCode::Up if alt => self.cycle_sidebar_artifact(-1),
            KeyCode::Down if alt => self.cycle_sidebar_artifact(1),
            KeyCode::Char('d') if alt => {
                if let Some(ref mut drawer) = self.drawer {
                    drawer.toggle_diff();
                }
            }
            KeyCode::Left if alt => {
                let store = self.spaces_store();
                if let Some(ref mut drawer) = self.drawer {
                    drawer.step_version(&store, -1);
                }
            }
            KeyCode::Right if alt => {
                let store = self.spaces_store();
                if let Some(ref mut drawer) = self.drawer {
                    drawer.step_version(&store, 1);
                }
            }
            KeyCode::Esc => return self.cancel_turn(),
            KeyCode::Enter => return self.submit(),
            KeyCode::Tab => self.complete(),
            KeyCode::Backspace => {
                self.input.pop();
            }
            KeyCode::PageUp => self.scroll += SCROLL_STEP,
            KeyCode::PageDown => self.scroll = self.scroll.saturating_sub(SCROLL_STEP),
            KeyCode::Char('u') if ctrl => self.input.clear(),
            // While an approval waits, the keyboard answers it; do not type into the box.
            KeyCode::Char(c) if !ctrl && !alt && self.approvals.is_empty() => {
                self.input.push(c);
            }
            _ => {}
        }
        vec![]
    }

    /// Pasted text goes in as typed; line breaks become spaces so a paste never submits.
    pub fn on_paste(&mut self, text: &str) {
        if matches!(self.overlay, Overlay::None) && self.approvals.is_empty() {
            self.input.extend(text.chars().map(|c| if c == '\n' || c == '\r' { ' ' } else { c }));
        }
    }

    fn cancel_turn(&mut self) -> Vec<Request> {
        match (&self.turn, &self.session) {
            (Some(_), Some(session)) => {
                let session = session.clone();
                vec![self.request(Call::Cancel { session })]
            }
            _ => vec![],
        }
    }

    fn submit(&mut self) -> Vec<Request> {
        let text = self.input.trim().to_string();
        if text.is_empty() {
            return vec![];
        }
        if let Some(command) = text.strip_prefix('/') {
            let name = command.split_whitespace().next().unwrap_or_default();
            let known = COMMANDS.iter().any(|(n, _, _)| *n == name) || matches!(name, "models" | "q" | "exit");
            if known {
                self.input.clear();
                return self.slash(command.trim());
            }
            // "/etc/hosts, what is this?" is a question, not a command.
            if !name.contains('/') && !name.contains('.') {
                self.notice(format!("Unknown command /{name}. See /help."));
                return vec![];
            }
        }
        if self.busy() {
            // Keep what was typed; it can be sent when the turn ends.
            return vec![];
        }
        self.input.clear();
        self.scroll = 0;
        self.streamed = false;
        self.entries.push(Entry::User(text.clone()));
        let request = self.request(Call::Prompt(PromptParams {
            session: self.session.clone(),
            text,
            cwd: self.cwd.clone(),
            space: self.space.clone(),
            unattended: None,
            asking: None,
        }));
        self.turn = Some(request.id);
        vec![request]
    }

    /// The slash commands that start with what is typed so far, for the hint line.
    pub fn completions(&self) -> Vec<&'static str> {
        let Some(typed) = self.input.strip_prefix('/') else { return vec![] };
        if typed.contains(' ') {
            return vec![];
        }
        COMMANDS.iter().map(|(name, _, _)| *name).filter(|name| name.starts_with(typed)).collect()
    }

    /// Tab: finish the command being typed when only one fits.
    fn complete(&mut self) {
        let fitting = self.completions();
        // `/skill` is complete as it is, although `/skills` also starts with it.
        let typed = self.input.trim_start_matches('/').to_string();
        if let Some(only) = fitting.iter().find(|c| **c == typed).or(if fitting.len() == 1 { fitting.first() } else { None }) {
            self.input = format!("/{only} ");
        }
    }

    /// The loop ran an `omakai` command for a slash command: show what it printed.
    pub fn on_command_output(&mut self, output: String) {
        let output = output.trim_end();
        self.entries.push(Entry::Output(if output.is_empty() { "Done.".to_string() } else { output.to_string() }));
        self.scroll = 0;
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
            // `/model` alone opens the picker; with words after it, it is the command.
            ("model" | "models", _) if !args.is_empty() => {
                self.run_cli(command, cli(&["model"]));
                return vec![];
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
            "model" | "models" => vec![self.request(Call::ModelList)],
            "sessions" => vec![self.request(Call::SessionsList { limit: 20 })],
            "space" | "spaces" => {
                if let Some(arg) = args.first().map(String::as_str) {
                    match arg {
                        "off" | "none" | "clear" => {
                            self.space = None;
                            self.sidebar_artifacts.clear();
                            self.drawer = None;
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
            "quit" | "q" | "exit" => {
                self.quit = true;
                self.cancel_turn()
            }
            "new" if self.busy() => {
                self.notice("A turn is still running. Press Esc to stop it, then /new.");
                vec![]
            }
            "new" => {
                self.session = None;
                self.entries.clear();
                self.approvals.clear();
                self.cache = None;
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
        if let Some(first) = self.sidebar_artifacts.first()
            && let Ok(drawer) = ArtifactDrawer::load(&store, &first.space, &first.name, None)
        {
            self.last_artifact = Some((first.space.clone(), first.name.clone()));
            self.drawer = Some(drawer);
        }
    }

    fn cycle_sidebar_artifact(&mut self, delta: isize) {
        let store = self.spaces_store();
        if let Some(ref sp) = self.space {
            self.sidebar_artifacts = store.list_artifacts(sp).unwrap_or_default();
        }
        if self.sidebar_artifacts.len() <= 1 {
            return;
        }
        let cur_idx = self
            .drawer
            .as_ref()
            .and_then(|d| self.sidebar_artifacts.iter().position(|a| a.name == d.info.name && a.space == d.info.space))
            .unwrap_or(0);
        let n = self.sidebar_artifacts.len() as isize;
        let next_idx = ((cur_idx as isize + delta).rem_euclid(n)) as usize;
        let next = &self.sidebar_artifacts[next_idx];
        if let Ok(drawer) = ArtifactDrawer::load(&store, &next.space, &next.name, None) {
            self.last_artifact = Some((next.space.clone(), next.name.clone()));
            self.drawer = Some(drawer);
        }
    }

    fn toggle_artifact_drawer(&mut self) {
        if self.drawer.is_some() {
            self.drawer = None;
            return;
        }
        let store = self.spaces_store();
        if let Some(ref sp) = self.space {
            self.sidebar_artifacts = store.list_artifacts(sp).unwrap_or_default();
        }
        if let Some((ref sp, ref name)) = self.last_artifact
            && let Ok(drawer) = ArtifactDrawer::load(&store, sp, name, None)
        {
            self.drawer = Some(drawer);
            return;
        }
        let candidate = match &self.space {
            Some(sp) => store.list_artifacts(sp).ok().and_then(|mut v| (!v.is_empty()).then(|| v.remove(0))),
            None => store
                .list_spaces()
                .ok()
                .into_iter()
                .flatten()
                .flat_map(|s| store.list_artifacts(&s.name).unwrap_or_default())
                .next(),
        };
        if let Some(art) = candidate
            && let Ok(drawer) = ArtifactDrawer::load(&store, &art.space, &art.name, None)
        {
            self.last_artifact = Some((art.space, art.name));
            self.drawer = Some(drawer);
        } else {
            self.notice("No artifacts yet. Ask Omakai to create one, or open /artifacts.");
        }
    }

    // ---- frames ----

    pub fn on_frame(&mut self, frame: Frame) -> Vec<Request> {
        match frame {
            Frame::Event { event, .. } => self.on_event(event),
            Frame::Result { id, result } => return self.on_reply(id, result),
            Frame::Error { id, error } => {
                if self.switch == Some(id) {
                    self.switch = None;
                    if let Overlay::Models(picker) = &mut self.overlay {
                        picker.on_error(error.message);
                        return vec![];
                    }
                }
                if self.turn == Some(id) {
                    self.end_turn();
                }
                self.entries.push(Entry::Error(error.message));
            }
        }
        vec![]
    }

    /// The daemon closed the connection.
    pub fn on_disconnect(&mut self) {
        self.end_turn();
        self.state = None;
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
        self.approvals.clear();
        for entry in &mut self.entries {
            if let Entry::Tool { done: done @ None, .. } = entry {
                *done = Some(false);
            }
        }
    }

    fn on_status(&mut self, status: Status) {
        self.state = Some(status.state);
        self.model = status.model;
        self.yolo = status.yolo;
        self.keep = status.keep;
        self.asleep = status.asleep;
        if status.artifacts_url.is_some() {
            self.artifacts_url = status.artifacts_url;
        }
    }

    fn on_event(&mut self, event: Event) {
        match event {
            Event::Session { session } => self.session = Some(session),
            Event::TextDelta { text } => {
                self.streamed = true;
                match self.entries.last_mut() {
                    Some(Entry::Assistant(existing)) => existing.push_str(&text),
                    _ => self.entries.push(Entry::Assistant(text)),
                }
            }
            // Reasoning is not shown; the status line says "thinking".
            Event::ReasoningDelta { .. } => {}
            Event::ToolStarted { call_id, tool, summary } => {
                self.entries.push(Entry::Tool { call_id, tool, summary, done: None, preview: String::new() });
            }
            Event::ToolFinished { call_id, ok, preview } => {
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
            Event::Metrics { metrics } => self.cache = Some((metrics.cached_tokens, metrics.prompt_tokens)),
            Event::Progress { stage, message } => match &mut self.overlay {
                Overlay::Models(picker) => picker.on_progress(&stage, &message),
                _ => self.notice(format!("{stage}: {message}")),
            },
            Event::AuthUrl { url } => self.notice(format!("Open to sign in: {url}")),
            Event::ArtifactUpdated { artifact } => {
                let store = self.spaces_store();
                self.sidebar_artifacts = store.list_artifacts(&artifact.space).unwrap_or_default();
                self.last_artifact = Some((artifact.space.clone(), artifact.name.clone()));
                if let Ok(drawer) = ArtifactDrawer::load(&store, &artifact.space, &artifact.name, None) {
                    self.drawer = Some(drawer);
                }
                self.entries.push(Entry::Artifact(artifact));
            }
            Event::Status { status } => self.on_status(status),
        }
    }

    fn on_reply(&mut self, id: u64, reply: Reply) -> Vec<Request> {
        match reply {
            Reply::Status { status } => self.on_status(status),
            Reply::Turn { session, text, stopped } => {
                if self.turn != Some(id) {
                    return vec![];
                }
                if !self.streamed && !text.is_empty() {
                    self.entries.push(Entry::Assistant(text));
                }
                self.end_turn();
                self.session = Some(session);
                match stopped {
                    StopReason::Done => {}
                    StopReason::Cancelled => self.notice("Stopped."),
                    StopReason::StepLimit => self.notice("Stopped at the step limit. Send a message to continue."),
                }
            }
            Reply::Models { models } => match &mut self.overlay {
                Overlay::Models(picker) => picker.set_recipes(models),
                _ => self.overlay = Overlay::Models(Picker::new(models)),
            },
            Reply::Model { model } => {
                self.switch = None;
                if matches!(self.overlay, Overlay::Models(_)) {
                    self.overlay = Overlay::None;
                }
                self.notice(format!("Now using {}.", render::model(&model)));
                self.model = Some(model);
                self.cache = None;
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
                self.approvals.clear();
                self.cache = None;
                self.scroll = 0;
            }
            Reply::Skills { skills } => self.skills = Some(skills.len()),
            // The chat shows channels through `/channel`, which prints the CLI's own list.
            Reply::Channels { .. } => {}
            Reply::McpServers { servers } => self.mcp = Some((servers.iter().filter(|s| s.state == "connected").count(), servers.len())),
            Reply::Ok => {}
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
                Entry::Tool { tool, summary, done, preview, .. } => {
                    // The summary usually starts with the tool's name already.
                    let what = if summary.starts_with(tool.as_str()) { summary.clone() } else { format!("{tool} {summary}") };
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
                        "◆ Artifact: {}/{}.{} (v{}) — {}  [Ctrl+O open · Ctrl+A sidebar]",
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
            (None, Some(name), _) => format!("{name} · asleep, loads when you ask"),
            (None, None, None) => "not connected to the daemon".into(),
            (None, None, _) => "no model · choose one with /model".into(),
        };
        let mut second = vec![
            if self.yolo { "approvals: yolo, nothing is asked".to_string() } else { "approvals: asks first".to_string() },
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
        second.push(match &self.session {
            Some(id) => format!("session {id}"),
            None => "new session".to_string(),
        });
        [format!("Omakai · {model}"), second.join(" · ")]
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
                (true, _) if !self.approvals.is_empty() => render::state(State::WaitingApproval),
                (true, _) => render::state(State::Thinking),
                // Another client's turn may be running; this chat itself is idle.
                (false, Some(_)) => render::state(State::Idle),
            }
            .to_string(),
        );
        if let Some(ref sp) = self.space {
            parts.push(format!("◆ {sp}"));
        }
        if let Some((cached, prompt)) = self.cache {
            parts.push(format!("cache {cached}/{prompt}"));
        }
        if self.scroll > 0 {
            parts.push("scrolled · PgDn".into());
        }
        let fitting = self.completions();
        parts.push(if self.busy() {
            "Esc stops".into()
        } else if !fitting.is_empty() {
            format!("{}{}", fitting.iter().map(|c| format!("/{c}")).collect::<Vec<_>>().join("  "), if fitting.len() == 1 { "  (Tab)" } else { "" })
        } else {
            HELP.into()
        });
        parts.join(" · ")
    }

    /// The inline approval prompt, when one is waiting.
    pub fn approval_prompt(&self) -> Option<(String, String)> {
        let approval = self.approvals.front()?;
        let more = match self.approvals.len() - 1 {
            0 => String::new(),
            n => format!("  (+{n} more)"),
        };
        let keys = if self.input.is_empty() {
            format!("[y]es  [s]ession  [n]o{more}")
        } else {
            format!("Clear what you typed (Ctrl+U), then: [y]es  [s]ession  [n]o{more}")
        };
        Some((format!("Allow {}?  {}", approval.summary, approval.reason), keys))
    }
}

fn from_transcript(entry: TranscriptEntry) -> Entry {
    match entry.role.as_str() {
        "user" => Entry::User(entry.text),
        "tool" => Entry::Tool {
            call_id: String::new(),
            tool: entry.tool.unwrap_or_else(|| "tool".into()),
            summary: render::first_line(&entry.text).to_string(),
            done: Some(true),
            preview: String::new(),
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
            busy_sessions: vec![],
            keep: Default::default(),
            yolo: false,
            asleep: None,
            artifacts_url: None,
        }
    }

    fn approval(id: &str) -> Approval {
        Approval { id: id.into(), session: "s1".into(), tool: "shell".into(), summary: "shell rm x".into(), reason: "deletes a file".into(), always_ask: false }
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
        app.on_frame(Frame::Result { id: 1, result: Reply::Status { status: Status { yolo: true, ..status(State::Idle) } } });
        assert_eq!(app.status_line(), format!("fast · idle · {HELP}"));
        app.on_frame(Frame::Result { id: 4, result: Reply::Skills { skills: vec![] } });
        assert_eq!(app.header(), ["Omakai · fast · 32k context · local".to_string(), "approvals: yolo, nothing is asked · model: sleeps while unused · 0 skills · new session".to_string()]);
    }

    #[test]
    fn enter_sends_a_prompt_with_session_and_cwd() {
        let mut app = App::new(false, Some("/home/me".into()));
        let sent = type_text(&mut app, "  hello  ");
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].call, Call::Prompt(PromptParams { session: None, text: "hello".into(), cwd: Some("/home/me".into()), space: None, unattended: None, asking: None }));
        assert!(app.busy());
        assert_eq!(app.input, "");
        assert_eq!(app.entries, [Entry::User("hello".into())]);
        // An empty line sends nothing.
        let mut idle = App::new(false, None);
        assert!(idle.on_key(key(KeyCode::Enter)).is_empty());
        assert!(!idle.busy());
    }

    #[test]
    fn a_turn_streams_into_one_assistant_entry_and_tools_collapse() {
        let (mut app, id) = running();
        event(&mut app, id, Event::ReasoningDelta { text: "secret thoughts".into() });
        event(&mut app, id, Event::ToolStarted { call_id: "c1".into(), tool: "omarchy".into(), summary: "omarchy theme set nord".into() });
        assert_eq!(texts(&app, 60), ["> set the theme", "", "… omarchy theme set nord"]);
        event(&mut app, id, Event::ToolFinished { call_id: "c1".into(), ok: true, preview: "many\nlines".into() });
        event(&mut app, id, Event::ToolStarted { call_id: "c2".into(), tool: "shell".into(), summary: "ls /nope".into() });
        event(&mut app, id, Event::ToolFinished { call_id: "c2".into(), ok: false, preview: "No such file\nexit 1".into() });
        event(&mut app, id, Event::TextDelta { text: "The theme ".into() });
        event(&mut app, id, Event::TextDelta { text: "is nord.".into() });
        app.on_frame(Frame::Result { id, result: Reply::Turn { session: "s1".into(), text: "The theme is nord.".into(), stopped: StopReason::Done } });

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
        app.on_frame(Frame::Result { id, result: Reply::Turn { session: "s1".into(), text: "ok".into(), stopped: StopReason::Done } });
        // Nothing was streamed, so the reply's text is shown.
        assert_eq!(app.entries.last(), Some(&Entry::Assistant("ok".into())));
        let sent = type_text(&mut app, "again");
        let Call::Prompt(p) = &sent[0].call else { panic!() };
        assert_eq!(p.session.as_deref(), Some("s1"));
    }

    #[test]
    fn enter_while_busy_keeps_the_text() {
        let (mut app, _) = running();
        assert!(type_text(&mut app, "next thing").is_empty());
        assert_eq!(app.input, "next thing");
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
        app.on_frame(Frame::Result { id, result: Reply::Turn { session: "s1".into(), text: String::new(), stopped: StopReason::Cancelled } });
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
        event(&mut app, id, Event::ToolStarted { call_id: "c1".into(), tool: "shell".into(), summary: "sleep 9".into() });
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
        app.on_frame(Frame::Result { id, result: Reply::Turn { session: "s1".into(), text: String::new(), stopped: StopReason::StepLimit } });
        let Some(Entry::Notice(text)) = app.entries.last() else { panic!() };
        assert!(text.contains("step limit"));
    }

    #[test]
    fn metrics_and_status_events_feed_the_status_line() {
        let (mut app, id) = running();
        event(&mut app, id, Event::Metrics { metrics: TurnMetrics { prompt_tokens: 3200, cached_tokens: 3100, ..Default::default() } });
        assert_eq!(app.status_line(), "fast · thinking · cache 3100/3200 · Esc stops");
        event(&mut app, 2, Event::Status { status: Status { model: None, ..status(State::ModelDown) } });
        assert!(app.status_line().starts_with("no model · model not running"));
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
        assert_eq!(sent[0].call, Call::ModelUse { name: "long".into() });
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
    fn slash_new_starts_over_but_not_during_a_turn() {
        let (mut app, id) = running();
        type_text(&mut app, "/new");
        assert_eq!(app.session.as_deref(), Some("s1"));
        app.on_frame(Frame::Result { id, result: Reply::Turn { session: "s1".into(), text: "ok".into(), stopped: StopReason::Done } });
        type_text(&mut app, "/new");
        assert_eq!(app.session, None);
        assert_eq!(app.entries, [Entry::Notice("New session.".into())]);
        let sent = type_text(&mut app, "hi");
        let Call::Prompt(p) = &sent[0].call else { panic!() };
        assert_eq!(p.session, None);
    }

    fn sessions() -> Vec<SessionInfo> {
        vec![
            SessionInfo { id: "s2".into(), title: "Newest".into(), updated_at: 2, turns: 1, space: None },
            SessionInfo { id: "s1".into(), title: "Older".into(), updated_at: 1, turns: 4, space: None },
        ]
    }

    fn transcript(id: &str) -> Reply {
        Reply::Transcript {
            session: SessionInfo { id: id.into(), title: "t".into(), updated_at: 1, turns: 1, space: None },
            entries: vec![
                TranscriptEntry { role: "user".into(), text: "theme?".into(), tool: None },
                TranscriptEntry { role: "tool".into(), text: "omarchy theme current\nnord".into(), tool: Some("omarchy".into()) },
                TranscriptEntry { role: "assistant".into(), text: "nord".into(), tool: None },
            ],
        }
    }

    #[test]
    fn slash_sessions_lists_and_loads_one() {
        let mut app = App::new(false, None);
        let sent = type_text(&mut app, "/sessions");
        assert_eq!(sent[0].call, Call::SessionsList { limit: 20 });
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
    fn continue_loads_the_newest_session_without_a_list() {
        let mut app = App::new(true, None);
        let start = app.start();
        assert_eq!(start[2].call, Call::SessionsList { limit: 1 });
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
        app.entries.push(Entry::Tool { call_id: "c".into(), tool: "shell".into(), summary: "a very long command line".into(), done: Some(true), preview: String::new() });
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
        assert!(type_text(&mut app, "/yolo on").is_empty());
        assert!(type_text(&mut app, "/keep always").is_empty());
        assert!(type_text(&mut app, "/triggers").is_empty());
        assert!(type_text(&mut app, "/model use fast").is_empty());
        let argv = |words: &[&str]| words.iter().map(|w| w.to_string()).collect::<Vec<_>>();
        assert_eq!(app.to_run, [argv(&["yolo", "on"]), argv(&["model", "keep", "always"]), argv(&["trigger", "list"]), argv(&["model", "use", "fast"])]);
        assert_eq!(app.entries.first(), Some(&Entry::User("/yolo on".into())));
        app.on_command_output("Yolo is on.\n".into());
        assert_eq!(app.entries.last(), Some(&Entry::Output("Yolo is on.".into())));
        // Unknown ones run nothing.
        let before = app.to_run.len();
        type_text(&mut app, "/rm -rf");
        assert_eq!(app.to_run.len(), before);
        assert!(matches!(app.entries.last(), Some(Entry::Notice(text)) if text.contains("/help")));
    }

    #[test]
    fn typing_a_slash_shows_what_fits_and_tab_finishes_it() {
        let mut app = App::new(false, None);
        app.input = "/tr".into();
        assert_eq!(app.completions(), ["trigger", "triggers"]);
        assert!(app.status_line().contains("/trigger  /triggers"), "{}", app.status_line());
        app.input = "/yo".into();
        assert!(app.status_line().contains("/yolo  (Tab)"), "{}", app.status_line());
        app.on_key(key(KeyCode::Tab));
        assert_eq!(app.input, "/yolo ");
        assert!(app.completions().is_empty());
        app.input.clear();
        type_text(&mut app, "/help");
        assert!(matches!(app.entries.last(), Some(Entry::Output(text)) if text.contains("/doctor") && text.contains("/keep")));
    }

    #[test]
    fn a_letter_typed_ahead_never_answers_an_approval() {
        let mut app = App::new(false, None);
        app.input = "ye".into();
        let approval = Approval { id: "a".into(), session: "s".into(), tool: "shell".into(), summary: "rm x".into(), reason: "deletes".into(), always_ask: false };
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

        // `/space` opens the Space switcher overlay and Enter selects `japan-trip`, auto-opening the sidebar.
        assert!(type_text(&mut app, "/space").is_empty());
        assert!(matches!(app.overlay, Overlay::Spaces(_)));
        assert!(app.on_key(key(KeyCode::Enter)).is_empty());
        assert_eq!(app.overlay, Overlay::None);
        assert_eq!(app.space.as_deref(), Some("japan-trip"));
        assert!(app.header()[1].contains("◆ space: japan-trip"));
        assert!(app.drawer.is_some(), "selecting a Space with artifacts opens the sidebar");

        // Sending a prompt attaches `space: Some("japan-trip")`.
        let sent = type_text(&mut app, "update itinerary");
        assert!(matches!(&sent[0].call, Call::Prompt(p) if p.space.as_deref() == Some("japan-trip")));

        // `Event::ArtifactUpdated` adds an inline Artifact card and keeps the sidebar synced to v2.
        event(&mut app, sent[0].id, Event::ArtifactUpdated { artifact: w2.info.clone() });
        assert!(matches!(app.entries.last(), Some(Entry::Artifact(a)) if a.name == "itinerary" && a.version == 2));
        let drawer = app.drawer.as_ref().expect("drawer should stay open on update");
        assert_eq!(drawer.info.version, 2);
        assert!(!drawer.diff_mode);

        // Alt+D toggles diff; Alt+Left steps back to v1; Ctrl+O queues open; Ctrl+A hides then reopens.
        app.on_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::ALT));
        assert!(app.drawer.as_ref().unwrap().diff_mode);
        assert!(app.drawer.as_ref().unwrap().display_text().contains("+ Kyoto"));

        app.on_key(KeyEvent::new(KeyCode::Left, KeyModifiers::ALT));
        assert_eq!(app.drawer.as_ref().unwrap().info.version, 1);

        app.on_key(KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL));
        assert_eq!(app.to_open_artifact, vec![("japan-trip".to_string(), "itinerary".to_string())]);

        app.on_key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL));
        assert!(app.drawer.is_none());
        app.on_key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL));
        assert!(app.drawer.is_some());
    }
}
