//! Triggers: things Omakai does by itself on a schedule or when a watched path changes.
//!
//! A trigger is one file, `~/.config/omakai/triggers/<name>.toml`.
//!
//! When it fires:
//! - `every`: fixed interval (`30m`, `12h`, `3d`, `1w`).
//! - `at` (+ optional `days`): local wall-clock time (`07:00`, `17:00`, `daily`, `weekdays`, `mon,wed,fri`).
//! - `once` + `once_at`: fires once at a target time (from `--at 07:00 --once` or `--in 45m`), then disables itself.
//! - `watch`: a file or directory path; fires only when its content fingerprint changes since the last check
//!   (and keeps a private `.prev` copy of small regular files so a prompt can diff what changed).
//!
//! What it does:
//! - `command`: one fixed shell command (`bash -lc`), without the model.
//! - `prompt`: a request to Omakai in a new unattended session (only `allow` patterns may change anything).
//! - `remind`: a plain reminder notification, without a shell or the model.
//!
//! One systemd user timer runs `omakai trigger tick` every minute; the tick runs every
//! trigger that is due. Each run is logged and raises a desktop notification.

use anyhow::{Context, Result, anyhow, bail};
use chrono::{Datelike, Local, NaiveDate, NaiveDateTime, NaiveTime, TimeZone, Timelike, Weekday};
use omakai_proto::paths;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};

pub const TIMER: &str = "omakai-triggers.timer";
const SERVICE: &str = "omakai-triggers.service";
/// How often the systemd timer looks for due triggers (1 minute so wall-clock and watch triggers fire promptly).
const TICK_SECS: u64 = 60;
/// Output kept per run, in bytes: enough to see what happened.
const OUTPUT_LIMIT: usize = 16_000;
/// Maximum file size hashed completely for `--watch` triggers. Larger files hash metadata + head/tail.
const WATCH_FULL_HASH_LIMIT: u64 = 64 * 1024 * 1024;
/// Maximum regular-file size snapshotted to `<name>.prev` so a prompt can diff newly added rows/lines.
const WATCH_SNAPSHOT_LIMIT: u64 = 4 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Trigger {
    /// The file name without `.toml`.
    #[serde(skip)]
    pub name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
    /// Fixed interval: a number and `m`, `h`, `d` or `w`, like `3d`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub every: Option<String>,
    /// Local wall-clock time (`HH:MM`, 24-hour), like `07:00` or `17:00`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at: Option<String>,
    /// Days of week for `at`: `daily` (default), `weekdays`, `weekends`, or comma-separated days (`mon,wed,fri`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub days: Option<String>,
    /// When true, the trigger disables itself automatically after firing once.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub once: bool,
    /// Target Unix seconds for a one-shot trigger (`--at HH:MM --once` or `--in <duration>`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub once_at: Option<u64>,
    /// File or directory to watch for content changes (`~/` allowed).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub watch: Option<String>,
    /// Optional shell pre-check run before execution (`bash -lc`). Exit 0 proceeds; non-zero skips cleanly without waking the model or notifying.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub when: Option<String>,
    /// Optional semantic condition for `--prompt` triggers: if unmet, Omakai replies `NONE` and no notification is raised.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub condition: Option<String>,
    /// Minimum time between actual (non-skipped) fires, e.g. `15m` or `1h`, so a `1m` threshold check does not spam.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cooldown: Option<String>,
    /// A shell command, run with `bash -lc`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    /// A request for Omakai, run in a new session without anyone to approve.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt: Option<String>,
    /// A plain reminder notification (no shell, no model).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remind: Option<String>,
    /// With `prompt`: the commands that may run, `*` standing for anything (`gio trash *`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allow: Vec<String>,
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
    /// Unix seconds of the last non-skipped fire (used to enforce `--cooldown`).
    #[serde(default)]
    pub last_fired: u64,
    pub runs: u64,
    pub ok: bool,
    pub summary: String,
    /// Last observed cheap file metadata (`size:mtime_sec:mtime_nsec`) for `--watch`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub watch_meta: Option<String>,
    /// Last observed SHA-256 content fingerprint for `--watch`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub watch_hash: Option<String>,
}

/// Seven-bit weekday mask (bit 0 = Monday .. bit 6 = Sunday).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DayMask(u8);

impl DayMask {
    pub const ALL: Self = Self(0b0111_1111);
    pub const WEEKDAYS: Self = Self(0b0001_1111);
    pub const WEEKENDS: Self = Self(0b0110_0000);

    pub fn contains(self, day: Weekday) -> bool {
        let bit = match day {
            Weekday::Mon => 0,
            Weekday::Tue => 1,
            Weekday::Wed => 2,
            Weekday::Thu => 3,
            Weekday::Fri => 4,
            Weekday::Sat => 5,
            Weekday::Sun => 6,
        };
        (self.0 & (1 << bit)) != 0
    }
}

