//! Triggers: things Omakai does by itself on a schedule.
//!
//! A trigger is one file, `~/.config/omakai/triggers/<name>.toml`. It holds either a fixed
//! shell `command` (run as it is, without the model) or a `prompt` (asked of Omakai in a
//! new session, where only the commands in `allow` may run: nobody is there to approve).
//! One systemd user timer runs `omakai trigger tick` every few minutes; the tick runs
//! every trigger whose interval has passed. Each run is logged and raises a notification.

use anyhow::{Context, Result, anyhow, bail};
use omakai_proto::paths;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::time::Duration;

pub const TIMER: &str = "omakai-triggers.timer";
const SERVICE: &str = "omakai-triggers.service";
/// How often the timer looks for due triggers.
const TICK_SECS: u64 = 600;
/// Output kept per run, in bytes: enough to see what happened.
const OUTPUT_LIMIT: usize = 16_000;
/// Maximum characters sent in one proactive channel notification.
const CHANNEL_MESSAGE_LIMIT: usize = 3600;

/// When a trigger delivers its result to its configured channel.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum NotifyOn {
    #[default]
    Always,
    Failure,
}

impl NotifyOn {
    pub fn is_default(&self) -> bool {
        matches!(self, Self::Always)
    }

    pub fn should_notify(&self, ok: bool) -> bool {
        match self {
            Self::Always => true,
            Self::Failure => !ok,
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Always => "always",
            Self::Failure => "failure",
        }
    }
}

impl std::fmt::Display for NotifyOn {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Trigger {
    /// The file name without `.toml`.
    #[serde(skip)]
    pub name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
    /// How often: a number and `m`, `h`, `d` or `w`, like `3d`.
    pub every: String,
    /// A shell command, run with `bash -lc`. Exactly one of `command` and `prompt` is set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    /// A request for Omakai, run in a new session without anyone to approve.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt: Option<String>,
    /// With `prompt`: the commands that may run, `*` standing for anything (`gio trash *`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allow: Vec<String>,
    /// With `prompt`: bind the session to a local Space (its instructions and artifacts).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub space: Option<String>,
    /// Optional channel name (such as `telegram` or `whatsapp`) to send the result to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channel: Option<String>,
    /// When to send to `channel`: `always` (default) or `failure`.
    #[serde(default, skip_serializing_if = "NotifyOn::is_default")]
    pub notify_on: NotifyOn,
    #[serde(default = "yes")]
    pub enabled: bool,
    #[serde(default = "default_timeout")]
    pub timeout_secs: u64,
}

fn yes() -> bool {
    true
}
fn default_timeout() -> u64 {
    600
}

/// What is remembered about a trigger's runs.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct RunState {
    /// Unix seconds of the last run, or of the trigger's creation when it has not run.
    pub last_run: u64,
    pub runs: u64,
    pub ok: bool,
    pub summary: String,
}

pub fn now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// `3d` -> seconds. At least one minute.
pub fn parse_every(text: &str) -> Result<u64> {
    let text = text.trim();
    let bad = || anyhow!("`{text}` is not an interval. Write a number and m, h, d or w: 30m, 12h, 3d, 1w.");
    let unit = text.chars().last().ok_or_else(bad)?;
    let amount: u64 = text[..text.len() - unit.len_utf8()].trim().parse().map_err(|_| bad())?;
    let seconds = match unit {
        'm' => 60,
        'h' => 3600,
        'd' => 86_400,
        'w' => 604_800,
        _ => return Err(bad()),
    };
    if amount == 0 {
        return Err(bad());
    }
    amount.checked_mul(seconds).ok_or_else(bad)
}

pub fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 48
        && name.split('-').all(|word| !word.is_empty() && word.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit()))
}

