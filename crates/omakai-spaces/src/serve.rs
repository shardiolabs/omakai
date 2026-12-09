//! Loopback-only (`127.0.0.1`) static HTTP server for Space artifacts.
//!
//! Supports two modes:
//! - **Multi-space daemon mode** ([`ArtifactServer::start_spaces`]): hosted automatically by
//!   `omakaid` on `127.0.0.1:0` and serves `/spaces/<space>/<filename>` for every Space, so
//!   HTML artifacts opened from chat or the bar widget can call `fetch("./data.json")`,
//!   load `./styles.css` or `./diagram.svg`, and keep working even after the terminal closes.
//! - **Single-space mode** ([`ArtifactServer::start`]): serves one Space's `artifacts/`
//!   directory at `/<filename>`.
//!
//! Security properties:
//! - Binds strictly to `127.0.0.1` (never exposed on LAN).
//! - Serves only `GET` and `HEAD` requests for top-level non-dot files inside `artifacts/`.
//! - Rejects `..`, nested paths, dotfiles (`.meta`, `.history`), invalid space slugs, and
//!   symlinks escaping that Space's `artifacts/` directory.

use crate::open::open_editor;
use crate::store::{Spaces, check_slug};
use anyhow::{Context, Result};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;

#[derive(Clone)]
enum ServerRoot {
    SingleSpace(PathBuf),
    AllSpaces(PathBuf),
}

/// A running loopback HTTP server for Space artifacts.
/// Dropping the handle aborts the background accept loop.
pub struct ArtifactServer {
    addr: SocketAddr,
    task: JoinHandle<()>,
}

impl ArtifactServer {
    /// Serve one Space's `artifacts/` directory at `http://127.0.0.1:<port>/<filename>`.
    pub async fn start(artifacts_dir: PathBuf, port: u16) -> Result<Self> {
        let root = std::fs::canonicalize(&artifacts_dir)
            .with_context(|| format!("cannot resolve artifacts directory {}", artifacts_dir.display()))?;
        Self::spawn(ServerRoot::SingleSpace(root), port).await
    }

    /// Serve every Space under `spaces_root` at `http://127.0.0.1:<port>/spaces/<space>/<filename>`.
    /// Creates `spaces_root` if it does not exist yet so `omakaid` can start it unconditionally.
    pub async fn start_spaces(spaces_root: PathBuf, port: u16) -> Result<Self> {
        std::fs::create_dir_all(&spaces_root)
            .with_context(|| format!("cannot create spaces directory {}", spaces_root.display()))?;
        let root = std::fs::canonicalize(&spaces_root)
            .with_context(|| format!("cannot resolve spaces directory {}", spaces_root.display()))?;
        Self::spawn(ServerRoot::AllSpaces(root), port).await
    }

    async fn spawn(mode: ServerRoot, port: u16) -> Result<Self> {
        let listener = TcpListener::bind(("127.0.0.1", port))
            .await
            .with_context(|| format!("cannot bind artifact server on 127.0.0.1:{port}"))?;
        let addr = listener.local_addr()?;
        let task = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else { break };
                let mode = mode.clone();
                tokio::spawn(async move {
                    let _ = handle_connection(stream, &mode).await;
                });
            }
        });
        Ok(Self { addr, task })
    }

    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    pub fn base_url(&self) -> String {
        format!("http://{}", self.addr)
    }

    /// URL in single-space mode (`http://127.0.0.1:<port>/<filename>`).
    pub fn artifact_url(&self, filename: &str) -> String {
        format!("http://{}/{}", self.addr, filename.trim_start_matches('/'))
    }

    /// URL in multi-space daemon mode (`http://127.0.0.1:<port>/spaces/<space>/<filename>`).
    pub fn space_artifact_url(&self, space: &str, filename: &str) -> String {
        format!("http://{}/spaces/{}/{}", self.addr, space, filename.trim_start_matches('/'))
    }

    /// Chromeless integrated viewer URL (`http://127.0.0.1:<port>/view/<space>/<filename>`).
    pub fn viewer_url(&self, space: &str, filename: &str) -> String {
        format!("http://{}/view/{}/{}", self.addr, space, filename.trim_start_matches('/'))
    }
}