pub fn now() -> u64 {
    std::time::SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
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

/// `07:00`, `7:00`, `17:30` -> `(hour, minute)` in 24-hour clock.
pub fn parse_at(text: &str) -> Result<(u32, u32)> {
    let trimmed = text.trim();
    let bad = || anyhow!("`{trimmed}` is not a valid time. Use 24-hour HH:MM, like 07:00 or 17:00.");
    let (h_str, m_str) = trimmed.split_once(':').ok_or_else(bad)?;
    if h_str.is_empty() || h_str.len() > 2 || m_str.len() != 2 || !h_str.bytes().all(|b| b.is_ascii_digit()) || !m_str.bytes().all(|b| b.is_ascii_digit()) {
        return Err(bad());
    }
    let hour: u32 = h_str.parse().map_err(|_| bad())?;
    let minute: u32 = m_str.parse().map_err(|_| bad())?;
    if hour >= 24 || minute >= 60 {
        return Err(bad());
    }
    Ok((hour, minute))
}

/// Format `(hour, minute)` canonically as `HH:MM`.
pub fn format_at(hour: u32, minute: u32) -> String {
    format!("{hour:02}:{minute:02}")
}

/// Parse `--days` (`daily`, `weekdays`, `weekends`, or comma-separated `mon,tue,wed,thu,fri,sat,sun`).
pub fn parse_days(text: &str) -> Result<DayMask> {
    let trimmed = text.trim().to_ascii_lowercase();
    match trimmed.as_str() {
        "daily" | "everyday" | "all" => return Ok(DayMask::ALL),
        "weekdays" | "weekday" => return Ok(DayMask::WEEKDAYS),
        "weekends" | "weekend" => return Ok(DayMask::WEEKENDS),
        "" => bail!("`days` cannot be empty. Use daily, weekdays, weekends, or mon,wed,fri."),
        _ => {}
    }
    let mut mask = 0u8;
    for part in trimmed.split(',') {
        let bit = match part.trim() {
            "mon" | "monday" => 0,
            "tue" | "tuesday" => 1,
            "wed" | "wednesday" => 2,
            "thu" | "thursday" => 3,
            "fri" | "friday" => 4,
            "sat" | "saturday" => 5,
            "sun" | "sunday" => 6,
            other => bail!("`{other}` is not a day name. Use daily, weekdays, weekends, or mon,tue,wed,thu,fri,sat,sun."),
        };
        mask |= 1 << bit;
    }
    if mask == 0 {
        bail!("`days` must name at least one day.");
    }
    Ok(DayMask(mask))
}

/// Earliest local wall-clock occurrence strictly after `after_unix` matching `(hour, minute, mask)`.
pub fn next_wall_clock_after<Tz: TimeZone>(after_unix: u64, hour: u32, minute: u32, mask: DayMask, tz: &Tz) -> Option<u64> {
    let after_i64 = i64::try_from(after_unix).ok()?;
    let after_dt = tz.timestamp_opt(after_i64, 0).single()?;
    let target_time = NaiveTime::from_hms_opt(hour, minute, 0)?;
    let start_date: NaiveDate = after_dt.date_naive();
    // At most 8 days forward guarantees hitting any non-empty weekday mask (even across DST transitions).
    for offset in 0..=8 {
        let date = start_date.checked_add_days(chrono::Days::new(offset))?;
        if !mask.contains(date.weekday()) {
            continue;
        }
        let naive = NaiveDateTime::new(date, target_time);
        let candidate = match tz.from_local_datetime(&naive) {
            chrono::LocalResult::Single(dt) => dt,
            chrono::LocalResult::Ambiguous(early, _) => early,
            // Spring-forward DST gap: pick the next valid minute after the gap.
            chrono::LocalResult::None => {
                let shifted = NaiveDateTime::new(date, target_time) + chrono::Duration::hours(1);
                tz.from_local_datetime(&shifted).earliest()?
            }
        };
        if candidate.timestamp() > after_i64 {
            return u64::try_from(candidate.timestamp()).ok();
        }
    }
    None
}

pub fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 48
        && name.split('-').all(|word| !word.is_empty() && word.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit()))
}

