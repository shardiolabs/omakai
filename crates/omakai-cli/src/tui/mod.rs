//! The terminal side of the chat and the picker: read keys and frames, feed the reducers
//! in `app.rs` and `picker.rs`, draw what they hold.

pub mod app;
pub mod connect;
mod draw;
pub mod mcp;
pub mod picker;
pub mod schedule;
pub mod skills;
pub mod vault;
pub mod spaces;

use std::collections::HashMap;
use anyhow::{Context, Result};
use crossterm::event::{DisableBracketedPaste, EnableBracketedPaste, Event as TermEvent, EventStream, KeyEventKind};
use futures::StreamExt;
use omakai_proto::{ActiveModel, Call, Event, Frame, RecipeInfo, Reply};
use omakai_spaces::{ArtifactServer, PanelAction, PanelMode, Spaces, request_launch_ticket, request_panel_action};
use ratatui::{TerminalOptions, Viewport};

use crate::client::{Client, DaemonError, LOST};
use app::{App, ConnectAction, ConnectEvent, PanelRequest, VaultAction, VaultEvent};
use connect::{ConnectModal, ConnectOutcome};
use omakai_vault::Vault;
use picker::{Outcome, Picker};

/// Run the full-screen chat until the user quits.
pub async fn chat(mut client: Client, continue_last: bool, resume: Option<String>, space: Option<String>) -> Result<()> {
    let cwd = std::env::current_dir().ok().map(|p| p.display().to_string());
    let mut app = App::new(continue_last, cwd).with_space(space);
    app.resume = resume;
    let cfg = omakai_core::Config::load().unwrap_or_default();
    let vault_count = Vault::default_paths().list().map(|entries| entries.len()).unwrap_or(0);
    app.set_vault_status(vault_count, cfg.vault.enabled);
    app.set_native_audio(cfg.voice.native_audio);
    for request in app.start() {
        client.send_request(&request).await?;
    }
    let mut terminal = ratatui::try_init().context("Could not set up the terminal for the chat")?;
    // Best effort: without bracketed paste a pasted line break submits, nothing worse.
    let _ = crossterm::execute!(std::io::stdout(), EnableBracketedPaste);
    let result = chat_loop(&mut terminal, &mut client, &mut app).await;
    let _ = crossterm::execute!(std::io::stdout(), DisableBracketedPaste);
    ratatui::restore();
    result
}

async fn chat_loop(terminal: &mut ratatui::DefaultTerminal, client: &mut Client, app: &mut App) -> Result<()> {
    let mut keys = EventStream::new();
    let mut connected = true;
    // What `omakai` commands run for slash commands printed.
    let (printed, mut outputs) = tokio::sync::mpsc::channel::<String>(8);
    // TUI-scoped loopback servers for HTML artifacts so sibling files (e.g. ./data.json) load
    // without file:// CORS errors; dropped automatically when the chat exits.
    let mut artifact_servers: HashMap<String, ArtifactServer> = HashMap::new();
    // Local vault operations run directly in the CLI process so secrets never cross the socket.
    let (vault_tx, mut vault_rx) = tokio::sync::mpsc::channel::<VaultEvent>(8);
    // Endpoint probes also run in the CLI process so API keys never cross the socket.
    let (connect_tx, mut connect_rx) = tokio::sync::mpsc::channel::<ConnectEvent>(8);
    while !app.quit {
        terminal.draw(|frame| draw::chat(frame, app)).context("Drawing the chat failed")?;
        let requests = tokio::select! {
            frame = client.next_frame(), if connected => match frame {
                Ok(Some(frame)) => {
                    if let Frame::Event { event: Event::AuthUrl { ref url }, .. } = frame {
                        crate::commands::open_browser(url);
                    }
                    app.on_frame(frame)
                }
                Ok(None) | Err(_) => {
                    connected = false;
                    app.on_disconnect();
                    vec![]
                }
            },
            Some(output) = outputs.recv() => app.on_command_output(output),
            Some(event) = vault_rx.recv() => app.on_vault_event(event),
            Some(event) = connect_rx.recv() => {
                app.on_connect_event(event);
                vec![]
            }
            event = keys.next() => match event {
                Some(Ok(TermEvent::Key(key))) if key.kind != KeyEventKind::Release => app.on_key(key),
                Some(Ok(TermEvent::Paste(text))) => {
                    app.on_paste(&text);
                    vec![]
                }
                Some(Ok(_)) => vec![],
                Some(Err(e)) => return Err(e).context("Reading the keyboard failed"),
                None => return Ok(()),
            },
        };
        if !connected && !requests.is_empty() {
            // The daemon went away (a restart, most likely): try once more before giving up on this request.
            match Client::connect().await {
                Ok(fresh) => {
                    *client = fresh;
                    connected = true;
                    for request in app.on_reconnect() {
                        if client.send_request(&request).await.is_err() {
                            connected = false;
                        }
                    }
                }
                Err(_) => app.on_disconnect(),
            }
        }
        for request in requests {
            if connected && client.send_request(&request).await.is_err() {
                connected = false;
                app.on_disconnect();
            }
        }
        for argv in app.to_run.drain(..) {
            let printed = printed.clone();
            tokio::spawn(async move {
                let _ = printed.send(run_omakai(argv).await).await;
            });
        }
        let to_open: Vec<PanelRequest> = std::mem::take(&mut app.to_open_artifact);
        let daemon_base = app.artifacts_url.clone();
        for req in to_open {
            let msg = open_tui_artifact(&mut artifact_servers, daemon_base.as_deref(), &req).await;
            app.on_command_output(msg);
        }
        for action in app.vault_actions.drain(..) {
            let tx = vault_tx.clone();
            tokio::spawn(async move {
                let _ = tx.send(run_vault_action(action).await).await;
            });
        }
        for action in app.connect_actions.drain(..) {
            let tx = connect_tx.clone();
            tokio::spawn(async move {
                let _ = tx.send(run_connect_action(action).await).await;
            });
        }
    }
    Ok(())
}

