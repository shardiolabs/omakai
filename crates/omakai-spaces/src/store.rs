//! Filesystem-backed storage for Spaces and versioned Artifacts.

use anyhow::{Context, Result, anyhow, bail};
use omakai_proto::{ArtifactInfo, SpaceInfo};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// Default Space used when an artifact is written without an active Space.
pub const DEFAULT_SPACE: &str = "inbox";
/// Maximum size of a single artifact file (512 KiB).
pub const MAX_ARTIFACT_BYTES: usize = 512 * 1024;
/// Maximum length of Space instructions injected into turn context.
const CONTEXT_INSTRUCTIONS_CHARS: usize = 1200;

/// Left beside `INSTRUCTIONS.md` when a tool wrote it. The model worded those instructions,
/// perhaps from a page it had read, so a turn that gets them as context is treated as
/// having read untrusted content. Removed when the person sets the instructions themselves.
const TOOL_WRITTEN_MARK: &str = ".instructions-from-tool";

const ALLOWED_FORMATS: &[&str] = &[
    "md", "html", "svg", "txt", "csv", "json", "css", "js", "ts", "py", "sh", "rs", "sql", "yaml", "toml",
];

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
struct SpaceMetaFile {
    description: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    cwd: Option<String>,
    created_at: i64,
    updated_at: i64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
struct ArtifactMetaFile {
    title: String,
    format: String,
    version: u32,
    summary: String,
    created_at: i64,
    updated_at: i64,
}

/// Full details of one Space, including its instructions and artifacts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpaceDetail {
    pub info: SpaceInfo,
    pub instructions: String,
    pub artifacts: Vec<ArtifactInfo>,
}

/// Artifact metadata, file text, and available revision numbers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArtifactContent {
    pub info: ArtifactInfo,
    pub content: String,
    /// Historical versions available (including the current version), sorted ascending.
    pub versions: Vec<u32>,
}

/// Outcome of writing or updating an artifact.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArtifactWriteResult {
    pub info: ArtifactInfo,
    pub previous_version: Option<u32>,
    pub added_lines: usize,
    pub removed_lines: usize,
}

fn now_secs() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

/// Validate a Space or Artifact slug (`[a-z0-9][a-z0-9_-]{0,47}`).
/// Rejects path separators, leading dots, and traversal sequences.
pub fn check_slug(slug: &str) -> Result<()> {
    let ok = !slug.is_empty()
        && slug.len() <= 48
        && slug.chars().next().is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        && slug.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '-' | '_'));
    if !ok {
        bail!(
            "`{slug}` is not a valid name. Use lowercase letters, digits, hyphens, or underscores (e.g. `japan-trip` or `itinerary`)."
        );
    }
    Ok(())
}

/// Normalize an artifact format/extension (e.g. `"markdown"` -> `"md"`, `".HTML"` -> `"html"`).
pub fn normalize_format(raw: &str) -> Result<&'static str> {
    let cleaned = raw.trim().trim_start_matches('.').to_ascii_lowercase();
    let mapped = match cleaned.as_str() {
        "" | "md" | "markdown" => "md",
        "html" | "htm" => "html",
        "svg" => "svg",
        "txt" | "text" => "txt",
        "csv" => "csv",
        "json" => "json",
        "css" => "css",
        "js" | "mjs" | "javascript" => "js",
        "ts" | "typescript" => "ts",
        "py" | "python" => "py",
        "sh" | "bash" => "sh",
        "rs" | "rust" => "rs",
        "sql" => "sql",
        "yaml" | "yml" => "yaml",
        "toml" => "toml",
        other => {
            bail!(
                "unsupported artifact format `{other}`. Supported formats: {}",
                ALLOWED_FORMATS.join(", ")
            );
        }
    };
    Ok(mapped)
}

/// Local store for Spaces and Artifacts under `root/<space>/`.
#[derive(Debug, Clone)]
pub struct Spaces {
    root: PathBuf,
}

impl Spaces {
    pub fn default_dir() -> Self {
        Self::new(omakai_proto::paths::data_dir().join("spaces"))
    }

