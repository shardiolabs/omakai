//! The plain subcommands. Each one sends a call and prints the reply: rows for people,
//! or with `--json` the protocol types themselves, one per line.

use std::io::{IsTerminal, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};

use anyhow::{Context, Result, anyhow};
use omakai_proto::{
    Call, Decision, EndpointParams, Event, KeepMode, McpAddParams, McpServerInfo, PROTOCOL_VERSION, RecipeInfo, Reply,
    SkillInstallParams, State, encode, paths,
};
use omakai_core::{Agreement, Config};
use omakai_model::browse::{self, Machine};
use omakai_model::keystone::Keystone;
use omakai_model::recipe::{CustomEngine, Dirs, Recipe, discover};
use serde::Serialize;

use crate::client::{Client, DaemonError, all_skills, unexpected};
use crate::render::{self, DIM, RESET};
use crate::{ChannelCmd, DaemonCmd, EndpointCmd, McpCmd, McpSecretCmd, ModelCmd, SiteCmd, SkillCmd, Usage, VaultCmd, tui};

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

/// `all`: also list, one per row, the models this machine cannot run.
fn say_recipes(models: &[RecipeInfo], json: bool, all: bool) {
    let rows = |models: &[RecipeInfo]| shown(render::recipe_list(models, all));
    let empty = format!("No models found. Set one up with: {}, or find a recipe with: {}", render::MODEL_SETUP, render::MODEL_BROWSE);
    say_rows(models, json, rows, &empty);
}

/// The lines of a listing, set back where they are marked and the terminal can show it.
fn shown(lines: Vec<render::ListLine>) -> Vec<String> {
    let dim = std::io::stdout().is_terminal();
    lines.into_iter().map(|line| if dim && line.dim { format!("{DIM}{}{RESET}", line.text) } else { line.text }).collect()
}

/// A word as it can be typed back into a shell.
fn quoted(word: &str) -> String {
    if !word.is_empty() && word.chars().all(|c| c.is_ascii_alphanumeric() || "-_./:@~+".contains(c)) { word.to_string() } else { format!("'{}'", word.replace('\'', "'\\''")) }
}

/// `omakai model browse`: what a recipe repository offers. Runs here, not in the daemon:
/// it reads files and changes nothing the daemon keeps, so it also works before the
/// daemon or a model is there, which is when someone looks for a model.
async fn model_browse(source: Option<String>, engine: Option<String>, text: Option<String>, all: bool, json: bool) -> Result<()> {
    let named = source.is_some();
    let source = source.unwrap_or_else(|| browse::DEFAULT_SOURCE.to_string());
    if let Err(e) = browse::place(&source) {
        // `omakai model browse gemma`: a word is something to look for, not a place.
        return Err(Usage(format!("{e:#}\nTo look for it among the default recipes: {} --match {}", render::MODEL_BROWSE, quoted(&source))).into());
    }
    let (config, dirs) = (Config::load().unwrap_or_default(), Dirs::from_env());
    if matches!(browse::place(&source), Ok(browse::Place::Git(_))) {
        note(&format!("Looking at {source}."));
    }
    let checkout = browse::open(&dirs, &source).await?;
    let found = browse::scan(&checkout.root, "community");
    let machine = Machine::detect(&config, &dirs).await;
    let rows = browse::filter(browse::rows(&found, &machine), engine.as_deref(), text.as_deref());
    if json {
        rows.iter().for_each(say_json);
        return Ok(());
    }

    let mut again = render::MODEL_BROWSE.to_string();
    for (flag, value) in [("", named.then_some(&source)), ("--engine ", engine.as_ref()), ("--match ", text.as_ref())] {
        if let Some(value) = value {
            again.push_str(&format!(" {flag}{}", quoted(value)));
        }
    }
    let mut notes = vec![];
    match (found.skipped.len(), all) {
        (0, _) => {}
        (_, true) => notes.extend(found.skipped.iter().map(|(path, why)| format!("Skipped {path}: {why}."))),
        (1, false) => notes.push(format!("1 directory could not be read as a recipe. See why with: {again} --all")),
        (n, false) => notes.push(format!("{n} directories could not be read as recipes. See why with: {again} --all")),
    }
    if found.truncated {
        notes.push(format!("{source} holds more recipes than are read; only the first {} are listed.", found.offers.len()));
    }
    notes.extend(checkout.note);
    if found.offers.is_empty() {
        say(&format!("No recipe found in {source}: a recipe is a directory with a Keystone deployment.yaml, at most three directories down."));
        notes.iter().for_each(|n| say(n));
        return Ok(());
    }
    let offers: Vec<render::Offered> = rows.iter().map(|r| render::Offered { info: &r.info, engine: r.engine.as_deref(), in_list: r.in_list }).collect();
    shown(render::offer_list(&offers, all, &quoted(&source), &again, &notes)).iter().for_each(|l| say(l));
    Ok(())
}

/// `omakai model add`: copy recipes into the model list. Here and not in the daemon for
/// the same reason as browsing, and because an older daemon would add a whole
/// repository where only some recipes were named.
async fn model_add(source: String, names: Vec<String>, all: bool) -> Result<()> {
    let (config, dirs) = (Config::load().unwrap_or_default(), Dirs::from_env());
    if matches!(browse::place(&source), Ok(browse::Place::Git(_))) {
        note(&format!("Fetching {source}."));
    }
    let added = browse::add(&dirs, &source, &names, all).await?;
    if added.len() > browse::WHOLE_SOURCE_LIMIT {
        let names: Vec<&str> = added.iter().map(|r| r.name.as_str()).collect();
        say(&format!("Added {} recipes: {}.", added.len(), names.join(", ")));
        say("See what each one needs with: omakai model list --all");
        say("Use one with: omakai model use <NAME>");
        return Ok(());
    }
    let machine = Machine::detect(&config, &dirs).await;
    for recipe in &added {
        say(&format!("Added {}.", recipe.name));
        for step in browse::next_steps(recipe, &machine) {
            step.lines().for_each(|line| say(&format!("  {line}")));
        }
    }
    Ok(())
}

/// `omakai model remove`: delete a recipe the user added. The daemon is asked which
/// model is in use when it is there; without it the recorded choice stands in.
async fn model_remove(name: String) -> Result<()> {
    let (config, dirs) = (Config::load().unwrap_or_default(), Dirs::from_env());
    let running = match Client::connect().await {
        Ok(mut client) => match client.call(Call::Status).await {
            Ok(Reply::Status { status }) => Some(status.model.map(|m| m.recipe).or(status.asleep)),
            _ => None,
        },
        Err(_) => None,
    };
    let in_use = running.unwrap_or_else(|| omakai_model::preferred_recipe(&config, &dirs));
    let dir = browse::remove(&dirs, &config, &name, in_use.as_deref())?;
    say(&format!("Removed {} ({}). Model files it downloaded are left where they are.", name.strip_prefix("keystone:").unwrap_or(&name), dir.display()));
    Ok(())
}

/// What is asked before a download command that did not ship with Omakai is run.
fn download_question(recipe: &Recipe, command: &str) -> String {
    format!(
        "The model for {} is not downloaded. Its recipe did not ship with Omakai, and it fetches the model with this command, run in {}:\n\n  {command}\n\nRead it, and any script it names, before you agree: it runs as you.\nRun it now? [y/N] ",
        recipe.name,
        recipe.dir.display()
    )
}

fn says_yes(answer: &str) -> bool {
    matches!(answer.trim().to_lowercase().as_str(), "y" | "yes")
}

/// What is asked before a custom engine from a recipe that did not ship with Omakai is
/// registered with Keystone. The manifest is shown whole, without control characters.
fn engine_question(recipe: &Recipe, engine: &CustomEngine) -> String {
    let manifest: String = engine
        .text
        .lines()
        .map(|line| format!("    {}\n", line.chars().filter(|c| !c.is_control()).collect::<String>()))
        .collect();
    format!(
        "{name} brings its own engine. Its recipe did not ship with Omakai. Keystone would register it and run it as you:\n\n  engine:   {engine_name}\n  program:  {program}\n  manifest: {path}\n\n{manifest}\nRead the program path and the arguments before you agree.\nRegister this engine? [y/N] ",
        name = recipe.name,
        engine_name = engine.name,
        program = engine.executable,
        path = engine.manifest.display()
    )
}

/// Ask on the terminal, or refuse with `refusal` when there is none to ask on.
fn ask_yes(question: &str, refusal: String) -> Result<()> {
    if !(std::io::stdin().is_terminal() && std::io::stderr().is_terminal()) {
        return Err(anyhow!("{refusal}"));
    }
    eprint!("{question}");
    let mut answer = String::new();
    std::io::stdin().read_line(&mut answer).context("cannot read the answer")?;
    if !says_yes(&answer) {
        return Err(anyhow!("Nothing was downloaded or registered, and the model in use is unchanged."));
    }
    Ok(())
}

/// What the person agrees to for `name`, when its recipe did not ship with Omakai and
/// brings a download command for a model that is not there yet, or a custom engine for a
/// deployment Keystone does not have yet. Asked here because only a terminal can show it
/// and take the answer; anywhere else the switch is refused, and the daemon refuses it
/// too if it is sent without the agreement.
async fn agree_to_recipe(name: &str) -> Result<Agreement> {
    let (config, dirs) = (Config::load().unwrap_or_default(), Dirs::from_env());
    let plain = name.strip_prefix("keystone:").unwrap_or(name);
    let Some(recipe) = discover(&dirs, &config.model.recipe_dirs).into_iter().find(|r| r.name == plain) else { return Ok(Agreement::default()) };
    let mut agreed = Agreement::default();
    // A manifest that cannot be read is the daemon's to report, when the engine is needed.
    if let Ok(Some(engine)) = recipe.unread_engine() {
        let deployed = Keystone::new(&config.keystone).list().await.is_ok_and(|known| known.iter().any(|d| d.name == recipe.name));
        if !deployed {
            ask_yes(&engine_question(&recipe, &engine), recipe.engine_refusal(&engine))?;
            agreed.engine = Some(engine.digest);
        }
    }
    if let Some(command) = recipe.unread_download() {
        ask_yes(&download_question(&recipe, command), recipe.download_refusal(command))?;
        agreed.download = Some(command.to_string());
    }
    Ok(agreed)
}

/// The model commands that work on recipe files, which are there whether or not the
/// daemon is: they must not wait for it or fail without it.
async fn model_files(action: ModelCmd) -> Result<()> {
    match action {
        ModelCmd::Browse { source, engine, text, all, json } => model_browse(source, engine, text, all, json).await,
        ModelCmd::Add { source, names, all } => model_add(source, names, all).await,
        ModelCmd::Remove { name } => model_remove(name).await,
        _ => Ok(()),
    }
}

