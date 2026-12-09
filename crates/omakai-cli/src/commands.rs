//! The plain subcommands. Each one sends a call and prints the reply: rows for people,
//! or with `--json` the protocol types themselves, one per line.

use std::io::{IsTerminal, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};

use anyhow::{Context, Result, anyhow};
use omakai_proto::{Call, Decision, EndpointParams, Event, KeepMode, McpAddParams, McpServerInfo, PROTOCOL_VERSION, RecipeInfo, Reply, State, encode, paths};
use serde::Serialize;

use crate::client::{Client, DaemonError, unexpected};
use crate::render::{self, DIM, RESET};
use crate::{ChannelCmd, DaemonCmd, EndpointCmd, McpCmd, ModelCmd, SkillCmd, Usage, VaultCmd, tui};

/// Print a line to stdout. When the reader is gone (the widget closed its pipe) there is
/// nobody left to talk to, so leave quietly.
pub fn say(line: &str) {
    let mut stdout = std::io::stdout().lock();
    if writeln!(stdout, "{line}").and_then(|()| stdout.flush()).is_err() {
        std::process::exit(0);
    }
}

fn say_json<T: Serialize>(value: &T) {
    say(encode(value).trim_end());
}

fn say_rows<T: Serialize>(items: &[T], json: bool, rows: impl FnOnce(&[T]) -> Vec<String>, empty: &str) {
    if json {
        items.iter().for_each(say_json);
    } else if items.is_empty() {
        say(empty);
    } else {
        rows(items).iter().for_each(|row| say(row));
    }
}

fn note(text: &str) {
    if std::io::stderr().is_terminal() {
        eprintln!("{DIM}{text}{RESET}");
    } else {
        eprintln!("{text}");
    }
}

pub fn now() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(0))
}

/// The first executable called `name` on `PATH`.
pub fn find_in_path(name: &str) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|dir| dir.join(name))
        .find(|p| p.metadata().is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0))
}

pub async fn status(json: bool) -> Result<()> {
    let reply = Client::connect().await?.call(Call::Status).await?;
    let Reply::Status { status } = reply else { return Err(unexpected(&reply)) };
    if json {
        say_json(&status);
    } else {
        render::status_lines(&status).iter().for_each(|l| say(l));
    }
    Ok(())
}

pub async fn watch(json: bool) -> Result<()> {
    let mut client = Client::connect().await?;
    client
        .call_with(Call::Subscribe, |event| {
            if let Event::Status { status } = event {
                if json { say_json(&status) } else { say(&render::status_brief(&status)) }
            }
        })
        .await?;
    Ok(())
}

fn say_recipes(models: &[RecipeInfo], json: bool) {
    let dim = std::io::stdout().is_terminal();
    let rows = |models: &[RecipeInfo]| {
        let rows = render::recipe_rows(models);
        models
            .iter()
            .zip(rows)
            .map(|(m, row)| if dim && m.unfit_reason.is_some() { format!("{DIM}{row}{RESET}") } else { row })
            .collect()
    };
    say_rows(models, json, rows, "No recipes found. Add one with: omakai model add <dir-or-url>");
}

pub async fn model(action: Option<ModelCmd>) -> Result<()> {
    let mut client = Client::connect().await?;
    match action {
        None | Some(ModelCmd::List { .. }) => {
            let json = matches!(action, Some(ModelCmd::List { json: true }));
            let reply = client.call(Call::ModelList).await?;
            let Reply::Models { models } = reply else { return Err(unexpected(&reply)) };
            let pick = action.is_none() && std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
            if !pick {
                say_recipes(&models, json);
            } else if let Some(model) = tui::pick_model(&mut client, models).await? {
                say(&format!("Now using {}.", render::model(&model)));
            }
        }
        Some(ModelCmd::Use { recipe }) => {
            let reply = client
                .call_with(Call::ModelUse { name: recipe }, |event| {
                    if let Event::Progress { stage, message } = event {
                        note(&format!("{stage}: {message}"));
                    }
                })
                .await?;
            let Reply::Model { model } = reply else { return Err(unexpected(&reply)) };
            say(&format!("Now using {}.", render::model(&model)));
        }
        Some(ModelCmd::Stop) => {
            client.call(Call::ModelStop).await?;
            say("Model stopped.");
        }
        Some(ModelCmd::Keep { mode }) => {
            let reply = match mode.as_deref() {
                None => client.call(Call::Status).await?,
                Some("smart") => client.call(Call::ModelKeep { mode: KeepMode::Smart }).await?,
                Some("always" | "always_on" | "always-on") => client.call(Call::ModelKeep { mode: KeepMode::AlwaysOn }).await?,
                Some(other) => return Err(Usage(format!("`{other}` is not a mode. Use: omakai model keep smart, or: omakai model keep always")).into()),
            };
            let Reply::Status { status } = reply else { return Err(unexpected(&reply)) };
            say(render::keep(status.keep));
        }
        Some(ModelCmd::Add { source }) => {
            let reply = client
                .call_with(Call::ModelAdd { source }, |event| {
                    if let Event::Progress { stage, message } = event {
                        note(&format!("{stage}: {message}"));
                    }
                })
                .await?;
            let Reply::Models { models } = reply else { return Err(unexpected(&reply)) };
            say_recipes(&models, false);
        }
        Some(ModelCmd::Endpoint { action }) => {
            let (call, done) = match action {
                EndpointCmd::Add { name, base_url, model, key_env, key_file, context } => {
                    // The daemon reads the key file, so it needs the whole path.
                    let api_key_file = key_file.map(|p| std::path::absolute(&p).unwrap_or(p).to_string_lossy().to_string());
                    let done = format!("Added {name}. Switch to it with: omakai model use {name}");
                    let params = EndpointParams { name, base_url, model, api_key_env: key_env, api_key_file, context_tokens: context };
                    (Call::ModelEndpointAdd(params), done)
                }
                EndpointCmd::Remove { name } => {
                    let done = format!("Removed {name}.");
                    (Call::ModelEndpointRemove { name }, done)
                }
            };
            let reply = client.call(call).await?;
            let Reply::Models { .. } = reply else { return Err(unexpected(&reply)) };
            say(&done);
        }
    }
    Ok(())
}

