//! A picture of the page the agent is on, for clients that cannot show the browser window.
//!
//! This never goes to the model: it is sent to the person, in the chat the turn came from.
//! It is taken only from the browser Omakai launched itself. A browser the user started and
//! Omakai attached to holds their own tabs and logins, and reading it asks first, so no
//! picture of it leaves the machine unasked.

use crate::cdp::CdpClient;
use omakai_core::CancellationToken;
use serde_json::{Value, json};

/// JPEG keeps a page of text readable at a fraction of a PNG's size; chat services cap
/// images at a few megabytes.
const QUALITY: u64 = 70;
const MAX_BYTES: usize = 4 * 1024 * 1024;
const MAX_TITLE_CHARS: usize = 120;

#[derive(Debug, Clone, PartialEq)]
pub struct Preview {
    /// The page's title, with control characters removed and cut to a line.
    pub title: String,
    /// The page's host (and port), never the path or query: those can hold tokens.
    pub host: String,
    pub jpeg: Vec<u8>,
}

pub(crate) async fn capture(cdp: &CdpClient, cancel: &CancellationToken) -> Option<Preview> {
    if cdp.uses_external_browser() {
        return None;
    }
    // Never launches: no browser means the agent is not on a page.
    let page = cdp.active_page(false, cancel).await.ok()?;
    if cdp.is_devtools_url(&page.url) {
        return None;
    }
    let host = host_of(&page.url)?;
    let shot = cdp
        .send_cdp(
            &page,
            "Page.captureScreenshot",
            json!({ "format": "jpeg", "quality": QUALITY }),
            cancel,
        )
        .await
        .ok()?;
    let jpeg = base64_decode(shot.get("data").and_then(Value::as_str)?)?;
    if jpeg.is_empty() || jpeg.len() > MAX_BYTES {
        return None;
    }
    Some(Preview {
        title: clean_title(&page.title),
        host,
        jpeg,
    })
}

/// Only web pages have something to show; `about:blank` and browser pages do not.
fn host_of(url: &str) -> Option<String> {
    let parsed = reqwest::Url::parse(url).ok()?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return None;
    }
    let host = parsed.host_str()?;
    Some(match parsed.port() {
        Some(port) => format!("{host}:{port}"),
        None => host.to_string(),
    })
}

fn clean_title(title: &str) -> String {
    let one_line: String = title
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let words: Vec<&str> = one_line.split_whitespace().collect();
    words.join(" ").chars().take(MAX_TITLE_CHARS).collect()
}

fn base64_decode(text: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(text.len() / 4 * 3);
    let (mut acc, mut bits) = (0u32, 0u32);
    for byte in text.bytes() {
        let value = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            b'=' | b'\n' | b'\r' => continue,
            _ => return None,
        };
        acc = (acc << 6) | u32::from(value);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
            acc &= (1 << bits) - 1;
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_is_decoded_with_and_without_padding() {
        assert_eq!(base64_decode("aGVsbG8=").as_deref(), Some(&b"hello"[..]));
        assert_eq!(base64_decode("aGVsbG8h").as_deref(), Some(&b"hello!"[..]));
        assert_eq!(
            base64_decode("/9j/").as_deref(),
            Some(&[0xff, 0xd8, 0xff][..])
        );
        assert_eq!(base64_decode("not base64!"), None);
    }

    #[test]
    fn only_the_host_of_a_web_page_is_shown() {
        assert_eq!(
            host_of("https://example.org/account?token=abc#x").as_deref(),
            Some("example.org")
        );
        assert_eq!(
            host_of("http://user:pw@example.org:8080/").as_deref(),
            Some("example.org:8080")
        );
        assert_eq!(host_of("about:blank"), None);
        assert_eq!(host_of("chrome://settings"), None);
    }

    #[test]
    fn a_title_becomes_one_short_line() {
        assert_eq!(
            clean_title("  Weather\n\x1b[31mtomorrow\t now "),
            "Weather [31mtomorrow now"
        );
        assert_eq!(
            clean_title(&"a".repeat(500)).chars().count(),
            MAX_TITLE_CHARS
        );
    }
}