    pub fn new(root: PathBuf) -> Self {
        Self { root }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn space_dir(&self, space: &str) -> Result<PathBuf> {
        check_slug(space)?;
        Ok(self.root.join(space))
    }

    pub fn artifacts_dir(&self, space: &str) -> Result<PathBuf> {
        Ok(self.space_dir(space)?.join("artifacts"))
    }

    fn space_meta_path(&self, space: &str) -> Result<PathBuf> {
        Ok(self.space_dir(space)?.join("space.toml"))
    }

    fn instructions_path(&self, space: &str) -> Result<PathBuf> {
        Ok(self.space_dir(space)?.join("INSTRUCTIONS.md"))
    }

    fn artifact_meta_path(&self, space: &str, name: &str) -> Result<PathBuf> {
        check_slug(name)?;
        Ok(self.artifacts_dir(space)?.join(".meta").join(format!("{name}.toml")))
    }

    fn history_dir(&self, space: &str) -> Result<PathBuf> {
        Ok(self.artifacts_dir(space)?.join(".history"))
    }

    fn read_space_meta(&self, space: &str) -> Result<Option<SpaceMetaFile>> {
        let path = self.space_meta_path(space)?;
        match std::fs::read_to_string(&path) {
            Ok(text) => toml::from_str(&text)
                .map(Some)
                .with_context(|| format!("cannot parse {}", path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e).with_context(|| format!("cannot read {}", path.display())),
        }
    }

    fn write_space_meta(&self, space: &str, meta: &SpaceMetaFile) -> Result<()> {
        let dir = self.space_dir(space)?;
        let path = self.space_meta_path(space)?;
        let body = toml::to_string_pretty(meta).context("cannot serialize space.toml")?;
        write_atomic(&dir, &path, &body)
    }

    fn read_artifact_meta(&self, space: &str, name: &str) -> Result<Option<ArtifactMetaFile>> {
        let path = self.artifact_meta_path(space, name)?;
        match std::fs::read_to_string(&path) {
            Ok(text) => toml::from_str(&text)
                .map(Some)
                .with_context(|| format!("cannot parse {}", path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e).with_context(|| format!("cannot read {}", path.display())),
        }
    }

    fn write_artifact_meta(&self, space: &str, name: &str, meta: &ArtifactMetaFile) -> Result<()> {
        let path = self.artifact_meta_path(space, name)?;
        let dir = path.parent().unwrap_or_else(|| Path::new("."));
        let body = toml::to_string_pretty(meta).context("cannot serialize artifact metadata")?;
        write_atomic(dir, &path, &body)
    }

    /// Create or update a Space. Returns its [`SpaceInfo`].
    pub fn create_space(
        &self,
        name: &str,
        description: &str,
        cwd: Option<String>,
        instructions: Option<&str>,
    ) -> Result<SpaceInfo> {
        check_slug(name)?;
        let now = now_secs();
        let existing = self.read_space_meta(name)?;
        let created_at = existing.as_ref().map(|m| m.created_at).filter(|&t| t > 0).unwrap_or(now);
        let meta = SpaceMetaFile {
            description: description.trim().to_string(),
            cwd: cwd.map(|c| c.trim().to_string()).filter(|c| !c.is_empty()),
            created_at,
            updated_at: now,
        };
        let artifacts_dir = self.artifacts_dir(name)?;
        ensure_private_dir(&artifacts_dir)?;
        self.write_space_meta(name, &meta)?;
        if let Some(inst) = instructions {
            let dir = self.space_dir(name)?;
            let inst_path = self.instructions_path(name)?;
            write_atomic(&dir, &inst_path, inst)?;
            self.clear_tool_written_mark(name)?;
        }
        self.space_info(name)?
            .ok_or_else(|| anyhow!("space `{name}` was created but could not be read back"))
    }

    /// Ensure a Space exists; creates a blank one if missing.
    pub fn ensure_space(&self, name: &str) -> Result<SpaceInfo> {
        if let Some(info) = self.space_info(name)? {
            return Ok(info);
        }
        let desc = if name == DEFAULT_SPACE { "Default space for quick artifacts" } else { "" };
        self.create_space(name, desc, None, None)
    }

    /// Update a Space's `INSTRUCTIONS.md` with the person's own text (the CLI and the
    /// chat). Creates the Space if needed. The instructions count as theirs from then on.
    pub fn set_instructions(&self, name: &str, instructions: &str) -> Result<SpaceInfo> {
        self.write_instructions(name, instructions)?;
        self.clear_tool_written_mark(name)?;
        self.space_info(name)?
            .ok_or_else(|| anyhow!("space `{name}` could not be read back"))
    }

    /// Update a Space's `INSTRUCTIONS.md` with text a tool call carried. The mark is
    /// written first: if the write stops halfway, the Space reads as untrusted, not trusted.
    pub fn set_instructions_from_tool(&self, name: &str, instructions: &str) -> Result<SpaceInfo> {
        self.ensure_space(name)?;
        let dir = self.space_dir(name)?;
        write_atomic(&dir, &dir.join(TOOL_WRITTEN_MARK), "")?;
        self.write_instructions(name, instructions)?;
        self.space_info(name)?
            .ok_or_else(|| anyhow!("space `{name}` could not be read back"))
    }

    /// Whether the Space has instructions that a tool wrote and the person has not set
    /// again since. A turn bound to such a Space starts as one that read untrusted content.
    pub fn instructions_from_tool(&self, name: &str) -> bool {
        let Ok(dir) = self.space_dir(name) else { return false };
        std::fs::symlink_metadata(dir.join(TOOL_WRITTEN_MARK)).is_ok() && !self.instructions(name).trim().is_empty()
    }

    /// The text of `INSTRUCTIONS.md`, empty when there is none. A link is not followed:
    /// what it leads to is not this Space's text.
    pub fn instructions(&self, name: &str) -> String {
        let Ok(path) = self.instructions_path(name) else { return String::new() };
        match read_plain(&path) {
            Ok(text) => text,
            Err(e) => {
                if std::fs::symlink_metadata(&path).is_ok() {
                    tracing::warn!("the instructions of space `{name}` are not used: {e:#}");
                }
                String::new()
            }
        }
    }

    fn write_instructions(&self, name: &str, instructions: &str) -> Result<()> {
        self.ensure_space(name)?;
        let dir = self.space_dir(name)?;
        let path = self.instructions_path(name)?;
        write_atomic(&dir, &path, instructions)?;
        self.touch_space(name)
    }

    fn clear_tool_written_mark(&self, name: &str) -> Result<()> {
        let mark = self.space_dir(name)?.join(TOOL_WRITTEN_MARK);
        match std::fs::remove_file(&mark) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e).with_context(|| format!("cannot remove {}", mark.display())),
        }
    }

    fn touch_space(&self, name: &str) -> Result<()> {
        let now = now_secs();
        let mut meta = self.read_space_meta(name)?.unwrap_or(SpaceMetaFile {
            description: String::new(),
            cwd: None,
            created_at: now,
            updated_at: now,
        });
        meta.updated_at = now;
        self.write_space_meta(name, &meta)
    }

    /// Return metadata for one Space, or `None` if it does not exist.
    pub fn space_info(&self, name: &str) -> Result<Option<SpaceInfo>> {
        let dir = self.space_dir(name)?;
        if !dir.is_dir() {
            return Ok(None);
        }
        let meta = self.read_space_meta(name)?.unwrap_or_default();
        let artifacts = self.list_artifacts(name)?;
        Ok(Some(SpaceInfo {
            name: name.to_string(),
            description: meta.description,
            cwd: meta.cwd,
            artifacts: artifacts.len() as u32,
            updated_at: meta.updated_at,
            path: dir.display().to_string(),
        }))
    }

    /// Read a Space's metadata, `INSTRUCTIONS.md`, and artifacts.
    pub fn get_space(&self, name: &str) -> Result<Option<SpaceDetail>> {
        let Some(info) = self.space_info(name)? else { return Ok(None) };
        let instructions = self.instructions(name);
        let artifacts = self.list_artifacts(name)?;
        Ok(Some(SpaceDetail { info, instructions, artifacts }))
    }

    /// List all Spaces, most recently updated first (ties broken by name).
    pub fn list_spaces(&self) -> Result<Vec<SpaceInfo>> {
        let entries = match std::fs::read_dir(&self.root) {
            Ok(rd) => rd,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(vec![]),
            Err(e) => return Err(e).with_context(|| format!("cannot read {}", self.root.display())),
        };
        let mut spaces = Vec::new();
        for entry in entries {
            let entry = entry?;
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            let Some(name) = entry.file_name().to_str().map(str::to_string) else { continue };
            if check_slug(&name).is_err() {
                continue;
            }
            if let Some(info) = self.space_info(&name)? {
                spaces.push(info);
            }
        }
        spaces.sort_by(|a, b| b.updated_at.cmp(&a.updated_at).then_with(|| a.name.cmp(&b.name)));
        Ok(spaces)
    }

    /// Delete a Space and all its artifacts. Returns `true` if it existed.
    pub fn remove_space(&self, name: &str) -> Result<bool> {
        let dir = self.space_dir(name)?;
        if !dir.exists() {
            return Ok(false);
        }
        std::fs::remove_dir_all(&dir).with_context(|| format!("cannot remove space {}", dir.display()))?;
        Ok(true)
    }

    /// List all artifacts in a Space, most recently updated first (ties broken by name).
    /// Also picks up plain files dropped directly into `artifacts/` by the user.
    pub fn list_artifacts(&self, space: &str) -> Result<Vec<ArtifactInfo>> {
        let dir = self.artifacts_dir(space)?;
        refuse_linked_dir(&dir)?;
        let rd = match std::fs::read_dir(&dir) {
            Ok(rd) => rd,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(vec![]),
            Err(e) => return Err(e).with_context(|| format!("cannot read {}", dir.display())),
        };
        let mut by_name: BTreeMap<String, ArtifactInfo> = BTreeMap::new();
        for entry in rd {
            let entry = entry?;
            let path = entry.path();
            // A link is not an artifact: reading it would read whatever it leads to, and
            // a write would copy that into `.history/`. `DirEntry::metadata` does not
            // follow links, so the size and time below are the entry's own.
            if !entry.file_type().is_ok_and(|t| t.is_file()) {
                continue;
            }
            let Some(fname) = entry.file_name().to_str().map(str::to_string) else { continue };
            if fname.starts_with('.') {
                continue;
            }
            let Some((stem, ext)) = fname.rsplit_once('.') else { continue };
            if check_slug(stem).is_err() {
                continue;
            }
            let Ok(fmt) = normalize_format(ext) else { continue };
            let fs_meta = entry.metadata()?;
            let mtime = fs_meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_secs() as i64)
                .unwrap_or(0);
            let meta = self.read_artifact_meta(space, stem)?.unwrap_or(ArtifactMetaFile {
                title: stem.to_string(),
                format: fmt.to_string(),
                version: 1,
                summary: String::new(),
                created_at: mtime,
                updated_at: mtime,
            });
            let info = ArtifactInfo {
                space: space.to_string(),
                name: stem.to_string(),
                title: if meta.title.is_empty() { stem.to_string() } else { meta.title },
                format: fmt.to_string(),
                version: meta.version.max(1),
                path: path.display().to_string(),
                summary: meta.summary,
                updated_at: if meta.updated_at > 0 { meta.updated_at } else { mtime },
                bytes: fs_meta.len(),
                url: None,
            };
            by_name.insert(stem.to_string(), info);
        }
        let mut out: Vec<ArtifactInfo> = by_name.into_values().collect();
        out.sort_by(|a, b| b.updated_at.cmp(&a.updated_at).then_with(|| a.name.cmp(&b.name)));
        Ok(out)
    }

