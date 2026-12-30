//! Finding and managing skills on disk.

use crate::frontmatter::{self, NAME_RULE, valid_name};
use crate::manage;
use crate::{MAX_DESCRIPTION_CHARS, MAX_SKILL_BYTES};
use anyhow::{Context, Result, anyhow, bail};
use omakai_core::{Config, SkillMeta, SkillSource, SystemProfile, paths};
use omakai_proto::{SkillDetail, SkillInfo, SkillInstallParams};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};

/// Left in a user skill's directory when a tool wrote it with a body longer than the
/// question about it showed. The person approved text they did not see all of, so loading
/// that skill counts as reading untrusted content until they delete this file.
pub const UNSEEN_MARK: &str = ".not-shown-in-full";

/// Where a skill was discovered from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SkillOrigin {
    User,
    Agents,
    Bundled,
    Omarchy,
}

impl SkillOrigin {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Agents => "agents",
            Self::Bundled => "bundled",
            Self::Omarchy => "omarchy",
        }
    }
}

/// The skills found in a list of directories. Each skill is `<dir>/<any>/SKILL.md`; when a
/// name appears in more than one directory, the earliest directory wins.
///
/// Names, descriptions and bodies are kept in memory until [`SkillSource::reload`] or
/// [`SkillSource::refresh_if_changed`], so the index stays byte-stable between prompts.
pub struct Skills {
    dirs: Vec<PathBuf>,
    sources: Vec<(PathBuf, SkillOrigin)>,
    user_dir: PathBuf,
    config_path: Option<PathBuf>,
    skip_omarchy: bool,
    /// `None`: unrestricted (no capability filter). `Some(set)`: only skills whose
    /// `requires` list is a subset of `set` are visible or loadable.
    capabilities: Option<BTreeSet<String>>,
    state: RwLock<State>,
    mutate: Mutex<()>,
}

#[derive(Default)]
struct State {
    skills: BTreeMap<String, Loaded>,
    disabled: BTreeSet<String>,
    warnings: Vec<String>,
    fingerprint: Fingerprint,
}

struct Loaded {
    meta: SkillMeta,
    body: String,
    approval_policy: Option<String>,
    origin: SkillOrigin,
    files: Vec<String>,
}

#[derive(Default, Clone, PartialEq, Eq)]
struct Fingerprint {
    config: Option<FileStamp>,
    dirs: Vec<DirStamp>,
}

#[derive(Clone, PartialEq, Eq)]
struct DirStamp {
    exists: bool,
    dir: Option<FileStamp>,
    entries: Vec<EntryStamp>,
}

#[derive(Clone, PartialEq, Eq)]
struct EntryStamp {
    name: String,
    skill_md: Option<FileStamp>,
    companions: Vec<(String, FileStamp)>,
}

#[derive(Clone, PartialEq, Eq)]
struct FileStamp {
    len: u64,
    mtime_sec: i64,
    mtime_nsec: i64,
    ctime_sec: i64,
    ctime_nsec: i64,
    ino: u64,
}

impl Skills {
    /// Skills from the standard places, first name wins: the user's `config_dir()/skills`,
    /// `~/.agents/skills`, the bundled `system_share_dir()/skills`, then Omarchy's own skills.
    pub fn discover() -> Result<Arc<Self>> {
        let home = std::env::var_os("HOME").filter(|h| !h.is_empty()).map(PathBuf::from);
        let omarchy = std::env::var_os("OMARCHY_PATH").filter(|p| !p.is_empty()).map(PathBuf::from);
        let config_dir = paths::config_dir();
        let sources = search_sources(
            &config_dir,
            home.as_deref(),
            &paths::system_share_dir(),
            omarchy.as_deref(),
            true,
        );
        Self::with_sources(sources, config_dir.join("skills"), None, Vec::new(), false)
    }

    /// Skills configured for a daemon instance, honouring `[skills] include_omarchy` and
    /// `[skills] disabled` from `config.toml`.
    pub fn from_config(config: &Config) -> Result<Arc<Self>> {
        let home = std::env::var_os("HOME").filter(|h| !h.is_empty()).map(PathBuf::from);
        let omarchy = std::env::var_os("OMARCHY_PATH").filter(|p| !p.is_empty()).map(PathBuf::from);
        let config_dir = paths::config_dir();
        let sources = search_sources(
            &config_dir,
            home.as_deref(),
            &paths::system_share_dir(),
            omarchy.as_deref(),
            config.skills.include_omarchy,
        );
        Self::with_sources(
            sources,
            config_dir.join("skills"),
            Some(Config::path()),
            config.skills.disabled.clone(),
            !config.skills.include_omarchy,
        )
    }

