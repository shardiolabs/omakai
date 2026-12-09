//! Loopback-only (`127.0.0.1`) static HTTP server for a single Space's `artifacts/` directory.
//!
//! Lets sibling artifacts inside a Space reach each other cleanly (e.g. `dashboard.html`
//! calling `fetch("./data.json")`, loading `./styles.css`, `./app.js`, or `./diagram.svg`)
//! without `file://` CORS failures, and sets `Cache-Control: no-store` so refreshing the
//! browser immediately picks up updates written by Omakai.
//!
//! Security properties:
//! - Binds strictly to `127.0.0.1` (never exposed on LAN).
//! - Serves only `GET` and `HEAD` requests for top-level non-dot files inside `artifacts/`.
//! - Rejects `..`, nested paths, dotfiles (`.meta`, `.history`), and symlinks escaping `artifacts/`.

use anyhow::{Context, Result};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;

/// A running loopback HTTP server for one Space's `artifacts/` directory.
/// Dropping the handle aborts the background accept loop.
pub struct ArtifactServer {
    addr: SocketAddr,
    task: JoinHandle<()>,
}

impl ArtifactServer {
    /// Start serving `artifacts_dir` on `127.0.0.1:<port>` (pass `0` for an ephemeral port).
    pub async fn start(artifacts_dir: PathBuf, port: u16) -> Result<Self> {
        let root = std::fs::canonicalize(&artifacts_dir)
            .with_context(|| format!("cannot resolve artifacts directory {}", artifacts_dir.display()))?;
        let listener = TcpListener::bind(("127.0.0.1", port))
            .await
            .with_context(|| format!("cannot bind artifact server on 127.0.0.1:{port}"))?;
        let addr = listener.local_addr()?;
        let task = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else { break };
                let root = root.clone();
                tokio::spawn(async move {
                    let _ = handle_connection(stream, &root).await;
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

    pub fn artifact_url(&self, filename: &str) -> String {
        format!("http://{}/{}", self.addr, filename.trim_start_matches('/'))
    }
}

impl Drop for ArtifactServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn handle_connection(mut stream: TcpStream, root: &Path) -> Result<()> {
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
        _ => {
            write_response(&mut stream, "405 Method Not Allowed", "text/plain; charset=utf-8", b"method not allowed", false)
                .await?;
            return Ok(());
        }
    };

    let path_only = raw_target.split(['?', '#']).next().unwrap_or("/");
    let rel = percent_decode(path_only.trim_start_matches('/'));

    // Directory listing index at `/`.
    if rel.is_empty() {
        let html = render_index(root);
        write_response(&mut stream, "200 OK", "text/html; charset=utf-8", html.as_bytes(), head_only).await?;
        return Ok(());
    }

    // Only allow direct, non-dot filenames inside `artifacts/` (blocks `.meta`, `.history`, `..`, subdirs).
    if rel.contains('/') || rel.contains('\\') || rel.starts_with('.') || rel.contains('\0') {
        write_response(&mut stream, "403 Forbidden", "text/plain; charset=utf-8", b"forbidden", head_only).await?;
        return Ok(());
    }

    let candidate = root.join(&rel);
    let Ok(canonical) = std::fs::canonicalize(&candidate) else {
        write_response(&mut stream, "404 Not Found", "text/plain; charset=utf-8", b"not found", head_only).await?;
        return Ok(());
    };
    // Guard against symlinks pointing outside this Space's artifacts directory.
    if !canonical.starts_with(root) || !canonical.is_file() {
        write_response(&mut stream, "403 Forbidden", "text/plain; charset=utf-8", b"forbidden", head_only).await?;
        return Ok(());
    }

    let body = tokio::fs::read(&canonical).await?;
    let mime = content_type_for(&canonical);
    write_response(&mut stream, "200 OK", mime, &body, head_only).await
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

fn render_index(root: &Path) -> String {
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
    let items: String = files
        .iter()
        .map(|f| {
            let escaped = html_escape(f);
            format!("<li><a href=\"/{escaped}\">{escaped}</a></li>")
        })
        .collect();
    format!(
        "<!doctype html><meta charset=\"utf-8\"><title>Omakai Space Artifacts</title>\
         <style>body{{font-family:system-ui,sans-serif;max-width:640px;margin:2rem auto;padding:0 1rem;}}li{{margin:.4rem 0;}}</style>\
         <h1>Space Artifacts</h1><ul>{items}</ul>"
    )
}

fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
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