    /// Resolve an artifact's current file path and metadata by slug (accepts `name` or `name.ext`).
    pub fn find_artifact(&self, space: &str, raw_name: &str) -> Result<Option<ArtifactInfo>> {
        let slug = strip_optional_ext(raw_name)?;
        let list = self.list_artifacts(space)?;
        Ok(list.into_iter().find(|a| a.name == slug))
    }

    /// Return all available version numbers for an artifact (sorted ascending, current version last).
    pub fn artifact_versions(&self, space: &str, raw_name: &str) -> Result<Vec<u32>> {
        let info = self
            .find_artifact(space, raw_name)?
            .ok_or_else(|| anyhow!("no artifact `{raw_name}` in space `{space}`"))?;
        let mut versions = vec![info.version];
        let hdir = self.history_dir(space)?;
        refuse_linked_dir(&hdir)?;
        let prefix = format!("{}.v", info.name);
        if let Ok(rd) = std::fs::read_dir(&hdir) {
            for entry in rd.flatten() {
                if !entry.file_type().is_ok_and(|t| t.is_file()) {
                    continue;
                }
                let Some(fname) = entry.file_name().to_str().map(str::to_string) else { continue };
                if let Some(rest) = fname.strip_prefix(&prefix)
                    && let Some((ver_str, _ext)) = rest.split_once('.')
                    && let Ok(ver) = ver_str.parse::<u32>()
                    && !versions.contains(&ver)
                {
                    versions.push(ver);
                }
            }
        }
        versions.sort_unstable();
        Ok(versions)
    }

