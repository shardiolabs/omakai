use anyhow::Result;

#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SkillMeta {
    pub name: String,
    pub description: String,
    /// Path of the SKILL.md file.
    pub path: std::path::PathBuf,
    /// Profile capabilities required by this skill (from `requires:` in `SKILL.md` frontmatter).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub requires: Vec<String>,
}

/// Skills as the agent sees them: an index that goes in the prompt, and bodies loaded on demand.
pub trait SkillSource: Send + Sync {
    /// Sorted by name. Stable between calls unless `reload` ran.
    fn index(&self) -> Vec<SkillMeta>;
    /// The body of one skill (SKILL.md without its front matter).
    fn load(&self, name: &str) -> Result<String>;
    /// Re-scan the skill directories.
    fn reload(&self) -> Result<()>;
    /// Whether `name` exists on disk but is currently disabled.
    fn is_disabled(&self, _name: &str) -> bool {
        false
    }
    /// Re-scan only when watched skill directories or config changed on disk since the last scan.
    /// Returns `Ok(true)` when a reload occurred.
    fn refresh_if_changed(&self) -> Result<bool> {
        Ok(false)
    }
    /// The `approval_policy:` line of the skill's front matter, when it has one. `auto` mode
    /// reads it only for the skill the owner named in `[approvals.decision] policy_skill`;
    /// it is never added to the system prompt.
    fn approval_policy(&self, _name: &str) -> Option<String> {
        None
    }
    /// Whether `name` holds text the person never saw: a skill a tool wrote with a body
    /// longer than the question about it showed. Loading one taints the session, as
    /// reading any stored text does. A skill that ships with Omakai, and one the person
    /// wrote, installed or approved after seeing all of it, is theirs and is not.
    fn untrusted(&self, _name: &str) -> bool {
        false
    }
    /// What to answer instead of loading `name`, when the skill belongs to a feature that
    /// is turned off and the answer should say so. `None` for every other name, so a
    /// skill that must read as missing is answered like any unknown name.
    fn refusal(&self, _name: &str) -> Option<String> {
        None
    }
}
