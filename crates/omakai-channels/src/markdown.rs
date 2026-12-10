//! The parts of the model's Markdown that every chat service reads the same way: where a
//! code span ends, what a heading says, where a link stops and what a pipe table holds.
//! The marks a chat app shows them with belong to that service's client.

/// How many backticks stand in a row at `at`.
pub(crate) fn backticks(chars: &[char], at: usize) -> usize {
    chars.get(at..).unwrap_or_default().iter().take_while(|&&c| c == '`').count()
}

/// The code span that opens with the backticks at `at`: where its text starts, where it
/// ends, and the first character after the closing backticks. A span opened by two
/// backticks is closed only by two, so it can hold a single one. `None` when it is never
/// closed: the backticks are then ordinary characters.
pub(crate) fn code_span(chars: &[char], at: usize) -> Option<(usize, usize, usize)> {
    let open = backticks(chars, at);
    if open == 0 {
        return None;
    }
    let mut j = at + open;
    while j < chars.len() {
        let run = backticks(chars, j);
        if run == open {
            return Some((at + open, j, j + run));
        }
        j += run.max(1);
    }
    None
}

/// The text of a heading line (`## Title`). A model often writes the whole title in bold
/// (`## **Title**`); that pair goes, since a heading is shown bold anyway. Marks inside
/// the title stay.
pub(crate) fn heading(line: &str) -> Option<&str> {
    let line = line.trim_start();
    let text = line.trim_start_matches('#');
    if text.len() == line.len() || !text.starts_with(' ') {
        return None;
    }
    let text = text.trim();
    let inner = text.strip_prefix("**").and_then(|t| t.strip_suffix("**"));
    Some(match inner {
        Some(inner) if !inner.is_empty() && !inner.contains("**") => inner,
        _ => text,
    })
}

/// The link `[label](address)` that opens at `at`: its label, its address and the first
/// character after it. Parentheses inside the address are counted, so an address that
/// holds a pair is not cut at the first `)`.
pub(crate) fn link(chars: &[char], at: usize) -> Option<(String, String, usize)> {
    if chars.get(at) != Some(&'[') {
        return None;
    }
    let close = at + 1 + chars.get(at + 1..)?.iter().position(|&c| c == ']')?;
    if chars.get(close + 1) != Some(&'(') {
        return None;
    }
    let mut depth = 1usize;
    let mut end = close + 2;
    loop {
        match chars.get(end)? {
            '(' => depth += 1,
            ')' => depth -= 1,
            c if c.is_whitespace() => return None,
            _ => {}
        }
        if depth == 0 {
            break;
        }
        end += 1;
    }
    let label: String = chars[at + 1..close].iter().collect();
    let address: String = chars[close + 2..end].iter().collect();
    (!label.is_empty() && !address.is_empty()).then_some((label, address, end + 1))
}

/// A pipe table: the header's cells and each row's, as written (marks and all).
#[derive(Debug, PartialEq)]
pub(crate) struct Table {
    pub header: Vec<String>,
    pub rows: Vec<Vec<String>>,
}

/// The table that starts at `lines[start]`, and the line after its last row. `None` when
/// no table starts there.
///
/// The table itself is `None` when it cannot be shown as rows without losing something: a
/// row with more or fewer cells than the header, or an empty first cell. Such a table is
/// to be sent as it was written.
pub(crate) fn table(lines: &[&str], start: usize) -> Option<(Option<Table>, usize)> {
    let header = cells(lines.get(start)?)?;
    let rule = cells(lines.get(start + 1)?)?;
    if header.len() < 2 || rule.len() != header.len() || !rule.iter().all(|c| is_rule(c)) {
        return None;
    }
    let mut rows = Vec::new();
    let mut end = start + 2;
    while let Some(row) = lines.get(end).and_then(|line| cells(line)) {
        rows.push(row);
        end += 1;
    }
    let regular = !rows.is_empty()
        && std::iter::once(&header)
            .chain(&rows)
            .all(|row| row.len() == header.len() && row.first().is_some_and(|c| !c.is_empty()));
    Some((regular.then_some(Table { header, rows }), end))
}

impl Table {
    /// The table as lines a phone can show, the same on every service: each row under its
    /// first cell, the other cells named by their header. With only two columns the first
    /// is no title (`| Before | After |`), so both are named. `cell` writes a cell in the
    /// service's marks and `title` makes a written cell stand out.
    pub(crate) fn lines(&self, cell: impl Fn(&str) -> String, title: impl Fn(&str) -> String) -> Vec<String> {
        let named = |header: &[String], row: &[String]| -> Vec<String> {
            header
                .iter()
                .zip(row)
                .filter(|(_, value)| !is_placeholder(value))
                .map(|(name, value)| format!("{}: {}", cell(name), cell(value)))
                .collect()
        };
        let mut out = Vec::new();
        for row in &self.rows {
            if self.header.len() == 2 {
                out.push(format!("• {}", named(&self.header, row).join(" · ")));
                continue;
            }
            let Some((first, rest)) = row.split_first() else { continue };
            if !out.is_empty() {
                out.push(String::new());
            }
            out.push(title(&cell(first)));
            let details = named(self.header.get(1..).unwrap_or_default(), rest);
            if !details.is_empty() {
                out.push(details.join(" · "));
            }
        }
        out
    }
}

/// A cell that only says "nothing here".
fn is_placeholder(cell: &str) -> bool {
    matches!(cell, "" | "-" | "—")
}