impl Trigger {
    /// Everything that must hold before a trigger is saved or run.
    pub fn check(&self) -> Result<()> {
        if !valid_name(&self.name) {
            bail!("`{}` cannot be a trigger name: use lowercase words joined by hyphens, like clean-downloads.", self.name);
        }
        if parse_every(&self.every)? < TICK_SECS {
            bail!("`{}` is too often: triggers are looked at every 10 minutes. Use 10m or more.", self.every);
        }
        match (&self.command, &self.prompt) {
            (Some(c), None) if !c.trim().is_empty() => {}
            (None, Some(p)) if !p.trim().is_empty() => {}
            _ => bail!("A trigger needs exactly one of a command (--command) and a request for Omakai (--prompt)."),
        }
        if self.command.is_some() && !self.allow.is_empty() {
            bail!("--allow only goes with --prompt: a command trigger runs its one command.");
        }
        if let Some(space) = &self.space {
            if self.command.is_some() {
                bail!("--space only goes with --prompt: a command trigger does not run Omakai.");
            }
            omakai_spaces::check_slug(space)?;
        }
        if let Some(channel) = &self.channel {
            omakai_channels::store::check_name(channel)?;
        } else if self.notify_on != NotifyOn::Always {
            bail!("--notify-on only goes with --channel.");
        }
        Ok(())
    }

    pub fn interval(&self) -> u64 {
        parse_every(&self.every).unwrap_or(u64::MAX)
    }

    pub fn due(&self, state: &RunState, now: u64) -> bool {
        // A minute of slack: the timer does not fire on the exact second, and without it a
        // trigger would slip one whole check later every time.
        self.enabled && now.saturating_sub(state.last_run) + 60 >= self.interval()
    }

    pub fn next_run(&self, state: &RunState) -> u64 {
        state.last_run.saturating_add(self.interval())
    }

    /// What it does, on one line.
    pub fn action(&self) -> String {
        match (&self.command, &self.prompt) {
            (Some(command), _) => format!("runs: {command}"),
            (_, Some(prompt)) => format!("asks Omakai: {prompt}"),
            _ => String::new(),
        }
    }
}

pub fn dir() -> PathBuf {
    paths::config_dir().join("triggers")
}
fn state_dir() -> PathBuf {
    paths::state_dir().join("triggers")
}
fn file(name: &str) -> PathBuf {
    dir().join(format!("{name}.toml"))
}
pub fn log_file(name: &str) -> PathBuf {
    state_dir().join(format!("{name}.log"))
}

pub fn load(name: &str) -> Result<Trigger> {
    if !valid_name(name) {
        bail!("`{name}` cannot be a trigger name: use lowercase words joined by hyphens, like clean-downloads.");
    }
    let path = file(name);
    let text = std::fs::read_to_string(&path).map_err(|_| anyhow!("There is no trigger named `{name}`. See: omakai trigger list"))?;
    let mut trigger: Trigger = toml::from_str(&text).with_context(|| format!("{} is not a valid trigger file", path.display()))?;
    trigger.name = name.to_string();
    trigger.check()?;
    Ok(trigger)
}

/// Every trigger, by name. A file that cannot be read is reported and skipped.
pub fn load_all() -> Vec<Trigger> {
    let Ok(entries) = std::fs::read_dir(dir()) else { return vec![] };
    let mut names: Vec<String> =
        entries.flatten().filter_map(|e| e.file_name().to_str()?.strip_suffix(".toml").map(str::to_string)).collect();
    names.sort();
    names
        .into_iter()
        .filter_map(|name| match load(&name) {
            Ok(trigger) => Some(trigger),
            Err(e) => {
                eprintln!("omakai: skipping trigger {name}: {e:#}");
                None
            }
        })
        .collect()
}

pub fn save(trigger: &Trigger) -> Result<()> {
    trigger.check()?;
    std::fs::create_dir_all(dir())?;
    let text = toml::to_string_pretty(trigger).context("cannot write the trigger as TOML")?;
    std::fs::write(file(&trigger.name), text)?;
    Ok(())
}

