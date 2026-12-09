//! Scrub injected vault secrets (raw and common encodings) from command output before
//! returning results to the model or storing them in transcripts.

/// Replace occurrences of `secret` (raw, trimmed, percent-encoded, base64, and hex forms)
/// with `[REDACTED:vault:<name>]`.
pub fn redact_secret(text: &str, name: &str, secret: &str) -> String {
    if text.is_empty() || secret.is_empty() {
        return text.to_string();
    }
    let marker = format!("[REDACTED:vault:{name}]");
    let mut out = text.replace(secret, &marker);
    let trimmed = secret.trim();
    if !trimmed.is_empty() && trimmed != secret {
        out = out.replace(trimmed, &marker);
    }
    let base = if trimmed.is_empty() { secret } else { trimmed };
    // Avoid scrubbing tiny substrings (< 6 bytes) in encoded forms to prevent false positives.
    if base.len() >= 6 {
        let b64_std = base64_encode(base.as_bytes(), false);
        let b64_std_nopad = b64_std.trim_end_matches('=');
        let b64_url = base64_encode(base.as_bytes(), true);
        let b64_url_nopad = b64_url.trim_end_matches('=');
        let pct = percent_encode_all(base);
        let hex_lo = hex_encode(base.as_bytes(), false);
        let hex_hi = hex_encode(base.as_bytes(), true);

        for needle in [
            b64_std.as_str(),
            b64_std_nopad,
            b64_url.as_str(),
            b64_url_nopad,
            pct.as_str(),
            hex_lo.as_str(),
            hex_hi.as_str(),
        ] {
            if !needle.is_empty() && out.contains(needle) {
                out = out.replace(needle, &marker);
            }
        }
    }
    out
}

fn base64_encode(bytes: &[u8], url_safe: bool) -> String {
    const STD: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    const URL: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let table = if url_safe { URL } else { STD };
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = if chunk.len() > 1 { u32::from(chunk[1]) } else { 0 };
        let b2 = if chunk.len() > 2 { u32::from(chunk[2]) } else { 0 };
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(table[((n >> 18) & 0x3f) as usize] as char);
        out.push(table[((n >> 12) & 0x3f) as usize] as char);
        out.push(if chunk.len() > 1 { table[((n >> 6) & 0x3f) as usize] as char } else { '=' });
        out.push(if chunk.len() > 2 { table[(n & 0x3f) as usize] as char } else { '=' });
    }
    out
}

fn hex_encode(bytes: &[u8], upper: bool) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        if upper {
            out.push_str(&format!("{b:02X}"));
        } else {
            out.push_str(&format!("{b:02x}"));
        }
    }
    out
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_raw_base64_hex_and_url_encoded_forms() {
        let secret = "ghp_S3cr3t+Token/99!";
        let b64 = base64_encode(secret.as_bytes(), false);
        let hex = hex_encode(secret.as_bytes(), false);
        let pct = percent_encode_all(secret);
        let output = format!("raw={secret}\nb64={b64}\nhex={hex}\npct={pct}\n");
        let clean = redact_secret(&output, "github", secret);
        assert!(!clean.contains(secret), "{clean}");
        assert!(!clean.contains(&b64), "{clean}");
        assert!(!clean.contains(&hex), "{clean}");
        assert!(!clean.contains(&pct), "{clean}");
        assert_eq!(clean.matches("[REDACTED:vault:github]").count(), 4);
    }
}