    fn version_file_path(&self, space: &str, info: &ArtifactInfo, version: u32) -> Result<PathBuf> {
        if version == info.version {
            return Ok(PathBuf::from(&info.path));
        }
        let hdir = self.history_dir(space)?;
        refuse_linked_dir(&hdir)?;
        // Format could theoretically have changed across versions; look up exact `.v<N>.*`.
        let exact = hdir.join(format!("{}.v{version}.{}", info.name, info.format));
        if is_plain_file(&exact) {
            return Ok(exact);
        }
        let prefix = format!("{}.v{version}.", info.name);
        if let Ok(rd) = std::fs::read_dir(&hdir) {
            for entry in rd.flatten() {
                if entry.file_type().is_ok_and(|t| t.is_file())
                    && entry.file_name().to_str().is_some_and(|f| f.starts_with(&prefix))
                {
                    return Ok(entry.path());
                }
            }
        }
        bail!("version v{version} of artifact `{}` was not found in space `{space}`", info.name)
    }

    /// Read an artifact's current content or a specific historical revision.
    pub fn read_artifact(&self, space: &str, raw_name: &str, version: Option<u32>) -> Result<ArtifactContent> {
        let mut info = self
            .find_artifact(space, raw_name)?
            .ok_or_else(|| {
                anyhow!(
                    "no artifact `{raw_name}` in space `{space}`. List artifacts with: omakai artifact list {space}"
                )
            })?;
        let versions = self.artifact_versions(space, &info.name)?;
        let target_ver = version.unwrap_or(info.version);
        let path = self.version_file_path(space, &info, target_ver)?;
        let content = read_plain(&path)?;
        info.version = target_ver;
        info.bytes = content.len() as u64;
        Ok(ArtifactContent { info, content, versions })
    }