pub async fn model(action: Option<ModelCmd>) -> Result<i32> {
    let action = match action {
        // The one model command that has work to do before there is a daemon to talk to.
        Some(ModelCmd::Setup { yes, check }) => return crate::setup::run(crate::setup::Options { yes, check }).await,
        Some(files @ (ModelCmd::Browse { .. } | ModelCmd::Add { .. } | ModelCmd::Remove { .. })) => return model_files(files).await.map(|()| 0),
        other => other,
    };
    let mut client = Client::connect().await?;
    match action {
        None | Some(ModelCmd::List { .. }) => {
            let (json, all) = match action {
                Some(ModelCmd::List { json, all }) => (json, all),
                _ => (false, false),
            };
            let reply = client.call(Call::ModelList).await?;
            let Reply::Models { models } = reply else { return Err(unexpected(&reply)) };
            let pick = action.is_none() && std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
            if !pick {
                say_recipes(&models, json, all);
            } else if let Some(model) = tui::pick_model(&mut client, models).await? {
                say(&format!("Now using {}.", render::model(&model)));
            }
        }
        Some(ModelCmd::Use { recipe }) => {
            let agreed = agree_to_recipe(&recipe).await?;
            let reply = client
                .call_with(Call::ModelUse { name: recipe, download_ok: agreed.download, engine_ok: agreed.engine }, |event| {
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
        Some(files @ (ModelCmd::Browse { .. } | ModelCmd::Add { .. } | ModelCmd::Remove { .. })) => model_files(files).await?,
        Some(ModelCmd::Connect { url, model, name, key_env, key_file, key_stdin, context, no_use }) => {
            model_connect(&mut client, url, model, name, key_env, key_file, key_stdin, context, !no_use).await?;
        }
        Some(ModelCmd::Endpoint { action }) => match action {
            EndpointCmd::Add { name, base_url, model, key_env, key_file, key_stdin, context, use_now } => {
                let mut managed_key: Option<std::path::PathBuf> = None;
                let api_key_file = if key_stdin {
                    let secret = read_key_stdin()?;
                    let path = omakai_model::endpoint_connect::write_managed_key(&paths::config_dir(), &name, &secret)?;
                    managed_key = Some(path.clone());
                    Some(path.to_string_lossy().to_string())
                } else {
                    // The daemon reads the key file, so it needs the whole path.
                    key_file.map(|p| std::path::absolute(&p).unwrap_or(p).to_string_lossy().to_string())
                };
                let params = EndpointParams { name: name.clone(), base_url, model, api_key_env: key_env, api_key_file, context_tokens: context };
                let reply = match client.call(Call::ModelEndpointAdd(params)).await {
                    Ok(reply) => reply,
                    Err(e) => {
                        if let Some(key_path) = &managed_key {
                            omakai_model::endpoint_connect::remove_managed_key(&paths::config_dir(), key_path);
                        }
                        return Err(e);
                    }
                };
                let Reply::Models { .. } = reply else { return Err(unexpected(&reply)) };
                if use_now {
                    switch_to_added_endpoint(&mut client, &name).await?;
                } else {
                    say(&format!("Added {name}. Switch to it with: omakai model use {name}"));
                }
            }
            EndpointCmd::Remove { name } => {
                let reply = client.call(Call::ModelEndpointRemove { name: name.clone() }).await?;
                let Reply::Models { .. } = reply else { return Err(unexpected(&reply)) };
                say(&format!("Removed {name}."));
            }
        },
        // Handled before the daemon was reached.
        Some(ModelCmd::Setup { .. }) => {}
    }
    Ok(0)
}

fn read_line_prompt(prompt: &str) -> Result<String> {
    use std::io::{BufRead, Write};
    eprint!("{prompt}");
    let _ = std::io::stderr().flush();
    let mut line = String::new();
    let n = std::io::stdin().lock().read_line(&mut line).context("could not read input")?;
    if n == 0 {
        anyhow::bail!("Cancelled.");
    }
    Ok(line.trim().to_string())
}

fn read_key_stdin() -> Result<String> {
    let key = ask_key("API key (not shown): ")?;
    if key.is_empty() {
        return Err(Usage("API key cannot be empty when `--key-stdin` is used.".into()).into());
    }
    Ok(key)
}

async fn switch_to_added_endpoint(client: &mut Client, name: &str) -> Result<()> {
    let reply = client
        .call_with(Call::ModelUse { name: name.to_string(), download_ok: None, engine_ok: None }, |event| {
            if let Event::Progress { stage, message } = event {
                note(&format!("{stage}: {message}"));
            }
        })
        .await;
    match reply {
        Ok(Reply::Model { model }) => {
            say(&format!("Connected {name}. Now using {}.", render::model(&model)));
            Ok(())
        }
        Ok(other) => Err(unexpected(&other)),
        Err(e) => anyhow::bail!(
            "Saved endpoint `{name}`, but switching to it failed: {e:#}\nTry again with `omakai model use {name}` or remove it with `omakai model endpoint remove {name}`."
        ),
    }
}

#[allow(clippy::too_many_arguments)]
async fn model_connect(
    client: &mut Client,
    url: Option<String>,
    model: Option<String>,
    name: Option<String>,
    key_env: Option<String>,
    key_file: Option<std::path::PathBuf>,
    key_stdin: bool,
    context: Option<u32>,
    use_now: bool,
) -> Result<()> {
    use omakai_model::endpoint_connect::{
        AutoProbeOutcome, ProbeErrorKind, ProbeOutcome, candidate_base_urls, is_cleartext_remote, normalize_base_url,
        probe_endpoint_with_auto, remove_managed_key, sanitize_display, suggest_name, validate_endpoint_name,
        write_managed_key,
    };

    // Validate explicit flags before prompting or making network requests.
    if let Some(n) = &name {
        validate_endpoint_name(n)?;
    }
    if let Some(m) = &model {
        let trimmed = m.trim();
        if trimmed.is_empty() {
            return Err(Usage("The model id cannot be empty.".into()).into());
        }
        if trimmed.chars().any(char::is_control) {
            return Err(Usage("The model id must not contain control characters.".into()).into());
        }
    }

    let interactive = std::io::stdin().is_terminal() && std::io::stdout().is_terminal();

    let raw_url = match url {
        Some(u) => u,
        None if interactive => {
            let typed = read_line_prompt("Endpoint URL (e.g. http://127.0.0.1:8080 or https://api.openai.com/v1): ")?;
            if typed.is_empty() {
                return Err(Usage("Give an endpoint URL, for example: omakai model connect http://127.0.0.1:8080".into()).into());
            }
            typed
        }
        None => return Err(Usage("Give an endpoint URL, for example: omakai model connect http://127.0.0.1:8080".into()).into()),
    };
    let normalized = normalize_base_url(&raw_url)?;

    let mut api_key_file: Option<String> = None;
    let mut inline_key: Option<String> = None;
    let mut probe_key: Option<String> = None;

    if let Some(path) = &key_file {
        let abs = std::path::absolute(path).unwrap_or_else(|_| path.clone());
        probe_key = Some(omakai_model::provider::read_key_file(&abs)?);
        api_key_file = Some(abs.to_string_lossy().to_string());
    } else if let Some(var) = &key_env {
        probe_key = std::env::var(var).ok().filter(|v| !v.is_empty());
    } else if key_stdin {
        let secret = read_key_stdin()?;
        probe_key = Some(secret.clone());
        inline_key = Some(secret);
    } else if interactive {
        let secret = ask_key("API key (leave empty if none, not shown): ")?;
        if !secret.is_empty() {
            probe_key = Some(secret.clone());
            inline_key = Some(secret);
        }
    }

    if probe_key.is_some() && is_cleartext_remote(&normalized) {
        note("Warning: sending API key over unencrypted http:// to a non-loopback host.");
    }

    note(&format!("Checking {normalized}..."));
    let auto_probe = match probe_endpoint_with_auto(&normalized, probe_key.as_deref()).await {
        Ok(outcome) => outcome,
        Err(e) if e.kind == ProbeErrorKind::Unauthorized && key_env.is_some() && probe_key.is_none() => {
            let var = key_env.as_deref().unwrap_or_default();
            if model.is_some() {
                let preferred = candidate_base_urls(&normalized).into_iter().next().unwrap_or_else(|| normalized.clone());
                note(&format!(
                    "Note: `{var}` is not set in this shell, so /models could not be probed; continuing because omakaid reads `{var}` from its own environment."
                ));
                AutoProbeOutcome {
                    probe: ProbeOutcome { base_url: preferred, models: vec![], note: None },
                    top_auto_model: None,
                }
            } else {
                anyhow::bail!(
                    "Cannot probe {normalized}/models because `{var}` is not set in this shell. Export `{var}` here to discover models, or pass `--model <id>`."
                );
            }
        }
        Err(e)
            if interactive
                && e.kind == ProbeErrorKind::Unauthorized
                && key_env.is_none()
                && key_file.is_none()
                && probe_key.is_none() =>
        {
            note(&e.message);
            let secret = ask_key("API key (not shown): ")?;
            if secret.is_empty() {
                return Err(e.into());
            }
            if is_cleartext_remote(&normalized) {
                note("Warning: sending API key over unencrypted http:// to a non-loopback host.");
            }
            probe_key = Some(secret.clone());
            inline_key = Some(secret);
            probe_endpoint_with_auto(&normalized, probe_key.as_deref()).await?
        }
        Err(e) if !interactive && e.kind == ProbeErrorKind::Unauthorized && probe_key.is_none() => {
            anyhow::bail!(
                "{} Pass --key-file <path>, --key-env <VAR>, or pipe the key with --key-stdin (or run `omakai model connect` in a terminal).",
                e.message
            );
        }
        Err(e) => return Err(e.into()),
    };
    let AutoProbeOutcome { probe: outcome, top_auto_model } = auto_probe;

    if let Some(msg) = &outcome.note {
        note(&sanitize_display(msg));
    }

    let (chosen_model, discovered_context): (String, Option<u32>) = match model {
        Some(m) => {
            let trimmed = m.trim().to_string();
            if omakai_core::is_auto_model(&trimmed) {
                let ctx = top_auto_model.and_then(|d| d.context_tokens);
                ("auto".to_string(), ctx)
            } else {
                let ctx = outcome.models.iter().find(|d| d.id == trimmed).and_then(|d| d.context_tokens);
                (trimmed, ctx)
            }
        }
        None if outcome.models.len() == 1 => {
            let only = &outcome.models[0];
            note(&format!("Found model: {}", sanitize_display(&only.id)));
            (only.id.clone(), only.context_tokens)
        }
        None if !outcome.models.is_empty() => {
            if !interactive {
                let sample: Vec<String> = outcome.models.iter().take(10).map(|m| sanitize_display(&m.id)).collect();
                let more = if outcome.models.len() > sample.len() {
                    format!(" (and {} more)", outcome.models.len() - sample.len())
                } else {
                    String::new()
                };
                anyhow::bail!(
                    "Found {} models at {}: {}{more}.\nPass --model <id>, for example: omakai model connect {} --model {}",
                    outcome.models.len(),
                    outcome.base_url,
                    sample.join(", "),
                    outcome.base_url,
                    sanitize_display(&outcome.models[0].id)
                );
            }
            let picked = prompt_pick_model(&outcome.models)?;
            (picked.id, picked.context_tokens)
        }
        None => {
            if !interactive {
                anyhow::bail!("Could not discover models from {}. Pass --model <id>.", outcome.base_url);
            }
            let typed = read_line_prompt("Model ID: ")?;
            if typed.is_empty() {
                return Err(Usage("A model ID is required.".into()).into());
            }
            if typed.chars().any(char::is_control) {
                return Err(Usage("The model id must not contain control characters.".into()).into());
            }
            (typed, None)
        }
    };

    let existing_names: Vec<String> = match client.call(Call::ModelList).await? {
        Reply::Models { models } => models.into_iter().map(|m| m.name).collect(),
        other => return Err(unexpected(&other)),
    };

    let endpoint_name = match name {
        Some(n) => {
            if existing_names.iter().any(|existing| existing == &n) {
                anyhow::bail!(
                    "A model or endpoint named `{n}` already exists. Pick another `--name`, or remove an existing endpoint with `omakai model endpoint remove {n}`."
                );
            }
            n
        }
        None => suggest_name(&outcome.base_url, &chosen_model, &existing_names),
    };

    let mut managed_key: Option<std::path::PathBuf> = None;
    if let Some(secret) = inline_key {
        let path = write_managed_key(&paths::config_dir(), &endpoint_name, &secret)?;
        managed_key = Some(path.clone());
        api_key_file = Some(path.to_string_lossy().to_string());
    }

    let params = EndpointParams {
        name: endpoint_name.clone(),
        base_url: outcome.base_url.clone(),
        model: chosen_model.clone(),
        api_key_env: key_env,
        api_key_file,
        context_tokens: context.or(discovered_context),
    };

    let reply = match client.call(Call::ModelEndpointAdd(params)).await {
        Ok(reply) => reply,
        Err(e) => {
            if let Some(key_path) = &managed_key {
                remove_managed_key(&paths::config_dir(), key_path);
            }
            return Err(e);
        }
    };
    let Reply::Models { .. } = reply else { return Err(unexpected(&reply)) };

    if use_now {
        switch_to_added_endpoint(client, &endpoint_name).await?;
    } else {
        say(&format!("Added {endpoint_name} ({chosen_model} at {}). Switch to it with: omakai model use {endpoint_name}", outcome.base_url));
    }
    Ok(())
}

fn prompt_pick_model(models: &[omakai_model::endpoint_connect::DiscoveredModel]) -> Result<omakai_model::endpoint_connect::DiscoveredModel> {
    const PAGE: usize = 20;
    let mut filter = String::new();
    loop {
        let needle = filter.to_ascii_lowercase();
        let shown: Vec<&omakai_model::endpoint_connect::DiscoveredModel> = models
            .iter()
            .filter(|m| needle.is_empty() || m.id.to_ascii_lowercase().contains(&needle))
            .collect();
        if shown.is_empty() {
            note(&format!("No discovered models match `{filter}`. Press Enter to clear the filter, or type a model ID."));
        } else {
            for (i, m) in shown.iter().take(PAGE).enumerate() {
                let ctx = m.context_tokens.map(|c| format!(" ({}k)", c / 1000)).unwrap_or_default();
                eprintln!("  {:>2}. {}{ctx}", i + 1, omakai_model::endpoint_connect::sanitize_display(&m.id));
            }
            if shown.len() > PAGE {
                note(&format!("Showing {PAGE} of {} models. Type a filter word to narrow down.", shown.len()));
            }
        }
        let prompt = if shown.is_empty() {
            "Filter or model ID (empty clears filter): "
        } else {
            "Choose a model [1] (number, filter word, or model ID): "
        };
        let answer = read_line_prompt(prompt)?;
        if answer.is_empty() {
            if let Some(first) = shown.first() {
                return Ok((*first).clone());
            }
            filter.clear();
            continue;
        }
        if let Ok(idx) = answer.parse::<usize>()
            && idx >= 1
            && idx <= shown.len().min(PAGE)
        {
            return Ok(shown[idx - 1].clone());
        }
        if let Some(exact) = models.iter().find(|m| m.id == answer) {
            return Ok(exact.clone());
        }
        if shown.is_empty() {
            return Ok(omakai_model::endpoint_connect::DiscoveredModel { id: answer, context_tokens: None });
        }
        filter = answer;
    }
}

fn say_servers(reply: Reply, json: bool) -> Result<()> {
    let Reply::McpServers { servers } = reply else { return Err(unexpected(&reply)) };
    let rows = |s: &[McpServerInfo]| render::mcp_rows(s);
    say_rows(
        &servers,
        json,
        rows,
        "No MCP servers. See ready-made ones with: omakai mcp catalog, or add your own with: omakai mcp add <name> <command-or-url>",
    );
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

/// `~` and `~/x` as a shell would have written them; anything else unchanged.
fn expand_home(arg: &str, home: Option<&str>) -> String {
    match (arg.strip_prefix('~'), home) {
        (Some(rest), Some(home)) if !home.is_empty() && (rest.is_empty() || rest.starts_with('/')) => format!("{home}{rest}"),
        _ => arg.to_string(),
    }
}

pub async fn mcp(action: Option<McpCmd>) -> Result<()> {
    // The catalog is built in, and arguments are checked before talking to the daemon, so
    // neither depends on it running.
    if let Some(McpCmd::Secret { action }) = action {
        return mcp_secret(action).await;
    }
    if let Some(McpCmd::Catalog { json }) = action {
        for preset in omakai_mcp::catalog() {
            if json {
                say_json(&serde_json::json!({
                    "id": preset.id,
                    "description": preset.description,
                    "transport": preset.transport(),
                    "target": preset.target,
                    "auth": preset.auth_label(),
                    "add": preset.add_command(None),
                    "hint": preset.setup_hint(),
                }));
            }
        }
        if !json {
            // The whole command under each row, so a preset that needs a key or a directory
            // is added right the first time, and what it will run, so that is known before.
            for (row, preset) in render::mcp_catalog_rows(omakai_mcp::catalog()).iter().zip(omakai_mcp::catalog()) {
                say(row);
                say(&format!("    {}", preset.add_command(None)));
                let does = if preset.transport() == "http" { "connects to" } else { "runs" };
                say(&format!("    {does}: {}", preset.target));
            }
            say("");
            say("What a preset runs is downloaded at the version shown, and runs without a sandbox unless --sandbox is given.");
            say(&format!(
                "A key given with --env is {}. Sign in to a `sign-in` one with: omakai mcp login <name>",
                omakai_mcp::key_storage()
            ));
        }
        return Ok(());
    }

    let action = match action {
        Some(McpCmd::Add { preset, preset_name, args, env, header, sandbox, sandbox_rw, sandbox_ro, no_net }) => {
            let env = env.iter().map(|pair| parse_env(pair)).collect::<Result<Vec<_>>>()?;
            let headers = header.iter().map(|pair| parse_header(pair)).collect::<Result<Vec<_>>>()?;
            let sandbox_rw = sandbox_rw.iter().map(|p| resolve_sandbox_path(p)).collect::<Result<Vec<_>>>()?;
            let sandbox_ro = sandbox_ro.iter().map(|p| resolve_sandbox_path(p)).collect::<Result<Vec<_>>>()?;
            let sandbox = sandbox || !sandbox_rw.is_empty() || !sandbox_ro.is_empty() || no_net;
            if let Some(id) = preset {
                let Some(found) = omakai_mcp::find_preset(&id) else {
                    return Err(Usage(format!("There is no preset named `{id}`. See the list with: omakai mcp catalog")).into());
                };
                let home = std::env::var("HOME").ok();
                let options = omakai_mcp::PresetOptions {
                    name: preset_name,
                    // Typed in the chat or the widget, no shell has expanded `~`.
                    args: args.iter().map(|arg| expand_home(arg, home.as_deref())).collect(),
                    env,
                    headers,
                    sandbox,
                    sandbox_rw,
                    sandbox_ro,
                    sandbox_no_net: no_net,
                };
                let params = found.build_params(options).map_err(|e| Usage(format!("{e:#}")))?;
                let hint = found.added_hint(&params.name);
                Ok((params, hint))
            } else {
                let Some((name, target)) = args.split_first().filter(|(_, target)| !target.is_empty()) else {
                    return Err(Usage(
                        "`omakai mcp add` needs a name and a URL or command line: omakai mcp add <name> <command-or-url>. For a ready-made one: omakai mcp catalog".into(),
                    )
                    .into());
                };
                let params = McpAddParams {
                    name: name.clone(),
                    target: target.join(" "),
                    env,
                    headers,
                    sandbox,
                    sandbox_rw,
                    sandbox_ro,
                    sandbox_no_net: no_net,
                };
                Ok((params, None))
            }
        }
        other => Err(other),
    };
    let mut client = Client::connect().await?;
    match action {
        Ok((params, hint)) => {
            say_servers(client.call(Call::McpAdd(params)).await?, false)?;
            if let Some(hint) = hint {
                say(&hint);
            }
            Ok(())
        }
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
        Err(Some(McpCmd::Add { .. } | McpCmd::Catalog { .. } | McpCmd::Secret { .. })) => unreachable!("handled above"),
    }
}

fn validate_mcp_server_name(name: &str) -> Result<()> {
    let valid = !name.is_empty()
        && name.len() <= 32
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        && !name.contains("__");
    if !valid {
        return Err(Usage(format!(
            "`{name}` is not a usable MCP server name: use 1-32 letters, digits, `-` or `_`, without a double underscore. See configured servers with: omakai mcp list"
        ))
        .into());
    }
    Ok(())
}

fn validate_mcp_secret_key(server: &str, key: &str) -> Result<()> {
    let valid = !key.is_empty()
        && key.len() <= 64
        && key.as_bytes()[0].is_ascii_alphanumeric()
        && key.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        && !key.contains("__");
    if !valid {
        return Err(Usage(format!(
            "`{key}` is not a valid secret key: start with a letter or digit, then use 1-64 letters, digits, `-` or `_`, without a double underscore. Retry with a plain key name, for example: omakai mcp secret set {server} api_key"
        ))
        .into());
    }
    Ok(())
}

async fn mcp_secret(action: McpSecretCmd) -> Result<()> {
    // Validate names before connecting or prompting so usage errors fail immediately with exit 2.
    match &action {
        McpSecretCmd::Set { server, key } | McpSecretCmd::Clear { server, key } => {
            validate_mcp_server_name(server)?;
            validate_mcp_secret_key(server, key)?;
        }
        McpSecretCmd::List { server } => {
            validate_mcp_server_name(server)?;
        }
    }
    let mut client = Client::connect().await?;
    match action {
        McpSecretCmd::Set { server, key } => {
            let value = ask_key(&format!("Enter secret `{key}` for `{server}` (not shown): "))?;
            if value.is_empty() {
                return Err(Usage(format!(
                    "secret `{key}` for `{server}` cannot be empty. Run `omakai mcp secret set {server} {key}` in a terminal or pipe a non-empty value on stdin."
                ))
                .into());
            }
            let reply = client.call(Call::McpSecretSet { server: server.clone(), key: key.clone(), value }).await?;
            let Reply::Ok = reply else { return Err(unexpected(&reply)) };
            say(&format!("Saved secret `{key}` for `{server}`. Reference it as ${{secret:{key}}}."));
            // A secret may be stored before its server is added, but a mistyped name should not pass unseen.
            if let Reply::McpServers { servers } = client.call(Call::McpList).await?
                && !servers.iter().any(|s| s.name == *server)
            {
                say(&format!(
                    "There is no MCP server named `{server}` yet. Add it with: omakai mcp add {server} <url>, or forget the secret with: omakai mcp secret clear {server} {key}"
                ));
            }
        }
        McpSecretCmd::List { server } => {
            let reply = client.call(Call::McpSecretList { server: server.clone() }).await?;
            let Reply::McpSecrets { keys } = reply else { return Err(unexpected(&reply)) };
            if keys.is_empty() {
                say(&format!("No secrets stored for `{server}`. Store one with: omakai mcp secret set {server} <key>"));
            } else {
                for key in keys {
                    say(&key);
                }
            }
        }
        McpSecretCmd::Clear { server, key } => {
            let reply = client.call(Call::McpSecretClear { server: server.clone(), key: key.clone() }).await?;
            let Reply::McpSecretCleared { removed } = reply else { return Err(unexpected(&reply)) };
            if removed {
                say(&format!("Removed secret `{key}` for `{server}`."));
            } else {
                say(&format!(
                    "No secret `{key}` stored for `{server}`. See stored keys with: omakai mcp secret list {server}"
                ));
            }
        }
    }
    Ok(())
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
    // What to say once the daemon has read the files again.
    let mut connects = false;
    let mut note = None;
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
        Some(ChannelCmd::Add { kind, name, chat_id, key_file, bypass, auto, read_only }) => {
            let name = name.unwrap_or_else(|| kind.clone());
            let approvals = if read_only {
                "read_only"
            } else if bypass {
                "bypass"
            } else if auto {
                "auto"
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
            } else if bypass {
                "With --bypass, anything asked from this chat runs on this computer without a question."
            } else if auto {
                "With --auto, the configured Keystone decision model decides which changes run automatically and which ask in the chat."
            } else {
                "Before anything changes this computer, Omakai asks in the chat and waits for your yes. With `omakai mode bypass` it does not ask here either; use --read-only for a chat that must never change anything."
            });
            let key = match key_file {
                Some(path) => std::fs::read_to_string(&path).with_context(|| format!("cannot read {}", path.display()))?,
                None => ask_key("Paste the key and press Enter (it is not shown): ")?,
            };
            store::save_key(&dir, &name, &key).map_err(|e| Usage(format!("{e:#} Nothing was saved.")))?;
            store::save(&dir, &name, &file)?;
            say(&format!("Saved. The key is in {}, readable only by you.", store::key_path(&dir, &name).display()));
            connects = true;
        }
        Some(ChannelCmd::Remove { name }) => {
            // Read before removing: what to do at the service depends on the kind.
            let kind = store::load(&dir.join(format!("{name}.toml"))).map(|f| f.kind).unwrap_or_default();
            if !store::remove(&dir, &store::state_dir(), &name).map_err(|e| Usage(format!("{e:#}")))? {
                return Err(Usage(format!("There is no channel `{name}`. See them with: omakai channel list")).into());
            }
            say(&format!("Removed `{name}` and its key. {}", service(&kind).after_remove));
        }
        Some(ChannelCmd::Enable { name }) => {
            edit_channel(&dir, &name, |f| f.enabled = true)?;
            connects = true;
        }
        Some(ChannelCmd::Disable { name }) => edit_channel(&dir, &name, |f| f.enabled = false)?,
        Some(ChannelCmd::Send { name, image, file, button_labels, button_urls, message }) => {
            let text = message.join(" ");
            if button_labels.len() != button_urls.len() {
                return Err(Usage("Pass the same number of `--button-label` and `--button-url` options (up to 3 pairs).".into()).into());
            }
            if button_labels.len() > omakai_channels::MAX_SEND_BUTTONS {
                return Err(Usage(format!("At most {} buttons can be attached to one message.", omakai_channels::MAX_SEND_BUTTONS)).into());
            }
            if image.is_none() && file.is_none() && text.trim().is_empty() {
                return Err(Usage("Give a message, --image <path> or --file <path>. Example: omakai channel send whatsapp --file ~/Documents/report.pdf \"The report\"".into()).into());
            }
            if let Some(path) = image {
                omakai_channels::send_image_to(&name, &path, &text).await?;
                say(&format!("Sent image to `{name}`."));
            } else if let Some(path) = file {
                omakai_channels::send_file_to(&name, &path, &text).await?;
                say(&format!("Sent file to `{name}`."));
            } else if !button_labels.is_empty() {
                let buttons: Vec<omakai_channels::LinkButton> = button_labels
                    .into_iter()
                    .zip(button_urls)
                    .map(|(label, url)| omakai_channels::LinkButton { label, url })
                    .collect();
                omakai_channels::send_buttons_to(&name, &text, &buttons).await?;
                say(&format!("Sent message to `{name}`."));
            } else {
                omakai_channels::send_to(&name, &text).await?;
                say(&format!("Sent message to `{name}`."));
            }
            return Ok(());
        }
        Some(ChannelCmd::Approvals { name, mode }) => {
            let approvals = approvals_mode(&mode).map_err(Usage)?;
            let mut before = String::new();
            edit_channel(&dir, &name, |f| before = std::mem::replace(&mut f.approvals, approvals.into()))?;
            // The daemon drops the channel's conversation with the mode, so nothing allowed
            // for the session under the old mode carries over.
            if before != approvals {
                note = Some(format!("The next message to `{name}` starts a new conversation."));
            }
        }
    }
    let mut client = Client::connect().await?;
    client.call(Call::Reload).await?;
    // Give a new connection a moment, so the list shows whether the key was accepted.
    tokio::time::sleep(std::time::Duration::from_millis(2500)).await;
    let reply = client.call(Call::ChannelsList).await?;
    if connects && matches!(&reply, Reply::Channels { channels } if channels.iter().any(|c| c.state == "connected")) {
        say("Connected. Send a message to your bot or agent chat to start talking.");
    }
    if let Some(note) = note {
        say(&note);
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

fn approvals_mode(mode: &str) -> std::result::Result<&'static str, String> {
    match mode {
        "ask" => Ok("ask"),
        "auto" => Ok("auto"),
        "bypass" => Ok("bypass"),
        "read-only" | "read_only" => Ok("read_only"),
        other => Err(format!("`omakai channel approvals <name>` takes ask, auto, bypass or read-only, not `{other}`.")),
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
        _ => Err(Usage("--env takes KEY=VALUE with a non-empty variable name, for example: --env ROOT=/srv/files".into()).into()),
    }
}

fn is_header_tchar(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'!' | b'#' | b'$' | b'%' | b'&' | b'\'' | b'*' | b'+' | b'-' | b'.' | b'^' | b'_' | b'`' | b'|' | b'~')
}

fn parse_header(pair: &str) -> Result<(String, String)> {
    let Some((key, value)) = pair.split_once('=') else {
        return Err(Usage(
            "--header takes KEY=VALUE with a non-empty header name, for example: --header 'X-Api-Key=${secret:api_key}'"
                .into(),
        )
        .into());
    };
    // The name is not quoted back: `--header 'Name: value=x'` would put part of the value in it.
    if key.is_empty() || !key.bytes().all(is_header_tchar) {
        return Err(Usage(
            "--header takes KEY=VALUE, and the name before `=` is not a valid HTTP header name. Use letters, digits or `-`, for example: --header 'X-Api-Key=${secret:api_key}'"
                .into(),
        )
        .into());
    }
    if value.bytes().any(|b| (b < 0x20 && b != b'\t') || b == 0x7f) {
        return Err(Usage(format!(
            "HTTP header `{key}` contains an invalid control character. Remove line breaks or control characters from its value, or store it with: omakai mcp secret set <server> <key>"
        ))
        .into());
    }
    Ok((key.to_string(), value.to_string()))
}

/// Best effort; the URL is printed either way.
pub(crate) fn open_browser(url: &str) {
    if let Some(opener) = find_in_path("xdg-open") {
        let _ = Command::new(opener).arg(url).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn();
    }
}

pub async fn skill(action: Option<SkillCmd>) -> Result<()> {
    match action {
        None | Some(SkillCmd::List { .. }) => {
            let json = matches!(action, Some(SkillCmd::List { json: true }));
            let reply = Client::connect().await?.call(Call::SkillsList).await?;
            let Reply::Skills { skills, disabled } = reply else { return Err(unexpected(&reply)) };
            let skills = all_skills(skills, disabled);
            say_rows(&skills, json, render::skill_rows, "No skills found. Create one with: omakai skill new <name>");
        }
        Some(SkillCmd::Show { name, json }) => {
            let reply = Client::connect().await?.call(Call::SkillShow { name }).await?;
            let Reply::Skill { skill } = reply else { return Err(unexpected(&reply)) };
            if json {
                say_json(&skill);
            } else {
                for line in render::skill_detail_lines(&skill) {
                    say(&line);
                }
            }
        }
        Some(SkillCmd::Enable { name }) => {
            let reply = Client::connect().await?.call(Call::SkillSetEnabled { name: name.clone(), enabled: true }).await?;
            let Reply::Skills { .. } = reply else { return Err(unexpected(&reply)) };
            say(&format!("{name} is enabled. New chats use it."));
        }
        Some(SkillCmd::Disable { name }) => {
            let reply = Client::connect().await?.call(Call::SkillSetEnabled { name: name.clone(), enabled: false }).await?;
            let Reply::Skills { .. } = reply else { return Err(unexpected(&reply)) };
            say(&format!("{name} is disabled. New chats leave it out."));
        }
        Some(SkillCmd::Remove { name }) => {
            let reply = Client::connect().await?.call(Call::SkillRemove { name: name.clone() }).await?;
            let Reply::Skills { .. } = reply else { return Err(unexpected(&reply)) };
            say(&format!("Removed {name}."));
        }
        Some(SkillCmd::Install { source, name, force }) => {
            let source = resolve_skill_source(&source)?;
            let params_source = source.clone();
            let params = SkillInstallParams { source, name, force };
            let reply = Client::connect().await?.call(Call::SkillInstall(params)).await?;
            let Reply::Skill { skill } = reply else { return Err(unexpected(&reply)) };
            say(&format!("Installed {} ({}). New chats use it.", skill.info.name, skill.info.path));
            let links = symlinks_in(std::path::Path::new(&params_source));
            if !links.is_empty() {
                say(&format!("Left out, because a skill cannot carry symbolic links: {}", links.join(", ")));
            }
        }
        Some(SkillCmd::Reload) => {
            let mut client = Client::connect().await?;
            client.call(Call::Reload).await?;
            let reply = client.call(Call::SkillsList).await?;
            let Reply::Skills { skills, disabled } = reply else { return Err(unexpected(&reply)) };
            let skills = all_skills(skills, disabled);
            let enabled = skills.iter().filter(|s| s.enabled).count();
            if enabled == skills.len() {
                say(&format!("Read {} skills. New chats use them.", skills.len()));
            } else {
                say(&format!("Read {} skills ({enabled} enabled). New chats use them.", skills.len()));
            }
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

/// Keep URLs as-is so the daemon validates the scheme; expand `~` and relative local paths
/// against cwd so the daemon receives an unambiguous absolute path.
/// The symbolic links in a skill directory, as paths inside it. The daemon never copies
/// them; this is only to say so.
fn symlinks_in(dir: &std::path::Path) -> Vec<String> {
    fn walk(root: &std::path::Path, dir: &std::path::Path, depth: usize, out: &mut Vec<String>) {
        let Ok(entries) = std::fs::read_dir(dir) else { return };
        for entry in entries.flatten() {
            let Ok(kind) = entry.file_type() else { continue };
            let path = entry.path();
            if kind.is_symlink() {
                out.push(path.strip_prefix(root).unwrap_or(&path).display().to_string());
            } else if kind.is_dir() && depth < 8 && !entry.file_name().to_string_lossy().starts_with('.') {
                walk(root, &path, depth + 1, out);
            }
        }
    }
    let mut out = Vec::new();
    if dir.is_dir() {
        walk(dir, dir, 0, &mut out);
    }
    out.sort();
    out
}

fn resolve_skill_source(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(Usage("Skill source cannot be empty. Pass a path to SKILL.md, a skill directory, or an https:// URL.".into()).into());
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("http://") || lower.starts_with("https://") {
        return Ok(trimmed.to_string());
    }
    let expanded = if let Some(rest) = trimmed.strip_prefix("~/") {
        let home = std::env::var_os("HOME")
            .ok_or_else(|| Usage(format!("Cannot expand `{trimmed}`: HOME is not set. Pass an absolute path instead.")))?;
        PathBuf::from(home).join(rest)
    } else if trimmed == "~" {
        let home = std::env::var_os("HOME")
            .ok_or_else(|| Usage("Cannot expand `~`: HOME is not set. Pass an absolute path instead.".into()))?;
        PathBuf::from(home)
    } else {
        let p = PathBuf::from(trimmed);
        if p.is_absolute() {
            p
        } else {
            std::env::current_dir()
                .context("Cannot determine the current directory. Pass an absolute path to `omakai skill install`.")?
                .join(p)
        }
    };
    Ok(expanded.display().to_string())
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

pub async fn sessions(json: bool, limit: u32, all: bool) -> Result<()> {
    let reply = Client::connect().await?.call(Call::SessionsList { limit, all }).await?;
    let Reply::Sessions { sessions } = reply else { return Err(unexpected(&reply)) };
    say_rows(&sessions, json, |s| render::session_rows(s, now(), all), "No sessions yet. Start one with: omakai");
    Ok(())
}

pub async fn audit(session: Option<String>, limit: usize, json: bool) -> Result<()> {
    let reply = Client::connect().await?.call(Call::Audit { session: session.clone(), limit: Some(limit) }).await?;
    let Reply::Audit { entries } = reply else { return Err(unexpected(&reply)) };
    let now = now();
    let empty = match session {
        Some(ref s) => format!("No audit entries for session {s}."),
        None => "No audit entries yet.".to_string(),
    };
    say_rows(&entries, json, |rows| render::audit_rows(rows, now), &empty);
    Ok(())
}

/// The web sites allowed with "always" in an approval, and taking one back.
pub async fn site(action: Option<SiteCmd>) -> Result<()> {
    let mut client = Client::connect().await?;
    let (call, json, removed) = match action {
        None => (Call::SitesList, false, None),
        Some(SiteCmd::List { json }) => (Call::SitesList, json, None),
        Some(SiteCmd::Remove { site }) => (Call::SiteRemove { site: site.clone() }, false, Some(site)),
    };
    let reply = client.call(call).await?;
    let Reply::Sites { sites } = reply else { return Err(unexpected(&reply)) };
    match removed {
        Some(site) => say(&format!("Removed {}. Omakai asks again before each step there.", site.trim())),
        None => say_rows(
            &sites,
            json,
            |sites| render::site_rows(sites, now()),
            "No site is allowed. Answering \"always\" to a question about a web site adds it here.",
        ),
    }
    Ok(())
}

pub async fn bypass(mode: Option<String>) -> Result<()> {
    let mut client = Client::connect().await?;
    let reply = match mode.as_deref() {
        None => client.call(Call::Status).await?,
        Some("on") => client.call(Call::Mode { mode: omakai_proto::ApprovalMode::Bypass }).await?,
        Some("off") => client.call(Call::Mode { mode: omakai_proto::ApprovalMode::Ask }).await?,
        Some(other) => return Err(Usage(format!("`{other}` is neither on nor off. Use: omakai bypass on, or: omakai bypass off")).into()),
    };
    let Reply::Status { status } = reply else { return Err(unexpected(&reply)) };
    if mode.is_none() && status.approval_mode == omakai_proto::ApprovalMode::Auto {
        say(render::approval_mode(omakai_proto::ApprovalMode::Auto));
    } else {
        say(render::bypass(status.approval_mode == omakai_proto::ApprovalMode::Bypass));
    }
    Ok(())
}

pub async fn mode(mode: Option<String>) -> Result<()> {
    let mut client = Client::connect().await?;
    let reply = match mode.as_deref() {
        None => client.call(Call::Status).await?,
        Some(raw) => match omakai_proto::ApprovalMode::parse(raw) {
            Some(parsed) => client.call(Call::Mode { mode: parsed }).await?,
            None => {
                return Err(Usage(format!(
                    "`{raw}` is not an approval mode. Use: omakai mode ask, omakai mode auto, or omakai mode bypass"
                ))
                .into());
            }
        },
    };
    let Reply::Status { status } = reply else { return Err(unexpected(&reply)) };
    say(render::approval_mode(status.approval_mode));
    Ok(())
}

/// Silent on purpose: nothing is lost when the daemon is not there to hear it.
pub async fn transcribe(file: String) -> Result<()> {
    let mut client = Client::connect().await?;
    let reply = client
        .call(Call::Transcribe(omakai_proto::TranscribeParams { path: Some(file), ..Default::default() }))
        .await?;
    match reply {
        Reply::Transcribed { text } => {
            say(&text);
            Ok(())
        }
        other => Err(unexpected(&other)),
    }
}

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

pub async fn stop() -> Result<()> {
    let reply = Client::connect().await?.call(Call::EmergencyStop).await?;
    let Reply::Status { .. } = reply else { return Err(unexpected(&reply)) };
    say("Stopped. Desktop control is paused. Resume with: omakai resume");
    Ok(())
}

pub async fn resume() -> Result<()> {
    let reply = Client::connect().await?.call(Call::DesktopResume).await?;
    let Reply::Status { .. } = reply else { return Err(unexpected(&reply)) };
    say("Desktop control resumed.");
    Ok(())
}

/// Record a short local voice clip and transcribe it via `superwhisper` (or `OMAKAI_VOICE_STT`).
///
/// Security boundary: this command ONLY captures audio, transcribes it, and prints the
/// transcript. It never connects to the daemon, never changes approval modes, never
/// resolves approvals, and never calls `resume`.
pub async fn voice(max_secs: u64, json: bool) -> Result<()> {
    let max_secs = max_secs.clamp(1, 60);
    let (recorder_bin, recorder_args) = resolve_voice_recorder()?;
    let stt_bin = resolve_voice_stt()?;

    let dir = paths::runtime_dir().join("tmp");
    std::fs::create_dir_all(&dir).with_context(|| format!("Cannot create temp directory {}", dir.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
    }

    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let wav_path = dir.join(format!("voice-{}-{nanos}-{n}.wav", std::process::id()));

    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let _file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&wav_path)
            .with_context(|| format!("Cannot create private temp WAV file {}", wav_path.display()))?;
    }
    #[cfg(not(unix))]
    {
        let _file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&wav_path)
            .with_context(|| format!("Cannot create temp WAV file {}", wav_path.display()))?;
    }

    struct TempWavGuard(PathBuf);
    impl Drop for TempWavGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }
    let wav_guard = TempWavGuard(wav_path.clone());

    let mut signals = VoiceSignals::install()?;

    let mut recorder = tokio::process::Command::new(&recorder_bin)
        .args(recorder_args)
        .arg(&wav_path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .with_context(|| format!("Cannot start audio recorder `{}`", recorder_bin.display()))?;

    let recorder_pid = recorder.id();
    let sleep = tokio::time::sleep(std::time::Duration::from_secs(max_secs));
    tokio::pin!(sleep);

    let mut stop_recorder = false;
    let mut exited_status: Option<std::process::ExitStatus> = None;

    tokio::select! {
        res = recorder.wait() => {
            exited_status = Some(res.context("Failed while waiting for the audio recorder")?);
        }
        () = &mut sleep => {
            stop_recorder = true;
        }
        () = signals.cancelled() => {
            stop_recorder = true;
        }
    }

    if stop_recorder {
        // Send SIGINT so pw-record/parecord/arecord flushes the WAV header cleanly.
        #[cfg(unix)]
        if let Some(pid) = recorder_pid {
            send_sigint(pid);
        }
        if tokio::time::timeout(std::time::Duration::from_secs(2), recorder.wait()).await.is_err() {
            let _ = recorder.kill().await;
            let _ = recorder.wait().await;
        }
    } else if let Some(status) = exited_status
        && !status.success()
    {
        let mut err = String::new();
        if let Some(mut stderr) = recorder.stderr.take() {
            use tokio::io::AsyncReadExt;
            let _ = stderr.read_to_string(&mut err).await;
        }
        let err = err.trim();
        return Err(if err.is_empty() {
            anyhow!("Audio recording failed. Check your microphone and try again.")
        } else {
            anyhow!("Audio recording failed: {err}")
        });
    }

    let wav_len = std::fs::metadata(&wav_path).map(|m| m.len()).unwrap_or(0);
    if wav_len == 0 {
        return Err(anyhow!("No speech detected."));
    }

    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
    let out = run_voice_stt_until(
        &stt_bin,
        &[std::ffi::OsStr::new("transcribe"), wav_path.as_os_str()],
        deadline,
        &mut signals,
    )
    .await?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(if err.is_empty() {
            anyhow!("Voice transcription failed. Try again or type your request instead.")
        } else {
            anyhow!("Voice transcription failed: {err}")
        });
    }
    let raw = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let text = match parse_superwhisper_transcribe(&raw)? {
        SuperwhisperReply::Text(t) => t,
        SuperwhisperReply::Session(sid) => poll_voice_stt_read(&stt_bin, sid, deadline, &mut signals).await?,
    };

    // Remove the temporary WAV file before writing stdout (which may exit on broken pipe).
    drop(wav_guard);

    let transcript = text.trim();
    if transcript.is_empty() {
        return Err(anyhow!("No speech detected."));
    }

    if json {
        say(&serde_json::json!({ "transcript": transcript }).to_string());
    } else {
        say(transcript);
    }
    Ok(())
}

fn resolve_voice_recorder() -> Result<(PathBuf, &'static [&'static str])> {
    const RECORDERS: &[(&str, &[&str])] = &[
        ("pw-record", &["--format=s16", "--rate=16000", "--channels=1"]),
        ("parecord", &["--format=s16le", "--rate=16000", "--channels=1", "--file-format=wav"]),
        ("arecord", &["-f", "S16_LE", "-r", "16000", "-c", "1", "-t", "wav"]),
    ];
    for &(name, args) in RECORDERS {
        if let Some(bin) = find_in_path(name) {
            return Ok((bin, args));
        }
    }
    Err(anyhow!(
        "No audio recorder found on PATH. Install PipeWire (`pw-record`), PulseAudio (`parecord`), or ALSA (`arecord`) to use voice input."
    ))
}

fn resolve_voice_stt() -> Result<PathBuf> {
    if let Some(override_bin) = std::env::var_os("OMAKAI_VOICE_STT").filter(|v| !v.is_empty()) {
        let path = PathBuf::from(&override_bin);
        if path.components().count() > 1 {
            if path.is_file() {
                return Ok(path);
            }
            return Err(anyhow!(
                "Voice transcriber `{}` from OMAKAI_VOICE_STT was not found. Check the path or unset OMAKAI_VOICE_STT.",
                path.display()
            ));
        }
        if let Some(found) = find_in_path(&override_bin.to_string_lossy()) {
            return Ok(found);
        }
        return Err(anyhow!(
            "Voice transcriber `{}` from OMAKAI_VOICE_STT was not found on PATH.",
            override_bin.to_string_lossy()
        ));
    }
    find_in_path("superwhisper").ok_or_else(|| {
        anyhow!("Local voice transcription requires `superwhisper` on PATH. Install superwhisper or set OMAKAI_VOICE_STT.")
    })
}

#[cfg(unix)]
fn send_sigint(pid: u32) {
    // POSIX SIGINT is 2 on both Linux and macOS; sending it lets the recorder flush the WAV header.
    unsafe extern "C" {
        fn kill(pid: std::ffi::c_int, sig: std::ffi::c_int) -> std::ffi::c_int;
    }
    const SIGINT: std::ffi::c_int = 2;
    if let Ok(pid) = std::ffi::c_int::try_from(pid)
        && pid > 0
    {
        unsafe {
            let _ = kill(pid, SIGINT);
        }
    }
}

struct VoiceSignals {
    #[cfg(unix)]
    sigterm: tokio::signal::unix::Signal,
    #[cfg(unix)]
    sigint: tokio::signal::unix::Signal,
}

impl VoiceSignals {
    fn install() -> Result<Self> {
        #[cfg(unix)]
        {
            Ok(Self {
                sigterm: tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
                    .context("Cannot register SIGTERM handler")?,
                sigint: tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())
                    .context("Cannot register SIGINT handler")?,
            })
        }
        #[cfg(not(unix))]
        {
            Ok(Self {})
        }
    }

    async fn cancelled(&mut self) {
        #[cfg(unix)]
        {
            tokio::select! {
                _ = self.sigterm.recv() => {}
                _ = self.sigint.recv() => {}
            }
        }
        #[cfg(not(unix))]
        {
            let _ = tokio::signal::ctrl_c().await;
        }
    }
}

enum SuperwhisperReply {
    Text(String),
    Session(u64),
}

async fn run_voice_stt_until(
    stt_bin: &std::path::Path,
    args: &[&std::ffi::OsStr],
    deadline: tokio::time::Instant,
    signals: &mut VoiceSignals,
) -> Result<std::process::Output> {
    let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
    if remaining.is_zero() {
        return Err(anyhow!("Voice transcription timed out. Try a shorter clip or type your request instead."));
    }
    let mut child = tokio::process::Command::new(stt_bin)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .with_context(|| format!("Cannot start voice transcriber `{}`", stt_bin.display()))?;

    let stdout_task = child.stdout.take().map(|mut out| {
        tokio::spawn(async move {
            use tokio::io::AsyncReadExt;
            let mut buf = Vec::new();
            let _ = out.read_to_end(&mut buf).await;
            buf
        })
    });
    let stderr_task = child.stderr.take().map(|mut err| {
        tokio::spawn(async move {
            use tokio::io::AsyncReadExt;
            let mut buf = Vec::new();
            let _ = err.read_to_end(&mut buf).await;
            buf
        })
    });

    let sleep = tokio::time::sleep(remaining);
    tokio::pin!(sleep);

    let status = tokio::select! {
        res = child.wait() => res.context("Voice transcription failed")?,
        () = &mut sleep => {
            let _ = child.kill().await;
            let _ = child.wait().await;
            return Err(anyhow!("Voice transcription timed out. Try a shorter clip or type your request instead."));
        }
        () = signals.cancelled() => {
            let _ = child.kill().await;
            let _ = child.wait().await;
            return Err(anyhow!("Voice transcription cancelled."));
        }
    };

    let stdout = match stdout_task {
        Some(task) => task.await.unwrap_or_default(),
        None => Vec::new(),
    };
    let stderr = match stderr_task {
        Some(task) => task.await.unwrap_or_default(),
        None => Vec::new(),
    };
    Ok(std::process::Output { status, stdout, stderr })
}

fn parse_superwhisper_transcribe(raw: &str) -> Result<SuperwhisperReply> {
    if raw.starts_with('{')
        && let Ok(v) = serde_json::from_str::<serde_json::Value>(raw)
    {
        if v.get("error").and_then(|e| e.as_str()).is_some_and(|e| !e.trim().is_empty()) {
            return Err(anyhow!("Voice transcription failed. Try again or type your request instead."));
        }
        if let Some(t) = v.get("text").or_else(|| v.get("transcript")).and_then(|s| s.as_str()) {
            return Ok(SuperwhisperReply::Text(t.trim().to_string()));
        }
        if v.get("ok").and_then(|b| b.as_bool()) == Some(true)
            && let Some(sid) = v.get("session_id").and_then(|n| n.as_u64())
        {
            return Ok(SuperwhisperReply::Session(sid));
        }
        return Ok(SuperwhisperReply::Text(String::new()));
    }
    Ok(SuperwhisperReply::Text(raw.trim().to_string()))
}

/// Parse one `superwhisper read` output line for `expected_session_id`.
/// Returns `Ok(None)` while the session is still in progress (empty, `null`, different session,
/// or matching session where `text`/`raw`/`transcript` is absent or `null`).
fn parse_superwhisper_read(raw: &str, expected_session_id: u64) -> Result<Option<String>> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == "null" {
        return Ok(None);
    }
    let Ok(v) = serde_json::from_str::<serde_json::Value>(trimmed) else {
        return Ok(None);
    };
    if v.get("session_id").and_then(|n| n.as_u64()) != Some(expected_session_id) {
        return Ok(None);
    }
    if v.get("error").and_then(|e| e.as_str()).is_some_and(|e| !e.trim().is_empty()) {
        return Err(anyhow!("Voice transcription failed. Try again or type your request instead."));
    }
    let Some(text) = ["text", "raw", "transcript"]
        .into_iter()
        .find_map(|key| v.get(key).and_then(|val| val.as_str()))
    else {
        return Ok(None);
    };
    Ok(Some(text.trim().to_string()))
}

