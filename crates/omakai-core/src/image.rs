//! Validation, magic-byte MIME detection, path normalization, and base64 encoding
//! for inbound user images across CLI, TUI, channels, and the loopback web preview.

use crate::message::ImagePart;
use crate::proto::ImageInput;
use anyhow::{Context, Result, anyhow, bail};
use std::io::Read;
use std::path::{Path, PathBuf};

/// Maximum raw image file size accepted (10 MiB).
pub const MAX_IMAGE_BYTES: usize = 10 * 1024 * 1024;

/// Maximum number of images attached to a single prompt turn.
pub const MAX_IMAGES_PER_TURN: usize = 4;

/// Default prompt text used when a user sends an image without a caption or question.
pub const DEFAULT_IMAGE_PROMPT: &str = "Describe this image.";

/// File extensions recognised when detecting a dropped local image path.
pub const IMAGE_EXTENSIONS: &[&str] = &["png", "jpg", "jpeg", "webp", "gif"];

/// Detect a supported image MIME type strictly from its leading magic bytes.
/// Never trusts file extensions or caller-declared `Content-Type` headers.
pub fn detect_mime(bytes: &[u8]) -> Option<&'static str> {
    if bytes.len() >= 8 && bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Some("image/png");
    }
    if bytes.len() >= 3 && bytes[0] == 0xFF && bytes[1] == 0xD8 && bytes[2] == 0xFF {
        return Some("image/jpeg");
    }
    if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return Some("image/webp");
    }
    if bytes.len() >= 6 && (bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a")) {
        return Some("image/gif");
    }
    None
}

/// Validate raw image bytes (size cap and magic-byte MIME) and encode as an [`ImagePart`].
pub fn load_image_bytes(bytes: &[u8]) -> Result<ImagePart> {
    if bytes.is_empty() {
        bail!("The image is empty.");
    }
    if bytes.len() > MAX_IMAGE_BYTES {
        bail!(
            "The image is too large ({:.1} MiB; limit is {} MiB).",
            bytes.len() as f64 / (1024.0 * 1024.0),
            MAX_IMAGE_BYTES / (1024 * 1024)
        );
    }
    let mime = detect_mime(bytes).ok_or_else(|| {
        anyhow!("Unsupported image format. Send a PNG, JPEG, WebP, or GIF image.")
    })?;
    Ok(ImagePart { mime: mime.to_string(), data_base64: encode_base64(bytes) })
}

/// Read and validate an image from a local file path.
pub fn load_image_file(path: &Path) -> Result<ImagePart> {
    let meta = std::fs::metadata(path)
        .with_context(|| format!("Cannot read image file `{}`.", path.display()))?;
    if !meta.is_file() {
        bail!("`{}` is not a regular file.", path.display());
    }
    if meta.len() > MAX_IMAGE_BYTES as u64 {
        bail!(
            "Image `{}` is too large ({:.1} MiB; limit is {} MiB).",
            path.display(),
            meta.len() as f64 / (1024.0 * 1024.0),
            MAX_IMAGE_BYTES / (1024 * 1024)
        );
    }
    let file = std::fs::File::open(path)
        .with_context(|| format!("Cannot open image file `{}`.", path.display()))?;
    let mut bytes = Vec::with_capacity((meta.len() as usize).min(MAX_IMAGE_BYTES));
    file.take(MAX_IMAGE_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .with_context(|| format!("Cannot read image file `{}`.", path.display()))?;
    load_image_bytes(&bytes).with_context(|| format!("Invalid image `{}`", path.display()))
}

/// Resolve a wire [`ImageInput`] (either inline base64 or a local file path) into a
/// validated [`ImagePart`].
pub fn resolve_image_input(input: &ImageInput) -> Result<ImagePart> {
    resolve_image_input_in(input, None)
}

/// Resolve a wire [`ImageInput`] into a validated [`ImagePart`], resolving relative
/// local file paths against `base_dir` when provided.
pub fn resolve_image_input_in(input: &ImageInput, base_dir: Option<&Path>) -> Result<ImagePart> {
    if let Some(b64) = input.data_base64.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        let payload = strip_data_url_prefix(b64);
        let bytes = decode_base64_bounded(payload, MAX_IMAGE_BYTES)
            .context("The attached image is not valid base64 or exceeds the 10 MiB limit.")?;
        return load_image_bytes(&bytes);
    }
    if let Some(raw_path) = input.path.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        let mut path = normalize_image_path(raw_path)
            .ok_or_else(|| anyhow!("Invalid image path `{raw_path}`."))?;
        if path.is_relative()
            && let Some(dir) = base_dir
        {
            path = dir.join(path);
        }
        return load_image_file(&path);
    }
    bail!("Image attachment is missing both `path` and `data_base64`.");
}

/// Resolve up to [`MAX_IMAGES_PER_TURN`] image inputs.
pub fn resolve_image_inputs(inputs: &[ImageInput]) -> Result<Vec<ImagePart>> {
    resolve_image_inputs_in(inputs, None)
}

