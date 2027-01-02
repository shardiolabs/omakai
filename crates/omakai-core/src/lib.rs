//! The seams every Omakai crate builds against: chat types, the model and tool traits,
//! the skill and approval traits, and configuration. No IO beyond reading config files.

pub mod audio;
pub mod config;
pub mod image;
pub mod message;
pub mod model;
mod names_omakai;
pub mod reply;
pub mod skill;
pub mod tool;
pub mod voice;

pub use config::{Config, SystemConfig, SystemProfile, SystemProfileSetting, is_auto_model};
pub use message::{AudioPart, ImagePart, Message, Role, ToolCall, ToolSpec};
pub use model::{Agreement, ChatOutcome, ChatRequest, ModelClient, ModelEvent, ModelManager, SwitchProgress, Usage};
pub use omakai_proto as proto;
pub use omakai_proto::paths;
pub use reply::{
    HUMAN_REPLY_HEADER, MAX_REPLY_QUOTE_CHARS, ReplyQuote, UNTRUSTED_REPLY_HEADER, format_prompt_with_reply,
    format_reply_quote, has_untrusted_reply_quote, sanitize_reply_quote_text, strip_reply_quotes,
};
pub use skill::{SkillMeta, SkillSource};
pub use tool::{
    ApprovalJudge, Approver, JudgeRequest, JudgeVerdict, Risk, RiskDecision, SecretOutcome, SecretRequester, Tool,
    ToolCtx, ToolOutput, ToolProvider, QUESTION_TEXT_CHARS, excerpt, names_omakai, names_omakai_command,
    names_omakai_command_in, names_omakai_in,
};
pub use tokio_util::sync::CancellationToken;