async fn poll_voice_stt_read(
    stt_bin: &std::path::Path,
    expected_session_id: u64,
    deadline: tokio::time::Instant,
    signals: &mut VoiceSignals,
) -> Result<String> {
    loop {
        let out = run_voice_stt_until(stt_bin, &[std::ffi::OsStr::new("read")], deadline, signals).await?;
        if out.status.success() {
            let raw = String::from_utf8_lossy(&out.stdout);
            if let Some(text) = parse_superwhisper_read(&raw, expected_session_id)? {
                return Ok(text);
            }
        }
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return Err(anyhow!("Voice transcription timed out. Try a shorter clip or type your request instead."));
        }
        tokio::select! {
            () = tokio::time::sleep(std::time::Duration::from_millis(150).min(remaining)) => {}
            () = signals.cancelled() => {
                return Err(anyhow!("Voice transcription cancelled."));
            }
        }
    }
}

pub async fn approve(approval_id: String, decision: Decision) -> Result<()> {
    Client::connect().await?.call(Call::Approve { approval_id, decision }).await?;
    say(match decision {
        Decision::Allow => "Allowed.",
        Decision::AllowSession => "Allowed for the rest of the session. If the question was about a web site, the site stays allowed: see omakai site list.",
        Decision::Deny => "Denied.",
    });
    Ok(())
}

