//! Interactive in-chat credential vault overlay (`/vault`).
//!
//! Lets the user browse, add (with a masked secret field), delete, and reference vault
//! entries directly inside the TUI without ever exposing secret values in the chat
//! transcript, input box, or daemon socket.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use omakai_proto::SecretRequest;
use omakai_vault::{VaultEntry, VaultKind, canonicalize_origin, check_env_var, check_name, validate_totp_seed};

#[derive(Debug, Clone, PartialEq)]
pub enum VaultOutcome {
    Stay,
    Close,
    /// Save this entry and secret to the local vault. The secret is handed directly to
    /// `omakai_vault::Vault::add` and never sent to the daemon or chat transcript.
    Save {
        name: String,
        entry: VaultEntry,
        secret: String,
    },
    /// Remove an entry and clear its stored secret.
    Remove {
        name: String,
    },
    /// Insert a safe non-secret reference into the chat input and close the overlay.
    UseInChat {
        reference: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AddField {
    Name,
    Kind,
    Origin,
    Username,
    EnvVar,
    Description,
    Secret,
}

impl AddField {
    pub const ALL: [Self; 7] = [
        Self::Name,
        Self::Kind,
        Self::Origin,
        Self::Username,
        Self::EnvVar,
        Self::Description,
        Self::Secret,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Name => "Name",
            Self::Kind => "Kind",
            Self::Origin => "Origin",
            Self::Username => "Username",
            Self::EnvVar => "Env var",
            Self::Description => "Notes",
            Self::Secret => "Secret",
        }
    }

    pub fn placeholder(self, kind: VaultKind) -> &'static str {
        match self {
            Self::Name => "e.g. github",
            Self::Kind => "",
            Self::Origin => {
                if kind == VaultKind::Login {
                    "required: https://example.com"
                } else {
                    "optional: https://api.github.com"
                }
            }
            Self::Username => "optional",
            Self::EnvVar => "optional: e.g. GITHUB_TOKEN",
            Self::Description => "optional short note",
            Self::Secret => {
                if kind == VaultKind::Totp {
                    "masked base32 seed or otpauth:// URI"
                } else {
                    "masked (paste or type)"
                }
            }
        }
    }

    fn next(self) -> Self {
        let idx = Self::ALL.iter().position(|f| *f == self).unwrap_or(0);
        Self::ALL[(idx + 1) % Self::ALL.len()]
    }

