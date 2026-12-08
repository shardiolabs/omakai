//! Minimal RFC 6455 WebSocket client for local Chrome DevTools Protocol connections.
//! Keeps `omakai-browser` free of extra third-party crates while supporting text frames,
//! fragmentation, ping/pong, close, and bounded payload sizes.

use anyhow::{Context, Result, anyhow, bail};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;

const WS_GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";
/// Maximum single WebSocket message accepted from CDP (16 MiB).
const MAX_FRAME_BYTES: usize = 16 * 1024 * 1024;
/// Maximum single HTTP response line accepted during the WebSocket upgrade handshake.
const MAX_HANDSHAKE_LINE_BYTES: usize = 8 * 1024;

pub(crate) struct WsStream {
    reader: BufReader<tokio::net::tcp::OwnedReadHalf>,
    writer: tokio::net::tcp::OwnedWriteHalf,
}

impl WsStream {
    /// Connect to a `ws://host:port/path` endpoint and complete the RFC 6455 upgrade handshake.
    pub(crate) async fn connect(ws_url: &str, allow_remote: bool) -> Result<Self> {
        let parsed = reqwest::Url::parse(ws_url).with_context(|| format!("invalid WebSocket URL `{ws_url}`"))?;
        if parsed.scheme() != "ws" {
            bail!("only ws:// DevTools WebSocket URLs are supported, got `{ws_url}`");
        }
        let host = parsed.host_str().ok_or_else(|| anyhow!("WebSocket URL `{ws_url}` has no host"))?;
        if !allow_remote && !is_loopback_host(host) {
            bail!("refusing to connect CDP WebSocket to non-loopback host `{host}`");
        }
        let port = parsed.port().unwrap_or(80);
        let addr = format!("{host}:{port}");
        let stream = TcpStream::connect(&addr)
            .await
            .with_context(|| format!("cannot connect to browser DevTools at {addr}"))?;
        let (read_half, mut writer) = stream.into_split();
        let mut reader = BufReader::new(read_half);

        let key = make_ws_key()?;
        let expected_accept = compute_accept(&key);
        let mut path = parsed.path().to_string();
        if path.is_empty() {
            path.push('/');
        }
        if let Some(query) = parsed.query() {
            path.push('?');
            path.push_str(query);
        }
        let host_header = if port == 80 { host.to_string() } else { format!("{host}:{port}") };
        let req = format!(
            "GET {path} HTTP/1.1\r\n\
             Host: {host_header}\r\n\
             Upgrade: websocket\r\n\
             Connection: Upgrade\r\n\
             Sec-WebSocket-Key: {key}\r\n\
             Sec-WebSocket-Version: 13\r\n\r\n"
        );
        writer.write_all(req.as_bytes()).await.context("failed to send WebSocket upgrade request")?;
        writer.flush().await.context("failed to flush WebSocket upgrade request")?;

        let status_line = read_bounded_line(&mut reader, MAX_HANDSHAKE_LINE_BYTES)
            .await
            .context("failed to read WebSocket handshake status")?;
        if !status_line.contains(" 101 ") {
            bail!("browser DevTools rejected WebSocket upgrade: {}", status_line.trim());
        }
        let mut accept_ok = false;
        let mut header_count = 0usize;
        loop {
            let line = read_bounded_line(&mut reader, MAX_HANDSHAKE_LINE_BYTES)
                .await
                .context("failed to read WebSocket handshake headers")?;
            if line.is_empty() || line == "\r\n" || line == "\n" {
                break;
            }
            header_count += 1;
            if header_count > 128 {
                bail!("too many HTTP headers in WebSocket handshake");
            }
            if let Some((name, val)) = line.split_once(':')
                && name.trim().eq_ignore_ascii_case("sec-websocket-accept")
                && val.trim() == expected_accept
            {
                accept_ok = true;
            }
        }
        if !accept_ok {
            bail!("browser DevTools handshake returned an invalid Sec-WebSocket-Accept header");
        }
        Ok(Self { reader, writer })
    }

    pub(crate) async fn send_text(&mut self, text: &str) -> Result<()> {
        self.send_frame(0x1, text.as_bytes()).await
    }

    pub(crate) async fn close(&mut self) {
        let _ = self.send_frame(0x8, &[]).await;
        let _ = self.writer.shutdown().await;
    }