/// The newest session started at the desktop, for `--continue`: never one a channel or a
/// trigger started, however recent.
pub async fn last_session(client: &mut Client) -> Result<Option<String>> {
    let reply = client.call(Call::SessionsList { limit: 1, all: false }).await?;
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

/// How long the doctor waits for Keystone to say whether its server is up.
const KEYSTONE_ANSWER: std::time::Duration = std::time::Duration::from_secs(3);

/// Whether the Keystone at `path` has its server running. The doctor asks the program
/// itself, not the daemon, so the answer is there when the daemon is down too. Only the
/// program saying so counts as down: one that is slow or answers something else is not accused.
async fn keystone_server_is_down(path: &std::path::Path) -> bool {
    let asked = tokio::process::Command::new(path).args(["list", "deployments", "--json"]).stdin(Stdio::null()).kill_on_drop(true).output();
    match tokio::time::timeout(KEYSTONE_ANSWER, asked).await {
        Ok(Ok(out)) if !out.status.success() => [&out.stdout, &out.stderr].iter().any(|text| String::from_utf8_lossy(text).contains("management_unavailable")),
        _ => false,
    }
}

/// Check what Omakai needs. Only an unreachable daemon is a failure; the rest is advice.
pub async fn doctor() -> Result<i32> {
    let row = |ok: bool, name: &str, text: &str| say(&format!("{}  {name:<8}  {text}", if ok { "ok" } else { "--" }));
    let mut client = Client::connect().await;
    let status = match &mut client {
        Ok(client) => match client.call(Call::Status).await {
            Ok(Reply::Status { status }) => Ok(status),
            Ok(other) => Err(unexpected(&other)),
            Err(e) => Err(e),
        },
        Err(e) => Err(anyhow!("{e:#}")),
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
            None if s.model_problem.is_some() => row(false, "model", &format!("not running. {}", s.model_problem.as_deref().unwrap_or_default())),
            None if s.asleep.is_some() => row(true, "model", &format!("{} is asleep; it loads when you ask", s.asleep.as_deref().unwrap_or_default())),
            _ => {
                // With nothing running, say which of the two it is: a model to choose, or
                // none that could be chosen yet.
                let models = match &mut client {
                    Ok(client) => match client.call(Call::ModelList).await {
                        Ok(Reply::Models { models }) => Some(models),
                        _ => None,
                    },
                    Err(_) => None,
                };
                match models {
                    Some(models) if !models.iter().any(render::usable_now) => {
                        row(false, "model", &format!("none can be used yet. Set one up with: {}", render::MODEL_SETUP))
                    }
                    _ => row(false, "model", "none running. Choose one with: omakai model"),
                }
            }
        },
        Err(_) => row(false, "model", "unknown while the daemon is down"),
    }
    if let Ok(s) = &status
        && let (Some(m), Some(fixed)) = (&s.model, s.fixed_prompt_tokens)
        && s.state != State::ModelDown
    {
        let (ok, text) = render::context_room(m.context_tokens, fixed);
        row(ok, "context", &text);
    }
    // Found as the daemon finds it: on PATH or in ~/.local/bin, or where the settings say.
    let binary = Config::load().unwrap_or_default().keystone.binary;
    match omakai_model::keystone::locate(&binary, &omakai_proto::paths::home_dir()) {
        None => row(
            false,
            "keystone",
            &format!(
                "Keystone was not found. Omakai's own models need it: run {}. An endpoint or one of Omarchy's models works without it",
                render::MODEL_SETUP
            ),
        ),
        Some(path) => {
            if keystone_server_is_down(&path).await {
                let text = format!(
                    "{} is installed, but its server is not running. Start it with: {} (or, if you set it up by hand: systemctl --user enable --now {})",
                    path.display(),
                    render::MODEL_SETUP,
                    omakai_model::keystone::UNIT
                );
                row(false, "keystone", &text);
            } else {
                row(true, "keystone", &path.display().to_string());
            }
        }
    }
    match find_in_path("omarchy") {
        Some(path) => row(true, "omarchy", &path.display().to_string()),
        None => row(false, "omarchy", "not found on PATH. Desktop commands only work on Omarchy"),
    }
    Ok(code)
}