    fn prev(self) -> Self {
        let idx = Self::ALL.iter().position(|f| *f == self).unwrap_or(0);
        Self::ALL[(idx + Self::ALL.len() - 1) % Self::ALL.len()]
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct AddForm {
    pub focus: AddField,
    pub name: String,
    pub kind: VaultKind,
    pub origin: String,
    pub username: String,
    pub env_var: String,
    pub description: String,
    pub secret: String,
    pub error: Option<String>,
    pub hint: Option<String>,
}

impl Default for AddForm {
    fn default() -> Self {
        Self {
            focus: AddField::Name,
            name: String::new(),
            kind: VaultKind::Token,
            origin: String::new(),
            username: String::new(),
            env_var: String::new(),
            description: String::new(),
            secret: String::new(),
            error: None,
            hint: None,
        }
    }
}

impl AddForm {
    pub fn with_name(name: String) -> Self {
        Self { name, ..Self::default() }
    }

    pub fn with_intercepted_secret(secret: String, suggested_name: &str, suggested_env: &str) -> Self {
        Self {
            focus: AddField::Name,
            name: suggested_name.to_string(),
            kind: VaultKind::Token,
            env_var: suggested_env.to_string(),
            secret,
            hint: Some("Looks like a secret — save it in the vault instead of sending it in chat.".into()),
            ..Self::default()
        }
    }

    pub fn value(&self, field: AddField) -> String {
        match field {
            AddField::Name => self.name.clone(),
            AddField::Kind => match self.kind {
                VaultKind::Token => "‹ token ›  (api_key / login / totp)".into(),
                VaultKind::ApiKey => "‹ api_key ›  (token / login / totp)".into(),
                VaultKind::Login => "‹ login ›  (token / api_key / totp)".into(),
                VaultKind::Totp => "‹ totp ›  (token / api_key / login)".into(),
            },
            AddField::Origin => self.origin.clone(),
            AddField::Username => self.username.clone(),
            AddField::EnvVar => self.env_var.clone(),
            AddField::Description => self.description.clone(),
            AddField::Secret => "•".repeat(self.secret.chars().count()),
        }
    }

    fn active_buf_mut(&mut self) -> Option<&mut String> {
        match self.focus {
            AddField::Name => Some(&mut self.name),
            AddField::Kind => None,
            AddField::Origin => Some(&mut self.origin),
            AddField::Username => Some(&mut self.username),
            AddField::EnvVar => Some(&mut self.env_var),
            AddField::Description => Some(&mut self.description),
            AddField::Secret => Some(&mut self.secret),
        }
    }

    fn cycle_kind(&mut self, forward: bool) {
        self.kind = match (self.kind, forward) {
            (VaultKind::Token, true) | (VaultKind::Login, false) => VaultKind::ApiKey,
            (VaultKind::ApiKey, true) | (VaultKind::Totp, false) => VaultKind::Login,
            (VaultKind::Login, true) | (VaultKind::Token, false) => VaultKind::Totp,
            (VaultKind::Totp, true) | (VaultKind::ApiKey, false) => VaultKind::Token,
        };
    }

    fn validate_and_build(&self) -> Result<(String, VaultEntry, String), String> {
        let name = self.name.trim();
        check_name(name).map_err(|e| format!("{e:#}"))?;
        let origin_raw = self.origin.trim();
        let origin = if origin_raw.is_empty() {
            None
        } else {
            Some(canonicalize_origin(origin_raw, true).map_err(|e| format!("{e:#}"))?)
        };
        if self.kind == VaultKind::Login && origin.is_none() {
            return Err("A `login` entry requires an origin (https://<host>).".into());
        }
        let env_raw = self.env_var.trim();
        let env_var = if env_raw.is_empty() {
            None
        } else {
            check_env_var(env_raw).map_err(|e| format!("{e:#}"))?;
            Some(env_raw.to_string())
        };
        let secret = self.secret.trim();
        if secret.is_empty() {
            return Err("Secret is empty; type or paste it in the Secret field.".into());
        }
        if self.kind == VaultKind::Totp {
            validate_totp_seed(secret).map_err(|e| format!("{e:#}"))?;
        }
        let username = {
            let u = self.username.trim();
            (!u.is_empty()).then(|| u.to_string())
        };
        let entry = VaultEntry {
            kind: self.kind,
            origin,
            username,
            env_var,
            description: self.description.trim().to_string(),
        };
        Ok((name.to_string(), entry, secret.to_string()))
    }

    pub fn clear_secret(&mut self) {
        self.secret.clear();
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum VaultMode {
    List { confirm_delete: bool },
    Add(AddForm),
}

#[derive(Debug, Clone, PartialEq)]
pub struct VaultOverlay {
    pub entries: Vec<(String, VaultEntry)>,
    pub selected: usize,
    pub mode: VaultMode,
    pub enabled: bool,
    pub saving: bool,
    pub message: Option<String>,
    pub error: Option<String>,
}

impl VaultOverlay {
    pub fn new(entries: Vec<(String, VaultEntry)>, enabled: bool) -> Self {
        Self {
            entries,
            selected: 0,
            mode: VaultMode::List { confirm_delete: false },
            enabled,
            saving: false,
            message: None,
            error: None,
        }
    }

    pub fn open_add(entries: Vec<(String, VaultEntry)>, enabled: bool, form: AddForm) -> Self {
        Self {
            entries,
            selected: 0,
            mode: VaultMode::Add(form),
            enabled,
            saving: false,
            message: None,
            error: None,
        }
    }

    pub fn set_entries(&mut self, entries: Vec<(String, VaultEntry)>) {
        let wanted = self.entries.get(self.selected).map(|(n, _)| n.clone());
        self.entries = entries;
        self.selected = wanted
            .and_then(|name| self.entries.iter().position(|(n, _)| *n == name))
            .unwrap_or_else(|| self.selected.min(self.entries.len().saturating_sub(1)));
    }

    pub fn on_saved(&mut self, name: &str, entries: Vec<(String, VaultEntry)>) {
        self.saving = false;
        self.error = None;
        self.set_entries(entries);
        if let Some(pos) = self.entries.iter().position(|(n, _)| n == name) {
            self.selected = pos;
        }
        if let VaultMode::Add(form) = &mut self.mode {
            form.clear_secret();
        }
        self.mode = VaultMode::List { confirm_delete: false };
        self.message = Some(format!("Stored `{name}` in the vault (never shown to the model)."));
    }

    pub fn on_removed(&mut self, name: &str, entries: Vec<(String, VaultEntry)>) {
        self.saving = false;
        self.error = None;
        self.set_entries(entries);
        self.mode = VaultMode::List { confirm_delete: false };
        self.message = Some(format!("Removed `{name}` and cleared its stored secret."));
    }

    pub fn on_error(&mut self, msg: String) {
        self.saving = false;
        match &mut self.mode {
            VaultMode::Add(form) => form.error = Some(msg),
            VaultMode::List { confirm_delete } => {
                *confirm_delete = false;
                self.error = Some(msg);
            }
        }
    }

    pub fn on_paste(&mut self, text: &str) {
        if self.saving {
            return;
        }
        if let VaultMode::Add(form) = &mut self.mode {
            form.error = None;
            let cleaned: String = text.chars().filter(|c| *c != '\n' && *c != '\r').collect();
            if let Some(buf) = form.active_buf_mut() {
                buf.push_str(&cleaned);
            }
        }
    }

    pub fn on_key(&mut self, key: KeyEvent) -> VaultOutcome {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if ctrl && key.code == KeyCode::Char('c') {
            if let VaultMode::Add(form) = &mut self.mode {
                form.clear_secret();
            }
            return VaultOutcome::Close;
        }
        if self.saving {
            return VaultOutcome::Stay;
        }
        match &mut self.mode {
            VaultMode::List { confirm_delete } => {
                if *confirm_delete {
                    *confirm_delete = false;
                    if matches!(key.code, KeyCode::Char('y' | 'Y'))
                        && let Some((name, _)) = self.entries.get(self.selected)
                    {
                        self.saving = true;
                        self.error = None;
                        self.message = Some(format!("Removing `{name}`…"));
                        return VaultOutcome::Remove { name: name.clone() };
                    }
                    self.message = Some("Cancelled.".into());
                    return VaultOutcome::Stay;
                }
                self.error = None;
                match key.code {
                    KeyCode::Esc | KeyCode::Char('q') => return VaultOutcome::Close,
                    KeyCode::Up | KeyCode::Char('k') if !self.entries.is_empty() => {
                        let n = self.entries.len();
                        self.selected = (self.selected + n - 1) % n;
                    }
                    KeyCode::Down | KeyCode::Char('j') if !self.entries.is_empty() => {
                        let n = self.entries.len();
                        self.selected = (self.selected + 1) % n;
                    }
                    KeyCode::Char('a' | 'A') => {
                        self.message = None;
                        self.mode = VaultMode::Add(AddForm::default());
                    }
                    KeyCode::Char('d' | 'D') | KeyCode::Delete if !self.entries.is_empty() => {
                        *confirm_delete = true;
                    }
                    KeyCode::Enter | KeyCode::Char('u' | 'U') => {
                        if let Some((name, meta)) = self.entries.get(self.selected) {
                            let reference = format_chat_reference(name, meta);
                            return VaultOutcome::UseInChat { reference };
                        }
                    }
                    _ => {}
                }
                VaultOutcome::Stay
            }
            VaultMode::Add(form) => {
                match key.code {
                    KeyCode::Esc => {
                        form.clear_secret();
                        self.mode = VaultMode::List { confirm_delete: false };
                        return VaultOutcome::Stay;
                    }
                    KeyCode::Tab | KeyCode::Down => {
                        form.focus = form.focus.next();
                    }
                    KeyCode::BackTab | KeyCode::Up => {
                        form.focus = form.focus.prev();
                    }
                    KeyCode::Left if form.focus == AddField::Kind => form.cycle_kind(false),
                    KeyCode::Right | KeyCode::Char(' ') if form.focus == AddField::Kind => form.cycle_kind(true),
                    KeyCode::Char('s') if ctrl => {
                        return self.try_submit_add();
                    }
                    KeyCode::Enter => {
                        if form.focus == AddField::Secret {
                            return self.try_submit_add();
                        }
                        form.focus = form.focus.next();
                    }
                    KeyCode::Backspace => {
                        form.error = None;
                        if let Some(buf) = form.active_buf_mut() {
                            buf.pop();
                        }
                    }
                    KeyCode::Char('u') if ctrl => {
                        form.error = None;
                        if let Some(buf) = form.active_buf_mut() {
                            buf.clear();
                        }
                    }
                    KeyCode::Char(c) if !ctrl && !key.modifiers.contains(KeyModifiers::ALT) => {
                        form.error = None;
                        if let Some(buf) = form.active_buf_mut() {
                            buf.push(c);
                        }
                    }
                    _ => {}
                }
                VaultOutcome::Stay
            }
        }
    }

    fn try_submit_add(&mut self) -> VaultOutcome {
        let VaultMode::Add(form) = &mut self.mode else { return VaultOutcome::Stay };
        match form.validate_and_build() {
            Ok((name, entry, secret)) => {
                form.error = None;
                self.saving = true;
                VaultOutcome::Save { name, entry, secret }
            }
            Err(why) => {
                form.error = Some(why);
                VaultOutcome::Stay
            }
        }
    }

    pub fn footer(&self) -> String {
        if self.saving {
            return "Saving…".into();
        }
        match &self.mode {
            VaultMode::List { confirm_delete: true } => {
                let name = self.entries.get(self.selected).map(|(n, _)| n.as_str()).unwrap_or("");
                format!("Remove `{name}` and clear its secret? [y]es / any other key cancels")
            }
            VaultMode::List { confirm_delete: false } => {
                if let Some(err) = &self.error {
                    return err.clone();
                }
                if let Some(msg) = &self.message {
                    return msg.clone();
                }
                let state = if self.enabled { "" } else { " · tools off ([vault] enabled = true)" };
                if self.entries.is_empty() {
                    format!("[a]dd · Esc close{state}")
                } else {
                    format!("↑↓ move · Enter use in chat · [a]dd · [d]elete · Esc close{state}")
                }
            }
            VaultMode::Add(form) => {
                if let Some(err) = &form.error {
                    return err.clone();
                }
                if let Some(hint) = &form.hint {
                    return hint.clone();
                }
                "Tab/↑↓ field · ←→ kind · Enter/Ctrl+S save · Esc back".into()
            }
        }
    }
}

/// Format a non-secret vault reference to drop into the chat input box.
pub fn format_chat_reference(name: &str, meta: &VaultEntry) -> String {
    match (&meta.env_var, &meta.origin) {
        (Some(var), _) => format!("Use vault entry `{name}` (${var}) "),
        (None, Some(origin)) => format!("Use vault entry `{name}` ({origin}) "),
        (None, None) => format!("Use vault entry `{name}` "),
    }
}

/// Detect high-confidence pasted credentials so the TUI can offer to store them in the vault
/// instead of letting a user accidentally send a raw secret into the chat / SQLite history.
/// Returns `(suggested_name, suggested_env_var)` when `text` looks like a standalone secret.
pub fn detect_pasted_secret(text: &str) -> Option<(&'static str, &'static str)> {
    let trimmed = text.trim();
    if trimmed.contains("-----BEGIN ") && trimmed.contains("PRIVATE KEY-----") {
        return Some(("private-key", "PRIVATE_KEY"));
    }
    // Only intercept standalone single-token pastes (no whitespace) to avoid false positives on code/prose.
    if trimmed.len() < 20 || trimmed.chars().any(char::is_whitespace) {
        return None;
    }
    const PATTERNS: &[(&str, &str, &str)] = &[
        ("github_pat_", "github", "GITHUB_TOKEN"),
        ("ghp_", "github", "GITHUB_TOKEN"),
        ("gho_", "github", "GITHUB_TOKEN"),
        ("ghs_", "github", "GITHUB_TOKEN"),
        ("glpat-", "gitlab", "GITLAB_TOKEN"),
        ("sk-ant-", "anthropic", "ANTHROPIC_API_KEY"),
        ("sk-proj-", "openai", "OPENAI_API_KEY"),
        ("sk-live-", "api", "API_KEY"),
        ("sk_live_", "stripe", "STRIPE_API_KEY"),
        ("rk_live_", "stripe", "STRIPE_API_KEY"),
        ("xoxb-", "slack", "SLACK_BOT_TOKEN"),
        ("xoxp-", "slack", "SLACK_USER_TOKEN"),
        ("npm_", "npm", "NPM_TOKEN"),
        ("hf_", "huggingface", "HF_TOKEN"),
    ];
    for &(prefix, name, env) in PATTERNS {
        if trimmed.starts_with(prefix) && trimmed.len() >= prefix.len() + 12 {
            return Some((name, env));
        }
    }
    if trimmed.len() == 20
        && trimmed.starts_with("AKIA")
        && trimmed[4..].chars().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
    {
        return Some(("aws", "AWS_ACCESS_KEY_ID"));
    }
    None
}

/// Format vault rows for the TUI list (metadata only, never secrets).
pub fn entry_rows(entries: &[(String, VaultEntry)]) -> Vec<String> {
    let name_w = entries.iter().map(|(n, _)| n.len()).max().unwrap_or(0).min(18);
    entries
        .iter()
        .map(|(name, meta)| {
            let mut details = Vec::new();
            if let Some(env) = &meta.env_var {
                details.push(format!("${env}"));
            }
            if let Some(origin) = &meta.origin {
                details.push(origin.clone());
            }
            if let Some(user) = &meta.username {
                details.push(format!("user={user}"));
            }
            if !meta.description.is_empty() {
                details.push(meta.description.clone());
            }
            if details.is_empty() {
                format!("{name:<name_w$}  {:<7}", meta.kind.as_str())
            } else {
                format!("{name:<name_w$}  {:<7}  {}", meta.kind.as_str(), details.join(" · "))
            }
        })
        .collect()
}

// ---------------------------------------------------------------------------------------
// In-chat Secure Credentials Store prompt (triggered by `Event::SecretRequested`)
// ---------------------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SecretPromptField {
    Origin,
    Username,
    Secret,
    Save,
}

impl SecretPromptField {
    pub const ALL: [Self; 4] = [Self::Origin, Self::Username, Self::Secret, Self::Save];

    pub fn label(self, kind: VaultKind) -> &'static str {
        match self {
            Self::Origin => "Origin",
            Self::Username => "Username",
            Self::Secret => match kind {
                VaultKind::Login => "Password",
                VaultKind::Totp => "TOTP seed",
                _ => "Secret",
            },
            Self::Save => "Store",
        }
    }

    pub fn placeholder(self, kind: VaultKind) -> &'static str {
        match self {
            Self::Origin => {
                if kind == VaultKind::Login {
                    "required: https://example.com"
                } else {
                    "optional: https://api.example.com"
                }
            }
            Self::Username => "Username or email (optional)",
            Self::Secret => match kind {
                VaultKind::Login => "Enter password (masked)",
                VaultKind::Totp => "Enter base32 TOTP secret or otpauth:// URI (masked)",
                _ => "Paste or type secret (masked)",
            },
            Self::Save => "",
        }
    }

    fn next(self) -> Self {
        let idx = Self::ALL.iter().position(|f| *f == self).unwrap_or(0);
        Self::ALL[(idx + 1) % Self::ALL.len()]
    }

    fn prev(self) -> Self {
        let idx = Self::ALL.iter().position(|f| *f == self).unwrap_or(0);
        Self::ALL[(idx + Self::ALL.len() - 1) % Self::ALL.len()]
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum SecretPromptOutcome {
    Stay,
    Cancel {
        request_id: String,
    },
    /// Save locally in the vault (so the secret never crosses the socket), then notify `omakaid`.
    SaveAndRespond {
        request_id: String,
        name: String,
        entry: VaultEntry,
        secret: String,
    },
    /// Use once for this session without writing to disk.
    UseOnce {
        request_id: String,
        name: String,
        username: Option<String>,
        secret: String,
    },
}

/// Modal sheet shown when a running tool asks for a credential via `vault__request`.
#[derive(Debug, Clone, PartialEq)]
pub struct SecretPromptModal {
    pub request: SecretRequest,
    pub kind: VaultKind,
    pub focus: SecretPromptField,
    pub origin: String,
    pub username: String,
    pub secret: String,
    pub save: bool,
    pub saving: bool,
    pub error: Option<String>,
}

impl SecretPromptModal {
    pub fn new(request: SecretRequest) -> Self {
        let kind = match request.kind.as_str() {
            "login" => VaultKind::Login,
            "api_key" | "api-key" => VaultKind::ApiKey,
            "totp" => VaultKind::Totp,
            _ => VaultKind::Token,
        };
        let origin = request.origin.clone().unwrap_or_default();
        let username = request.username.clone().unwrap_or_default();
        Self {
            request,
            kind,
            // Focus the masked Secret/Password field immediately so the user can type/paste and press Enter.
            focus: SecretPromptField::Secret,
            origin,
            username,
            secret: String::new(),
            save: true,
            saving: false,
            error: None,
        }
    }

    pub fn value(&self, field: SecretPromptField) -> String {
        match field {
            SecretPromptField::Origin => self.origin.clone(),
            SecretPromptField::Username => self.username.clone(),
            SecretPromptField::Secret => "•".repeat(self.secret.chars().count()),
            SecretPromptField::Save => {
                if self.save {
                    "[x] Save to secure credentials store".into()
                } else {
                    "[ ] Save to secure credentials store (session only)".into()
                }
            }
        }
    }

    fn active_buf_mut(&mut self) -> Option<&mut String> {
        match self.focus {
            SecretPromptField::Origin => Some(&mut self.origin),
            SecretPromptField::Username => Some(&mut self.username),
            SecretPromptField::Secret => Some(&mut self.secret),
            SecretPromptField::Save => None,
        }
    }

    pub fn clear_secret(&mut self) {
        self.secret.clear();
    }

    pub fn on_paste(&mut self, text: &str) {
        if self.saving {
            return;
        }
        self.error = None;
        let cleaned: String = text.chars().filter(|c| *c != '\n' && *c != '\r').collect();
        if let Some(buf) = self.active_buf_mut() {
            buf.push_str(&cleaned);
        }
    }

    pub fn on_key(&mut self, key: KeyEvent) -> SecretPromptOutcome {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if (ctrl && key.code == KeyCode::Char('c')) || key.code == KeyCode::Esc {
            self.clear_secret();
            return SecretPromptOutcome::Cancel { request_id: self.request.id.clone() };
        }
        if self.saving {
            return SecretPromptOutcome::Stay;
        }
        match key.code {
            KeyCode::Tab | KeyCode::Down => self.focus = self.focus.next(),
            KeyCode::BackTab | KeyCode::Up => self.focus = self.focus.prev(),
            KeyCode::Char('t') if ctrl => self.save = !self.save,
            KeyCode::Char(' ') if self.focus == SecretPromptField::Save => self.save = !self.save,
            KeyCode::Char('s') if ctrl => return self.try_submit(),
            KeyCode::Enter => {
                if matches!(self.focus, SecretPromptField::Secret | SecretPromptField::Save) {
                    return self.try_submit();
                }
                self.focus = self.focus.next();
            }
            KeyCode::Backspace => {
                self.error = None;
                if let Some(buf) = self.active_buf_mut() {
                    buf.pop();
                }
            }
            KeyCode::Char('u') if ctrl => {
                self.error = None;
                if let Some(buf) = self.active_buf_mut() {
                    buf.clear();
                }
            }
            KeyCode::Char(c) if !ctrl && !key.modifiers.contains(KeyModifiers::ALT) => {
                self.error = None;
                if let Some(buf) = self.active_buf_mut() {
                    buf.push(c);
                }
            }
            _ => {}
        }
        SecretPromptOutcome::Stay
    }

    fn try_submit(&mut self) -> SecretPromptOutcome {
        let secret = self.secret.trim().to_string();
        if secret.is_empty() {
            self.error = Some("Enter a secret or press Esc to cancel.".into());
            return SecretPromptOutcome::Stay;
        }
        let name = self.request.name.trim().to_string();
        if let Err(e) = check_name(&name) {
            self.error = Some(format!("{e:#}"));
            return SecretPromptOutcome::Stay;
        }
        let origin = if self.origin.trim().is_empty() {
            None
        } else {
            match canonicalize_origin(self.origin.trim(), true) {
                Ok(o) => Some(o),
                Err(e) => {
                    self.error = Some(format!("{e:#}"));
                    return SecretPromptOutcome::Stay;
                }
            }
        };
        if self.kind == VaultKind::Login && origin.is_none() {
            self.error = Some("A `login` credential requires an origin (https://<host>).".into());
            return SecretPromptOutcome::Stay;
        }
        if self.kind == VaultKind::Totp
            && let Err(e) = validate_totp_seed(&secret)
        {
            self.error = Some(format!("{e:#}"));
            return SecretPromptOutcome::Stay;
        }
        let username = {
            let u = self.username.trim();
            (!u.is_empty()).then(|| u.to_string())
        };
        if let Some(ref var) = self.request.env_var
            && let Err(e) = check_env_var(var)
        {
            self.error = Some(format!("{e:#}"));
            return SecretPromptOutcome::Stay;
        }

        self.clear_secret();
        self.error = None;
        if self.save {
            self.saving = true;
            let entry = VaultEntry {
                kind: self.kind,
                origin,
                username,
                env_var: self.request.env_var.clone(),
                description: self.request.prompt.clone(),
            };
            SecretPromptOutcome::SaveAndRespond {
                request_id: self.request.id.clone(),
                name,
                entry,
                secret,
            }
        } else {
            SecretPromptOutcome::UseOnce {
                request_id: self.request.id.clone(),
                name,
                username,
                secret,
            }
        }
    }

    pub fn footer(&self) -> String {
        if self.saving {
            return "Saving securely to vault…".into();
        }
        if let Some(err) = &self.error {
            return err.clone();
        }
        "Enter submit · Tab field · Ctrl+T toggle save · Esc cancel".into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn sample_entries() -> Vec<(String, VaultEntry)> {
        vec![
            (
                "github".into(),
                VaultEntry {
                    kind: VaultKind::Token,
                    origin: Some("https://api.github.com".into()),
                    username: Some("octocat".into()),
                    env_var: Some("GITHUB_TOKEN".into()),
                    description: "GH token".into(),
                },
            ),
            (
                "docs".into(),
                VaultEntry {
                    kind: VaultKind::Login,
                    origin: Some("https://docs.example.com".into()),
                    username: Some("alice".into()),
                    env_var: None,
                    description: String::new(),
                },
            ),
        ]
    }

    #[test]
    fn secret_field_is_always_masked_and_pasteable() {
        let mut overlay = VaultOverlay::open_add(vec![], true, AddForm::default());
        for c in "github".chars() {
            overlay.on_key(key(KeyCode::Char(c)));
        }
        // Tab to Kind -> Origin -> Username -> EnvVar
        for _ in 0..4 {
            overlay.on_key(key(KeyCode::Tab));
        }
        for c in "GITHUB_TOKEN".chars() {
            overlay.on_key(key(KeyCode::Char(c)));
        }
        // Tab to Description -> Secret
        overlay.on_key(key(KeyCode::Tab));
        overlay.on_key(key(KeyCode::Tab));
        overlay.on_paste("ghp_SuperSecretToken123456\n");

        let VaultMode::Add(ref form) = overlay.mode else { panic!() };
        assert_eq!(form.focus, AddField::Secret);
        assert_eq!(form.value(AddField::Secret), "•".repeat(26));
        assert!(!form.value(AddField::Secret).contains("ghp_"));

        let outcome = overlay.on_key(key(KeyCode::Enter));
        assert_eq!(
            outcome,
            VaultOutcome::Save {
                name: "github".into(),
                entry: VaultEntry {
                    kind: VaultKind::Token,
                    origin: None,
                    username: None,
                    env_var: Some("GITHUB_TOKEN".into()),
                    description: String::new(),
                },
                secret: "ghp_SuperSecretToken123456".into(),
            }
        );
    }

    #[test]
    fn login_validation_and_protected_env_errors_stay_in_form() {
        let mut overlay = VaultOverlay::open_add(vec![], true, AddForm::with_name("site".into()));
        overlay.on_key(key(KeyCode::Tab)); // Kind
        overlay.on_key(key(KeyCode::Right)); // api_key
        overlay.on_key(key(KeyCode::Right)); // login
        let outcome = overlay.on_key(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL));
        assert_eq!(outcome, VaultOutcome::Stay);
        assert!(overlay.footer().contains("origin"));
    }

    #[test]
    fn list_navigation_use_in_chat_and_delete_confirmation() {
        let mut overlay = VaultOverlay::new(sample_entries(), true);
        assert_eq!(
            overlay.on_key(key(KeyCode::Enter)),
            VaultOutcome::UseInChat { reference: "Use vault entry `github` ($GITHUB_TOKEN) ".into() }
        );
        overlay.on_key(key(KeyCode::Down));
        assert_eq!(
            overlay.on_key(key(KeyCode::Char('u'))),
            VaultOutcome::UseInChat { reference: "Use vault entry `docs` (https://docs.example.com) ".into() }
        );
        overlay.on_key(key(KeyCode::Char('d')));
        assert!(overlay.footer().contains("Remove `docs`"));
        assert_eq!(overlay.on_key(key(KeyCode::Char('n'))), VaultOutcome::Stay);
        overlay.on_key(key(KeyCode::Char('d')));
        assert_eq!(overlay.on_key(key(KeyCode::Char('y'))), VaultOutcome::Remove { name: "docs".into() });
    }

    #[test]
    fn detect_pasted_secret_catches_tokens_and_ignores_normal_text() {
        assert_eq!(detect_pasted_secret("ghp_1234567890abcdef1234567890"), Some(("github", "GITHUB_TOKEN")));
        assert_eq!(detect_pasted_secret("sk-ant-api03-1234567890abcdef"), Some(("anthropic", "ANTHROPIC_API_KEY")));
        assert_eq!(detect_pasted_secret("AKIAIOSFODNN7EXAMPLE"), Some(("aws", "AWS_ACCESS_KEY_ID")));
        assert_eq!(
            detect_pasted_secret("-----BEGIN OPENSSH PRIVATE KEY-----\nabc\n-----END OPENSSH PRIVATE KEY-----"),
            Some(("private-key", "PRIVATE_KEY"))
        );
        // Normal sentences, URLs, paths, and short tokens are never intercepted.
        assert_eq!(detect_pasted_secret("Please check ghp_1234567890abcdef1234567890"), None);
        assert_eq!(detect_pasted_secret("https://github.com/alvaroinckot/omakai"), None);
        assert_eq!(detect_pasted_secret("sk-short"), None);
    }
}
