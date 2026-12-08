//! Finding skills on disk.

use crate::frontmatter;
use anyhow::{Result, anyhow};
use omakai_core::{SkillMeta, SkillSource, paths};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

/// The skills found in a list of directories. Each skill is `<dir>/<any>/SKILL.md`; when a
/// name appears in more than one directory, the earliest directory wins.
///
/// Names, descriptions and bodies are read once and kept until [`SkillSource::reload`], so
/// the index stays byte-stable between prompts.
pub struct Skills {
    dirs: Vec<PathBuf>,
    state: RwLock<State>,
    skip_omarchy: bool,
}

#[derive(Default)]
struct State {
    skills: BTreeMap<String, Loaded>,
    warnings: Vec<String>,
}

struct Loaded {
    meta: SkillMeta,
    body: String,
}

impl Skills {
    /// Skills from the standard places, first name wins: the user's `config_dir()/skills`,
    /// `~/.agents/skills`, the bundled `system_share_dir()/skills`, then Omarchy's own skills.
    pub fn discover() -> Result<Arc<Self>> {
        let home = std::env::var_os("HOME").filter(|h| !h.is_empty()).map(PathBuf::from);
        let omarchy = std::env::var_os("OMARCHY_PATH").filter(|p| !p.is_empty()).map(PathBuf::from);
        Self::with_dirs(search_dirs(
            &paths::config_dir(),
            home.as_deref(),
            &paths::system_share_dir(),
            omarchy.as_deref(),
        ))
    }

    /// Skills from exactly these directories, in priority order. Missing directories are fine.
    pub fn with_dirs(dirs: Vec<PathBuf>) -> Result<Arc<Self>> {
        let state = scan(&dirs, false);
        Ok(Arc::new(Self { dirs, skip_omarchy: false, state: RwLock::new(state) }))
    }

    /// Like `with_dirs`, but leaves out the skills Omarchy ships for coding agents, also when
    /// a directory only links to them (Omarchy links them into `~/.agents/skills`). They are
    /// long and written for large models.
    pub fn without_omarchy(dirs: Vec<PathBuf>) -> Result<Arc<Self>> {
        let state = scan(&dirs, true);
        Ok(Arc::new(Self { dirs, skip_omarchy: true, state: RwLock::new(state) }))
    }

    /// The directories searched, in priority order.
    pub fn dirs(&self) -> &[PathBuf] {
        &self.dirs
    }

    /// One line for each skill that was skipped in the last scan, saying which file and why.
    pub fn warnings(&self) -> Vec<String> {
        self.read().warnings.clone()
    }

    fn read(&self) -> std::sync::RwLockReadGuard<'_, State> {
        self.state.read().unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

impl SkillSource for Skills {
    fn index(&self) -> Vec<SkillMeta> {
        self.read().skills.values().map(|s| s.meta.clone()).collect()
    }

    fn load(&self, name: &str) -> Result<String> {
        self.read()
            .skills
            .get(name)
            .map(|s| s.body.clone())
            .ok_or_else(|| anyhow!("No skill named '{name}'. Run `omakai skill list` to see the installed skills."))
    }

