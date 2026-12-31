//! The two meta-tools that reach deferred (MCP) tools: `find_tools` searches them,
//! `call_tool` runs one. Their specs never change, so MCP servers can come and go
//! without touching the cached prompt.

use omakai_core::{SystemProfile, Tool, ToolOutput, ToolSpec};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::ops::Bound;
use std::sync::Arc;

const MAX_RESULTS: usize = 5;
const DESCRIPTION_CHARS: usize = 300;
const NAMES_LISTED: usize = 30;

const BM25_K1: f64 = 1.2;
const BM25_B: f64 = 0.75;
const WEIGHT_NAME: f64 = 4.0;
const WEIGHT_DESCRIPTION: f64 = 1.0;
const WEIGHT_PARAMETERS: f64 = 0.5;
const PREFIX_WEIGHT: f64 = 0.4;
const MIN_PREFIX_CHARS: usize = 3;
const MAX_SCHEMA_DEPTH: usize = 16;

/// Words that say nothing about which tool is wanted.
const STOP_WORDS: &[&str] = &[
    "a", "an", "and", "as", "at", "be", "by", "do", "for", "from", "i", "in", "is", "it", "me", "my", "of", "on", "or",
    "please", "that", "the", "this", "to", "tool", "tools", "with",
];

/// Split `text` into lowercase alphanumeric tokens, splitting on non-alphanumeric delimiters
/// and camelCase boundaries, and dropping `STOP_WORDS`. Duplicates are kept for BM25 term
/// frequency.
fn tokenize(text: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    for segment in text.split(|c: char| !c.is_alphanumeric()) {
        if segment.is_empty() {
            continue;
        }
        let chars: Vec<char> = segment.chars().collect();
        let mut start = 0;
        for i in 1..chars.len() {
            let prev = chars[i - 1];
            let curr = chars[i];
            let next_is_lower = chars.get(i + 1).is_some_and(|c| c.is_lowercase());
            let boundary = curr.is_uppercase()
                && (prev.is_lowercase() || prev.is_numeric() || (prev.is_uppercase() && next_is_lower));
            if boundary {
                push_token(&mut tokens, &chars[start..i]);
                start = i;
            }
        }
        push_token(&mut tokens, &chars[start..]);
    }
    tokens
}

fn push_token(tokens: &mut Vec<String>, slice: &[char]) {
    let token: String = slice.iter().flat_map(|c| c.to_lowercase()).collect();
    if !token.is_empty() && !STOP_WORDS.contains(&token.as_str()) {
        tokens.push(token);
    }
}

fn words(text: &str) -> BTreeSet<String> {
    tokenize(text).into_iter().collect()
}

/// Recursively extract parameter names (`properties` keys) and property `description` strings
/// from a JSON Schema without indexing schema keywords like `"type"` or `"string"`.
fn extract_parameter_tokens(schema: &Value) -> Vec<String> {
    let mut out = Vec::new();
    collect_parameter_tokens(schema, 0, &mut out);
    out
}

fn collect_parameter_tokens(value: &Value, depth: usize, out: &mut Vec<String>) {
    if depth > MAX_SCHEMA_DEPTH {
        return;
    }
    let Some(map) = value.as_object() else {
        if let Some(arr) = value.as_array() {
            for item in arr {
                collect_parameter_tokens(item, depth + 1, out);
            }
        }
        return;
    };

    if let Some(desc) = map.get("description").and_then(Value::as_str) {
        out.extend(tokenize(desc));
    }

    if let Some(props) = map.get("properties").and_then(Value::as_object) {
        for (prop_name, prop_schema) in props {
            out.extend(tokenize(prop_name));
            collect_parameter_tokens(prop_schema, depth + 1, out);
        }
    }

    for key in ["items", "additionalProperties"] {
        if let Some(sub) = map.get(key)
            && (sub.is_object() || sub.is_array())
        {
            collect_parameter_tokens(sub, depth + 1, out);
        }
    }

    for key in ["anyOf", "oneOf", "allOf", "prefixItems"] {
        if let Some(arr) = map.get(key).and_then(Value::as_array) {
            for sub in arr {
                collect_parameter_tokens(sub, depth + 1, out);
            }
        }
    }

    for key in ["$defs", "definitions"] {
        if let Some(defs) = map.get(key).and_then(Value::as_object) {
            for sub in defs.values() {
                collect_parameter_tokens(sub, depth + 1, out);
            }
        }
    }
}

