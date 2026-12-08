//! The two meta-tools that reach deferred (MCP) tools: `find_tools` searches them,
//! `call_tool` runs one. Their specs never change, so MCP servers can come and go
//! without touching the cached prompt.

use omakai_core::{Tool, ToolOutput, ToolSpec};
use serde_json::Value;
use std::collections::BTreeSet;
use std::sync::Arc;

const MAX_RESULTS: usize = 5;
const DESCRIPTION_CHARS: usize = 300;
const NAMES_LISTED: usize = 30;

/// Words that say nothing about which tool is wanted.
const STOP_WORDS: &[&str] = &[
    "a", "an", "and", "as", "at", "be", "by", "do", "for", "from", "i", "in", "is", "it", "me", "my", "of", "on", "or",
    "please", "that", "the", "this", "to", "tool", "tools", "with",
];

fn words(text: &str) -> BTreeSet<String> {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(str::to_lowercase)
        .filter(|w| !STOP_WORDS.contains(&w.as_str()))
        .collect()
}

/// Word overlap of the query with the tool: a word in the name counts 2, in the description 1.
fn score(query: &BTreeSet<String>, spec: &ToolSpec) -> usize {
    let name = words(&spec.name);
    let description = words(&spec.description);
    query.iter().map(|w| if name.contains(w) { 2 } else if description.contains(w) { 1 } else { 0 }).sum()
}

fn cut_chars(text: &str, max: usize) -> String {
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    match text.char_indices().nth(max) {
        Some((at, _)) => format!("{}…", &text[..at]),
        None => text,
    }
}

fn names(tools: &[(ToolSpec, Arc<dyn Tool>)]) -> String {
    let mut list: Vec<&str> = tools.iter().take(NAMES_LISTED).map(|(s, _)| s.name.as_str()).collect();
    if tools.len() > NAMES_LISTED {
        list.push("...");
    }
    list.join(", ")
}

/// `tools` is sorted by name. Returns up to 5 matches, best first, with their schemas.
pub(crate) fn find_tools(tools: &[(ToolSpec, Arc<dyn Tool>)], query: &str) -> ToolOutput {
    if tools.is_empty() {
        return ToolOutput::ok(
            "No extra tools are installed (the user has no MCP servers connected). Use omarchy, hyprctl or shell, or tell the user that this needs an MCP server: omakai mcp add <name> <command-or-url>.",
        );
    }
    let query_words = words(query);
    if query_words.is_empty() {
        return ToolOutput::error(format!(
            "find_tools needs \"query\": a few words for what you need. Available tools: {}",
            names(tools)
        ));
    }
    let mut ranked: Vec<(usize, &ToolSpec)> =
        tools.iter().map(|(spec, _)| (score(&query_words, spec), spec)).filter(|(score, _)| *score > 0).collect();
    // Stable sort: equal scores stay in name order.
    ranked.sort_by_key(|(score, _)| std::cmp::Reverse(*score));
    if ranked.is_empty() {
        return ToolOutput::ok(format!(
            "No tools match \"{query}\". Try other words. Available tools: {}",
            names(tools)
        ));
    }
    let mut out = String::new();
    for (_, spec) in ranked.into_iter().take(MAX_RESULTS) {
        out.push_str(&format!(
            "name: {}\ndescription: {}\narguments schema: {}\n\n",
            spec.name,
            cut_chars(&spec.description, DESCRIPTION_CHARS),
            serde_json::to_string(&spec.parameters).unwrap_or_else(|_| "{}".into()),
        ));
    }
    out.push_str("Run one with call_tool: {\"name\": \"<name>\", \"arguments\": {...}}");
    ToolOutput::ok(out)
}

/// The error for a `call_tool` name that does not exist, with the closest real names.
pub(crate) fn unknown_tool(tools: &[(ToolSpec, Arc<dyn Tool>)], name: &str) -> String {
    let wanted = words(name);
    let mut close: Vec<(usize, &str)> = tools
        .iter()
        .map(|(spec, _)| (words(&spec.name).intersection(&wanted).count(), spec.name.as_str()))
        .filter(|(n, _)| *n > 0)
        .collect();
    close.sort_by_key(|(shared, _)| std::cmp::Reverse(*shared));
    let hint = if close.is_empty() {
        String::new()
    } else {
        format!(" Did you mean: {}?", close.iter().take(3).map(|(_, n)| *n).collect::<Vec<_>>().join(", "))
    };
    format!("There is no tool named {name}.{hint} Search with find_tools first and use the exact name it returns.")
}

/// The `arguments` field of `call_tool` as an object. Small models sometimes send the
/// object encoded as a string, or leave it out for tools without arguments; both are accepted.
pub(crate) fn inner_arguments(value: Option<&Value>) -> Result<Value, String> {
    match value {
        None | Some(Value::Null) => Ok(Value::Object(Default::default())),
        Some(object @ Value::Object(_)) => Ok(object.clone()),
        Some(Value::String(text)) if text.trim().is_empty() => Ok(Value::Object(Default::default())),
        Some(Value::String(text)) => match serde_json::from_str::<Value>(text) {
            Ok(object @ Value::Object(_)) => Ok(object),
            _ => Err("a string that is not a JSON object".into()),
        },
        Some(_) => Err("not a JSON object".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn stop_words_and_punctuation_are_ignored() {
        assert_eq!(words("Create a GitHub-issue, please!"), ["create", "github", "issue"].map(String::from).into());
    }

    #[test]
    fn name_matches_outrank_description_matches() {
        let spec = |name: &str, description: &str| ToolSpec { name: name.into(), description: description.into(), parameters: json!({}) };
        let q = words("issue");
        assert!(score(&q, &spec("gh__create_issue", "x")) > score(&q, &spec("jira__create", "create an issue")));
        assert_eq!(score(&q, &spec("calendar__list", "events")), 0);
    }

    #[test]
    fn inner_arguments_accepts_the_usual_small_model_mistakes() {
        assert_eq!(inner_arguments(None).unwrap(), json!({}));
        assert_eq!(inner_arguments(Some(&json!({"a": 1}))).unwrap(), json!({"a": 1}));
        assert_eq!(inner_arguments(Some(&json!("{\"a\":1}"))).unwrap(), json!({"a": 1}));
        assert!(inner_arguments(Some(&json!("nope"))).is_err());
        assert!(inner_arguments(Some(&json!([1]))).is_err());
    }
}
