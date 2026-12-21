//! The desktop around the tools: live context for the prompt, approval notifications,
//! and a terminal window the user can watch.

use crate::run::{self, Env};
use anyhow::{Result, bail};
use omakai_proto::{Approval, Decision};
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio_util::sync::CancellationToken;

const QUERY_TIMEOUT: Duration = Duration::from_secs(2);

async fn query(env: &Env, program: &str, args: &[&str]) -> Option<String> {
    let binary = env.find(program)?;
    let mut cmd = env.command(&binary);
    cmd.args(args);
    let finished = run::run_stdout(cmd, QUERY_TIMEOUT, 16_000, &CancellationToken::new()).await;
    finished.success().then(|| finished.output.trim().to_string()).filter(|s| !s.is_empty())
}

/// One line of untrusted text (a window title can say anything): no line breaks, bounded.
fn one_line(text: &str, max_chars: usize) -> String {
    let flat: String = text.chars().map(|c| if c.is_control() { ' ' } else { c }).collect();
    let flat = flat.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() > max_chars {
        let cut: String = flat.chars().take(max_chars).collect();
        format!("{cut}…")
    } else {
        flat
    }
}

/// `2026-12-04 13:05 UTC` from the system clock, for machines without `date`.
fn utc_now() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let (days, rem) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    // Civil date from a day count (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02} {:02}:{:02} UTC", rem / 3600, rem % 3600 / 60)
}

pub(crate) async fn desktop_context_in(env: &Env) -> String {
    let date = async {
        match query(env, "date", &["+%A %Y-%m-%d %H:%M %Z"]).await {
            Some(local) => one_line(&local, 60),
            None => utc_now(),
        }
    };
    let window = async {
        // Without an instance hyprctl would only print "Couldn't connect".
        env.hyprland_signature()?;
        let json = query(env, "hyprctl", &["-j", "activewindow"]).await?;
        serde_json::from_str::<serde_json::Value>(&json).ok()
    };
    let theme = async {
        let name = query(env, "omarchy-theme-current", &[]).await?;
        (name != "Unknown").then(|| one_line(&name, 60))
    };
    let (date, window, theme) = tokio::join!(date, window, theme);

    // Steadiest first, and the clock on a line of its own at the very end: the agent
    // sends that line after the user's words, so everything before them can be read by
    // the model ahead of time and stays valid when the minute changes.
    let mut lines = Vec::new();
    if let Some(theme) = theme {
        lines.push(format!("Theme: {theme}"));
    }
    if let Some(window) = window {
        let workspace = window.get("workspace");
        let name = workspace.and_then(|w| w.get("name")).and_then(|v| v.as_str()).map(|n| one_line(n, 40));
        let id = workspace.and_then(|w| w.get("id")).and_then(|v| v.as_i64()).map(|id| id.to_string());
        if let Some(workspace) = name.filter(|n| !n.is_empty()).or(id) {
            lines.push(format!("Workspace: {workspace}"));
        }
        let class = window.get("class").and_then(|v| v.as_str()).unwrap_or("");
        let title = window.get("title").and_then(|v| v.as_str()).unwrap_or("");
        if !class.is_empty() || !title.is_empty() {
            lines.push(format!("Active window: {} — {}", one_line(class, 60), one_line(title, 100)));
        }
    }
    // "Friday 2026-12-04 14:03 CET": the last two words are the time.
    let words: Vec<&str> = date.split_whitespace().collect();
    if words.len() >= 4 {
        let (day, time) = words.split_at(words.len() - 2);
        lines.push(format!("Date: {}", day.join(" ")));
        lines.push(format!("Time: {}", time.join(" ")));
    } else {
        lines.push(format!("Date: {date}"));
    }
    lines.join("\n")
}

/// Removes the answer file and the toast when the wait ends, however it ends (the
/// daemon drops this future when another client answers first).
struct Cleanup {
    answer: PathBuf,
    dismiss: Option<(PathBuf, String)>,
    env: Env,
}

impl Drop for Cleanup {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.answer);
        if let Some((binary, headline)) = self.dismiss.take() {
            let mut cmd = self.env.command(&binary).into_std();
            cmd.arg(headline)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null());
            // Best effort: the toast is transient and disappears with the shell anyway.
            if let Ok(mut child) = cmd.spawn() {
                std::thread::spawn(move || {
                    let _ = child.wait();
                });
            }
        }
    }
}

/// How long an unanswered toast is watched. The daemon applies its own, shorter
/// approval timeout by dropping the future.
const NOTIFY_WAIT: Duration = Duration::from_secs(600);