    async fn send_frame(&mut self, opcode: u8, payload: &[u8]) -> Result<()> {
        let mut header = Vec::with_capacity(14);
        header.push(0x80 | (opcode & 0x0f));
        let len = payload.len();
        if len < 126 {
            header.push(0x80 | (len as u8));
        } else if len <= 0xffff {
            header.push(0x80 | 126);
            header.extend_from_slice(&(len as u16).to_be_bytes());
        } else {
            header.push(0x80 | 127);
            header.extend_from_slice(&(len as u64).to_be_bytes());
        }
        let mask = make_mask()?;
        header.extend_from_slice(&mask);
        let mut masked = Vec::with_capacity(len);
        for (i, &b) in payload.iter().enumerate() {
            masked.push(b ^ mask[i & 3]);
        }
        self.writer.write_all(&header).await.context("failed to write WebSocket frame header")?;
        self.writer.write_all(&masked).await.context("failed to write WebSocket frame payload")?;
        self.writer.flush().await.context("failed to flush WebSocket frame")?;
        Ok(())
    }

    /// Read the next complete text message, answering pings automatically.
    pub(crate) async fn recv_text(&mut self) -> Result<String> {
        let mut message = Vec::new();
        let mut in_fragment = false;
        loop {
            let mut head = [0u8; 2];
            self.reader.read_exact(&mut head).await.context("browser DevTools connection closed")?;
            let fin = (head[0] & 0x80) != 0;
            let opcode = head[0] & 0x0f;
            let masked = (head[1] & 0x80) != 0;
            let len_code = head[1] & 0x7f;
            let payload_len: usize = match len_code {
                0..=125 => usize::from(len_code),
                126 => {
                    let mut b = [0u8; 2];
                    self.reader.read_exact(&mut b).await.context("truncated WebSocket frame length")?;
                    usize::from(u16::from_be_bytes(b))
                }
                _ => {
                    // `len_code` is masked with 0x7f, so the only remaining value is 127 (64-bit length).
                    let mut b = [0u8; 8];
                    self.reader.read_exact(&mut b).await.context("truncated WebSocket extended length")?;
                    let raw = u64::from_be_bytes(b);
                    usize::try_from(raw).map_err(|_| anyhow!("WebSocket frame length overflow"))?
                }
            };
            if message.len().saturating_add(payload_len) > MAX_FRAME_BYTES {
                bail!("browser DevTools message exceeded {MAX_FRAME_BYTES} bytes");
            }
            let mask = if masked {
                let mut m = [0u8; 4];
                self.reader.read_exact(&mut m).await.context("truncated WebSocket mask")?;
                Some(m)
            } else {
                None
            };
            let mut payload = vec![0u8; payload_len];
            self.reader.read_exact(&mut payload).await.context("truncated WebSocket payload")?;
            if let Some(m) = mask {
                for (i, b) in payload.iter_mut().enumerate() {
                    *b ^= m[i & 3];
                }
            }
            match opcode {
                // Continuation
                0x0 if in_fragment => {
                    message.extend_from_slice(&payload);
                    if fin {
                        return String::from_utf8(message).context("DevTools sent non-UTF-8 text frame");
                    }
                }
                // Text
                0x1 => {
                    if fin {
                        return String::from_utf8(payload).context("DevTools sent non-UTF-8 text frame");
                    }
                    message.clear();
                    message.extend_from_slice(&payload);
                    in_fragment = true;
                }
                // Ping -> reply with Pong
                0x9 => {
                    let _ = self.send_frame(0xA, &payload).await;
                }
                // Pong -> ignore
                0xA => {}
                // Close
                0x8 => bail!("browser DevTools closed the session"),
                // Binary or unexpected
                _ => {}
            }
        }
    }
}

pub(crate) fn is_loopback_host(host: &str) -> bool {
    let bare = host.strip_prefix('[').and_then(|s| s.strip_suffix(']')).unwrap_or(host);
    if bare.eq_ignore_ascii_case("localhost") || bare.eq_ignore_ascii_case("localhost.") {
        return true;
    }
    match bare.parse::<std::net::IpAddr>() {
        Ok(std::net::IpAddr::V4(ip)) => ip.is_loopback(),
        Ok(std::net::IpAddr::V6(ip)) => ip.is_loopback() || ip.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback()),
        Err(_) => false,
    }
}

/// Read a single UTF-8 line up to `limit` bytes so a misbehaving server cannot cause unbounded allocation.
async fn read_bounded_line<R: tokio::io::AsyncBufRead + Unpin>(reader: &mut R, limit: usize) -> Result<String> {
    let mut buf = Vec::new();
    let mut limited = reader.take((limit + 1) as u64);
    let n = limited.read_until(b'\n', &mut buf).await?;
    if n > limit {
        bail!("WebSocket handshake line exceeded {limit} bytes");
    }
    String::from_utf8(buf).context("WebSocket handshake contained non-UTF-8 bytes")
}