    /// Like [`Self::from_config`], additionally filtering skills against `profile.capabilities()`.
    pub fn from_config_for_profile(config: &Config, profile: SystemProfile) -> Result<Arc<Self>> {
        let home = std::env::var_os("HOME").filter(|h| !h.is_empty()).map(PathBuf::from);
        let omarchy = std::env::var_os("OMARCHY_PATH").filter(|p| !p.is_empty()).map(PathBuf::from);
        let config_dir = paths::config_dir();
        let include_omarchy = profile == SystemProfile::Omarchy && config.skills.include_omarchy;
        let sources = search_sources(
            &config_dir,
            home.as_deref(),
            &paths::system_share_dir(),
            omarchy.as_deref(),
            include_omarchy,
        );
        let caps: BTreeSet<String> = profile.capabilities().iter().map(|c| (*c).to_string()).collect();
        Self::with_sources_and_capabilities(
            sources,
            config_dir.join("skills"),
            Some(Config::path()),
            config.skills.disabled.clone(),
            !include_omarchy,
            Some(caps),
        )
    }

    /// Skills from exactly these directories, in priority order. Missing directories are fine.
    pub fn with_dirs(dirs: Vec<PathBuf>) -> Result<Arc<Self>> {
        let user_dir = dirs.first().cloned().unwrap_or_else(|| paths::config_dir().join("skills"));
        let sources = dirs.into_iter().map(|d| (d, SkillOrigin::User)).collect();
        Self::with_sources(sources, user_dir, None, Vec::new(), false)
    }

    /// Like [`Self::with_dirs`], filtered against `profile.capabilities()`.
    pub fn with_dirs_for_profile(dirs: Vec<PathBuf>, profile: SystemProfile) -> Result<Arc<Self>> {
        Self::with_dirs_and_capabilities(dirs, profile.capabilities().iter().copied())
    }

