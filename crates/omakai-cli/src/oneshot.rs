//! One turn from the command line: `omakai "do x"` for people, `omakai ask --json` for the widget.

use std::io::{IsTerminal, Write};

use anyhow::Result;
use omakai_proto::{Approval, Call, Decision, Event, Frame, PromptParams, Reply, SecretRequest, StopReason, encode};
use tokio::sync::mpsc;

use crate::client::{Client, DaemonError, LOST, unexpected};
use crate::render::{self, DIM, RESET};

/// The most a note about a running step takes of a line.
const NOTE_COLUMNS: usize = 200;
/// Exit code when an unattended run finishes with one or more refused tool calls.
pub const EXIT_UNATTENDED_REFUSED: i32 = 3;

pub struct Turn {
    pub text: String,
    pub images: Vec<omakai_proto::ImageInput>,
    pub audio: Vec<omakai_proto::AudioInput>,
    pub audio_path: Option<String>,
    pub session: Option<String>,
    pub space: Option<String>,
    pub json: bool,
    /// Nobody is there to approve: only what this allows may run.
    pub unattended: Option<omakai_proto::Unattended>,
}

/// Run the turn and return the process exit code.
pub async fn run(client: &mut Client, turn: Turn) -> Result<i32> {
    let cwd = std::env::current_dir().ok().map(|p| p.display().to_string());
    let unattended_refusal_fails = turn.unattended.as_ref().is_some_and(|u| !u.pretend);
    let id = client
        .send(Call::Prompt(PromptParams {
            session: turn.session,
            text: turn.text,
            images: turn.images,
            audio: turn.audio,
            cwd,
            space: turn.space,
            audio_path: turn.audio_path,
            unattended: turn.unattended,
            asking: None,
        }))
        .await?;
    let mut out = Output { mid_line: false, printed: false, colour: std::io::stderr().is_terminal() };
    let interactive = !turn.json && std::io::stdin().is_terminal() && std::io::stderr().is_terminal();
    let mut answers: Option<mpsc::UnboundedReceiver<String>> = None;
    let mut waiting: Option<Approval> = None;
    let mut session: Option<String> = None;
    let mut interrupted = false;

    loop {
        let frame = tokio::select! {
            frame = client.next_frame() => frame?,
            Some(line) = next_answer(&mut answers), if waiting.is_some() => {
                if let Some(approval) = waiting.take() {
                    // A question about a web site can be answered for good, although it always asks.
                    let once_only = !allows_always(&approval);
                    match parse_answer(&line, once_only) {
                        Some(decision) => {
                            client.send(Call::Approve { approval_id: approval.id, decision }).await?;
                        }
                        None => {
                            if once_only {
                                eprint!("Please answer y or n (this action always asks): ");
                            } else {
                                eprint!("Please answer y, s (always) or n: ");
                            }
                            waiting = Some(approval);
                        }
                    }
                }
                continue;
            }
            _ = tokio::signal::ctrl_c() => {
                // First Ctrl-C stops the turn cleanly; a second one leaves at once.
                match (&session, interrupted) {
                    (Some(session), false) => {
                        interrupted = true;
                        client.send(Call::Cancel { session: session.clone() }).await?;
                        continue;
                    }
                    _ => return Ok(130),
                }
            }
        };
        match frame {
            None => return Err(DaemonError::new("daemon_down", LOST).into()),
            Some(Frame::Event { id: got, event }) if got == id => {
                if let Event::Session { session: s } = &event {
                    session = Some(s.clone());
                }
                if turn.json {
                    out.json_line(&event);
                    continue;
                }
                match event {
                    Event::ApprovalRequested { approval } if interactive => {
                        out.end_line();
                        // A question about a web site can be answered for good; any other
                        // question that always asks is for this once.
                        let choices = if allows_always(&approval) {
                            "[y]es / [s] always / [n]o"
                        } else {
                            "[y]es (once) / [n]o"
                        };
                        eprint!("Allow {}? ({})  {choices}: ", approval.summary, approval.reason);
                        answers.get_or_insert_with(stdin_lines);
                        waiting = Some(approval);
                    }
                    Event::ApprovalRequested { approval } => {
                        out.note(&format!(
                            "Denied {}: approving needs a terminal. Answer from the bar widget, or run omakai in a terminal.",
                            approval.summary
                        ));
                        client.send(Call::Approve { approval_id: approval.id, decision: Decision::Deny }).await?;
                    }
                    Event::ApprovalResolved { approval_id, decision } => {
                        if waiting.as_ref().is_some_and(|a| a.id == approval_id) {
                            waiting = None;
                            eprintln!();
                            out.note(match decision {
                                Decision::Deny => "Denied elsewhere.",
                                _ => "Allowed elsewhere.",
                            });
                        }
                    }
                    Event::SecretRequested { request } if interactive => {
                        out.end_line();
                        handle_secret_request_interactive(client, request, &mut out).await?;
                    }
                    Event::SecretRequested { request } => {
                        out.note(&format!(
                            "Cancelled secret prompt `{}`: entering a secret needs an interactive terminal.",
                            request.name
                        ));
                        client
                            .send(Call::SecretRespond {
                                request_id: request.id,
                                submitted: false,
                                saved: false,
                                entry_name: None,
                                username: None,
                                ephemeral_secret: None,
                            })
                            .await?;
                    }
                    other => out.event(other),
                }
            }
            Some(Frame::Result { id: got, result }) if got == id => {
                if turn.json {
                    out.json_line(&result);
                }
                let Reply::Turn { stopped, text, refused_calls, .. } = result else {
                    return Err(unexpected(&result));
                };
                if turn.json {
                    if stopped != StopReason::Done {
                        return Ok(1);
                    }
                    if unattended_refusal_fails && refused_calls > 0 {
                        let word = if refused_calls == 1 { "call was" } else { "calls were" };
                        eprintln!(
                            "Unattended run failed: {refused_calls} tool {word} refused. Inspect decisions with: omakai audit"
                        );
                        return Ok(EXIT_UNATTENDED_REFUSED);
                    }
                    return Ok(0);
                }
                let code = out.finish(&text, stopped);
                if code == 0 && unattended_refusal_fails && refused_calls > 0 {
                    let word = if refused_calls == 1 { "call was" } else { "calls were" };
                    out.note(&format!(
                        "Unattended run failed: {refused_calls} tool {word} refused. Inspect decisions with: omakai audit"
                    ));
                    return Ok(EXIT_UNATTENDED_REFUSED);
                }
                return Ok(code);
            }
            Some(Frame::Error { id: got, error }) if got == id => {
                out.end_line();
                return Err(DaemonError::from(error).into());
            }
            // Replies to our own Approve and Cancel calls.
            Some(_) => {}
        }
    }
}

