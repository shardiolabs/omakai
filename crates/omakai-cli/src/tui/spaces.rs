//! Pure state reducers for `/space`, `/artifacts`, and the collapsible Artifact Drawer in the TUI.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use omakai_proto::{ArtifactInfo, SpaceInfo};
use omakai_spaces::{Spaces, check_slug};

// ---------------------------------------------------------------------------
// `/space` overlay
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
pub enum SpaceOutcome {
    Stay,
    Close,
    Select(String),
    ClearActive,
    Create {
        name: String,
        description: String,
        instructions: String,
    },
    Delete(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NewSpaceField {
    Name,
    Description,
    Instructions,
}

impl NewSpaceField {
    fn next(self) -> Self {
        match self {
            Self::Name => Self::Description,
            Self::Description => Self::Instructions,
            Self::Instructions => Self::Name,
        }
    }

    fn prev(self) -> Self {
        match self {
            Self::Name => Self::Instructions,
            Self::Description => Self::Name,
            Self::Instructions => Self::Description,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct NewSpaceForm {
    pub focus: NewSpaceField,
    pub name: String,
    pub description: String,
    pub instructions: String,
    pub error: Option<String>,
}

impl Default for NewSpaceForm {
    fn default() -> Self {
        Self {
            focus: NewSpaceField::Name,
            name: String::new(),
            description: String::new(),
            instructions: String::new(),
            error: None,
        }
    }
}

impl NewSpaceForm {
    fn active_buf_mut(&mut self) -> &mut String {
        match self.focus {
            NewSpaceField::Name => &mut self.name,
            NewSpaceField::Description => &mut self.description,
            NewSpaceField::Instructions => &mut self.instructions,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum SpaceMode {
    List { confirm_delete: bool },
    New(NewSpaceForm),
}

#[derive(Debug, Clone, PartialEq)]
pub struct SpaceOverlay {
    pub spaces: Vec<SpaceInfo>,
    pub selected: usize,
    pub active: Option<String>,
    pub mode: SpaceMode,
    pub message: Option<String>,
}

impl SpaceOverlay {
    pub fn new(spaces: Vec<SpaceInfo>, active: Option<String>) -> Self {
        let selected = active
            .as_deref()
            .and_then(|a| spaces.iter().position(|s| s.name == a))
            .unwrap_or(0);
        Self {
            spaces,
            selected,
            active,
            mode: SpaceMode::List { confirm_delete: false },
            message: None,
        }
    }

    pub fn on_key(&mut self, key: KeyEvent) -> SpaceOutcome {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if ctrl && key.code == KeyCode::Char('c') {
            return SpaceOutcome::Close;
        }
        match &mut self.mode {
            SpaceMode::List { confirm_delete } => {
                if *confirm_delete {
                    *confirm_delete = false;
                    if matches!(key.code, KeyCode::Char('y' | 'Y'))
                        && let Some(s) = self.spaces.get(self.selected)
                    {
                        return SpaceOutcome::Delete(s.name.clone());
                    }
                    self.message = Some("Cancelled.".into());
                    return SpaceOutcome::Stay;
                }
                self.message = None;
                match key.code {
                    KeyCode::Esc | KeyCode::Char('q') => return SpaceOutcome::Close,
                    KeyCode::Up | KeyCode::Char('k') if !self.spaces.is_empty() => {
                        let n = self.spaces.len();
                        self.selected = (self.selected + n - 1) % n;
                    }
                    KeyCode::Down | KeyCode::Char('j') if !self.spaces.is_empty() => {
                        let n = self.spaces.len();
                        self.selected = (self.selected + 1) % n;
                    }
                    KeyCode::Enter => {
                        if let Some(s) = self.spaces.get(self.selected) {
                            return SpaceOutcome::Select(s.name.clone());
                        }
                    }
                    KeyCode::Char('n' | 'N') => {
                        self.mode = SpaceMode::New(NewSpaceForm::default());
                    }
                    KeyCode::Char('c' | 'C') if self.active.is_some() => {
                        return SpaceOutcome::ClearActive;
                    }
                    KeyCode::Char('d' | 'D') | KeyCode::Delete if !self.spaces.is_empty() => {
                        *confirm_delete = true;
                    }
                    _ => {}
                }
                SpaceOutcome::Stay
            }
            SpaceMode::New(form) => {
                match key.code {
                    KeyCode::Esc => {
                        self.mode = SpaceMode::List { confirm_delete: false };
                    }
                    KeyCode::Tab | KeyCode::Down => form.focus = form.focus.next(),
                    KeyCode::BackTab | KeyCode::Up => form.focus = form.focus.prev(),
                    KeyCode::Char('s') if ctrl => return self.try_submit_new(),
                    KeyCode::Enter => {
                        if form.focus == NewSpaceField::Instructions {
                            return self.try_submit_new();
                        }
                        form.focus = form.focus.next();
                    }
                    KeyCode::Backspace => {
                        form.error = None;
                        form.active_buf_mut().pop();
                    }
                    KeyCode::Char('u') if ctrl => {
                        form.error = None;
                        form.active_buf_mut().clear();
                    }
                    KeyCode::Char(c) if !ctrl && !key.modifiers.contains(KeyModifiers::ALT) => {
                        form.error = None;
                        form.active_buf_mut().push(c);
                    }
                    _ => {}
                }
                SpaceOutcome::Stay
            }
        }
    }

    fn try_submit_new(&mut self) -> SpaceOutcome {
        let SpaceMode::New(form) = &mut self.mode else { return SpaceOutcome::Stay };
        let name = form.name.trim().to_string();
        if let Err(e) = check_slug(&name) {
            form.error = Some(format!("{e:#}"));
            return SpaceOutcome::Stay;
        }
        SpaceOutcome::Create {
            name,
            description: form.description.trim().to_string(),
            instructions: form.instructions.trim().to_string(),
        }
    }

    pub fn footer(&self) -> String {
        match &self.mode {
            SpaceMode::List { confirm_delete: true } => {
                let name = self.spaces.get(self.selected).map(|s| s.name.as_str()).unwrap_or("");
                format!("Delete space `{name}` and all its artifacts? [y]es / any other key cancels")
            }
            SpaceMode::List { confirm_delete: false } => {
                if let Some(msg) = &self.message {
                    return msg.clone();
                }
                if self.spaces.is_empty() {
                    "[n]ew space · Esc close".into()
                } else if self.active.is_some() {
                    "↑↓ move · Enter switch · [n]ew · [c]lear active · [d]elete · Esc close".into()
                } else {
                    "↑↓ move · Enter switch · [n]ew · [d]elete · Esc close".into()
                }
            }
            SpaceMode::New(form) => {
                if let Some(err) = &form.error {
                    return err.clone();
                }
                "Tab/↑↓ field · Enter/Ctrl+S create · Esc back".into()
            }
        }
    }
}

// ---------------------------------------------------------------------------
// `/artifacts` overlay
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
pub enum ArtifactOutcome {
    Stay,
    Close,
    Preview { space: String, name: String },
    OpenExternal { space: String, name: String },
    Delete { space: String, name: String },
}

#[derive(Debug, Clone, PartialEq)]
pub struct ArtifactOverlay {
    pub space_filter: Option<String>,
    pub artifacts: Vec<ArtifactInfo>,
    pub selected: usize,
    pub confirm_delete: bool,
    pub message: Option<String>,
}

impl ArtifactOverlay {
    pub fn new(space_filter: Option<String>, artifacts: Vec<ArtifactInfo>) -> Self {
        Self { space_filter, artifacts, selected: 0, confirm_delete: false, message: None }
    }

    pub fn on_key(&mut self, key: KeyEvent) -> ArtifactOutcome {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if ctrl && key.code == KeyCode::Char('c') {
            return ArtifactOutcome::Close;
        }
        if self.confirm_delete {
            self.confirm_delete = false;
            if matches!(key.code, KeyCode::Char('y' | 'Y'))
                && let Some(a) = self.artifacts.get(self.selected)
            {
                return ArtifactOutcome::Delete { space: a.space.clone(), name: a.name.clone() };
            }
            self.message = Some("Cancelled.".into());
            return ArtifactOutcome::Stay;
        }
        self.message = None;
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => ArtifactOutcome::Close,
            KeyCode::Up | KeyCode::Char('k') if !self.artifacts.is_empty() => {
                let n = self.artifacts.len();
                self.selected = (self.selected + n - 1) % n;
                ArtifactOutcome::Stay
            }
            KeyCode::Down | KeyCode::Char('j') if !self.artifacts.is_empty() => {
                let n = self.artifacts.len();
                self.selected = (self.selected + 1) % n;
                ArtifactOutcome::Stay
            }
            KeyCode::Enter => {
                if let Some(a) = self.artifacts.get(self.selected) {
                    return ArtifactOutcome::Preview { space: a.space.clone(), name: a.name.clone() };
                }
                ArtifactOutcome::Stay
            }
            KeyCode::Char('o' | 'O') => {
                if let Some(a) = self.artifacts.get(self.selected) {
                    return ArtifactOutcome::OpenExternal { space: a.space.clone(), name: a.name.clone() };
                }
                ArtifactOutcome::Stay
            }
            KeyCode::Char('d' | 'D') | KeyCode::Delete if !self.artifacts.is_empty() => {
                self.confirm_delete = true;
                ArtifactOutcome::Stay
            }
            _ => ArtifactOutcome::Stay,
        }
    }

    pub fn footer(&self) -> String {
        if self.confirm_delete {
            let name = self.artifacts.get(self.selected).map(|a| format!("{}.{}", a.name, a.format)).unwrap_or_default();
            return format!("Delete `{name}` and its history? [y]es / any other key cancels");
        }
        if let Some(msg) = &self.message {
            return msg.clone();
        }
        if self.artifacts.is_empty() {
            "No artifacts yet · Esc close".into()
        } else {
            "↑↓ move · Enter preview pane · [o]pen in browser/app · [d]elete · Esc close".into()
        }
    }
}

// ---------------------------------------------------------------------------
// Collapsible right-hand Artifact Drawer
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
pub struct ArtifactDrawer {
    pub info: ArtifactInfo,
    pub content: String,
    pub versions: Vec<u32>,
    pub diff_mode: bool,
    pub diff_text: String,
    pub scroll: usize,
}

impl ArtifactDrawer {
    pub fn load(store: &Spaces, space: &str, name: &str, version: Option<u32>) -> anyhow::Result<Self> {
        let art = store.read_artifact(space, name, version)?;
        let diff_text = store.diff_artifact(space, &art.info.name, None, Some(art.info.version)).unwrap_or_default();
        Ok(Self {
            info: art.info,
            content: art.content,
            versions: art.versions,
            diff_mode: false,
            diff_text,
            scroll: 0,
        })
    }

    pub fn step_version(&mut self, store: &Spaces, delta: isize) {
        if self.versions.len() <= 1 {
            return;
        }
        let cur_idx = self.versions.iter().position(|&v| v == self.info.version).unwrap_or(self.versions.len() - 1);
        let next_idx = if delta < 0 {
            cur_idx.saturating_sub(delta.unsigned_abs())
        } else {
            (cur_idx + delta as usize).min(self.versions.len() - 1)
        };
        if next_idx == cur_idx {
            return;
        }
        let target_ver = self.versions[next_idx];
        if let Ok(loaded) = Self::load(store, &self.info.space, &self.info.name, Some(target_ver)) {
            let diff_mode = self.diff_mode;
            *self = loaded;
            self.diff_mode = diff_mode;
        }
    }

    pub fn toggle_diff(&mut self) {
        self.diff_mode = !self.diff_mode;
        self.scroll = 0;
    }

    pub fn display_text(&self) -> &str {
        if self.diff_mode { &self.diff_text } else { &self.content }
    }
}