// ---- triggers ----

use crate::TriggerCmd;
use crate::triggers::{self, Outcome, Trigger};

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
                        "name": t.name, "description": t.description, "every": t.every, "at": t.at, "days": t.days,
                        "once": t.once, "once_at": t.once_at, "watch": t.watch, "when": t.when, "condition": t.condition,
                        "cooldown": t.cooldown, "schedule": t.schedule_label(), "enabled": t.enabled, "command": t.command, "prompt": t.prompt,
                        "remind": t.remind, "allow": t.allow,
                        "space": t.space, "channel": t.channel, "notify_on": t.notify_on.as_str(), "next_run": t.next_run(&state), "runs": state.runs,
                        "last_ok": state.ok, "last_summary": state.summary,
                    }).to_string());
                    continue;
                }
                let next = if !t.enabled {
                    if t.once && state.runs > 0 { "done".to_string() } else { "paused".to_string() }
                } else if t.watch.is_some() {
                    "watching".to_string()
                } else {
                    match t.next_run(&state).map(|ts| ts.saturating_sub(now)) {
                        None => "done".to_string(),
                        Some(left) if left < 60 => "due now".to_string(),
                        Some(left) => format!("in {}", triggers::span(left)),
                    }
                };
                let last = if state.runs == 0 { "not run yet".to_string() } else { outcome_line(state.ok, &state.summary) };
                rows.push(vec![t.name.clone(), t.schedule_label(), next, render::truncate(&last, 60)]);
            }
            if !json {
                for line in render::table(&rows) {
                    say(&line);
                }
            }
        }
        Some(TriggerCmd::Add(args)) => {
            let crate::TriggerAddArgs {
                name,
                every,
                at,
                days,
                once,
                in_delay,
                watch,
                when,
                condition,
                cooldown,
                command,
                prompt,
                remind,
                allow,
                allow_tainted_writes,
                space,
                channel,
                notify_on,
                description,
                timeout,
                replace,
                yes,
            } = *args;
            let now_ts = triggers::now();
            let (at_canonical, once, once_at) = if let Some(delay_str) = in_delay {
                if at.is_some() || every.is_some() || watch.is_some() {
                    return Err(Usage("Choose one schedule: --every, --at, --in, or --watch.".into()).into());
                }
                let secs = triggers::parse_every(&delay_str).map_err(|e| Usage(format!("{e:#}")))?;
                (None, true, Some(now_ts.saturating_add(secs)))
            } else if let Some(at_raw) = at {
                let (h, m) = triggers::parse_at(&at_raw).map_err(|e| Usage(format!("{e:#}")))?;
                let canon = triggers::format_at(h, m);
                let target = if once {
                    triggers::next_wall_clock_after(now_ts, h, m, triggers::DayMask::ALL, &chrono::Local)
                } else {
                    None
                };
                (Some(canon), once, target)
            } else {
                (None, once, None)
            };
            let trigger = Trigger {
                name,
                description,
                every,
                at: at_canonical,
                days,
                once,
                once_at,
                // The timer does not run in this directory: a path given from here is saved in full.
                watch: watch.as_deref().map(triggers::full_watch_path),
                when,
                condition,
                cooldown,
                command,
                prompt,
                remind,
                allow,
                allow_tainted_writes,
                space,
                channel,
                notify_on: notify_on.into(),
                enabled: true,
                timeout_secs: timeout.max(1),
            };
            trigger.check().map_err(|e| Usage(format!("{e:#}")))?;
            if let Some(raw_watch) = &trigger.watch {
                let path = triggers::expand_watch_path(raw_watch);
                if !path.exists() {
                    return Err(Usage(format!("There is nothing to watch at `{}`. Create the file or folder first, or check the path.", path.display())).into());
                }
            }
            if let Some(sp) = &trigger.space {
                let spaces = omakai_spaces::Spaces::default_dir();
                if spaces.get_space(sp)?.is_none() {
                    return Err(Usage(format!("There is no Space named `{sp}`. Create it with: omakai space new {sp}")).into());
                }
            }
            if let Some(ch) = &trigger.channel {
                let path = omakai_channels::store::dir().join(format!("{ch}.toml"));
                if !path.is_file() {
                    return Err(Usage(format!("There is no channel named `{ch}`. See: omakai channel")).into());
                }
                omakai_channels::store::load(&path).map_err(|e| Usage(format!("{e:#}")))?;
            }
            if triggers::exists(&trigger.name) && !replace {
                return Err(Usage(format!("A trigger named `{}` exists. Choose another name, or add --replace.", trigger.name)).into());
            }
            say(&format!("Trigger {}: {}, {}", trigger.name, trigger.schedule_label(), trigger.action()));
            if let Some(cond) = trigger.condition_label() {
                say(&format!("  condition: {cond}"));
            }
            if let Some(cd) = &trigger.cooldown {
                say(&format!("  cooldown: {cd}"));
            }
            if let Some(sp) = &trigger.space {
                say(&format!("  space: {sp}"));
            }
            if let Some(ch) = &trigger.channel {
                say(&format!("  delivers to channel: {ch} ({})", trigger.notify_on));
            }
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
            // The clock starts now: intervals count from now, wall-clock schedules pick the next occurrence
            // after now, and a watch starts from what is there now, so adding it does not fire it.
            let initial_state = triggers::start_state(&trigger, now_ts);
            triggers::set_state(&trigger.name, &initial_state)?;
            let first = match trigger.next_run(&initial_state) {
                Some(ts) => format!("First run in {}.", triggers::span(ts.saturating_sub(now_ts))),
                None => "Watching for changes.".to_string(),
            };
            say(&format!("Saved. {first} Run it now with: omakai trigger run {}", trigger.name));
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
            say(&format!("  {}; {}", t.schedule_label(), t.action()));
            if let Some(w) = &t.watch {
                say(&format!("  watch: {w}"));
            }
            if let Some(cond) = t.condition_label() {
                say(&format!("  condition: {cond}"));
            }
            if let Some(cd) = &t.cooldown {
                say(&format!("  cooldown: {cd}"));
            }
            if let Some(sp) = &t.space {
                say(&format!("  space: {sp}"));
            }
            if let Some(ch) = &t.channel {
                say(&format!("  channel: {ch} ({})", t.notify_on));
            }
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
            if enable
                && let Err(e) = triggers::ensure_timer().await
            {
                note(&format!("{e:#}"));
            }
            say(&format!("{name} is {}.", if enable { "on" } else { "paused" }));
        }
        Some(TriggerCmd::Run { name, force }) => {
            let t = triggers::load(&name).map_err(|e| Usage(format!("{e:#}")))?;
            let outcome = run_trigger(&t, force).await;
            if !outcome.output.trim().is_empty() {
                say(outcome.output.trim_end());
            }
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
                if t.due(&triggers::state(&t.name), now) && !run_trigger(&t, false).await.ok {
                    failed += 1;
                }
            }
            return Ok(if failed == 0 { 0 } else { 1 });
        }
    }
    Ok(0)
}