    /// Like [`Self::with_dirs`], filtered against an explicit set of capability tags.
    pub fn with_dirs_and_capabilities<I, S>(dirs: Vec<PathBuf>, capabilities: I) -> Result<Arc<Self>>
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let user_dir = dirs.first().cloned().unwrap_or_else(|| paths::config_dir().join("skills"));
        let sources = dirs.into_iter().map(|d| (d, SkillOrigin::User)).collect();
        let caps: BTreeSet<String> = capabilities.into_iter().map(Into::into).collect();
        let skip_omarchy = !caps.contains("omarchy");
        Self::with_sources_and_capabilities(sources, user_dir, None, Vec::new(), skip_omarchy, Some(caps))
    }

    /// Like `with_dirs`, but leaves out the skills Omarchy ships for coding agents, also when
    /// a directory only links to them (Omarchy links them into `~/.agents/skills`). They are
    /// long and written for large models.
    pub fn without_omarchy(dirs: Vec<PathBuf>) -> Result<Arc<Self>> {
        let user_dir = dirs.first().cloned().unwrap_or_else(|| paths::config_dir().join("skills"));
        let sources = dirs.into_iter().map(|d| (d, SkillOrigin::User)).collect();
        Self::with_sources(sources, user_dir, None, Vec::new(), true)
    }

    /// Full constructor with explicit source categories, user skill directory, optional
    /// `config.toml` path for persisting disabled skills, and initial disabled list.
    pub fn with_sources(
        sources: Vec<(PathBuf, SkillOrigin)>,
        user_dir: PathBuf,
        config_path: Option<PathBuf>,
        disabled: Vec<String>,
        skip_omarchy: bool,
    ) -> Result<Arc<Self>> {
        Self::with_sources_and_capabilities(sources, user_dir, config_path, disabled, skip_omarchy, None)
    }

    pub fn with_sources_and_capabilities(
        sources: Vec<(PathBuf, SkillOrigin)>,
        user_dir: PathBuf,
        config_path: Option<PathBuf>,
        disabled: Vec<String>,
        skip_omarchy: bool,
        capabilities: Option<BTreeSet<String>>,
    ) -> Result<Arc<Self>> {
        let dirs: Vec<PathBuf> = sources.iter().map(|(p, _)| p.clone()).collect();
        let disabled: BTreeSet<String> = disabled.into_iter().collect();
        let state = scan(&sources, disabled, skip_omarchy, config_path.as_deref());
        Ok(Arc::new(Self {
            dirs,
            sources,
            user_dir,
            config_path,
            skip_omarchy,
            capabilities,
            state: RwLock::new(state),
            mutate: Mutex::new(()),
        }))
    }

    fn supports(&self, meta: &SkillMeta) -> bool {
        supports_capabilities(&self.capabilities, meta)
    }

    fn effective_body(&self, loaded: &Loaded) -> String {
        effective_body_for(&self.capabilities, loaded)
    }

    /// The directories searched, in priority order.
    pub fn dirs(&self) -> &[PathBuf] {
        &self.dirs
    }

    /// One line for each skill that was skipped in the last scan, saying which file and why.
    pub fn warnings(&self) -> Vec<String> {
        self.read().warnings.clone()
    }

    /// All discovered skills matching the active profile capabilities (both enabled and
    /// disabled), sorted by name. Automatically picks up on-disk changes first.
    pub fn list_all(&self) -> Vec<SkillInfo> {
        let _ = self.refresh_if_changed();
        let st = self.read();
        list_all_from(&st, &self.capabilities)
    }

    /// Full metadata, companion files and body of one skill (including disabled skills).
    /// Automatically picks up on-disk changes first.
    pub fn show(&self, name: &str) -> Result<SkillDetail> {
        let _ = self.refresh_if_changed();
        let st = self.read();
        detail_from(&st, name, &self.capabilities)
    }

    /// Enable or disable a skill, persisting the change to `config.toml` when configured,
    /// and reload immediately.
    pub fn set_enabled(&self, name: &str, enabled: bool) -> Result<Vec<SkillInfo>> {
        let _guard = self.mutate.lock().unwrap_or_else(|p| p.into_inner());
        let _ = self.refresh_if_changed();

        let next_disabled = {
            let st = self.read();
            let Some(loaded) = st.skills.get(name) else {
                bail!("No skill named '{name}'. Run `omakai skill list` to see the installed skills.");
            };
            if !self.supports(&loaded.meta) {
                bail!("No skill named '{name}'. Run `omakai skill list` to see the installed skills.");
            }
            let mut set = st.disabled.clone();
            if enabled {
                set.remove(name);
            } else {
                set.insert(name.to_string());
            }
            set
        };

        if let Some(path) = &self.config_path {
            let list: Vec<String> = next_disabled.iter().cloned().collect();
            manage::update_disabled_in_config(path, &list)?;
        }

        let state = scan(&self.sources, next_disabled, self.skip_omarchy, self.config_path.as_deref());
        let list = list_all_from(&state, &self.capabilities);
        *self.state.write().unwrap_or_else(|p| p.into_inner()) = state;
        Ok(list)
    }

    /// Safely remove the user skill directory the loaded skill came from under `config_dir()/skills/`.
    /// Refuses to remove bundled, agents or Omarchy skills, suggesting `omakai skill disable <name>`.
    pub fn remove(&self, name: &str) -> Result<Vec<SkillInfo>> {
        if !valid_name(name) {
            bail!("'{name}' cannot be a skill name: {NAME_RULE}. Run `omakai skill list` to see the installed skills.");
        }
        let _guard = self.mutate.lock().unwrap_or_else(|p| p.into_inner());
        let _ = self.refresh_if_changed();

        let (skill_dir, current_disabled) = {
            let st = self.read();
            let Some(loaded) = st.skills.get(name) else {
                bail!("No skill named '{name}'. Run `omakai skill list` to see the installed skills.");
            };
            if loaded.origin != SkillOrigin::User {
                bail!(
                    "Cannot remove '{name}': it is a {} skill (not in {}). To turn it off, run: omakai skill disable {name}",
                    loaded.origin.as_str(),
                    self.user_dir.display()
                );
            }
            let Some(dir) = loaded.meta.path.parent() else {
                bail!(
                    "Cannot determine the directory for skill '{name}' (recorded at {}). Remove it manually from {} and run: omakai skill reload",
                    loaded.meta.path.display(),
                    self.user_dir.display()
                );
            };
            (dir.to_path_buf(), st.disabled.clone())
        };

        manage::remove_user_skill_dir(&self.user_dir, &skill_dir, name)?;

        let mut next_disabled = current_disabled;
        let mut state = scan(&self.sources, next_disabled.clone(), self.skip_omarchy, self.config_path.as_deref());
        // If no shadowed skill with the same name remains, drop any stale disabled entry.
        if !state.skills.contains_key(name) && next_disabled.remove(name) {
            if let Some(path) = &self.config_path {
                let list: Vec<String> = next_disabled.iter().cloned().collect();
                manage::update_disabled_in_config(path, &list)?;
            }
            state = scan(&self.sources, next_disabled, self.skip_omarchy, self.config_path.as_deref());
        }
        let list = list_all_from(&state, &self.capabilities);
        *self.state.write().unwrap_or_else(|p| p.into_inner()) = state;
        Ok(list)
    }

    /// Install a skill from a local `SKILL.md` file, a local skill directory, or an
    /// `https://` URL to a raw `SKILL.md`, then reload immediately.
    pub async fn install(&self, params: SkillInstallParams) -> Result<SkillDetail> {
        let fetched = manage::fetch_or_read_source(&params.source).await?;
        let (skill_md, parsed) = if let Some(override_name) = params.name.as_deref() {
            if !valid_name(override_name) {
                bail!("'{override_name}' cannot be a skill name: {NAME_RULE}. Pass a valid name with --name <name>.");
            }
            // Validate original frontmatter first so missing description/frontmatter is reported clearly.
            frontmatter::parse(&fetched.skill_md).map_err(|reason| {
                anyhow!("Invalid SKILL.md: {reason}. Fix the front matter in SKILL.md and run `omakai skill install` again.")
            })?;
            let rewritten = frontmatter::rewrite_name(&fetched.skill_md, override_name).map_err(|reason| {
                anyhow!("Invalid SKILL.md: {reason}. Fix the front matter in SKILL.md and run `omakai skill install` again.")
            })?;
            let parsed = frontmatter::parse(&rewritten).map_err(|reason| {
                anyhow!("Invalid SKILL.md: {reason}. Fix the front matter in SKILL.md and run `omakai skill install` again.")
            })?;
            (rewritten, parsed)
        } else {
            let parsed = frontmatter::parse(&fetched.skill_md).map_err(|reason| {
                anyhow!("Invalid SKILL.md: {reason}. Fix the front matter in SKILL.md and run `omakai skill install` again.")
            })?;
            (fetched.skill_md, parsed)
        };

        let desc_chars = parsed.description.chars().count();
        if desc_chars > MAX_DESCRIPTION_CHARS {
            bail!(
                "Skill '{}' description is {desc_chars} characters; the limit is {MAX_DESCRIPTION_CHARS}. Shorten `description:` in SKILL.md and run `omakai skill install` again.",
                parsed.name
            );
        }
        if parsed.body.len() > MAX_SKILL_BYTES {
            bail!(
                "Skill '{}' body is {} bytes; the limit is {MAX_SKILL_BYTES} bytes. Shorten the body in SKILL.md to at most {MAX_SKILL_BYTES} bytes and run `omakai skill install` again.",
                parsed.name,
                parsed.body.len()
            );
        }

        let skill_name = parsed.name;
        let _guard = self.mutate.lock().unwrap_or_else(|p| p.into_inner());
        let _ = self.refresh_if_changed();

        // Skills are known by the name in their front matter, which need not be the name of
        // their directory. A user skill that is already loaded under this name is replaced
        // where it lives; anything written beside it would stay hidden behind it.
        let loaded = {
            let st = self.read();
            st.skills.get(&skill_name).map(|s| (s.origin, s.meta.path.parent().map(Path::to_path_buf)))
        };
        let loaded_user_dir = match &loaded {
            Some((SkillOrigin::User, Some(dir))) if dir.parent() == Some(self.user_dir.as_path()) => Some(dir.clone()),
            _ => None,
        };
        let dest_dir = loaded_user_dir.clone().unwrap_or_else(|| self.user_dir.join(&skill_name));
        if loaded_user_dir.is_none()
            && let Some(other) = manage::skill_name_in_dir(&dest_dir)
            && other != skill_name
        {
            // --force replaces the skill of the same name, never a different one that happens
            // to sit in the directory this name would use.
            bail!(
                "Cannot install '{skill_name}': {} holds a different skill, '{other}'. Pass --name <other-name> to install under another name, or remove that skill first with: omakai skill remove {other}",
                dest_dir.display()
            );
        }
        if !params.force {
            if std::fs::symlink_metadata(&dest_dir).is_ok() {
                bail!(
                    "The skill '{skill_name}' already exists at {}. Pass --force to replace it, or use --name to pick another name.",
                    dest_dir.display()
                );
            }
            if let Some((origin, _)) = &loaded {
                bail!(
                    "A {} skill named '{skill_name}' already exists. Pass --force to override it, or use --name to pick another name.",
                    origin.as_str()
                );
            }
        }
        let Some(dir_name) = dest_dir.file_name().and_then(|n| n.to_str()) else {
            bail!(
                "Cannot install '{skill_name}' into {}: its directory name is not plain text. Rename that directory, then run `omakai skill install` again.",
                dest_dir.display()
            );
        };

        manage::write_skill_dir_atomic(&self.user_dir, dir_name, &skill_name, &skill_md, &fetched.files, params.force)?;

        let disabled = self.read_disabled_for_reload();
        let state = scan(&self.sources, disabled, self.skip_omarchy, self.config_path.as_deref());
        let detail = detail_from(&state, &skill_name, &None)?;
        *self.state.write().unwrap_or_else(|p| p.into_inner()) = state;
        Ok(detail)
    }

    /// Write or update a user skill directly in `~/.config/omakai/skills/<name>/SKILL.md`,
    /// validating its name, description and body limits, and reload immediately.
    pub fn write_user(&self, name: &str, description: &str, body: &str, force: bool) -> Result<SkillDetail> {
        self.write_user_as(name, description, body, force, true)
    }

    /// [`Self::write_user`], saying whether the person was shown the whole text first.
    /// When they were not, [`UNSEEN_MARK`] is written with the skill, in the same atomic
    /// replacement of its directory: a write that shows everything clears an older mark,
    /// and there is no moment at which the new text is on disk without it.
    pub fn write_user_as(
        &self,
        name: &str,
        description: &str,
        body: &str,
        force: bool,
        shown_in_full: bool,
    ) -> Result<SkillDetail> {
        let name = name.trim();
        if !valid_name(name) {
            bail!("'{name}' cannot be a skill name: {NAME_RULE}.");
        }
        let desc = description.split_whitespace().collect::<Vec<_>>().join(" ");
        if desc.is_empty() {
            bail!("Skill '{name}' needs a non-empty one-line `description`.");
        }
        let desc_chars = desc.chars().count();
        if desc_chars > MAX_DESCRIPTION_CHARS {
            bail!("Skill '{name}' description is {desc_chars} characters; the limit is {MAX_DESCRIPTION_CHARS}.");
        }
        let body = body.trim();
        if body.is_empty() {
            bail!("Skill '{name}' needs a non-empty markdown `body`.");
        }
        if body.len() > MAX_SKILL_BYTES {
            bail!("Skill '{name}' body is {} bytes; the limit is {MAX_SKILL_BYTES} bytes.", body.len());
        }
        // JSON-quote the description when it has characters YAML would interpret as syntax.
        let yaml_desc = if desc.contains([':', '#', '"', '\'', '\n', '\r'])
            || desc.starts_with(['-', '?', '[', '{', '>', '|', '!', '&', '*', '%', '@', '`'])
        {
            serde_json::to_string(&desc).context("cannot encode skill description")?
        } else {
            desc
        };
        let skill_md = format!("---\nname: {name}\ndescription: {yaml_desc}\n---\n\n{body}\n");
        frontmatter::parse(&skill_md).map_err(|reason| anyhow!("Invalid SKILL.md: {reason}."))?;

        let _guard = self.mutate.lock().unwrap_or_else(|p| p.into_inner());
        let _ = self.refresh_if_changed();

        let loaded = {
            let st = self.read();
            st.skills.get(name).map(|s| (s.origin, s.meta.path.parent().map(Path::to_path_buf)))
        };
        let loaded_user_dir = match &loaded {
            Some((SkillOrigin::User, Some(dir))) if dir.parent() == Some(self.user_dir.as_path()) => Some(dir.clone()),
            _ => None,
        };
        let dest_dir = loaded_user_dir.clone().unwrap_or_else(|| self.user_dir.join(name));
        if loaded_user_dir.is_none()
            && let Some(other) = manage::skill_name_in_dir(&dest_dir)
            && other != name
        {
            bail!(
                "Cannot write '{name}': {} holds a different skill, '{other}'. Remove '{other}' first or pick another name.",
                dest_dir.display()
            );
        }
        if !force && loaded_user_dir.is_none() {
            if std::fs::symlink_metadata(&dest_dir).is_ok() {
                bail!("A skill directory already exists at {}. Pass `force: true` to replace it.", dest_dir.display());
            }
            if let Some((origin, _)) = &loaded {
                bail!("A {} skill named '{name}' already exists. Pass `force: true` to override it.", origin.as_str());
            }
        }
        let Some(dir_name) = dest_dir.file_name().and_then(|n| n.to_str()) else {
            bail!("Cannot write '{name}' into {}: invalid directory name.", dest_dir.display());
        };
        let overwrite = force || loaded_user_dir.is_some();
        let mark: Vec<(PathBuf, Vec<u8>)> = if shown_in_full {
            Vec::new()
        } else {
            let note = "Omakai wrote this skill after a question that showed only the start of its body.\nRead SKILL.md, then delete this file to trust the skill.\n";
            vec![(PathBuf::from(UNSEEN_MARK), note.as_bytes().to_vec())]
        };
        manage::write_skill_dir_atomic(&self.user_dir, dir_name, name, &skill_md, &mark, overwrite)?;

        let disabled = self.read_disabled_for_reload();
        let state = scan(&self.sources, disabled, self.skip_omarchy, self.config_path.as_deref());
        let detail = detail_from(&state, name, &None)?;
        *self.state.write().unwrap_or_else(|p| p.into_inner()) = state;
        Ok(detail)
    }

    fn read(&self) -> std::sync::RwLockReadGuard<'_, State> {
        self.state.read().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Re-read `[skills] disabled` from `config_path` when set, falling back to the current
    /// in-memory disabled set if the file is temporarily invalid while being hand-edited.
    fn read_disabled_for_reload(&self) -> BTreeSet<String> {
        if let Some(path) = &self.config_path {
            match Config::load_from(path) {
                Ok(cfg) => return cfg.skills.disabled.into_iter().collect(),
                Err(e) => {
                    tracing::warn!("keeping previous disabled skills; cannot reload {}: {e:#}", path.display());
                }
            }
        }
        self.read().disabled.clone()
    }
}

