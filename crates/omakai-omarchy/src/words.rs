//! Shell-style word splitting without a shell: quotes and backslashes group words, and
//! nothing is ever expanded (`$HOME`, `*`, `;` and `|` stay literal text).

/// Split `text` into words. Fails on an unterminated quote so a half-written command
/// is never run with a surprising last argument.
pub fn split(text: &str) -> Result<Vec<String>, String> {
    let mut words = Vec::new();
    let mut current = String::new();
    let mut in_word = false;
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        match c {
            c if c.is_whitespace() => {
                if in_word {
                    words.push(std::mem::take(&mut current));
                    in_word = false;
                }
            }
            '\'' => {
                in_word = true;
                loop {
                    match chars.next() {
                        Some('\'') => break,
                        Some(c) => current.push(c),
                        None => return Err("unterminated single quote (')".into()),
                    }
                }
            }
            '"' => {
                in_word = true;
                loop {
                    match chars.next() {
                        Some('"') => break,
                        Some('\\') => match chars.next() {
                            Some(c @ ('"' | '\\' | '$' | '`')) => current.push(c),
                            Some(c) => {
                                current.push('\\');
                                current.push(c);
                            }
                            None => return Err("unterminated double quote (\")".into()),
                        },
                        Some(c) => current.push(c),
                        None => return Err("unterminated double quote (\")".into()),
                    }
                }
            }
            '\\' => {
                in_word = true;
                match chars.next() {
                    Some(c) => current.push(c),
                    None => return Err("trailing backslash".into()),
                }
            }
            c => {
                in_word = true;
                current.push(c);
            }
        }
    }
    if in_word {
        words.push(current);
    }
    Ok(words)
}

/// Quote one word for display so a summary line can be pasted into a terminal.
pub fn quote(word: &str) -> String {
    let plain = !word.is_empty()
        && word.chars().all(|c| c.is_ascii_alphanumeric() || "-_./:=,+@%".contains(c));
    if plain { word.to_string() } else { format!("'{}'", word.replace('\'', "'\\''")) }
}

pub fn join(words: &[String]) -> String {
    words.iter().map(|w| quote(w)).collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_plain_and_quoted_words() {
        assert_eq!(split("theme set nord").unwrap(), ["theme", "set", "nord"]);
        assert_eq!(split("  a   'b c'  \"d e\" f\\ g ").unwrap(), ["a", "b c", "d e", "f g"]);
        assert_eq!(split("x '' y").unwrap(), ["x", "", "y"]);
        assert_eq!(split(r#"say "a \"b\" $HOME""#).unwrap(), ["say", "a \"b\" $HOME"]);
    }

    #[test]
    fn nothing_is_expanded() {
        assert_eq!(split("a; rm -rf ~ | sh $(x) *").unwrap(), ["a;", "rm", "-rf", "~", "|", "sh", "$(x)", "*"]);
    }

    #[test]
    fn unterminated_quote_is_an_error() {
        assert!(split("theme set 'nord").is_err());
        assert!(split("theme set \"nord").is_err());
        assert!(split("x \\").is_err());
    }

    #[test]
    fn join_round_trips() {
        let words = vec!["a b".to_string(), "it's".to_string(), "plain".to_string(), String::new()];
        assert_eq!(split(&join(&words)).unwrap(), words);
    }
}