pub(crate) async fn notify_approval_in(
    env: &Env,
    runtime_dir: &Path,
    approval: &Approval,
    wait: Duration,
) -> Option<Decision> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};

    let send = env.find("omarchy-notification-send")?;
    let dir = runtime_dir.join("approvals");
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(&dir).ok()?;
    let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
    let cleaned: String = approval.id.chars().filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_').collect();
    if cleaned.is_empty() {
        return None;
    }
    let tag = short_hash(&approval.id);
    // Keep a deterministic hash suffix so approvals in the same session never collide on
    // file path or notification headline, even when the session id is long.
    let safe_id = if cleaned.len() > 54 { format!("{}-{tag}", &cleaned[..54]) } else { cleaned.clone() };
    let answer = dir.join(&safe_id);
    let _ = tokio::fs::remove_file(&answer).await;

    let short_id = if cleaned.len() <= 8 { cleaned } else { tag };
    // A toast cuts long text, so it must not offer to allow what it may not show in full.
    // An approval that always asks is only announced here: it can be refused from the
    // toast, and is allowed where the whole command is shown.
    let announce_only = approval.always_ask;
    // Only claim "This one always asks." when `always_ask` is set and Always is not offered
    // (site-scoped, computer__*, and non-once_only approvals still offer Always in the chat/bar popup).
    let offers_always = approval.allows_always() || approval.site.is_some() || approval.tool.starts_with("computer__");
    let (headline, body) = if announce_only {
        let body = if offers_always {
            "Answer it in the chat or the bar popup, where the whole command is shown.".to_string()
        } else {
            "This one always asks. Answer it in the chat or the bar popup, where the whole command is shown.".to_string()
        };
        (
            format!("Omakai: approval waiting for {} ({short_id})", one_line(&approval.tool, 40)),
            body,
        )
    } else {
        let mut body = one_line(&approval.summary, 300);
        if !approval.reason.is_empty() {
            body.push('\n');
            body.push_str(&one_line(&approval.reason, 200));
        }
        (format!("Omakai: allow {}? ({short_id})", one_line(&approval.tool, 40)), body)
    };
    let cleanup = Cleanup {
        answer: answer.clone(),
        dismiss: env.find("omarchy-notification-dismiss").map(|binary| (binary, headline.clone())),
        env: env.clone(),
    };

    // Each button writes its word into the answer file. The words are literals and the
    // path is passed as an argument, so nothing from the approval reaches a shell.
    const WRITE: &str = r#"printf %s "$1" > "$2""#;
    let mut cmd = env.command(&send);
    // critical: stays until answered. transient: not restored after a shell restart.
    cmd.args(["-u", "critical", "--transient"]).arg(&headline).arg(&body);
    let buttons: &[(&str, &str)] = if announce_only {
        &[("Deny", "deny")]
    } else {
        &[("Allow", "allow"), ("Allow for session", "allow_session"), ("Deny", "deny")]
    };
    for (label, word) in buttons {
        cmd.args(["--action", label, "sh", "-c", WRITE, "omakai-approval", word]).arg(&answer);
    }
    let sent = run::run(cmd, Duration::from_secs(5), 2000, &CancellationToken::new()).await;
    if !sent.success() {
        tracing::debug!(output = %sent.output, "approval notification could not be sent");
        // Nothing to dismiss.
        let mut cleanup = cleanup;
        cleanup.dismiss = None;
        return None;
    }

    let deadline = tokio::time::Instant::now() + wait;
    let decision = loop {
        if let Ok(text) = tokio::fs::read_to_string(&answer).await {
            match text.trim() {
                "allow" if !announce_only => break Some(Decision::Allow),
                "allow_session" if !announce_only => break Some(Decision::AllowSession),
                "deny" => break Some(Decision::Deny),
                _ => {}
            }
        }
        if tokio::time::Instant::now() >= deadline {
            break None;
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
    };
    let mut cleanup = cleanup;
    if decision.is_some() {
        // The click already closed the toast.
        cleanup.dismiss = None;
    }
    decision
}

pub(crate) async fn notify_approval_default(approval: &Approval) -> Option<Decision> {
    notify_approval_in(&Env::default(), &omakai_proto::paths::runtime_dir(), approval, NOTIFY_WAIT).await
}

/// Deterministic 8-hex-digit tag (FNV-1a 32-bit) for distinguishing approvals in a session.
fn short_hash(text: &str) -> String {
    let mut hash: u32 = 0x811c_9dc5;
    for byte in text.as_bytes() {
        hash ^= u32::from(*byte);
        hash = hash.wrapping_mul(0x0100_0193);
    }
    format!("{hash:08x}")
}

pub(crate) async fn open_work_window_in(env: &Env, task: &str, command: &str) -> Result<()> {
    let slug: String = task
        .to_ascii_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect::<String>()
        .split('-')
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("-");
    if slug.is_empty() {
        bail!("cannot open a work window: the task name {task:?} has no letters or digits");
    }
    if command.trim().is_empty() {
        bail!("cannot open a work window: the command is empty");
    }
    let Some(launcher) = env.find("omarchy-launch-tui") else {
        bail!("cannot open a work window: omarchy-launch-tui was not found. This needs an Omarchy desktop");
    };
    let mut cmd = env.command(&launcher);
    cmd.arg(format!("--app-id=org.omakai.{slug}")).args(["bash", "-lc", command]);
    // The launcher may stay alive as long as the terminal does. Only an early exit with
    // an error means the window did not open.
    let finished = run::launch(cmd, env.launch_grace(), 2000).await;
    match finished.outcome {
        run::Outcome::Launched | run::Outcome::Exited(0) => Ok(()),
        run::Outcome::Exited(code) => bail!(
            "the work window did not open: omarchy-launch-tui failed with exit code {code}. {}",
            one_line(&finished.output, 300)
        ),
        run::Outcome::NotStarted(why) => bail!("the work window did not open: {why}"),
        other => bail!("the work window did not open: omarchy-launch-tui ended unexpectedly ({other:?})"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_line_flattens_and_bounds() {
        assert_eq!(one_line("a\nb\t c\u{7}", 20), "a b c");
        assert_eq!(one_line("abcdef", 3), "abc…");
    }

    #[test]
    fn utc_now_has_the_expected_shape() {
        let now = utc_now();
        assert_eq!(now.len(), "2026-12-04 13:05 UTC".len(), "{now}");
        assert!(now.starts_with("20") && now.ends_with(" UTC"));
    }
}
