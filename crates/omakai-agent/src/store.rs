//! Sessions and their append-only history, in SQLite.
//!
//! A session stores the system prompt and tool specs it started with, so replaying it
//! always sends the same bytes even after skills or tools change. Messages are never
//! edited or deleted. Compaction only moves the session's cut point forward: messages
//! before it stay in the transcript but are no longer sent to the model.

use crate::prompt;
use anyhow::{Context, Result, anyhow, bail};
use omakai_core::proto::{AuditEntry, SessionInfo, SiteInfo, TranscriptEntry};
use omakai_core::{Message, Role, ToolSpec};
use rusqlite::{Connection, OptionalExtension, params};
use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::{SystemTime, UNIX_EPOCH};

const SCHEMA: &str = "
PRAGMA foreign_keys = ON;
PRAGMA journal_mode = WAL;
PRAGMA synchronous = NORMAL;
CREATE TABLE IF NOT EXISTS sessions(
    id            TEXT PRIMARY KEY,
    title         TEXT NOT NULL DEFAULT '',
    created_at    INTEGER NOT NULL,   -- unix milliseconds
    updated_at    INTEGER NOT NULL,   -- unix milliseconds
    system_prompt TEXT NOT NULL,
    tools         TEXT NOT NULL,      -- JSON array of tool specs, as first sent
    cut_seq       INTEGER NOT NULL DEFAULT 0,
    image_cut_seq INTEGER NOT NULL DEFAULT 0,
    no_vision_cut_seq INTEGER NOT NULL DEFAULT 0,
    tainted       INTEGER NOT NULL DEFAULT 0,
    origin        TEXT NOT NULL DEFAULT 'desktop',  -- desktop, channel:<name> or trigger
    space         TEXT
);
CREATE INDEX IF NOT EXISTS sessions_updated_at ON sessions(updated_at DESC);
CREATE TABLE IF NOT EXISTS messages(
    session TEXT NOT NULL REFERENCES sessions(id),
    seq     INTEGER NOT NULL,
    role    TEXT NOT NULL,
    json    TEXT NOT NULL,
    failed  INTEGER NOT NULL DEFAULT 0, -- a tool result that was an error or a refusal
    PRIMARY KEY(session, seq)
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS allowed_sites(
    site       TEXT PRIMARY KEY,
    granted_at INTEGER NOT NULL        -- unix milliseconds
);
CREATE TABLE IF NOT EXISTS tool_audit(
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    session_id  TEXT NOT NULL REFERENCES sessions(id),
    seq         INTEGER NOT NULL DEFAULT 0,
    call_id     TEXT NOT NULL,
    tool        TEXT NOT NULL,
    args_sha256 TEXT NOT NULL,
    risk        TEXT NOT NULL,
    decided_by  TEXT NOT NULL,
    judge_prob  REAL,
    tainted     INTEGER NOT NULL DEFAULT 0,
    outcome     TEXT NOT NULL,
    duration_ms INTEGER NOT NULL DEFAULT 0,
    created_at  INTEGER NOT NULL       -- unix milliseconds
);
CREATE INDEX IF NOT EXISTS tool_audit_session_id ON tool_audit(session_id, id DESC);
CREATE INDEX IF NOT EXISTS tool_audit_created_at ON tool_audit(created_at DESC, id DESC);
";

/// Maximum rows retained in `tool_audit` by default so the local database stays bounded.
pub const DEFAULT_AUDIT_RETENTION: usize = 10_000;
/// Default page size for `omakai audit` when no `--limit` is passed.
pub const DEFAULT_AUDIT_LIMIT: usize = 50;
/// Maximum rows returned by a single `Call::Audit` request.
pub const MAX_AUDIT_LIMIT: usize = 500;

/// Input for recording one privacy-preserving tool decision in `tool_audit`.
pub struct NewAuditEntry<'a> {
    pub session_id: &'a str,
    pub seq: i64,
    pub call_id: &'a str,
    pub tool: &'a str,
    pub args_sha256: &'a str,
    pub risk: &'a str,
    pub decided_by: &'a str,
    pub judge_prob: Option<f64>,
    pub tainted: bool,
    pub outcome: &'a str,
    pub duration_ms: u64,
}