impl Drop for ArtifactServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn handle_connection(mut stream: TcpStream, mode: &ServerRoot) -> Result<()> {
    let mut buf = vec![0u8; 8192];
    let n = tokio::time::timeout(std::time::Duration::from_secs(5), stream.read(&mut buf))
        .await
        .ok()
        .and_then(|r| r.ok())
        .unwrap_or(0);
    if n == 0 {
        return Ok(());
    }
    let req = String::from_utf8_lossy(&buf[..n]);
    let Some(first_line) = req.lines().next() else {
        write_response(&mut stream, "400 Bad Request", "text/plain; charset=utf-8", b"bad request", false).await?;
        return Ok(());
    };
    let mut parts = first_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let raw_target = parts.next().unwrap_or("/");
    let head_only = match method {
        "GET" => false,
        "HEAD" => true,
        "POST" => false,
        _ => {
            write_response(&mut stream, "405 Method Not Allowed", "text/plain; charset=utf-8", b"method not allowed", false)
                .await?;
            return Ok(());
        }
    };

    let path_only = raw_target.split(['?', '#']).next().unwrap_or("/");
    let rel = percent_decode(path_only.trim_start_matches('/'));
    if rel.contains('\\') || rel.contains('\0') {
        write_response(&mut stream, "403 Forbidden", "text/plain; charset=utf-8", b"forbidden", head_only).await?;
        return Ok(());
    }

    if method == "POST" {
        return handle_post(&mut stream, mode, &rel, &req).await;
    }

    match mode {
        ServerRoot::SingleSpace(root) => serve_from_artifacts_dir(&mut stream, root, &rel, None, head_only).await,
        ServerRoot::AllSpaces(spaces_root) => serve_all_spaces(&mut stream, spaces_root, &rel, head_only).await,
    }
}

/// Loopback-only `POST /api/edit/<space>/<file>` to launch an external editor for an artifact.
async fn handle_post(stream: &mut TcpStream, mode: &ServerRoot, rel: &str, raw_req: &str) -> Result<()> {
    // Reject cross-origin POSTs from unrelated websites (CSRF protection on loopback).
    for line in raw_req.lines().skip(1) {
        if line.is_empty() {
            break;
        }
        if let Some((k, v)) = line.split_once(':')
            && k.eq_ignore_ascii_case("origin")
            && !v.trim().starts_with("http://127.0.0.1:")
        {
            return write_response(stream, "403 Forbidden", "text/plain; charset=utf-8", b"forbidden origin", false).await;
        }
    }
    let ServerRoot::AllSpaces(spaces_root) = mode else {
        return write_response(stream, "405 Method Not Allowed", "text/plain; charset=utf-8", b"method not allowed", false).await;
    };
    let Some(after) = rel.strip_prefix("api/edit/") else {
        return write_response(stream, "404 Not Found", "text/plain; charset=utf-8", b"not found", false).await;
    };
    let Some((space, file)) = after.split_once('/') else {
        return write_response(stream, "400 Bad Request", "text/plain; charset=utf-8", b"bad request", false).await;
    };
    if check_slug(space).is_err() || file.is_empty() || file.contains('/') || file.starts_with('.') {
        return write_response(stream, "403 Forbidden", "text/plain; charset=utf-8", b"forbidden", false).await;
    }
    let artifacts_dir = spaces_root.join(space).join("artifacts");
    let Ok(canonical_dir) = std::fs::canonicalize(&artifacts_dir) else {
        return write_response(stream, "404 Not Found", "text/plain; charset=utf-8", b"not found", false).await;
    };
    let Ok(canonical_file) = std::fs::canonicalize(canonical_dir.join(file)) else {
        return write_response(stream, "404 Not Found", "text/plain; charset=utf-8", b"not found", false).await;
    };
    if !canonical_dir.starts_with(spaces_root) || !canonical_file.starts_with(&canonical_dir) || !canonical_file.is_file() {
        return write_response(stream, "403 Forbidden", "text/plain; charset=utf-8", b"forbidden", false).await;
    }
    match open_editor(&canonical_file.display().to_string()) {
        Ok(via) => {
            let body = serde_json::to_vec(&serde_json::json!({ "ok": true, "via": via }))?;
            write_response(stream, "200 OK", "application/json; charset=utf-8", &body, false).await
        }
        Err(e) => {
            let body = serde_json::to_vec(&serde_json::json!({ "ok": false, "error": format!("{e:#}") }))?;
            write_response(stream, "500 Internal Server Error", "application/json; charset=utf-8", &body, false).await
        }
    }
}