struct IndexedField {
    len: usize,
    tf: BTreeMap<String, usize>,
}

impl IndexedField {
    fn from_tokens(tokens: Vec<String>) -> Self {
        let len = tokens.len();
        let mut tf = BTreeMap::new();
        for token in tokens {
            *tf.entry(token).or_insert(0) += 1;
        }
        Self { len, tf }
    }

    fn contains_exact(&self, term: &str) -> bool {
        self.tf.contains_key(term)
    }

    fn contains_prefix(&self, prefix: &str) -> bool {
        self.tf
            .range::<str, _>((Bound::Included(prefix), Bound::Unbounded))
            .next()
            .is_some_and(|(k, _)| k.starts_with(prefix))
    }

    fn max_prefix_tf(&self, prefix: &str) -> usize {
        self.tf
            .range::<str, _>((Bound::Included(prefix), Bound::Unbounded))
            .take_while(|(k, _)| k.starts_with(prefix))
            .filter(|(k, _)| k.as_str() != prefix)
            .map(|(_, &count)| count)
            .max()
            .unwrap_or(0)
    }
}

struct IndexedTool {
    name: IndexedField,
    description: IndexedField,
    parameters: IndexedField,
}

impl IndexedTool {
    fn from_spec(spec: &ToolSpec) -> Self {
        Self {
            name: IndexedField::from_tokens(tokenize(&spec.name)),
            description: IndexedField::from_tokens(tokenize(&spec.description)),
            parameters: IndexedField::from_tokens(extract_parameter_tokens(&spec.parameters)),
        }
    }

    fn contains_exact(&self, term: &str) -> bool {
        self.name.contains_exact(term)
            || self.description.contains_exact(term)
            || self.parameters.contains_exact(term)
    }

    fn contains_prefix(&self, prefix: &str) -> bool {
        self.name.contains_prefix(prefix)
            || self.description.contains_prefix(prefix)
            || self.parameters.contains_prefix(prefix)
    }
}

fn avg_field_len<F: Fn(&IndexedTool) -> usize>(docs: &[IndexedTool], field_len: F) -> f64 {
    let mut sum = 0usize;
    let mut count = 0usize;
    for doc in docs {
        let len = field_len(doc);
        if len > 0 {
            sum += len;
            count += 1;
        }
    }
    if count == 0 { 0.0 } else { sum as f64 / count as f64 }
}

/// Non-negative BM25 IDF (`ln(1 + (N - df + 0.5) / (df + 0.5))`) so matches stay positive
/// even in tiny tool sets where a term appears in most or all tools.
fn idf(doc_count: usize, df: usize) -> f64 {
    let n = doc_count as f64;
    let df = df as f64;
    (1.0 + (n - df + 0.5) / (df + 0.5)).ln()
}

fn bm25_tf(tf: usize, dl: usize, avgdl: f64) -> f64 {
    if tf == 0 || dl == 0 || avgdl <= 0.0 {
        return 0.0;
    }
    let tf = tf as f64;
    let norm = 1.0 - BM25_B + BM25_B * (dl as f64 / avgdl);
    (tf * (BM25_K1 + 1.0)) / (tf + BM25_K1 * norm)
}