fn say_servers(reply: Reply, json: bool) -> Result<()> {
    let Reply::McpServers { servers } = reply else { return Err(unexpected(&reply)) };
    let rows = |s: &[McpServerInfo]| render::mcp_rows(s);
    say_rows(&servers, json, rows, "No MCP servers. Add one with: omakai mcp add <name> <command-or-url>");
    Ok(())
}

/// Expand leading `~` and resolve relative sandbox bind paths against the caller's cwd so the
/// daemon receives an unambiguous existing absolute path.
fn resolve_sandbox_path(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(Usage("sandbox path cannot be empty".into()).into());
    }
    let expanded = if let Some(rest) = trimmed.strip_prefix("~/") {
        let home = std::env::var_os("HOME")
            .ok_or_else(|| Usage(format!("cannot expand `{trimmed}`: HOME is not set")))?;
        std::path::PathBuf::from(home).join(rest)
    } else if trimmed == "~" {
        let home = std::env::var_os("HOME").ok_or_else(|| Usage("cannot expand `~`: HOME is not set".into()))?;
        std::path::PathBuf::from(home)
    } else {
        let p = std::path::PathBuf::from(trimmed);
        if p.is_absolute() {
            p
        } else {
            std::env::current_dir().context("cannot determine current directory")?.join(p)
        }
    };
    if !expanded.exists() {
        return Err(Usage(format!("sandbox path `{}` does not exist", expanded.display())).into());
    }
    Ok(expanded.display().to_string())
}

pub async fn mcp(action: Option<McpCmd>) -> Result<()> {
    // Check arguments before talking to the daemon, so usage errors never depend on it.
    let action = match action {
        Some(McpCmd::Add { name, target, env, sandbox, sandbox_rw, sandbox_ro, no_net }) => {
            let env = env.iter().map(|pair| parse_env(pair)).collect::<Result<Vec<_>>>()?;
            let sandbox_rw = sandbox_rw.iter().map(|p| resolve_sandbox_path(p)).collect::<Result<Vec<_>>>()?;
            let sandbox_ro = sandbox_ro.iter().map(|p| resolve_sandbox_path(p)).collect::<Result<Vec<_>>>()?;
            let sandbox = sandbox || !sandbox_rw.is_empty() || !sandbox_ro.is_empty() || no_net;
            Ok(McpAddParams { name, target: target.join(" "), env, sandbox, sandbox_rw, sandbox_ro, sandbox_no_net: no_net })
        }
        other => Err(other),
    };
    let mut client = Client::connect().await?;
    match action {
        Ok(params) => say_servers(client.call(Call::McpAdd(params)).await?, false),
        Err(None) => say_servers(client.call(Call::McpList).await?, false),
        Err(Some(McpCmd::List { json })) => say_servers(client.call(Call::McpList).await?, json),
        Err(Some(McpCmd::Remove { name })) => say_servers(client.call(Call::McpRemove { name }).await?, false),
        Err(Some(McpCmd::Enable { name })) => say_servers(client.call(Call::McpSetEnabled { name, enabled: true }).await?, false),
        Err(Some(McpCmd::Disable { name })) => say_servers(client.call(Call::McpSetEnabled { name, enabled: false }).await?, false),
        Err(Some(McpCmd::Login { name })) => {
            let reply = client
                .call_with(Call::McpLogin { name }, |event| {
                    if let Event::AuthUrl { url } = event {
                        say("Open this page to sign in:");
                        say(&url);
                        open_browser(&url);
                    }
                })
                .await?;
            say_servers(reply, false)
        }
        Err(Some(McpCmd::Add { .. })) => unreachable!("handled above"),
    }
}

const NO_CHANNELS: &str = "No channels. Connect one with: omakai channel add whatsapp, or: omakai channel add telegram --chat-id <ID>";

fn say_channels(reply: Reply, json: bool) -> Result<()> {
    let Reply::Channels { channels } = reply else { return Err(unexpected(&reply)) };
    say_rows(&channels, json, |c: &[omakai_proto::ChannelInfo]| render::channel_rows(c), NO_CHANNELS);
    Ok(())
}

