//! Redact secrets from MCP error messages and child-process `stderr` tails before they are
//! stored in `slot.detail`, logged, or returned to the model.

use std::collections::{BTreeMap, BTreeSet};

pub(crate) const REDACTED: &str = "[REDACTED]";

/// Shortest configured `env` / `headers` value to scrub by literal match. Shorter values such
/// as `"1"`, `"true"`, or `"us"` would cause false positives in unrelated error text.
const MIN_LITERAL_SECRET_LEN: usize = 6;

const SENSITIVE_QUERY_KEYS: &[&str] = &[
    "api_key",
    "apikey",
    "api-key",
    "x-api-key",
    "x_api_key",
    "token",
    "access_token",
    "access-token",
    "refresh_token",
    "refresh-token",
    "id_token",
    "id-token",
    "auth_token",
    "auth-token",
    "key",
    "secret",
    "client_secret",
    "client-secret",
    "private_key",
    "private-key",
    "auth",
    "password",
    "passwd",
];

const WWW_AUTH_PARAMS: &[&str] = &[
    "realm",
    "scope",
    "error",
    "error_description",
    "error_uri",
    "resource_metadata",
    "charset",
    "max_age",
];

/// Scrubs server-specific configured secret values alongside generic credential patterns
/// (`Authorization: Bearer ...` / `Bearer <token>`, `Authorization: Basic ...`, URL userinfo,
/// and sensitive URL query/fragment parameters).
#[derive(Debug, Clone, Default)]
pub(crate) struct Redactor {
    /// Non-trivial values from the server's resolved `env` / `headers`, sorted longest-first.
    secrets: Vec<String>,
}

impl Redactor {
    pub(crate) fn from_maps<'a>(maps: impl IntoIterator<Item = &'a BTreeMap<String, String>>) -> Self {
        let mut set = BTreeSet::new();
        for map in maps {
            for value in map.values() {
                Self::collect_value(&mut set, value);
            }
        }
        let mut secrets: Vec<String> = set.into_iter().collect();
        secrets.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
        Self { secrets }
    }

    fn collect_value(set: &mut BTreeSet<String>, value: &str) {
        let trimmed = value.trim();
        if trimmed.len() < MIN_LITERAL_SECRET_LEN {
            return;
        }
        set.insert(value.to_string());
        if trimmed != value {
            set.insert(trimmed.to_string());
        }
        // If a value carries a scheme prefix such as `Bearer <token>` or `Basic <token>`,
        // also record the bare token so it is caught even if printed without the prefix.
        if let Some((_, rest)) = trimmed.split_once(char::is_whitespace) {
            let token = rest.trim();
            if token.len() >= MIN_LITERAL_SECRET_LEN {
                set.insert(token.to_string());
            }
        }
        let encoded = percent_encode_all(trimmed);
        if encoded != trimmed {
            set.insert(encoded);
        }
    }

    pub(crate) fn redact(&self, text: &str) -> String {
        if text.is_empty() {
            return String::new();
        }
        let mut out = text.to_string();
        for secret in &self.secrets {
            if out.contains(secret.as_str()) {
                out = out.replace(secret.as_str(), REDACTED);
            }
        }
        out = redact_bearer_and_auth(&out);
        out = redact_url_userinfo(&out);
        out = redact_query_secrets(&out);
        out
    }
}