async fn next_answer(answers: &mut Option<mpsc::UnboundedReceiver<String>>) -> Option<String> {
    match answers {
        Some(rx) => rx.recv().await,
        None => std::future::pending().await,
    }
}

/// Lines typed on the terminal, read on a plain thread so the process can exit while it waits.
fn stdin_lines() -> mpsc::UnboundedReceiver<String> {
    let (tx, rx) = mpsc::unbounded_channel();
    std::thread::spawn(move || {
        for line in std::io::stdin().lines() {
            let Ok(line) = line else { break };
            if tx.send(line).is_err() {
                break;
            }
        }
    });
    rx
}

async fn handle_secret_request_interactive(client: &mut Client, request: SecretRequest, out: &mut Output) -> Result<()> {
    let mut header = format!("Secure Store — {}", request.prompt);
    if let Some(ref origin) = request.origin {
        header.push_str(&format!(" ({origin})"));
    }
    eprintln!("{header}");
    let prompt = format!("Enter secret for `{}` (hidden; press Enter empty to cancel): ", request.name);
    let secret = tokio::task::spawn_blocking(move || read_hidden_line(&prompt)).await.unwrap_or_default();
    if secret.is_empty() {
        out.note("Cancelled secret prompt.");
        client
            .send(Call::SecretRespond {
                request_id: request.id,
                submitted: false,
                saved: false,
                entry_name: None,
                username: None,
                ephemeral_secret: None,
            })
            .await?;
        return Ok(());
    }
    let kind = match request.kind.as_str() {
        "login" => omakai_vault::VaultKind::Login,
        "api_key" | "api-key" => omakai_vault::VaultKind::ApiKey,
        "totp" => omakai_vault::VaultKind::Totp,
        _ => omakai_vault::VaultKind::Token,
    };
    let entry = omakai_vault::VaultEntry {
        kind,
        origin: request.origin.clone(),
        username: request.username.clone(),
        env_var: request.env_var.clone(),
        description: request.prompt.clone(),
    };
    let vault = omakai_vault::Vault::default_paths();
    match vault.add(&request.name, entry, &secret).await {
        Ok(()) => {
            out.note(&format!("Stored `{}` in the secure vault (hidden from the model).", request.name));
            client
                .send(Call::SecretRespond {
                    request_id: request.id,
                    submitted: true,
                    saved: true,
                    entry_name: Some(request.name),
                    username: request.username,
                    ephemeral_secret: None,
                })
                .await?;
        }
        Err(e) => {
            out.note(&format!("Could not save secret: {e:#}"));
            client
                .send(Call::SecretRespond {
                    request_id: request.id,
                    submitted: false,
                    saved: false,
                    entry_name: None,
                    username: None,
                    ephemeral_secret: None,
                })
                .await?;
        }
    }
    Ok(())
}