/// Read the key without leaving it on the screen or in the shell history.
fn ask_key(prompt: &str) -> Result<String> {
    use std::io::{BufRead, IsTerminal, Write};
    let stdin = std::io::stdin();
    let hidden = stdin.is_terminal();
    if hidden {
        eprint!("{prompt}");
        let _ = std::io::stderr().flush();
        let _ = std::process::Command::new("stty").arg("-echo").status();
    }
    let mut key = String::new();
    let read = stdin.lock().read_line(&mut key);
    if hidden {
        let _ = std::process::Command::new("stty").arg("echo").status();
        eprintln!();
    }
    read.context("could not read the key")?;
    Ok(key.trim().to_string())
}

pub async fn channel(action: Option<ChannelCmd>) -> Result<()> {
    use omakai_channels::store;
    let dir = store::dir();
    // Files first, then the daemon is told to read them again.
    match action {
        None => {
            let mut client = Client::connect().await?;
            return say_channels(client.call(Call::ChannelsList).await?, false);
        }
        Some(ChannelCmd::List { json }) => {
            let mut client = Client::connect().await?;
            return say_channels(client.call(Call::ChannelsList).await?, json);
        }
        Some(ChannelCmd::Add { kind, name, chat_id, key_file, yolo, read_only }) => {
            let name = name.unwrap_or_else(|| kind.clone());
            let approvals = if read_only {
                "read_only"
            } else if yolo {
                "yolo"
            } else {
                "ask"
            };
            let file = store::ChannelFile {
                kind: kind.clone(),
                approvals: approvals.into(),
                chat_id,
                ..store::ChannelFile::default()
            };
            store::check_name(&name).and_then(|_| store::check(&file)).map_err(|e| Usage(format!("{e:#}")))?;
            let service = service(&kind);
            say(&format!("Messages you send to this chat, and Omakai's answers, pass through {}'s servers and are not end-to-end encrypted.", service.name));
            say(service.who_can_write);
            say(service.get_key);
            say(if read_only {
                "With --read-only, every state-changing action from this chat is denied automatically (queries only)."
            } else if yolo {
                "With --yolo, anything asked from this chat runs on this computer without a question."
            } else {
                "Before anything changes this computer, Omakai asks in the chat and waits for your yes."
            });
            let key = match key_file {
                Some(path) => std::fs::read_to_string(&path).with_context(|| format!("cannot read {}", path.display()))?,
                None => ask_key("Paste the key and press Enter (it is not shown): ")?,
            };
            store::save_key(&dir, &name, &key).map_err(|e| Usage(format!("{e:#} Nothing was saved.")))?;
            store::save(&dir, &name, &file)?;
            say(&format!("Saved. The key is in {}, readable only by you.", store::key_path(&dir, &name).display()));
        }
        Some(ChannelCmd::Remove { name }) => {
            // Read before removing: what to do at the service depends on the kind.
            let kind = store::load(&dir.join(format!("{name}.toml"))).map(|f| f.kind).unwrap_or_default();
            if !store::remove(&dir, &store::state_dir(), &name).map_err(|e| Usage(format!("{e:#}")))? {
                return Err(Usage(format!("There is no channel `{name}`. See them with: omakai channel list")).into());
            }
            say(&format!("Removed `{name}` and its key. {}", service(&kind).after_remove));
        }
        Some(ChannelCmd::Enable { name }) => edit_channel(&dir, &name, |f| f.enabled = true)?,
        Some(ChannelCmd::Disable { name }) => edit_channel(&dir, &name, |f| f.enabled = false)?,
        Some(ChannelCmd::Approvals { name, mode } | ChannelCmd::Yolo { name, mode }) => {
            let approvals = approvals_mode(&mode).map_err(Usage)?;
            edit_channel(&dir, &name, |f| f.approvals = approvals.into())?;
        }
    }
    let mut client = Client::connect().await?;
    client.call(Call::Reload).await?;
    // Give a new connection a moment, so the list shows whether the key was accepted.
    tokio::time::sleep(std::time::Duration::from_millis(2500)).await;
    let reply = client.call(Call::ChannelsList).await?;
    if matches!(&reply, Reply::Channels { channels } if channels.iter().any(|c| c.state == "connected")) {
        say("Connected. Send a message to your bot or agent chat to start talking.");
    }
    say_channels(reply, false)
}

/// What differs between chat services in what the user is told. Everything else about
/// adding, listing and removing a channel is the same for every kind.
struct Service {
    name: &'static str,
    who_can_write: &'static str,
    get_key: &'static str,
    after_remove: &'static str,
}

fn service(kind: &str) -> Service {
    match kind {
        "telegram" => Service {
            name: "Telegram",
            who_can_write: "Only the chat in --chat-id can write to it; anyone else is ignored.",
            get_key: "In Telegram: message @BotFather, run /newbot, and copy the bot token. That is the key.",
            after_remove: "To stop the bot itself, delete it with @BotFather in Telegram.",
        },
        _ => Service {
            name: "WhatsApp",
            who_can_write: "Only you can write to your agent, and it can only write back to you.",
            get_key: "In WhatsApp: Settings, Agents, create an agent (or open its chat, Chat info, API key) and copy the key.",
            after_remove: "To stop the agent itself, remove it in WhatsApp.",
        },
    }
}

