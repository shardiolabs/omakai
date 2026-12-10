//! The interactive `/mcp` / `/connectors` modal state: two tabs (Configured servers and
//! curated Catalog presets), keyboard actions, confirmation before a server is removed or a
//! preset is added, and inline status.
//! Drawing lives in `draw.rs`.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use omakai_mcp::{Auth, Preset, PresetOptions};
use omakai_proto::{McpAddParams, McpServerInfo};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum McpTab {
    #[default]
    Configured,
    Catalog,
}

#[derive(Debug, Clone, PartialEq)]
pub enum McpOutcome {
    Stay,
    Close,
    /// Toggle a configured server's enabled state.
    SetEnabled { name: String, enabled: bool },
    /// Connect an enabled server again.
    Reconnect(String),
    /// Start OAuth login for a remote HTTP server.
    Login(String),
    /// Remove a configured server (already confirmed by the user).
    Remove(String),
    /// Add a preset (already confirmed by the user, who was shown what it runs).
    AddPreset(McpAddParams),
    /// Close the modal and put a command in the input, for the user to finish (a directory).
    Prefill(String),
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct McpModal {
    pub tab: McpTab,
    pub servers: Vec<McpServerInfo>,
    pub selected_server: usize,
    pub selected_preset: usize,
    /// Server awaiting remove confirmation (`d` pressed).
    pub confirm_remove: Option<String>,
    /// Preset awaiting add confirmation (`Enter` pressed): exactly what `y` will send.
    pub confirm_add: Option<McpAddParams>,
    /// Set while a daemon request triggered from the modal is in flight.
    pub busy: Option<String>,
    /// Plain informational message (e.g. next-step hint after adding a preset or auth URL).
    pub message: Option<String>,
    /// Error returned by the last modal action.
    pub error: Option<String>,
    /// Server name and hint to display once a pending `AddPreset` finishes.
    pending_added: Option<(String, String)>,
}

impl McpModal {
    pub fn new(servers: Vec<McpServerInfo>) -> Self {
        let mut modal = Self::default();
        modal.set_servers(servers);
        modal
    }

    pub fn presets(&self) -> &'static [Preset] {
        omakai_mcp::catalog()
    }

    /// Replace the server list, selecting a newly added server or preserving selection by name.
    pub fn set_servers(&mut self, servers: Vec<McpServerInfo>) {
        let pending = self.pending_added.take();
        let wanted = pending
            .as_ref()
            .map(|(name, _)| name.clone())
            .or_else(|| self.servers.get(self.selected_server).map(|s| s.name.clone()));
        self.servers = servers;
        self.selected_server = wanted
            .and_then(|name| self.servers.iter().position(|s| s.name == name))
            .unwrap_or_else(|| self.selected_server.min(self.servers.len().saturating_sub(1)));
        self.busy = None;
        self.confirm_remove = None;
        self.confirm_add = None;
        // What was said about the action that just finished (a sign-in address) is over.
        self.message = None;
        if let Some((_, hint)) = pending {
            self.tab = McpTab::Configured;
            self.message = Some(hint);
            self.error = None;
        }
    }

    pub fn selected_server(&self) -> Option<&McpServerInfo> {
        self.servers.get(self.selected_server)
    }