    /// Create or update an artifact inside `space`, snapshotting the previous version under
    /// `artifacts/.history/` before overwriting.
    pub fn write_artifact(
        &self,
        space: &str,
        raw_name: &str,
        format: &str,
        title: Option<&str>,
        content: &str,
        summary: Option<&str>,
    ) -> Result<ArtifactWriteResult> {
        check_slug(space)?;
        let name = strip_optional_ext(raw_name)?;
        let fmt = normalize_format(format)?;
        if content.len() > MAX_ARTIFACT_BYTES {
            bail!(
                "artifact `{name}` is {} bytes, exceeding the {} KiB limit",
                content.len(),
                MAX_ARTIFACT_BYTES / 1024
            );
        }

        self.ensure_space(space)?;
        let adir = self.artifacts_dir(space)?;
        refuse_linked_dir(&adir)?;
        ensure_private_dir(&adir)?;

        let existing = self.find_artifact(space, &name)?;
        let now = now_secs();
        let (version, previous_version, prev_text, created_at) = if let Some(prev) = existing {
            // The file may have been swapped for a link since it was listed: then nothing
            // of what the link leads to is kept as a revision.
            let old_text = read_plain(Path::new(&prev.path)).unwrap_or_default();
            // Snapshot the previous version before overwriting so nothing is ever lost.
            let hdir = self.history_dir(space)?;
            refuse_linked_dir(&hdir)?;
            let snap = hdir.join(format!("{}.v{}.{}", prev.name, prev.version, prev.format));
            write_atomic(&hdir, &snap, &old_text)?;
            // If format changed, remove the old extension file after snapshotting it.
            if prev.format != fmt {
                let _ = std::fs::remove_file(&prev.path);
            }
            let prev_meta = self.read_artifact_meta(space, &name)?;
            let created = prev_meta.map(|m| m.created_at).filter(|&t| t > 0).unwrap_or(now);
            (prev.version + 1, Some(prev.version), Some(old_text), created)
        } else {
            (1, None, None, now)
        };

        let target_path = adir.join(format!("{name}.{fmt}"));
        write_atomic(&adir, &target_path, content)?;

        let title_str = title
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| name.clone());
        let summary_str = summary.map(str::trim).unwrap_or("").to_string();