fn edit_channel(dir: &std::path::Path, name: &str, change: impl FnOnce(&mut omakai_channels::store::ChannelFile)) -> Result<()> {
    use omakai_channels::store;
    store::check_name(name).map_err(|e| Usage(format!("{e:#}")))?;
    let path = dir.join(format!("{name}.toml"));
    if !path.exists() {
        return Err(Usage(format!("There is no channel `{name}`. See them with: omakai channel list")).into());
    }
    let mut file = store::load(&path)?;
    change(&mut file);
    store::save(dir, name, &file)
}

/// The value kept in the channel file for a mode typed in a command. `on` and `off` are
/// what `channel yolo` took before `channel approvals` existed.
fn approvals_mode(mode: &str) -> std::result::Result<&'static str, String> {
    match mode {
        "ask" | "off" => Ok("ask"),
        "yolo" | "on" => Ok("yolo"),
        "read-only" | "read_only" => Ok("read_only"),
        other => Err(format!("`omakai channel approvals <name>` takes ask, yolo or read-only, not `{other}`.")),
    }
}

pub async fn vault(action: Option<VaultCmd>) -> Result<()> {
    use omakai_vault::{Vault, VaultEntry, VaultKind, canonicalize_origin, check_env_var, check_name, validate_totp_seed};
    let vault = Vault::default_paths();
    match action {
        None | Some(VaultCmd::List { .. }) => {
            let json = matches!(action, Some(VaultCmd::List { json: true }));
            let entries = vault.list()?;
            if json {
                for (name, meta) in entries {
                    say_json(&serde_json::json!({
                        "name": name,
                        "kind": meta.kind,
                        "origin": meta.origin,
                        "username": meta.username,
                        "env_var": meta.env_var,
                        "description": meta.description,
                    }));
                }
            } else if entries.is_empty() {
                say("No vault entries configured. Add one with: omakai vault add <name> --env <VAR>");
            } else {
                for (name, meta) in entries {
                    let mut parts = vec![format!("{name:<18} {:<8}", meta.kind.as_str())];
                    if let Some(origin) = meta.origin {
                        parts.push(format!("origin={origin}"));
                    }
                    if let Some(username) = meta.username {
                        parts.push(format!("user={username}"));
                    }
                    if let Some(env_var) = meta.env_var {
                        parts.push(format!("env={env_var}"));
                    }
                    if !meta.description.is_empty() {
                        parts.push(format!("- {}", meta.description));
                    }
                    say(&parts.join("  "));
                }
            }
        }
        Some(VaultCmd::Add { name, kind, origin, username, env, description }) => {
            let kind = match kind.as_str() {
                "token" => VaultKind::Token,
                "api_key" | "api-key" => VaultKind::ApiKey,
                "login" => VaultKind::Login,
                "totp" => VaultKind::Totp,
                other => {
                    return Err(Usage(format!(
                        "`{other}` is not a vault kind. Use: token, api_key, login, or totp."
                    ))
                    .into());
                }
            };
            check_name(&name).map_err(|e| Usage(format!("{e:#}")))?;
            let origin = match origin {
                Some(raw) => Some(canonicalize_origin(&raw, true).map_err(|e| Usage(format!("{e:#}")))?),
                None => None,
            };
            if kind == VaultKind::Login && origin.is_none() {
                return Err(Usage(
                    "A `login` vault entry requires `--origin https://<host>` so it can never be filled on another site.".into(),
                )
                .into());
            }
            if let Some(ref var) = env {
                check_env_var(var).map_err(|e| Usage(format!("{e:#}")))?;
            }
            let prompt = if kind == VaultKind::Totp {
                "Enter base32 TOTP secret or otpauth:// URI and press Enter (not shown): "
            } else {
                "Enter secret and press Enter (it is not shown): "
            };
            let secret = ask_key(prompt)?;
            if secret.is_empty() {
                return Err(Usage("Secret is empty. Nothing was stored.".into()).into());
            }
            if kind == VaultKind::Totp {
                validate_totp_seed(&secret).map_err(|e| Usage(format!("{e:#}")))?;
            }
            let entry = VaultEntry { kind, origin, username, env_var: env, description };
            vault.add(&name, entry, &secret).await?;
            say(&format!("Stored `{name}` in the vault. Secret values are kept outside vault.toml and never shown to the model."));
            say("To let the model use `vault__list` and `vault__exec`, set `[vault] enabled = true` in ~/.config/omakai/config.toml and restart omakaid.");
        }
        Some(VaultCmd::Remove { name }) => {
            check_name(&name).map_err(|e| Usage(format!("{e:#}")))?;
            if !vault.remove(&name).await? {
                return Err(Usage(format!("There is no vault entry `{name}`. List entries with: omakai vault list")).into());
            }
            say(&format!("Removed `{name}` and cleared its stored secret."));
        }
        Some(VaultCmd::Check { name, origin }) => {
            check_name(&name).map_err(|e| Usage(format!("{e:#}")))?;
            let matched = vault.check_origin(&name, &origin)?;
            if matched {
                let canonical = canonicalize_origin(&origin, false)?;
                say(&format!("Matches: `{name}` is bound to `{canonical}`."));
            } else {
                return Err(anyhow!("Mismatch: vault entry `{name}` is not bound to `{origin}`."));
            }
        }
        Some(VaultCmd::Totp { name }) => {
            check_name(&name).map_err(|e| Usage(format!("{e:#}")))?;
            let (code, remaining) = vault.totp_code(&name).await?;
            say(&format!("{code}  (valid for {remaining}s)"));
        }
        Some(VaultCmd::Respond { request_id, cancel, name, kind, origin, username, env, prompt, once }) => {
            let mut client = Client::connect().await?;
            if cancel {
                client
                    .call(Call::SecretRespond {
                        request_id,
                        submitted: false,
                        saved: false,
                        entry_name: None,
                        username: None,
                        ephemeral_secret: None,
                    })
                    .await?;
                return Ok(());
            }
            check_name(&name).map_err(|e| Usage(format!("{e:#}")))?;
            let kind = match kind.as_str() {
                "login" => VaultKind::Login,
                "api_key" | "api-key" => VaultKind::ApiKey,
                "totp" => VaultKind::Totp,
                "token" | "" => VaultKind::Token,
                other => {
                    return Err(Usage(format!(
                        "`{other}` is not a vault kind. Use: token, api_key, login, or totp."
                    ))
                    .into());
                }
            };
            let origin = match origin.filter(|s| !s.trim().is_empty()) {
                Some(raw) => Some(canonicalize_origin(&raw, true).map_err(|e| Usage(format!("{e:#}")))?),
                None => None,
            };
            if kind == VaultKind::Login && origin.is_none() {
                return Err(Usage("A `login` vault entry requires `--origin https://<host>`.".into()).into());
            }
            let env_var = env.filter(|s| !s.trim().is_empty());
            if let Some(ref var) = env_var {
                check_env_var(var).map_err(|e| Usage(format!("{e:#}")))?;
            }
            let username = username.filter(|s| !s.trim().is_empty());
            let secret = ask_key("Enter secret (not shown): ")?;
            if secret.is_empty() {
                return Err(Usage("Secret is empty. Nothing was stored.".into()).into());
            }
            if once {
                client
                    .call(Call::SecretRespond {
                        request_id,
                        submitted: true,
                        saved: false,
                        entry_name: Some(name),
                        username,
                        ephemeral_secret: Some(secret),
                    })
                    .await?;
            } else {
                let entry = VaultEntry { kind, origin, username: username.clone(), env_var, description: prompt };
                vault.add(&name, entry, &secret).await?;
                client
                    .call(Call::SecretRespond {
                        request_id,
                        submitted: true,
                        saved: true,
                        entry_name: Some(name),
                        username,
                        ephemeral_secret: None,
                    })
                    .await?;
            }
        }
    }
    Ok(())
}

