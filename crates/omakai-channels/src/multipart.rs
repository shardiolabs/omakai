//! A `multipart/form-data` body, for the two calls that upload a picture. Written out here
//! because it is thirty lines and the HTTP client's own support would add dependencies.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

pub(crate) struct Form {
    boundary: String,
    body: Vec<u8>,
}

static COUNTER: AtomicU64 = AtomicU64::new(0);

impl Form {
    pub(crate) fn new() -> Self {
        // Long and different each time, so it does not turn up inside a picture.
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default();
        let boundary = format!(
            "omakai-{nanos:032x}-{:016x}-{:08x}",
            COUNTER.fetch_add(1, Ordering::Relaxed),
            std::process::id()
        );
        Self {
            boundary,
            body: Vec::new(),
        }
    }

    pub(crate) fn text(mut self, name: &str, value: &str) -> Self {
        self.body.extend_from_slice(
            format!(
                "--{}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n",
                self.boundary
            )
            .as_bytes(),
        );
        self.body.extend_from_slice(value.as_bytes());
        self.body.extend_from_slice(b"\r\n");
        self
    }

    pub(crate) fn file(mut self, name: &str, filename: &str, mime: &str, bytes: &[u8]) -> Self {
        // A file's name is whatever is on disk. A quote or a line break in it would end the
        // header early, so they are written the way a browser writes them in a form.
        let filename = filename.replace('"', "%22").replace('\r', "%0D").replace('\n', "%0A");
        self.body.extend_from_slice(
            format!(
                "--{}\r\nContent-Disposition: form-data; name=\"{name}\"; filename=\"{filename}\"\r\nContent-Type: {mime}\r\n\r\n",
                self.boundary
            )
            .as_bytes(),
        );
        self.body.extend_from_slice(bytes);
        self.body.extend_from_slice(b"\r\n");
        self
    }

    /// The `Content-Type` header and the finished body.
    pub(crate) fn finish(mut self) -> (String, Vec<u8>) {
        self.body
            .extend_from_slice(format!("--{}--\r\n", self.boundary).as_bytes());
        (
            format!("multipart/form-data; boundary={}", self.boundary),
            self.body,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parts_are_framed_by_the_boundary_in_the_header() {
        let (header, body) = Form::new()
            .text("chat_id", "7")
            .file("photo", "page.jpg", "image/jpeg", &[0xff, 0xd8])
            .finish();
        let boundary = header
            .strip_prefix("multipart/form-data; boundary=")
            .expect("header names the boundary");
        let text = String::from_utf8_lossy(&body);
        assert!(text.starts_with(&format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"chat_id\"\r\n\r\n7\r\n"
        )));
        assert!(
            text.contains(
                "name=\"photo\"; filename=\"page.jpg\"\r\nContent-Type: image/jpeg\r\n\r\n"
            )
        );
        assert!(text.ends_with(&format!("\r\n--{boundary}--\r\n")));
    }

    #[test]
    fn a_file_name_cannot_end_its_header_early() {
        let (_, body) = Form::new().file("document", "a \"b\"\r\nX-Evil: 1.pdf", "application/pdf", b"x").finish();
        let body = String::from_utf8(body).unwrap();
        assert!(body.contains("filename=\"a %22b%22%0D%0AX-Evil: 1.pdf\"\r\nContent-Type: application/pdf"), "{body}");
    }
}