/// `ok: moved 3 files`, `skipped: condition not met`, or the failure as it is.
fn outcome_line(ok: bool, summary: &str) -> String {
    if !ok || summary.starts_with("skipped:") {
        summary.to_string()
    } else {
        format!("ok: {summary}")
    }
}

/// Run one trigger now and record what happened.
async fn run_trigger(trigger: &Trigger, force: bool) -> Outcome {
    let started = triggers::now();
    let timeout = std::time::Duration::from_secs(trigger.timeout_secs);
    let watch_path = trigger.watch.as_deref().map(triggers::expand_watch_path);
    let watch_prev = watch_path.as_ref().map(|_| triggers::watch_prev_file(&trigger.name)).filter(|p| p.is_file());
    let watch_env = watch_path.as_deref().map(|p| (p, watch_prev.as_deref()));
    // Taken before anything runs: a change made during the run then fires the trigger again.
    let seen = watch_path.as_deref().and_then(|path| triggers::observe_watch(&trigger.name, path));

    // Fast shell pre-check: if `--when` exits non-zero, skip execution without waking the model or notifying.
    let pre_check_outcome = if !force
        && let Some(when_cmd) = trigger.when.as_deref()
    {
        let check_timeout = timeout.min(std::time::Duration::from_secs(30));
        match triggers::check_when(when_cmd, check_timeout, watch_env).await {
            triggers::WhenCheck::Proceed => None,
            triggers::WhenCheck::Skip(reason) => Some(Outcome::skipped(reason)),
            triggers::WhenCheck::Error(err) => {
                Some(Outcome { ok: false, skipped: false, summary: triggers::summarise(false, &err), message: err.clone(), output: err })
            }
        }
    } else {
        None
    };

    let outcome = if let Some(pre) = pre_check_outcome {
        pre
    } else {
        match (&trigger.command, &trigger.prompt, &trigger.remind) {
            (Some(command), _, _) => triggers::run_command(command, timeout, watch_env).await,
            (_, Some(prompt), _) => {
                let with_watch = match (&watch_path, &watch_prev) {
                    (Some(path), Some(prev)) => format!(
                        "Watched file changed: {} (previous copy saved at {} so you can diff what changed).\n\n{prompt}",
                        path.display(),
                        prev.display()
                    ),
                    (Some(path), None) => format!("Watched path changed: {}.\n\n{prompt}", path.display()),
                    (None, _) => prompt.clone(),
                };
                let effective_prompt = match trigger.condition.as_deref() {
                    Some(cond) => triggers::wrap_conditional_prompt(cond, &with_watch),
                    None => with_watch,
                };
                match tokio::time::timeout(
                    timeout,
                    ask_unattended(
                        &effective_prompt,
                        &trigger.allow,
                        trigger.allow_tainted_writes,
                        trigger.space.as_deref(),
                        trigger.condition.is_some(),
                    ),
                )
                .await
                {
                    Ok(Ok(outcome)) => outcome,
                    Ok(Err(e)) => Outcome { ok: false, skipped: false, summary: triggers::summarise(false, &format!("{e:#}")), output: format!("{e:#}"), message: String::new() },
                    Err(_) => Outcome { ok: false, skipped: false, summary: format!("stopped: it ran longer than {} s", timeout.as_secs()), output: String::new(), message: String::new() },
                }
            }
            (_, _, Some(remind)) => triggers::run_reminder(remind),
            _ => Outcome { ok: false, skipped: false, summary: "failed: nothing to do".into(), output: String::new(), message: String::new() },
        }
    };
    if let Err(e) = triggers::record(trigger, &outcome, started, seen).await {
        note(&format!("could not record the run of {}: {e:#}", trigger.name));
    }
    if trigger.once && trigger.enabled {
        let mut done = trigger.clone();
        done.enabled = false;
        if let Err(e) = triggers::save(&done) {
            note(&format!("could not disable completed one-shot trigger {}: {e:#}", trigger.name));
        }
    }
    outcome
}

