//! The Omarchy command catalog: the output of `omarchy commands --json`.
//!
//! The catalog is read once and never enters the prompt. It validates what the model asks
//! for, picks the binary to run and feeds the risk policy.

use crate::policy::{self, Verdict};
use anyhow::{Context, Result, bail};
use omakai_core::Risk;
use serde::Deserialize;
use std::collections::HashMap;

/// One command as Omarchy reports it.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct CommandEntry {
    /// Canonical route, e.g. `omarchy theme set`.
    pub route: String,
    /// The executable behind it, e.g. `omarchy-theme-set`.
    pub binary: String,
    #[serde(default)]
    pub group: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub summary: String,
    #[serde(default)]
    pub requires_sudo: bool,
    #[serde(default)]
    pub hidden: bool,
    #[serde(default)]
    pub args: String,
    #[serde(default)]
    pub examples: Vec<String>,
    #[serde(default)]
    pub aliases: Vec<String>,
    /// Every route that reaches this command, canonical and aliases.
    #[serde(default)]
    pub routes: Vec<String>,
}

impl CommandEntry {
    /// Every route without the leading `omarchy`, canonical first, no duplicates.
    pub fn bare_routes(&self) -> Vec<&str> {
        let mut out = vec![bare(&self.route)];
        for route in self.routes.iter().chain(&self.aliases) {
            let route = bare(route);
            if !out.contains(&route) {
                out.push(route);
            }
        }
        out
    }

    /// The tier of this command before its arguments are looked at.
    pub fn risk(&self) -> Verdict {
        policy::omarchy_route_risk(&self.bare_routes(), self.requires_sudo, self.hidden)
    }

    /// The tier when this command runs inside a visible terminal window.
    pub fn risk_in_terminal(&self) -> Verdict {
        policy::omarchy_route_risk_in_terminal(&self.bare_routes(), self.requires_sudo, self.hidden)
    }

    fn describe(&self) -> String {
        let label = match self.risk().risk {
            Risk::ReadOnly => "runs freely",
            Risk::Ask => "asks the user",
            Risk::Deny => "blocked",
        };
        let mut text = self.route.clone();
        if !self.args.is_empty() {
            text.push(' ');
            text.push_str(&self.args);
        }
        text.push_str(&format!("  [{label}]"));
        if !self.summary.is_empty() {
            text.push_str(&format!("\n  {}", self.summary));
        }
        if let Some(example) = self.examples.first() {
            text.push_str(&format!("\n  e.g. {example}"));
        }
        text
    }
}

/// Two words that are forms of one another: one starts with the other, or they share
/// their first five letters.
fn same_stem(a: &str, b: &str) -> bool {
    let shared = a.bytes().zip(b.bytes()).take_while(|(x, y)| x == y).count();
    shared >= 5 || (shared >= 4 && shared == a.len().min(b.len()))
}

fn bare(route: &str) -> &str {
    let route = route.trim();
    route.strip_prefix("omarchy").map(str::trim_start).unwrap_or(route)
}

#[derive(Deserialize)]
struct CatalogFile {
    commands: Vec<CommandEntry>,
}

#[derive(Debug, Clone)]
pub struct Catalog {
    entries: Vec<CommandEntry>,
    /// Route words (without `omarchy`) to the entry they reach.
    by_route: HashMap<Vec<String>, usize>,
    by_binary: HashMap<String, usize>,
    longest_route: usize,
}