/// Expand a leading `~/` to the user's `$HOME`.
pub fn expand_watch_path(raw: &str) -> PathBuf {
    let trimmed = raw.trim();
    if let Some(rest) = trimmed.strip_prefix("~/")
        && let Some(home) = std::env::var_os("HOME").filter(|h| !h.is_empty())
    {
        return PathBuf::from(home).join(rest);
    }
    PathBuf::from(trimmed)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WatchProbe {
    Missing,
    Unchanged,
    Changed { meta: String, hash: String, is_file: bool, bytes: u64 },
}

/// Inspect a watched file or directory and report whether its content fingerprint changed.
/// Uses `(size, mtime)` as a fast path so unchanged files are not even opened.
pub fn probe_watch(path: &Path, prev_meta: Option<&str>, prev_hash: Option<&str>) -> WatchProbe {
    let Ok(md) = std::fs::metadata(path) else { return WatchProbe::Missing };
    if md.is_file() {
        let mtime = md.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).unwrap_or_default();
        let meta = format!("f:{}:{}:{}", md.len(), mtime.as_secs(), mtime.subsec_nanos());
        if prev_meta == Some(meta.as_str()) {
            return WatchProbe::Unchanged;
        }
        let Ok(hash) = hash_file(path, md.len(), &meta) else { return WatchProbe::Missing };
        if prev_hash == Some(hash.as_str()) {
            return WatchProbe::Unchanged;
        }
        return WatchProbe::Changed { meta, hash, is_file: true, bytes: md.len() };
    }
    if md.is_dir() {
        let Ok(hash) = hash_dir(path) else { return WatchProbe::Missing };
        if prev_hash == Some(hash.as_str()) {
            return WatchProbe::Unchanged;
        }
        return WatchProbe::Changed { meta: hash.clone(), hash, is_file: false, bytes: 0 };
    }
    WatchProbe::Missing
}

fn hash_file(path: &Path, len: u64, meta: &str) -> Result<String> {
    let mut f = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    if len <= WATCH_FULL_HASH_LIMIT {
        let mut buf = [0u8; 16_384];
        loop {
            let n = f.read(&mut buf)?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
        }
    } else {
        // Very large file: hash metadata plus head and tail blocks so memory stays bounded.
        use std::io::{Seek, SeekFrom};
        hasher.update(meta.as_bytes());
        let mut head = vec![0u8; 65_536];
        let n = f.read(&mut head)?;
        hasher.update(&head[..n]);
        if f.seek(SeekFrom::End(-65_536)).is_ok() {
            let mut tail = vec![0u8; 65_536];
            let m = f.read(&mut tail)?;
            hasher.update(&tail[..m]);
        }
    }
    Ok(hex_lower(&hasher.finalize()))
}

fn hash_dir(dir: &Path) -> Result<String> {
    let mut entries = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let Ok(entry) = entry else { continue };
        let name = entry.file_name().to_string_lossy().into_owned();
        if let Ok(md) = entry.metadata() {
            let mtime = md.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).unwrap_or_default();
            let kind = if md.is_dir() { 'd' } else { 'f' };
            entries.push(format!("{name}\0{kind}:{}:{}:{}\n", md.len(), mtime.as_secs(), mtime.subsec_nanos()));
        }
    }
    entries.sort();
    let mut hasher = Sha256::new();
    for line in entries {
        hasher.update(line.as_bytes());
    }
    Ok(hex_lower(&hasher.finalize()))
}

fn hex_lower(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

pub fn watch_prev_file(name: &str) -> PathBuf {
    state_dir().join(format!("{name}.prev"))
}

/// Save a private (`0600`) copy of a watched regular file (up to `WATCH_SNAPSHOT_LIMIT`)
/// so the next run can diff what changed (e.g. newly added rows in a CSV or spreadsheet).
pub fn snapshot_watch_file(name: &str, path: &Path) {
    if !valid_name(name) {
        return;
    }
    let Ok(md) = std::fs::metadata(path) else { return };
    if !md.is_file() || md.len() > WATCH_SNAPSHOT_LIMIT {
        return;
    }
    let Ok(bytes) = std::fs::read(path) else { return };
    let dir = state_dir();
    if std::fs::create_dir_all(&dir).is_err() {
        return;
    }
    let dest = watch_prev_file(name);
    let tmp = dir.join(format!(".{name}.{}.prev.tmp", std::process::id()));
    if std::fs::write(&tmp, bytes).is_ok() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
        }
        if std::fs::rename(&tmp, &dest).is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
    }
}