pub fn exists(name: &str) -> bool {
    file(name).exists()
}

/// A trigger whose file was broken by hand can still be removed.
pub fn remove(name: &str) -> Result<()> {
    if !valid_name(name) || !exists(name) {
        bail!("There is no trigger named `{name}`. See: omakai trigger list");
    }
    std::fs::remove_file(file(name))?;
    let _ = std::fs::remove_file(state_dir().join(format!("{name}.json")));
    Ok(())
}

pub fn state(name: &str) -> RunState {
    if !valid_name(name) {
        return RunState::default();
    }
    std::fs::read_to_string(state_dir().join(format!("{name}.json"))).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default()
}

pub fn set_state(name: &str, state: &RunState) -> Result<()> {
    if !valid_name(name) {
        bail!("`{name}` cannot be a trigger name.");
    }
    use std::io::Write;
    static TMP_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let dir = state_dir();
    std::fs::create_dir_all(&dir)?;
    let path = dir.join(format!("{name}.json"));
    let n = TMP_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp = dir.join(format!(".{name}.{}.{n}.tmp", std::process::id()));
    let mut f = std::fs::OpenOptions::new().write(true).create_new(true).open(&tmp)?;
    let json = serde_json::to_string(state)?;
    if let Err(e) = f.write_all(json.as_bytes()).and_then(|()| f.sync_all()) {
        drop(f);
        let _ = std::fs::remove_file(&tmp);
        return Err(e.into());
    }
    drop(f);
    if let Err(e) = std::fs::rename(&tmp, &path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e.into());
    }
    Ok(())
}

/// The outcome of one run: whether it worked, one line for people, everything it printed,
/// and the clean reply text for channel delivery.
pub struct Outcome {
    pub ok: bool,
    pub summary: String,
    pub output: String,
    pub message: String,
}

/// Build the message sent to a configured channel for one trigger run.
pub fn format_channel_message(trigger: &Trigger, outcome: &Outcome) -> String {
    let header = if outcome.ok {
        format!("**{}**", trigger.name)
    } else {
        format!("**{} failed**", trigger.name)
    };
    let raw = if outcome.ok {
        let m = outcome.message.trim();
        if m.is_empty() { outcome.summary.trim() } else { m }
    } else {
        let m = outcome.summary.trim();
        if m.is_empty() { "failed" } else { m }
    };
    if raw.chars().count() <= CHANNEL_MESSAGE_LIMIT {
        format!("{header}\n\n{raw}")
    } else {
        let cut: String = raw.chars().take(CHANNEL_MESSAGE_LIMIT).collect();
        format!("{header}\n\n{cut}\n\n(trimmed — see `omakai trigger log {}`)", trigger.name)
    }
}

/// The last line that says something, cut to fit a notification.
pub fn summarise(ok: bool, output: &str) -> String {
    let last = output.lines().rev().map(str::trim).find(|l| !l.is_empty()).unwrap_or(if ok { "done" } else { "failed" });
    let mut line: String = last.chars().take(200).collect();
    if !ok && !line.to_lowercase().contains("fail") {
        line = format!("failed: {line}");
    }
    line
}

pub async fn run_command(command: &str, timeout: Duration) -> Outcome {
    let child = tokio::process::Command::new("bash")
        .args(["-lc", command])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .output();
    let (ok, mut output) = match tokio::time::timeout(timeout, child).await {
        Err(_) => (false, format!("stopped: it ran longer than {} s", timeout.as_secs())),
        Ok(Err(e)) => (false, format!("could not start bash: {e}")),
        Ok(Ok(out)) => {
            let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
            text.push_str(&String::from_utf8_lossy(&out.stderr));
            if !out.status.success() && text.trim().is_empty() {
                text = format!("failed with {}", out.status);
            }
            (out.status.success(), text)
        }
    };
    if output.len() > OUTPUT_LIMIT {
        let mut cut = OUTPUT_LIMIT;
        while !output.is_char_boundary(cut) {
            cut -= 1;
        }
        output.truncate(cut);
        output.push_str("\n[output cut]");
    }
    let summary = summarise(ok, &output);
    let message = output.trim().to_string();
    Outcome { ok, summary, output, message }
}

