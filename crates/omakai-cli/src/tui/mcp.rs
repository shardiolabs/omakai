//! The interactive `/mcp` / `/connectors` modal state: two tabs (Configured servers and
//! curated Catalog presets), keyboard actions, confirmation for removal, and inline status.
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
    /// Reload/reconnect: if `Some(name)`, reconnect that enabled server; else reload all.
    Reconnect(Option<String>),
    /// Start OAuth login for a remote HTTP server.
    Login(String),
    /// Remove a configured server (already confirmed by the user).
    Remove(String),
    /// Add a preset directly (no extra args required).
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

    pub fn on_error(&mut self, message: String) {
        self.busy = None;
        self.confirm_remove = None;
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
                let target = self.selected_server().filter(|s| s.enabled).map(|s| s.name.clone());
                self.busy = Some(match &target {
                    Some(name) => format!("Reconnecting {name}…"),
                    None => "Reloading MCP servers…".into(),
                });
                self.error = None;
                self.message = None;
                return McpOutcome::Reconnect(target);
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
                    match preset.build_params(PresetOptions::default()) {
                        Ok(params) => {
                            let name = params.name.clone();
                            self.busy = Some(format!("Adding {name}…"));
                            let hint = preset.added_hint(&name).unwrap_or_default();
                            self.pending_added = Some((name.clone(), format!("Added {name}. {hint}").trim_end().to_string()));
                            return McpOutcome::AddPreset(params);
                        }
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
Some(p) => {
                    let needs = if p.needs.is_empty() { "Remote".to_string() } else { format!("Needs {}", p.needs) };
                    match (p.auth, p.argument) {
                        (Auth::Env(var), _) => format!("{needs} and a key ({var}). Enter shows the command to run."),
                        (Auth::OAuth, _) => format!("{needs}. Enter adds it; then sign in with l, or: omakai mcp login {}", p.id),
                        (Auth::None, Some(argument)) => format!("{needs} and {argument}. Enter puts the command in the input to finish."),
                        (Auth::None, None) => format!("{needs}, no sign-in or key. Enter adds it."),
                    }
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
            McpTab::Configured => "↑↓ move · Space/e toggle · r reload · l login · d remove · Tab catalog · Esc close".into(),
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
        m.set_servers(sample_servers());

        // Reload reconnects the selected enabled server.
        assert_eq!(m.on_key(key(KeyCode::Char('r'))), McpOutcome::Reconnect(Some("linear".into())));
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
    fn disabled_http_server_hints_enable_before_login_and_reloads_all() {
        let mut servers = sample_servers();
        servers[1].enabled = false;
        servers[1].state = "disabled".into();
        let mut m = McpModal::new(servers);
        m.on_key(key(KeyCode::Down));
        assert_eq!(m.on_key(key(KeyCode::Char('l'))), McpOutcome::Stay);
        assert!(m.footer().contains("Enable `linear` first"), "{}", m.footer());
        assert_eq!(m.on_key(key(KeyCode::Char('r'))), McpOutcome::Reconnect(None));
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
        for c in [' ', 'e', 'l', 'd', 'j', 'k'] {
            assert_eq!(empty.on_key(key(KeyCode::Char(c))), McpOutcome::Stay);
        }
        assert_eq!(empty.confirm_remove, None);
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

        // Move to `linear` (needs_args == false) -> direct AddPreset.
        let linear_idx = m.presets().iter().position(|p| p.id == "linear").unwrap();
        m.selected_preset = linear_idx;
        let outcome = m.on_key(key(KeyCode::Enter));
        let McpOutcome::AddPreset(params) = outcome else { panic!("expected AddPreset, got {outcome:?}") };
        assert_eq!(params.name, "linear");
        assert_eq!(params.target, "https://mcp.linear.app/mcp");

        // When servers come back, modal switches to Configured, selects `linear`, and shows the hint.
        m.set_servers(sample_servers());
        assert_eq!(m.tab, McpTab::Configured);
        assert_eq!(m.selected_server().unwrap().name, "linear");
        assert!(m.footer().contains("omakai mcp login linear"), "{}", m.footer());
    }
}