impl Trigger {
    /// Everything that must hold before a trigger is saved or run.
    pub fn check(&self) -> Result<()> {
        if !valid_name(&self.name) {
            bail!("`{}` cannot be a trigger name: use lowercase words joined by hyphens, like clean-downloads.", self.name);
        }

        let has_every = self.every.as_deref().is_some_and(|s| !s.trim().is_empty());
        let has_at = self.at.as_deref().is_some_and(|s| !s.trim().is_empty());
        let has_once_at = self.once_at.is_some();
        let has_watch = self.watch.as_deref().is_some_and(|s| !s.trim().is_empty());

        if has_every {
            let secs = parse_every(self.every.as_deref().unwrap_or_default())?;
            if secs < TICK_SECS {
                bail!("`{}` is too often: triggers are looked at every minute. Use 1m or more.", self.every.as_deref().unwrap_or_default());
            }
        }
        if has_at {
            parse_at(self.at.as_deref().unwrap_or_default())?;
        }
        if let Some(days) = self.days.as_deref().filter(|s| !s.trim().is_empty()) {
            if !has_at || self.once {
                bail!("--days only goes with a recurring --at schedule.");
            }
            parse_days(days)?;
        }
        if self.once {
            if has_every || has_watch {
                bail!("--once goes with --at or --in, not --every or --watch.");
            }
            if !has_at && !has_once_at {
                bail!("--once needs --at <HH:MM> or --in <duration>.");
            }
        }
        if has_once_at && !self.once {
            bail!("`once_at` requires `once = true`.");
        }
        if has_at && (has_every || has_watch) {
            bail!("Choose one schedule: --every, --at, --in, or --watch.");
        }
        if !has_every && !has_at && !has_once_at && !has_watch {
            bail!("A trigger needs a schedule: --every <interval>, --at <HH:MM>, --in <duration>, or --watch <path>.");
        }

        let actions = [
            self.command.as_deref().is_some_and(|s| !s.trim().is_empty()),
            self.prompt.as_deref().is_some_and(|s| !s.trim().is_empty()),
            self.remind.as_deref().is_some_and(|s| !s.trim().is_empty()),
        ]
        .into_iter()
        .filter(|&b| b)
        .count();
        if actions != 1 {
            bail!("A trigger needs exactly one of --command, --prompt, or --remind.");
        }
        if self.prompt.is_none() && !self.allow.is_empty() {
            bail!("--allow only goes with --prompt.");
        }
        if let Some(when) = &self.when
            && when.trim().is_empty()
        {
            bail!("--when cannot be empty.");
        }
        if let Some(cond) = &self.condition {
            if cond.trim().is_empty() {
                bail!("--if cannot be empty.");
            }
            if self.prompt.is_none() {
                bail!("--if only goes with --prompt (use --when for a shell pre-check).");
            }
        }
        if let Some(cd) = &self.cooldown {
            parse_every(cd)?;
        }
        Ok(())
    }

    pub fn interval(&self) -> Option<u64> {
        self.every.as_deref().and_then(|e| parse_every(e).ok())
    }

    pub fn cooldown_secs(&self) -> Option<u64> {
        self.cooldown.as_deref().and_then(|c| parse_every(c).ok())
    }

    /// Next scheduled run as Unix seconds, or `None` for pure `--watch` triggers or completed one-shots.
    pub fn next_run_with_tz<Tz: TimeZone>(&self, state: &RunState, tz: &Tz) -> Option<u64> {
        if self.once {
            if state.runs > 0 {
                return None;
            }
            if let Some(ts) = self.once_at {
                return Some(ts);
            }
            if let Some(at) = &self.at {
                let (h, m) = parse_at(at).ok()?;
                return next_wall_clock_after(state.last_run, h, m, DayMask::ALL, tz);
            }
            return None;
        }
        if let Some(at) = &self.at {
            let (h, m) = parse_at(at).ok()?;
            let mask = self.days.as_deref().map(parse_days).transpose().ok().flatten().unwrap_or(DayMask::ALL);
            return next_wall_clock_after(state.last_run, h, m, mask, tz);
        }
        if self.watch.is_some() {
            return None;
        }
        self.interval().map(|secs| state.last_run.saturating_add(secs))
    }

    pub fn next_run(&self, state: &RunState) -> Option<u64> {
        self.next_run_with_tz(state, &Local)
    }

    pub fn due_with_tz<Tz: TimeZone>(&self, state: &RunState, now_ts: u64, tz: &Tz) -> bool {
        if !self.enabled {
            return false;
        }
        if let Some(cd) = self.cooldown_secs()
            && state.last_fired > 0
            && now_ts.saturating_sub(state.last_fired) < cd
        {
            return false;
        }
        if let Some(raw_watch) = &self.watch {
            // Optional cooldown when `--watch` is paired with `--every`.
            if let Some(cooldown) = self.interval()
                && now_ts.saturating_sub(state.last_run) < cooldown
            {
                return false;
            }
            let path = expand_watch_path(raw_watch);
            return matches!(probe_watch(&path, state.watch_meta.as_deref(), state.watch_hash.as_deref()), WatchProbe::Changed { .. });
        }
        let Some(target) = self.next_run_with_tz(state, tz) else { return false };
        if self.at.is_some() || self.once {
            now_ts >= target
        } else {
            // Interval slack: the timer does not fire on the exact second.
            now_ts.saturating_add(15) >= target
        }
    }

