//! `omakai skill new <name>`: a starting point for a user's own skill.

use crate::frontmatter::{NAME_RULE, valid_name};
use anyhow::{Context, Result, bail};
use omakai_core::paths;
use std::io::Write;
use std::path::PathBuf;

/// Create `config_dir()/skills/<name>/SKILL.md` from a commented template and return its
/// path. An existing skill is never overwritten.
pub fn scaffold(name: &str) -> Result<PathBuf> {
    if !valid_name(name) {
        bail!("'{name}' cannot be a skill name: {NAME_RULE}.");
    }
    let dir = paths::config_dir().join("skills").join(name);
    let path = dir.join("SKILL.md");
    if path.exists() {
        bail!("The skill '{name}' already exists at {}. Edit that file, or choose another name.", path.display());
    }
    std::fs::create_dir_all(&dir)
        .with_context(|| format!("Could not create {}. Check that you can write to it.", dir.display()))?;

    // create_new: if the file appeared since the check above, fail instead of replacing it.
    let mut file = match std::fs::OpenOptions::new().write(true).create_new(true).open(&path) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            bail!("The skill '{name}' already exists at {}. Edit that file, or choose another name.", path.display())
        }
        Err(e) => return Err(e).with_context(|| format!("Could not create {}.", path.display())),
    };
    file.write_all(template(name).as_bytes()).with_context(|| format!("Could not write {}.", path.display()))?;
    Ok(path)
}

fn template(name: &str) -> String {
    let title = name
        .split('-')
        .map(|word| {
            let mut chars = word.chars();
            chars.next().map(|first| first.to_uppercase().chain(chars).collect::<String>()).unwrap_or_default()
        })
        .collect::<Vec<_>>()
        .join(" ");

    format!(
        r#"---
name: {name}
description: TODO one sentence saying what this skill does and when to use it.
---

<!--
How to write this skill. Delete this comment when you are done.

- The description above is the only part the model sees until it loads the skill.
  Say WHEN to use it, with the words a person would use. Keep it under 160 characters.
- The model is small. Write short, imperative steps. One job per skill. Under 1,200 words.
- Give exact commands, one per line, as `tool: argument`. The tools are:
    omarchy: theme set nord          (an Omarchy command, without the word "omarchy")
    hyprctl: -j clients              (Hyprland)
    shell: ls ~/Downloads            (anything else; the user approves each one)
- Say what to check first, what to run, and what to tell the user.
- After editing, have the daemon read the file again: omakai skill reload
-->

# {title}

## When to use

TODO: the requests this skill covers.

## Steps

1. TODO: look before changing anything.

```
omarchy: help TODO
```

2. TODO: the command that does the job.

## Rules

- TODO: what never to do, and what to tell the user.
"#
    )
}