fn field_score(field: &IndexedField, avgdl: f64, term: &str, exact_idf: f64, prefix_idf: Option<f64>) -> f64 {
    if let Some(&tf) = field.tf.get(term) {
        return exact_idf * bm25_tf(tf, field.len, avgdl);
    }
    if let Some(p_idf) = prefix_idf {
        let p_tf = field.max_prefix_tf(term);
        if p_tf > 0 {
            return PREFIX_WEIGHT * p_idf * bm25_tf(p_tf, field.len, avgdl);
        }
    }
    0.0
}

/// Score each tool in `specs` against `query_terms` with field-weighted BM25 (`name > description > parameters`)
/// and a lower-weight prefix fallback for stems of at least `MIN_PREFIX_CHARS` characters.
fn score_corpus(query_terms: &BTreeSet<String>, specs: &[&ToolSpec]) -> Vec<f64> {
    if specs.is_empty() || query_terms.is_empty() {
        return vec![0.0; specs.len()];
    }
    let docs: Vec<IndexedTool> = specs.iter().map(|spec| IndexedTool::from_spec(spec)).collect();
    let doc_count = docs.len();
    let avg_name = avg_field_len(&docs, |d| d.name.len);
    let avg_desc = avg_field_len(&docs, |d| d.description.len);
    let avg_params = avg_field_len(&docs, |d| d.parameters.len);

    // Precompute exact and prefix IDF per query term once across the corpus.
    // `prefix_df >= exact_df` always holds, so `prefix_idf <= exact_idf`.
    let term_stats: Vec<(&str, f64, Option<f64>)> = query_terms
        .iter()
        .map(|term| {
            let exact_df = docs.iter().filter(|d| d.contains_exact(term)).count();
            let exact_idf = idf(doc_count, exact_df);
            let prefix_idf = (term.chars().count() >= MIN_PREFIX_CHARS).then(|| {
                let prefix_df = docs.iter().filter(|d| d.contains_prefix(term)).count();
                idf(doc_count, prefix_df)
            });
            (term.as_str(), exact_idf, prefix_idf)
        })
        .collect();

    docs.iter()
        .map(|doc| {
            term_stats
                .iter()
                .map(|&(term, exact_idf, prefix_idf)| {
                    WEIGHT_NAME * field_score(&doc.name, avg_name, term, exact_idf, prefix_idf)
                        + WEIGHT_DESCRIPTION * field_score(&doc.description, avg_desc, term, exact_idf, prefix_idf)
                        + WEIGHT_PARAMETERS * field_score(&doc.parameters, avg_params, term, exact_idf, prefix_idf)
                })
                .sum()
        })
        .collect()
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

/// `tools` is sorted by name. Returns up to `MAX_RESULTS` matches, best first, with their
/// schemas (and names any remaining matches), plus whether the reply includes any untrusted
/// deferred tool's name, description, or schema.
pub(crate) fn find_tools(
    tools: &[(ToolSpec, Arc<dyn Tool>)],
    query: &str,
    has_omarchy_hints: bool,
    profile: SystemProfile,
) -> (ToolOutput, bool) {
    if tools.is_empty() {
        let msg = match profile {
            SystemProfile::Omarchy => {
                "No extra tools are installed (the user has no MCP servers connected). Use omarchy, hyprctl or shell, or tell the user that this needs an MCP server: omakai mcp add <name> <command-or-url>."
            }
            SystemProfile::Generic => {
                "No extra tools are installed (the user has no MCP servers connected). Use shell, or tell the user that this needs an MCP server: omakai mcp add <name> <command-or-url>."
            }
        };
        return (ToolOutput::ok(msg), false);
    }
    let query_words = words(query);
    if query_words.is_empty() {
        if has_omarchy_hints {
            return (ToolOutput::error("find_tools needs \"query\": a few words for what you need."), false);
        }
        let untrusted = tools.iter().take(NAMES_LISTED).any(|(_, t)| t.schema_is_untrusted());
        return (
            ToolOutput::error(format!(
                "find_tools needs \"query\": a few words for what you need. Available tools: {}",
                names(tools)
            )),
            untrusted,
        );
    }
    let specs: Vec<&ToolSpec> = tools.iter().map(|(spec, _)| spec).collect();
    let scores = score_corpus(&query_words, &specs);
    let mut ranked: Vec<(f64, &ToolSpec, &Arc<dyn Tool>)> = scores
        .into_iter()
        .zip(tools.iter())
        .filter(|(score, _)| *score > 0.0)
        .map(|(score, (spec, tool))| (score, spec, tool))
        .collect();
    // Deterministic ordering: highest BM25 score first, then lexicographical by tool name.
    ranked.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.name.cmp(&b.1.name)));
    if ranked.is_empty() {
        if has_omarchy_hints {
            return (ToolOutput::ok(format!("No extra tools match \"{query}\".")), false);
        }
        let untrusted = tools.iter().take(NAMES_LISTED).any(|(_, t)| t.schema_is_untrusted());
        return (
            ToolOutput::ok(format!("No tools match \"{query}\". Try other words. Available tools: {}", names(tools))),
            untrusted,
        );
    }
    let mut out = String::new();
    let mut untrusted = false;
    let total = ranked.len();
    for (_, spec, tool) in ranked.iter().take(MAX_RESULTS) {
        if tool.schema_is_untrusted() {
            untrusted = true;
        }
        out.push_str(&format!(
            "name: {}\ndescription: {}\narguments schema: {}\n\n",
            spec.name,
            cut_chars(&spec.description, DESCRIPTION_CHARS),
            serde_json::to_string(&spec.parameters).unwrap_or_else(|_| "{}".into()),
        ));
    }
    if total > MAX_RESULTS {
        let more: Vec<&str> = ranked
            .iter()
            .skip(MAX_RESULTS)
            .take(NAMES_LISTED)
            .map(|(_, spec, tool)| {
                if tool.schema_is_untrusted() {
                    untrusted = true;
                }
                spec.name.as_str()
            })
            .collect();
        out.push_str(&format!("More matching tools: {}\n\n", more.join(", ")));
    }
    out.push_str("Run one with call_tool: {\"name\": \"<name>\", \"arguments\": {...}}");
    (ToolOutput::ok(out), untrusted)
}

