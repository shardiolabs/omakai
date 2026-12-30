//! A picture of the page the agent is on, for clients that cannot show the browser window.
//!
//! This never goes to the model: it is sent to the person, in the chat the turn came from.
//! It is taken only from the browser Omakai launched itself. A browser the user started and
//! Omakai attached to holds their own tabs and logins, and reading it asks first, so no
//! picture of it leaves the machine unasked.

use crate::cdp::CdpClient;
use base64::Engine;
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
    if cdp.uses_external_browser() || cdp.has_pending_owner_reset() {
        return None;
    }
    // Never launches: no browser means the agent is not on a page. And only looks: the
    // agent's refs and its choice of tab are not this picture's to change.
    let page = cdp.peek_active_page(cancel).await.ok()?;
    if cdp.has_pending_owner_reset() || cdp.is_devtools_url(&page.url) || cdp.is_blocked_origin_url(&page.url) {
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
    if cdp.has_pending_owner_reset() {
        return None;
    }
    let jpeg = base64::engine::general_purpose::STANDARD.decode(shot.get("data").and_then(Value::as_str)?).ok()?;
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
pub(crate) fn host_of(url: &str) -> Option<String> {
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
    let decoded = decode_html_entities(title);
    let one_line: String = decoded
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let words: Vec<&str> = one_line.split_whitespace().collect();
    words.join(" ").chars().take(MAX_TITLE_CHARS).collect()
}

/// Chrome's `/json` target list returns HTML-entity-encoded titles (`&amp;`, `&#39;`, etc.).
/// Decode common named and numeric character references in a single pass before displaying.
fn decode_html_entities(input: &str) -> String {
    if !input.contains('&') {
        return input.to_string();
    }
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let after = &rest[amp + 1..];
        let mut decoded = None;
        if let Some(semi) = after.as_bytes().iter().take(13).position(|&b| b == b';')
            && semi > 0
        {
            let entity = &after[..semi];
            let ch = match entity {
                "amp" => Some('&'),
                "lt" => Some('<'),
                "gt" => Some('>'),
                "quot" => Some('"'),
                "apos" => Some('\''),
                "nbsp" => Some(' '),
                _ if entity.starts_with("#x") || entity.starts_with("#X") => {
                    u32::from_str_radix(&entity[2..], 16).ok().and_then(char::from_u32)
                }
                _ if entity.starts_with('#') => {
                    entity[1..].parse::<u32>().ok().and_then(char::from_u32)
                }
                _ => None,
            };
            if let Some(c) = ch {
                decoded = Some((c, semi + 1));
            }
        }
        if let Some((c, consumed)) = decoded {
            out.push(c);
            rest = &after[consumed..];
        } else {
            out.push('&');
            rest = after;
        }
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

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

    #[test]
    fn html_entities_in_cdp_titles_are_decoded() {
        assert_eq!(clean_title("We&#39;re updating our terms"), "We're updating our terms");
        assert_eq!(
            clean_title("Microsoft Outlook: AI Email &amp; Free Calendar App"),
            "Microsoft Outlook: AI Email & Free Calendar App"
        );
        assert_eq!(
            clean_title("A&nbsp;&quot;test&quot; &#x27;ok&#x27; &lt;1&gt; &unknown; &"),
            "A \"test\" 'ok' <1> &unknown; &"
        );
        // Control characters encoded as numeric entities are still stripped.
        assert_eq!(clean_title("Line1&#10;Line2&#x0d;End"), "Line1 Line2 End");
    }

    #[test]
    fn repeated_ampersands_without_semicolon_stay_linear() {
        let many = "&".repeat(10_000);
        assert_eq!(decode_html_entities(&many), many);
        assert_eq!(clean_title(&many).len(), MAX_TITLE_CHARS);
    }
}