fn is_rule(cell: &str) -> bool {
    cell.contains('-') && cell.chars().all(|c| matches!(c, '-' | ':'))
}

/// The cells of one table line; `None` when the line has no cell separator. A `|` inside
/// a code span is part of the code, and `\|` is a `|` in the cell.
fn cells(line: &str) -> Option<Vec<String>> {
    let chars: Vec<char> = line.trim().chars().collect();
    let mut parts = vec![String::new()];
    let mut code_ends = 0;
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        let in_code = i < code_ends;
        if c == '`' && !in_code {
            let run = backticks(&chars, i);
            if let Some((_, _, after)) = code_span(&chars, i) {
                code_ends = after;
            }
            if let Some(part) = parts.last_mut() {
                part.extend(std::iter::repeat_n('`', run));
            }
            i += run;
            continue;
        }
        if c == '\\' && chars.get(i + 1) == Some(&'|') {
            if let Some(part) = parts.last_mut() {
                part.push('|');
            }
            i += 2;
            continue;
        }
        if c == '|' && !in_code {
            parts.push(String::new());
        } else if let Some(part) = parts.last_mut() {
            part.push(c);
        }
        i += 1;
    }
    if parts.len() < 2 {
        return None;
    }
    // The pipes around a row hold no cell: what is before the first and after the last is empty.
    if chars.first() == Some(&'|') {
        parts.remove(0);
    }
    if parts.len() > 1 && parts.last().is_some_and(|p| p.trim().is_empty()) {
        parts.pop();
    }
    Some(parts.iter().map(|p| p.trim().to_string()).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(text: &str) -> Option<(Option<Table>, usize)> {
        table(&text.lines().collect::<Vec<_>>(), 0)
    }

    fn row(cells: &[&str]) -> Vec<String> {
        cells.iter().map(|c| c.to_string()).collect()
    }

    #[test]
    fn a_table_is_its_header_and_rows() {
        let (found, end) = parse("| Name | Size |\n|:--|--:|\n| a | 1 |\nb | 2\n\nafter").unwrap();
        assert_eq!(found, Some(Table { header: row(&["Name", "Size"]), rows: vec![row(&["a", "1"]), row(&["b", "2"])] }));
        assert_eq!(end, 4, "the table ends at the empty line");
    }

    #[test]
    fn a_pipe_in_code_or_after_a_backslash_is_not_a_separator() {
        let (found, _) = parse("| Command | Means |\n|---|---|\n| `ls | wc -l` | count |\n| a \\| b | ``x ` | y`` |").unwrap();
        assert_eq!(found.unwrap().rows, [row(&["`ls | wc -l`", "count"]), row(&["a | b", "``x ` | y``"])]);
        // A backtick that is never closed opens no code.
        let (found, _) = parse("| A | B |\n|---|---|\n| it`s | 1 |").unwrap();
        assert_eq!(found.unwrap().rows, [row(&["it`s", "1"])]);
    }

    #[test]
    fn a_table_that_would_lose_something_is_not_parsed() {
        // A row with a cell too many, one with a cell too few, and an empty first cell.
        for text in [
            "| A | B |\n|---|---|\n| 1 | 2 | 3 |",
            "| A | B | C |\n|---|---|---|\n| 1 | 2 | 3 |\n| 1 | 2 |",
            "| A | B |\n|---|---|\n| | 2 |",
            "| | B |\n|---|---|\n| 1 | 2 |",
            "| A | B |\n|---|---|",
        ] {
            let (found, end) = parse(text).unwrap();
            assert_eq!(found, None, "{text}");
            assert_eq!(end, text.lines().count(), "the whole table is passed over: {text}");
        }
    }

    #[test]
    fn text_with_a_pipe_is_not_a_table() {
        assert_eq!(parse("a | b\nnot a rule | here"), None);
        assert_eq!(parse("| one cell |\n|---|\n| x |"), None);
        assert_eq!(parse("a | b\n---|---|---\n1 | 2"), None, "the rule has another number of cells");
        assert_eq!(parse("no pipe\n---|---"), None);
    }

    #[test]
    fn a_heading_loses_only_the_bold_around_all_of_it() {
        assert_eq!(heading("## Disk"), Some("Disk"));
        assert_eq!(heading("# **Disk**"), Some("Disk"));
        assert_eq!(heading("# *a* and *b*"), Some("*a* and *b*"));
        assert_eq!(heading("# **a** and **b**"), Some("**a** and **b**"));
        assert_eq!(heading("#tag"), None);
        assert_eq!(heading("plain"), None);
    }

    #[test]
    fn a_link_ends_where_its_parentheses_close() {
        let chars: Vec<char> = "[Rust](https://example.org/Rust_(language)) x".chars().collect();
        assert_eq!(link(&chars, 0), Some(("Rust".into(), "https://example.org/Rust_(language)".into(), 43)));
        for not_a_link in ["[x] (y)", "[x](never closed", "[x](two words)", "[](https://example.org)", "[x]()"] {
            assert_eq!(link(&not_a_link.chars().collect::<Vec<_>>(), 0), None, "{not_a_link}");
        }
    }

    #[test]
    fn a_code_span_closes_with_as_many_backticks_as_opened_it() {
        let chars: Vec<char> = "``a ` b`` c".chars().collect();
        assert_eq!(code_span(&chars, 0), Some((2, 7, 9)));
        assert_eq!(code_span(&"``a` b".chars().collect::<Vec<_>>(), 0), None);
    }
}
