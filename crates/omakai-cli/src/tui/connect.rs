//! Interactive modal to connect any OpenAI-compatible endpoint from `/model` or `/connect`.
//!
//! Two-step reducer with no terminal or network side effects:
//! 1. Enter URL and optional API key (masked; redacted in `Debug`, never logged or sent over the daemon socket).
//! 2. Pick a model discovered from `GET <base>/models` (with live filter) or enter a model ID manually.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use omakai_model::endpoint_connect::{
    DiscoveredModel, ProbeError, ProbeErrorKind, ProbeOutcome, is_cleartext_remote, normalize_base_url, suggest_name,
};

/// Secret wrapper whose `Debug` output never reveals its contents.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct RedactedSecret(String);

impl RedactedSecret {
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn trim(&self) -> &str {
        self.0.trim()
    }

    pub fn push(&mut self, c: char) {
        self.0.push(c);
    }

    pub fn pop(&mut self) -> Option<char> {
        self.0.pop()
    }

    pub fn clear(&mut self) {
        self.0.clear();
    }

    pub fn push_str(&mut self, s: &str) {
        self.0.push_str(s);
    }

    pub fn char_count(&self) -> usize {
        self.0.chars().count()
    }
}

impl std::fmt::Debug for RedactedSecret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("<redacted>")
    }
}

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
        api_key: RedactedSecret,
    },
    Probing {
        seq: u64,
        url: String,
        api_key: RedactedSecret,
    },
    ChooseModel {
        base_url: String,
        api_key: RedactedSecret,
        models: Vec<DiscoveredModel>,
        filter: String,
        selected: usize,
        manual: bool,
        manual_model: String,
        note: Option<String>,
    },
    Connecting {
        base_url: String,
        api_key: RedactedSecret,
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
        seq: u64,
        url: String,
        api_key: Option<RedactedSecret>,
    },
    Connect {
        name: String,
        base_url: String,
        model: String,
        api_key: Option<RedactedSecret>,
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
    /// Monotonic probe sequence number so stale probe replies after Esc/edit are dropped.
    probe_seq: u64,
}

impl ConnectModal {
    pub fn new(existing_names: Vec<String>, return_to_picker: bool) -> Self {
        Self::with_url(String::new(), existing_names, return_to_picker)
    }

    pub fn with_url(url: String, existing_names: Vec<String>, return_to_picker: bool) -> Self {
        Self {
            step: ConnectStep::Input { focus: ConnectField::Url, url, api_key: RedactedSecret::default() },
            error: None,
            return_to_picker,
            existing_names,
            probe_seq: 0,
        }
    }