/// Record a run: its state, a log entry, and a desktop notification when there is a desktop.
pub async fn record(trigger: &Trigger, outcome: &Outcome, started: u64) -> Result<()> {
    let before = state(&trigger.name);
    set_state(&trigger.name, &RunState { last_run: started, runs: before.runs + 1, ok: outcome.ok, summary: outcome.summary.clone() })?;
    let stamp = tokio::process::Command::new("date").arg("+%F %T").output().await.ok().map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string());
    let entry = format!(
        "== {} {}\n{}\n{}\n\n",
        stamp.unwrap_or_else(|| started.to_string()),
        if outcome.ok { "ok" } else { "FAILED" },
        trigger.action(),
        outcome.output.trim_end()
    );
    use std::io::Write;
    std::fs::OpenOptions::new().create(true).append(true).open(log_file(&trigger.name))?.write_all(entry.as_bytes())?;
    let title = format!("Omakai: {}{}", trigger.name, if outcome.ok { "" } else { " failed" });
    let _ = tokio::process::Command::new("notify-send")
        .args([
            "--app-name=Omakai",
            if outcome.ok { "--urgency=low" } else { "--urgency=normal" },
            "--",
            &title,
            &outcome.summary,
        ])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .await;
    if let Some(channel) = &trigger.channel
        && trigger.notify_on.should_notify(outcome.ok)
    {
        let body = format_channel_message(trigger, outcome);
        if let Err(e) = omakai_channels::send_to(channel, &body).await {
            // The run itself is already recorded: a chat that cannot be reached does not fail it.
            let line = format!("delivery to channel `{channel}` failed: {e:#}");
            let _ = std::fs::OpenOptions::new().create(true).append(true).open(log_file(&trigger.name)).and_then(|mut f| writeln!(f, "{line}\n"));
            eprintln!("omakai: trigger `{}`: {line}", trigger.name);
        }
    }
    Ok(())
}

fn quote_systemd_arg(path: &str) -> Result<String> {
    if path.contains(['\n', '\r']) {
        bail!("cannot write a systemd unit for a binary path containing a newline: {path:?}");
    }
    let mut out = String::with_capacity(path.len() + 2);
    out.push('"');
    for c in path.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '%' => out.push_str("%%"),
            other => out.push(other),
        }
    }
    out.push('"');
    Ok(out)
}

fn unit_dir() -> Option<PathBuf> {
    std::env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
        .map(|c| c.join("systemd/user"))
}

async fn systemctl(args: &[&str]) -> bool {
    tokio::process::Command::new("systemctl")
        .arg("--user")
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .await
        .is_ok_and(|s| s.success())
}

/// Install and start the one timer every trigger depends on. `Err` says what to do by hand.
pub async fn ensure_timer() -> Result<()> {
    if std::env::var_os("OMAKAI_NO_TIMER").is_some() {
        return Ok(());
    }
    let dir = unit_dir().ok_or_else(|| anyhow!("HOME is not set"))?;
    let exe = std::env::current_exe().context("cannot tell where the omakai command is")?;
    let exe_quoted = quote_systemd_arg(&exe.to_string_lossy())?;
    let service = format!("[Unit]\nDescription=Omakai triggers: run what is due\n\n[Service]\nType=oneshot\nExecStart={exe_quoted} trigger tick\n");
    let timer = "[Unit]\nDescription=Omakai triggers: look for due ones every few minutes\n\n[Timer]\nOnCalendar=*:0/10\nPersistent=true\nRandomizedDelaySec=30\n\n[Install]\nWantedBy=timers.target\n";
    std::fs::create_dir_all(&dir)?;
    let mut changed = false;
    for (name, text) in [(SERVICE, service.as_str()), (TIMER, timer)] {
        let path = dir.join(name);
        if std::fs::read_to_string(&path).ok().as_deref() != Some(text) {
            std::fs::write(&path, text)?;
            changed = true;
        }
    }
    if changed {
        systemctl(&["daemon-reload"]).await;
    }
    if !systemctl(&["enable", "--now", TIMER]).await {
        bail!("The trigger is saved, but the timer could not be started (is systemd running for your user?). Until it is, run due triggers by hand with: omakai trigger tick");
    }
    Ok(())
}

