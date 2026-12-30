# omakai-skills

Skill discovery (`src/source.rs`), frontmatter, the `load_skill` tool and scaffolding for skills the user creates.

- A skill is `<dir>/<name>/SKILL.md`. Anything else in a skills directory is ignored, and a broken skill is skipped with a warning; one bad file must not hide the others.
- When a name appears in more than one directory the earliest directory wins, and the user's directory comes first. Keep that order: it is how a user replaces a bundled skill.
- The skill index (names and descriptions) is part of the cached prompt prefix, so it must come out in the same order every time, and a description is short because it is paid for on every request.
- Skills may declare `requires: [<capability>, ...]` in YAML frontmatter (inline `[omarchy]` or block `- omarchy`). `Skills::from_config_for_profile` / `with_dirs_for_profile` filter both `index()` and direct `load()` / `load_skill` against the active profile's capabilities (`["omarchy"]` on `Omarchy`, `[]` on `Generic`), and strip Omarchy/Hyprland/Arch-only sections from `quick-reference` when `"omarchy"` is absent while keeping `"omarchy"` byte-identical.
- `tests/bundled.rs` checks the skills shipped in `skills/` for both `Omarchy` (`EXPECTED`) and `Generic` (`EXPECTED_GENERIC`): each parses, has a description under 160 characters and a body under 6,000 bytes, says which tool to call, and names only `omarchy` commands that exist in the catalog fixture. Adding or removing a bundled skill means updating `EXPECTED` (and `EXPECTED_GENERIC` or `OMARCHY_GATED`) there.
- Do not loosen those limits to make a skill fit. Shorten the skill.
- A skill is the person's own instruction, like the config: bundled, hand-written and installed skills load as trusted text. The one exception is a skill a tool wrote with a body longer than its approval question showed. `write_user_as(.., shown_in_full = false)` puts `UNSEEN_MARK` (`.not-shown-in-full`) in the skill's directory, in the same atomic replacement as `SKILL.md`, and `SkillSource::untrusted` is true while that file is there (looked up on disk at each load), so `load_skill` taints the session. Writing the skill again through the tool sets or clears the mark by the new text; a hand edit keeps it, and the person removes it by deleting the file. Do not widen this to other skills: with `ask_after_untrusted` on, everyone with a custom skill would be asked about every later step.

Test: `cargo test -p omakai-skills`.

When discovery, the limits or the frontmatter change, update `docs/skills.md`. For writing the skills themselves, see `skills/AGENTS.md`.