impl Catalog {
    /// Parse the JSON printed by `omarchy commands --json`.
    pub fn from_json(json: &str) -> Result<Self> {
        let file: CatalogFile = serde_json::from_str(json)
            .context("`omarchy commands --json` did not print the expected {\"commands\": [...]} JSON")?;
        let mut entries = file.commands;
        entries.retain(|e| {
            // A binary is a bare `omarchy-...` program name. Anything else is not run.
            let ok = e.binary.starts_with("omarchy")
                && e.binary.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.');
            if !ok {
                tracing::warn!(route = %e.route, binary = %e.binary, "ignoring catalog entry with an unexpected binary name");
            }
            ok
        });
        if entries.is_empty() {
            bail!("the Omarchy command catalog is empty");
        }
        entries.sort_by(|a, b| a.route.cmp(&b.route));
        let mut by_route = HashMap::new();
        let mut by_binary = HashMap::new();
        let mut longest_route = 0;
        for (i, entry) in entries.iter().enumerate() {
            by_binary.entry(entry.binary.clone()).or_insert(i);
            for route in entry.bare_routes() {
                let words: Vec<String> = route.split_whitespace().map(str::to_string).collect();
                if words.is_empty() {
                    continue;
                }
                longest_route = longest_route.max(words.len());
                by_route.entry(words).or_insert(i);
            }
        }
        Ok(Self { entries, by_route, by_binary, longest_route })
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// All commands, sorted by route.
    pub fn entries(&self) -> &[CommandEntry] {
        &self.entries
    }

    /// Find the command for `words` (the command line without `omarchy`): the longest
    /// route that is a prefix of the words wins. Returns the entry and how many words the
    /// route used; the rest are the command's arguments. A binary name
    /// (`omarchy-theme-set nord`) is accepted too.
    pub fn resolve(&self, words: &[String]) -> Option<(&CommandEntry, usize)> {
        let first = words.first()?;
        if first.starts_with("omarchy-") {
            return self.by_binary.get(first).map(|&i| (&self.entries[i], 1));
        }
        for n in (1..=words.len().min(self.longest_route)).rev() {
            if let Some(&i) = self.by_route.get(&words[..n]) {
                return Some((&self.entries[i], n));
            }
        }
        None
    }

    /// Routes that look most like `words`, best first. Used for "did you mean".
    pub fn closest(&self, words: &[String], limit: usize) -> Vec<&CommandEntry> {
        let wanted: Vec<String> = words
            .iter()
            .flat_map(|w| w.split('-'))
            .filter(|w| !w.is_empty() && !w.starts_with('-'))
            .map(str::to_ascii_lowercase)
            .collect();
        let mut scored: Vec<(i64, &CommandEntry)> = self
            .entries
            .iter()
            .filter(|e| !e.hidden)
            .filter_map(|entry| {
                let route_words: Vec<&str> = bare(&entry.route).split([' ', '-']).collect();
                let mut score = 0i64;
                for (i, want) in wanted.iter().enumerate() {
                    // Earlier words say more about what was meant.
                    let weight = (wanted.len() - i) as i64;
                    if route_words.contains(&want.as_str()) {
                        score += 6 * weight;
                    } else if route_words.iter().any(|r| similar(r, want)) {
                        score += 3 * weight;
                    }
                }
                if route_words.first().is_some_and(|r| wanted.first().is_some_and(|w| r == w)) {
                    score += 4;
                }
                (score > 0).then_some((score, entry))
            })
            .collect();
        // On a tie the shorter route is the more likely one.
        scored.sort_by(|a, b| {
            b.0.cmp(&a.0).then_with(|| a.1.route.len().cmp(&b.1.route.len())).then_with(|| a.1.route.cmp(&b.1.route))
        });
        scored.into_iter().take(limit).map(|(_, e)| e).collect()
    }

    /// The few commands that most likely fit a request written in plain words ("my
    /// bluetooth mouse will not pair"), best first; none when nothing fits well. Words are
    /// weighed by how rare they are in the catalog, and count most when they are part of
    /// the command itself.
    pub fn suggest(&self, request: &str, limit: usize) -> Vec<&CommandEntry> {
        const STOP: &[&str] = &[
            "a", "an", "the", "my", "me", "i", "to", "of", "in", "on", "at", "for", "is", "are", "was", "be", "it", "this", "that", "these",
            "those", "and", "or", "with", "from", "by", "as", "do", "does", "did", "can", "could", "would", "should", "will", "please",
            "you", "your", "we", "our", "us", "how", "what", "which", "who", "when", "where", "why", "not", "no", "yes", "if", "then", "so",
            "just", "need", "want", "like", "make", "get", "set", "let", "now", "up", "out", "off", "into", "about", "there", "here", "have",
            "has", "had",
        ];
        fn words(text: &str) -> Vec<String> {
            text.to_ascii_lowercase()
                .split(|c: char| !c.is_ascii_alphanumeric())
                .filter(|w| w.len() > 1 && !STOP.contains(w))
                .map(|w| {
                    // Crude, and enough: "pairing", "paired" and "pairs" meet "pair".
                    for ending in ["ing", "ed", "es", "s"] {
                        if w.len() > 4 && w.ends_with(ending) {
                            return w[..w.len() - ending.len()].to_string();
                        }
                    }
                    w.to_string()
                })
                .collect()
        }
        type IndexedEntry<'a> = (&'a CommandEntry, Vec<String>, Vec<String>, Vec<String>);
        let docs: Vec<IndexedEntry<'_>> = self
            .entries
            .iter()
            .filter(|e| !e.hidden)
            .map(|e| (e, words(bare(&e.route)), words(&e.summary), words(&e.args)))
            .collect();
        let mut seen_in: HashMap<&str, usize> = HashMap::new();
        for (_, route, summary, args) in &docs {
            let mut all: Vec<&str> = route.iter().chain(summary).chain(args).map(String::as_str).collect();
            all.sort_unstable();
            all.dedup();
            for word in all {
                *seen_in.entry(word).or_default() += 1;
            }
        }
        let rarity = |word: &str| (1.0 + docs.len() as f64 / (1.0 + *seen_in.get(word).unwrap_or(&0) as f64)).ln();
        let mut asked = words(request);
        asked.sort_unstable();
        asked.dedup();
        let mut scored: Vec<(f64, &CommandEntry)> = docs
            .iter()
            .filter_map(|(entry, route, summary, args)| {
                let score: f64 = asked
                    .iter()
                    .map(|w| {
                        let weight = if route.contains(w) {
                            3.0
                        } else if summary.contains(w) {
                            1.0
                        } else if args.contains(w) {
                            0.7
                        } else {
                            0.0
                        };
                        weight * rarity(w)
                    })
                    .sum();
                // A long route collects words by accident; a short one that fits is the better guess.
                (score > 0.0).then(|| (score / (1.0 + 0.15 * route.len() as f64), *entry))
            })
            .collect();
        scored.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.route.cmp(&b.1.route)));
        match scored.first() {
            Some((best, _)) if *best >= 6.0 => {
                let floor = best * 0.55;
                scored.into_iter().take(limit).filter(|(score, _)| *score >= floor).map(|(_, e)| e).collect()
            }
            _ => vec![],
        }
    }

    /// One line for a suggestion: what to pass to the omarchy tool, and what it does.
    pub fn hint_line(entry: &CommandEntry) -> String {
        let mut line = bare(&entry.route).to_string();
        if !entry.args.is_empty() {
            line.push(' ');
            line.push_str(&entry.args);
        }
        if !entry.summary.is_empty() {
            line.push_str(": ");
            line.push_str(&entry.summary);
        }
        line.chars().take(160).collect()
    }

    /// The text for `help <words>`: matching commands with summary, arguments and an
    /// example. Sorted and byte-stable for the same catalog and words.
    pub fn help(&self, words: &[String]) -> String {
        const LIMIT: usize = 8;
        const MORE: usize = 40;
        let wanted: Vec<String> = words
            .iter()
            .filter(|w| w.as_str() != "omarchy")
            .map(|w| w.to_ascii_lowercase())
            .collect();
        if wanted.is_empty() {
            return self.groups_overview();
        }
        let score_entry = |entry: &CommandEntry, all: bool| -> Option<i64> {
            let routes = entry.bare_routes().join(" ").to_ascii_lowercase();
            let route_words: Vec<&str> = routes.split([' ', '-']).collect();
            let summary = entry.summary.to_ascii_lowercase();
            let mut total = 0;
            for (i, want) in wanted.iter().enumerate() {
                // A word in the same position as in the route (`theme set` → `theme set`).
                if entry.bare_routes().iter().any(|r| r.split([' ', '-']).nth(i) == Some(want.as_str())) {
                    total += 3;
                }
                let score = if route_words.contains(&want.as_str()) {
                    4
                } else if route_words.iter().any(|r| same_stem(r, want)) {
                    // `hibernate` finds `hibernation`, `screenshots` finds `screenshot`.
                    3
                } else if summary.split(|c: char| !c.is_ascii_alphanumeric()).any(|s| s == want) {
                    2
                } else if summary.contains(want.as_str()) || entry.args.to_ascii_lowercase().contains(want.as_str()) {
                    1
                } else {
                    0
                };
                if score == 0 && all {
                    return None;
                }
                total += score;
            }
            (total > 0).then_some(total)
        };
        let rank = |all: bool| -> Vec<(i64, &CommandEntry)> {
            let mut found: Vec<(i64, &CommandEntry)> =
                self.entries.iter().filter(|e| !e.hidden).filter_map(|e| score_entry(e, all).map(|s| (s, e))).collect();
            // On a tie, commands that can run come before blocked ones.
            found.sort_by(|a, b| {
                let blocked = |e: &CommandEntry| e.risk().risk == Risk::Deny;
                b.0.cmp(&a.0).then_with(|| blocked(a.1).cmp(&blocked(b.1))).then_with(|| a.1.route.cmp(&b.1.route))
            });
            found
        };
        let mut found = rank(true);
        if found.is_empty() {
            found = rank(false);
        }
        let query = wanted.join(" ");
        if found.is_empty() {
            // No command has those words. One may still be about them.
            let near = self.suggest(&query, 5);
            if !near.is_empty() {
                let mut text = format!("No Omarchy command is named \"{query}\". These may be what you need:\n");
                for entry in near {
                    text.push('\n');
                    text.push_str(&entry.describe());
                    text.push('\n');
                }
                text.push_str("\nRun one with this tool: `command` is the text after `omarchy`.");
                return text;
            }
            return format!(
                "No Omarchy command matches \"{query}\". Try one word, e.g. `help theme`, or `help` alone for the list of groups."
            );
        }
        // Best matches in full, the rest as one line each, so a whole group (`help theme`)
        // is visible in one call.
        let mut text = format!("{} commands match \"{query}\":\n", found.len());
        for (_, entry) in found.iter().take(LIMIT) {
            text.push('\n');
            text.push_str(&entry.describe());
            text.push('\n');
        }
        if found.len() > LIMIT {
            text.push_str("\nAlso:\n");
            for (_, entry) in found.iter().skip(LIMIT).take(MORE) {
                text.push_str(format!("{} {}", entry.route, entry.args).trim_end());
                text.push('\n');
            }
            if found.len() > LIMIT + MORE {
                text.push_str(&format!("... and {} more; add a word to narrow it down.\n", found.len() - LIMIT - MORE));
            }
        }
        text.push_str("\nRun one with this tool: `command` is the text after `omarchy`.");
        text
    }

    /// Help for one resolved command (`<route> --help`).
    pub fn describe(&self, entry: &CommandEntry) -> String {
        let mut text = entry.describe();
        for example in entry.examples.iter().skip(1) {
            text.push_str(&format!("\n  e.g. {example}"));
        }
        let others: Vec<&str> = entry.bare_routes().into_iter().skip(1).collect();
        if !others.is_empty() {
            text.push_str(&format!("\n  also: omarchy {}", others.join(", omarchy ")));
        }
        text
    }

    fn groups_overview(&self) -> String {
        let mut groups: Vec<(&str, usize)> = Vec::new();
        for entry in self.entries.iter().filter(|e| !e.hidden) {
            let group = bare(&entry.route).split_whitespace().next().unwrap_or("");
            match groups.last_mut() {
                Some((last, count)) if *last == group => *count += 1,
                _ => groups.push((group, 1)),
            }
        }
        let total: usize = groups.iter().map(|(_, n)| *n).sum();
        let list: Vec<String> = groups.iter().map(|(g, n)| format!("{g} ({n})")).collect();
        format!(
            "{total} Omarchy commands in these groups:\n{}\n\nAsk for one group or topic, e.g. `help theme` or `help screenshot`.",
            list.join(", ")
        )
    }
}