fn parse_env(pair: &str) -> Result<(String, String)> {
    match pair.split_once('=') {
        Some((key, value)) if !key.is_empty() => Ok((key.to_string(), value.to_string())),
        _ => Err(Usage(format!("--env takes KEY=VALUE, got `{pair}`.")).into()),
    }
}

/// Best effort; the URL is printed either way.
fn open_browser(url: &str) {
    if let Some(opener) = find_in_path("xdg-open") {
        let _ = Command::new(opener).arg(url).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn();
    }
}

pub async fn skill(action: Option<SkillCmd>) -> Result<()> {
    match action {
        None | Some(SkillCmd::List { .. }) => {
            let json = matches!(action, Some(SkillCmd::List { json: true }));
            let reply = Client::connect().await?.call(Call::SkillsList).await?;
            let Reply::Skills { skills } = reply else { return Err(unexpected(&reply)) };
            say_rows(&skills, json, render::skill_rows, "No skills found. Create one with: omakai skill new <name>");
        }
        Some(SkillCmd::Reload) => {
            let mut client = Client::connect().await?;
            client.call(Call::Reload).await?;
            let reply = client.call(Call::SkillsList).await?;
            let Reply::Skills { skills } = reply else { return Err(unexpected(&reply)) };
            say(&format!("Read {} skills. New chats use them.", skills.len()));
        }
        Some(SkillCmd::New { name }) => {
            let path = scaffold_skill(&name)?;
            say(&format!("Created {}", path.display()));
            say("Edit it, then run: omakai skill reload");
            match Client::connect().await {
                Ok(mut client) => {
                    client.call(Call::Reload).await?;
                }
                // The file is in place; the daemon reads it when it starts.
                Err(e) if e.downcast_ref::<DaemonError>().is_some_and(|d| d.code == "daemon_down") => {}
                Err(e) => return Err(e),
            }
        }
    }
    Ok(())
}

const SKILL_TEMPLATE: &str = "---
name: {name}
description: One sentence saying what this skill does and when to use it.
---

# {name}

<!-- Written for a small model: one job, exact commands, no padding. Stay under 1,200 words.
     Only the name and description above are always in the prompt; the model loads this
     body with load_skill when the description matches the task. -->

## When to use

Say which requests this skill covers, and which it does not.

## Steps

1. Name the tool and its exact argument. The tools are:
   - `omarchy` with `command`, for example `theme set nord` (find commands with `help <words>`)
   - `hyprctl` with `args`, for example `-j clients`
   - `shell` with `command`, for example `ls ~/Downloads`
2. Say what a good result looks like and what to tell the user.

## If it fails

List the usual errors and the fix for each.
";