impl SkillSource for Skills {
    fn index(&self) -> Vec<SkillMeta> {
        let st = self.read();
        st.skills
            .values()
            .filter(|s| self.supports(&s.meta) && !st.disabled.contains(&s.meta.name))
            .map(|s| s.meta.clone())
            .collect()
    }

    fn load(&self, name: &str) -> Result<String> {
        let st = self.read();
        match st.skills.get(name) {
            Some(s) if !self.supports(&s.meta) => {
                bail!("No skill named '{name}'. Run `omakai skill list` to see the installed skills.")
            }
            Some(_) if st.disabled.contains(name) => {
                bail!("The skill '{name}' is disabled. Re-enable it with: omakai skill enable {name}")
            }
            Some(s) => Ok(self.effective_body(s)),
            None => bail!("No skill named '{name}'. Run `omakai skill list` to see the installed skills."),
        }
    }

    fn reload(&self) -> Result<()> {
        let disabled = self.read_disabled_for_reload();
        let state = scan(&self.sources, disabled, self.skip_omarchy, self.config_path.as_deref());
        *self.state.write().unwrap_or_else(|poisoned| poisoned.into_inner()) = state;
        Ok(())
    }

    fn is_disabled(&self, name: &str) -> bool {
        let st = self.read();
        st.skills.get(name).is_some_and(|s| self.supports(&s.meta)) && st.disabled.contains(name)
    }