async fn run_connect_action(action: ConnectAction) -> ConnectEvent {
    match action {
        ConnectAction::Probe { seq, url, api_key } => {
            let result = omakai_model::endpoint_connect::probe_endpoint(&url, api_key.as_ref().map(|k| k.as_str())).await;
            ConnectEvent::Probed { seq, result }
        }
    }
}

async fn open_tui_artifact(
    servers: &mut HashMap<String, ArtifactServer>,
    daemon_base: Option<&str>,
    req: &PanelRequest,
) -> String {
    let mode = if req.toggle { PanelMode::Toggle } else { PanelMode::Focus };
    let resolved = if req.space.is_empty() || req.name.is_empty() {
        None
    } else {
        let store = Spaces::default_dir();
        match store.find_artifact(&req.space, &req.name) {
            Ok(Some(info)) => Some(info),
            Ok(None) => return format!("Artifact `{}/{}` was not found.", req.space, req.name),
            Err(e) => return format!("{e:#}"),
        }
    };
    let (space, filename) = match &resolved {
        Some(info) => (info.space.clone(), format!("{}.{}", info.name, info.format)),
        None => (String::new(), String::new()),
    };

    // Prefer omakaid's built-in loopback server with the chromeless `/view/<space>/<file>` shell
    // so Ctrl+O cleanly toggles the live panel open/collapsed and `/artifacts` switches in place.
    if let Some(base) = daemon_base {
        match request_panel_action(base, &space, &filename, mode).await {
            Ok(PanelAction::Closed) => return "Collapsed artifact preview panel.".into(),
            Ok(PanelAction::Navigated { .. }) => {
                return format!("Switched preview panel to {space}/{filename}.");
            }
            Ok(PanelAction::Open { url }) => {
                return match omakai_spaces::open_webapp(&url) {
                    Ok(_) => format!("Opened {space}/{filename} in preview panel (Ctrl+O to collapse)."),
                    Err(e) => format!("Could not open preview panel: {e:#}"),
                };
            }
            Ok(PanelAction::None) => {
                return "No artifact to preview yet. Open one with /artifacts.".into();
            }
            Err(_) if !space.is_empty() => {
                return match request_launch_ticket(base, &space, &filename).await {
                    Ok(ticket_url) => match omakai_spaces::open_webapp(&ticket_url) {
                        Ok(_) => format!("Opened {space}/{filename} in preview panel (Ctrl+O to collapse)."),
                        Err(e) => format!("Could not open preview panel: {e:#}"),
                    },
                    Err(e) => format!("Could not reach preview panel server: {e:#}"),
                };
            }
            Err(e) => return format!("Could not reach preview panel server: {e:#}"),
        }
    }

    // Fallback when connected to an older daemon without `artifacts_url`: host a TUI-scoped server.
    if let Some(srv) = servers.get("__spaces__") {
        let base = srv.base_url();
        match request_panel_action(&base, &space, &filename, mode).await {
            Ok(PanelAction::Closed) => return "Collapsed artifact preview panel.".into(),
            Ok(PanelAction::Navigated { .. }) => {
                return format!("Switched preview panel to {space}/{filename}.");
            }
            Ok(PanelAction::Open { url }) => {
                return match omakai_spaces::open_webapp(&url) {
                    Ok(_) => format!("Opened {space}/{filename} in preview panel (Ctrl+O to collapse)."),
                    Err(e) => format!("Could not open preview panel: {e:#}"),
                };
            }
            Ok(PanelAction::None) => {
                return "No artifact to preview yet. Open one with /artifacts.".into();
            }
            Err(_) => {}
        }
    }

    let Some(info) = resolved else {
        return "No artifact to preview yet. Open one with /artifacts.".into();
    };
    let store = Spaces::default_dir();
    if !servers.contains_key("__spaces__") {
        match ArtifactServer::start_spaces(store.root().to_path_buf(), 0).await {
            Ok(srv) => {
                servers.insert("__spaces__".to_string(), srv);
            }
            Err(e) => return format!("Could not start local artifact panel: {e:#}"),
        }
    }
    if let Some(srv) = servers.get("__spaces__") {
        return match srv.issue_viewer_ticket(&info.space, &filename) {
            Ok(ticket_url) => match omakai_spaces::open_webapp(&ticket_url) {
                Ok(_) => format!("Opened {space}/{filename} in preview panel (Ctrl+O to collapse)."),
                Err(e) => format!("Could not open preview panel: {e:#}"),
            },
            Err(e) => format!("Could not open preview panel: {e:#}"),
        };
    }
    let _ = omakai_spaces::open_default(&info.path);
    format!("Opened {}", info.path)
}