async fn serve_all_spaces(stream: &mut TcpStream, spaces_root: &Path, rel: &str, head_only: bool) -> Result<()> {
    if rel.is_empty() || rel == "spaces" || rel == "spaces/" {
        let html = render_spaces_index(spaces_root);
        return write_response(stream, "200 OK", "text/html; charset=utf-8", html.as_bytes(), head_only).await;
    }
    if let Some(after) = rel.strip_prefix("api/diff/") {
        let Some((space, file)) = after.split_once('/') else {
            return write_response(stream, "400 Bad Request", "text/plain; charset=utf-8", b"bad request", head_only).await;
        };
        if check_slug(space).is_err() || file.is_empty() || file.contains('/') || file.starts_with('.') {
            return write_response(stream, "403 Forbidden", "text/plain; charset=utf-8", b"forbidden", head_only).await;
        }
        let store = Spaces::new(spaces_root.to_path_buf());
        match store.diff_artifact(space, file, None, None) {
            Ok(diff) => return write_response(stream, "200 OK", "text/plain; charset=utf-8", diff.as_bytes(), head_only).await,
            Err(_) => return write_response(stream, "404 Not Found", "text/plain; charset=utf-8", b"not found", head_only).await,
        }
    }
    if let Some(after) = rel.strip_prefix("api/spaces/") {
        let space = after.trim_end_matches('/');
        if check_slug(space).is_err() {
            return write_response(stream, "403 Forbidden", "text/plain; charset=utf-8", b"forbidden", head_only).await;
        }
        let store = Spaces::new(spaces_root.to_path_buf());
        let Some(detail) = store.get_space(space)? else {
            return write_response(stream, "404 Not Found", "application/json; charset=utf-8", b"{\"error\":\"not found\"}", head_only).await;
        };
        let body = serde_json::to_vec(&serde_json::json!({
            "space": detail.info,
            "instructions": detail.instructions,
            "artifacts": detail.artifacts,
        }))?;
        return write_response(stream, "200 OK", "application/json; charset=utf-8", &body, head_only).await;
    }
    if let Some(after) = rel.strip_prefix("view/") {
        let (space, file_rel) = match after.split_once('/') {
            Some((s, f)) => (s, f),
            None => (after, ""),
        };
        if check_slug(space).is_err() {
            return write_response(stream, "403 Forbidden", "text/plain; charset=utf-8", b"forbidden", head_only).await;
        }
        if !file_rel.is_empty() && (file_rel.contains('/') || file_rel.starts_with('.')) {
            return write_response(stream, "403 Forbidden", "text/plain; charset=utf-8", b"forbidden", head_only).await;
        }
        let html = render_viewer_shell(space, file_rel);
        return write_response(stream, "200 OK", "text/html; charset=utf-8", html.as_bytes(), head_only).await;
    }
    let Some(after) = rel.strip_prefix("spaces/") else {
        return write_response(stream, "404 Not Found", "text/plain; charset=utf-8", b"not found", head_only).await;
    };
    let (space, file_rel) = match after.split_once('/') {
        Some((s, f)) => (s, f),
        None => (after, ""),
    };
    if check_slug(space).is_err() {
        return write_response(stream, "403 Forbidden", "text/plain; charset=utf-8", b"forbidden", head_only).await;
    }
    let artifacts_dir = spaces_root.join(space).join("artifacts");
    let Ok(canonical_dir) = std::fs::canonicalize(&artifacts_dir) else {
        return write_response(stream, "404 Not Found", "text/plain; charset=utf-8", b"not found", head_only).await;
    };
    if !canonical_dir.starts_with(spaces_root) {
        return write_response(stream, "403 Forbidden", "text/plain; charset=utf-8", b"forbidden", head_only).await;
    }
    serve_from_artifacts_dir(stream, &canonical_dir, file_rel, Some(space), head_only).await
}