/// Ask Omakai with nobody to approve. The log gets every command it ran and its answer.
async fn ask_unattended(
    prompt: &str,
    allow: &[String],
    allow_tainted_writes: bool,
    space: Option<&str>,
    conditional: bool,
) -> Result<Outcome> {
    // The daemon would run without the Space's instructions and say nothing about it.
    if let Some(sp) = space
        && omakai_spaces::Spaces::default_dir().get_space(sp)?.is_none()
    {
        return Err(anyhow!("Space `{sp}` no longer exists. Create it again with: omakai space new {sp}"));
    }
    let mut client = Client::connect().await?;
    let params = omakai_proto::PromptParams {
        session: None,
        text: prompt.to_string(),
        images: Vec::new(),
        audio: Vec::new(),
        cwd: std::env::var("HOME").ok(),
        space: space.map(str::to_string),
        audio_path: None,
        unattended: Some(omakai_proto::Unattended { allow: allow.to_vec(), pretend: false, allow_tainted_writes }),
        asking: None,
    };
    let mut log = String::new();
    let mut refused = false;
    let reply = client
        .call_with(Call::Prompt(params), |event| match event {
            Event::ToolStarted { summary, agent, .. } => {
                log.push_str(&format!("· {}{}\n", render::agent_mark(agent), render::one_line(&summary)))
            }
            Event::ToolFinished { ok: false, preview, .. } => {
                refused |= preview.contains("not approved for this unattended run");
                log.push_str(&format!("  failed: {}\n", preview.lines().next().unwrap_or_default()));
            }
            _ => {}
        })
        .await?;
    let Reply::Turn { text, stopped, refused_calls, .. } = reply else { return Err(unexpected(&reply)) };
    refused |= refused_calls > 0;
    log.push_str(text.trim());
    let finished = stopped == omakai_proto::StopReason::Done;
    if !refused && finished && conditional && triggers::is_no_notify(&text) {
        return Ok(Outcome::skipped(log));
    }
    let summary = if refused {
        "failed: it wanted a command that is not approved; see: omakai trigger log".to_string()
    } else if !finished {
        "failed: it stopped before it was done (step limit or cancelled); see: omakai trigger log".to_string()
    } else {
        triggers::summarise(true, text.trim())
    };
    Ok(Outcome { ok: !refused && finished, skipped: false, summary, output: log, message: text.trim().to_string() })
}

// ---- spaces & artifacts ----

use crate::{ArtifactCmd, SpaceCmd};

pub fn space(action: Option<SpaceCmd>) -> Result<()> {
    let store = omakai_spaces::Spaces::default_dir();
    match action {
        None | Some(SpaceCmd::List { .. }) => {
            let json = matches!(action, Some(SpaceCmd::List { json: true }));
            let list = store.list_spaces()?;
            if json {
                for s in list {
                    say(&serde_json::to_string(&s)?);
                }
            } else if list.is_empty() {
                say("No spaces yet. Create one with: omakai space new <name> --description \"...\"");
            } else {
                let rows: Vec<Vec<String>> = list
                    .into_iter()
                    .map(|s| vec![s.name, format!("{} artifacts", s.artifacts), s.description])
                    .collect();
                for line in render::table(&rows) {
                    say(&line);
                }
            }
        }
        Some(SpaceCmd::New { name, description, cwd, instructions }) => {
            let info = store
                .create_space(&name, &description, cwd, instructions.as_deref())
                .map_err(|e| Usage(format!("{e:#}")))?;
            say(&format!("Space `{}` ready at {}", info.name, info.path));
            say(&format!("Use it in chat with: omakai --space {}   (or `/space {}` inside chat)", info.name, info.name));
        }
        Some(SpaceCmd::Show { name, json }) => {
            let detail = store
                .get_space(&name)
                .map_err(|e| Usage(format!("{e:#}")))?
                .ok_or_else(|| Usage(format!("Space `{name}` was not found. List spaces with: omakai space list")))?;
            if json {
                say(&serde_json::json!({
                    "space": detail.info,
                    "instructions": detail.instructions,
                    "artifacts": detail.artifacts,
                })
                .to_string());
                return Ok(());
            }
            say(&format!("◆ {}", detail.info.name));
            if !detail.info.description.is_empty() {
                say(&format!("  {}", detail.info.description));
            }
            if let Some(cwd) = &detail.info.cwd {
                say(&format!("  cwd: {cwd}"));
            }
            say(&format!("  path: {}", detail.info.path));
            if !detail.instructions.trim().is_empty() {
                say("");
                say("Instructions:");
                say(detail.instructions.trim());
            }
            say("");
            if detail.artifacts.is_empty() {
                say("Artifacts: (none yet)");
            } else {
                say("Artifacts:");
                let rows: Vec<Vec<String>> = detail
                    .artifacts
                    .into_iter()
                    .map(|a| vec![format!("{}.{}", a.name, a.format), format!("v{}", a.version), a.title])
                    .collect();
                for line in render::table(&rows) {
                    say(&line);
                }
            }
        }
        Some(SpaceCmd::Instructions { name, text }) => {
            let new_text = if !text.is_empty() {
                Some(text.join(" "))
            } else if !std::io::stdin().is_terminal() {
                use std::io::Read;
                let mut buf = String::new();
                std::io::stdin().read_to_string(&mut buf)?;
                // Nothing piped in is a request to print: the chat and the bar widget run
                // commands with no input, and that must not erase the instructions.
                (!buf.trim().is_empty()).then_some(buf)
            } else {
                None
            };
            if let Some(inst) = new_text {
                store.set_instructions(&name, &inst).map_err(|e| Usage(format!("{e:#}")))?;
                say(&format!("Updated instructions for space `{name}`."));
            } else {
                let detail = store
                    .get_space(&name)
                    .map_err(|e| Usage(format!("{e:#}")))?
                    .ok_or_else(|| Usage(format!("Space `{name}` was not found.")))?;
                if detail.instructions.trim().is_empty() {
                    say(&format!("Space `{name}` has no instructions yet. Set them with: omakai space instructions {name} \"...\""));
                } else {
                    say(detail.instructions.trim_end());
                }
            }
        }
        Some(SpaceCmd::Remove { name }) => {
            if !store.remove_space(&name).map_err(|e| Usage(format!("{e:#}")))? {
                return Err(Usage(format!("Space `{name}` was not found. List spaces with: omakai space list")).into());
            }
            say(&format!("Removed space `{name}` and its artifacts."));
        }
    }
    Ok(())
}

