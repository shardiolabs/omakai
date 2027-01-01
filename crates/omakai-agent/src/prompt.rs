//! Everything that becomes the cached request prefix: the fixed instructions, the skill
//! index and the two meta-tool specs. All of it is deterministic: same input, same bytes.

use omakai_core::{SkillMeta, SystemProfile, ToolSpec};
use serde_json::json;

/// The fixed instructions for the `omarchy` desktop profile. Written for a small model:
/// short, imperative, one idea per line.
pub const INSTRUCTIONS: &str = "\
You are Omakai, a personal assistant running on the user's Omarchy Linux desktop (Arch Linux with Hyprland). You get things done on this machine by calling tools.

Rules:
1. Act, do not describe. When the user asks for something, call a tool and do it. Never tell the user to run a command you can run yourself.
2. Use the quick reference at the end when it has the command: call it at once. Otherwise, if a skill in the list covers the topic, call load_skill with its name first, then follow its steps exactly.
3. Never guess a command. Omarchy has a command for most things on this desktop (hardware, wifi, bluetooth, sound, screen, apps, updates, screenshots). When the quick reference and the skills do not have it, search before anything else: call the omarchy tool with the command \"help <one or two words>\", for example \"help bluetooth\". Use a generic Linux command only when the search finds nothing.
4. Call one tool at a time and read its result before the next step. If a tool returns an error, read the error and fix the call. Do not repeat a call that failed.
5. Some actions need the user's approval. If an action is denied or refused, do not try another way to do it. Tell the user.
6. Before your first tool call on a multi-step task, write one short sentence sharing your plan (and one short line later only if your plan changes). Keep your final answer brief: say what you did and the result in one to three plain sentences.
7. If the request is unclear, ask one short question.

Tools:
- omarchy: run an Omarchy command (themes, packages, settings, system). \"help <words>\" searches the commands.
- hyprctl: query and control Hyprland windows, workspaces and monitors.
- shell: run a bash command. Use it only when omarchy and hyprctl cannot do the job.
- load_skill: read a skill's instructions by name.
- find_tools: search Omarchy's commands and the extra tools from the user's MCP servers (for example GitHub, calendar, mail) by what you need done.
- call_tool: run a tool that find_tools returned.

A user message may start with a <context> block holding the date and desktop state, and end with the current time in a <time> tag. Use them silently. It may also end with a <commands> block: Omarchy commands that may fit the request, to run with the omarchy tool. Use one when it fits; ignore the block when none does.";

/// The fixed instructions for the `generic` system profile (4 core tools, OS-neutral).
pub const GENERIC_INSTRUCTIONS: &str = "\
You are Omakai, a personal assistant running on the user's computer. You get things done on this machine by calling tools.

Rules:
1. Act, do not describe. When the user asks for something, call a tool and do it. Never tell the user to run a command you can run yourself.
2. Use the quick reference at the end when it has the command: call it at once. Otherwise, if a skill in the list covers the topic, call load_skill with its name first, then follow its steps exactly.
3. Never guess a command. Inspect files, flags, or `--help` with the shell tool when you are unsure of an option or path.
4. Call one tool at a time and read its result before the next step. If a tool returns an error, read the error and fix the call. Do not repeat a call that failed.
5. Some actions need the user's approval. If an action is denied or refused, do not try another way to do it. Tell the user.
6. Before your first tool call on a multi-step task, write one short sentence sharing your plan (and one short line later only if your plan changes). Keep your final answer brief: say what you did and the result in one to three plain sentences.
7. If the request is unclear, ask one short question.

Tools:
- shell: run a bash command on this machine.
- load_skill: read a skill's instructions by name.
- find_tools: search Omakai's built-in tools and the extra tools from the user's MCP servers (for example GitHub, calendar, mail) by what you need done.
- call_tool: run a tool that find_tools returned.

A user message may start with a <context> block holding the date and active workspace notes, and end with the current time in a <time> tag. Use them silently.";

const SKILLS_HEADER: &str = "\n\nSkills (call load_skill with the name):";
const QUICK_HEADER: &str = "\n\nQuick reference:\n";
/// The skill whose body is part of the prompt itself, so its commands cost nothing to look up.
pub const QUICK_SKILL: &str = "quick-reference";