    fn reload(&self) -> Result<()> {
        let state = scan(&self.dirs, self.skip_omarchy);
        *self.state.write().unwrap_or_else(|poisoned| poisoned.into_inner()) = state;
        Ok(())
    }
}

/// The standard search order. `home` is the user's home directory; `omarchy_path` is
/// `$OMARCHY_PATH` when set. Omarchy 4 installs as a package under `/usr/share/omarchy`;
/// older installs are a checkout in `~/.local/share/omarchy`. Both are searched, last.
pub fn search_dirs(
    config_dir: &Path,
    home: Option<&Path>,
    share_dir: &Path,
    omarchy_path: Option<&Path>,
) -> Vec<PathBuf> {
    const OMARCHY_SKILLS: &str = "default/agents/skills";
    let mut dirs = vec![config_dir.join("skills")];
    if let Some(home) = home {
        dirs.push(home.join(".agents/skills"));
    }
    dirs.push(share_dir.join("skills"));
    if let Some(home) = home {
        dirs.push(home.join(".local/share/omarchy").join(OMARCHY_SKILLS));
    }
    if let Some(omarchy) = omarchy_path {
        dirs.push(omarchy.join(OMARCHY_SKILLS));
    }
    dirs.push(Path::new("/usr/share/omarchy").join(OMARCHY_SKILLS));

    let mut unique: Vec<PathBuf> = Vec::with_capacity(dirs.len());
    for dir in dirs {
        if !unique.contains(&dir) {
            unique.push(dir);
        }
    }
    unique
}

const MAX_SKILL_FILE_BYTES: u64 = 256 * 1024;

/// True when `path` really lives in Omarchy's own skills directory.
fn ships_with_omarchy(path: &Path) -> bool {
    let real = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    if real.to_string_lossy().contains("/default/agents/skills/") {
        return true;
    }
    if let Some(root) = std::env::var_os("OMARCHY_PATH").filter(|p| !p.is_empty()) {
        let omarchy_skills = PathBuf::from(root).join("default/agents/skills");
        let omarchy_skills = std::fs::canonicalize(&omarchy_skills).unwrap_or(omarchy_skills);
        if real.starts_with(&omarchy_skills) {
            return true;
        }
    }
    false
}

fn read_skill_bounded(path: &Path) -> std::io::Result<String> {
    use std::io::Read;
    let file = std::fs::File::open(path)?;
    let meta = file.metadata()?;
    if meta.len() > MAX_SKILL_FILE_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::FileTooLarge,
            format!("file exceeds {} bytes", MAX_SKILL_FILE_BYTES),
        ));
    }
    let mut text = String::new();
    file.take(MAX_SKILL_FILE_BYTES + 1).read_to_string(&mut text)?;
    if text.len() as u64 > MAX_SKILL_FILE_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::FileTooLarge,
            format!("file exceeds {} bytes", MAX_SKILL_FILE_BYTES),
        ));
    }
    Ok(text)
}

fn scan(dirs: &[PathBuf], skip_omarchy: bool) -> State {
    let mut state = State::default();
    for dir in dirs {
        let entries = match std::fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => {
                state.warn(format!("Cannot read the skills directory {}: {e}. Check its permissions.", dir.display()));
                continue;
            }
        };
        // Directory order is not defined by the OS; sort so a scan always gives the same result.
        let mut files: Vec<PathBuf> = entries.flatten().map(|e| e.path().join("SKILL.md")).filter(|p| p.is_file()).collect();
        files.sort();

        for path in files {
            if skip_omarchy && ships_with_omarchy(&path) {
                continue;
            }
            let text = match read_skill_bounded(&path) {
                Ok(text) => text,
                Err(e) if e.kind() == std::io::ErrorKind::InvalidData => {
                    state.warn(format!("Skipped skill {}: the file is not UTF-8 text. Save it as UTF-8.", path.display()));
                    continue;
                }
                Err(e) => {
                    state.warn(format!("Skipped skill {}: cannot read it: {e}.", path.display()));
                    continue;
                }
            };
            match frontmatter::parse(&text) {
                Ok(parsed) => {
                    if let Some(winner) = state.skills.get(&parsed.name) {
                        tracing::debug!(skill = %parsed.name, hidden = %path.display(), used = %winner.meta.path.display(), "skill shadowed");
                        continue;
                    }
                    let meta = SkillMeta { name: parsed.name.clone(), description: parsed.description, path };
                    state.skills.insert(parsed.name, Loaded { meta, body: parsed.body });
                }
                Err(reason) => state.warn(format!("Skipped skill {}: {reason}.", path.display())),
            }
        }
    }
    state
}

impl State {
    fn warn(&mut self, message: String) {
        tracing::warn!("{message}");
        self.warnings.push(message);
    }
}
