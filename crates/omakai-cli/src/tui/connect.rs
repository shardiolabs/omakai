//! Interactive modal to connect any OpenAI-compatible endpoint from `/model` or `/connect`.
//!
//! Two-step reducer with no terminal or network side effects:
//! 1. Enter URL and optional API key (masked; never logged or sent over the daemon socket).
//! 2. Pick a model discovered from `GET <base>/models` (with live filter) or enter a model ID manually.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use omakai_model::endpoint_connect::{DiscoveredModel, ProbeOutcome, normalize_base_url, suggest_name};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnectField {
    Url,
    ApiKey,
}

#[derive(Debug, Clone, PartialEq)]
pub enum ConnectStep {
    Input {
        focus: ConnectField,
        url: String,
        api_key: String,
    },
    Probing {
        url: String,
        api_key: String,
    },
    ChooseModel {
        base_url: String,
        api_key: String,
        models: Vec<DiscoveredModel>,
        filter: String,
        selected: usize,
        manual: bool,
        manual_model: String,
        note: Option<String>,
    },
    Connecting {
        base_url: String,
        api_key: String,
        models: Vec<DiscoveredModel>,
        manual: bool,
        note: Option<String>,
        name: String,
        model: String,
        stage: String,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub enum ConnectOutcome {
    Stay,
    Close,
    Probe {
        url: String,
        api_key: Option<String>,
    },
    Connect {
        name: String,
        base_url: String,
        model: String,
        api_key: Option<String>,
        context_tokens: Option<u32>,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub struct ConnectModal {
    pub step: ConnectStep,
    pub error: Option<String>,
    /// True when opened from `/model`, so closing returns to the model picker.
    pub return_to_picker: bool,
    pub existing_names: Vec<String>,
}

impl ConnectModal {
    pub fn new(existing_names: Vec<String>, return_to_picker: bool) -> Self {
        Self::with_url(String::new(), existing_names, return_to_picker)
    }

    pub fn with_url(url: String, existing_names: Vec<String>, return_to_picker: bool) -> Self {
        Self {
            step: ConnectStep::Input { focus: ConnectField::Url, url, api_key: String::new() },
            error: None,
            return_to_picker,
            existing_names,
        }
    }

    pub fn filtered_models<'a>(models: &'a [DiscoveredModel], filter: &str) -> Vec<&'a DiscoveredModel> {
        let needle = filter.trim().to_ascii_lowercase();
        models
            .iter()
            .filter(|m| needle.is_empty() || m.id.to_ascii_lowercase().contains(&needle))
            .collect()
    }

    pub fn on_key(&mut self, key: KeyEvent) -> ConnectOutcome {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if ctrl && key.code == KeyCode::Char('c') {
            return ConnectOutcome::Close;
        }
        match &mut self.step {
            ConnectStep::Input { focus, url, api_key } => match key.code {
                KeyCode::Esc => return ConnectOutcome::Close,
                KeyCode::Tab | KeyCode::BackTab | KeyCode::Up | KeyCode::Down => {
                    *focus = match *focus {
                        ConnectField::Url => ConnectField::ApiKey,
                        ConnectField::ApiKey => ConnectField::Url,
                    };
                }
                KeyCode::Backspace => {
                    self.error = None;
                    match *focus {
                        ConnectField::Url => {
                            url.pop();
                        }
                        ConnectField::ApiKey => {
                            api_key.pop();
                        }
                    }
                }
                KeyCode::Char('u') if ctrl => {
                    self.error = None;
                    match *focus {
                        ConnectField::Url => url.clear(),
                        ConnectField::ApiKey => api_key.clear(),
                    }
                }
                KeyCode::Char(c) if !ctrl && !key.modifiers.contains(KeyModifiers::ALT) => {
                    self.error = None;
                    match *focus {
                        ConnectField::Url => url.push(c),
                        ConnectField::ApiKey => api_key.push(c),
                    }
                }
                KeyCode::Enter => {
                    let normalized = match normalize_base_url(url) {
                        Ok(u) => u,
                        Err(e) => {
                            self.error = Some(format!("{e:#}"));
                            return ConnectOutcome::Stay;
                        }
                    };
                    let key_opt = (!api_key.trim().is_empty()).then(|| api_key.trim().to_string());
                    let saved_key = api_key.clone();
                    self.error = None;
                    self.step = ConnectStep::Probing { url: normalized.clone(), api_key: saved_key };
                    return ConnectOutcome::Probe { url: normalized, api_key: key_opt };
                }
                _ => {}
            },
            ConnectStep::Probing { url, api_key } => {
                if key.code == KeyCode::Esc {
                    let url = url.clone();
                    let api_key = api_key.clone();
                    self.step = ConnectStep::Input { focus: ConnectField::Url, url, api_key };
                }
            }
            ConnectStep::ChooseModel { base_url, api_key, models, filter, selected, manual, manual_model, note } => match key.code {
                KeyCode::Esc => {
                    let url = base_url.clone();
                    let key_val = api_key.clone();
                    self.error = None;
                    self.step = ConnectStep::Input { focus: ConnectField::Url, url, api_key: key_val };
                }
                KeyCode::Tab => {
                    self.error = None;
                    if !models.is_empty() {
                        *manual = !*manual;
                    }
                }
                KeyCode::Up if !*manual => {
                    let n = Self::filtered_models(models, filter).len();
                    if n > 0 {
                        *selected = (*selected + n - 1) % n;
                    }
                }
                KeyCode::Down if !*manual => {
                    let n = Self::filtered_models(models, filter).len();
                    if n > 0 {
                        *selected = (*selected + 1) % n;
                    }
                }
                KeyCode::Backspace => {
                    self.error = None;
                    if *manual {
                        manual_model.pop();
                    } else {
                        filter.pop();
                        *selected = 0;
                    }
                }
                KeyCode::Char('u') if ctrl => {
                    self.error = None;
                    if *manual {
                        manual_model.clear();
                    } else {
                        filter.clear();
                        *selected = 0;
                    }
                }
                KeyCode::Char(c) if !ctrl && !key.modifiers.contains(KeyModifiers::ALT) => {
                    self.error = None;
                    if *manual {
                        manual_model.push(c);
                    } else {
                        filter.push(c);
                        *selected = 0;
                    }
                }
                KeyCode::Enter => {
                    let (chosen_id, context_tokens) = if *manual {
                        let id = manual_model.trim().to_string();
                        if id.is_empty() {
                            self.error = Some("Enter a model ID first.".into());
                            return ConnectOutcome::Stay;
                        }
                        let ctx = models.iter().find(|m| m.id == id).and_then(|m| m.context_tokens);
                        (id, ctx)
                    } else {
                        let visible = Self::filtered_models(models, filter);
                        let Some(picked) = visible.get(*selected).copied() else {
                            self.error = Some("No model matches the filter. Press Tab to enter a model ID manually.".into());
                            return ConnectOutcome::Stay;
                        };
                        (picked.id.clone(), picked.context_tokens)
                    };
                    let name = suggest_name(base_url, &chosen_id, &self.existing_names);
                    let key_opt = (!api_key.trim().is_empty()).then(|| api_key.trim().to_string());
                    let base = base_url.clone();
                    let saved_key = api_key.clone();
                    let saved_models = models.clone();
                    let saved_manual = *manual;
                    let saved_note = note.clone();
                    self.error = None;
                    self.step = ConnectStep::Connecting {
                        base_url: base.clone(),
                        api_key: saved_key,
                        models: saved_models,
                        manual: saved_manual,
                        note: saved_note,
                        name: name.clone(),
                        model: chosen_id.clone(),
                        stage: format!("Connecting {name}…"),
                    };
                    return ConnectOutcome::Connect {
                        name,
                        base_url: base,
                        model: chosen_id,
                        api_key: key_opt,
                        context_tokens,
                    };
                }
                _ => {}
            },
            ConnectStep::Connecting { .. } => {
                if key.code == KeyCode::Esc {
                    return ConnectOutcome::Close;
                }
            }
        }
        ConnectOutcome::Stay
    }

    pub fn on_paste(&mut self, text: &str) {
        let clean: String = text.chars().filter(|c| *c != '\r' && *c != '\n').collect();
        if clean.is_empty() {
            return;
        }
        match &mut self.step {
            ConnectStep::Input { focus, url, api_key } => {
                self.error = None;
                match *focus {
                    ConnectField::Url => url.push_str(clean.trim()),
                    ConnectField::ApiKey => api_key.push_str(clean.trim()),
                }
            }
            ConnectStep::ChooseModel { filter, selected, manual, manual_model, .. } => {
                self.error = None;
                if *manual {
                    manual_model.push_str(clean.trim());
                } else {
                    filter.push_str(clean.trim());
                    *selected = 0;
                }
            }
            ConnectStep::Probing { .. } | ConnectStep::Connecting { .. } => {}
        }
    }

    pub fn on_probed(&mut self, result: Result<ProbeOutcome, String>) {
        let ConnectStep::Probing { url, api_key } = &self.step else { return };
        let url = url.clone();
        let api_key = api_key.clone();
        match result {
            Ok(outcome) => {
                self.error = None;
                let manual = outcome.models.is_empty();
                self.step = ConnectStep::ChooseModel {
                    base_url: outcome.base_url,
                    api_key,
                    models: outcome.models,
                    filter: String::new(),
                    selected: 0,
                    manual,
                    manual_model: String::new(),
                    note: outcome.note,
                };
            }
            Err(err) => {
                let focus = if err.contains("401") || err.contains("403") {
                    ConnectField::ApiKey
                } else {
                    ConnectField::Url
                };
                self.error = Some(err);
                self.step = ConnectStep::Input { focus, url, api_key };
            }
        }
    }

    pub fn on_progress(&mut self, stage: &str, message: &str) {
        if let ConnectStep::Connecting { stage: current, .. } = &mut self.step {
            *current = format!("{stage}: {message}");
        }
    }

    pub fn on_connect_error(&mut self, message: String) {
        if let ConnectStep::Connecting { base_url, api_key, models, manual, note, model, .. } = &self.step {
            let base_url = base_url.clone();
            let api_key = api_key.clone();
            let models = models.clone();
            let manual = *manual;
            let note = note.clone();
            let manual_model = if manual { model.clone() } else { String::new() };
            let selected = models.iter().position(|m| m.id == *model).unwrap_or(0);
            self.step = ConnectStep::ChooseModel {
                base_url,
                api_key,
                models,
                filter: String::new(),
                selected,
                manual,
                manual_model,
                note,
            };
        }
        self.error = Some(message);
    }

    pub fn footer(&self) -> String {
        if let Some(err) = &self.error {
            return err.clone();
        }
        match &self.step {
            ConnectStep::Input { .. } => "Tab switch field · Enter check server · Esc back".into(),
            ConnectStep::Probing { url, .. } => format!("Checking {url}… · Esc cancel"),
            ConnectStep::ChooseModel { models, manual, .. } => {
                if *manual {
                    if models.is_empty() {
                        "Type model ID · Enter connect · Esc back".into()
                    } else {
                        "Type model ID · Tab list · Enter connect · Esc back".into()
                    }
                } else {
                    "Type to filter · ↑↓ move · Tab custom ID · Enter connect · Esc back".into()
                }
            }
            ConnectStep::Connecting { stage, .. } => stage.clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    #[test]
    fn probe_flow_filters_models_and_emits_connect_with_context() {
        let mut m = ConnectModal::new(vec!["gpt-4o".into()], true);
        m.on_paste("api.openai.com\n");
        m.on_key(key(KeyCode::Tab));
        m.on_paste("sk-live-secret");
        assert_eq!(
            m.on_key(key(KeyCode::Enter)),
            ConnectOutcome::Probe { url: "https://api.openai.com".into(), api_key: Some("sk-live-secret".into()) }
        );

        m.on_probed(Ok(ProbeOutcome {
            base_url: "https://api.openai.com/v1".into(),
            models: vec![
                DiscoveredModel { id: "gpt-4o".into(), context_tokens: Some(128_000) },
                DiscoveredModel { id: "gpt-4o-mini".into(), context_tokens: Some(128_000) },
            ],
            note: None,
        }));

        // Type filter to select gpt-4o-mini.
        for c in "mini".chars() {
            assert_eq!(m.on_key(key(KeyCode::Char(c))), ConnectOutcome::Stay);
        }
        assert_eq!(
            m.on_key(key(KeyCode::Enter)),
            ConnectOutcome::Connect {
                name: "gpt-4o-mini".into(),
                base_url: "https://api.openai.com/v1".into(),
                model: "gpt-4o-mini".into(),
                api_key: Some("sk-live-secret".into()),
                context_tokens: Some(128_000),
            }
        );
    }

    #[test]
    fn unauthorized_probe_focuses_api_key_field() {
        let mut m = ConnectModal::with_url("https://api.example.com/v1".into(), vec![], false);
        assert!(matches!(m.on_key(key(KeyCode::Enter)), ConnectOutcome::Probe { .. }));
        m.on_probed(Err("The server at https://api.example.com/v1 returned HTTP 401 — check the API key.".into()));
        assert!(matches!(m.step, ConnectStep::Input { focus: ConnectField::ApiKey, .. }));
        assert!(m.footer().contains("401"));
    }

    #[test]
    fn empty_models_list_switches_to_manual_id_entry() {
        let mut m = ConnectModal::with_url("http://127.0.0.1:8080".into(), vec![], true);
        assert!(matches!(m.on_key(key(KeyCode::Enter)), ConnectOutcome::Probe { .. }));
        m.on_probed(Ok(ProbeOutcome {
            base_url: "http://127.0.0.1:8080/v1".into(),
            models: vec![],
            note: Some("No /models".into()),
        }));
        m.on_paste("my-custom-model");
        assert_eq!(
            m.on_key(key(KeyCode::Enter)),
            ConnectOutcome::Connect {
                name: "my-custom-model".into(),
                base_url: "http://127.0.0.1:8080/v1".into(),
                model: "my-custom-model".into(),
                api_key: None,
                context_tokens: None,
            }
        );
    }
}