fn percent_encode_all(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn is_token_delimiter(b: u8) -> bool {
    matches!(
        b,
        b' ' | b'\t' | b'\r' | b'\n' | b'"' | b'\'' | b'`' | b',' | b';' | b')' | b']' | b'}' | b'>' | b'<' | b'\\'
    )
}

fn is_word_boundary_before(bytes: &[u8], idx: usize) -> bool {
    if idx == 0 {
        return true;
    }
    let prev = bytes[idx - 1];
    !(prev.is_ascii_alphanumeric() || prev == b'_')
}

fn starts_with_ignore_ascii_case(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.len() >= needle.len() && haystack[..needle.len()].eq_ignore_ascii_case(needle)
}

fn scan_token_end(bytes: &[u8], start: usize) -> usize {
    let mut end = start;
    while end < bytes.len() && !is_token_delimiter(bytes[end]) {
        end += 1;
    }
    while end > start && matches!(bytes[end - 1], b'.' | b':') {
        end -= 1;
    }
    end
}

fn is_www_auth_param(token: &str, next_byte: Option<u8>) -> bool {
    let Some(prefix) = token.strip_suffix('=') else {
        return false;
    };
    if !matches!(next_byte, Some(b'"' | b'\'')) {
        return false;
    }
    WWW_AUTH_PARAMS.iter().any(|name| prefix.eq_ignore_ascii_case(name))
}

/// Scrub `Bearer <token>` (including inside `Authorization: Bearer <token>`) and
/// `Authorization: Basic <token>`.
fn redact_bearer_and_auth(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0;
    let mut i = 0;

    while i < bytes.len() {
        // Check `Bearer <token>` (covers `Authorization: Bearer ...` and bare `Bearer ...`).
        if is_word_boundary_before(bytes, i) && starts_with_ignore_ascii_case(&bytes[i..], b"bearer") {
            let after_kw = i + 6;
            if after_kw < bytes.len() && matches!(bytes[after_kw], b' ' | b'\t') {
                let mut tok_start = after_kw;
                while tok_start < bytes.len() && matches!(bytes[tok_start], b' ' | b'\t') {
                    tok_start += 1;
                }
                if text[tok_start..].starts_with(REDACTED) {
                    i = tok_start + REDACTED.len();
                    continue;
                }
                let tok_end = scan_token_end(bytes, tok_start);
                let token = &text[tok_start..tok_end];
                let next_byte = bytes.get(tok_end).copied();
                if !token.is_empty() && !is_www_auth_param(token, next_byte) {
                    out.push_str(&text[cursor..tok_start]);
                    out.push_str(REDACTED);
                    cursor = tok_end;
                    i = tok_end;
                    continue;
                }
            }
        }

        // Check `Authorization: Basic <token>` / `Authorization=Basic <token>`.
        if is_word_boundary_before(bytes, i) && starts_with_ignore_ascii_case(&bytes[i..], b"authorization") {
            let mut j = i + 13;
            while j < bytes.len() && matches!(bytes[j], b' ' | b'\t') {
                j += 1;
            }
            if j < bytes.len() && matches!(bytes[j], b':' | b'=') {
                j += 1;
                while j < bytes.len() && matches!(bytes[j], b' ' | b'\t') {
                    j += 1;
                }
                if starts_with_ignore_ascii_case(&bytes[j..], b"basic") {
                    let after_basic = j + 5;
                    if after_basic < bytes.len() && matches!(bytes[after_basic], b' ' | b'\t') {
                        let mut tok_start = after_basic;
                        while tok_start < bytes.len() && matches!(bytes[tok_start], b' ' | b'\t') {
                            tok_start += 1;
                        }
                        if text[tok_start..].starts_with(REDACTED) {
                            i = tok_start + REDACTED.len();
                            continue;
                        }
                        let tok_end = scan_token_end(bytes, tok_start);
                        let token = &text[tok_start..tok_end];
                        if !token.is_empty() {
                            out.push_str(&text[cursor..tok_start]);
                            out.push_str(REDACTED);
                            cursor = tok_end;
                            i = tok_end;
                            continue;
                        }
                    }
                }
            }
        }

        i += 1;
    }

    out.push_str(&text[cursor..]);
    out
}

fn has_valid_scheme_before(bytes: &[u8], sep: usize) -> bool {
    let mut start = sep;
    while start > 0 {
        let b = bytes[start - 1];
        if b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.') {
            start -= 1;
        } else {
            break;
        }
    }
    start < sep && bytes[start].is_ascii_alphabetic()
}

