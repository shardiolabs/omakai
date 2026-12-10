//! RFC 6238 Time-Based One-Time Passwords (TOTP, HMAC-SHA1) with zero external crypto crates.
//!
//! Accepts raw RFC 4648 base32 secrets (case-insensitive, spaces/hyphens/padding ignored)
//! as well as standard `otpauth://totp/...` provisioning URIs.

use anyhow::{Result, anyhow, bail};
use std::time::{SystemTime, UNIX_EPOCH};

pub const DEFAULT_PERIOD_SECS: u64 = 30;
pub const DEFAULT_DIGITS: u32 = 6;

/// Decode an RFC 4648 base32 secret (case-insensitive; ignores whitespace, hyphens, and `=`).
pub fn decode_base32(input: &str) -> Result<Vec<u8>> {
    let mut cleaned = Vec::new();
    let mut saw_pad = false;
    for ch in input.chars() {
        if ch.is_ascii_whitespace() || ch == '-' {
            continue;
        }
        if ch == '=' {
            saw_pad = true;
            continue;
        }
        if saw_pad {
            bail!("invalid base32 TOTP secret: characters found after `=` padding");
        }
        let val: u8 = match ch.to_ascii_uppercase() {
            'A'..='Z' => (ch.to_ascii_uppercase() as u8) - b'A',
            '2'..='7' => (ch.to_ascii_uppercase() as u8) - b'2' + 26,
            _ => bail!("invalid base32 character `{ch}` in TOTP secret"),
        };
        cleaned.push(val);
    }
    if cleaned.is_empty() {
        bail!("TOTP secret is empty");
    }
    if matches!(cleaned.len() % 8, 1 | 3 | 6) {
        bail!("invalid base32 TOTP secret length");
    }

    let mut out = Vec::with_capacity((cleaned.len() * 5) / 8);
    let mut buf: u32 = 0;
    let mut bits: u32 = 0;
    for val in cleaned {
        buf = (buf << 5) | u32::from(val);
        bits += 5;
        if bits >= 8 {
            bits -= 8;
            out.push(((buf >> bits) & 0xff) as u8);
        }
    }
    if out.is_empty() {
        bail!("TOTP secret decoded to zero bytes");
    }
    Ok(out)
}

/// Extract and decode raw TOTP key bytes from either a base32 string or an `otpauth://totp/...` URI.
pub fn extract_totp_seed(raw: &str) -> Result<Vec<u8>> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        bail!("TOTP secret is empty");
    }
    if trimmed.to_ascii_lowercase().starts_with("otpauth://") {
        let parsed = reqwest::Url::parse(trimmed).map_err(|_| anyhow!("invalid otpauth:// URI"))?;
        if parsed.host_str().map(|h| h.to_ascii_lowercase()).as_deref() != Some("totp") {
            bail!("only `otpauth://totp/...` URIs are supported");
        }
        let secret = parsed
            .query_pairs()
            .find(|(k, _)| k.eq_ignore_ascii_case("secret"))
            .map(|(_, v)| v.into_owned())
            .ok_or_else(|| anyhow!("otpauth://totp URI is missing a `secret=` parameter"))?;
        return decode_base32(&secret);
    }
    decode_base32(trimmed)
}

/// Validate a base32 TOTP seed or `otpauth://totp/...` URI without returning the decoded bytes.
pub fn validate_totp_seed(raw: &str) -> Result<()> {
    let _ = extract_totp_seed(raw)?;
    Ok(())
}

/// Generate a zero-padded RFC 6238 TOTP code (HMAC-SHA1) for `unix_secs`.
pub fn generate_totp(raw_seed: &str, unix_secs: u64, period: u64, digits: u32) -> Result<String> {
    if period == 0 {
        bail!("TOTP period must be greater than zero");
    }
    if !(6..=8).contains(&digits) {
        bail!("TOTP digits must be between 6 and 8");
    }
    let key = extract_totp_seed(raw_seed)?;
    let counter = unix_secs / period;
    let mac = hmac_sha1(&key, &counter.to_be_bytes());
    let offset = usize::from(mac[19] & 0x0f);
    let binary = (u32::from(mac[offset] & 0x7f) << 24)
        | (u32::from(mac[offset + 1]) << 16)
        | (u32::from(mac[offset + 2]) << 8)
        | u32::from(mac[offset + 3]);
    let modulo = 10u32.pow(digits);
    let code = binary % modulo;
    Ok(format!("{code:0width$}", width = digits as usize))
}

/// Generate the current 6-digit TOTP code (30s period) and the number of seconds remaining in this window.
pub fn totp_now(raw_seed: &str) -> Result<(String, u64)> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| anyhow!("system clock is before the Unix epoch"))?
        .as_secs();
    let code = generate_totp(raw_seed, now, DEFAULT_PERIOD_SECS, DEFAULT_DIGITS)?;
    let remaining = DEFAULT_PERIOD_SECS - (now % DEFAULT_PERIOD_SECS);
    Ok((code, remaining))
}