fn make_mask() -> Result<[u8; 4]> {
    let mut bytes = [0u8; 4];
    getrandom::fill(&mut bytes).map_err(|e| anyhow!("cannot generate WebSocket frame mask: {e}"))?;
    Ok(bytes)
}

fn make_ws_key() -> Result<String> {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).map_err(|e| anyhow!("cannot generate WebSocket handshake key: {e}"))?;
    Ok(base64_encode(&bytes))
}

pub(crate) fn compute_accept(key: &str) -> String {
    let mut input = Vec::with_capacity(key.len() + WS_GUID.len());
    input.extend_from_slice(key.as_bytes());
    input.extend_from_slice(WS_GUID.as_bytes());
    base64_encode(&sha1(&input))
}

/// Pure-Rust SHA-1 (RFC 3174), used solely for the RFC 6455 `Sec-WebSocket-Accept` handshake.
fn sha1(data: &[u8]) -> [u8; 20] {
    let mut h: [u32; 5] = [0x6745_2301, 0xefcd_ab89, 0x98ba_dcfe, 0x1032_5476, 0xc3d2_e1f0];
    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut msg = data.to_vec();
    msg.push(0x80);
    while (msg.len() % 64) != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());

    for block in msg.as_chunks::<64>().0 {
        let mut w = [0u32; 80];
        for (i, chunk) in block.as_chunks::<4>().0.iter().enumerate() {
            w[i] = u32::from_be_bytes(*chunk);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let [mut a, mut b, mut c, mut d, mut e] = h;
        for (i, &wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5a82_7999u32),
                20..=39 => (b ^ c ^ d, 0x6ed9_eba1u32),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8f1b_bcdc_u32),
                _ => (b ^ c ^ d, 0xca62_c1d6u32),
            };
            let temp = a.rotate_left(5).wrapping_add(f).wrapping_add(e).wrapping_add(k).wrapping_add(wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
    }
    let mut out = [0u8; 20];
    for (i, &word) in h.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