const TITLE_CHARS: usize = 60;
const TRANSCRIPT_TOOL_CHARS: usize = 2000;

/// Synthetic companion user message text attached by the agent loop to carry tool output
/// screenshots into the next model step. Excluded from user-facing transcripts and turn counts.
pub(crate) const TOOL_SCREENSHOT_TEXT: &str = "[Tool screenshot attached]";

pub(crate) fn is_synthetic_tool_screenshot(message: &Message) -> bool {
    message.role == Role::User && !message.images.is_empty() && message.content == TOOL_SCREENSHOT_TEXT
}

pub struct Store {
    conn: Mutex<Connection>,
    /// True when this start added the `origin` column, so older sessions have no origin yet.
    origin_added: bool,
}

/// A session as stored: everything needed to rebuild its request prefix.
#[derive(Debug, Clone, PartialEq)]
pub struct SessionRecord {
    pub id: String,
    pub title: String,
    /// The system prompt this session started with. Never changes.
    pub system_prompt: String,
    /// The tool specs this session started with, in order. Never change.
    pub tools: Vec<ToolSpec>,
    /// Messages with `seq < cut_seq` were dropped by compaction and are not sent to the model. 0: none.
    pub cut_seq: i64,
    /// Tool screenshot messages with `seq < image_cut_seq` are sent as short placeholders. 0: none.
    pub image_cut_seq: i64,
    /// Messages with `seq < no_vision_cut_seq` have their image attachments omitted after a
    /// non-vision model rejected image input. 0: none.
    pub no_vision_cut_seq: i64,
    /// True once the session has read untrusted external content (MCP output or metadata).
    pub tainted: bool,
    /// Where the session was started, as [`Origin::label`] wrote it. Never changes.
    pub origin: String,
    /// Unix seconds.
    pub created_at: i64,
    /// Unix seconds.
    pub updated_at: i64,
    /// Space bound to this session, if any.
    pub space: Option<String>,
}

/// Where a session was started. The daemon decides it from how the first turn arrived;
/// it is not part of the wire protocol, so a client cannot choose it.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum Origin {
    /// The chat, a one-shot or the bar widget.
    #[default]
    Desktop,
    /// A chat outside the desktop, by the channel's name.
    Channel(String),
    /// An unattended run.
    Trigger,
    /// A sub-agent started by `agent__run` in the session named here. Such a session is
    /// left out of the normal session list and is never read ahead; its turn runs under the
    /// rules of the parent's turn, not under any of its own.
    Subagent(String),
}

/// What the stored origin of a sub-agent's session starts with.
pub const SUBAGENT_ORIGIN_PREFIX: &str = "agent:";

impl Origin {
    /// What is stored and shown: `desktop`, `channel:<name>`, `trigger` or `agent:<parent session>`.
    pub fn label(&self) -> String {
        match self {
            Self::Desktop => omakai_core::proto::ORIGIN_DESKTOP.to_string(),
            Self::Channel(name) => format!("channel:{name}"),
            Self::Trigger => "trigger".to_string(),
            Self::Subagent(parent) => format!("{SUBAGENT_ORIGIN_PREFIX}{parent}"),
        }
    }
}