fn is_authority_delimiter(b: u8) -> bool {
    matches!(
        b,
        b'/' | b'?'
            | b'#'
            | b' '
            | b'\t'
            | b'\r'
            | b'\n'
            | b'"'
            | b'\''
            | b'`'
            | b')'
            | b']'
            | b'}'
            | b'>'
            | b'<'
            | b','
            | b';'
    )
}

/// Scrub URL userinfo (`scheme://user:pass@host` or `scheme://token@host`) -> `scheme://[REDACTED]@host`.
fn redact_url_userinfo(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0;

    while let Some(rel) = text[cursor..].find("://") {
        let sep = cursor + rel;
        let auth_start = sep + 3;
        if !has_valid_scheme_before(bytes, sep) {
            out.push_str(&text[cursor..auth_start]);
            cursor = auth_start;
            continue;
        }
        let mut auth_end = auth_start;
        while auth_end < bytes.len() && !is_authority_delimiter(bytes[auth_end]) {
            auth_end += 1;
        }
        if let Some(at_rel) = text[auth_start..auth_end].rfind('@')
            && at_rel > 0
        {
            out.push_str(&text[cursor..auth_start]);
            out.push_str(REDACTED);
            out.push_str(&text[auth_start + at_rel..auth_end]);
            cursor = auth_end;
        } else {
            out.push_str(&text[cursor..auth_start]);
            cursor = auth_start;
        }
    }

    out.push_str(&text[cursor..]);
    out
}

fn is_sensitive_query_key(key: &str) -> bool {
    SENSITIVE_QUERY_KEYS.iter().any(|candidate| key.eq_ignore_ascii_case(candidate))
}

fn is_query_val_delimiter(b: u8) -> bool {
    matches!(
        b,
        b'&' | b'#'
            | b' '
            | b'\t'
            | b'\r'
            | b'\n'
            | b'"'
            | b'\''
            | b'`'
            | b')'
            | b']'
            | b'}'
            | b'>'
            | b'<'
            | b','
            | b';'
    )
}

