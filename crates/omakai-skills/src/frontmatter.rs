//! The front matter of a `SKILL.md`, parsed by hand.
//!
//! Only `name` and `description` matter, so this reads the small part of YAML that real
//! skills use for them: plain, quoted, folded (`>`) and literal (`|`) values, and plain
//! values continued on indented lines. Every other key is skipped, nested or not.

pub(crate) struct Parsed {
    pub name: String,
    pub description: String,
    /// Everything after the front matter, without leading blank lines.
    pub body: String,
}

pub(crate) const NAME_RULE: &str =
    "a skill name is lowercase letters, digits and single hyphens, at most 64 characters (example: my-skill)";

/// The Agent Skills naming rule. The name is also a directory name and what the model types.
pub(crate) fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        && !name.starts_with('-')
        && !name.ends_with('-')
        && !name.contains("--")
}

/// Parse a whole `SKILL.md`. The error is a short reason, written for the skill's author.
pub(crate) fn parse(text: &str) -> Result<Parsed, String> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut lines = text.split_inclusive('\n');

    if lines.next().map(str::trim_end) != Some("---") {
        return Err("the file must start with a `---` line, then `name:` and `description:`, then another `---` line".into());
    }

    let mut front: Vec<&str> = Vec::new();
    let mut consumed = text.split_inclusive('\n').next().map_or(0, str::len);
    let mut closed = false;
    for line in lines {
        consumed += line.len();
        if line.trim_end() == "---" {
            closed = true;
            break;
        }
        front.push(line.trim_end_matches(['\n', '\r']));
    }
    if !closed {
        return Err("the front matter is not closed: add a `---` line after `description:`".into());
    }

    let mut name = None;
    let mut description = None;
    let mut i = 0;
    while i < front.len() {
        let line = front[i];
        i += 1;
        // Indented lines here belong to a key we skipped; `#` starts a comment.
        if line.trim().is_empty() || line.starts_with([' ', '\t', '#']) {
            continue;
        }
        let Some((key, rest)) = line.split_once(':') else { continue };
        let slot = match key.trim() {
            "name" => &mut name,
            "description" => &mut description,
            _ => continue,
        };
        let value = read_value(rest, &front, &mut i);
        if slot.is_none() {
            *slot = Some(value);
        }
    }

    let name = name.filter(|n| !n.is_empty()).ok_or("the front matter has no `name:`")?;
    if !valid_name(&name) {
        return Err(format!("the name `{name}` is not valid: {NAME_RULE}"));
    }
    let description = description
        .filter(|d| !d.is_empty())
        .ok_or("the front matter has no `description:` (one sentence saying when to use the skill)")?;

    let mut body = &text[consumed..];
    while let Some(line) = body.split_inclusive('\n').next() {
        if !line.trim().is_empty() {
            break;
        }
        body = &body[line.len()..];
    }

    Ok(Parsed { name, description, body: body.to_string() })
}

/// The value that starts after `key:` on line `i - 1`, including any lines it continues on.
/// Returned on one line with single spaces, which is how it is shown in the index.
fn read_value(rest: &str, front: &[&str], i: &mut usize) -> String {
    let first = rest.trim();
    let header = match first.find(" #") {
        Some(at) if first.starts_with(['>', '|']) => first[..at].trim_end(),
        _ => first,
    };
    let is_block = header.starts_with(['>', '|']) && header[1..].chars().all(|c| matches!(c, '+' | '-' | '0'..='9'));

    let mut parts: Vec<String> = Vec::new();
    if !is_block {
        parts.push(unquote(first));
    }
    while let Some(next) = front.get(*i) {
        let continues = next.starts_with([' ', '\t']) || (is_block && next.trim().is_empty());
        if !continues {
            break;
        }
        parts.push(next.trim().to_string());
        *i += 1;
    }
    parts.join(" ").split_whitespace().collect::<Vec<_>>().join(" ")
}

fn unquote(value: &str) -> String {
    if let Some(rest) = value.strip_prefix('\'') {
        let mut out = String::new();
        let mut chars = rest.chars().peekable();
        while let Some(c) = chars.next() {
            if c == '\'' {
                if chars.peek() == Some(&'\'') {
                    chars.next();
                    out.push('\'');
                } else {
                    return out;
                }
            } else {
                out.push(c);
            }
        }
        return value.to_string();
    }
    if let Some(rest) = value.strip_prefix('"') {
        let mut out = String::new();
        let mut chars = rest.chars();
        while let Some(c) = chars.next() {
            match c {
                '\\' => match chars.next() {
                    Some('"') => out.push('"'),
                    Some('\\') => out.push('\\'),
                    Some('n') => out.push(' '),
                    Some('t') => out.push(' '),
                    Some(other) => {
                        out.push('\\');
                        out.push(other);
                    }
                    None => out.push('\\'),
                },
                '"' => return out,
                other => out.push(other),
            }
        }
        return value.to_string();
    }
    // A plain value ends at a ` #` comment.
    match value.find(" #") {
        Some(at) => value[..at].trim_end().to_string(),
        None => value.to_string(),
    }
}