/// What a stored tool call did, on one line: the command, the words searched for or the
/// tool that was called, as it was shown while it ran. Arguments of another shape are
/// shown as they are.
fn call_summary(arguments: &str) -> String {
    let Ok(serde_json::Value::Object(map)) = serde_json::from_str::<serde_json::Value>(arguments) else {
        return arguments.to_string();
    };
    let text = |key: &str| map.get(key).and_then(|v| v.as_str());
    match (text("name"), map.get("arguments")) {
        (Some(name), Some(inner)) => return format!("{name} {inner}"),
        (Some(name), None) if map.len() == 1 => return name.to_string(),
        _ => {}
    }
    ["command", "args", "query"]
        .iter()
        .find_map(|key| text(key).filter(|_| map.len() == 1))
        .map_or_else(|| arguments.to_string(), str::to_string)
}

fn now_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}

fn new_id() -> String {
    static COUNTER: AtomicU32 = AtomicU32::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("{:x}{:03x}", now_ms(), n & 0xfff)
}

fn role_name(role: Role) -> &'static str {
    match role {
        Role::System => "system",
        Role::User => "user",
        Role::Assistant => "assistant",
        Role::Tool => "tool",
    }
}

fn cut_chars(text: &str, max: usize) -> String {
    match text.char_indices().nth(max) {
        Some((at, _)) => format!("{}…", &text[..at]),
        None => text.to_string(),
    }
}