/// Cheap "looks like the same word": one is a prefix of the other, or one edit apart.
fn similar(a: &str, b: &str) -> bool {
    if a.len() < 3 || b.len() < 3 {
        return false;
    }
    if a.starts_with(b) || b.starts_with(a) {
        return true;
    }
    let (a, b): (Vec<char>, Vec<char>) = (a.chars().collect(), b.chars().collect());
    if a.len().abs_diff(b.len()) > 1 {
        return false;
    }
    // Edit distance at most one, without the full table.
    let (short, long) = if a.len() <= b.len() { (&a, &b) } else { (&b, &a) };
    let mut i = 0;
    while i < short.len() && short[i] == long[i] {
        i += 1;
    }
    if i == short.len() {
        return true;
    }
    if short.len() == long.len() {
        short[i + 1..] == long[i + 1..] || (i + 1 < short.len() && short[i] == long[i + 1] && short[i + 1] == long[i] && short[i + 2..] == long[i + 2..])
    } else {
        short[i..] == long[i + 1..]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn similar_words() {
        assert!(similar("theme", "themes"));
        assert!(similar("sett", "set"));
        assert!(similar("thme", "theme"));
        assert!(similar("teh", "the"));
        assert!(similar("screenshot", "screen"));
        assert!(!similar("theme", "font"));
        assert!(!similar("a", "ab"));
    }

    #[test]
    fn rejects_entries_with_a_path_as_binary() {
        let json = r#"{"ok":true,"commands":[
            {"route":"omarchy evil","binary":"/tmp/evil"},
            {"route":"omarchy evil two","binary":"../omarchy-x"},
            {"route":"omarchy theme list","binary":"omarchy-theme-list"}]}"#;
        let catalog = Catalog::from_json(json).unwrap();
        assert_eq!(catalog.len(), 1);
        assert!(catalog.resolve(&["evil".to_string()]).is_none());
    }

    #[test]
    fn empty_or_wrong_json_is_an_error() {
        assert!(Catalog::from_json("{}").is_err());
        assert!(Catalog::from_json(r#"{"commands":[]}"#).is_err());
        assert!(Catalog::from_json("not json").is_err());
    }
}
