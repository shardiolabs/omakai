//! The recipe picker's state: a list in the order `model list` prints it, navigation over
//! every row (while blocking selection of recipes that do not fit), and switch progress.
//! Drawing lives in `draw.rs`.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use omakai_proto::RecipeInfo;

#[derive(Debug, Clone, PartialEq)]
pub enum Outcome {
    /// Nothing for the caller to do.
    Stay,
    /// Switch to this recipe.
    Use(String),
    /// Open the Connect Endpoint modal.
    Connect,
    Close,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Picker {
    pub recipes: Vec<RecipeInfo>,
    pub selected: usize,
    /// Set while a switch runs: the recipe being started.
    pub switching: Option<String>,
    /// The latest `Progress` message of the switch.
    pub progress: Option<String>,
    pub error: Option<String>,
}

impl Picker {
    pub fn new(recipes: Vec<RecipeInfo>) -> Self {
        let mut picker = Self::default();
        picker.set_recipes(recipes);
        picker
    }

    /// Replace the list, keeping the selection on the same recipe when it is still there.
    pub fn set_recipes(&mut self, recipes: Vec<RecipeInfo>) {
        let wanted = self.recipes.get(self.selected).map(|r| r.name.clone());
        // The same order as `model list`, so what does not fit stays out of the way at the end.
        self.recipes = crate::render::recipe_order(&recipes);
        let fits = |r: &RecipeInfo| r.unfit_reason.is_none();
        self.selected = wanted
            .and_then(|name| self.recipes.iter().position(|r| r.name == name))
            .or_else(|| self.recipes.iter().position(|r| r.active && fits(r)))
            .or_else(|| self.recipes.iter().position(fits))
            .unwrap_or(0);
    }

    pub fn can_choose(&self) -> bool {
        self.recipes.get(self.selected).is_some_and(|r| r.unfit_reason.is_none())
    }

    fn step(&mut self, forward: bool) {
        let n = self.recipes.len();
        if n == 0 {
            return;
        }
        self.selected = if forward { (self.selected + 1) % n } else { (self.selected + n - 1) % n };
    }