impl Store {
    /// Open or create the database at `path`, creating its directory when missing.
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
            #[cfg(unix)]
            {
                use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
                std::fs::DirBuilder::new()
                    .recursive(true)
                    .mode(0o700)
                    .create(dir)
                    .with_context(|| format!("cannot create {}", dir.display()))?;
                let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
            }
            #[cfg(not(unix))]
            std::fs::create_dir_all(dir).with_context(|| format!("cannot create {}", dir.display()))?;
        }
        let conn = Connection::open(path)
            .with_context(|| format!("cannot open the session database {}", path.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
        }
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        conn.execute_batch(SCHEMA).with_context(|| {
            format!("cannot set up the session database {} (move it away to start fresh)", path.display())
        })?;
        let columns: Vec<String> = conn
            .prepare("PRAGMA table_info(sessions)")?
            .query_map([], |r| r.get::<_, String>(1))?
            .filter_map(|r| r.ok())
            .collect();
        if !columns.iter().any(|col| col == "image_cut_seq") {
            conn.execute("ALTER TABLE sessions ADD COLUMN image_cut_seq INTEGER NOT NULL DEFAULT 0", [])?;
        }
        if !columns.iter().any(|col| col == "no_vision_cut_seq") {
            conn.execute("ALTER TABLE sessions ADD COLUMN no_vision_cut_seq INTEGER NOT NULL DEFAULT 0", [])?;
        }
        if !columns.iter().any(|col| col == "tainted") {
            conn.execute("ALTER TABLE sessions ADD COLUMN tainted INTEGER NOT NULL DEFAULT 0", [])?;
        }
        // Sessions from before origins were kept all read as the user's own.
        let origin_added = !columns.iter().any(|col| col == "origin");
        if origin_added {
            conn.execute("ALTER TABLE sessions ADD COLUMN origin TEXT NOT NULL DEFAULT 'desktop'", [])?;
        }
        if !columns.iter().any(|col| col == "space") {
            conn.execute("ALTER TABLE sessions ADD COLUMN space TEXT", [])?;
        }
        let has_failed = conn
            .prepare("PRAGMA table_info(messages)")?
            .query_map([], |r| r.get::<_, String>(1))?
            .filter_map(|r| r.ok())
            .any(|col| col == "failed");
        if !has_failed {
            conn.execute("ALTER TABLE messages ADD COLUMN failed INTEGER NOT NULL DEFAULT 0", [])?;
        }
        Ok(Self { conn: Mutex::new(conn), origin_added })
    }

    /// Open the database at its standard place, `state_dir()/omakai.db`.
    pub fn open_default() -> Result<Self> {
        Self::open(&omakai_core::paths::state_dir().join("omakai.db"))
    }

    fn conn(&self) -> MutexGuard<'_, Connection> {
        self.conn.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Start a session with the prompt, tools and origin it will keep for its whole life.
    pub fn create_session(&self, system_prompt: &str, tools: &[ToolSpec], origin: &Origin) -> Result<SessionRecord> {
        let origin = origin.label();
        let tools_json = serde_json::to_string(tools).context("cannot encode the tool specs")?;
        let conn = self.conn();
        let now = now_ms();
        for _ in 0..8 {
            let id = new_id();
            let added = conn.execute(
                "INSERT OR IGNORE INTO sessions(id, created_at, updated_at, system_prompt, tools, origin) VALUES (?1, ?2, ?2, ?3, ?4, ?5)",
                params![id, now, system_prompt, tools_json, origin],
            )?;
            if added == 1 {
                return Ok(SessionRecord {
                    id,
                    title: String::new(),
                    system_prompt: system_prompt.to_string(),
                    tools: tools.to_vec(),
                    cut_seq: 0,
                    image_cut_seq: 0,
                    no_vision_cut_seq: 0,
                    tainted: false,
                    origin,
                    created_at: now / 1000,
                    updated_at: now / 1000,
                    space: None,
                });
            }
        }
        bail!("cannot create a session: no free session id (try again)")
    }

    pub fn session(&self, id: &str) -> Result<Option<SessionRecord>> {
        let row = self
            .conn()
            .query_row(
                "SELECT title, system_prompt, tools, cut_seq, image_cut_seq, no_vision_cut_seq, created_at, updated_at, tainted, origin, space FROM sessions WHERE id = ?1",
                params![id],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, i64>(3)?,
                        r.get::<_, i64>(4)?,
                        r.get::<_, i64>(5)?,
                        r.get::<_, i64>(6)?,
                        r.get::<_, i64>(7)?,
                        r.get::<_, i64>(8)? != 0,
                        r.get::<_, String>(9)?,
                        r.get::<_, Option<String>>(10)?,
                    ))
                },
            )
            .optional()?;
        let Some((title, system_prompt, tools, cut_seq, image_cut_seq, no_vision_cut_seq, created, updated, tainted, origin, space)) = row else {
            return Ok(None);
        };
        let tools = serde_json::from_str(&tools).with_context(|| format!("session {id} has unreadable tool specs"))?;
        Ok(Some(SessionRecord {
            id: id.to_string(),
            title,
            system_prompt,
            tools,
            cut_seq,
            image_cut_seq,
            no_vision_cut_seq,
            tainted,
            origin,
            created_at: created / 1000,
            updated_at: updated / 1000,
            space,
        }))
    }

    /// Name a session in the list. Only for a session nothing has been said in yet: the
    /// first user message names it otherwise.
    pub fn set_title(&self, session: &str, title: &str) -> Result<()> {
        self.conn().execute("UPDATE sessions SET title = ?2 WHERE id = ?1", params![session, cut_chars(title, TITLE_CHARS - 1)])?;
        Ok(())
    }

    /// Permanently mark a session as having received untrusted external content.
    pub fn mark_tainted(&self, session: &str) -> Result<()> {
        self.conn().execute("UPDATE sessions SET tainted = 1 WHERE id = ?1", params![session])?;
        Ok(())
    }

    /// Bind or clear the Space associated with a session.
    pub fn set_space(&self, session: &str, space: Option<&str>) -> Result<()> {
        let changed = self
            .conn()
            .execute("UPDATE sessions SET space = ?2 WHERE id = ?1", params![session, space])?;
        if changed == 0 {
            bail!("session {session} does not exist");
        }
        Ok(())
    }

    /// Remember a browser domain that the user allowed with "Always".
    pub fn allow_site(&self, site: &str) -> Result<()> {
        let site = site.trim();
        if site.is_empty() {
            return Ok(());
        }
        self.conn().execute(
            "INSERT OR REPLACE INTO allowed_sites(site, granted_at) VALUES (?1, ?2)",
            params![site, now_ms()],
        )?;
        Ok(())
    }

    /// True when the user previously granted "Always" for this browser site. A store that
    /// cannot be read answers no, so the step is asked about.
    pub fn is_site_allowed(&self, site: &str) -> bool {
        self.conn()
            .query_row("SELECT 1 FROM allowed_sites WHERE site = ?1", params![site], |_| Ok(()))
            .optional()
            .ok()
            .flatten()
            .is_some()
    }

    /// The allowed browser sites, most recently allowed first.
    pub fn list_allowed_sites(&self) -> Result<Vec<SiteInfo>> {
        let conn = self.conn();
        let mut stmt = conn.prepare("SELECT site, granted_at FROM allowed_sites ORDER BY granted_at DESC, site ASC")?;
        let rows = stmt.query_map([], |r| Ok(SiteInfo { site: r.get(0)?, allowed_at: r.get::<_, i64>(1)? / 1000 }))?;
        rows.collect::<rusqlite::Result<Vec<_>>>().map_err(Into::into)
    }

    /// Remove a persistently allowed browser domain. Returns true if it was present.
    pub fn revoke_site(&self, site: &str) -> Result<bool> {
        let changed = self.conn().execute("DELETE FROM allowed_sites WHERE site = ?1", params![site])?;
        Ok(changed > 0)
    }

    /// Record one privacy-preserving tool decision in `tool_audit` and keep total rows bounded.
    pub fn record_audit(&self, entry: &NewAuditEntry<'_>) -> Result<i64> {
        self.record_audit_with_retention(entry, DEFAULT_AUDIT_RETENTION)
    }

    /// Record one audit entry and prune oldest rows beyond `max_rows`.
    pub fn record_audit_with_retention(&self, entry: &NewAuditEntry<'_>, max_rows: usize) -> Result<i64> {
        let mut conn = self.conn();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let now = now_ms();
        let duration_ms = i64::try_from(entry.duration_ms).unwrap_or(i64::MAX);
        tx.execute(
            "INSERT INTO tool_audit(session_id, seq, call_id, tool, args_sha256, risk, decided_by, judge_prob, tainted, outcome, duration_ms, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
            params![
                entry.session_id,
                entry.seq,
                entry.call_id,
                entry.tool,
                entry.args_sha256,
                entry.risk,
                entry.decided_by,
                entry.judge_prob,
                i64::from(entry.tainted),
                entry.outcome,
                duration_ms,
                now,
            ],
        )?;
        let id = tx.last_insert_rowid();
        if max_rows == 0 {
            tx.execute("DELETE FROM tool_audit", [])?;
        } else {
            let offset = i64::try_from(max_rows - 1).unwrap_or(i64::MAX);
            tx.execute(
                "DELETE FROM tool_audit WHERE id < (SELECT id FROM tool_audit ORDER BY id DESC LIMIT 1 OFFSET ?1)",
                params![offset],
            )?;
        }
        tx.commit()?;
        Ok(id)
    }

    /// Privacy-preserving tool decision records, newest first.
    pub fn audit_entries(&self, session: Option<&str>, limit: usize) -> Result<Vec<AuditEntry>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        let conn = self.conn();
        let map_row = |r: &rusqlite::Row<'_>| -> rusqlite::Result<AuditEntry> {
            Ok(AuditEntry {
                id: r.get(0)?,
                session_id: r.get(1)?,
                seq: r.get(2)?,
                call_id: r.get(3)?,
                tool: r.get(4)?,
                args_sha256: r.get(5)?,
                risk: r.get(6)?,
                decided_by: r.get(7)?,
                judge_prob: r.get(8)?,
                tainted: r.get::<_, i64>(9)? != 0,
                outcome: r.get(10)?,
                duration_ms: u64::try_from(r.get::<_, i64>(11)?).unwrap_or(0),
                created_at: r.get::<_, i64>(12)? / 1000,
            })
        };
        if let Some(session) = session {
            let mut stmt = conn.prepare(
                "SELECT id, session_id, seq, call_id, tool, args_sha256, risk, decided_by, judge_prob, tainted, outcome, duration_ms, created_at
                 FROM tool_audit
                 WHERE session_id = ?1
                 ORDER BY id DESC
                 LIMIT ?2",
            )?;
            let rows = stmt.query_map(params![session, limit], map_row)?;
            rows.collect::<rusqlite::Result<Vec<_>>>().map_err(Into::into)
        } else {
            let mut stmt = conn.prepare(
                "SELECT id, session_id, seq, call_id, tool, args_sha256, risk, decided_by, judge_prob, tainted, outcome, duration_ms, created_at
                 FROM tool_audit
                 ORDER BY id DESC
                 LIMIT ?1",
            )?;
            let rows = stmt.query_map(params![limit], map_row)?;
            rows.collect::<rusqlite::Result<Vec<_>>>().map_err(Into::into)
        }
    }

    /// Append one message and return its sequence number (1 for the first).
    /// The first user message also gives the session its title.
    pub fn append(&self, session: &str, message: &Message) -> Result<i64> {
        let json = serde_json::to_string(message).context("cannot encode a message")?;
        let mut conn = self.conn();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let title: Option<String> =
            tx.query_row("SELECT title FROM sessions WHERE id = ?1", params![session], |r| r.get(0)).optional()?;
        let Some(title) = title else { bail!("session {session} does not exist") };
        let seq: i64 =
            tx.query_row("SELECT COALESCE(MAX(seq), 0) + 1 FROM messages WHERE session = ?1", params![session], |r| {
                r.get(0)
            })?;
        tx.execute(
            "INSERT INTO messages(session, seq, role, json) VALUES (?1, ?2, ?3, ?4)",
            params![session, seq, role_name(message.role), json],
        )?;
        if title.is_empty() && message.role == Role::User && !is_synthetic_tool_screenshot(message) {
            let text = prompt::strip_context(&message.content);
            let first_line = text.lines().find(|l| !l.trim().is_empty()).unwrap_or("").trim();
            let title_text = if first_line.is_empty() {
                match (!message.images.is_empty(), !message.audio.is_empty()) {
                    (true, true) => "[Image] [Audio]",
                    (true, false) => "[Image]",
                    (false, true) => "[Audio]",
                    (false, false) => "",
                }
            } else {
                first_line
            };
            tx.execute("UPDATE sessions SET title = ?2 WHERE id = ?1", params![session, cut_chars(title_text, TITLE_CHARS - 1)])?;
        }
        tx.execute("UPDATE sessions SET updated_at = ?2 WHERE id = ?1", params![session, now_ms()])?;
        tx.commit()?;
        Ok(seq)
    }

    /// Messages with `seq >= from_seq`, oldest first. Pass the session's `cut_seq` to get
    /// what is replayed to the model, or 0 for everything.
    pub fn messages(&self, session: &str, from_seq: i64) -> Result<Vec<(i64, Message)>> {
        let conn = self.conn();
        let mut stmt = conn.prepare("SELECT seq, json FROM messages WHERE session = ?1 AND seq >= ?2 ORDER BY seq")?;
        let rows = stmt.query_map(params![session, from_seq], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?;
        let mut out = Vec::new();
        for row in rows {
            let (seq, json) = row?;
            let message =
                serde_json::from_str(&json).with_context(|| format!("message {seq} of session {session} is unreadable"))?;
            out.push((seq, message));
        }
        Ok(out)
    }

    /// Messages with `seq < sessions.cut_seq` for `session`, oldest first.
    /// Returns an empty list when no turns have been compacted (`cut_seq == 0`)
    /// or when `session` does not exist.
    pub fn dropped_messages(&self, session: &str) -> Result<Vec<(i64, Message)>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT m.seq, m.json
             FROM messages m
             INNER JOIN sessions s ON s.id = m.session
             WHERE m.session = ?1 AND s.cut_seq > 0 AND m.seq < s.cut_seq
             ORDER BY m.seq",
        )?;
        let rows = stmt.query_map(params![session], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?;
        let mut out = Vec::new();
        for row in rows {
            let (seq, json) = row?;
            let message =
                serde_json::from_str(&json).with_context(|| format!("message {seq} of session {session} is unreadable"))?;
            out.push((seq, message));
        }
        Ok(out)
    }

    /// Remember that the tool result stored as message `seq` was an error or a refusal, so
    /// the transcript does not show it as done. The message itself is left as it was sent.
    pub fn mark_failed(&self, session: &str, seq: i64) -> Result<()> {
        self.conn().execute("UPDATE messages SET failed = 1 WHERE session = ?1 AND seq = ?2", params![session, seq])?;
        Ok(())
    }

    /// True when this start added origins to a database from before they were kept. Only
    /// then may [`Store::adopt_channel_session`] be used.
    pub fn origin_was_added(&self) -> bool {
        self.origin_added
    }

    /// Give a session from before origins were kept the channel it belongs to. The caller
    /// knows it from the channel's own session file. A session that already has another
    /// origin keeps it. True when the session was relabelled.
    pub fn adopt_channel_session(&self, session: &str, channel: &str) -> Result<bool> {
        let changed = self.conn().execute(
            "UPDATE sessions SET origin = ?2 WHERE id = ?1 AND origin = ?3",
            params![session, Origin::Channel(channel.to_string()).label(), omakai_core::proto::ORIGIN_DESKTOP],
        )?;
        Ok(changed == 1)
    }

    /// Move the cut point forward (compaction). It never moves back.
    pub fn set_cut(&self, session: &str, seq: i64) -> Result<()> {
        let changed = self
            .conn()
            .execute("UPDATE sessions SET cut_seq = MAX(cut_seq, ?2) WHERE id = ?1", params![session, seq])?;
        if changed == 0 {
            bail!("session {session} does not exist");
        }
        Ok(())
    }

    /// Read the tool-screenshot compaction watermark for `session`.
    pub fn image_cut(&self, session: &str) -> Result<i64> {
        let seq = self
            .conn()
            .query_row("SELECT image_cut_seq FROM sessions WHERE id = ?1", params![session], |r| r.get(0))
            .optional()?;
        seq.ok_or_else(|| anyhow!("session {session} does not exist"))
    }

    /// Move the tool-screenshot compaction watermark forward. It never moves back.
    pub fn set_image_cut(&self, session: &str, seq: i64) -> Result<()> {
        let changed = self.conn().execute(
            "UPDATE sessions SET image_cut_seq = MAX(image_cut_seq, ?2) WHERE id = ?1",
            params![session, seq],
        )?;
        if changed == 0 {
            bail!("session {session} does not exist");
        }
        Ok(())
    }

    /// Read the non-vision image-omission watermark for `session`.
    pub fn no_vision_cut(&self, session: &str) -> Result<i64> {
        let seq = self
            .conn()
            .query_row("SELECT no_vision_cut_seq FROM sessions WHERE id = ?1", params![session], |r| r.get(0))
            .optional()?;
        seq.ok_or_else(|| anyhow!("session {session} does not exist"))
    }

    /// Move the non-vision image-omission watermark forward. It never moves back.
    pub fn set_no_vision_cut(&self, session: &str, seq: i64) -> Result<()> {
        let changed = self.conn().execute(
            "UPDATE sessions SET no_vision_cut_seq = MAX(no_vision_cut_seq, ?2) WHERE id = ?1",
            params![session, seq],
        )?;
        if changed == 0 {
            bail!("session {session} does not exist");
        }
        Ok(())
    }

    /// Most recently used sessions first: the ones started at the desktop, or with `all`
    /// also the ones channels, triggers and sub-agents started.
    pub fn list(&self, limit: u32, all: bool) -> Result<Vec<SessionInfo>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT s.id, s.title, s.updated_at,
                    (SELECT COUNT(*) FROM messages m
                     WHERE m.session = s.id
                       AND m.role = 'user'
                       AND COALESCE(json_extract(m.json, '$.content'), '') != ?4),
                    s.origin,
                    s.space
             FROM sessions s WHERE ?2 OR s.origin = ?3 ORDER BY s.updated_at DESC, s.rowid DESC LIMIT ?1",
        )?;
        let rows = stmt.query_map(
            params![limit, all, omakai_core::proto::ORIGIN_DESKTOP, TOOL_SCREENSHOT_TEXT],
            |r| {
                Ok(SessionInfo {
                    id: r.get(0)?,
                    title: r.get(1)?,
                    updated_at: r.get::<_, i64>(2)? / 1000,
                    turns: r.get(3)?,
                    origin: r.get(4)?,
                    space: r.get(5)?,
                })
            },
        )?;
        rows.collect::<rusqlite::Result<Vec<_>>>().map_err(Into::into)
    }

    /// The whole conversation for display, including turns dropped by compaction.
    /// A tool call and its result are one `tool` entry: the arguments, then the result.
    pub fn transcript(&self, session: &str) -> Result<(SessionInfo, Vec<TranscriptEntry>)> {
        let record = self
            .session(session)?
            .ok_or_else(|| anyhow!("Session {session} was not found. List sessions with: omakai sessions"))?;
        let mut entries = Vec::new();
        let mut calls: HashMap<String, (String, String)> = HashMap::new();
        let mut turns = 0;
        let failed: std::collections::HashSet<i64> = {
            let conn = self.conn();
            let mut stmt = conn.prepare("SELECT seq FROM messages WHERE session = ?1 AND failed = 1")?;
            stmt.query_map(params![session], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?
        };
        for (seq, m) in self.messages(session, 0)? {
            match m.role {
                Role::System => {}
                Role::User => {
                    if is_synthetic_tool_screenshot(&m) {
                        continue;
                    }
                    turns += 1;
                    let clean = prompt::strip_context(&m.content);
                    let mut badges = Vec::new();
                    match m.images.len() {
                        0 => {}
                        1 => badges.push("[Image]".to_string()),
                        n => badges.push(format!("[{n} Images]")),
                    }
                    match m.audio.len() {
                        0 => {}
                        1 => badges.push("[Audio]".to_string()),
                        n => badges.push(format!("[{n} Audio]")),
                    }
                    let text = if badges.is_empty() {
                        clean.to_string()
                    } else if clean.trim().is_empty() {
                        badges.join(" ")
                    } else {
                        format!("{} {clean}", badges.join(" "))
                    };
                    entries.push(TranscriptEntry {
                        role: "user".into(),
                        text,
                        tool: None,
                        failed: false,
                    });
                }
                Role::Assistant => {
                    if !m.content.trim().is_empty() {
                        entries.push(TranscriptEntry { role: "assistant".into(), text: m.content, tool: None, failed: false });
                    }
                    for c in m.tool_calls {
                        calls.insert(c.id, (c.name, c.arguments));
                    }
                }
                Role::Tool => {
                    let (name, arguments) = m.tool_call_id.and_then(|id| calls.remove(&id)).unwrap_or_default();
                    entries.push(TranscriptEntry {
                        role: "tool".into(),
                        text: cut_chars(&format!("{}\n{}", call_summary(&arguments), m.content), TRANSCRIPT_TOOL_CHARS),
                        tool: Some(name).filter(|n| !n.is_empty()),
                        failed: failed.contains(&seq),
                    });
                }
            }
        }
        let info = SessionInfo {
            id: record.id,
            title: record.title,
            updated_at: record.updated_at,
            turns,
            origin: record.origin,
            space: record.space,
        };
        Ok((info, entries))
    }
}
