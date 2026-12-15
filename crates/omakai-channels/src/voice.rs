//! HTTP media helpers and shared voice transcription re-exports for chat channels.

pub use omakai_core::voice::{
    MAX_AUDIO_BYTES, TRANSCRIBE_TIMEOUT, ext_from_mime_or_path, format_voice_inbound, transcribe_bytes,
};

/// Check whether `media_url` may receive the WhatsApp Bearer token for downloading incoming audio.
/// Allows the exact origin of `api_base` (for tests or a configured proxy) or HTTPS Meta media hosts.
pub fn allowed_media_download_url(media_url: &str, api_base: &str) -> bool {
    let Ok(url) = reqwest::Url::parse(media_url) else { return false };
    if !url.username().is_empty() || url.password().is_some() {
        return false;
    }
    if let Ok(base) = reqwest::Url::parse(api_base)
        && url.scheme() == base.scheme()
        && url.host_str() == base.host_str()
        && url.port_or_known_default() == base.port_or_known_default()
    {
        return true;
    }
    if url.scheme() != "https" || url.port_or_known_default() != Some(443) {
        return false;
    }
    let Some(host) = url.host_str() else { return false };
    let host = host.to_ascii_lowercase();
    const META_SUFFIXES: [&str; 4] = ["whatsapp.com", "whatsapp.net", "fbsbx.com", "fbcdn.net"];
    META_SUFFIXES.iter().any(|suf| host == *suf || host.ends_with(&format!(".{suf}")))
}

/// Read an HTTP response body up to `MAX_AUDIO_BYTES`, rejecting larger payloads before buffering.
pub async fn read_bounded_bytes(mut resp: reqwest::Response) -> Result<Vec<u8>, String> {
    if let Some(len) = resp.content_length()
        && len as usize > MAX_AUDIO_BYTES
    {
        return Err(format!("voice note is larger than {} MiB", MAX_AUDIO_BYTES / (1024 * 1024)));
    }
    let mut buf = Vec::new();
    while let Some(chunk) = resp.chunk().await.map_err(|e| format!("could not read audio bytes: {e}"))? {
        if buf.len().saturating_add(chunk.len()) > MAX_AUDIO_BYTES {
            return Err(format!("voice note is larger than {} MiB", MAX_AUDIO_BYTES / (1024 * 1024)));
        }
        buf.extend_from_slice(&chunk);
    }
    if buf.is_empty() {
        return Err("voice note was empty".into());
    }
    Ok(buf)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allowed_media_urls_restrict_token_destination() {
        assert!(allowed_media_download_url("https://lookaside.fbsbx.com/whatsapp_business/attachments/?mid=1", "https://api.whatsapp.com/agent/v1"));
        assert!(allowed_media_download_url("https://mmg.whatsapp.net/v/t62.7117-24/1", "https://api.whatsapp.com/agent/v1"));
        assert!(allowed_media_download_url("http://127.0.0.1:41234/media-file/1", "http://127.0.0.1:41234"));
        assert!(!allowed_media_download_url("http://lookaside.fbsbx.com/a", "https://api.whatsapp.com/agent/v1"));
        assert!(!allowed_media_download_url("https://evil.example/steal", "https://api.whatsapp.com/agent/v1"));
        assert!(!allowed_media_download_url("https://user:pass@lookaside.fbsbx.com/a", "https://api.whatsapp.com/agent/v1"));
        assert!(!allowed_media_download_url("https://lookaside.fbsbx.com:8443/a", "https://api.whatsapp.com/agent/v1"));
    }
}