    pub fn on_key(&mut self, key: KeyEvent) -> Outcome {
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            return Outcome::Close;
        }
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => return Outcome::Close,
            _ if self.switching.is_some() => {}
            KeyCode::Up | KeyCode::Char('k') => self.step(false),
            KeyCode::Down | KeyCode::Char('j') => self.step(true),
            KeyCode::Char('a') => return Outcome::Connect,
            KeyCode::Enter if self.can_choose() => {
                let name = self.recipes[self.selected].name.clone();
                self.switching = Some(name.clone());
                self.progress = None;
                self.error = None;
                return Outcome::Use(name);
            }
            _ => {}
        }
        Outcome::Stay
    }

    pub fn on_progress(&mut self, stage: &str, message: &str) {
        self.progress = Some(format!("{stage}: {message}"));
    }

    pub fn on_error(&mut self, message: String) {
        self.switching = None;
        self.progress = None;
        self.error = Some(message);
    }

    /// The line under the list: what is happening, or which keys work.
    pub fn footer(&self) -> String {
        if let Some(name) = &self.switching {
            return match &self.progress {
                Some(p) => p.clone(),
                None => format!("Switching to {name}…"),
            };
        }
        if let Some(error) = &self.error {
            return error.clone();
        }
        if self.recipes.is_empty() {
            return "No models · a connect endpoint · Esc close · or run: omakai model setup / add".into();
        }
        if let Some(reason) = self.recipes.get(self.selected).and_then(|r| r.unfit_reason.as_deref()) {
            return format!("↑↓ move · a connect endpoint · Esc close · Does not fit: {reason}");
        }
        "↑↓ move · Enter use · a connect endpoint · Esc close".into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn recipe(name: &str, active: bool, unfit: bool) -> RecipeInfo {
        RecipeInfo { name: name.into(), active, unfit_reason: unfit.then(|| "too big".to_string()), ..Default::default() }
    }

    /// Shown as `c` (in use), `a`, `d`, then `big`, which does not fit.
    fn picker() -> Picker {
        Picker::new(vec![recipe("a", false, false), recipe("big", false, true), recipe("c", true, false), recipe("d", false, false)])
    }

    fn selected(p: &Picker) -> &str {
        &p.recipes[p.selected].name
    }

    #[test]
    fn the_list_is_in_the_order_model_list_prints_with_what_does_not_fit_last() {
        let waiting = RecipeInfo { needs_setup: Some("needs Keystone, which is not installed".into()), recommended: true, ..recipe("w", false, false) };
        let ready = RecipeInfo { downloaded: true, ..recipe("r", false, false) };
        let p = Picker::new(vec![recipe("big", false, true), recipe("a", false, false), ready, waiting]);
        assert_eq!(p.recipes.iter().map(|r| r.name.as_str()).collect::<Vec<_>>(), ["w", "r", "a", "big"]);
        // A model that waits for Keystone can be chosen: the daemon answers with what to run.
        assert_eq!(selected(&p), "w");
        assert!(p.can_choose());
    }

    #[test]
    fn starts_on_the_active_recipe() {
        assert_eq!(selected(&picker()), "c");
        assert_eq!(selected(&Picker::new(vec![recipe("big", true, true), recipe("b", false, false)])), "b");
        assert_eq!(Picker::new(vec![]).selected, 0);
    }

    #[test]
    fn moving_navigates_every_row_including_unfit_ones_and_wraps() {
        let mut p = picker();
        p.on_key(key(KeyCode::Up));
        assert_eq!(selected(&p), "big", "wrapped onto unfit row so user can inspect it");
        assert!(!p.can_choose());
        assert_eq!(p.on_key(key(KeyCode::Enter)), Outcome::Stay, "unfit row cannot be chosen");
        assert!(p.footer().contains("Does not fit: too big"), "{}", p.footer());
        assert_eq!(p.on_key(key(KeyCode::Char('a'))), Outcome::Connect);
        p.on_key(key(KeyCode::Up));
        assert_eq!(selected(&p), "d");
        assert!(p.can_choose());
        p.on_key(key(KeyCode::Down));
        p.on_key(key(KeyCode::Down));
        assert_eq!(selected(&p), "c", "wrapped back around to active row");
    }

    #[test]
    fn enter_uses_the_selected_recipe_once() {
        let mut p = picker();
        assert_eq!(p.on_key(key(KeyCode::Enter)), Outcome::Use("c".into()));
        assert_eq!(p.switching.as_deref(), Some("c"));
        assert_eq!(p.on_key(key(KeyCode::Enter)), Outcome::Stay, "no second switch while one runs");
        assert_eq!(p.on_key(key(KeyCode::Down)), Outcome::Stay);
        assert_eq!(selected(&p), "c");
        p.on_progress("start", "Starting c");
        assert_eq!(p.footer(), "start: Starting c");
    }

    #[test]
    fn an_unfit_only_list_can_be_navigated_but_not_chosen() {
        let mut p = Picker::new(vec![recipe("big-a", false, true), recipe("big-b", false, true)]);
        assert_eq!(selected(&p), "big-a");
        assert_eq!(p.on_key(key(KeyCode::Enter)), Outcome::Stay);
        assert_eq!(p.on_key(key(KeyCode::Down)), Outcome::Stay);
        assert_eq!(selected(&p), "big-b");
        assert_eq!(p.on_key(key(KeyCode::Enter)), Outcome::Stay);
        assert!(p.footer().contains("Does not fit: too big"), "{}", p.footer());
        let mut empty = Picker::new(vec![]);
        assert_eq!(empty.on_key(key(KeyCode::Down)), Outcome::Stay);
        assert_eq!(empty.on_key(key(KeyCode::Enter)), Outcome::Stay);
        assert!(empty.footer().contains("connect endpoint"), "{}", empty.footer());
        assert_eq!(empty.on_key(key(KeyCode::Char('a'))), Outcome::Connect);
    }

    #[test]
    fn an_error_ends_the_switch_and_is_shown() {
        let mut p = picker();
        p.on_key(key(KeyCode::Enter));
        p.on_error("c failed its check; went back to a.".into());
        assert_eq!(p.switching, None);
        assert_eq!(p.footer(), "c failed its check; went back to a.");
        assert_eq!(p.on_key(key(KeyCode::Enter)), Outcome::Use("c".into()));
    }

    #[test]
    fn esc_and_ctrl_c_close() {
        assert_eq!(picker().on_key(key(KeyCode::Esc)), Outcome::Close);
        assert_eq!(picker().on_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)), Outcome::Close);
    }

    #[test]
    fn a_new_list_keeps_the_selection_by_name() {
        let mut p = picker();
        p.on_key(key(KeyCode::Down));
        assert_eq!(selected(&p), "a");
        p.set_recipes(vec![recipe("d", false, false), recipe("a", false, false), recipe("c", true, false)]);
        assert_eq!(selected(&p), "a");
    }
}