/// Resolve up to [`MAX_IMAGES_PER_TURN`] image inputs, resolving relative file paths
/// against `base_dir` when provided.
pub fn resolve_image_inputs_in(inputs: &[ImageInput], base_dir: Option<&Path>) -> Result<Vec<ImagePart>> {
    if inputs.len() > MAX_IMAGES_PER_TURN {
        bail!("Too many images attached ({}; limit is {MAX_IMAGES_PER_TURN} per turn).", inputs.len());
    }
    inputs.iter().map(|input| resolve_image_input_in(input, base_dir)).collect()
}

/// Normalize a user-supplied or drag-and-dropped local path string: strips surrounding
/// quotes, decodes `file://` URIs, unescapes shell-escaped spaces, and expands `~/`.
pub fn normalize_image_path(raw: &str) -> Option<PathBuf> {
    let mut s = raw.trim();
    if s.is_empty() || s.contains('\n') || s.contains('\r') || s.contains('\0') {
        return None;
    }
    if (s.starts_with('\'') && s.ends_with('\'') && s.len() >= 2)
        || (s.starts_with('"') && s.ends_with('"') && s.len() >= 2)
    {
        s = &s[1..s.len() - 1];
    }
    if let Some(rest) = s.strip_prefix("file://") {
        let path_part = rest.strip_prefix("localhost").unwrap_or(rest);
        if !path_part.starts_with('/') {
            return None;
        }
        let decoded = percent_decode(path_part)?;
        return Some(PathBuf::from(decoded));
    }
    if let Some(rest) = s.strip_prefix("~/") {
        return Some(crate::paths::home_dir().join(unescape_shell_path(rest)));
    }
    Some(PathBuf::from(unescape_shell_path(s)))
}

/// Detect whether `input` is a standalone dropped/pasted path to an existing local image
/// file with a recognised image extension and valid magic bytes.
pub fn detect_image_path(input: &str) -> Option<PathBuf> {
    detect_image_path_in(input, None)
}

/// Detect whether `input` is a standalone dropped/pasted path to an existing local image
/// file, resolving relative paths against `base_dir` when provided.
pub fn detect_image_path_in(input: &str, base_dir: Option<&Path>) -> Option<PathBuf> {
    let trimmed = input.trim();
    if trimmed.is_empty() || trimmed.contains('\n') || trimmed.contains('\r') {
        return None;
    }
    let unquoted = trimmed
        .strip_prefix('\'')
        .and_then(|s| s.strip_suffix('\''))
        .or_else(|| trimmed.strip_prefix('"').and_then(|s| s.strip_suffix('"')))
        .unwrap_or(trimmed);
    let looks_like_path = unquoted.starts_with('/')
        || unquoted.starts_with("./")
        || unquoted.starts_with("../")
        || unquoted.starts_with("~/")
        || unquoted.starts_with("file://");
    if !looks_like_path {
        return None;
    }
    let mut path = normalize_image_path(trimmed)?;
    if path.is_relative()
        && let Some(dir) = base_dir
    {
        path = dir.join(path);
    }
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    if !IMAGE_EXTENSIONS.contains(&ext.as_str()) {
        return None;
    }
    let meta = std::fs::metadata(&path).ok()?;
    if !meta.is_file() || meta.len() == 0 || meta.len() > MAX_IMAGE_BYTES as u64 {
        return None;
    }
    let mut file = std::fs::File::open(&path).ok()?;
    let mut header = [0u8; 16];
    let n = file.read(&mut header).ok()?;
    detect_mime(&header[..n])?;
    Some(path)
}

fn strip_data_url_prefix(s: &str) -> &str {
    if let Some(rest) = s.strip_prefix("data:")
        && let Some((meta, payload)) = rest.split_once(',')
        && meta.ends_with(";base64")
    {
        return payload;
    }
    s
}

fn unescape_shell_path(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            if let Some(next) = chars.next() {
                if matches!(next, ' ' | '\'' | '"' | '(' | ')' | '[' | ']' | '&' | ';' | '\\') {
                    out.push(next);
                } else {
                    out.push('\\');
                    out.push(next);
                }
            } else {
                out.push('\\');
            }
        } else {
            out.push(c);
        }
    }
    out
}

fn percent_decode(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return None;
            }
            let hi = hex_val(bytes[i + 1])?;
            let lo = hex_val(bytes[i + 2])?;
            let b = (hi << 4) | lo;
            if b == 0 {
                return None;
            }
            out.push(b);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Standard RFC 4648 base64 encoder (no line breaks).