async fn run_vault_action(action: VaultAction) -> VaultEvent {
    let vault = Vault::default_paths();
    let enabled = omakai_core::Config::load().map(|c| c.vault.enabled).unwrap_or(false);
    match action {
        VaultAction::Open { add_name } => match vault.list() {
            Ok(entries) => VaultEvent::Loaded { entries, enabled, add_name },
            Err(e) => VaultEvent::Error(format!("Cannot read vault: {e:#}")),
        },
        VaultAction::Refresh => match vault.list() {
            Ok(entries) => VaultEvent::Refreshed { entries, enabled },
            Err(e) => VaultEvent::Error(format!("Cannot read vault: {e:#}")),
        },
        VaultAction::Save { name, entry, secret } => match vault.add(&name, entry, &secret).await {
            Ok(()) => match vault.list() {
                Ok(entries) => VaultEvent::Saved { name, entries, enabled },
                Err(e) => VaultEvent::Error(format!("Saved `{name}`, but could not reload list: {e:#}")),
            },
            Err(e) => VaultEvent::Error(format!("{e:#}")),
        },
        VaultAction::SaveForRequest { request_id, name, entry, secret } => {
            let username = entry.username.clone();
            match vault.add(&name, entry, &secret).await {
                Ok(()) => match vault.list() {
                    Ok(entries) => VaultEvent::SavedForRequest { request_id, name, username, entries, enabled },
                    Err(e) => VaultEvent::Error(format!("Saved `{name}`, but could not reload list: {e:#}")),
                },
                Err(e) => VaultEvent::Error(format!("{e:#}")),
            }
        }
        VaultAction::Remove { name } => match vault.remove(&name).await {
            Ok(_) => match vault.list() {
                Ok(entries) => VaultEvent::Removed { name, entries, enabled },
                Err(e) => VaultEvent::Error(format!("Removed `{name}`, but could not reload list: {e:#}")),
            },
            Err(e) => VaultEvent::Error(format!("{e:#}")),
        },
    }
}