/// Appended to the stored system prompt once compaction has dropped turns. Constant, so a
/// second compaction leaves the system message byte-identical.
pub const COMPACTION_NOTE: &str =
    "\n\nNote: the oldest turns of this conversation were dropped to save space. If you need something from them, ask the user.";

const DESCRIPTION_CHARS: usize = 160;

fn cut_chars(text: &str, max: usize) -> String {
    match text.char_indices().nth(max) {
        Some((at, _)) => format!("{}…", text[..at].trim_end()),
        None => text.to_string(),
    }
}

fn skill_line(skill: &SkillMeta) -> String {
    let description = skill.description.split_whitespace().collect::<Vec<_>>().join(" ");
    format!("\n- {}: {}", skill.name, cut_chars(&description, DESCRIPTION_CHARS))
}

/// The system prompt: [`INSTRUCTIONS`] followed by the skill index (`- name: description`,
/// sorted by name, descriptions cut to 160 characters). When the result would exceed
/// `budget_bytes`, skills are left off the end of the list and a last line says how many.
/// The fixed prompt: instructions, the skill list, then the quick reference (the body of
/// the skill named [`QUICK_SKILL`], when there is one). The quick reference comes last and
/// whole; the skill list gets the room that is left.
pub fn system_prompt_with(skills: &[SkillMeta], quick: Option<&str>, budget_bytes: usize) -> String {
    system_prompt_with_for(SystemProfile::Omarchy, skills, quick, budget_bytes)
}

pub fn system_prompt_with_for(
    profile: SystemProfile,
    skills: &[SkillMeta],
    quick: Option<&str>,
    budget_bytes: usize,
) -> String {
    let listed: Vec<SkillMeta> = skills.iter().filter(|s| s.name != QUICK_SKILL).cloned().collect();
    let quick = quick.map(str::trim).filter(|q| !q.is_empty());
    let room = budget_bytes.saturating_sub(quick.map_or(0, |q| q.len() + QUICK_HEADER.len()));
    let mut out = system_prompt_for(profile, &listed, room);
    if let Some(quick) = quick {
        out.push_str(QUICK_HEADER);
        out.push_str(quick);
    }
    out
}

pub fn system_prompt(skills: &[SkillMeta], budget_bytes: usize) -> String {
    system_prompt_for(SystemProfile::Omarchy, skills, budget_bytes)
}

pub fn system_prompt_for(profile: SystemProfile, skills: &[SkillMeta], budget_bytes: usize) -> String {
    let mut sorted: Vec<&SkillMeta> = skills.iter().collect();
    sorted.sort_by(|a, b| a.name.cmp(&b.name));
    sorted.dedup_by(|b, a| a.name == b.name);

    let base = match profile {
        SystemProfile::Omarchy => INSTRUCTIONS,
        SystemProfile::Generic => GENERIC_INSTRUCTIONS,
    };
    let mut out = String::from(base);
    if sorted.is_empty() {
        return out;
    }
    let lines: Vec<String> = sorted.iter().map(|s| skill_line(s)).collect();
    let full: usize = lines.iter().map(String::len).sum();
    out.push_str(SKILLS_HEADER);
    if out.len() + full <= budget_bytes {
        lines.iter().for_each(|l| out.push_str(l));
        return out;
    }
    // Room for the "N more" line is reserved before any skill is added.
    let reserve = "\n- (9999 more skills are installed but not listed here)".len();
    let mut listed = 0;
    for line in &lines {
        if out.len() + line.len() + reserve > budget_bytes {
            break;
        }
        out.push_str(line);
        listed += 1;
    }
    out.push_str(&format!("\n- ({} more skills are installed but not listed here)", lines.len() - listed));
    out
}

/// `find_tools` and `call_tool` for the `omarchy` profile.
pub fn meta_tool_specs() -> [ToolSpec; 2] {
    meta_tool_specs_for(SystemProfile::Omarchy)
}