        let meta = ArtifactMetaFile {
            title: title_str.clone(),
            format: fmt.to_string(),
            version,
            summary: summary_str.clone(),
            created_at,
            updated_at: now,
        };
        self.write_artifact_meta(space, &name, &meta)?;
        self.touch_space(space)?;

        let (added_lines, removed_lines) = match prev_text.as_deref() {
            Some(old) => line_change_counts(old, content),
            None => (content.lines().count(), 0),
        };

        let info = ArtifactInfo {
            space: space.to_string(),
            name,
            title: title_str,
            format: fmt.to_string(),
            version,
            path: target_path.display().to_string(),
            summary: summary_str,
            updated_at: now,
            bytes: content.len() as u64,
            url: None,
        };

        Ok(ArtifactWriteResult { info, previous_version, added_lines, removed_lines })
    }

    /// Produce a concise unified line diff between two revisions of an artifact.
    pub fn diff_artifact(
        &self,
        space: &str,
        raw_name: &str,
        from_version: Option<u32>,
        to_version: Option<u32>,
    ) -> Result<String> {
        let current = self
            .find_artifact(space, raw_name)?
            .ok_or_else(|| anyhow!("no artifact `{raw_name}` in space `{space}`"))?;
        let versions = self.artifact_versions(space, &current.name)?;
        let to_v = to_version.unwrap_or(current.version);
        let from_v = from_version.unwrap_or_else(|| {
            versions.iter().copied().rev().find(|&v| v < to_v).unwrap_or(to_v)
        });
        if from_v == to_v {
            return Ok(format!("(only one version: v{to_v})"));
        }
        let old = self.read_artifact(space, &current.name, Some(from_v))?;
        let new = self.read_artifact(space, &current.name, Some(to_v))?;
        Ok(unified_diff(
            &format!("{}.v{from_v}.{}", current.name, current.format),
            &format!("{}.v{to_v}.{}", current.name, current.format),
            &old.content,
            &new.content,
        ))
    }

    /// Delete an artifact, its metadata, and its revision snapshots. Returns `true` if it existed.
    pub fn remove_artifact(&self, space: &str, raw_name: &str) -> Result<bool> {
        let Some(info) = self.find_artifact(space, raw_name)? else { return Ok(false) };
        let _ = std::fs::remove_file(&info.path);
        let meta_path = self.artifact_meta_path(space, &info.name)?;
        let _ = std::fs::remove_file(&meta_path);
        let hdir = self.history_dir(space)?;
        let prefix = format!("{}.v", info.name);
        if let Ok(rd) = std::fs::read_dir(&hdir) {
            for entry in rd.flatten() {
                if entry.file_name().to_str().is_some_and(|f| f.starts_with(&prefix)) {
                    let _ = std::fs::remove_file(entry.path());
                }
            }
        }
        let _ = self.touch_space(space);
        Ok(true)
    }

    /// True when an artifact file references another sibling artifact in the same Space
    /// (e.g. `dashboard.html` loading `./data.json` or `chart.svg`).
    pub fn references_sibling(&self, space: &str, info: &ArtifactInfo) -> bool {
        let Ok(content) = read_plain(Path::new(&info.path)) else { return false };
        let Ok(all) = self.list_artifacts(space) else { return false };
        let self_file = format!("{}.{}", info.name, info.format);
        all.iter().any(|other| {
            let fname = format!("{}.{}", other.name, other.format);
            fname != self_file && content.contains(&fname)
        })
    }

    /// Compact context block injected into the turn's `<context>` when a Space is active.
    /// Deterministic for a given Space state so prompt read-ahead stays cache-friendly.
    pub fn context_block(&self, space: &str) -> Result<String> {
        let Some(detail) = self.get_space(space)? else {
            return Ok(format!("Space: {space} (not created yet)"));
        };
        let mut lines = Vec::new();
        if detail.info.description.is_empty() {
            lines.push(format!("Space: {}", detail.info.name));
        } else {
            lines.push(format!("Space: {} ({})", detail.info.name, detail.info.description));
        }
        if let Some(ref cwd) = detail.info.cwd {
            lines.push(format!("Space cwd: {cwd}"));
        }
        let inst = detail.instructions.trim();
        if !inst.is_empty() {
            let trimmed = cut_chars(inst, CONTEXT_INSTRUCTIONS_CHARS);
            lines.push(format!("Space instructions: {}", trimmed.replace('\n', " ")));
        }
        if !detail.artifacts.is_empty() {
            // Sort by name for deterministic prefix stability across turns.
            let mut names: Vec<String> = detail
                .artifacts
                .iter()
                .map(|a| format!("{}.{} (v{})", a.name, a.format, a.version))
                .collect();
            names.sort();
            lines.push(format!("Space artifacts: {}", names.join(", ")));
        }
        Ok(lines.join("\n"))
    }
}