    pub fn note_saved_name(&mut self, name: String) {
        if !self.existing_names.iter().any(|n| n == &name) {
            self.existing_names.push(name);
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
                    let key_opt = (!api_key.trim().is_empty()).then(|| RedactedSecret::new(api_key.trim()));
                    let saved_key = api_key.clone();
                    self.probe_seq = self.probe_seq.wrapping_add(1);
                    let seq = self.probe_seq;
                    self.error = None;
                    self.step = ConnectStep::Probing { seq, url: normalized.clone(), api_key: saved_key };
                    return ConnectOutcome::Probe { seq, url: normalized, api_key: key_opt };
                }
                _ => {}
            },
            ConnectStep::Probing { url, api_key, .. } => {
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
                        if id.chars().any(char::is_control) {
                            self.error = Some("Model ID must not contain control characters.".into());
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
                    let key_opt = (!api_key.trim().is_empty()).then(|| RedactedSecret::new(api_key.trim()));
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
                        stage: format!("Saving {name}…"),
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
        // Take the first non-empty line so a multi-line clipboard paste does not join lines into a URL or key.
        let clean = text
            .lines()
            .map(str::trim)
            .find(|line| !line.is_empty())
            .unwrap_or_default()
            .chars()
            .filter(|c| !c.is_control())
            .collect::<String>();
        if clean.is_empty() {
            return;
        }
        match &mut self.step {
            ConnectStep::Input { focus, url, api_key } => {
                self.error = None;
                match *focus {
                    ConnectField::Url => url.push_str(&clean),
                    ConnectField::ApiKey => api_key.push_str(&clean),
                }
            }
            ConnectStep::ChooseModel { filter, selected, manual, manual_model, .. } => {
                self.error = None;
                if *manual {
                    manual_model.push_str(&clean);
                } else {
                    filter.push_str(&clean);
                    *selected = 0;
                }
            }
            ConnectStep::Probing { .. } | ConnectStep::Connecting { .. } => {}
        }
    }

    pub fn on_probed(&mut self, seq: u64, result: Result<ProbeOutcome, ProbeError>) {
        let ConnectStep::Probing { seq: current, url, api_key } = &self.step else { return };
        if *current != seq {
            return;
        }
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
                let focus = if err.kind == ProbeErrorKind::Unauthorized {
                    ConnectField::ApiKey
                } else {
                    ConnectField::Url
                };
                self.error = Some(err.message);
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

    pub fn cleartext_warning(&self) -> bool {
        match &self.step {
            ConnectStep::Input { url, api_key, .. } => {
                !api_key.trim().is_empty() && normalize_base_url(url).is_ok_and(|u| is_cleartext_remote(&u))
            }
            _ => false,
        }
    }

    pub fn footer(&self) -> String {
        if let Some(err) = &self.error {
            return err.clone();
        }
        if self.cleartext_warning() {
            return "Warning: API key will be sent over plain http:// · Tab switch · Enter check".into();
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
        m.on_paste("api.openai.com\nignored second line");
        m.on_key(key(KeyCode::Tab));
        m.on_paste("sk-live-secret");
        // Debug output must never leak the API key.
        assert!(!format!("{m:?}").contains("sk-live-secret"));

        let outcome = m.on_key(key(KeyCode::Enter));
        let ConnectOutcome::Probe { seq, url, api_key } = outcome else { panic!("expected Probe") };
        assert_eq!(url, "https://api.openai.com");
        assert_eq!(api_key.as_ref().map(RedactedSecret::as_str), Some("sk-live-secret"));

        m.on_probed(
            seq,
            Ok(ProbeOutcome {
                base_url: "https://api.openai.com/v1".into(),
                models: vec![
                    DiscoveredModel { id: "gpt-4o".into(), context_tokens: Some(128_000) },
                    DiscoveredModel { id: "gpt-4o-mini".into(), context_tokens: Some(128_000) },
                ],
                note: None,
            }),
        );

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
                api_key: Some(RedactedSecret::new("sk-live-secret")),
                context_tokens: Some(128_000),
            }
        );
    }

    #[test]
    fn stale_probe_result_after_esc_and_retry_is_ignored() {
        let mut m = ConnectModal::with_url("http://127.0.0.1:8080".into(), vec![], true);
        let ConnectOutcome::Probe { seq: seq1, .. } = m.on_key(key(KeyCode::Enter)) else { panic!() };
        m.on_key(key(KeyCode::Esc));
        m.on_key(key(KeyCode::Backspace));
        m.on_key(key(KeyCode::Char('1')));
        let ConnectOutcome::Probe { seq: seq2, .. } = m.on_key(key(KeyCode::Enter)) else { panic!() };
        assert_ne!(seq1, seq2);

        // Late result from first probe is ignored.
        m.on_probed(
            seq1,
            Ok(ProbeOutcome {
                base_url: "http://127.0.0.1:8080/v1".into(),
                models: vec![DiscoveredModel { id: "wrong".into(), context_tokens: None }],
                note: None,
            }),
        );
        assert!(matches!(m.step, ConnectStep::Probing { seq, .. } if seq == seq2));

        // Second probe result applies.
        m.on_probed(
            seq2,
            Ok(ProbeOutcome {
                base_url: "http://127.0.0.1:8081/v1".into(),
                models: vec![DiscoveredModel { id: "right".into(), context_tokens: None }],
                note: None,
            }),
        );
        assert!(matches!(&m.step, ConnectStep::ChooseModel { base_url, .. } if base_url == "http://127.0.0.1:8081/v1"));
    }

    #[test]
    fn unauthorized_probe_focuses_api_key_field_by_error_kind() {
        let mut m = ConnectModal::with_url("http://127.0.0.1:4010/v1".into(), vec![], false);
        let ConnectOutcome::Probe { seq, .. } = m.on_key(key(KeyCode::Enter)) else { panic!() };
        // Unreachable on port :4010 must keep focus on Url, not jump to ApiKey.
        m.on_probed(
            seq,
            Err(ProbeError { kind: ProbeErrorKind::Unreachable, message: "Cannot reach http://127.0.0.1:4010/v1".into() }),
        );
        assert!(matches!(m.step, ConnectStep::Input { focus: ConnectField::Url, .. }));

        let ConnectOutcome::Probe { seq: seq2, .. } = m.on_key(key(KeyCode::Enter)) else { panic!() };
        m.on_probed(
            seq2,
            Err(ProbeError { kind: ProbeErrorKind::Unauthorized, message: "HTTP 401".into() }),
        );
        assert!(matches!(m.step, ConnectStep::Input { focus: ConnectField::ApiKey, .. }));
    }

    #[test]
    fn empty_models_list_switches_to_manual_id_entry() {
        let mut m = ConnectModal::with_url("http://127.0.0.1:8080".into(), vec![], true);
        let ConnectOutcome::Probe { seq, .. } = m.on_key(key(KeyCode::Enter)) else { panic!() };
        m.on_probed(
            seq,
            Ok(ProbeOutcome {
                base_url: "http://127.0.0.1:8080/v1".into(),
                models: vec![],
                note: Some("No /models".into()),
            }),
        );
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

    #[test]
    fn cleartext_remote_key_triggers_warning() {
        let mut m = ConnectModal::with_url("http://192.168.1.50:8080".into(), vec![], false);
        m.on_key(key(KeyCode::Tab));
        m.on_paste("sk-secret");
        assert!(m.cleartext_warning());
        assert!(m.footer().contains("plain http://"));
    }
}
