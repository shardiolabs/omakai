//! One turn from the command line: `omakai "do x"` for people, `omakai ask --json` for the widget.

use std::io::{IsTerminal, Write};

use anyhow::Result;
use omakai_proto::{Approval, Call, Decision, Event, Frame, PromptParams, Reply, StopReason, encode};
use tokio::sync::mpsc;

use crate::client::{Client, DaemonError, LOST, unexpected};
use crate::render::{self, DIM, RESET};

pub struct Turn {
    pub text: String,
    pub session: Option<String>,
    pub json: bool,
    /// Nobody is there to approve: only what this allows may run.
    pub unattended: Option<omakai_proto::Unattended>,
}

/// Run the turn and return the process exit code.
pub async fn run(client: &mut Client, turn: Turn) -> Result<i32> {
    let cwd = std::env::current_dir().ok().map(|p| p.display().to_string());
    let id = client.send(Call::Prompt(PromptParams { session: turn.session, text: turn.text, cwd, unattended: turn.unattended, asking: None })).await?;
    let mut out = Output { mid_line: false, printed: false, colour: std::io::stderr().is_terminal() };
    let interactive = !turn.json && std::io::stdin().is_terminal() && std::io::stderr().is_terminal();
    let mut answers: Option<mpsc::UnboundedReceiver<String>> = None;
    let mut waiting: Option<Approval> = None;
    let mut session: Option<String> = None;
    let mut interrupted = false;

    loop {
        let frame = tokio::select! {
            frame = client.next_frame() => frame?,
            answer = next_answer(&mut answers), if waiting.is_some() => {
                if let Some(approval) = waiting.take() {
                    match answer {
                        Some(line) => match parse_answer(&line) {
                            Some(decision) => {
                                client.send(Call::Approve { approval_id: approval.id, decision }).await?;
                            }
                            None => {
                                eprint!("Please answer y, s or n: ");
                                waiting = Some(approval);
                            }
                        },
                        None => {
                            // EOF on stdin: deny immediately rather than waiting for daemon timeout.
                            answers = None;
                            eprintln!();
                            client.send(Call::Approve { approval_id: approval.id, decision: Decision::Deny }).await?;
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
                        // Drop any stale keystrokes buffered before this approval appeared.
                        let rx = answers.get_or_insert_with(stdin_lines);
                        while rx.try_recv().is_ok() {}
                        eprint!(
                            "Allow {}? ({})  [y]es / [s]ession / [n]o: ",
                            render::sanitize_terminal(&approval.summary, false),
                            render::sanitize_terminal(&approval.reason, false),
                        );
                        waiting = Some(approval);
                    }
                    Event::ApprovalRequested { approval } => {
                        out.note(&format!(
                            "Denied {}: approving needs a terminal. Answer from the bar widget, or run omakai in a terminal.",
                            render::sanitize_terminal(&approval.summary, false),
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
                    other => out.event(other),
                }
            }
            Some(Frame::Result { id: got, result }) if got == id => {
                if turn.json {
                    out.json_line(&result);
                }
                let Reply::Turn { stopped, text, .. } = result else { return Err(unexpected(&result)) };
                if turn.json {
                    return Ok(if stopped == StopReason::Done { 0 } else { 1 });
                }
                return Ok(out.finish(&text, stopped));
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

fn parse_answer(line: &str) -> Option<Decision> {
    match line.trim().to_lowercase().as_str() {
        "y" | "yes" => Some(Decision::Allow),
        "s" | "session" => Some(Decision::AllowSession),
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

    fn end_line(&mut self) {
        if std::mem::take(&mut self.mid_line) {
            println!();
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
                let clean = render::sanitize_terminal(&text, true);
                let mut stdout = std::io::stdout().lock();
                let _ = stdout.write_all(clean.as_bytes());
                let _ = stdout.flush();
                if !clean.is_empty() {
                    self.printed = true;
                    self.mid_line = !clean.ends_with('\n');
                }
            }
            Event::ToolStarted { tool, summary, .. } => {
                let what = if summary.starts_with(tool.as_str()) { summary } else { format!("{tool} {summary}") };
                self.note(&format!("· {}", render::sanitize_terminal(&what, false)));
            }
            Event::ToolFinished { ok: false, preview, .. } => {
                self.note(&format!("  ✗ {}", render::sanitize_terminal(render::first_line(&preview), false)));
            }
            Event::Progress { stage, message } => {
                self.note(&format!(
                    "{}: {}",
                    render::sanitize_terminal(&stage, false),
                    render::sanitize_terminal(&message, false)
                ));
            }
            Event::AuthUrl { url } => self.note(&format!("Open to sign in: {}", render::sanitize_terminal(&url, false))),
            // Calm output: successful tools, reasoning, metrics and status changes stay quiet.
            _ => {}
        }
    }

    fn finish(&mut self, text: &str, stopped: StopReason) -> i32 {
        // A daemon that did not stream still gets its answer shown.
        if !self.printed && !text.is_empty() {
            println!("{}", render::sanitize_terminal(text.trim_end(), true));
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
        assert_eq!(parse_answer("y\n"), Some(Decision::Allow));
        assert_eq!(parse_answer(" YES "), Some(Decision::Allow));
        assert_eq!(parse_answer("s"), Some(Decision::AllowSession));
        assert_eq!(parse_answer("n"), Some(Decision::Deny));
        assert_eq!(parse_answer(""), Some(Decision::Deny));
        assert_eq!(parse_answer("maybe"), None);
    }
}