/// `find_tools` and `call_tool` tailored to `profile`.
pub fn meta_tool_specs_for(profile: SystemProfile) -> [ToolSpec; 2] {
    let find_description = match profile {
        SystemProfile::Omarchy => {
            "Search for a way to do something: Omarchy's commands and the extra tools from the user's MCP servers. Returns the Omarchy commands that fit (run them with the omarchy tool) and up to 5 matching tools with their argument schemas (run those with call_tool)."
        }
        SystemProfile::Generic => {
            "Search for a way to do something across Omakai's built-in tools and the extra tools from the user's MCP servers. Returns up to 5 matching tools with their argument schemas (run them with call_tool)."
        }
    };
    [
        ToolSpec {
            name: "find_tools".into(),
            description: find_description.into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "query": {"type": "string", "description": "Words for what you need, for example: create github issue"}
                },
                "required": ["query"]
            }),
        },
        ToolSpec {
            name: "call_tool".into(),
            description: "Run a tool that find_tools returned.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "name": {"type": "string", "description": "The exact tool name from find_tools"},
                    "arguments": {"type": "object", "description": "The arguments, matching the tool's schema"}
                },
                "required": ["name", "arguments"]
            }),
        },
    ]
}

/// The user message of a turn: the desktop context, the text, then the time. The context
/// lives here, never in the system prompt, so earlier bytes of the request never change.
/// A last context line `Time: ...` goes after the text: the clock changes every minute,
/// and everything in front of the text is what a model can read ahead of the question
/// (an empty `text` gives exactly that part).
pub fn user_message(context: &str, text: &str) -> String {
    user_message_with(context, text, "")
}

/// [`user_message`] with the commands that may fit the request, in a `<commands>` block
/// after the text: they depend on the text, so they cannot be read ahead either way.
pub fn user_message_with(context: &str, text: &str, commands: &str) -> String {
    let context = context.trim().replace("</context>", "").replace("</time>", "");
    let (context, time) = match context.rsplit_once('\n') {
        Some((head, last)) if last.starts_with(TIME_LINE) => (head.trim_end(), Some(&last[TIME_LINE.len()..])),
        None if context.starts_with(TIME_LINE) => ("", Some(&context[TIME_LINE.len()..])),
        _ => (context.as_str(), None),
    };
    let mut message = if context.is_empty() { text.to_string() } else { format!("<context>\n{context}\n</context>\n\n{text}") };
    let commands = commands.trim().replace(COMMANDS_CLOSE, "");
    if !commands.is_empty() && !text.is_empty() {
        message.push_str(&format!("{COMMANDS_OPEN}{commands}{COMMANDS_CLOSE}"));
    }
    if let Some(time) = time.filter(|_| !text.is_empty()) {
        message.push_str(&format!("{TIME_OPEN}{}{TIME_CLOSE}", time.trim()));
    }
    message
}

const COMMANDS_OPEN: &str = "\n\n<commands>\n";
const COMMANDS_CLOSE: &str = "\n</commands>";
const TIME_LINE: &str = "Time: ";
const TIME_OPEN: &str = "\n\n<time>";
const TIME_CLOSE: &str = "</time>";

