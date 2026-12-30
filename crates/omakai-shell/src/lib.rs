//! OS-neutral process execution, sandboxing (`bwrap` and Linux Landlock `WriteScope`),
//! universal shell risk classification, and the `shell` tool.
//!
//! Profile-specific root helpers (such as Arch/Omarchy `omakai-root`, `pacman`, and
//! `omarchy update`) plug into [`ShellTool`] via [`ShellRootHook`] so generic Linux runs
//! carry no distro-specific assumptions.

pub mod landlock;
pub mod policy;
pub mod run;
pub mod tool;
pub mod words;

pub use run::{Capture, CommandHook, Env, Finished, Outcome, cap_output, date_context, date_context_in};
pub use tool::{COMMAND_TIMEOUT, GENERIC_SHELL_DESCRIPTION, ShellRootHook, ShellTool, finish_root, no_root_here};