/// RFC 3174 SHA-1. Used solely for RFC 6238 HMAC-SHA1 TOTP compatibility.
fn sha1(data: &[u8]) -> [u8; 20] {
    let mut h0: u32 = 0x6745_2301;
    let mut h1: u32 = 0xefcd_ab89;
    let mut h2: u32 = 0x98ba_dcfe;
    let mut h3: u32 = 0x1032_5476;
    let mut h4: u32 = 0xc3d2_e1f0;

    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut padded = Vec::with_capacity(data.len() + 72);
    padded.extend_from_slice(data);
    padded.push(0x80);
    while padded.len() % 64 != 56 {
        padded.push(0x00);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());

    let mut w = [0u32; 80];
    for block_start in (0..padded.len()).step_by(64) {
        let block = &padded[block_start..block_start + 64];
        for (i, slot) in w.iter_mut().enumerate().take(16) {
            let j = i * 4;
            *slot = u32::from_be_bytes([block[j], block[j + 1], block[j + 2], block[j + 3]]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }

        let (mut a, mut b, mut c, mut d, mut e) = (h0, h1, h2, h3, h4);
        for (i, &wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5a82_7999u32),
                20..=39 => (b ^ c ^ d, 0x6ed9_eba1u32),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8f1b_bcdcu32),
                _ => (b ^ c ^ d, 0xca62_c1d6u32),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }

        h0 = h0.wrapping_add(a);
        h1 = h1.wrapping_add(b);
        h2 = h2.wrapping_add(c);
        h3 = h3.wrapping_add(d);
        h4 = h4.wrapping_add(e);
    }

    let mut digest = [0u8; 20];
    digest[0..4].copy_from_slice(&h0.to_be_bytes());
    digest[4..8].copy_from_slice(&h1.to_be_bytes());
    digest[8..12].copy_from_slice(&h2.to_be_bytes());
    digest[12..16].copy_from_slice(&h3.to_be_bytes());
    digest[16..20].copy_from_slice(&h4.to_be_bytes());
    digest
}

/// RFC 2104 HMAC-SHA1.
fn hmac_sha1(key: &[u8], msg: &[u8]) -> [u8; 20] {
    const BLOCK: usize = 64;
    let mut k_block = [0u8; BLOCK];
    if key.len() > BLOCK {
        let hashed = sha1(key);
        k_block[..20].copy_from_slice(&hashed);
    } else {
        k_block[..key.len()].copy_from_slice(key);
    }

    let mut inner = Vec::with_capacity(BLOCK + msg.len());
    for &b in &k_block {
        inner.push(b ^ 0x36);
    }
    inner.extend_from_slice(msg);
    let inner_hash = sha1(&inner);

    let mut outer = Vec::with_capacity(BLOCK + 20);
    for &b in &k_block {
        outer.push(b ^ 0x5c);
    }
    outer.extend_from_slice(&inner_hash);
    sha1(&outer)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha1_matches_standard_vector() {
        let digest = sha1(b"abc");
        let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(hex, "a9993e364706816aba3e25717850c26c9cd0d89d");
    }

    #[test]
    fn rfc6238_sha1_test_vectors() {
        // RFC 6238 Appendix B test secret: ASCII "12345678901234567890" -> base32.
        let secret = "GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ";
        let vectors = [
            (59u64, "94287082", "287082"),
            (1_111_111_109, "07081804", "081804"),
            (1_111_111_111, "14050471", "050471"),
            (1_234_567_890, "89005924", "005924"),
            (2_000_000_000, "69279037", "279037"),
            (20_000_000_000, "65353130", "353130"),
        ];
        for (ts, expected8, expected6) in vectors {
            assert_eq!(generate_totp(secret, ts, 30, 8).unwrap(), expected8, "8-digit at t={ts}");
            assert_eq!(generate_totp(secret, ts, 30, 6).unwrap(), expected6, "6-digit at t={ts}");
        }
    }

    #[test]
    fn accepts_grouped_lowercase_and_otpauth_uris() {
        let grouped = "gezd-gnbv gy3t qojq gezd gnbv gy3t qojq====";
        let uri = "otpauth://totp/Example:alice?secret=GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ&issuer=Example";
        assert_eq!(generate_totp(grouped, 59, 30, 6).unwrap(), "287082");
        assert_eq!(generate_totp(uri, 59, 30, 6).unwrap(), "287082");
    }

    #[test]
    fn rejects_invalid_base32_and_hotp_uris() {
        assert!(decode_base32("").is_err());
        assert!(decode_base32("NOT-BASE32-0189!").is_err());
        assert!(decode_base32("A").is_err());
        assert!(extract_totp_seed("otpauth://hotp/Example?secret=JBSWY3DPEHPK3PXP").is_err());
        assert!(extract_totp_seed("otpauth://totp/Example?issuer=NoSecret").is_err());
    }
}
