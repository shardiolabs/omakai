//! What a Hugging Face repository holds: its commit and its GGUF files with their sizes,
//! asked of the public API (`GET <base>/api/models/<repo>/revision/<rev>?blobs=true`).
//! What comes back is written by whoever owns the repository, so it is checked and kept
//! short before anyone reads it.

use crate::create::{valid_file, valid_repo, valid_revision};
use anyhow::{Context, Result, anyhow, bail};
use std::time::Duration;

pub const DEFAULT_BASE: &str = "https://huggingface.co";
/// The question is small; a server that takes longer is not waited for.
const TIMEOUT: Duration = Duration::from_secs(10);
/// The most files listed. A repository of quantizations rarely holds more.
const MAX_FILES: usize = 60;

#[derive(Debug, Clone, PartialEq)]
pub struct Listing {
    pub repo: String,
    /// The commit the listing is of.
    pub revision: String,
    /// GGUF files and their sizes in MiB (0 when the server did not say), by path.
    pub files: Vec<(String, u32)>,
    /// More GGUF files are there than are listed.
    pub more: usize,
}

impl Listing {
    /// The size of `file` and, for a split model, of every part of it together.
    pub fn size_mib(&self, file: &str) -> Option<u32> {
        let parts = crate::create::parts(file);
        let sizes: Option<Vec<u32>> = parts.iter().map(|p| self.files.iter().find(|(f, _)| f == p).map(|(_, s)| *s)).collect();
        sizes.map(|s| s.iter().sum())
    }
}

/// List the GGUF files of `repo` at `revision` (its newest commit when `None`).
pub async fn gguf_files(base: &str, repo: &str, revision: Option<&str>) -> Result<Listing> {
    if !valid_repo(repo) {
        bail!("`{repo}` is not a Hugging Face repository. Write it as owner/name.");
    }
    if let Some(rev) = revision
        && !valid_revision(rev)
    {
        bail!("`{rev}` is not a commit id: give the 40-character id, or leave it out for the newest.");
    }
    let url = format!("{}/api/models/{repo}/revision/{}?blobs=true", base.trim_end_matches('/'), revision.unwrap_or("main"));
    let client = reqwest::Client::builder().timeout(TIMEOUT).build().context("cannot set up an HTTP client")?;
    let response = client.get(&url).send().await.map_err(|e| anyhow!("Hugging Face did not answer about {repo} ({e}). Check the network, or pass the commit and size yourself."))?;
    let status = response.status();
    if status.as_u16() == 401 || status.as_u16() == 404 {
        bail!("Hugging Face has no public repository {repo} (HTTP {}). Check the name; a gated or private one cannot be used.", status.as_u16());
    }
    if !status.is_success() {
        bail!("Hugging Face answered HTTP {} about {repo}. Try again later.", status.as_u16());
    }
    let body: serde_json::Value = response.json().await.map_err(|e| anyhow!("Hugging Face's answer about {repo} was not JSON ({e})."))?;
    parse(repo, &body)
}

/// Read the API's answer: `sha` and `siblings: [{rfilename, size}]`.
pub fn parse(repo: &str, body: &serde_json::Value) -> Result<Listing> {
    let revision = body.get("sha").and_then(|s| s.as_str()).filter(|s| valid_revision(s)).ok_or_else(|| anyhow!("Hugging Face did not say which commit {repo} is at."))?;
    let mut files: Vec<(String, u32)> = body
        .get("siblings")
        .and_then(|s| s.as_array())
        .map(|rows| {
            rows.iter()
                .filter_map(|row| {
                    let path = row.get("rfilename")?.as_str()?;
                    let size = row.get("size").and_then(|s| s.as_u64()).or_else(|| row.get("lfs")?.get("size")?.as_u64()).unwrap_or(0);
                    valid_file(path).then(|| (path.to_string(), (size.div_ceil(1024 * 1024)).min(u64::from(u32::MAX)) as u32))
                })
                .collect()
        })
        .unwrap_or_default();
    files.sort();
    let more = files.len().saturating_sub(MAX_FILES);
    files.truncate(MAX_FILES);
    Ok(Listing { repo: repo.to_string(), revision: revision.to_string(), files, more })
}