pub fn encode_base64(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = *chunk.get(1).unwrap_or(&0) as u32;
        let b2 = *chunk.get(2).unwrap_or(&0) as u32;
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((triple >> 18) & 0x3F) as usize] as char);
        out.push(TABLE[((triple >> 12) & 0x3F) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((triple >> 6) & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(triple & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

/// Bounded RFC 4648 base64 decoder. Rejects payloads that would exceed `max_bytes`
/// before allocating large buffers.
pub fn decode_base64_bounded(input: &str, max_bytes: usize) -> Result<Vec<u8>> {
    // Reject absurdly long inputs before walking bytes.
    let max_chars = max_bytes.div_ceil(3).saturating_mul(4).saturating_add(1024);
    if input.len() > max_chars.saturating_mul(2) {
        bail!("Base64 payload exceeds maximum size.");
    }
    let mut out = Vec::with_capacity((input.len() / 4 * 3).min(max_bytes));
    let mut buf = [0u8; 4];
    let mut count = 0usize;
    let mut pad = 0usize;
    for b in input.bytes() {
        if matches!(b, b' ' | b'\n' | b'\r' | b'\t') {
            continue;
        }
        if pad > 0 && b != b'=' {
            bail!("Unexpected character after base64 padding.");
        }
        let val = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            b'=' => {
                pad += 1;
                if pad > 2 {
                    bail!("Invalid base64 padding.");
                }
                0
            }
            _ => bail!("Invalid base64 character."),
        };
        buf[count] = val;
        count += 1;
        if count == 4 {
            let triple = ((buf[0] as u32) << 18)
                | ((buf[1] as u32) << 12)
                | ((buf[2] as u32) << 6)
                | (buf[3] as u32);
            let emit = match pad {
                0 => 3,
                1 => 2,
                2 => 1,
                _ => bail!("Invalid base64 padding."),
            };
            if out.len() + emit > max_bytes {
                bail!("Decoded image exceeds maximum size.");
            }
            out.push(((triple >> 16) & 0xFF) as u8);
            if emit >= 2 {
                out.push(((triple >> 8) & 0xFF) as u8);
            }
            if emit == 3 {
                out.push((triple & 0xFF) as u8);
            }
            count = 0;
            if pad > 0 {
                // No more non-whitespace characters allowed after final padded block.
                pad = 3;
            }
        }
    }
    if count != 0 {
        bail!("Truncated base64 input.");
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    const PNG_TINY: &[u8] = &[
        0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D,
    ];
    const JPEG_TINY: &[u8] = &[0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10];
    const WEBP_TINY: &[u8] = b"RIFF\x24\x00\x00\x00WEBPVP8 ";
    const GIF_TINY: &[u8] = b"GIF89a\x01\x00\x01\x00";

    #[test]
    fn detects_supported_magic_bytes_and_rejects_svg() {
        assert_eq!(detect_mime(PNG_TINY), Some("image/png"));
        assert_eq!(detect_mime(JPEG_TINY), Some("image/jpeg"));
        assert_eq!(detect_mime(WEBP_TINY), Some("image/webp"));
        assert_eq!(detect_mime(GIF_TINY), Some("image/gif"));
        assert_eq!(detect_mime(b"<svg xmlns='http://www.w3.org/2000/svg'/>"), None);
        assert_eq!(detect_mime(b"plain text"), None);
    }

    #[test]
    fn base64_roundtrips_and_enforces_bound() {
        for sample in [b"".as_slice(), b"a", b"ab", b"abc", PNG_TINY, WEBP_TINY] {
            let enc = encode_base64(sample);
            let dec = decode_base64_bounded(&enc, 1024).unwrap();
            assert_eq!(dec, sample);
        }
        let enc = encode_base64(&[42u8; 32]);
        assert!(decode_base64_bounded(&enc, 16).is_err());
    }

    #[test]
    fn resolves_data_url_and_file_inputs() {
        let data_url = format!("data:image/png;base64,{}", encode_base64(PNG_TINY));
        let part = resolve_image_input(&ImageInput {
            path: None,
            data_base64: Some(data_url),
            mime: Some("text/plain".into()), // ignored in favour of magic bytes
        })
        .unwrap();
        assert_eq!(part.mime, "image/png");
        assert_eq!(part.data_base64, encode_base64(PNG_TINY));

        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("shot 1.png");
        std::fs::write(&file, PNG_TINY).unwrap();
        let uri = format!("file://{}", file.to_string_lossy().replace(' ', "%20"));
        assert_eq!(detect_image_path(&uri), Some(file.clone()));
        assert_eq!(detect_image_path(&format!("'{}'", file.display())), Some(file.clone()));

        let fake = dir.path().join("fake.png");
        std::fs::write(&fake, b"<svg/>").unwrap();
        assert_eq!(detect_image_path(&fake.to_string_lossy()), None);
        assert!(load_image_file(&fake).is_err());

        // Relative paths resolve against `base_dir` rather than process cwd.
        assert_eq!(detect_image_path_in("./shot 1.png", Some(dir.path())), Some(dir.path().join("./shot 1.png")));
        let resolved = resolve_image_inputs_in(
            &[ImageInput { path: Some("shot 1.png".into()), data_base64: None, mime: None }],
            Some(dir.path()),
        )
        .unwrap();
        assert_eq!(resolved.len(), 1);
        assert_eq!(resolved[0].mime, "image/png");
    }
}