/// Create `config_dir()/skills/<name>/SKILL.md`. Never overwrites.
fn scaffold_skill(name: &str) -> Result<PathBuf> {
    let valid = !name.is_empty()
        && name.len() <= 64
        && name.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
        && !name.starts_with('-')
        && !name.ends_with('-');
    if !valid {
        return Err(Usage(format!("`{name}` is not a skill name. Use lowercase letters, digits and dashes, like `my-notes`.")).into());
    }
    let dir = paths::config_dir().join("skills").join(name);
    let path = dir.join("SKILL.md");
    if path.exists() {
        return Err(anyhow!("{} already exists. Edit it, or pick another name.", path.display()));
    }
    std::fs::create_dir_all(&dir).with_context(|| format!("Could not create {}", dir.display()))?;
    std::fs::write(&path, SKILL_TEMPLATE.replace("{name}", name)).with_context(|| format!("Could not write {}", path.display()))?;
    Ok(path)
}

pub async fn sessions(json: bool, limit: u32) -> Result<()> {
    let reply = Client::connect().await?.call(Call::SessionsList { limit }).await?;
    let Reply::Sessions { sessions } = reply else { return Err(unexpected(&reply)) };
    say_rows(&sessions, json, |s| render::session_rows(s, now()), "No sessions yet. Start one with: omakai");
    Ok(())
}

pub async fn yolo(mode: Option<String>) -> Result<()> {
    let mut client = Client::connect().await?;
    let reply = match mode.as_deref() {
        None => client.call(Call::Status).await?,
        Some("on") => client.call(Call::Yolo { on: true }).await?,
        Some("off") => client.call(Call::Yolo { on: false }).await?,
        Some(other) => return Err(Usage(format!("`{other}` is neither on nor off. Use: omakai yolo on, or: omakai yolo off")).into()),
    };
    let Reply::Status { status } = reply else { return Err(unexpected(&reply)) };
    say(render::yolo(status.yolo));
    Ok(())
}

/// Silent on purpose: nothing is lost when the daemon is not there to hear it.
pub async fn prime(session: Option<String>) -> Result<()> {
    if let Ok(mut client) = Client::connect().await {
        let _ = client.call(Call::Prime { session }).await;
    }
    Ok(())
}

pub async fn cancel(session: Option<String>) -> Result<()> {
    let mut client = Client::connect().await?;
    let sessions = match session {
        Some(session) => vec![session],
        None => {
            let reply = client.call(Call::Status).await?;
            let Reply::Status { status } = reply else { return Err(unexpected(&reply)) };
            status.busy_sessions
        }
    };
    if sessions.is_empty() {
        say("Nothing is running.");
        return Ok(());
    }
    for session in sessions {
        client.call(Call::Cancel { session }).await?;
    }
    say("Stopped.");
    Ok(())
}

pub async fn approve(approval_id: String, decision: Decision) -> Result<()> {
    Client::connect().await?.call(Call::Approve { approval_id, decision }).await?;
    say(match decision {
        Decision::Allow => "Allowed.",
        Decision::AllowSession => "Allowed for the rest of the session.",
        Decision::Deny => "Denied.",
    });
    Ok(())
}

/// The newest session, for `--continue`.
pub async fn last_session(client: &mut Client) -> Result<Option<String>> {
    let reply = client.call(Call::SessionsList { limit: 1 }).await?;
    let Reply::Sessions { sessions } = reply else { return Err(unexpected(&reply)) };
    Ok(sessions.into_iter().next().map(|s| s.id))
}

/// `systemctl --user <verb> omakai.service`; returns the exit code for omakai.
pub fn daemon(action: DaemonCmd) -> Result<i32> {
    let verb = match action {
        DaemonCmd::Start => "start",
        DaemonCmd::Stop => "stop",
        DaemonCmd::Restart => "restart",
        DaemonCmd::Status => "status",
    };
    let Some(systemctl) = find_in_path("systemctl") else {
        return Err(anyhow!("systemctl was not found, so the omakai service cannot be managed here. Run the daemon by hand: omakaid"));
    };
    let status = Command::new(systemctl)
        .args(["--user", verb, "omakai.service"])
        .status()
        .context("Could not run systemctl")?;
    Ok(if status.success() { 0 } else { 1 })
}

/// Check what Omakai needs. Only an unreachable daemon is a failure; the rest is advice.
pub async fn doctor() -> Result<i32> {
    let row = |ok: bool, name: &str, text: &str| say(&format!("{}  {name:<8} {text}", if ok { "ok" } else { "--" }));
    let status = match Client::connect().await {
        Ok(mut client) => match client.call(Call::Status).await {
            Ok(Reply::Status { status }) => Ok(status),
            Ok(other) => Err(unexpected(&other)),
            Err(e) => Err(e),
        },
        Err(e) => Err(e),
    };
    let mut code = 0;
    match &status {
        Ok(s) if s.protocol != PROTOCOL_VERSION => {
            code = 1;
            let text = format!(
                "omakaid {} speaks protocol {}, this omakai speaks {PROTOCOL_VERSION}. Update both, then: omakai daemon restart",
                s.version, s.protocol
            );
            row(false, "daemon", &text);
        }
        Ok(s) => row(true, "daemon", &format!("omakaid {}", s.version)),
        Err(e) => {
            code = 1;
            row(false, "daemon", &format!("{e:#}"));
        }
    }
    match &status {
        Ok(s) => match &s.model {
            Some(m) if s.state != State::ModelDown => row(true, "model", &render::model(m)),
            None if s.asleep.is_some() => row(true, "model", &format!("{} is asleep; it loads when you ask", s.asleep.as_deref().unwrap_or_default())),
            _ => row(false, "model", "none running. Choose one with: omakai model"),
        },
        Err(_) => row(false, "model", "unknown while the daemon is down"),
    }
    for (name, missing) in [
        ("capyctl", "not found on PATH. Local recipes need CapyCTL; an endpoint in config.toml works without it"),
        ("omarchy", "not found on PATH. Desktop commands only work on Omarchy"),
    ] {
        match find_in_path(name) {
            Some(path) => row(true, name, &path.display().to_string()),
            None => row(false, name, missing),
        }
    }
    Ok(code)
}