    fn refresh_if_changed(&self) -> Result<bool> {
        let current = fingerprint(&self.sources, self.config_path.as_deref());
        if self.read().fingerprint == current {
            return Ok(false);
        }
        let disabled = self.read_disabled_for_reload();
        let state = scan(&self.sources, disabled, self.skip_omarchy, self.config_path.as_deref());
        *self.state.write().unwrap_or_else(|poisoned| poisoned.into_inner()) = state;
        Ok(true)
    }

    fn approval_policy(&self, name: &str) -> Option<String> {
        let st = self.read();
        if st.disabled.contains(name) {
            return None;
        }
        st.skills
            .get(name)
            .filter(|s| self.supports(&s.meta))
            .and_then(|s| s.approval_policy.clone())
    }

    fn untrusted(&self, name: &str) -> bool {
        // Looked up on disk each time, so deleting the mark takes effect at once. Only a
        // tool leaves one, and only in the user's directory: a skill the person wrote or
        // installed, and every bundled one, is theirs to trust.
        self.read()
            .skills
            .get(name)
            .filter(|s| self.supports(&s.meta))
            .and_then(|s| s.meta.path.parent())
            .is_some_and(|dir| std::fs::symlink_metadata(dir.join(UNSEEN_MARK)).is_ok())
    }
}