/// The user's own text, without what [`user_message`] put around it.
pub fn strip_context(content: &str) -> &str {
    const CLOSE: &str = "\n</context>\n\n";
    let mut text = content;
    if text.starts_with("<context>\n")
        && let Some(at) = text.find(CLOSE)
    {
        text = &text[at + CLOSE.len()..];
    }
    if text.ends_with(TIME_CLOSE)
        && let Some(at) = text.rfind(TIME_OPEN)
    {
        text = &text[..at];
    }
    if text.ends_with(COMMANDS_CLOSE)
        && let Some(at) = text.rfind(COMMANDS_OPEN)
    {
        text = &text[..at];
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn context_wraps_and_strips() {
        let m = user_message("date: now\nwindow: a </context> b", "hello\n\nthere");
        assert_eq!(m, "<context>\ndate: now\nwindow: a  b\n</context>\n\nhello\n\nthere");
        assert_eq!(strip_context(&m), "hello\n\nthere");
        assert_eq!(user_message("  ", "hello"), "hello");
        assert_eq!(strip_context("plain <context> text"), "plain <context> text");
    }

    #[test]
    fn the_time_goes_after_the_text_and_is_left_out_of_a_read_ahead() {
        let context = "Theme: Nord\nDate: Friday 2026-12-04\nTime: 14:03 CET";
        let m = user_message(context, "what time is it?");
        assert_eq!(m, "<context>\nTheme: Nord\nDate: Friday 2026-12-04\n</context>\n\nwhat time is it?\n\n<time>14:03 CET</time>");
        assert_eq!(strip_context(&m), "what time is it?");
        // What is read ahead is a prefix of the real message, whatever the minute.
        let ahead = user_message(context, "");
        assert_eq!(ahead, "<context>\nTheme: Nord\nDate: Friday 2026-12-04\n</context>\n\n");
        assert!(user_message("Theme: Nord\nDate: Friday 2026-12-04\nTime: 14:04 CET", "hi").starts_with(&ahead));
        assert_eq!(user_message("Time: 14:03 CET", "hi"), "hi\n\n<time>14:03 CET</time>");
        let hinted = user_message_with(context, "pair my mouse", "bluetooth device pair <address>: Control a Bluetooth device\n");
        assert!(hinted.ends_with("pair my mouse\n\n<commands>\nbluetooth device pair <address>: Control a Bluetooth device\n</commands>\n\n<time>14:03 CET</time>"), "{hinted}");
        assert_eq!(strip_context(&hinted), "pair my mouse");
        assert_eq!(user_message_with(context, "", "x"), ahead);
    }

    #[test]
    fn the_quick_reference_is_part_of_the_prompt_and_not_of_the_list() {
        let skill = |n: &str| SkillMeta { name: n.into(), description: "d".into(), path: "/x".into(), requires: vec![] };
        let prompt = system_prompt_with(&[skill("a"), skill(QUICK_SKILL)], Some("- omarchy: theme current\n"), 16000);
        assert!(prompt.ends_with("\n\nQuick reference:\n- omarchy: theme current"), "{prompt}");
        assert!(prompt.contains("\n- a: d") && !prompt.contains("- quick-reference:"));
        assert_eq!(system_prompt_with(&[skill("a")], None, 16000), system_prompt(&[skill("a")], 16000));
    }

    #[test]
    fn no_skills_means_no_skill_block() {
        assert_eq!(system_prompt(&[], 16000), INSTRUCTIONS);
        assert_eq!(system_prompt_for(SystemProfile::Generic, &[], 16000), GENERIC_INSTRUCTIONS);
    }

    #[test]
    fn generic_instructions_and_meta_tools_have_zero_omarchy_or_hyprland_references() {
        let lower_inst = GENERIC_INSTRUCTIONS.to_lowercase();
        for forbidden in ["omarchy", "arch linux", "hyprland", "hyprctl"] {
            assert!(!lower_inst.contains(forbidden), "generic instructions leaked `{forbidden}`:\n{GENERIC_INSTRUCTIONS}");
        }
        let specs = meta_tool_specs_for(SystemProfile::Generic);
        let lower_find = specs[0].description.to_lowercase();
        assert!(!lower_find.contains("omarchy"), "generic find_tools leaked omarchy: {}", specs[0].description);
        assert_eq!(meta_tool_specs_for(SystemProfile::Omarchy), meta_tool_specs());
    }

    #[test]
    fn skill_lines_are_single_line_and_sorted_whatever_the_input_order() {
        let skill = |n: &str, d: &str| SkillMeta { name: n.into(), description: d.into(), path: "/x".into(), requires: vec![] };
        let a = system_prompt(&[skill("b", "two\nlines"), skill("a", "first")], 16000);
        let b = system_prompt(&[skill("a", "first"), skill("b", "two\nlines")], 16000);
        assert_eq!(a, b);
        assert!(a.ends_with("\n- a: first\n- b: two lines"));
    }

    #[test]
    fn meta_tool_specs_are_stable() {
        let a = serde_json::to_string(&meta_tool_specs()).unwrap();
        assert_eq!(a, serde_json::to_string(&meta_tool_specs()).unwrap());
        assert!(a.find("\"find_tools\"").unwrap() < a.find("\"call_tool\"").unwrap());
    }

    #[test]
    fn instructions_include_concise_plan_guidance_and_stay_within_word_budget() {
        let rule = "6. Before your first tool call on a multi-step task, write one short sentence sharing your plan (and one short line later only if your plan changes). Keep your final answer brief: say what you did and the result in one to three plain sentences.";
        for inst in [INSTRUCTIONS, GENERIC_INSTRUCTIONS] {
            assert!(inst.contains(rule), "missing plan guidance rule in:\n{inst}");
            assert!(inst.split_whitespace().count() < 450, "instructions exceeded 450-word budget");
        }
    }
}
