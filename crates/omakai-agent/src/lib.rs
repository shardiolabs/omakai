//! The Omakai agent: session store, prompt assembly and the agent loop.
//!
//! The property everything here protects is prompt-cache stability. The local model
//! reuses its cache only while the request prefix is byte-identical, so:
//!
//! - a session's system prompt and tool specs are fixed when it starts and stored with it;
//! - history is append-only, and a request is always the previous request plus new messages;
//! - volatile context (date, active window) goes inside the new user message, never earlier;
//! - MCP tools are deferred behind `find_tools` / `call_tool`, so the six tool specs never move.

mod agent;
mod meta;
mod prompt;
mod recall;
mod store;

pub use agent::{Agent, AgentDeps, HintsFn, SpaceUntrustedFn, Steer};
pub use prompt::{
    GENERIC_INSTRUCTIONS, INSTRUCTIONS, meta_tool_specs, meta_tool_specs_for, system_prompt,
    system_prompt_for, system_prompt_with, system_prompt_with_for,
};
pub use recall::SessionRecallProvider;
pub use store::{
    DEFAULT_AUDIT_LIMIT, DEFAULT_AUDIT_RETENTION, MAX_AUDIT_LIMIT, NewAuditEntry, Origin, SUBAGENT_ORIGIN_PREFIX,
    SessionRecord, Store,
};