fn strip_optional_ext(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    let stem = match trimmed.rsplit_once('.') {
        Some((s, ext)) if normalize_format(ext).is_ok() => s,
        _ => trimmed,
    };
    check_slug(stem)?;
    Ok(stem.to_string())
}

fn cut_chars(text: &str, max: usize) -> String {
    match text.char_indices().nth(max) {
        Some((at, _)) => format!("{}…", text[..at].trim_end()),
        None => text.to_string(),
    }
}

fn line_change_counts(old: &str, new: &str) -> (usize, usize) {
    let old_lines: Vec<&str> = old.lines().collect();
    let new_lines: Vec<&str> = new.lines().collect();
    let ops = diff_ops(&old_lines, &new_lines);
    let mut added = 0;
    let mut removed = 0;
    for op in ops {
        match op {
            DiffOp::Add(_) => added += 1,
            DiffOp::Del(_) => removed += 1,
            DiffOp::Eq(_) => {}
        }
    }
    (added, removed)
}

#[derive(Debug, Clone, Copy)]
enum DiffOp<'a> {
    Eq(&'a str),
    Del(&'a str),
    Add(&'a str),
}

/// Simple LCS-based line diff (falls back to replace-all if input exceeds 600x600 cells).
fn diff_ops<'a>(old: &[&'a str], new: &[&'a str]) -> Vec<DiffOp<'a>> {
    if old.len().saturating_mul(new.len()) > 360_000 {
        let mut ops = Vec::with_capacity(old.len() + new.len());
        ops.extend(old.iter().copied().map(DiffOp::Del));
        ops.extend(new.iter().copied().map(DiffOp::Add));
        return ops;
    }
    let m = old.len();
    let n = new.len();
    let mut dp = vec![0u32; (m + 1) * (n + 1)];
    let idx = |i: usize, j: usize| i * (n + 1) + j;
    for i in (0..m).rev() {
        for j in (0..n).rev() {
            dp[idx(i, j)] = if old[i] == new[j] {
                dp[idx(i + 1, j + 1)] + 1
            } else {
                dp[idx(i + 1, j)].max(dp[idx(i, j + 1)])
            };
        }
    }
    let mut ops = Vec::with_capacity(m + n);
    let (mut i, mut j) = (0, 0);
    while i < m && j < n {
        if old[i] == new[j] {
            ops.push(DiffOp::Eq(old[i]));
            i += 1;
            j += 1;
        } else if dp[idx(i + 1, j)] >= dp[idx(i, j + 1)] {
            ops.push(DiffOp::Del(old[i]));
            i += 1;
        } else {
            ops.push(DiffOp::Add(new[j]));
            j += 1;
        }
    }
    while i < m {
        ops.push(DiffOp::Del(old[i]));
        i += 1;
    }
    while j < n {
        ops.push(DiffOp::Add(new[j]));
        j += 1;
    }
    ops
}

fn unified_diff(old_label: &str, new_label: &str, old: &str, new: &str) -> String {
    let old_lines: Vec<&str> = old.lines().collect();
    let new_lines: Vec<&str> = new.lines().collect();
    let ops = diff_ops(&old_lines, &new_lines);
    let mut out = format!("--- {old_label}\n+++ {new_label}\n");
    let has_change = ops.iter().any(|op| !matches!(op, DiffOp::Eq(_)));
    if !has_change {
        out.push_str("(no changes)\n");
        return out;
    }
    // Show changed lines with 2 lines of surrounding context.
    let context = 2usize;
    let mut show = vec![false; ops.len()];
    for (idx, op) in ops.iter().enumerate() {
        if !matches!(op, DiffOp::Eq(_)) {
            let start = idx.saturating_sub(context);
            let end = (idx + context + 1).min(ops.len());
            for flag in &mut show[start..end] {
                *flag = true;
            }
        }
    }
    let mut prev_shown = true;
    for (idx, op) in ops.iter().enumerate() {
        if !show[idx] {
            prev_shown = false;
            continue;
        }
        if !prev_shown && idx > 0 {
            out.push_str("...\n");
        }
        prev_shown = true;
        match op {
            DiffOp::Eq(l) => {
                out.push_str("  ");
                out.push_str(l);
                out.push('\n');
            }
            DiffOp::Del(l) => {
                out.push_str("- ");
                out.push_str(l);
                out.push('\n');
            }
            DiffOp::Add(l) => {
                out.push_str("+ ");
                out.push_str(l);
                out.push('\n');
            }
        }
    }
    out
}

/// True for a regular file that is not a link.
fn is_plain_file(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_file())
}

/// Read a file of a Space, never through a link: a link in a Space would otherwise let a
/// read-only tool return any file the user can read.
fn read_plain(path: &Path) -> Result<String> {
    let meta = std::fs::symlink_metadata(path).with_context(|| format!("cannot read {}", path.display()))?;
    if !meta.file_type().is_file() {
        bail!(
            "{} is a link or not a regular file, so it is not read. Replace it with a copy of the file it points to.",
            path.display()
        );
    }
    std::fs::read_to_string(path).with_context(|| format!("cannot read {}", path.display()))
}

/// Refuse a directory of a Space that is a link: everything under it would be read from
/// and written to wherever it leads. A missing directory is fine.
fn refuse_linked_dir(dir: &Path) -> Result<()> {
    if std::fs::symlink_metadata(dir).is_ok_and(|m| m.file_type().is_symlink()) {
        bail!(
            "{} is a link, so it is not used. Replace it with a real directory holding the files.",
            dir.display()
        );
    }
    Ok(())
}

fn ensure_private_dir(dir: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)
            .with_context(|| format!("cannot create {}", dir.display()))?;
        let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
    }
    #[cfg(not(unix))]
    std::fs::create_dir_all(dir).with_context(|| format!("cannot create {}", dir.display()))?;
    Ok(())
}

fn write_atomic(dir: &Path, path: &Path, content: &str) -> Result<()> {
    use std::io::Write;
    static TMP_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

    ensure_private_dir(dir)?;
    let n = TMP_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let stem = path.file_name().and_then(|s| s.to_str()).unwrap_or("space");
    let tmp = dir.join(format!(".{stem}.{}.{n}.tmp", std::process::id()));
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts.open(&tmp).with_context(|| format!("cannot write {}", tmp.display()))?;
    if let Err(e) = file.write_all(content.as_bytes()).and_then(|()| file.sync_all()) {
        drop(file);
        let _ = std::fs::remove_file(&tmp);
        return Err(e).with_context(|| format!("cannot write {}", path.display()));
    }
    drop(file);
    if let Err(e) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e).with_context(|| format!("cannot replace {}", path.display()));
    }
    Ok(())
}