    pub fn due(&self, state: &RunState, now_ts: u64) -> bool {
        self.due_with_tz(state, now_ts, &Local)
    }

    /// Human-readable schedule summary for `list` and `show`.
    pub fn schedule_label(&self) -> String {
        if let Some(watch) = &self.watch {
            let short = Path::new(watch).file_name().and_then(|s| s.to_str()).unwrap_or(watch);
            return match &self.every {
                Some(ev) => format!("watch {short} (every {ev})"),
                None => format!("watch {short}"),
            };
        }
        if self.once {
            if let Some(at) = &self.at {
                return format!("once at {at}");
            }
            if let Some(ts) = self.once_at
                && let Some(dt) = Local.timestamp_opt(ts as i64, 0).single()
            {
                return format!("once at {:02}:{:02}", dt.hour(), dt.minute());
            }
            return "once".into();
        }
        if let Some(at) = &self.at {
            let days = self.days.as_deref().unwrap_or("daily");
            return format!("{days} at {at}");
        }
        if let Some(every) = &self.every {
            return format!("every {every}");
        }
        String::new()
    }

    /// What it does, on one line.
    pub fn action(&self) -> String {
        match (&self.command, &self.prompt, &self.remind) {
            (Some(command), _, _) => format!("runs: {command}"),
            (_, Some(prompt), _) => format!("asks Omakai: {prompt}"),
            (_, _, Some(remind)) => format!("reminds: {remind}"),
            _ => String::new(),
        }
    }