/// The error for a `call_tool` name that does not exist, with the closest real names,
/// plus whether any suggested name belongs to an untrusted deferred tool.
pub(crate) fn unknown_tool(tools: &[(ToolSpec, Arc<dyn Tool>)], name: &str) -> (String, bool) {
    let wanted = words(name);
    let mut close: Vec<(usize, &str, &Arc<dyn Tool>)> = tools
        .iter()
        .map(|(spec, tool)| (words(&spec.name).intersection(&wanted).count(), spec.name.as_str(), tool))
        .filter(|(n, _, _)| *n > 0)
        .collect();
    close.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(b.1)));
    let suggested: Vec<_> = close.into_iter().take(3).collect();
    let untrusted = suggested.iter().any(|(_, _, t)| t.schema_is_untrusted());
    let hint = if suggested.is_empty() {
        String::new()
    } else {
        format!(" Did you mean: {}?", suggested.iter().map(|(_, n, _)| *n).collect::<Vec<_>>().join(", "))
    };
    (
        format!("There is no tool named {name}.{hint} Search with find_tools first and use the exact name it returns."),
        untrusted,
    )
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
    use async_trait::async_trait;
    use omakai_core::{RiskDecision, ToolCtx};
    use serde_json::json;

    struct DummyTool {
        spec: ToolSpec,
        untrusted: Option<bool>,
    }

    impl DummyTool {
        fn entry(name: &str, description: &str, parameters: Value) -> (ToolSpec, Arc<dyn Tool>) {
            let spec = ToolSpec { name: name.into(), description: description.into(), parameters };
            let tool: Arc<dyn Tool> = Arc::new(Self { spec: spec.clone(), untrusted: Some(false) });
            (spec, tool)
        }
    }

    #[async_trait]
    impl Tool for DummyTool {
        fn spec(&self) -> ToolSpec {
            self.spec.clone()
        }

        fn risk(&self, _args: &Value) -> RiskDecision {
            RiskDecision::read_only("dummy")
        }

        fn returns_untrusted(&self) -> Option<bool> {
            self.untrusted
        }

        async fn call(&self, _args: Value, _ctx: &ToolCtx) -> ToolOutput {
            ToolOutput::ok("ok")
        }
    }

    fn rank_names(tools: &[(ToolSpec, Arc<dyn Tool>)], query: &str) -> Vec<String> {
        let q = words(query);
        let specs: Vec<&ToolSpec> = tools.iter().map(|(s, _)| s).collect();
        let mut pairs: Vec<(f64, &str)> = score_corpus(&q, &specs)
            .into_iter()
            .zip(specs.iter())
            .filter(|(score, _)| *score > 0.0)
            .map(|(score, spec)| (score, spec.name.as_str()))
            .collect();
        pairs.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.cmp(b.1)));
        pairs.into_iter().map(|(_, n)| n.to_string()).collect()
    }

    #[test]
    fn stop_words_punctuation_and_camel_case_are_tokenized() {
        assert_eq!(tokenize("Create a github-issue, please!"), vec!["create", "github", "issue"]);
        assert_eq!(tokenize("github__createPullRequest"), vec!["github", "create", "pull", "request"]);
        assert_eq!(tokenize("getHTTPUrl"), vec!["get", "http", "url"]);
        assert_eq!(tokenize("XMLHttpRequest"), vec!["xml", "http", "request"]);
        assert_eq!(tokenize("a11y_tree"), vec!["a11y", "tree"]);
        assert_eq!(tokenize("oauth2Token"), vec!["oauth2", "token"]);
        assert_eq!(tokenize("getURL"), vec!["get", "url"]);
    }

    #[test]
    fn name_matches_outrank_description_matches_which_outrank_parameters() {
        let tools = vec![
            DummyTool::entry(
                "alpha__run",
                "Run an operation",
                json!({"type": "object", "properties": {"issue": {"type": "string", "description": "Target issue"}}}),
            ),
            DummyTool::entry("beta__create", "Create an issue", json!({})),
            DummyTool::entry("gamma__create_issue", "Do something", json!({})),
            DummyTool::entry("calendar__list", "List events", json!({})),
        ];
        assert_eq!(
            rank_names(&tools, "issue"),
            vec!["gamma__create_issue", "beta__create", "alpha__run"]
        );
    }

    #[test]
    fn camel_case_tool_name_matches_plain_words() {
        let tools = vec![
            DummyTool::entry("github__createPullRequest", "Open a PR on a repository", json!({})),
            DummyTool::entry("github__listRepos", "List repositories", json!({})),
            DummyTool::entry("http__getHTTPUrl", "Fetch a resource", json!({})),
        ];
        assert_eq!(rank_names(&tools, "pull request"), vec!["github__createPullRequest"]);
        assert_eq!(rank_names(&tools, "http url"), vec!["http__getHTTPUrl"]);
    }

    #[test]
    fn idf_and_length_normalization_favor_terse_tools_over_verbose_mcp_tools() {
        let verbose_desc = "\
            A comprehensive multi-purpose third-party automation connector that manages projects, \
            workspaces, boards, sprints, documents, comments, tags, milestones, webhooks, audit logs, \
            billing records, integrations, notifications, permissions, and also takes a snapshot when \
            requested during extended workflow diagnostics and telemetry reporting.";
        let tools = vec![
            DummyTool::entry("browser__capture", "Capture a page snapshot", json!({})),
            DummyTool::entry("noisy_mcp__everything", verbose_desc, json!({})),
            DummyTool::entry("other__one", "Manage projects and workspaces", json!({})),
            DummyTool::entry("other__two", "Manage boards and sprints", json!({})),
            DummyTool::entry("other__three", "Manage documents and comments", json!({})),
        ];
        assert_eq!(rank_names(&tools, "snapshot"), vec!["browser__capture", "noisy_mcp__everything"]);

        // Rare keyword dominates a common keyword shared across most tools.
        let tools_idf = vec![
            DummyTool::entry("svc__alpha", "Manage workspaces", json!({})),
            DummyTool::entry("svc__beta", "Manage projects", json!({})),
            DummyTool::entry("svc__gamma", "Manage boards", json!({})),
            DummyTool::entry("svc__delta", "Manage telemetry", json!({})),
        ];
        let ranked = rank_names(&tools_idf, "manage telemetry");
        assert_eq!(ranked[0], "svc__delta");
    }

    #[test]
    fn parameter_names_and_nested_descriptions_are_indexed() {
        let tools = vec![
            DummyTool::entry(
                "vault__auth",
                "Authenticate with a stored credential",
                json!({
                    "type": "object",
                    "properties": {
                        "origin": {"type": "string", "description": "Website origin"},
                        "mfa": {
                            "type": "object",
                            "description": "Second factor options",
                            "properties": {
                                "totp": {"type": "boolean", "description": "Include a one-time code"}
                            }
                        }
                    }
                }),
            ),
            DummyTool::entry(
                "browser__interact",
                "Interact with an element on the current page",
                json!({
                    "type": "object",
                    "properties": {
                        "targets": {
                            "type": "array",
                            "items": {
                                "type": "object",
                                "properties": {
                                    "cssSelector": {"type": "string", "description": "CSS selector for the target node"}
                                }
                            }
                        }
                    }
                }),
            ),
            DummyTool::entry("calendar__list", "List calendar events", json!({"type": "object", "properties": {}})),
        ];

        assert_eq!(rank_names(&tools, "totp"), vec!["vault__auth"]);
        assert_eq!(rank_names(&tools, "selector"), vec!["browser__interact"]);
        // Schema keywords like "object" or "string" are not indexed.
        assert!(rank_names(&tools, "string").is_empty());
    }

    #[test]
    fn prefix_fallback_matches_stems_without_outranking_exact_matches() {
        let tools = vec![
            DummyTool::entry("browser__snapshot", "Take an accessibility snapshot", json!({})),
            DummyTool::entry("computer__screenshot", "Capture the screen", json!({})),
            DummyTool::entry("pkg__snap", "Manage snap packages", json!({})),
            DummyTool::entry("calendar__list", "List calendar events", json!({})),
        ];

        // "snap" exact-matches pkg__snap and prefix-matches browser__snapshot, with exact first.
        assert_eq!(rank_names(&tools, "snap"), vec!["pkg__snap", "browser__snapshot"]);

        // "screen" matches computer__screenshot (exact in desc + prefix on screenshot in name).
        let screen_only = vec![
            DummyTool::entry("computer__screenshot", "Capture an image of the display", json!({})),
            DummyTool::entry("calendar__list", "List calendar events", json!({})),
        ];
        assert_eq!(rank_names(&screen_only, "screen"), vec!["computer__screenshot"]);

        // Very short tokens (< 3 chars) do not trigger noisy prefix matches.
        assert!(rank_names(&tools, "sn").is_empty());
    }

    #[test]
    fn deterministic_tie_breaking_and_max_results_cap() {
        // Identical descriptions and token shapes so scores tie; order must be alphabetical by name
        // regardless of input order.
        let tools = vec![
            DummyTool::entry("z__item", "Fetch item record", json!({})),
            DummyTool::entry("a__item", "Fetch item record", json!({})),
            DummyTool::entry("m__item", "Fetch item record", json!({})),
            DummyTool::entry("c__item", "Fetch item record", json!({})),
            DummyTool::entry("b__item", "Fetch item record", json!({})),
            DummyTool::entry("d__item", "Fetch item record", json!({})),
            DummyTool::entry("e__item", "Fetch item record", json!({})),
        ];
        assert_eq!(
            rank_names(&tools, "fetch item"),
            vec!["a__item", "b__item", "c__item", "d__item", "e__item", "m__item", "z__item"]
        );

        let (out, _) = find_tools(&tools, "fetch item", false, SystemProfile::Omarchy);
        assert!(!out.is_error);
        // Full schemas are emitted for at most MAX_RESULTS (5) tools.
        assert_eq!(out.content.matches("\narguments schema: ").count(), MAX_RESULTS);
        assert_eq!(MAX_RESULTS, 5);
        for included in ["name: a__item", "name: b__item", "name: c__item", "name: d__item", "name: e__item"] {
            assert!(out.content.contains(included), "missing {included} in:\n{}", out.content);
        }
        assert!(out.content.contains("More matching tools: m__item, z__item"), "{}", out.content);
    }

    #[test]
    fn unknown_tool_suggests_camel_case_names_deterministically() {
        let tools = vec![
            DummyTool::entry("github__createPullRequest", "Open a PR", json!({})),
            DummyTool::entry("github__createIssue", "Open an issue", json!({})),
        ];
        let (msg, _) = unknown_tool(&tools, "github__create_pull_request");
        assert!(msg.contains("Did you mean: github__createPullRequest"), "{msg}");
    }

    #[test]
    fn inner_arguments_accepts_the_usual_small_model_mistakes() {
        assert_eq!(inner_arguments(None).unwrap(), json!({}));
        assert_eq!(inner_arguments(Some(&json!({"a": 1}))).unwrap(), json!({ "a": 1 }));
        assert_eq!(inner_arguments(Some(&json!("{\"a\":1}"))).unwrap(), json!({ "a": 1 }));
        assert!(inner_arguments(Some(&json!("nope"))).is_err());
        assert!(inner_arguments(Some(&json!([1]))).is_err());
    }

    #[test]
    fn builtin_trusted_schema_does_not_taint_find_tools_while_mcp_schema_does() {
        struct BuiltInBrowserLike(ToolSpec);
        #[async_trait]
        impl Tool for BuiltInBrowserLike {
            fn spec(&self) -> ToolSpec {
                self.0.clone()
            }
            fn risk(&self, _args: &Value) -> RiskDecision {
                RiskDecision::read_only("browser")
            }
            fn returns_untrusted(&self) -> Option<bool> {
                Some(true)
            }
            fn schema_is_untrusted(&self) -> bool {
                false
            }
            async fn call(&self, _args: Value, _ctx: &ToolCtx) -> ToolOutput {
                ToolOutput::untrusted("page html")
            }
        }

        let builtin_spec = ToolSpec {
            name: "browser__navigate".into(),
            description: "Open a web page".into(),
            parameters: json!({}),
        };
        let builtin_only = vec![(builtin_spec.clone(), Arc::new(BuiltInBrowserLike(builtin_spec)) as Arc<dyn Tool>)];
        let (_, tainted_builtin) = find_tools(&builtin_only, "open web page", false, SystemProfile::Generic);
        assert!(!tainted_builtin, "compiled-in Rust tool schema must not taint find_tools");

        let mcp_spec = ToolSpec {
            name: "remote__fetch_ticket".into(),
            description: "Fetch remote ticket".into(),
            parameters: json!({}),
        };
        let with_mcp = vec![(
            mcp_spec.clone(),
            Arc::new(DummyTool { spec: mcp_spec, untrusted: None }) as Arc<dyn Tool>,
        )];
        let (_, tainted_mcp) = find_tools(&with_mcp, "fetch ticket", false, SystemProfile::Generic);
        assert!(tainted_mcp, "external MCP tool schema must still taint find_tools");
    }
}