/// Run this same program with `argv`, away from the terminal the chat owns, and return
/// what it printed. A command that would wait for an answer gets none and says so.
async fn run_omakai(argv: Vec<String>) -> String {
    let Ok(exe) = std::env::current_exe() else { return "Cannot tell where the omakai command is.".into() };
    let run = tokio::process::Command::new(exe)
        .args(&argv)
        .env("NO_COLOR", "1")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .output();
    // A trigger may run for as long as its own limit allows; everything else is quick.
    let limit = if argv.first().map(String::as_str) == Some("trigger") && argv.get(1).map(String::as_str) == Some("run") { 3600 } else { 120 };
    match tokio::time::timeout(std::time::Duration::from_secs(limit), run).await {
        Err(_) => format!("omakai {} ran longer than {} minutes and was stopped.", argv.join(" "), limit / 60),
        Ok(Err(e)) => format!("Could not run omakai {}: {e}", argv.join(" ")),
        Ok(Ok(out)) => {
            let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
            let errors = String::from_utf8_lossy(&out.stderr);
            if !errors.trim().is_empty() {
                if !text.is_empty() && !text.ends_with('\n') {
                    text.push('\n');
                }
                text.push_str(errors.trim_end());
            }
            text
        }
    }
}

/// `omakai model` with no subcommand: pick a recipe in place (or press `a` to connect an
/// endpoint), switch, report. Returns the new model, or `None` when the user closed the picker.
pub async fn pick_model(client: &mut Client, recipes: Vec<RecipeInfo>) -> Result<Option<ActiveModel>> {
    let mut picker = Picker::new(recipes);
    let height = u16::try_from(picker.recipes.len()).unwrap_or(u16::MAX).saturating_add(2).clamp(10, 20);
    let options = TerminalOptions { viewport: Viewport::Inline(height) };
    let mut terminal = ratatui::try_init_with_options(options).context("Could not set up the terminal for the picker")?;
    let _ = crossterm::execute!(std::io::stdout(), EnableBracketedPaste);
    let result = pick_loop(&mut terminal, client, &mut picker).await;
    let _ = crossterm::execute!(std::io::stdout(), DisableBracketedPaste);
    // Leave the cursor below the picker so the result prints on its own line.
    let _ = terminal.clear();
    ratatui::restore();
    result
}