    pub fn selected_preset(&self) -> Option<&'static Preset> {
        self.presets().get(self.selected_preset)
    }

    pub fn on_auth_url(&mut self, url: &str) {
        self.message = Some(format!("Open in browser to sign in: {url}"));
        self.error = None;
    }

    /// The server a preset is already configured as: the one with its name, else one that
    /// runs the same thing under another name.
    pub fn configured_as(&self, preset: &Preset) -> Option<&str> {
        let same_target = |s: &&McpServerInfo| {
            s.target == preset.target || s.target.strip_prefix(preset.target).is_some_and(|rest| rest.starts_with(' '))
        };
        let found = self.servers.iter().find(|s| s.name == preset.id).or_else(|| self.servers.iter().find(same_target));
        found.map(|s| s.name.as_str())
    }

    /// The catalog rows, with a mark on the presets that are already configured.
    pub fn catalog_rows(&self) -> Vec<String> {
        crate::render::mcp_catalog_rows_marked(self.presets(), |preset| {
            self.configured_as(preset).map(|name| if name == preset.id { "added".to_string() } else { format!("added as {name}") })
        })
    }

    pub fn on_error(&mut self, message: String) {
        self.busy = None;
        self.confirm_remove = None;
        self.confirm_add = None;
        self.pending_added = None;
        self.message = None;
        self.error = Some(message);
    }

    fn step(&mut self, forward: bool) {
        let (len, cursor) = match self.tab {
            McpTab::Configured => (self.servers.len(), &mut self.selected_server),
            McpTab::Catalog => (self.presets().len(), &mut self.selected_preset),
        };
        if len == 0 {
            *cursor = 0;
            return;
        }
        *cursor = if forward { (*cursor + 1) % len } else { (*cursor + len - 1) % len };
    }

    pub fn on_key(&mut self, key: KeyEvent) -> McpOutcome {
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            return McpOutcome::Close;
        }
        if let Some(name) = self.confirm_remove.clone() {
            match key.code {
                KeyCode::Char('y' | 'Y') | KeyCode::Enter => {
                    self.confirm_remove = None;
                    self.busy = Some(format!("Removing {name}…"));
                    self.error = None;
                    self.message = None;
                    return McpOutcome::Remove(name);
                }
                KeyCode::Char('n' | 'N') | KeyCode::Esc => {
                    self.confirm_remove = None;
                }
                _ => {}
            }
            return McpOutcome::Stay;
        }
        if let Some(params) = self.confirm_add.clone() {
            // Only `y`: Enter opened this question, so a second Enter must not answer it.
            match key.code {
                KeyCode::Char('y' | 'Y') => {
                    self.confirm_add = None;
                    let Some(preset) = self.selected_preset() else { return McpOutcome::Stay };
                    let name = params.name.clone();
                    self.busy = Some(format!("Adding {name}…"));
                    let hint = preset.added_hint(&name).unwrap_or_default();
                    self.pending_added = Some((name.clone(), format!("Added {name}. {hint}").trim_end().to_string()));
                    return McpOutcome::AddPreset(params);
                }
                KeyCode::Char('n' | 'N') | KeyCode::Esc => {
                    self.confirm_add = None;
                }
                _ => {}
            }
            return McpOutcome::Stay;
        }
        if matches!(key.code, KeyCode::Esc | KeyCode::Char('q')) {
            return McpOutcome::Close;
        }
        if self.busy.is_some() {
            return McpOutcome::Stay;
        }
        match key.code {
            KeyCode::Tab | KeyCode::BackTab | KeyCode::Left | KeyCode::Right => {
                self.tab = match self.tab {
                    McpTab::Configured => McpTab::Catalog,
                    McpTab::Catalog => McpTab::Configured,
                };
                self.error = None;
                self.message = None;
            }
            KeyCode::Up | KeyCode::Char('k') => self.step(false),
            KeyCode::Down | KeyCode::Char('j') => self.step(true),
            KeyCode::Char(' ' | 'e') if self.tab == McpTab::Configured => {
                if let Some(server) = self.selected_server() {
                    let name = server.name.clone();
                    let enabled = !server.enabled;
                    self.busy = Some(format!("{} {name}…", if enabled { "Enabling" } else { "Disabling" }));
                    self.error = None;
                    self.message = None;
                    return McpOutcome::SetEnabled { name, enabled };
                }
            }
            KeyCode::Char('r') if self.tab == McpTab::Configured => {
                // Only the selected server: reloading everything would also read the skills
                // again and restart the channels, which nobody asked for here.
                if let Some(server) = self.selected_server() {
                    let (name, enabled) = (server.name.clone(), server.enabled);
                    self.error = None;
                    if !enabled {
                        self.message = Some(format!("`{name}` is disabled. Enable it with Space; that also connects it."));
                    } else {
                        self.busy = Some(format!("Reconnecting {name}…"));
                        self.message = None;
                        return McpOutcome::Reconnect(name);
                    }
                }
            }
            KeyCode::Char('l') if self.tab == McpTab::Configured => {
                if let Some(server) = self.selected_server() {
                    let name = server.name.clone();
                    if server.transport != "http" {
                        self.error = None;
                        self.message = Some(format!(
                            "`{name}` is a local stdio server; login only applies to remote HTTP servers."
                        ));
                    } else if !server.enabled {
                        self.error = None;
                        self.message = Some(format!("Enable `{name}` first (Space/e), then press l to log in."));
                    } else {
                        self.busy = Some(format!("Waiting for browser login for {name}…"));
                        self.error = None;
                        self.message = None;
                        return McpOutcome::Login(name);
                    }
                }
            }
            KeyCode::Char('d') if self.tab == McpTab::Configured => {
                if let Some(server) = self.selected_server() {
                    self.confirm_remove = Some(server.name.clone());
                    self.error = None;
                    self.message = None;
                }
            }
            KeyCode::Enter if self.tab == McpTab::Catalog => {
                if let Some(preset) = self.selected_preset() {
                    self.error = None;
                    self.message = None;
                    // A key is never typed into the chat, where it would stay on screen: the
                    // user is given the command to run in a terminal instead.
                    if let Auth::Env(_) = preset.auth {
                        self.message = Some(format!("Needs a key. In a terminal, run: {}", preset.add_command(None)));
                        return McpOutcome::Stay;
                    }
                    if preset.needs_input() {
                        return McpOutcome::Prefill(format!("/mcp add --preset {} ", preset.id));
                    }
                    // Said here, briefly: the daemon's refusal of a taken name comes later
                    // and is longer than the footer.
                    if self.servers.iter().any(|s| s.name == preset.id) {
                        self.message =
                            Some(format!("`{0}` is already added. For a second one: /mcp add --preset {0} --name <other>", preset.id));
                        return McpOutcome::Stay;
                    }
                    // Nothing is sent yet: adding a local preset downloads and runs a program,
                    // so the footer asks first, with the whole command in it.
                    match preset.build_params(PresetOptions::default()) {
                        Ok(params) => self.confirm_add = Some(params),
                        Err(e) => self.error = Some(format!("{e:#}")),
                    }
                }
            }
            _ => {}
        }
        McpOutcome::Stay
    }

    /// Context line above the footer: selected server target/detail or selected preset hint.
    pub fn detail_line(&self) -> String {
        match self.tab {
            McpTab::Configured => match self.selected_server() {
                Some(s) => {
                    let target = crate::render::mcp_target_shown(&s.target);
                    match &s.detail {
                        Some(detail) => format!("{target}: {}", crate::render::first_line(detail)),
                        None => target,
                    }
                }
                None => "No MCP servers configured. Press Tab to browse the catalog.".into(),
            },
            McpTab::Catalog => match self.selected_preset() {
                // What it runs comes first and whole, so it is read before Enter is pressed.
                Some(p) => {
                    let (does, needs) = if p.needs.is_empty() {
                        (format!("Connects to {}.", p.target), String::new())
                    } else {
                        (format!("Runs `{}` without a sandbox.", p.target), format!(" Needs {}.", p.needs))
                    };
                    let next = match (p.auth, p.argument) {
                        (Auth::Env(var), _) => format!("Needs a key ({var}). Enter shows the command to run."),
                        (Auth::OAuth, _) => "Enter asks, then adds it; then sign in with l.".to_string(),
                        (Auth::None, Some(argument)) => format!("Needs {argument}. Enter puts the command in the input to finish."),
                        (Auth::None, None) => "No sign-in or key. Enter asks, then adds it.".to_string(),
                    };
                    format!("{does}{needs} {next}")
                }
                None => String::new(),
            },
        }
    }

    /// The bottom status / keybinding line.
    pub fn footer(&self) -> String {
        if let Some(name) = &self.confirm_remove {
            return format!("Remove MCP server `{name}`? [y]es  [n]o");
        }
        if let Some(params) = &self.confirm_add {
            let does = if params.target.starts_with("https://") { "Connect to" } else { "Download and run" };
            return format!("{does} `{}`? [y]es  [n]o", params.target);
        }
        if let Some(msg) = &self.message {
            return msg.clone();
        }
        if let Some(busy) = &self.busy {
            return busy.clone();
        }
        if let Some(error) = &self.error {
            return error.clone();
        }
        match self.tab {
            McpTab::Configured => "↑↓ move · Space/e toggle · r reconnect · l login · d remove · Tab catalog · Esc close".into(),
            McpTab::Catalog => "↑↓ move · Enter add · Tab configured · Esc close".into(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn sample_servers() -> Vec<McpServerInfo> {
        vec![
            McpServerInfo {
                name: "files".into(),
                target: "npx -y files-server".into(),
                transport: "stdio".into(),
                enabled: true,
                state: "connected".into(),
                detail: None,
                tools: 4,
            },
            McpServerInfo {
                name: "linear".into(),
                target: "https://mcp.linear.app/mcp".into(),
                transport: "http".into(),
                enabled: true,
                state: "needs_login".into(),
                detail: Some("log in with: omakai mcp login linear".into()),
                tools: 0,
            },
        ]
    }

    #[test]
    fn configured_tab_navigation_toggle_reload_login_and_confirm_remove() {
        let mut m = McpModal::new(sample_servers());
        assert_eq!(m.tab, McpTab::Configured);
        assert_eq!(m.selected_server, 0);

        // Space toggles enabled -> false on `files`.
        assert_eq!(
            m.on_key(key(KeyCode::Char(' '))),
            McpOutcome::SetEnabled { name: "files".into(), enabled: false }
        );
        // While busy, other keys are ignored except Esc.
        assert_eq!(m.on_key(key(KeyCode::Down)), McpOutcome::Stay);
        m.set_servers(sample_servers());
        assert_eq!(m.busy, None);

        // Login on stdio gives a helpful hint without calling daemon.
        assert_eq!(m.on_key(key(KeyCode::Char('l'))), McpOutcome::Stay);
        assert!(m.footer().contains("local stdio"), "{}", m.footer());

        // Move to `linear` (http), trigger login.
        m.on_key(key(KeyCode::Char('j')));
        assert_eq!(m.selected_server, 1);
        assert_eq!(m.on_key(key(KeyCode::Char('l'))), McpOutcome::Login("linear".into()));
        m.on_auth_url("https://auth.example/login");
        assert!(m.footer().contains("https://auth.example/login"), "{}", m.footer());
        // Signed in: the address to open is not left on screen.
        m.set_servers(sample_servers());
        assert_eq!(m.message, None);
        assert!(!m.footer().contains("auth.example"), "{}", m.footer());

        // Reload reconnects the selected enabled server.
        assert_eq!(m.on_key(key(KeyCode::Char('r'))), McpOutcome::Reconnect("linear".into()));
        m.set_servers(sample_servers());

        // Remove requires confirmation.
        assert_eq!(m.on_key(key(KeyCode::Char('d'))), McpOutcome::Stay);
        assert_eq!(m.confirm_remove.as_deref(), Some("linear"));
        assert!(m.footer().contains("Remove MCP server `linear`"), "{}", m.footer());
        // Cancelling confirmation with `n` keeps the modal open and does not remove.
        assert_eq!(m.on_key(key(KeyCode::Char('n'))), McpOutcome::Stay);
        assert_eq!(m.confirm_remove, None);
        // Confirming with `y` emits Remove.
        m.on_key(key(KeyCode::Char('d')));
        assert_eq!(m.on_key(key(KeyCode::Char('y'))), McpOutcome::Remove("linear".into()));
    }

    #[test]
    fn a_disabled_server_is_not_logged_in_to_or_reconnected_and_nothing_is_reloaded() {
        let mut servers = sample_servers();
        servers[1].enabled = false;
        servers[1].state = "disabled".into();
        let mut m = McpModal::new(servers);
        m.on_key(key(KeyCode::Down));
        assert_eq!(m.on_key(key(KeyCode::Char('l'))), McpOutcome::Stay);
        assert!(m.footer().contains("Enable `linear` first"), "{}", m.footer());
        assert_eq!(m.on_key(key(KeyCode::Char('r'))), McpOutcome::Stay);
        assert_eq!(m.busy, None);
        assert!(m.footer().contains("`linear` is disabled"), "{}", m.footer());
    }

    #[test]
    fn a_target_is_shown_without_credentials_and_an_unknown_state_still_shows() {
        let mut servers = sample_servers();
        servers[0].target = "npx -y db-server postgresql://me:hunter2@db.example/app?sslkey=abc".into();
        servers[0].state = "something_new".into();
        servers[0].detail = Some("first\nsecond".into());
        servers[1].target = "https://example.com/mcp?api_key=abc".into();
        let mut m = McpModal::new(servers);
        assert_eq!(m.detail_line(), "npx -y db-server postgresql://…@db.example/app?…: first");
        m.on_key(key(KeyCode::Down));
        assert!(m.detail_line().starts_with("https://example.com/mcp?…"), "{}", m.detail_line());
        // With nothing configured every key is harmless.
        let mut empty = McpModal::new(vec![]);
        for c in [' ', 'e', 'l', 'd', 'j', 'k', 'r'] {
            assert_eq!(empty.on_key(key(KeyCode::Char(c))), McpOutcome::Stay);
        }
        assert_eq!(empty.confirm_remove, None);
        assert_eq!(empty.busy, None);
        assert!(empty.detail_line().contains("Tab"), "{}", empty.detail_line());
    }

    #[test]
    fn catalog_tab_prefills_or_adds_presets() {
        let mut m = McpModal::new(vec![]);
        m.on_key(key(KeyCode::Tab));
        assert_eq!(m.tab, McpTab::Catalog);
        // First preset is `filesystem`, which needs directory args -> Prefill.
        assert_eq!(m.selected_preset().unwrap().id, "filesystem");
        assert_eq!(m.on_key(key(KeyCode::Enter)), McpOutcome::Prefill("/mcp add --preset filesystem ".into()));

        // `github` needs a key: nothing is sent or prefilled, the terminal command is shown.
        let gh_idx = m.presets().iter().position(|p| p.id == "github").unwrap();
        m.selected_preset = gh_idx;
        assert_eq!(m.on_key(key(KeyCode::Enter)), McpOutcome::Stay);
        assert!(
            m.footer().contains("omakai mcp add --preset github --env GITHUB_PERSONAL_ACCESS_TOKEN=<your key>"),
            "{}",
            m.footer()
        );

        // `linear` needs nothing more: Enter asks, with the address, and sends nothing.
        let linear_idx = m.presets().iter().position(|p| p.id == "linear").unwrap();
        m.selected_preset = linear_idx;
        assert_eq!(m.on_key(key(KeyCode::Enter)), McpOutcome::Stay);
        assert_eq!(m.footer(), "Connect to `https://mcp.linear.app/mcp`? [y]es  [n]o");
        let outcome = m.on_key(key(KeyCode::Char('y')));
        let McpOutcome::AddPreset(params) = outcome else { panic!("expected AddPreset, got {outcome:?}") };
        assert_eq!(params.name, "linear");
        assert_eq!(params.target, "https://mcp.linear.app/mcp");

        // When servers come back, modal switches to Configured, selects `linear`, and shows the hint.
        m.set_servers(sample_servers());
        assert_eq!(m.tab, McpTab::Configured);
        assert_eq!(m.selected_server().unwrap().name, "linear");
        assert!(m.footer().contains("omakai mcp login linear"), "{}", m.footer());
    }

    fn at_preset(id: &str) -> McpModal {
        let mut m = McpModal::new(vec![]);
        m.on_key(key(KeyCode::Tab));
        m.selected_preset = m.presets().iter().position(|p| p.id == id).unwrap();
        m
    }

    #[test]
    fn a_local_preset_shows_what_it_runs_and_enter_alone_sends_nothing() {
        for id in ["memory", "fetch", "playwright"] {
            let mut m = at_preset(id);
            let target = m.selected_preset().unwrap().target;
            // The whole command is on screen before any key is pressed.
            assert!(m.detail_line().contains(target), "{}", m.detail_line());
            assert!(m.detail_line().contains("without a sandbox"), "{}", m.detail_line());

            // Enter asks. Enter again, or any other key, still sends nothing.
            assert_eq!(m.on_key(key(KeyCode::Enter)), McpOutcome::Stay);
            assert_eq!(m.footer(), format!("Download and run `{target}`? [y]es  [n]o"));
            for code in [KeyCode::Enter, KeyCode::Char(' '), KeyCode::Char('x'), KeyCode::Down, KeyCode::Tab] {
                assert_eq!(m.on_key(key(code)), McpOutcome::Stay, "{id}: {code:?}");
            }
            assert_eq!(m.busy, None);
            assert_eq!((m.tab, m.selected_preset().unwrap().id), (McpTab::Catalog, id), "the question holds the selection");

            // `y` sends the add, with exactly the target that was shown and no sandbox.
            let outcome = m.on_key(key(KeyCode::Char('y')));
            let McpOutcome::AddPreset(params) = outcome else { panic!("{id}: expected AddPreset, got {outcome:?}") };
            assert_eq!((params.name.as_str(), params.target.as_str(), params.sandbox), (id, target, false));
            assert_eq!(m.confirm_add, None);
        }
    }

    #[test]
    fn n_or_esc_cancels_adding_a_preset_and_keeps_the_window_open() {
        for cancel in [KeyCode::Char('n'), KeyCode::Char('N'), KeyCode::Esc] {
            let mut m = at_preset("memory");
            assert_eq!(m.on_key(key(KeyCode::Enter)), McpOutcome::Stay);
            assert!(m.confirm_add.is_some());
            assert_eq!(m.on_key(key(cancel)), McpOutcome::Stay, "{cancel:?}");
            assert_eq!(m.confirm_add, None);
            assert_eq!(m.busy, None);
            // A `y` after the question is gone answers nothing.
            assert_eq!(m.on_key(key(KeyCode::Char('y'))), McpOutcome::Stay);
            assert!(m.footer().contains("Enter add"), "{}", m.footer());
        }
        // A failed add drops the question too.
        let mut m = at_preset("memory");
        m.on_key(key(KeyCode::Enter));
        m.on_error("failed".into());
        assert_eq!(m.confirm_add, None);
    }

    #[test]
    fn a_configured_preset_is_marked_and_not_added_again() {
        let mut servers = sample_servers();
        let fs = omakai_mcp::find_preset("filesystem").unwrap();
        servers[0] = McpServerInfo { name: "notes".into(), target: format!("{} /srv/notes", fs.target), ..servers[0].clone() };
        let mut m = McpModal::new(servers);
        m.on_key(key(KeyCode::Tab));
        let rows = m.catalog_rows();
        let row = |id: &str| rows.iter().find(|row| row.starts_with(id)).unwrap().clone();
        assert!(row("linear").contains("(added) Issues"), "{rows:?}");
        assert!(row("filesystem").contains("(added as notes) Read"), "{rows:?}");
        assert!(!row("memory").contains("added"), "{rows:?}");

        // Enter on a taken name says so in a line that fits, and asks nothing.
        m.selected_preset = m.presets().iter().position(|p| p.id == "linear").unwrap();
        assert_eq!(m.on_key(key(KeyCode::Enter)), McpOutcome::Stay);
        assert_eq!(m.confirm_add, None);
        assert_eq!(m.footer(), "`linear` is already added. For a second one: /mcp add --preset linear --name <other>");
        assert_eq!(m.on_key(key(KeyCode::Char('y'))), McpOutcome::Stay);
    }
}