// ---- triggers ----

use crate::TriggerCmd;
use crate::triggers::{self, Outcome, RunState, Trigger};

pub async fn trigger(action: Option<TriggerCmd>) -> Result<i32> {
    match action {
        None | Some(TriggerCmd::List { .. }) => {
            let json = matches!(action, Some(TriggerCmd::List { json: true }));
            let all = triggers::load_all();
            if all.is_empty() && !json {
                say("No triggers. Schedule one with: omakai trigger add <name> --every 3d --command '<command>'");
                return Ok(0);
            }
            let now = triggers::now();
            let mut rows = vec![];
            for t in &all {
                let state = triggers::state(&t.name);
                if json {
                    say(&serde_json::json!({
                        "name": t.name, "description": t.description, "every": t.every, "enabled": t.enabled,
                        "command": t.command, "prompt": t.prompt, "allow": t.allow,
                        "next_run": t.next_run(&state), "runs": state.runs, "last_ok": state.ok, "last_summary": state.summary,
                    }).to_string());
                    continue;
                }
                let next = match t.next_run(&state).saturating_sub(now) {
                    _ if !t.enabled => "paused".to_string(),
                    left if left < 60 => "due now".to_string(),
                    left => format!("in {}", triggers::span(left)),
                };
                let last = if state.runs == 0 { "not run yet".to_string() } else { outcome_line(state.ok, &state.summary) };
                rows.push(vec![t.name.clone(), format!("every {}", t.every), next, render::truncate(&last, 60)]);
            }
            if !json {
                for line in render::table(&rows) {
                    say(&line);
                }
            }
        }
        Some(TriggerCmd::Add { name, every, command, prompt, allow, description, timeout, replace, yes }) => {
            let trigger = Trigger { name, description, every, command, prompt, allow, enabled: true, timeout_secs: timeout.max(1) };
            trigger.check().map_err(|e| Usage(format!("{e:#}")))?;
            if triggers::exists(&trigger.name) && !replace {
                return Err(Usage(format!("A trigger named `{}` exists. Choose another name, or add --replace.", trigger.name)).into());
            }
            say(&format!("Trigger {}: every {}, {}", trigger.name, trigger.every, trigger.action()));
            if trigger.prompt.is_some() {
                say(&match trigger.allow.is_empty() {
                    true => "  It runs with nobody to approve, so it may only look, not change anything (no --allow given).".to_string(),
                    false => format!("  It runs with nobody to approve. It may run: {}", trigger.allow.join(" | ")),
                });
            }
            if !yes {
                if !(std::io::stdin().is_terminal() && std::io::stdout().is_terminal()) {
                    return Err(Usage("Nothing was saved: confirming needs a terminal. Add --yes to save without asking.".into()).into());
                }
                note("Save it and let it run on this schedule? [y/N] ");
                let mut answer = String::new();
                std::io::stdin().read_line(&mut answer)?;
                if !matches!(answer.trim(), "y" | "Y" | "yes") {
                    say("Nothing was saved.");
                    return Ok(1);
                }
            }
            triggers::save(&trigger)?;
            // The clock starts now: the first run is one interval away.
            triggers::set_state(&trigger.name, &RunState { last_run: triggers::now(), ..RunState::default() })?;
            say(&format!("Saved. First run in {}. Run it now with: omakai trigger run {}", triggers::span(trigger.interval()), trigger.name));
            if let Err(e) = triggers::ensure_timer().await {
                note(&format!("{e:#}"));
            }
        }
        Some(TriggerCmd::Show { name }) => {
            let t = triggers::load(&name).map_err(|e| Usage(format!("{e:#}")))?;
            let state = triggers::state(&name);
            say(&format!("{}{}", t.name, if t.enabled { "" } else { " (paused)" }));
            if !t.description.is_empty() {
                say(&format!("  {}", t.description));
            }
            say(&format!("  every {}; {}", t.every, t.action()));
            if t.prompt.is_some() {
                say(&format!("  may run: {}", if t.allow.is_empty() { "nothing that would ask".to_string() } else { t.allow.join(" | ") }));
            }
            say(&match state.runs {
                0 => "  not run yet".to_string(),
                n => format!("  {n} runs; last: {}", outcome_line(state.ok, &state.summary)),
            });
            say(&format!("  file: {}", triggers::dir().join(format!("{name}.toml")).display()));
        }
        Some(TriggerCmd::Remove { name }) => {
            triggers::remove(&name).map_err(|e| Usage(format!("{e:#}")))?;
            triggers::retire_timer_if_unused().await;
            say(&format!("Removed {name}."));
        }
        Some(action @ (TriggerCmd::Enable { .. } | TriggerCmd::Disable { .. })) => {
            let enable = matches!(action, TriggerCmd::Enable { .. });
            let (TriggerCmd::Enable { name } | TriggerCmd::Disable { name }) = action else { unreachable!() };
            let mut t = triggers::load(&name).map_err(|e| Usage(format!("{e:#}")))?;
            t.enabled = enable;
            triggers::save(&t)?;
            if enable {
                if let Err(e) = triggers::ensure_timer().await {
                    note(&format!("{e:#}"));
                }
            }
            say(&format!("{name} is {}.", if enable { "on" } else { "paused" }));
        }
        Some(TriggerCmd::Run { name }) => {
            let t = triggers::load(&name).map_err(|e| Usage(format!("{e:#}")))?;
            let outcome = run_trigger(&t).await;
            say(outcome.output.trim_end());
            note(&outcome_line(outcome.ok, &outcome.summary));
            return Ok(if outcome.ok { 0 } else { 1 });
        }
        Some(TriggerCmd::Log { name, lines }) => {
            triggers::load(&name).map_err(|e| Usage(format!("{e:#}")))?;
            let text = std::fs::read_to_string(triggers::log_file(&name)).unwrap_or_default();
            if text.is_empty() {
                say("It has not run yet.");
            }
            let all: Vec<&str> = text.lines().collect();
            for line in &all[all.len().saturating_sub(lines)..] {
                say(line);
            }
        }
        Some(TriggerCmd::Tick) => {
            let now = triggers::now();
            let mut failed = 0;
            for t in triggers::load_all() {
                if t.due(&triggers::state(&t.name), now) && !run_trigger(&t).await.ok {
                    failed += 1;
                }
            }
            return Ok(if failed == 0 { 0 } else { 1 });
        }
    }
    Ok(0)
}