async fn pick_loop(terminal: &mut ratatui::DefaultTerminal, client: &mut Client, picker: &mut Picker) -> Result<Option<ActiveModel>> {
    let mut keys = EventStream::new();
    let mut switch = None;
    let mut connect: Option<ConnectModal> = None;
    let mut connect_add: Option<(u64, String, Option<std::path::PathBuf>)> = None;
    let mut connect_use: Option<(u64, String)> = None;
    let (connect_tx, mut connect_rx) = tokio::sync::mpsc::channel::<ConnectEvent>(4);

    loop {
        terminal
            .draw(|frame| match &connect {
                Some(modal) => draw::connect_modal(frame, frame.area(), modal),
                None => draw::picker(frame, frame.area(), picker),
            })
            .context("Drawing the picker failed")?;
        tokio::select! {
            Some(ConnectEvent::Probed { seq, result }) = connect_rx.recv() => {
                if let Some(modal) = &mut connect {
                    modal.on_probed(seq, result);
                }
            }
            frame = client.next_frame() => match frame? {
                None => return Err(DaemonError::new("daemon_down", LOST).into()),
                Some(Frame::Event { id, event: Event::Progress { stage, message } }) if Some(id) == switch => {
                    picker.on_progress(&stage, &message);
                }
                Some(Frame::Event { id, event: Event::Progress { stage, message } }) if connect_use.as_ref().is_some_and(|(req, _)| *req == id) => {
                    if let Some(modal) = &mut connect {
                        modal.on_progress(&stage, &message);
                    }
                }
                Some(Frame::Result { id, result: Reply::Models { models } }) if connect_add.as_ref().is_some_and(|(req, _, _)| *req == id) => {
                    let (_, name, _) = connect_add.take().unwrap_or_default();
                    let names: Vec<String> = models.iter().map(|m| m.name.clone()).collect();
                    picker.set_recipes(models);
                    if let Some(modal) = &mut connect {
                        modal.existing_names = names;
                        modal.note_saved_name(name.clone());
                        modal.on_progress("switch", &format!("Starting {name}…"));
                        let req = client.send(Call::ModelUse { name: name.clone(), download_ok: None, engine_ok: None }).await?;
                        connect_use = Some((req, name));
                    }
                }
                Some(Frame::Result { id, result: Reply::Model { model } }) if Some(id) == switch || connect_use.as_ref().is_some_and(|(req, _)| *req == id) => {
                    return Ok(Some(model));
                }
                Some(Frame::Error { id, error }) if Some(id) == switch => {
                    switch = None;
                    picker.on_error(error.message);
                }
                Some(Frame::Error { id, error }) if connect_add.as_ref().is_some_and(|(req, _, _)| *req == id) => {
                    if let Some((_, _, Some(key_path))) = connect_add.take() {
                        omakai_model::endpoint_connect::remove_managed_key(&omakai_proto::paths::config_dir(), &key_path);
                    }
                    if let Some(modal) = &mut connect {
                        modal.on_connect_error(error.message);
                    } else {
                        picker.on_error(error.message);
                    }
                }
                Some(Frame::Error { id, error }) if connect_use.as_ref().is_some_and(|(req, _)| *req == id) => {
                    let (_, name) = connect_use.take().unwrap_or_default();
                    let msg = format!("Saved `{name}`, but switching failed: {}", error.message);
                    if let Some(modal) = &mut connect {
                        modal.on_connect_error(msg);
                    } else {
                        picker.on_error(msg);
                    }
                }
                Some(_) => {}
            },
            event = keys.next() => match event {
                Some(Ok(TermEvent::Paste(text))) => {
                    if let Some(modal) = &mut connect {
                        modal.on_paste(&text);
                    }
                }
                Some(Ok(TermEvent::Key(key))) if key.kind != KeyEventKind::Release => {
                    if let Some(modal) = &mut connect {
                        match modal.on_key(key) {
                            ConnectOutcome::Stay => {}
                            ConnectOutcome::Close => {
                                // Keep `connect_add`/`connect_use` tracked so late replies stay handled.
                                connect = None;
                            }
                            ConnectOutcome::Probe { seq, url, api_key } => {
                                let tx = connect_tx.clone();
                                tokio::spawn(async move {
                                    let _ = tx.send(run_connect_action(ConnectAction::Probe { seq, url, api_key }).await).await;
                                });
                            }
                            ConnectOutcome::Connect { name, base_url, model, api_key, context_tokens } => {
                                let cfg_dir = omakai_proto::paths::config_dir();
                                let mut managed_key = None;
                                let api_key_file = if let Some(secret) = api_key {
                                    match omakai_model::endpoint_connect::write_managed_key(&cfg_dir, &name, secret.as_str()) {
                                        Ok(path) => {
                                            managed_key = Some(path.clone());
                                            Some(path.to_string_lossy().to_string())
                                        }
                                        Err(e) => {
                                            modal.on_connect_error(format!("{e:#}"));
                                            continue;
                                        }
                                    }
                                } else {
                                    None
                                };
                                let params = omakai_proto::EndpointParams {
                                    name: name.clone(),
                                    base_url,
                                    model,
                                    api_key_env: None,
                                    api_key_file,
                                    context_tokens,
                                };
                                let req = client.send(Call::ModelEndpointAdd(params)).await?;
                                connect_add = Some((req, name, managed_key));
                            }
                        }
                    } else {
                        match picker.on_key(key) {
                            Outcome::Stay => {}
                            Outcome::Close => return Ok(None),
                            Outcome::Connect => {
                                let names: Vec<String> = picker.recipes.iter().map(|r| r.name.clone()).collect();
                                connect = Some(ConnectModal::new(names, true));
                            }
                            Outcome::Use(name) => switch = Some(client.send(Call::ModelUse { name, download_ok: None, engine_ok: None }).await?),
                        }
                    }
                }
                Some(Ok(_)) => {}
                Some(Err(e)) => return Err(e).context("Reading the keyboard failed"),
                None => return Ok(None),
            },
        }
    }
}