async fn serve_from_artifacts_dir(
    stream: &mut TcpStream,
    root: &Path,
    rel: &str,
    space_prefix: Option<&str>,
    head_only: bool,
) -> Result<()> {
    if rel.is_empty() {
        let html = render_index(root, space_prefix);
        return write_response(stream, "200 OK", "text/html; charset=utf-8", html.as_bytes(), head_only).await;
    }
    // Only allow direct, non-dot filenames inside `artifacts/` (blocks `.meta`, `.history`, `..`, subdirs).
    if rel.contains('/') || rel.contains('\\') || rel.starts_with('.') || rel.contains('\0') {
        return write_response(stream, "403 Forbidden", "text/plain; charset=utf-8", b"forbidden", head_only).await;
    }

    let candidate = root.join(rel);
    let Ok(canonical) = std::fs::canonicalize(&candidate) else {
        return write_response(stream, "404 Not Found", "text/plain; charset=utf-8", b"not found", head_only).await;
    };
    // Guard against symlinks pointing outside this Space's artifacts directory.
    if !canonical.starts_with(root) || !canonical.is_file() {
        return write_response(stream, "403 Forbidden", "text/plain; charset=utf-8", b"forbidden", head_only).await;
    }

    let body = tokio::fs::read(&canonical).await?;
    let mime = content_type_for(&canonical);
    write_response(stream, "200 OK", mime, &body, head_only).await
}

async fn write_response(
    stream: &mut TcpStream,
    status: &str,
    content_type: &str,
    body: &[u8],
    head_only: bool,
) -> Result<()> {
    let header = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(header.as_bytes()).await?;
    if !head_only {
        stream.write_all(body).await?;
    }
    stream.flush().await?;
    Ok(())
}

fn content_type_for(path: &Path) -> &'static str {
    match path.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase().as_str() {
        "html" | "htm" => "text/html; charset=utf-8",
        "json" => "application/json; charset=utf-8",
        "js" | "mjs" => "application/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "svg" => "image/svg+xml",
        "csv" => "text/csv; charset=utf-8",
        "md" | "markdown" => "text/markdown; charset=utf-8",
        "yaml" | "yml" => "text/yaml; charset=utf-8",
        "toml" => "text/plain; charset=utf-8",
        _ => "text/plain; charset=utf-8",
    }
}

fn render_spaces_index(spaces_root: &Path) -> String {
    let mut names = Vec::new();
    if let Ok(rd) = std::fs::read_dir(spaces_root) {
        for entry in rd.flatten() {
            if entry.path().is_dir()
                && let Some(name) = entry.file_name().to_str()
                && check_slug(name).is_ok()
            {
                names.push(name.to_string());
            }
        }
    }
    names.sort();
    let items: String = names
        .iter()
        .map(|s| {
            let e = html_escape(s);
            format!("<li><a href=\"/spaces/{e}/\">{e}</a></li>")
        })
        .collect();
    format!(
        "<!doctype html><meta charset=\"utf-8\"><title>Omakai Spaces</title>\
         <style>body{{font-family:system-ui,sans-serif;max-width:640px;margin:2rem auto;padding:0 1rem;}}li{{margin:.4rem 0;}}</style>\
         <h1>Omakai Spaces</h1><ul>{items}</ul>"
    )
}

fn render_index(root: &Path, space_prefix: Option<&str>) -> String {
    let mut files = Vec::new();
    if let Ok(rd) = std::fs::read_dir(root) {
        for entry in rd.flatten() {
            if entry.path().is_file()
                && let Some(name) = entry.file_name().to_str()
                && !name.starts_with('.')
            {
                files.push(name.to_string());
            }
        }
    }
    files.sort();
    let base = match space_prefix {
        Some(sp) => format!("/spaces/{}/", html_escape(sp)),
        None => "/".to_string(),
    };
    let items: String = files
        .iter()
        .map(|f| {
            let escaped = html_escape(f);
            format!("<li><a href=\"{base}{escaped}\">{escaped}</a></li>")
        })
        .collect();
    let title = space_prefix.map(|s| format!("Space: {}", html_escape(s))).unwrap_or_else(|| "Space Artifacts".into());
    format!(
        "<!doctype html><meta charset=\"utf-8\"><title>{title}</title>\
         <style>body{{font-family:system-ui,sans-serif;max-width:640px;margin:2rem auto;padding:0 1rem;}}li{{margin:.4rem 0;}}</style>\
         <h1>{title}</h1><ul>{items}</ul>"
    )
}

fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

/// Unified right-side Preview Panel served at `/view/<space>/<file>`.
///
/// Handles every artifact type natively with a `Preview | Code | Diff` mode toggle and an `Edit`
/// button for external editors — no browser navigation chrome:
/// - HTML / SVG: live same-origin iframe (`fetch("./data.json")` works) + Code + Diff
/// - Markdown (`.md`): rendered Markdown preview + Code + Diff
/// - CSV (`.csv`): formatted interactive table preview + Code + Diff
/// - JSON / code / text: syntax-highlighted JSON / code viewer + Diff + external Editor
fn render_viewer_shell(space: &str, initial_file: &str) -> String {
    let sp_esc = html_escape(space);
    let sp_json = serde_json::to_string(space).unwrap_or_else(|_| "\"\"".into());
    let file_json = serde_json::to_string(initial_file).unwrap_or_else(|_| "\"\"".into());
    format!(
        r#"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8" />
<title>Omakai · {sp_esc}</title>
<style>
  * {{ box-sizing: border-box; }}
  html, body {{
    margin: 0; padding: 0; width: 100%; height: 100%;
    background: #181825; color: #cdd6f4;
    font-family: system-ui, -apple-system, sans-serif;
    overflow: hidden;
  }}
  .shell {{ display: flex; flex-direction: column; width: 100%; height: 100%; }}
  .topbar {{
    height: 42px; flex-shrink: 0;
    display: flex; align-items: center; justify-content: space-between; gap: 10px;
    padding: 0 12px;
    background: #1e1e2e; border-bottom: 1px solid #313244;
    font-size: 12px;
  }}
  .left {{ display: flex; align-items: center; gap: 7px; overflow-x: auto; scrollbar-width: none; min-width: 0; }}
  .right {{ display: flex; align-items: center; gap: 6px; flex-shrink: 0; }}
  .space-pill {{
    font-family: ui-monospace, monospace; font-weight: 700; color: #89dceb;
    background: rgba(137,220,235,0.1); border: 1px solid rgba(137,220,235,0.35);
    padding: 3px 9px; border-radius: 999px; white-space: nowrap;
  }}
  .tabs {{ display: flex; align-items: center; gap: 5px; }}
  .tab {{
    appearance: none; border: 1px solid #313244; background: #181825; color: #a6adc8;
    font-family: ui-monospace, monospace; font-size: 11.5px;
    padding: 4px 9px; border-radius: 7px; cursor: pointer; white-space: nowrap;
    transition: border-color 120ms, color 120ms, background 120ms;
  }}
  .tab:hover {{ color: #cdd6f4; border-color: #585b70; }}
  .tab.active {{
    color: #cdd6f4; border-color: #89dceb; background: #24273a; font-weight: 600;
  }}
  .tab .ver {{ color: #89b4fa; margin-left: 4px; font-size: 10.5px; }}
  .seg {{
    display: inline-flex; border: 1px solid #313244; border-radius: 7px; overflow: hidden; background: #181825;
  }}
  .seg button {{
    appearance: none; border: 0; background: transparent; color: #a6adc8;
    font-family: inherit; font-size: 11px; padding: 4px 8px; cursor: pointer;
  }}
  .seg button:hover {{ color: #cdd6f4; }}
  .seg button.active {{ background: #313244; color: #cdd6f4; font-weight: 600; }}
  .edit-btn {{
    appearance: none; border: 1px solid #313244; background: #181825; color: #cdd6f4;
    font-family: inherit; font-size: 11px; padding: 4px 9px; border-radius: 7px; cursor: pointer;
  }}
  .edit-btn:hover {{ border-color: #89b4fa; color: #89b4fa; }}
  .dot {{ width: 7px; height: 7px; border-radius: 50%; background: #a6e3a1; }}
  .stage {{ flex: 1; position: relative; width: 100%; overflow: hidden; background: #181825; }}
  iframe {{ width: 100%; height: 100%; border: 0; display: none; background: #181825; }}
  .pane {{
    width: 100%; height: 100%; overflow: auto; padding: 20px 24px; display: none;
  }}
  .code-view {{
    margin: 0; font-family: ui-monospace, SFMono-Regular, Menlo, monospace;
    font-size: 12.5px; line-height: 1.6; white-space: pre-wrap; word-break: break-word;
  }}
  .md h1 {{ font-size: 20px; color: #89dceb; margin: 0 0 12px; border-bottom: 1px solid #313244; padding-bottom: 6px; }}
  .md h2 {{ font-size: 16px; color: #89b4fa; margin: 18px 0 8px; }}
  .md h3 {{ font-size: 14px; color: #cba6f7; margin: 14px 0 6px; }}
  .md p {{ margin: 0 0 10px; line-height: 1.6; }}
  .md ul {{ margin: 0 0 12px; padding-left: 20px; }}
  .md li {{ margin: 4px 0; line-height: 1.5; }}
  .md code {{ background: #1e1e2e; border: 1px solid #313244; padding: 1px 5px; border-radius: 4px; font-family: ui-monospace, monospace; font-size: 12px; }}
  .md pre {{ background: #1e1e2e; border: 1px solid #313244; padding: 12px 14px; border-radius: 8px; overflow-x: auto; font-family: ui-monospace, monospace; font-size: 12px; }}
  .md .chk-done {{ color: #a6e3a1; }}
  .csv-wrap {{ overflow: auto; border: 1px solid #313244; border-radius: 8px; }}
  table.csv {{ width: 100%; border-collapse: collapse; font-size: 12.5px; }}
  table.csv th {{ position: sticky; top: 0; background: #1e1e2e; color: #89dceb; text-align: left; padding: 8px 10px; border-bottom: 1px solid #313244; }}
  table.csv td {{ padding: 7px 10px; border-bottom: 1px solid #24273a; }}
  table.csv tr:nth-child(even) td {{ background: rgba(49,50,68,0.25); }}
  .jk {{ color: #89b4fa; }} .js {{ color: #a6e3a1; }} .jn {{ color: #fab387; }} .jb {{ color: #cba6f7; }}
  .d-add {{ color: #a6e3a1; display: block; }} .d-del {{ color: #f38ba8; display: block; }} .d-hdr {{ color: #7f849c; display: block; }}
</style>
</head>
<body>
<div class="shell">
  <div class="topbar">
    <div class="left">
      <span class="space-pill">◆ {sp_esc}</span>
      <div class="tabs" id="tabs"></div>
    </div>
    <div class="right">
      <div class="seg" id="mode-seg">
        <button data-mode="preview" class="active">Preview</button>
        <button data-mode="code">Code</button>
        <button data-mode="diff">Diff</button>
      </div>
      <button class="edit-btn" id="edit-btn" title="Open in external editor">Edit ↗</button>
      <span class="dot" title="Live synced with Omakai"></span>
    </div>
  </div>
  <div class="stage">
    <iframe id="frame" title="Omakai Artifact"></iframe>
    <div class="pane" id="rich"></div>
    <div class="pane" id="codepane"><pre class="code-view" id="codeview"></pre></div>
  </div>
</div>
<script>
  const SPACE = {sp_json};
  let activeFile = {file_json};
  let viewMode = 'preview'; // 'preview' | 'code' | 'diff'
  let artifacts = [];
  let loadedSig = "";

  function fileOf(a) {{ return `${{a.name}}.${{a.format}}`; }}
  function esc(s) {{ return String(s).replace(/&/g,'&amp;').replace(/</g,'&lt;').replace(/>/g,'&gt;'); }}

  function renderMarkdown(md) {{
    const lines = md.replace(/\r/g,'').split('\n');
    let html = '', inList = false, inCode = false, codeBuf = [];
    const closeList = () => {{ if (inList) {{ html += '</ul>'; inList = false; }} }};
    const inline = s => esc(s).replace(/`([^`]+)`/g,'<code>$1</code>').replace(/\*\*([^*]+)\*\*/g,'<strong>$1</strong>');
    for (const line of lines) {{
      if (line.startsWith('```')) {{
        closeList();
        if (inCode) {{ html += `<pre>${{esc(codeBuf.join('\n'))}}</pre>`; codeBuf = []; inCode = false; }}
        else {{ inCode = true; }}
        continue;
      }}
      if (inCode) {{ codeBuf.push(line); continue; }}
      if (line.startsWith('### ')) {{ closeList(); html += `<h3>${{inline(line.slice(4))}}</h3>`; }}
      else if (line.startsWith('## ')) {{ closeList(); html += `<h2>${{inline(line.slice(3))}}</h2>`; }}
      else if (line.startsWith('# ')) {{ closeList(); html += `<h1>${{inline(line.slice(2))}}</h1>`; }}
      else if (/^\s*[-*]\s+\[[xX ]\]\s+/.test(line)) {{
        if (!inList) {{ html += '<ul>'; inList = true; }}
        const done = /^\s*[-*]\s+\[[xX]\]/.test(line);
        const body = line.replace(/^\s*[-*]\s+\[[xX ]\]\s+/, '');
        html += `<li class="${{done ? 'chk-done' : ''}}">${{done ? '☑ ' : '☐ '}}${{inline(body)}}</li>`;
      }} else if (/^\s*[-*]\s+/.test(line)) {{
        if (!inList) {{ html += '<ul>'; inList = true; }}
        html += `<li>${{inline(line.replace(/^\s*[-*]\s+/, ''))}}</li>`;
      }} else if (line.trim() === '') {{ closeList(); }}
      else {{ closeList(); html += `<p>${{inline(line)}}</p>`; }}
    }}
    closeList();
    return `<div class="md">${{html}}</div>`;
  }}

  function renderCsv(text) {{
    const rows = text.trim().split(/\r?\n/).map(r => r.split(','));
    if (!rows.length) return '<p>Empty CSV</p>';
    const head = rows[0].map(c => `<th>${{esc(c.trim())}}</th>`).join('');
    const body = rows.slice(1).map(r => `<tr>${{r.map(c => `<td>${{esc(c.trim())}}</td>`).join('')}}</tr>`).join('');
    return `<div class="csv-wrap"><table class="csv"><thead><tr>${{head}}</tr></thead><tbody>${{body}}</tbody></table></div>`;
  }}

  function highlightJson(text) {{
    try {{ text = JSON.stringify(JSON.parse(text), null, 2); }} catch (_) {{}}
    return esc(text).replace(/("(\\u[a-zA-Z0-9]{{4}}|\\[^u]|[^\\"])*"(\s*:)?|\b(true|false|null)\b|-?\d+(?:\.\d+)?(?:[eE][+-]?\d+)?)/g, m => {{
      if (/^"/.test(m)) return /:$/.test(m) ? `<span class="jk">${{m}}</span>` : `<span class="js">${{m}}</span>`;
      if (/true|false|null/.test(m)) return `<span class="jb">${{m}}</span>`;
      return `<span class="jn">${{m}}</span>`;
    }});
  }}

  function renderDiff(text) {{
    return text.split('\n').map(l => {{
      if (l.startsWith('+ ')) return `<span class="d-add">${{esc(l)}}</span>`;
      if (l.startsWith('- ')) return `<span class="d-del">${{esc(l)}}</span>`;
      if (l.startsWith('---') || l.startsWith('+++')) return `<span class="d-hdr">${{esc(l)}}</span>`;
      return `<span>${{esc(l)}}\n</span>`;
    }}).join('');
  }}

  function showOnly(which) {{
    document.getElementById('frame').style.display = which === 'frame' ? 'block' : 'none';
    document.getElementById('rich').style.display = which === 'rich' ? 'block' : 'none';
    document.getElementById('codepane').style.display = which === 'code' ? 'block' : 'none';
  }}

  function selectFile(fname, force) {{
    activeFile = fname;
    renderTabs();
    document.querySelectorAll('#mode-seg button').forEach(b => b.classList.toggle('active', b.dataset.mode === viewMode));
    const art = artifacts.find(a => fileOf(a) === fname);
    const sig = `${{viewMode}}:${{fname}}@${{art ? `${{art.version}}:${{art.updated_at}}:${{art.bytes}}` : ''}}`;
    if (!force && sig === loadedSig) return;
    loadedSig = sig;
    const rawUrl = `/spaces/${{encodeURIComponent(SPACE)}}/${{encodeURIComponent(fname)}}`;
    if (viewMode === 'diff') {{
      showOnly('code');
      fetch(`/api/diff/${{encodeURIComponent(SPACE)}}/${{encodeURIComponent(fname)}}`, {{ cache: 'no-store' }})
        .then(r => r.text())
        .then(txt => {{ document.getElementById('codeview').innerHTML = renderDiff(txt); }});
      return;
    }}
    if (viewMode === 'code') {{
      showOnly('code');
      fetch(rawUrl, {{ cache: 'no-store' }})
        .then(r => r.text())
        .then(txt => {{
          const el = document.getElementById('codeview');
          if (fname.endsWith('.json')) el.innerHTML = highlightJson(txt);
          else el.textContent = txt;
        }});
      return;
    }}
    // Preview mode: HTML/SVG in live iframe, Markdown rendered, CSV as table, JSON highlighted.
    if (fname.endsWith('.html') || fname.endsWith('.svg')) {{
      showOnly('frame');
      document.getElementById('frame').src = rawUrl;
    }} else if (fname.endsWith('.md')) {{
      showOnly('rich');
      fetch(rawUrl, {{ cache: 'no-store' }}).then(r => r.text()).then(txt => {{
        document.getElementById('rich').innerHTML = renderMarkdown(txt);
      }});
    }} else if (fname.endsWith('.csv')) {{
      showOnly('rich');
      fetch(rawUrl, {{ cache: 'no-store' }}).then(r => r.text()).then(txt => {{
        document.getElementById('rich').innerHTML = renderCsv(txt);
      }});
    }} else {{
      showOnly('code');
      fetch(rawUrl, {{ cache: 'no-store' }}).then(r => r.text()).then(txt => {{
        const el = document.getElementById('codeview');
        if (fname.endsWith('.json')) el.innerHTML = highlightJson(txt);
        else el.textContent = txt;
      }});
    }}
  }}

  function renderTabs() {{
    const el = document.getElementById('tabs');
    el.innerHTML = artifacts.map(a => {{
      const f = fileOf(a);
      const cls = f === activeFile ? 'tab active' : 'tab';
      return `<button class="${{cls}}" data-f="${{f}}">${{f}}<span class="ver">v${{a.version}}</span></button>`;
    }}).join('');
    el.querySelectorAll('button').forEach(btn => {{
      btn.addEventListener('click', () => selectFile(btn.dataset.f, true));
    }});
  }}

  document.querySelectorAll('#mode-seg button').forEach(btn => {{
    btn.addEventListener('click', () => {{ viewMode = btn.dataset.mode; if (activeFile) selectFile(activeFile, true); }});
  }});
  document.getElementById('edit-btn').addEventListener('click', () => {{
    if (!activeFile) return;
    fetch(`/api/edit/${{encodeURIComponent(SPACE)}}/${{encodeURIComponent(activeFile)}}`, {{ method: 'POST' }});
  }});

  async function poll() {{
    try {{
      const res = await fetch(`/api/spaces/${{encodeURIComponent(SPACE)}}`, {{ cache: 'no-store' }});
      if (!res.ok) return;
      const data = await res.json();
      artifacts = data.artifacts || [];
      if (!activeFile && artifacts.length > 0) {{
        const html = artifacts.find(a => a.format === 'html');
        activeFile = fileOf(html || artifacts[0]);
      }}
      renderTabs();
      if (activeFile) selectFile(activeFile, false);
    }} catch (_) {{}}
  }}
  poll();
  setInterval(poll, 750);
</script>
</body>
</html>"#
    )
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}
