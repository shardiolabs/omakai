use anyhow::Result;

#[derive(Debug, Clone, PartialEq)]
pub struct SkillMeta {
    pub name: String,
    pub description: String,
    /// Path of the SKILL.md file.
    pub path: std::path::PathBuf,
}

/// Skills as the agent sees them: an index that goes in the prompt, and bodies loaded on demand.
pub trait SkillSource: Send + Sync {
    /// Sorted by name. Stable between calls unless `reload` ran.
    fn index(&self) -> Vec<SkillMeta>;
    /// The body of one skill (SKILL.md without its front matter).
    fn load(&self, name: &str) -> Result<String>;
    /// Re-scan the skill directories.
    fn reload(&self) -> Result<()>;
}