pub async fn artifact(action: Option<ArtifactCmd>) -> Result<()> {
    let store = omakai_spaces::Spaces::default_dir();
    match action {
        None | Some(ArtifactCmd::List { .. }) => {
            let (space, json) = match action {
                Some(ArtifactCmd::List { space, json }) => (space, json),
                _ => (None, false),
            };
            let items = match space {
                Some(sp) => store.list_artifacts(&sp).map_err(|e| Usage(format!("{e:#}")))?,
                None => {
                    let mut all = Vec::new();
                    for sp in store.list_spaces()? {
                        all.extend(store.list_artifacts(&sp.name)?);
                    }
                    all.sort_by(|a, b| b.updated_at.cmp(&a.updated_at).then_with(|| a.name.cmp(&b.name)));
                    all
                }
            };
            if json {
                for a in items {
                    say(&serde_json::to_string(&a)?);
                }
            } else if items.is_empty() {
                say("No artifacts yet. Ask Omakai to create one, or open a Space with: omakai space new <name>");
            } else {
                let rows: Vec<Vec<String>> = items
                    .into_iter()
                    .map(|a| vec![a.space, format!("{}.{}", a.name, a.format), format!("v{}", a.version), a.title])
                    .collect();
                for line in render::table(&rows) {
                    say(&line);
                }
            }
        }
        Some(ArtifactCmd::Show { space, name, version }) => {
            let art = store.read_artifact(&space, &name, version)?;
            say(&art.content);
        }
        Some(ArtifactCmd::History { space, name }) => {
            let versions = store.artifact_versions(&space, &name)?;
            let labels: Vec<String> = versions.into_iter().map(|v| format!("v{v}")).collect();
            say(&format!("{space}/{name}: {}", labels.join("  ")));
        }
        Some(ArtifactCmd::Diff { space, name, from, to }) => {
            let diff = store.diff_artifact(&space, &name, from, to)?;
            say(diff.trim_end());
        }
        Some(ArtifactCmd::Open { space, name, serve }) => {
            let info = store
                .find_artifact(&space, &name)?
                .ok_or_else(|| Usage(format!("No artifact `{name}` in space `{space}`. List with: omakai artifact list {space}")))?;
            let filename = format!("{}.{}", info.name, info.format);
            // Prefer the running daemon's built-in loopback artifact server in chromeless web-app mode,
            // using a single-use `/open/<ticket>` launch URL so the daemon token never appears in argv or stdout.
            if !serve
                && let Ok(mut client) = Client::connect().await
                && let Ok(Reply::Status { status }) = client.call(Call::Status).await
                && let Some(base) = status.artifacts_url
            {
                match omakai_spaces::request_panel_action(&base, &info.space, &filename, omakai_spaces::PanelMode::Focus).await {
                    Ok(omakai_spaces::PanelAction::Navigated { .. }) => {
                        say(&format!("Switched artifact panel to {}/{filename}.", info.space));
                        return Ok(());
                    }
                    Ok(omakai_spaces::PanelAction::Open { url }) => {
                        let _ = omakai_spaces::open_webapp(&url);
                        say(&format!("Opened {}/{filename} in artifact panel.", info.space));
                        return Ok(());
                    }
                    _ => {
                        if let Ok(ticket_url) = omakai_spaces::request_launch_ticket(&base, &info.space, &filename).await {
                            let _ = omakai_spaces::open_webapp(&ticket_url);
                            say(&format!("Opened {}/{filename} in artifact panel.", info.space));
                            return Ok(());
                        }
                    }
                }
            }
            let needs_server = serve || (info.format == "html" && store.references_sibling(&space, &info));
            if needs_server {
                let server = omakai_spaces::ArtifactServer::start_spaces(store.root().to_path_buf(), 0).await?;
                let ticket_url = server.issue_viewer_ticket(&info.space, &filename)?;
                let _ = omakai_spaces::open_webapp(&ticket_url);
                say(&format!("Opened {}/{filename} in artifact panel on http://{}.", info.space, server.addr()));
                say("Press Ctrl+C to stop serving.");
                let _ = tokio::signal::ctrl_c().await;
            } else {
                let _ = omakai_spaces::open_default(&info.path);
                say(&format!("Opened {}", info.path));
            }
        }
        Some(ArtifactCmd::Serve { space, open, port }) => {
            let dir = store.artifacts_dir(&space).map_err(|e| Usage(format!("{e:#}")))?;
            if !dir.is_dir() {
                return Err(Usage(format!("Space `{space}` has no artifacts yet. Create one first.")).into());
            }
            let server = omakai_spaces::ArtifactServer::start(dir, port).await?;
            match open {
                Some(ref name) => {
                    let info = store
                        .find_artifact(&space, name)?
                        .ok_or_else(|| Usage(format!("No artifact `{name}` in space `{space}`.")))?;
                    let filename = format!("{}.{}", info.name, info.format);
                    let ticket_url = server.issue_artifact_ticket(&filename)?;
                    open_desktop_target(&ticket_url);
                    say(&format!(
                        "Serving space `{space}` artifacts on http://{} (127.0.0.1 only, no-store); opened {filename}.",
                        server.addr()
                    ));
                }
                None => {
                    let url = server.base_url();
                    say(&format!("Serving space `{space}` artifacts on {url} (127.0.0.1 only, no-store)."));
                }
            }
            say("Press Ctrl+C to stop.");
            let _ = tokio::signal::ctrl_c().await;
        }
        Some(ArtifactCmd::Remove { space, name }) => {
            if !store.remove_artifact(&space, &name)? {
                return Err(Usage(format!("No artifact `{name}` in space `{space}`.")).into());
            }
            say(&format!("Removed `{space}/{name}` and its history."));
        }
    }
    Ok(())
}

/// Best-effort desktop opener (`xdg-open` on Linux, `open` on macOS).
pub fn open_desktop_target(target: &str) {
    let opener = if cfg!(target_os = "macos") { "open" } else { "xdg-open" };
    if let Some(bin) = find_in_path(opener) {
        let _ = Command::new(bin)
            .arg(target)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
    }
}

/// Synthesize speech through `[voice.tts]` (e.g. Fish Audio S2-Pro) and either write
/// the WAV file to `out_path` or play it through the local audio server.
pub async fn speak(text: &str, out_path: Option<&str>) -> Result<()> {
    let cfg = omakai_core::Config::load()?;
    let Some(client) = omakai_model::TtsClient::from_config_async(&cfg.voice.tts).await? else {
        anyhow::bail!(
            "Voice TTS is off. Enable `[voice.tts]` in `~/.config/omakai/config.toml` (for example `enabled = true`, `base_url = \"http://127.0.0.1:8091/v1\"`, `model = \"fishaudio/s2-pro\"`)."
        );
    };
    let wav = client.synthesize_wav(text).await?;
    if let Some(dest) = out_path {
        tokio::fs::write(dest, &wav).await.with_context(|| format!("cannot write `{dest}`"))?;
        say(&format!("Saved WAV ({} bytes) to {dest}.", wav.len()));
        return Ok(());
    }

    let dir = paths::runtime_dir().join("tmp");
    std::fs::create_dir_all(&dir).with_context(|| format!("Cannot create temp directory {}", dir.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
    }

    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let tmp = dir.join(format!("speak-{}-{nanos}-{n}.wav", std::process::id()));

    struct TempSpeakGuard(PathBuf);
    impl Drop for TempSpeakGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    {
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut file = opts
            .open(&tmp)
            .with_context(|| format!("cannot create private temporary audio `{}`", tmp.display()))?;
        file.write_all(&wav)
            .and_then(|()| file.flush())
            .with_context(|| format!("cannot write temporary audio `{}`", tmp.display()))?;
    }
    let guard = TempSpeakGuard(tmp.clone());

    let mut signals = VoiceSignals::install()?;
    let players: &[(&str, &[&str])] = &[
        ("pw-play", &[]),
        ("paplay", &[]),
        ("aplay", &["-q"]),
        ("afplay", &[]),
    ];
    let mut played = false;
    for (bin, args) in players {
        let Some(player_path) = find_in_path(bin) else {
            continue;
        };
        let Ok(mut child) = tokio::process::Command::new(&player_path)
            .args(*args)
            .arg(&tmp)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
        else {
            continue;
        };
        tokio::select! {
            res = child.wait() => {
                if let Ok(status) = res && status.success() {
                    played = true;
                    break;
                }
            }
            () = signals.cancelled() => {
                let _ = child.kill().await;
                let _ = child.wait().await;
                drop(guard);
                return Ok(());
            }
        }
    }
    drop(guard);
    if !played {
        anyhow::bail!("No audio player (`pw-play`, `paplay`, `aplay`, or `afplay`) succeeded. Pass `--out <file.wav>` to save the audio.");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{approvals_mode, download_question, engine_question, expand_home, quoted, says_yes};

    #[test]
    fn a_custom_engine_from_elsewhere_is_shown_whole_without_control_characters() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("deployment.yaml"), "name: custom\nengine: my-engine\n").unwrap();
        std::fs::write(dir.path().join("manifest.yaml"), "environment: /opt/x/bin\nargs: [--port, \"{port}\"]\n# \u{1b}[2Jhidden\n").unwrap();
        let recipe = omakai_model::Recipe::load(dir.path(), "community").unwrap();
        let engine = recipe.unread_engine().unwrap().unwrap();
        let question = engine_question(&recipe, &engine);
        assert!(question.contains("engine:   my-engine") && question.contains("program:  /opt/x/bin/llama-server"), "{question}");
        assert!(question.contains("    args: [--port, \"{port}\"]\n") && question.contains("did not ship with Omakai"), "{question}");
        assert!(!question.contains('\u{1b}') && question.contains("[2Jhidden"), "{question:?}");
        assert!(question.ends_with("Register this engine? [y/N] "), "{question}");
        assert_eq!(omakai_model::Recipe::load(dir.path(), "shipped").unwrap().unread_engine().unwrap(), None);
    }

    #[test]
    fn a_download_command_from_elsewhere_is_shown_whole_and_only_yes_agrees() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("deployment.yaml"), "name: scripted\n").unwrap();
        std::fs::write(dir.path().join("omakai.toml"), "[download]\ncommand = \"bash download.sh --all\"\ncheck_path = \"model.gguf\"\n").unwrap();
        let recipe = omakai_model::Recipe::load(dir.path(), "community").unwrap();
        assert_eq!(recipe.unread_download(), Some("bash download.sh --all"));

        let question = download_question(&recipe, "bash download.sh --all");
        assert!(question.contains("\n\n  bash download.sh --all\n\n"), "the command on a line of its own:\n{question}");
        assert!(question.contains(&format!("run in {}", dir.path().display())) && question.contains("did not ship with Omakai"), "{question}");
        assert!(question.ends_with("Run it now? [y/N] "), "{question}");

        for yes in ["y", "Y\n", " yes \n", "YES"] {
            assert!(says_yes(yes), "{yes:?}");
        }
        // Anything else, an empty line and a closed input included, is a no.
        for no in ["", "\n", "n", "no", "yep", "y y", "bash download.sh --all"] {
            assert!(!says_yes(no), "{no:?}");
        }

        // A recipe Omakai ships, and one whose model is there, have nothing to ask about.
        assert_eq!(omakai_model::Recipe::load(dir.path(), "shipped").unwrap().unread_download(), None);
        std::fs::write(dir.path().join("model.gguf"), "").unwrap();
        assert_eq!(recipe.unread_download(), None);
    }

    #[test]
    fn a_word_is_quoted_only_when_a_shell_would_split_it() {
        assert_eq!(quoted("https://example.com/recipes.git"), "https://example.com/recipes.git");
        assert_eq!(quoted("~/my-recipes"), "~/my-recipes");
        assert_eq!(quoted("two words"), "'two words'");
        assert_eq!(quoted("it's"), "'it'\\''s'");
        assert_eq!(quoted(""), "''");
    }

    #[test]
    fn only_a_leading_tilde_of_your_own_home_is_expanded() {
        let home = Some("/srv/home");
        assert_eq!(expand_home("~/notes", home), "/srv/home/notes");
        assert_eq!(expand_home("~", home), "/srv/home");
        for same in ["~other/notes", "/srv/~/notes", "notes", "--flag=~/x"] {
            assert_eq!(expand_home(same, home), same);
        }
        assert_eq!(expand_home("~/notes", None), "~/notes");
    }

    #[test]
    fn a_channel_mode_is_stored_the_same_whichever_spelling_was_typed() {
        for (typed, stored) in [
            ("ask", "ask"),
            ("auto", "auto"),
            ("bypass", "bypass"),
            ("read-only", "read_only"),
            ("read_only", "read_only"),
        ] {
            assert_eq!(approvals_mode(typed), Ok(stored), "{typed}");
        }
        assert!(approvals_mode("on").is_err());
        assert!(approvals_mode("off").is_err());
        let refused = approvals_mode("maybe").unwrap_err();
        assert!(refused.contains("ask, auto, bypass or read-only") && refused.contains("maybe"), "{refused}");
    }

    #[test]
    fn parse_superwhisper_read_waits_past_in_progress_json_and_extracts_completed_text() {
        use super::parse_superwhisper_read;

        // Empty, null, or other sessions keep polling.
        assert_eq!(parse_superwhisper_read("", 7).unwrap(), None);
        assert_eq!(parse_superwhisper_read("null", 7).unwrap(), None);
        assert_eq!(parse_superwhisper_read(r#"{"session_id":6,"text":"old"}"#, 7).unwrap(), None);

        // In-progress matching session where text/raw/transcript is absent or null MUST keep polling.
        assert_eq!(parse_superwhisper_read(r#"{"session_id":7,"status":"processing"}"#, 7).unwrap(), None);
        assert_eq!(parse_superwhisper_read(r#"{"session_id":7,"text":null,"raw":null}"#, 7).unwrap(), None);

        // Completed payloads extract trimmed text (including fallback from null `text` to `transcript`).
        assert_eq!(
            parse_superwhisper_read(r#"{"session_id":7,"text":null,"transcript":"  hello world  "}"#, 7).unwrap(),
            Some("hello world".into())
        );
        assert_eq!(
            parse_superwhisper_read(r#"{"session_id":7,"text":"  done  "}"#, 7).unwrap(),
            Some("done".into())
        );
        // Explicit empty string means transcription finished with no speech.
        assert_eq!(
            parse_superwhisper_read(r#"{"session_id":7,"text":""}"#, 7).unwrap(),
            Some(String::new())
        );
        // Error field fails immediately.
        assert!(parse_superwhisper_read(r#"{"session_id":7,"error":"decode failed"}"#, 7).is_err());
    }
}