fn read_hidden_line(prompt: &str) -> String {
    use std::io::BufRead;
    eprint!("{prompt}");
    let _ = std::io::stderr().flush();
    let _ = std::process::Command::new("stty").arg("-echo").status();
    let mut line = String::new();
    let _ = std::io::stdin().lock().read_line(&mut line);
    let _ = std::process::Command::new("stty").arg("echo").status();
    eprintln!();
    line.trim().to_string()
}

fn allows_always(approval: &Approval) -> bool {
    approval.allows_always()
}

fn parse_answer(line: &str, once_only: bool) -> Option<Decision> {
    match line.trim().to_lowercase().as_str() {
        "y" | "yes" => Some(Decision::Allow),
        "s" | "session" | "a" | "always" if !once_only => Some(Decision::AllowSession),
        // Just pressing Enter is the safe answer.
        "n" | "no" | "" => Some(Decision::Deny),
        _ => None,
    }
}

struct Output {
    /// The answer text on stdout has not ended its line yet.
    mid_line: bool,
    /// Some answer text was streamed.
    printed: bool,
    colour: bool,
}

impl Output {
    fn json_line<T: serde::Serialize>(&self, value: &T) {
        let mut stdout = std::io::stdout().lock();
        // A closed pipe means the reader is gone; nothing useful is left to do with the error.
        let _ = stdout.write_all(encode(value).as_bytes());
        let _ = stdout.flush();
    }

    /// Text for stdout. A closed pipe (`omakai "..." | head`) means the reader is gone, and
    /// the turn goes on without it: `println!` would abort the process instead.
    fn write_out(text: &str) {
        let mut stdout = std::io::stdout().lock();
        let _ = stdout.write_all(text.as_bytes());
        let _ = stdout.flush();
    }

    fn end_line(&mut self) {
        if std::mem::take(&mut self.mid_line) {
            Self::write_out("\n");
        }
    }

    /// A dim one-liner on stderr.
    fn note(&mut self, text: &str) {
        self.end_line();
        if self.colour {
            eprintln!("{DIM}{text}{RESET}");
        } else {
            eprintln!("{text}");
        }
    }

    fn event(&mut self, event: Event) {
        match event {
            Event::TextDelta { text } => {
                let mut stdout = std::io::stdout().lock();
                let _ = stdout.write_all(text.as_bytes());
                let _ = stdout.flush();
                if !text.is_empty() {
                    self.printed = true;
                    self.mid_line = !text.ends_with('\n');
                }
            }
            Event::ToolStarted { tool, summary, agent, .. } => {
                let what = if summary.starts_with(tool.as_str()) { summary } else { format!("{tool} {summary}") };
                let what = format!("{}{}", render::agent_mark(agent), render::one_line(&what));
                // One clipped line: the whole of a long summary belongs in the question.
                self.note(&format!("· {}", render::truncate(&what, NOTE_COLUMNS)));
            }
            Event::ToolFinished { ok: false, preview, agent, .. } => {
                self.note(&format!("  ✗ {}{}", render::agent_mark(agent), render::first_line(&preview)))
            }
            Event::Progress { stage, message } => self.note(&format!("{stage}: {message}")),
            Event::AuthUrl { url } => self.note(&format!("Open to sign in: {url}")),
            Event::ArtifactUpdated { artifact } => {
                self.note(&format!(
                    "◆ artifact {}/{}.{} (v{}) — {}",
                    artifact.space, artifact.name, artifact.format, artifact.version, artifact.path
                ));
            }
            // Calm output: successful tools, reasoning, metrics and status changes stay quiet.
            _ => {}
        }
    }

    fn finish(&mut self, text: &str, stopped: StopReason) -> i32 {
        // A daemon that did not stream still gets its answer shown.
        if !self.printed && !text.is_empty() {
            Self::write_out(&format!("{}\n", text.trim_end()));
        }
        self.end_line();
        match stopped {
            StopReason::Done => 0,
            StopReason::Cancelled => {
                self.note("Stopped.");
                1
            }
            StopReason::StepLimit => {
                self.note("Stopped at the step limit. Continue with: omakai -c \"go on\"");
                1
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn answers() {
        assert_eq!(parse_answer("y\n", false), Some(Decision::Allow));
        assert_eq!(parse_answer(" YES ", false), Some(Decision::Allow));
        assert_eq!(parse_answer("s", false), Some(Decision::AllowSession));
        assert_eq!(parse_answer("a", false), Some(Decision::AllowSession));
        assert_eq!(parse_answer("always", false), Some(Decision::AllowSession));
        assert_eq!(parse_answer("s", true), None);
        assert_eq!(parse_answer("a", true), None);
        assert_eq!(parse_answer("always", true), None);
        assert_eq!(parse_answer("session", true), None);
        assert_eq!(parse_answer("y", true), Some(Decision::Allow));
        assert_eq!(parse_answer("n", false), Some(Decision::Deny));
        assert_eq!(parse_answer("", false), Some(Decision::Deny));
        assert_eq!(parse_answer("maybe", false), None);
    }
}