fn supports_capabilities(capabilities: &Option<BTreeSet<String>>, meta: &SkillMeta) -> bool {
    match capabilities {
        None => true,
        Some(caps) => meta.requires.iter().all(|req| caps.contains(req)),
    }
}

fn effective_body_for(capabilities: &Option<BTreeSet<String>>, loaded: &Loaded) -> String {
    if loaded.meta.name == "quick-reference"
        && capabilities.as_ref().is_some_and(|caps| !caps.contains("omarchy"))
    {
        return filter_quick_reference_without_omarchy(&loaded.body);
    }
    loaded.body.clone()
}

fn line_is_omarchy_only(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    lower.contains("omarchy")
        || lower.contains("hyprctl")
        || lower.contains("hyprland")
        || lower.contains("pacman")
}

/// Filter Omarchy/Hyprland/Arch-only sections and lines out of `quick-reference` when the
/// `"omarchy"` capability is absent, leaving `"omarchy"` sessions 100% byte-identical.
fn filter_quick_reference_without_omarchy(body: &str) -> String {
    let mut blocks = Vec::new();
    for raw_block in body.trim().split("\n\n") {
        let lines: Vec<&str> = raw_block.lines().collect();
        if lines.is_empty() {
            continue;
        }
        let is_headed_list = lines.len() >= 2
            && !lines[0].trim_start().starts_with("- ")
            && lines[1..].iter().all(|l| l.trim_start().starts_with("- "));
        if is_headed_list {
            let heading = lines[0];
            if line_is_omarchy_only(heading) {
                continue;
            }
            let kept: Vec<&str> = lines[1..].iter().copied().filter(|l| !line_is_omarchy_only(l)).collect();
            if kept.is_empty() {
                continue;
            }
            let heading = if heading.trim() == "Keys and files" && kept.len() < lines.len() - 1 {
                "Files"
            } else {
                heading
            };
            let mut section = String::from(heading);
            for item in kept {
                section.push('\n');
                section.push_str(item);
            }
            blocks.push(section);
        } else if raw_block.trim_start().starts_with("Anything not here:") && line_is_omarchy_only(raw_block) {
            blocks.push(
                "Anything not here: find a matching skill in the list and load it. To add a model server, load omakai-self. To schedule something, load manage-triggers. To learn something new, load create-skill."
                    .to_string(),
            );
        } else {
            let kept: Vec<&str> = lines.into_iter().filter(|l| !line_is_omarchy_only(l)).collect();
            if !kept.is_empty() {
                blocks.push(kept.join("\n"));
            }
        }
    }
    if blocks.is_empty() {
        String::new()
    } else {
        format!("{}\n", blocks.join("\n\n"))
    }
}

