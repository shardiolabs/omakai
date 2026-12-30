//! The front matter of a `SKILL.md`, parsed by hand.
//!
//! Only `name` and `description` matter, so this reads the small part of YAML that real
//! skills use for them: plain, quoted, folded (`>`) and literal (`|`) values, and plain
//! values continued on indented lines. Every other key is skipped, nested or not.

pub(crate) struct Parsed {
    pub name: String,
    pub description: String,
    /// Required system profile capability tags (`requires:`), empty when universal.
    pub requires: Vec<String>,
    /// Optional auto-approval policy hint (`approval_policy:`) used in `auto` mode.
    pub approval_policy: Option<String>,
    /// Everything after the front matter, without leading blank lines.
    pub body: String,
}

pub const NAME_RULE: &str =
    "a skill name is lowercase letters, digits and single hyphens, at most 64 characters (example: my-skill)";

/// The Agent Skills naming rule. The name is also a directory name and what the model types.
pub fn valid_name(name: &str) -> bool {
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
    let mut requires: Option<Vec<String>> = None;
    let mut approval_policy = None;
    let mut i = 0;
    while i < front.len() {
        let line = front[i];
        i += 1;
        // Indented lines here belong to a key we skipped; `#` starts a comment.
        if line.trim().is_empty() || line.starts_with([' ', '\t', '#']) {
            continue;
        }
        let Some((key, rest)) = line.split_once(':') else { continue };
        match key.trim() {
            "requires" => {
                let values = read_list(rest, &front, &mut i);
                if requires.is_none() {
                    requires = Some(values);
                }
                continue;
            }
            "name" | "description" | "approval_policy" => {}
            _ => continue,
        }
        let slot = match key.trim() {
            "name" => &mut name,
            "description" => &mut description,
            "approval_policy" => &mut approval_policy,
            _ => unreachable!(),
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

    let approval_policy = approval_policy.filter(|p| !p.is_empty());
    let requires = requires.unwrap_or_default();
    Ok(Parsed { name, description, requires, approval_policy, body: body.to_string() })
}

fn strip_inline_comment(value: &str) -> &str {
    let mut in_single = false;
    let mut in_double = false;
    let mut prev_space = true;
    let mut escaped = false;
    for (idx, c) in value.char_indices() {
        if in_double {
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == '"' {
                in_double = false;
            }
            prev_space = false;
            continue;
        }
        if in_single {
            if c == '\'' {
                in_single = false;
            }
            prev_space = false;
            continue;
        }
        match c {
            '\'' => {
                in_single = true;
                prev_space = false;
            }
            '"' => {
                in_double = true;
                prev_space = false;
            }
            '#' if prev_space => return value[..idx].trim_end(),
            c => prev_space = c.is_whitespace(),
        }
    }
    value
}

fn read_list(rest: &str, front: &[&str], i: &mut usize) -> Vec<String> {
    let first = strip_inline_comment(rest).trim();
    if let Some(inner) = first.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
        return inner
            .split(',')
            .map(|item| unquote(item.trim()).trim().to_string())
            .filter(|item| !item.is_empty())
            .collect();
    }
    if !first.is_empty() {
        let single = unquote(first).trim().to_string();
        return if single.is_empty() { Vec::new() } else { vec![single] };
    }
    let mut items = Vec::new();
    while let Some(next) = front.get(*i) {
        let trimmed = next.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            *i += 1;
            continue;
        }
        if !next.starts_with([' ', '\t']) {
            break;
        }
        if let Some(item) = trimmed.strip_prefix('-') {
            let val = unquote(strip_inline_comment(item).trim()).trim().to_string();
            if !val.is_empty() {
                items.push(val);
            }
            *i += 1;
        } else {
            break;
        }
    }
    items
}

/// The value that starts after `key:` on line `i - 1`, including any lines it continues on.
/// Returned on one line with single spaces, which is how it is shown in the index.
fn read_value(rest: &str, front: &[&str], i: &mut usize) -> String {
    let first = rest.trim();
    let is_block = first.starts_with(['>', '|']) && first[1..].chars().all(|c| matches!(c, '+' | '-' | '0'..='9'));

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
    if value.len() >= 2 {
        if let Some(inner) = value.strip_prefix('\'').and_then(|v| v.strip_suffix('\'')) {
            return inner.replace("''", "'");
        }
        if let Some(inner) = value.strip_prefix('"').and_then(|v| v.strip_suffix('"')) {
            return inner.replace("\\\"", "\"").replace("\\n", " ").replace("\\\\", "\\");
        }
    }
    // A plain value ends at a ` #` comment.
    match value.find(" #") {
        Some(at) => value[..at].trim_end().to_string(),
        None => value.to_string(),
    }
}

/// Replace the `name:` field inside the YAML front matter with `new_name`, keeping the rest
/// of the file untouched.
pub(crate) fn rewrite_name(text: &str, new_name: &str) -> Result<String, String> {
    if !valid_name(new_name) {
        return Err(format!("the name `{new_name}` is not valid: {NAME_RULE}"));
    }
    let (bom, body) = match text.strip_prefix('\u{feff}') {
        Some(rest) => ("\u{feff}", rest),
        None => ("", text),
    };
    let mut lines = body.split_inclusive('\n');
    let Some(first) = lines.next() else {
        return Err("the file is empty".into());
    };
    if first.trim_end() != "---" {
        return Err("the file must start with a `---` line".into());
    }
    let eol = if first.ends_with("\r\n") { "\r\n" } else { "\n" };

    let mut out = String::with_capacity(text.len() + new_name.len());
    out.push_str(bom);
    out.push_str(first);

    let mut in_front = true;
    let mut replaced = false;
    let mut skipping_continuation = false;
    let mut is_block = false;
    for line in lines {
        if !in_front {
            out.push_str(line);
            continue;
        }
        let trimmed_eol = line.trim_end_matches(['\n', '\r']);
        if trimmed_eol == "---" {
            in_front = false;
            out.push_str(line);
            continue;
        }
        if skipping_continuation {
            let continues = trimmed_eol.starts_with([' ', '\t']) || (is_block && trimmed_eol.trim().is_empty());
            if continues {
                continue;
            }
            skipping_continuation = false;
        }
        if !replaced
            && !trimmed_eol.trim().is_empty()
            && !trimmed_eol.starts_with([' ', '\t', '#'])
            && let Some((key, rest)) = trimmed_eol.split_once(':')
            && key.trim() == "name"
        {
            out.push_str(&format!("name: {new_name}{eol}"));
            let first_val = rest.trim();
            is_block = first_val.starts_with(['>', '|'])
                && first_val[1..].chars().all(|c| matches!(c, '+' | '-' | '0'..='9'));
            skipping_continuation = true;
            replaced = true;
            continue;
        }
        out.push_str(line);
    }
    if in_front {
        return Err("the front matter is not closed: add a `---` line after `description:`".into());
    }
    if !replaced {
        return Err("the front matter has no `name:`".into());
    }
    let check = parse(&out)?;
    if check.name != new_name {
        return Err(format!("could not update skill name to `{new_name}`"));
    }
    Ok(out)
}