/// Scrub sensitive URL query and fragment parameters (`?api_key=...`, `&token=...`, `#access_token=...`, etc.).
fn redact_query_secrets(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0;
    let mut i = 0;

    while i < bytes.len() {
        if matches!(bytes[i], b'?' | b'&' | b'#') {
            let key_start = if bytes[i] == b'&' && starts_with_ignore_ascii_case(&bytes[i..], b"&amp;") {
                i + 5
            } else {
                i + 1
            };
            let mut key_end = key_start;
            while key_end < bytes.len()
                && (bytes[key_end].is_ascii_alphanumeric() || matches!(bytes[key_end], b'_' | b'-'))
            {
                key_end += 1;
            }
            if key_end > key_start && key_end < bytes.len() && bytes[key_end] == b'=' {
                let key = &text[key_start..key_end];
                if is_sensitive_query_key(key) {
                    let val_start = key_end + 1;
                    if text[val_start..].starts_with(REDACTED) {
                        i = val_start + REDACTED.len();
                        continue;
                    }
                    let mut val_end = val_start;
                    while val_end < bytes.len() && !is_query_val_delimiter(bytes[val_end]) {
                        val_end += 1;
                    }
                    if val_end > val_start
                        && bytes[val_end - 1] == b'.'
                        && (val_end == bytes.len() || bytes[val_end].is_ascii_whitespace())
                    {
                        val_end -= 1;
                    }
                    if val_end > val_start {
                        out.push_str(&text[cursor..val_start]);
                        out.push_str(REDACTED);
                        cursor = val_end;
                        i = val_end;
                        continue;
                    }
                }
            }
        }
        i += 1;
    }

    out.push_str(&text[cursor..]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scrubs_configured_env_values_of_nontrivial_length() {
        let mut env = BTreeMap::new();
        env.insert("API_KEY".into(), "super-secret-key-123".into());
        env.insert("AUTH".into(), "Bearer tok_header_secret_999".into());
        env.insert("SHORT".into(), "short".into()); // 5 chars: ignored to avoid false positives

        let redactor = Redactor::from_maps([&env]);
        let msg = "failed: key=super-secret-key-123 bare=tok_header_secret_999 word=short";
        let clean = redactor.redact(msg);
        assert_eq!(clean, "failed: key=[REDACTED] bare=[REDACTED] word=short");
    }

    #[test]
    fn scrubs_bearer_and_basic_auth_headers_without_breaking_www_authenticate() {
        let redactor = Redactor::default();
        assert_eq!(
            redactor.redact("Authorization: Bearer eyJhbGciOiJIUzI1NiJ9.payload.sig failed"),
            "Authorization: Bearer [REDACTED] failed"
        );
        assert_eq!(
            redactor.redact("got 401 with bearer secret_tok_123."),
            "got 401 with bearer [REDACTED]."
        );
        assert_eq!(
            redactor.redact(r#"{"Authorization": "Bearer YWJjZA=="}"#),
            r#"{"Authorization": "Bearer [REDACTED]"}"#
        );
        assert_eq!(
            redactor.redact("Authorization: Basic dXNlcjpwYXNz denied"),
            "Authorization: Basic [REDACTED] denied"
        );
        // WWW-Authenticate challenge parameters are not secret tokens.
        let challenge = r#"WWW-Authenticate: Bearer realm="mcp", error="invalid_token""#;
        assert_eq!(redactor.redact(challenge), challenge);
        // Word boundary respected.
        assert_eq!(redactor.redact("cupbearer brought wine"), "cupbearer brought wine");
    }

    #[test]
    fn scrubs_url_userinfo_and_sensitive_query_params() {
        let redactor = Redactor::default();
        assert_eq!(
            redactor.redact("dial https://alice:hunter2@api.example.com:8443/mcp?foo=1&api_key=sk_live_123&token=t99&bar=2"),
            "dial https://[REDACTED]@api.example.com:8443/mcp?foo=1&api_key=[REDACTED]&token=[REDACTED]&bar=2"
        );
        assert_eq!(
            redactor.redact("clone https://ghp_personal_token_abc@github.com/org/repo.git"),
            "clone https://[REDACTED]@github.com/org/repo.git"
        );
        assert_eq!(
            redactor.redact("call https://example.com/v1?access_token=at1&secret=s2&password=p3&auth=a4&key=k5."),
            "call https://example.com/v1?access_token=[REDACTED]&secret=[REDACTED]&password=[REDACTED]&auth=[REDACTED]&key=[REDACTED]."
        );
        assert_eq!(
            redactor.redact("html https://example.com/?a=1&amp;API_KEY=upper123#token=frag456"),
            "html https://example.com/?a=1&amp;API_KEY=[REDACTED]#token=[REDACTED]"
        );
        // Email addresses in paths or query params are not URL userinfo.
        let benign = "https://api.example.com/users/alice@example.com?email=bob@example.com&token=";
        assert_eq!(redactor.redact(benign), benign);
    }

    #[test]
    fn redaction_is_idempotent_and_utf8_safe() {
        let mut env = BTreeMap::new();
        env.insert("SECRET".into(), "s3cr3t+v@l/99".into());
        let redactor = Redactor::from_maps([&env]);
        let input = "erro café: s3cr3t+v@l/99 https://u:p@host.test/é?token=abc123 Bearer tok999";
        let once = redactor.redact(input);
        let twice = redactor.redact(&once);
        assert_eq!(once, twice);
        assert!(!once.contains("s3cr3t"));
        assert!(!once.contains("u:p"));
        assert!(!once.contains("abc123"));
        assert!(!once.contains("tok999"));
        assert!(once.contains("café") && once.contains("/é"));
    }
}