    /// Pre-execution condition summary, if any.
    pub fn condition_label(&self) -> Option<String> {
        match (&self.when, &self.condition) {
            (Some(w), Some(c)) => Some(format!("when `{w}` and if {c}")),
            (Some(w), None) => Some(format!("when `{w}`")),
            (None, Some(c)) => Some(format!("if {c}")),
            (None, None) => None,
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
    let _ = std::fs::remove_file(watch_prev_file(name));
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

/// The outcome of one run: whether it worked, whether a pre-condition skipped it,
/// one line for people, and everything it printed.
pub struct Outcome {
    pub ok: bool,
    pub skipped: bool,
    pub summary: String,
    pub output: String,
}

impl Outcome {
    pub fn skipped(output: impl Into<String>) -> Self {
        Self { ok: true, skipped: true, summary: "skipped: condition not met".into(), output: output.into() }
    }
}

/// Result of evaluating a `--when` shell pre-check.
pub enum WhenCheck {
    /// Exit status 0: proceed with the trigger action.
    Proceed,
    /// Non-zero exit status: condition not met, skip cleanly without notifying.
    Skip(String),
    /// Could not run or timed out: surface as an error so broken checks are noticed.
    Error(String),
}

/// Evaluate a `--when` shell pre-check before executing a trigger action or waking the model.
pub async fn check_when(command: &str, timeout: Duration, watch_env: Option<(&Path, Option<&Path>)>) -> WhenCheck {
    let mut cmd = tokio::process::Command::new("bash");
    cmd.args(["-lc", command])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    if let Some((path, prev)) = watch_env {
        cmd.env("OMAKAI_WATCH_PATH", path);
        if let Some(prev) = prev {
            cmd.env("OMAKAI_WATCH_PREV", prev);
        }
    }
    match tokio::time::timeout(timeout, cmd.output()).await {
        Err(_) => WhenCheck::Error(format!("stopped: --when check ran longer than {} s", timeout.as_secs())),
        Ok(Err(e)) => WhenCheck::Error(format!("could not start bash for --when: {e}")),
        Ok(Ok(out)) if out.status.success() => WhenCheck::Proceed,
        Ok(Ok(out)) => {
            let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
            text.push_str(&String::from_utf8_lossy(&out.stderr));
            let trimmed = text.trim();
            let note = if trimmed.is_empty() {
                format!("--when check exited with {}", out.status)
            } else {
                format!("--when check exited with {}: {trimmed}", out.status)
            };
            WhenCheck::Skip(note)
        }
    }
}

/// Wrap a `--prompt` trigger when `--if` is set so Omakai checks the condition first and
/// returns `NONE` when there is nothing to report.
pub fn wrap_conditional_prompt(condition: &str, prompt: &str) -> String {
    format!(
        "Check this condition first: {condition}\n\
         If the condition is NOT met, reply with ONLY the exact word NONE and do not take any other action.\n\
         If the condition IS met, carry out this request:\n\n{prompt}"
    )
}

/// True when a conditional `--prompt` reply means the condition was not met (no notification).
pub fn is_no_notify(reply: &str) -> bool {
    let cleaned = reply.trim().trim_matches(|c: char| matches!(c, '`' | '"' | '\'' | '*' | '.' | '!'));
    cleaned.eq_ignore_ascii_case("none")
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

pub async fn run_command(command: &str, timeout: Duration, watch_env: Option<(&Path, Option<&Path>)>) -> Outcome {
    let mut cmd = tokio::process::Command::new("bash");
    cmd.args(["-lc", command])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    if let Some((path, prev)) = watch_env {
        cmd.env("OMAKAI_WATCH_PATH", path);
        if let Some(prev) = prev {
            cmd.env("OMAKAI_WATCH_PREV", prev);
        }
    }
    let child = cmd.output();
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
    Outcome { ok, skipped: false, summary: summarise(ok, &output), output }
}

pub fn run_reminder(message: &str) -> Outcome {
    let trimmed = message.trim();
    Outcome { ok: true, skipped: false, summary: summarise(true, trimmed), output: trimmed.to_string() }
}

/// Record a run: its state (including updated watch fingerprint/snapshot), a log entry,
/// and a desktop notification when there is a desktop.
pub async fn record(trigger: &Trigger, outcome: &Outcome, started: u64) -> Result<()> {
    let before = state(&trigger.name);
    let (watch_meta, watch_hash) = if let Some(raw_watch) = &trigger.watch {
        let path = expand_watch_path(raw_watch);
        match probe_watch(&path, None, None) {
            WatchProbe::Changed { meta, hash, is_file, .. } => {
                if is_file {
                    snapshot_watch_file(&trigger.name, &path);
                }
                (Some(meta), Some(hash))
            }
            _ => (before.watch_meta, before.watch_hash),
        }
    } else {
        (None, None)
    };
    set_state(
        &trigger.name,
        &RunState {
            last_run: started,
            last_fired: if outcome.skipped { before.last_fired } else { started },
            runs: before.runs + 1,
            ok: outcome.ok,
            summary: outcome.summary.clone(),
            watch_meta,
            watch_hash,
        },
    )?;
    let stamp = tokio::process::Command::new("date").arg("+%F %T").output().await.ok().map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string());
    let status_tag = if outcome.skipped {
        "skipped"
    } else if outcome.ok {
        "ok"
    } else {
        "FAILED"
    };
    let entry = format!(
        "== {} {}\n{}\n{}\n\n",
        stamp.unwrap_or_else(|| started.to_string()),
        status_tag,
        trigger.action(),
        outcome.output.trim_end()
    );
    use std::io::Write;
    std::fs::OpenOptions::new().create(true).append(true).open(log_file(&trigger.name))?.write_all(entry.as_bytes())?;
    if outcome.skipped {
        return Ok(());
    }
    let title = if trigger.remind.is_some() {
        format!("Omakai reminder: {}", trigger.name)
    } else {
        format!("Omakai: {}{}", trigger.name, if outcome.ok { "" } else { " failed" })
    };
    let urgency = if !outcome.ok || trigger.remind.is_some() { "--urgency=normal" } else { "--urgency=low" };
    let _ = tokio::process::Command::new("notify-send")
        .args(["--app-name=Omakai", urgency, "--", &title, &outcome.summary])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .await;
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
    let timer = "[Unit]\nDescription=Omakai triggers: check due schedules and watched files\n\n[Timer]\nOnCalendar=*:0/1\nPersistent=true\nRandomizedDelaySec=10\n\n[Install]\nWantedBy=timers.target\n";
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
    use chrono::FixedOffset;

    fn trigger() -> Trigger {
        Trigger {
            name: "clean-downloads".into(),
            description: String::new(),
            every: Some("3d".into()),
            at: None,
            days: None,
            once: false,
            once_at: None,
            watch: None,
            when: None,
            condition: None,
            cooldown: None,
            command: Some("true".into()),
            prompt: None,
            remind: None,
            allow: vec![],
            enabled: true,
            timeout_secs: 600,
        }
    }

    #[test]
    fn intervals_times_and_days_parse_and_reject_nonsense() {
        assert_eq!(parse_every("30m").unwrap(), 1800);
        assert_eq!(parse_every(" 12h ").unwrap(), 43_200);
        assert_eq!(parse_every("3d").unwrap(), 259_200);
        assert_eq!(parse_every("1w").unwrap(), 604_800);
        for bad in ["", "d", "0d", "3", "3 days", "-1d", "1.5h", "999999999999999999w"] {
            assert!(parse_every(bad).is_err(), "{bad}");
        }

        assert_eq!(parse_at("07:00").unwrap(), (7, 0));
        assert_eq!(parse_at("7:05").unwrap(), (7, 5));
        assert_eq!(parse_at("17:00").unwrap(), (17, 0));
        for bad in ["", "24:00", "17:60", "5pm", "17:0", "1700"] {
            assert!(parse_at(bad).is_err(), "{bad}");
        }

        assert_eq!(parse_days("daily").unwrap(), DayMask::ALL);
        assert_eq!(parse_days("weekdays").unwrap(), DayMask::WEEKDAYS);
        assert_eq!(parse_days("weekends").unwrap(), DayMask::WEEKENDS);
        let mw = parse_days("mon, wed").unwrap();
        assert!(mw.contains(Weekday::Mon) && mw.contains(Weekday::Wed) && !mw.contains(Weekday::Tue));
        assert!(parse_days("funday").is_err());

        assert_eq!(quote_systemd_arg(r#"/tmp/my "dir"%1\bin/omakai"#).unwrap(), r#""/tmp/my \"dir\"%%1\\bin/omakai""#);
        assert!(quote_systemd_arg("/tmp/bad\nbin/omakai").is_err());
        assert!(set_state("../escape", &RunState::default()).is_err());
    }

    #[test]
    fn a_trigger_is_due_once_its_interval_has_passed_and_only_while_enabled() {
        let t = trigger();
        let state = RunState { last_run: 1_000_000, ..RunState::default() };
        assert!(!t.due(&state, 1_000_000 + 259_200 - 16));
        assert!(t.due(&state, 1_000_000 + 259_200 - 15));
        assert!(t.due(&state, 1_000_000 + 259_200));
        assert_eq!(t.next_run(&state), Some(1_259_200));
        assert!(!Trigger { enabled: false, ..t }.due(&state, 9_999_999));
    }

    #[test]
    fn wall_clock_and_one_shot_schedules_compute_exact_next_occurrences() {
        let utc = FixedOffset::east_opt(0).unwrap();
        // Friday 2026-12-11 16:30:00 UTC
        let fri_1630 = utc.with_ymd_and_hms(2026, 12, 11, 16, 30, 0).unwrap().timestamp() as u64;
        let fri_1700 = utc.with_ymd_and_hms(2026, 12, 11, 17, 0, 0).unwrap().timestamp() as u64;
        let mon_1700 = utc.with_ymd_and_hms(2026, 12, 14, 17, 0, 0).unwrap().timestamp() as u64;

        let daily_5pm = Trigger {
            every: None,
            at: Some("17:00".into()),
            days: Some("weekdays".into()),
            command: None,
            prompt: Some("school briefing".into()),
            ..trigger()
        };
        let s_before = RunState { last_run: fri_1630, ..RunState::default() };
        assert_eq!(daily_5pm.next_run_with_tz(&s_before, &utc), Some(fri_1700));
        assert!(!daily_5pm.due_with_tz(&s_before, fri_1700 - 1, &utc));
        assert!(daily_5pm.due_with_tz(&s_before, fri_1700, &utc));

        // After firing Friday at 17:00, next weekday occurrence skips Sat/Sun to Monday 17:00.
        let s_after = RunState { last_run: fri_1700, runs: 1, ..RunState::default() };
        assert_eq!(daily_5pm.next_run_with_tz(&s_after, &utc), Some(mon_1700));

        // One-shot reminder at 07:00 fires once, then has no next run.
        let once_7am = Trigger {
            every: None,
            at: Some("07:00".into()),
            once: true,
            once_at: Some(fri_1700),
            command: None,
            remind: Some("Take your vitamins".into()),
            ..trigger()
        };
        assert!(!once_7am.due_with_tz(&s_before, fri_1700 - 1, &utc));
        assert!(once_7am.due_with_tz(&s_before, fri_1700, &utc));
        assert_eq!(once_7am.next_run_with_tz(&s_after, &utc), None);
        assert!(!once_7am.due_with_tz(&s_after, mon_1700, &utc));
    }

    #[test]
    fn watch_trigger_fires_only_when_file_content_changes() {
        let dir = tempfile::tempdir().unwrap();
        let csv = dir.path().join("budget.csv");
        std::fs::write(&csv, "item,amount\ncoffee,5\n").unwrap();

        let first = probe_watch(&csv, None, None);
        let WatchProbe::Changed { meta, hash, is_file, .. } = first else { panic!("expected changed: {first:?}") };
        assert!(is_file);

        // Same metadata -> fast-path Unchanged.
        assert_eq!(probe_watch(&csv, Some(&meta), Some(&hash)), WatchProbe::Unchanged);
        // Same content even if metadata differs -> still Unchanged (hash matches).
        assert_eq!(probe_watch(&csv, Some("f:0:0:0"), Some(&hash)), WatchProbe::Unchanged);

        // Adding a row triggers Changed with a new hash.
        std::fs::write(&csv, "item,amount\ncoffee,5\nlunch,14\n").unwrap();
        let next = probe_watch(&csv, Some(&meta), Some(&hash));
        assert!(matches!(next, WatchProbe::Changed { hash: ref h, .. } if h != &hash), "{next:?}");

        let t = Trigger {
            every: None,
            watch: Some(csv.to_string_lossy().into_owned()),
            command: None,
            prompt: Some("check new rows".into()),
            ..trigger()
        };
        let s_same = RunState { watch_meta: Some(meta), watch_hash: Some(hash), ..RunState::default() };
        assert!(t.due(&s_same, now()));
    }

    #[test]
    fn a_trigger_validates_schedule_and_action_combinations() {
        assert!(trigger().check().is_ok());
        assert!(Trigger { command: None, ..trigger() }.check().is_err());
        assert!(Trigger { prompt: Some("tidy up".into()), ..trigger() }.check().is_err());
        assert!(Trigger { command: None, prompt: Some("tidy up".into()), allow: vec!["gio trash *".into()], ..trigger() }.check().is_ok());
        assert!(Trigger { command: None, remind: Some("vitamins".into()), ..trigger() }.check().is_ok());
        assert!(Trigger { command: None, remind: Some("vitamins".into()), allow: vec!["ls".into()], ..trigger() }.check().is_err());
        assert!(Trigger { allow: vec!["ls".into()], ..trigger() }.check().is_err());
        assert!(Trigger { name: "Clean Downloads".into(), ..trigger() }.check().is_err());
        assert!(Trigger { every: Some("soon".into()), ..trigger() }.check().is_err());
        assert!(Trigger { every: Some("1m".into()), ..trigger() }.check().is_ok());
        assert!(Trigger { every: None, ..trigger() }.check().is_err());
        assert!(Trigger { at: Some("07:00".into()), ..trigger() }.check().is_err(), "cannot combine --every and --at");
        assert!(Trigger { every: None, at: Some("07:00".into()), days: Some("weekdays".into()), ..trigger() }.check().is_ok());
        assert!(Trigger { every: None, at: Some("07:00".into()), days: Some("weekdays".into()), once: true, ..trigger() }.check().is_err());
        assert!(Trigger { every: None, watch: Some("~/budget.xlsx".into()), ..trigger() }.check().is_ok());
        assert!(Trigger { when: Some("test -f /tmp/flag".into()), ..trigger() }.check().is_ok());
        assert!(Trigger { when: Some("   ".into()), ..trigger() }.check().is_err());
        assert!(Trigger { condition: Some("there is a task for me".into()), ..trigger() }.check().is_err(), "--if requires --prompt");
        assert!(Trigger { command: None, prompt: Some("list tasks".into()), condition: Some("there is a task for me".into()), ..trigger() }.check().is_ok());
        assert!(Trigger { cooldown: Some("15m".into()), ..trigger() }.check().is_ok());
        assert!(Trigger { cooldown: Some("nope".into()), ..trigger() }.check().is_err());
    }

    #[test]
    fn cooldown_suppresses_repeats_only_after_an_actual_fire() {
        let t = Trigger { every: Some("1m".into()), cooldown: Some("15m".into()), ..trigger() };
        // Skipped checks update last_run, not last_fired -> next 1m tick still runs.
        let after_skip = RunState { last_run: 1_000, last_fired: 0, runs: 1, ok: true, ..RunState::default() };
        assert!(t.due(&after_skip, 1_060));

        // Actual fire sets last_fired -> suppressed until 15m (900s) elapse.
        let after_fire = RunState { last_run: 1_060, last_fired: 1_060, runs: 2, ok: true, ..RunState::default() };
        assert!(!t.due(&after_fire, 1_060 + 60));
        assert!(!t.due(&after_fire, 1_060 + 899));
        assert!(t.due(&after_fire, 1_060 + 900));
    }

    #[tokio::test]
    async fn pre_execution_conditions_gate_runs_and_recognize_none() {
        assert!(matches!(check_when("true", Duration::from_secs(5), None).await, WhenCheck::Proceed));
        assert!(matches!(check_when("false", Duration::from_secs(5), None).await, WhenCheck::Skip(_)));
        assert!(matches!(check_when("sleep 5", Duration::from_millis(150), None).await, WhenCheck::Error(_)));

        assert!(is_no_notify("NONE"));
        assert!(is_no_notify("  none. \n"));
        assert!(is_no_notify("`NONE`"));
        assert!(!is_no_notify("Found 2 tasks assigned to you."));
        assert!(!is_no_notify("None of the tasks are urgent, except Deploy."));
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
        let ok = run_command("echo one; echo two", Duration::from_secs(10), None).await;
        assert!(ok.ok);
        assert_eq!(ok.summary, "two");
        let failed = run_command("echo nope >&2; exit 3", Duration::from_secs(10), None).await;
        assert!(!failed.ok);
        assert_eq!(failed.summary, "failed: nope");
        let slow = run_command("sleep 5", Duration::from_millis(200), None).await;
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