/// Stop the timer when no trigger is left.
pub async fn retire_timer_if_unused() {
    if std::env::var_os("OMAKAI_NO_TIMER").is_none() && load_all().is_empty() {
        systemctl(&["disable", "--now", TIMER]).await;
    }
}

/// `3d 4h`, `25m`, `now`.
pub fn span(seconds: u64) -> String {
    let (d, h, m) = (seconds / 86_400, seconds % 86_400 / 3600, seconds % 3600 / 60);
    match (d, h, m) {
        (0, 0, 0) => "now".into(),
        (0, 0, m) => format!("{m}m"),
        (0, h, m) => format!("{h}h {m}m"),
        (d, h, _) => format!("{d}d {h}h"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn trigger() -> Trigger {
        Trigger {
            name: "clean-downloads".into(),
            description: String::new(),
            every: "3d".into(),
            command: Some("true".into()),
            prompt: None,
            allow: vec![],
            space: None,
            channel: None,
            notify_on: NotifyOn::Always,
            enabled: true,
            timeout_secs: 600,
        }
    }

    #[test]
    fn intervals_parse_and_reject_nonsense() {
        assert_eq!(parse_every("30m").unwrap(), 1800);
        assert_eq!(parse_every(" 12h ").unwrap(), 43_200);
        assert_eq!(parse_every("3d").unwrap(), 259_200);
        assert_eq!(parse_every("1w").unwrap(), 604_800);
        for bad in ["", "d", "0d", "3", "3 days", "-1d", "1.5h", "999999999999999999w"] {
            assert!(parse_every(bad).is_err(), "{bad}");
        }
        assert_eq!(quote_systemd_arg(r#"/tmp/my "dir"%1\bin/omakai"#).unwrap(), r#""/tmp/my \"dir\"%%1\\bin/omakai""#);
        assert!(quote_systemd_arg("/tmp/bad\nbin/omakai").is_err());
        assert!(set_state("../escape", &RunState::default()).is_err());
    }

    #[test]
    fn a_trigger_is_due_once_its_interval_has_passed_and_only_while_enabled() {
        let t = trigger();
        let state = RunState { last_run: 1_000_000, ..RunState::default() };
        assert!(!t.due(&state, 1_000_000 + 259_200 - 61));
        assert!(t.due(&state, 1_000_000 + 259_200 - 60));
        assert!(t.due(&state, 1_000_000 + 259_200));
        assert_eq!(t.next_run(&state), 1_259_200);
        assert!(!Trigger { enabled: false, ..t }.due(&state, 9_999_999));
    }

    #[test]
    fn a_trigger_has_exactly_one_thing_to_do() {
        assert!(trigger().check().is_ok());
        assert!(Trigger { command: None, ..trigger() }.check().is_err());
        assert!(Trigger { prompt: Some("tidy up".into()), ..trigger() }.check().is_err());
        assert!(Trigger { command: None, prompt: Some("tidy up".into()), allow: vec!["gio trash *".into()], ..trigger() }.check().is_ok());
        assert!(Trigger { allow: vec!["ls".into()], ..trigger() }.check().is_err());
        assert!(Trigger { name: "Clean Downloads".into(), ..trigger() }.check().is_err());
        assert!(Trigger { every: "soon".into(), ..trigger() }.check().is_err());
        assert!(Trigger { every: "5m".into(), ..trigger() }.check().is_err());
        assert!(Trigger { every: "10m".into(), ..trigger() }.check().is_ok());
        // --space only goes with --prompt, and must be a valid slug.
        assert!(Trigger { space: Some("briefing".into()), ..trigger() }.check().is_err());
        assert!(Trigger { command: None, prompt: Some("summarize".into()), space: Some("briefing".into()), ..trigger() }.check().is_ok());
        assert!(Trigger { command: None, prompt: Some("summarize".into()), space: Some("../bad".into()), ..trigger() }.check().is_err());
        // --channel validates name; --notify-on failure requires --channel.
        assert!(Trigger { channel: Some("telegram".into()), notify_on: NotifyOn::Failure, ..trigger() }.check().is_ok());
        assert!(Trigger { channel: Some("Bad_Channel".into()), ..trigger() }.check().is_err());
        assert!(Trigger { notify_on: NotifyOn::Failure, ..trigger() }.check().is_err());
    }

    #[test]
    fn channel_delivery_respects_notify_on_and_formats_cleanly() {
        assert!(NotifyOn::Always.should_notify(true));
        assert!(NotifyOn::Always.should_notify(false));
        assert!(!NotifyOn::Failure.should_notify(true));
        assert!(NotifyOn::Failure.should_notify(false));

        let t = Trigger { name: "morning-brief".into(), channel: Some("telegram".into()), ..trigger() };
        let ok = Outcome { ok: true, summary: "All green".into(), output: "· shell: df -h\nAll green".into(), message: "Disk 42% used.\nAll green.".into() };
        assert_eq!(format_channel_message(&t, &ok), "**morning-brief**\n\nDisk 42% used.\nAll green.");
        let fail = Outcome { ok: false, summary: "failed: disk full".into(), output: "disk full".into(), message: "disk full".into() };
        assert_eq!(format_channel_message(&t, &fail), "**morning-brief failed**\n\nfailed: disk full");
    }

    #[test]
    fn the_file_round_trips_without_the_name() {
        let t = Trigger { description: "tidy".into(), ..trigger() };
        let text = toml::to_string_pretty(&t).unwrap();
        assert!(!text.contains("name"), "{text}");
        let mut back: Trigger = toml::from_str(&text).unwrap();
        back.name = t.name.clone();
        assert_eq!(back, t);
        assert!(toml::from_str::<Trigger>("every = \"1d\"\ncommand = \"true\"\nsurprise = 1\n").is_err());
    }

    #[test]
    fn the_summary_is_the_last_line_that_says_something() {
        assert_eq!(summarise(true, "a\nmoved 3 files to the trash\n\n"), "moved 3 files to the trash");
        assert_eq!(summarise(true, ""), "done");
        assert_eq!(summarise(false, "no such folder"), "failed: no such folder");
        assert_eq!(summarise(false, ""), "failed");
    }

    #[tokio::test]
    async fn a_command_runs_and_reports_failure_and_timeouts() {
        let ok = run_command("echo one; echo two", Duration::from_secs(10)).await;
        assert!(ok.ok);
        assert_eq!(ok.summary, "two");
        let failed = run_command("echo nope >&2; exit 3", Duration::from_secs(10)).await;
        assert!(!failed.ok);
        assert_eq!(failed.summary, "failed: nope");
        let slow = run_command("sleep 5", Duration::from_millis(200)).await;
        assert!(!slow.ok);
        assert!(slow.summary.contains("ran longer"), "{}", slow.summary);
    }

    #[test]
    fn spans_read_like_a_person_says_them() {
        assert_eq!(span(0), "now");
        assert_eq!(span(1500), "25m");
        assert_eq!(span(3 * 3600 + 120), "3h 2m");
        assert_eq!(span(3 * 86_400 + 4 * 3600 + 59), "3d 4h");
    }
}
