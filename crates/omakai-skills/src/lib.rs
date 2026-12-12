//! Skills: short instruction files the model loads on demand.
//!
//! A skill is `<dir>/<name>/SKILL.md` in the Agent Skills format: YAML front matter with
//! `name` and `description`, then a markdown body. Only the names and descriptions go in
//! the prompt ([`index_text`]); the model reads a body with the `load_skill` tool
//! ([`load_skill_tool`]). This is what lets a small 32k-context model operate the desktop:
//! the knowledge lives in skills, not in the prompt.

mod frontmatter;
mod manage;
mod scaffold;
mod source;
mod tool;

pub use frontmatter::{NAME_RULE, valid_name};
pub use scaffold::scaffold;
pub use source::{SkillOrigin, Skills, UNSEEN_MARK, search_dirs, search_sources};
pub use tool::{MAX_SKILL_BYTES, load_skill_tool};

use omakai_core::SkillMeta;

/// Descriptions in the index are cut to this many characters.
pub const MAX_DESCRIPTION_CHARS: usize = 160;

/// The skill list for the system prompt: one `- name: description` line per skill, sorted
/// by name, each ending in a newline. The same skills always give the same bytes, whatever
/// order they are passed in, so the prompt cache survives.
pub fn index_text(skills: &[SkillMeta]) -> String {
    let mut sorted: Vec<&SkillMeta> = skills.iter().collect();
    sorted.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.description.cmp(&b.description)));

    let mut text = String::new();
    for skill in sorted {
        let one_line = skill.description.split_whitespace().collect::<Vec<_>>().join(" ");
        text.push_str("- ");
        text.push_str(&skill.name);
        text.push_str(": ");
        if one_line.chars().count() > MAX_DESCRIPTION_CHARS {
            text.extend(one_line.chars().take(MAX_DESCRIPTION_CHARS - 1));
            text.push('…');
        } else {
            text.push_str(&one_line);
        }
        text.push('\n');
    }
    text
}
