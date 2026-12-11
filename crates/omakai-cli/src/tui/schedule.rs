//! Interactive `/schedule` overlay in the chat: see active schedules, reminders and watched
//! files, pause or resume one, and run or remove one after a yes.
//!
//! The overlay only reads the trigger files. Every change goes through the `omakai trigger`
//! command, so the chat and the command line cannot drift apart.

use crossterm::event::{KeyCode, KeyEvent};

use crate::triggers::{self, Trigger};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScheduleItem {
    pub name: String,
    pub schedule: String,
    pub action: String,
    pub condition: Option<String>,
    pub next: String,
    pub enabled: bool,
    pub done_once: bool,
    pub last: String,
}

impl ScheduleItem {
    pub fn from_trigger(t: &Trigger, now: u64) -> Self {
        let state = triggers::state(&t.name);
        let done_once = t.once && state.runs > 0 && !t.enabled;
        let next = if !t.enabled {
            if done_once { "done".into() } else { "paused".into() }
        } else if t.watch.is_some() {
            "watching".into()
        } else {
            match t.next_run(&state).map(|ts| ts.saturating_sub(now)) {
                None => "done".into(),
                Some(left) if left < 60 => "due now".into(),
                Some(left) => format!("in {}", triggers::span(left)),
            }
        };
        let last = if state.runs == 0 {
            "not run yet".into()
        } else if !state.ok || state.summary.starts_with("skipped:") {
            state.summary
        } else {
            format!("ok: {}", state.summary)
        };
        Self {
            name: t.name.clone(),
            schedule: t.schedule_label(),
            action: t.action(),
            condition: t.condition_label(),
            next,
            enabled: t.enabled,
            done_once,
            last,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScheduleOutcome {
    Stay,
    Close,
    Toggle { name: String, enabled: bool },
    Run(String),
    Remove(String),
}

/// What is waiting for a yes: neither runs on one key press.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Confirm {
    Run(String),
    Remove(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScheduleOverlay {
    pub items: Vec<ScheduleItem>,
    pub selected: usize,
    pub confirm: Option<Confirm>,
    pub message: Option<String>,
}

impl ScheduleOverlay {
    pub fn load() -> Self {
        Self::new(Self::read_items())
    }

    /// The triggers as they are on disk now. A file that cannot be read is left out without
    /// a word: printing here would land in the middle of the chat screen, and
    /// `omakai trigger list` says what is wrong with it.
    pub fn read_items() -> Vec<ScheduleItem> {
        let now = triggers::now();
        triggers::load_each().into_iter().filter_map(|(_, loaded)| loaded.ok()).map(|t| ScheduleItem::from_trigger(&t, now)).collect()
    }

    pub fn new(items: Vec<ScheduleItem>) -> Self {
        Self { items, selected: 0, confirm: None, message: None }
    }

    pub fn refresh(&mut self, items: Vec<ScheduleItem>, message: Option<String>) {
        self.items = items;
        if self.selected >= self.items.len() {
            self.selected = self.items.len().saturating_sub(1);
        }
        self.confirm = None;
        self.message = message;
    }

    pub fn current(&self) -> Option<&ScheduleItem> {
        self.items.get(self.selected)
    }

    pub fn on_key(&mut self, key: KeyEvent) -> ScheduleOutcome {
        if let Some(confirm) = self.confirm.clone() {
            return match key.code {
                KeyCode::Char('y' | 'Y') => {
                    self.confirm = None;
                    match confirm {
                        Confirm::Run(name) => ScheduleOutcome::Run(name),
                        Confirm::Remove(name) => ScheduleOutcome::Remove(name),
                    }
                }
                KeyCode::Char('n' | 'N') | KeyCode::Esc => {
                    self.confirm = None;
                    ScheduleOutcome::Stay
                }
                _ => ScheduleOutcome::Stay,
            };
        }

        self.message = None;
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => ScheduleOutcome::Close,
            KeyCode::Up | KeyCode::Char('k') => {
                self.selected = self.selected.saturating_sub(1);
                ScheduleOutcome::Stay
            }
            KeyCode::Down | KeyCode::Char('j') => {
                if !self.items.is_empty() {
                    self.selected = (self.selected + 1).min(self.items.len() - 1);
                }
                ScheduleOutcome::Stay
            }
            KeyCode::Char(' ') | KeyCode::Char('e') => {
                let Some(item) = self.current() else { return ScheduleOutcome::Stay };
                ScheduleOutcome::Toggle { name: item.name.clone(), enabled: !item.enabled }
            }
            KeyCode::Char('r') => {
                if let Some(item) = self.current() {
                    self.confirm = Some(Confirm::Run(item.name.clone()));
                }
                ScheduleOutcome::Stay
            }
            KeyCode::Char('d' | 'x') | KeyCode::Delete => {
                if let Some(item) = self.current() {
                    self.confirm = Some(Confirm::Remove(item.name.clone()));
                }
                ScheduleOutcome::Stay
            }
            _ => ScheduleOutcome::Stay,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::KeyModifiers;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn sample() -> Vec<ScheduleItem> {
        vec![
            ScheduleItem {
                name: "school-briefing".into(),
                schedule: "daily at 17:00".into(),
                action: "asks Omakai: briefing".into(),
                condition: Some("if there are new school messages".into()),
                next: "in 4h 20m".into(),
                enabled: true,
                done_once: false,
                last: "not run yet".into(),
            },
            ScheduleItem {
                name: "take-vitamins".into(),
                schedule: "once at 07:00".into(),
                action: "reminds: Take your vitamins".into(),
                condition: None,
                next: "in 7h 30m".into(),
                enabled: true,
                done_once: false,
                last: "not run yet".into(),
            },
        ]
    }

    #[test]
    fn navigate_toggle_run_and_confirm_cancel() {
        let mut ov = ScheduleOverlay::new(sample());
        assert_eq!(ov.on_key(key(KeyCode::Char('j'))), ScheduleOutcome::Stay);
        assert_eq!(ov.current().unwrap().name, "take-vitamins");

        // Space toggles pause/resume.
        assert_eq!(ov.on_key(key(KeyCode::Char(' '))), ScheduleOutcome::Toggle { name: "take-vitamins".into(), enabled: false });

        // `r` asks first, and only a yes runs it. Enter runs nothing.
        assert_eq!(ov.on_key(key(KeyCode::Enter)), ScheduleOutcome::Stay);
        assert_eq!(ov.confirm, None);
        assert_eq!(ov.on_key(key(KeyCode::Char('r'))), ScheduleOutcome::Stay);
        assert_eq!(ov.confirm, Some(Confirm::Run("take-vitamins".into())));
        for other in [KeyCode::Enter, KeyCode::Char(' '), KeyCode::Char('r'), KeyCode::Down] {
            assert_eq!(ov.on_key(key(other)), ScheduleOutcome::Stay);
            assert_eq!(ov.confirm, Some(Confirm::Run("take-vitamins".into())), "{other:?} must not answer");
        }
        assert_eq!(ov.on_key(key(KeyCode::Char('y'))), ScheduleOutcome::Run("take-vitamins".into()));
        assert_eq!(ov.confirm, None);

        // `d` asks for confirmation first; `n` aborts, `y` removes.
        assert_eq!(ov.on_key(key(KeyCode::Char('d'))), ScheduleOutcome::Stay);
        assert_eq!(ov.confirm, Some(Confirm::Remove("take-vitamins".into())));
        assert_eq!(ov.on_key(key(KeyCode::Char('n'))), ScheduleOutcome::Stay);
        assert_eq!(ov.confirm, None);

        assert_eq!(ov.on_key(key(KeyCode::Char('d'))), ScheduleOutcome::Stay);
        assert_eq!(ov.on_key(key(KeyCode::Char('y'))), ScheduleOutcome::Remove("take-vitamins".into()));

        assert_eq!(ov.on_key(key(KeyCode::Esc)), ScheduleOutcome::Close);
    }

    #[test]
    fn nothing_happens_on_an_empty_list() {
        let mut ov = ScheduleOverlay::new(vec![]);
        for code in [KeyCode::Char(' '), KeyCode::Char('r'), KeyCode::Char('d'), KeyCode::Enter, KeyCode::Down, KeyCode::Up] {
            assert_eq!(ov.on_key(key(code)), ScheduleOutcome::Stay);
            assert_eq!(ov.confirm, None);
        }
    }
}