fn list_all_from(state: &State, capabilities: &Option<BTreeSet<String>>) -> Vec<SkillInfo> {
    state
        .skills
        .values()
        .filter(|loaded| supports_capabilities(capabilities, &loaded.meta))
        .map(|loaded| SkillInfo {
            name: loaded.meta.name.clone(),
            description: loaded.meta.description.clone(),
            path: loaded.meta.path.display().to_string(),
            enabled: !state.disabled.contains(&loaded.meta.name),
            source: loaded.origin.as_str().to_string(),
        })
        .collect()
}

fn detail_from(state: &State, name: &str, capabilities: &Option<BTreeSet<String>>) -> Result<SkillDetail> {
    let loaded = state
        .skills
        .get(name)
        .filter(|loaded| supports_capabilities(capabilities, &loaded.meta))
        .ok_or_else(|| anyhow!("No skill named '{name}'. Run `omakai skill list` to see the installed skills."))?;
    Ok(SkillDetail {
        info: SkillInfo {
            name: loaded.meta.name.clone(),
            description: loaded.meta.description.clone(),
            path: loaded.meta.path.display().to_string(),
            enabled: !state.disabled.contains(&loaded.meta.name),
            source: loaded.origin.as_str().to_string(),
        },
        files: loaded.files.clone(),
        body: effective_body_for(capabilities, loaded),
    })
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
    search_sources(config_dir, home, share_dir, omarchy_path, true)
        .into_iter()
        .map(|(dir, _)| dir)
        .collect()
}

/// Like [`search_dirs`], paired with each directory's [`SkillOrigin`].
pub fn search_sources(
    config_dir: &Path,
    home: Option<&Path>,
    share_dir: &Path,
    omarchy_path: Option<&Path>,
    include_omarchy: bool,
) -> Vec<(PathBuf, SkillOrigin)> {
    const OMARCHY_SKILLS: &str = "default/agents/skills";
    let mut dirs = vec![(config_dir.join("skills"), SkillOrigin::User)];
    if let Some(home) = home {
        dirs.push((home.join(".agents/skills"), SkillOrigin::Agents));
    }
    dirs.push((share_dir.join("skills"), SkillOrigin::Bundled));
    if include_omarchy {
        if let Some(home) = home {
            dirs.push((home.join(".local/share/omarchy").join(OMARCHY_SKILLS), SkillOrigin::Omarchy));
        }
        if let Some(omarchy) = omarchy_path {
            dirs.push((omarchy.join(OMARCHY_SKILLS), SkillOrigin::Omarchy));
        }
        dirs.push((Path::new("/usr/share/omarchy").join(OMARCHY_SKILLS), SkillOrigin::Omarchy));
    }

    let mut unique: Vec<(PathBuf, SkillOrigin)> = Vec::with_capacity(dirs.len());
    for (dir, origin) in dirs {
        if !unique.iter().any(|(existing, _)| existing == &dir) {
            unique.push((dir, origin));
        }
    }
    unique
}