fn base64_encode(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = if chunk.len() > 1 { u32::from(chunk[1]) } else { 0 };
        let b2 = if chunk.len() > 2 { u32::from(chunk[2]) } else { 0 };
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((n >> 12) & 0x3f) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((n >> 6) & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(n & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    async fn accept_and_read_key(stream: &mut TcpStream) -> String {
        let mut reader = BufReader::new(stream);
        let mut key = String::new();
        loop {
            let mut line = String::new();
            let n = reader.read_line(&mut line).await.unwrap();
            if n == 0 || line == "\r\n" || line == "\n" {
                break;
            }
            if let Some((k, v)) = line.split_once(':')
                && k.trim().eq_ignore_ascii_case("sec-websocket-key")
            {
                key = v.trim().to_string();
            }
        }
        key
    }

    async fn write_upgrade(stream: &mut TcpStream, accept: &str) {
        let resp = format!(
            "HTTP/1.1 101 Switching Protocols\r\n\
             Upgrade: websocket\r\n\
             Connection: Upgrade\r\n\
             Sec-WebSocket-Accept: {accept}\r\n\r\n"
        );
        stream.write_all(resp.as_bytes()).await.unwrap();
        stream.flush().await.unwrap();
    }

    #[test]
    fn rfc6455_accept_vector() {
        // Standard test vector from RFC 6455 Section 1.3.
        assert_eq!(compute_accept("dGhlIHNhbXBsZSBub25jZQ=="), "s3pPLMBiTxaQ9kYGzzhZRbK+xOo=");
    }

    #[test]
    fn is_loopback_host_handles_ipv4_ipv6_mapped_and_rejects_remote() {
        for ok in ["127.0.0.1", "127.0.0.2", "localhost", "LOCALHOST.", "[::1]", "::1", "::ffff:127.0.0.1"] {
            assert!(is_loopback_host(ok), "expected loopback: {ok}");
        }
        for bad in ["192.168.1.1", "0.0.0.0", "example.com", "localhost.evil.com", "::ffff:10.0.0.1", ""] {
            assert!(!is_loopback_host(bad), "expected non-loopback: {bad}");
        }
    }

    #[tokio::test]
    async fn ws_reassembles_fragmented_frames_with_interleaved_ping() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let (mut s, _) = listener.accept().await.unwrap();
            let key = accept_and_read_key(&mut s).await;
            write_upgrade(&mut s, &compute_accept(&key)).await;
            // Frame 1: text, FIN=0 ("hel")
            s.write_all(&[0x01, 3, b'h', b'e', b'l']).await.unwrap();
            // Interleaved Ping: FIN=1, opcode=0x9 ("p")
            s.write_all(&[0x89, 1, b'p']).await.unwrap();
            // Frame 2: continuation, FIN=0 ("lo ")
            s.write_all(&[0x00, 3, b'l', b'o', b' ']).await.unwrap();
            // Frame 3: continuation, FIN=1 ("world")
            s.write_all(&[0x80, 5, b'w', b'o', b'r', b'l', b'd']).await.unwrap();
            s.flush().await.unwrap();
            // Read client Pong frame to confirm it answered the Ping.
            let mut pong = [0u8; 7];
            s.read_exact(&mut pong).await.unwrap();
            assert_eq!(pong[0] & 0x0f, 0x0a);
        });

        let mut ws = WsStream::connect(&format!("ws://{addr}/devtools/page/1"), false).await.unwrap();
        let msg = ws.recv_text().await.unwrap();
        assert_eq!(msg, "hello world");
        srv.await.unwrap();
    }

    #[tokio::test]
    async fn ws_handles_64bit_extended_payload_length() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let payload = "A".repeat(70_000);
        let expected = payload.clone();
        let srv = tokio::spawn(async move {
            let (mut s, _) = listener.accept().await.unwrap();
            let key = accept_and_read_key(&mut s).await;
            write_upgrade(&mut s, &compute_accept(&key)).await;
            let mut hdr = vec![0x81, 127];
            hdr.extend_from_slice(&(payload.len() as u64).to_be_bytes());
            s.write_all(&hdr).await.unwrap();
            s.write_all(payload.as_bytes()).await.unwrap();
            s.flush().await.unwrap();
        });

        let mut ws = WsStream::connect(&format!("ws://{addr}/devtools/page/1"), false).await.unwrap();
        assert_eq!(ws.recv_text().await.unwrap(), expected);
        srv.await.unwrap();
    }

    #[tokio::test]
    async fn ws_rejects_oversized_frame_without_allocating() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut s, _) = listener.accept().await.unwrap();
            let key = accept_and_read_key(&mut s).await;
            write_upgrade(&mut s, &compute_accept(&key)).await;
            let mut hdr = vec![0x81, 127];
            hdr.extend_from_slice(&((MAX_FRAME_BYTES as u64) + 1).to_be_bytes());
            let _ = s.write_all(&hdr).await;
            let _ = s.flush().await;
        });

        let mut ws = WsStream::connect(&format!("ws://{addr}/devtools/page/1"), false).await.unwrap();
        let err = ws.recv_text().await.unwrap_err().to_string();
        assert!(err.contains("exceeded"), "{err}");
    }

    #[tokio::test]
    async fn ws_rejects_invalid_accept_header() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut s, _) = listener.accept().await.unwrap();
            let _ = accept_and_read_key(&mut s).await;
            write_upgrade(&mut s, "wrong-accept-value").await;
        });

        let err = WsStream::connect(&format!("ws://{addr}/devtools/page/1"), false).await.err().unwrap().to_string();
        assert!(err.contains("Sec-WebSocket-Accept"), "{err}");
    }

    #[tokio::test]
    async fn ws_rejects_unbounded_handshake_header_line() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut s, _) = listener.accept().await.unwrap();
            let _ = accept_and_read_key(&mut s).await;
            let _ = s.write_all(b"HTTP/1.1 101 Switching Protocols\r\nX-Huge: ").await;
            let _ = s.write_all(&vec![b'a'; MAX_HANDSHAKE_LINE_BYTES + 256]).await;
            let _ = s.flush().await;
        });

        let err = WsStream::connect(&format!("ws://{addr}/devtools/page/1"), false).await.err().unwrap().to_string();
        assert!(err.contains("handshake") || err.contains("exceeded"), "{err}");
    }

    #[tokio::test]
    async fn ws_reports_close_frame() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut s, _) = listener.accept().await.unwrap();
            let key = accept_and_read_key(&mut s).await;
            write_upgrade(&mut s, &compute_accept(&key)).await;
            let _ = s.write_all(&[0x88, 0x00]).await; // Close frame
            let _ = s.flush().await;
        });

        let mut ws = WsStream::connect(&format!("ws://{addr}/devtools/page/1"), false).await.unwrap();
        let err = ws.recv_text().await.unwrap_err().to_string();
        assert!(err.contains("closed the session"), "{err}");
    }
}
