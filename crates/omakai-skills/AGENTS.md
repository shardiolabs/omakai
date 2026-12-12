# omakai-skills

Skill discovery (`src/source.rs`), frontmatter, the `load_skill` tool and scaffolding for skills the user creates.

- A skill is `<dir>/<name>/SKILL.md`. Anything else in a skills directory is ignored, and a broken skill is skipped with a warning; one bad file must not hide the others.
- When a name appears in more than one directory the earliest directory wins, and the user's directory comes first. Keep that order: it is how a user replaces a bundled skill.
- The skill index (names and descriptions) is part of the cached prompt prefix, so it must come out in the same order every time, and a description is short because it is paid for on every request.
- `tests/bundled.rs` checks the skills shipped in `skills/`: each parses, has a description under 160 characters and a body under 6,000 bytes, says which tool to call, and names only `omarchy` commands that exist in the catalog fixture. Adding or removing a bundled skill means updating `EXPECTED` there.
- Do not loosen those limits to make a skill fit. Shorten the skill.
- Only a bundled skill is trusted text. `load_skill` marks the body of any other skill untrusted (`SkillSource::untrusted`, true for every origin but `Bundled`), as `skill__show` does: a tool can write a user skill, so an earlier session that had read a page may have worded it. A bundled skill must stay unmarked, or the default flow starts asking.

Test: `cargo test -p omakai-skills`.

When discovery, the limits or the frontmatter change, update `docs/skills.md`. For writing the skills themselves, see `skills/AGENTS.md`.