/// True when `path` really lives in Omarchy's own skills directory.
fn ships_with_omarchy(path: &Path) -> bool {
    let real = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    real.to_string_lossy().contains("/omarchy/default/agents/skills/")
}

fn scan(
    sources: &[(PathBuf, SkillOrigin)],
    disabled: BTreeSet<String>,
    skip_omarchy: bool,
    config_path: Option<&Path>,
) -> State {
    // Capture fingerprint before reading so a change racing the scan is picked up on the next check.
    let fp = fingerprint(sources, config_path);
    let mut state = State { disabled, fingerprint: fp, ..State::default() };

    for (dir, base_origin) in sources {
        let entries = match std::fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => {
                state.warn(format!("Cannot read the skills directory {}: {e}. Check its permissions.", dir.display()));
                continue;
            }
        };
        // Directory order is not defined by the OS; sort so a scan always gives the same result.
        let mut files: Vec<PathBuf> = entries
            .flatten()
            .filter(|e| !e.file_name().to_str().is_some_and(|n| n.starts_with('.')))
            .map(|e| e.path().join("SKILL.md"))
            .filter(|p| p.is_file())
            .collect();
        files.sort();

        for path in files {
            let is_omarchy = *base_origin == SkillOrigin::Omarchy || ships_with_omarchy(&path);
            if skip_omarchy && is_omarchy {
                continue;
            }
            let origin = if is_omarchy { SkillOrigin::Omarchy } else { *base_origin };
            let text = match std::fs::read_to_string(&path) {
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
                    let companions = path.parent().map(manage::collect_companion_files).unwrap_or_default();
                    let meta = SkillMeta {
                        name: parsed.name.clone(),
                        description: parsed.description,
                        path,
                        requires: parsed.requires,
                    };
                    state.skills.insert(
                        parsed.name,
                        Loaded {
                            meta,
                            body: parsed.body,
                            approval_policy: parsed.approval_policy,
                            origin,
                            files: companions,
                        },
                    );
                }
                Err(reason) => state.warn(format!("Skipped skill {}: {reason}.", path.display())),
            }
        }
    }
    state
}

fn fingerprint(sources: &[(PathBuf, SkillOrigin)], config_path: Option<&Path>) -> Fingerprint {
    let config = config_path.and_then(file_stamp);
    let dirs = sources.iter().map(|(dir, _)| dir_stamp(dir)).collect();
    Fingerprint { config, dirs }
}

fn dir_stamp(dir: &Path) -> DirStamp {
    let dir_meta = file_stamp(dir);
    let Ok(read_dir) = std::fs::read_dir(dir) else {
        return DirStamp { exists: false, dir: dir_meta, entries: Vec::new() };
    };
    let mut names: Vec<(String, PathBuf)> = read_dir
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().into_string().ok()?;
            if name.starts_with('.') {
                return None;
            }
            Some((name, e.path()))
        })
        .collect();
    names.sort_by(|a, b| a.0.cmp(&b.0));

    let entries = names
        .into_iter()
        .map(|(name, path)| {
            let skill_md = file_stamp(&path.join("SKILL.md"));
            let companions = if skill_md.is_some() {
                manage::collect_companion_files(&path)
                    .into_iter()
                    .filter_map(|rel| {
                        let stamp = file_stamp(&path.join(&rel))?;
                        Some((rel, stamp))
                    })
                    .collect()
            } else {
                Vec::new()
            };
            EntryStamp { name, skill_md, companions }
        })
        .collect();

    DirStamp { exists: true, dir: dir_meta, entries }
}

fn file_stamp(path: &Path) -> Option<FileStamp> {
    let meta = std::fs::metadata(path).ok()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Some(FileStamp {
            len: meta.len(),
            mtime_sec: meta.mtime(),
            mtime_nsec: meta.mtime_nsec(),
            ctime_sec: meta.ctime(),
            ctime_nsec: meta.ctime_nsec(),
            ino: meta.ino(),
        })
    }
    #[cfg(not(unix))]
    {
        let (mtime_sec, mtime_nsec) = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or((0, 0), |d| (i64::try_from(d.as_secs()).unwrap_or(0), i64::from(d.subsec_nanos())));
        Some(FileStamp { len: meta.len(), mtime_sec, mtime_nsec, ctime_sec: 0, ctime_nsec: 0, ino: 0 })
    }
}

impl State {
    fn warn(&mut self, message: String) {
        tracing::warn!("{message}");
        self.warnings.push(message);
    }
}
