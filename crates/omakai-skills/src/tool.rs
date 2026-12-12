//! The `load_skill` tool: how the model reads a skill body.

use async_trait::async_trait;
use omakai_core::{RiskDecision, SkillSource, Tool, ToolCtx, ToolOutput, ToolSpec};
use serde_json::{Value, json};
use std::sync::Arc;

/// A skill body is cut here. Bundled skills stay under it; the limit protects a
/// 32k-context model from a large third-party skill.
pub const MAX_SKILL_BYTES: usize = 6000;

/// How many near matches an unknown name is answered with.
const MAX_SUGGESTIONS: usize = 3;

/// The `load_skill` tool over any skill source.
pub fn load_skill_tool(source: Arc<dyn SkillSource>) -> Arc<dyn Tool> {
    Arc::new(LoadSkill { source })
}

struct LoadSkill {
    source: Arc<dyn SkillSource>,
}

#[async_trait]
impl Tool for LoadSkill {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "load_skill".into(),
            description: "Load the full instructions of a skill. Skill names are in the skill list of the system prompt. Load the matching skill before acting on its topic, then follow it.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "name": { "type": "string", "description": "Skill name, exactly as in the skill list." }
                },
                "required": ["name"]
            }),
        }
    }

    fn risk(&self, args: &Value) -> RiskDecision {
        match requested_name(args) {
            Some(name) => RiskDecision::read_only(format!("load_skill {name}")),
            None => RiskDecision::read_only("load_skill"),
        }
    }

    async fn call(&self, args: Value, _ctx: &ToolCtx) -> ToolOutput {
        let index = self.source.index();
        let Some(asked) = requested_name(&args) else {
            let example = index.first().map_or("skill-name", |s| s.name.as_str());
            return ToolOutput::error(format!(
                "load_skill needs a `name` argument: a skill name from the skill list. Example: {{\"name\": \"{example}\"}}"
            ));
        };

        let wanted = normalize(asked);
        // A skill whose feature is off is answered about in the daemon's own words, the
        // same ones the skill tools and `omakai skill` use for it.
        if let Some(refusal) = self.source.refusal(asked).or_else(|| self.source.refusal(&wanted)) {
            return ToolOutput::error(refusal);
        }
        if self.source.is_disabled(asked) {
            return ToolOutput::error(format!(
                "The skill '{asked}' is disabled. Re-enable it with: omakai skill enable {asked}"
            ));
        }
        if self.source.is_disabled(&wanted) {
            return ToolOutput::error(format!(
                "The skill '{wanted}' is disabled. Re-enable it with: omakai skill enable {wanted}"
            ));
        }

        if index.is_empty() {
            return ToolOutput::error("No skills are installed, so there is nothing to load. Continue without a skill.");
        }

        let Some(meta) = index.iter().find(|s| s.name == asked).or_else(|| index.iter().find(|s| s.name == wanted)) else {
            let names: Vec<&str> = index.iter().map(|s| s.name.as_str()).collect();
            let close = closest(&wanted, &names);
            let hint = if close.is_empty() {
                format!("Available skills: {}.", names.join(", "))
            } else {
                format!("Closest: {}.", close.join(", "))
            };
            return ToolOutput::error(format!(
                "No skill named '{asked}'. {hint} Call load_skill again with one of these names."
            ));
        };

        match self.source.load(&meta.name) {
            // A skill that did not ship with Omakai is stored text like any other: an
            // earlier session may have written it, so reading it taints this one.
            Ok(body) => ToolOutput::ok(cut(body, &meta.path)).with_untrusted(self.source.untrusted(&meta.name)),
            Err(e) => ToolOutput::error(format!("Could not load the skill '{}': {e}", meta.name)),
        }
    }
}

fn requested_name(args: &Value) -> Option<&str> {
    args.get("name").and_then(Value::as_str).map(str::trim).filter(|n| !n.is_empty())
}

/// Small models often get the punctuation of a name wrong. Map what they wrote to the form
/// skill names have: lowercase, hyphens, no path.
fn normalize(name: &str) -> String {
    let name = name.trim().trim_matches(['`', '"', '\'']);
    let lower = name.to_lowercase();
    let lower = lower.strip_suffix("/skill.md").unwrap_or(&lower).trim_end_matches('/');
    let last = lower.rsplit('/').next().unwrap_or(lower);
    last.split([' ', '_', '-']).filter(|part| !part.is_empty()).collect::<Vec<_>>().join("-")
}

/// Up to [`MAX_SUGGESTIONS`] names that plausibly were meant, best first.
fn closest<'a>(wanted: &str, names: &[&'a str]) -> Vec<&'a str> {
    let wanted_parts: Vec<&str> = wanted.split('-').filter(|p| p.len() >= 3).collect();
    let mut ranked: Vec<(bool, usize, usize, &str)> = Vec::new();
    for &name in names {
        let contains = wanted.len() >= 3 && (name.contains(wanted) || wanted.contains(name));
        let shared = name.split('-').filter(|part| wanted_parts.contains(part)).count();
        let distance = edit_distance(wanted, name);
        let typo = distance <= (wanted.chars().count().max(name.chars().count()) / 3).max(1);
        if contains || shared > 0 || typo {
            ranked.push((!contains, distance, usize::MAX - shared, name));
        }
    }
    ranked.sort();
    ranked.into_iter().take(MAX_SUGGESTIONS).map(|(_, _, _, name)| name).collect()
}

fn edit_distance(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.chars().enumerate() {
        let mut diagonal = row[0];
        row[0] = i + 1;
        for (j, cb) in b.iter().enumerate() {
            let substitute = diagonal + usize::from(ca != *cb);
            diagonal = row[j + 1];
            row[j + 1] = substitute.min(row[j] + 1).min(diagonal + 1);
        }
    }
    row[b.len()]
}

fn cut(mut body: String, path: &std::path::Path) -> String {
    if body.len() <= MAX_SKILL_BYTES {
        return body;
    }
    let total = body.len();
    let mut end = MAX_SKILL_BYTES;
    while !body.is_char_boundary(end) {
        end -= 1;
    }
    body.truncate(end);
    body.push_str(&format!(
        "\n\n[Skill cut: this is the first {end} of {total} bytes; {} bytes are not shown. The full file is {}]",
        total - end,
        path.display()
    ));
    body
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_what_models_write() {
        assert_eq!(normalize("  Omarchy_Themes "), "omarchy-themes");
        assert_eq!(normalize("`omarchy themes`"), "omarchy-themes");
        assert_eq!(normalize("skills/omarchy-themes/SKILL.md"), "omarchy-themes");
        assert_eq!(normalize("omarchy--themes/"), "omarchy-themes");
    }

    #[test]
    fn edit_distance_counts_edits() {
        assert_eq!(edit_distance("", "abc"), 3);
        assert_eq!(edit_distance("kitten", "sitting"), 3);
        assert_eq!(edit_distance("omarchy-pakages", "omarchy-packages"), 1);
        assert_eq!(edit_distance("same", "same"), 0);
    }

    #[test]
    fn closest_ranks_containment_then_distance() {
        let names = ["omakai-self", "omarchy-displays", "omarchy-packages", "omarchy-themes"];
        assert_eq!(closest("themes", &names), ["omarchy-themes"]);
        assert_eq!(closest("omarchy-pakages", &names)[0], "omarchy-packages");
        assert_eq!(closest("omarchy-pakages", &names).len(), 3);
        assert_eq!(closest("self", &names), ["omakai-self"]);
        assert!(closest("zzzzqqqq", &names).is_empty());
        assert!(closest("", &names).is_empty());
    }
}