/// `ok: moved 3 files`, or the failure as it is (its summary already says it failed).
fn outcome_line(ok: bool, summary: &str) -> String {
    if ok { format!("ok: {summary}") } else { summary.to_string() }
}

/// Run one trigger now and record what happened.
async fn run_trigger(trigger: &Trigger) -> Outcome {
    let started = triggers::now();
    let timeout = std::time::Duration::from_secs(trigger.timeout_secs);
    let outcome = match (&trigger.command, &trigger.prompt) {
        (Some(command), _) => triggers::run_command(command, timeout).await,
        (_, Some(prompt)) => match tokio::time::timeout(timeout, ask_unattended(prompt, &trigger.allow)).await {
            Ok(Ok(outcome)) => outcome,
            Ok(Err(e)) => Outcome { ok: false, summary: triggers::summarise(false, &format!("{e:#}")), output: format!("{e:#}") },
            Err(_) => Outcome { ok: false, summary: format!("stopped: it ran longer than {} s", timeout.as_secs()), output: String::new() },
        },
        _ => Outcome { ok: false, summary: "failed: nothing to do".into(), output: String::new() },
    };
    if let Err(e) = triggers::record(trigger, &outcome, started).await {
        note(&format!("could not record the run of {}: {e:#}", trigger.name));
    }
    outcome
}

/// Ask Omakai with nobody to approve. The log gets every command it ran and its answer.
async fn ask_unattended(prompt: &str, allow: &[String]) -> Result<Outcome> {
    let mut client = Client::connect().await?;
    let params = omakai_proto::PromptParams {
        session: None,
        text: prompt.to_string(),
        cwd: std::env::var("HOME").ok(),
        unattended: Some(omakai_proto::Unattended { allow: allow.to_vec(), pretend: false }),
        asking: None,
    };
    let mut log = String::new();
    let mut refused = false;
    let reply = client
        .call_with(Call::Prompt(params), |event| match event {
            Event::ToolStarted { summary, .. } => log.push_str(&format!("· {summary}\n")),
            Event::ToolFinished { ok: false, preview, .. } => {
                refused |= preview.contains("not approved for this unattended run");
                log.push_str(&format!("  failed: {}\n", preview.lines().next().unwrap_or_default()));
            }
            _ => {}
        })
        .await?;
    let Reply::Turn { text, stopped, .. } = reply else { return Err(unexpected(&reply)) };
    log.push_str(text.trim());
    let finished = stopped == omakai_proto::StopReason::Done;
    let summary = if refused {
        "failed: it wanted a command that is not approved; see: omakai trigger log".to_string()
    } else if !finished {
        "failed: it stopped before it was done (step limit or cancelled); see: omakai trigger log".to_string()
    } else {
        triggers::summarise(true, text.trim())
    };
    Ok(Outcome { ok: !refused && finished, summary, output: log })
}

#[cfg(test)]
mod tests {
    use super::approvals_mode;

    #[test]
    fn a_channel_mode_is_stored_the_same_whichever_spelling_was_typed() {
        for (typed, stored) in [("ask", "ask"), ("off", "ask"), ("yolo", "yolo"), ("on", "yolo"), ("read-only", "read_only"), ("read_only", "read_only")] {
            assert_eq!(approvals_mode(typed), Ok(stored), "{typed}");
        }
        let refused = approvals_mode("maybe").unwrap_err();
        assert!(refused.contains("ask, yolo or read-only") && refused.contains("maybe"), "{refused}");
    }
}
