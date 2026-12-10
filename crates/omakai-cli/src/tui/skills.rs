//! The `/skills` modal state: list view with enable/disable toggle and reload, plus a
//! detail view showing metadata, companion files and full body. Drawing lives in `draw.rs`.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use omakai_proto::{SkillDetail, SkillInfo};

const DETAIL_PAGE: usize = 8;

#[derive(Debug, Clone, PartialEq)]
pub enum SkillsOutcome {
    Stay,
    Toggle { name: String, enabled: bool },
    Inspect(String),
    Reload,
    Close,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub enum SkillsView {
    #[default]
    List,
    Detail {
        detail: SkillDetail,
        scroll: usize,
    },
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct SkillsModal {
    pub skills: Vec<SkillInfo>,
    pub selected: usize,
    pub view: SkillsView,
    /// Set while a toggle, inspect or reload call is in flight.
    pub busy: Option<String>,
    pub error: Option<String>,
}

impl SkillsModal {
    pub fn new(skills: Vec<SkillInfo>) -> Self {
        let mut modal = Self::default();
        modal.set_skills(skills);
        modal
    }

    /// Replace the list, keeping the selection on the same skill name when still present.
    pub fn set_skills(&mut self, skills: Vec<SkillInfo>) {
        let wanted = self.skills.get(self.selected).map(|s| s.name.clone());
        self.skills = skills;
        self.busy = None;
        self.error = None;
        self.selected = wanted
            .and_then(|name| self.skills.iter().position(|s| s.name == name))
            .unwrap_or(0)
            .min(self.skills.len().saturating_sub(1));
        if let SkillsView::Detail { detail, .. } = &mut self.view
            && let Some(fresh) = self.skills.iter().find(|s| s.name == detail.info.name)
        {
            detail.info = fresh.clone();
        }
    }

    pub fn set_detail(&mut self, detail: SkillDetail) {
        self.busy = None;
        self.error = None;
        self.view = SkillsView::Detail { detail, scroll: 0 };
    }

    pub fn on_error(&mut self, message: String) {
        self.busy = None;
        self.error = Some(message);
    }

    fn step(&mut self, forward: bool) {
        let n = self.skills.len();
        if n == 0 {
            return;
        }
        self.selected = if forward { (self.selected + 1) % n } else { (self.selected + n - 1) % n };
    }

    pub fn on_key(&mut self, key: KeyEvent) -> SkillsOutcome {
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            return SkillsOutcome::Close;
        }
        match &mut self.view {
            SkillsView::Detail { detail, scroll } => {
                if self.busy.is_some() {
                    if key.code == KeyCode::Esc {
                        self.busy = None;
                        self.view = SkillsView::List;
                    }
                    return SkillsOutcome::Stay;
                }
                match key.code {
                    KeyCode::Esc | KeyCode::Backspace | KeyCode::Char('q') => {
                        self.error = None;
                        self.view = SkillsView::List;
                    }
                    KeyCode::Up | KeyCode::Char('k') => *scroll = scroll.saturating_sub(1),
                    KeyCode::Down | KeyCode::Char('j') => *scroll = scroll.saturating_add(1),
                    KeyCode::PageUp => *scroll = scroll.saturating_sub(DETAIL_PAGE),
                    KeyCode::PageDown => *scroll = scroll.saturating_add(DETAIL_PAGE),
                    KeyCode::Char(' ') | KeyCode::Char('e') => {
                        let name = detail.info.name.clone();
                        let enabled = !detail.info.enabled;
                        self.busy = Some(format!("{} {name}…", if enabled { "Enabling" } else { "Disabling" }));
                        self.error = None;
                        return SkillsOutcome::Toggle { name, enabled };
                    }
                    _ => {}
                }
                SkillsOutcome::Stay
            }
            SkillsView::List => {
                match key.code {
                    KeyCode::Esc | KeyCode::Char('q') => return SkillsOutcome::Close,
                    _ if self.busy.is_some() => {}
                    KeyCode::Up | KeyCode::Char('k') => self.step(false),
                    KeyCode::Down | KeyCode::Char('j') => self.step(true),
                    KeyCode::Char(' ') | KeyCode::Char('e') => {
                        if let Some(skill) = self.skills.get(self.selected) {
                            let name = skill.name.clone();
                            let enabled = !skill.enabled;
                            self.busy = Some(format!("{} {name}…", if enabled { "Enabling" } else { "Disabling" }));
                            self.error = None;
                            return SkillsOutcome::Toggle { name, enabled };
                        }
                    }
                    KeyCode::Enter => {
                        if let Some(skill) = self.skills.get(self.selected) {
                            let name = skill.name.clone();
                            self.busy = Some(format!("Loading {name}…"));
                            self.error = None;
                            return SkillsOutcome::Inspect(name);
                        }
                    }
                    KeyCode::Char('r') => {
                        self.busy = Some("Reloading skills…".into());
                        self.error = None;
                        return SkillsOutcome::Reload;
                    }
                    _ => {}
                }
                SkillsOutcome::Stay
            }
        }
    }

    /// Footer line shown at the bottom of the modal.
    pub fn footer(&self) -> String {
        if let Some(busy) = &self.busy {
            return busy.clone();
        }
        if let Some(error) = &self.error {
            return error.clone();
        }
        match &self.view {
            SkillsView::Detail { .. } => "↑↓ scroll · Space/e toggle · Esc/Backspace back".into(),
            SkillsView::List if self.skills.is_empty() => {
                "No skills found. Create one with: omakai skill new <name> · Esc close".into()
            }
            SkillsView::List => "↑↓ move · Space/e toggle · Enter view · r reload · Esc close".into(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn skill(name: &str, enabled: bool, source: &str) -> SkillInfo {
        SkillInfo {
            name: name.into(),
            description: format!("Desc for {name}"),
            path: format!("/skills/{name}/SKILL.md"),
            enabled,
            source: source.into(),
        }
    }

    fn modal() -> SkillsModal {
        SkillsModal::new(vec![
            skill("alpha", true, "user"),
            skill("beta", false, "bundled"),
            skill("gamma", true, "omarchy"),
        ])
    }

    #[test]
    fn navigation_wraps_with_arrows_and_j_k() {
        let mut m = modal();
        assert_eq!(m.selected, 0);
        m.on_key(key(KeyCode::Up));
        assert_eq!(m.selected, 2);
        m.on_key(key(KeyCode::Char('j')));
        assert_eq!(m.selected, 0);
        m.on_key(key(KeyCode::Down));
        assert_eq!(m.selected, 1);
        m.on_key(key(KeyCode::Char('k')));
        assert_eq!(m.selected, 0);
    }

    #[test]
    fn space_and_e_toggle_and_wait_while_busy() {
        let mut m = modal();
        assert_eq!(
            m.on_key(key(KeyCode::Char(' '))),
            SkillsOutcome::Toggle { name: "alpha".into(), enabled: false }
        );
        assert!(m.busy.is_some());
        assert_eq!(m.on_key(key(KeyCode::Down)), SkillsOutcome::Stay, "ignores navigation while busy");
        m.set_skills(vec![
            skill("alpha", false, "user"),
            skill("beta", false, "bundled"),
            skill("gamma", true, "omarchy"),
        ]);
        assert_eq!(m.busy, None);
        assert_eq!(m.selected, 0);
        assert_eq!(
            m.on_key(key(KeyCode::Char('e'))),
            SkillsOutcome::Toggle { name: "alpha".into(), enabled: true }
        );
    }

    #[test]
    fn enter_inspects_and_esc_or_backspace_returns_to_list() {
        let mut m = modal();
        m.on_key(key(KeyCode::Down));
        assert_eq!(m.on_key(key(KeyCode::Enter)), SkillsOutcome::Inspect("beta".into()));
        m.set_detail(SkillDetail {
            info: skill("beta", false, "bundled"),
            files: vec!["ref.md".into()],
            body: "Line 1\nLine 2\n".into(),
        });
        assert!(matches!(m.view, SkillsView::Detail { scroll: 0, .. }));

        m.on_key(key(KeyCode::Char('j')));
        assert!(matches!(m.view, SkillsView::Detail { scroll: 1, .. }));
        m.on_key(key(KeyCode::Char('k')));
        assert!(matches!(m.view, SkillsView::Detail { scroll: 0, .. }));

        // Backspace returns to list rather than closing the modal.
        assert_eq!(m.on_key(key(KeyCode::Backspace)), SkillsOutcome::Stay);
        assert_eq!(m.view, SkillsView::List);

        // Esc in detail view also returns to list; Esc in list closes.
        m.set_detail(SkillDetail { info: skill("beta", false, "bundled"), files: vec![], body: "x".into() });
        assert_eq!(m.on_key(key(KeyCode::Esc)), SkillsOutcome::Stay);
        assert_eq!(m.view, SkillsView::List);
        assert_eq!(m.on_key(key(KeyCode::Esc)), SkillsOutcome::Close);
    }

    #[test]
    fn reload_and_error_handling() {
        let mut m = modal();
        assert_eq!(m.on_key(key(KeyCode::Char('r'))), SkillsOutcome::Reload);
        assert!(m.busy.is_some());
        m.on_error("disk error".into());
        assert_eq!(m.busy, None);
        assert_eq!(m.footer(), "disk error");
        assert_eq!(m.on_key(key(KeyCode::Char('r'))), SkillsOutcome::Reload);
    }

    #[test]
    fn empty_list_handles_keys_safely() {
        let mut m = SkillsModal::new(vec![]);
        assert_eq!(m.on_key(key(KeyCode::Down)), SkillsOutcome::Stay);
        assert_eq!(m.on_key(key(KeyCode::Char(' '))), SkillsOutcome::Stay);
        assert_eq!(m.on_key(key(KeyCode::Enter)), SkillsOutcome::Stay);
        assert_eq!(m.on_key(key(KeyCode::Char('r'))), SkillsOutcome::Reload);
        assert_eq!(m.on_key(key(KeyCode::Esc)), SkillsOutcome::Close);
    }
}
