//! The connection to `omakaid`: send a `Request`, read `Frame`s.

use std::fmt;
use std::io::ErrorKind;

use anyhow::{Context, Result, anyhow};
use omakai_proto::{Call, ErrorBody, Event, Frame, Reply, Request, SkillInfo, encode, paths};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::net::UnixStream;
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};

pub const NOT_RUNNING: &str = "omakaid is not running. Start it with: omakai daemon start";
pub const LOST: &str = "Lost the connection to omakaid. Check it with: omakai daemon status";

/// An error the daemon answered with, or one about reaching it. `code` is machine readable.
#[derive(Debug)]
pub struct DaemonError {
    pub code: String,
    pub message: String,
}

impl DaemonError {
    pub fn new(code: &str, message: impl Into<String>) -> Self {
        Self { code: code.into(), message: message.into() }
    }
}

impl From<ErrorBody> for DaemonError {
    fn from(e: ErrorBody) -> Self {
        Self { code: e.code, message: e.message }
    }
}

impl fmt::Display for DaemonError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for DaemonError {}

pub struct Client {
    writer: OwnedWriteHalf,
    lines: Lines<BufReader<OwnedReadHalf>>,
    next_id: u64,
}

impl Client {
    pub async fn connect() -> Result<Self> {
        let path = paths::socket();
        match UnixStream::connect(&path).await {
            Ok(stream) => {
                let (read, writer) = stream.into_split();
                Ok(Self { writer, lines: BufReader::new(read).lines(), next_id: 1 })
            }
            Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::ConnectionRefused) => {
                Err(DaemonError::new("daemon_down", NOT_RUNNING).into())
            }
            Err(e) => Err(DaemonError::new(
                "daemon_down",
                format!("Cannot reach omakaid at {}: {e}. Check it with: omakai daemon status", path.display()),
            )
            .into()),
        }
    }

    /// Send a call under a fresh id and return that id.
    pub async fn send(&mut self, call: Call) -> Result<u64> {
        let id = self.next_id;
        self.next_id += 1;
        self.send_request(&Request { id, call }).await?;
        Ok(id)
    }

    /// Send a request whose id the caller chose.
    pub async fn send_request(&mut self, request: &Request) -> Result<()> {
        self.writer.write_all(encode(request).as_bytes()).await.map_err(|_| anyhow!(DaemonError::new("daemon_down", LOST)))
    }

    /// The next frame, or `None` when the daemon closed the connection. Cancel safe.
    pub async fn next_frame(&mut self) -> Result<Option<Frame>> {
        loop {
            let Some(line) = self.lines.next_line().await.context("Reading from omakaid failed")? else {
                return Ok(None);
            };
            if let Some(frame) = parse_frame(&line) {
                return Ok(Some(frame));
            }
        }
    }

    /// Run one call to its end, handing every event of that call to `on_event`.
    pub async fn call_with(&mut self, call: Call, mut on_event: impl FnMut(Event)) -> Result<Reply> {
        let id = self.send(call).await?;
        loop {
            match self.next_frame().await? {
                None => return Err(DaemonError::new("daemon_down", LOST).into()),
                Some(Frame::Event { id: got, event }) if got == id => on_event(event),
                Some(Frame::Result { id: got, result }) if got == id => return Ok(result),
                Some(Frame::Error { id: got, error }) if got == id => return Err(DaemonError::from(error).into()),
                Some(_) => {}
            }
        }
    }

    pub async fn call(&mut self, call: Call) -> Result<Reply> {
        self.call_with(call, |_| {}).await
    }
}

/// Parse one line. Events this client does not know are skipped; an unknown *final* frame
/// becomes an error so the caller never waits forever.
fn parse_frame(line: &str) -> Option<Frame> {
    if line.trim().is_empty() {
        return None;
    }
    if let Ok(frame) = serde_json::from_str::<Frame>(line) {
        return Some(frame);
    }
    let value: serde_json::Value = serde_json::from_str(line).ok()?;
    let id = value.get("id")?.as_u64()?;
    if value.get("result").is_some() || value.get("error").is_some() {
        let message = "omakaid sent a reply this omakai does not understand. Update omakai to the daemon's version.";
        return Some(Frame::Error { id, error: ErrorBody { code: "protocol".into(), message: message.into() } });
    }
    None
}

/// What a reply was expected to be, for the "wrong reply" error.
/// Every skill in a `Reply::Skills`, by name. The daemon sends the disabled ones in a field of
/// their own, so that a client older than that field does not take them for skills in use.
pub fn all_skills(mut skills: Vec<SkillInfo>, disabled: Vec<SkillInfo>) -> Vec<SkillInfo> {
    skills.extend(disabled.into_iter().map(|s| SkillInfo { enabled: false, ..s }));
    skills.sort_by(|a, b| a.name.cmp(&b.name));
    skills
}

pub fn unexpected(reply: &Reply) -> anyhow::Error {
    anyhow!("omakaid sent an unexpected reply ({}). Update omakai to the daemon's version.", reply_name(reply))
}

fn reply_name(reply: &Reply) -> &'static str {
    match reply {
        Reply::Ok => "ok",
        Reply::Status { .. } => "status",
        Reply::Turn { .. } => "turn",
        Reply::Sessions { .. } => "sessions",
        Reply::Sites { .. } => "sites",
        Reply::Transcript { .. } => "transcript",
        Reply::Audit { .. } => "audit",
        Reply::Models { .. } => "models",
        Reply::Model { .. } => "model",
        Reply::McpServers { .. } => "mcp_servers",
        Reply::McpSecrets { .. } => "mcp_secrets",
        Reply::McpSecretCleared { .. } => "mcp_secret_cleared",
        Reply::Skills { .. } => "skills",
        Reply::Skill { .. } => "skill",
        Reply::Channels { .. } => "channels",
        Reply::Transcribed { .. } => "transcribed",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_frames_parse() {
        let frame = Frame::Event { id: 3, event: Event::TextDelta { text: "a".into() } };
        assert_eq!(parse_frame(encode(&frame).trim()), Some(frame));
    }

    #[test]
    fn unknown_events_are_skipped_but_unknown_results_end_the_call() {
        assert_eq!(parse_frame(r#"{"id":1,"event":{"type":"from_the_future"}}"#), None);
        assert_eq!(parse_frame("not json"), None);
        assert_eq!(parse_frame(""), None);
        let Some(Frame::Error { id: 1, error }) = parse_frame(r#"{"id":1,"result":{"type":"from_the_future"}}"#) else {
            panic!("expected an error frame");
        };
        assert_eq!(error.code, "protocol");
    }
}
