use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    System,
    User,
    Assistant,
    Tool,
}

/// One validated image attached to a user message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImagePart {
    pub mime: String,
    pub data_base64: String,
}

/// One validated audio clip attached to a user message (WAV base64 for OpenAI `input_audio`,
/// used directly by native-audio models like Fish Audio Realtime1-Mini Thinker).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudioPart {
    pub format: String,
    pub data_base64: String,
}

/// One chat message. History is append-only: a stored message is never edited, because
/// the model's prompt cache only helps while the prefix stays byte-identical.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Message {
    pub role: Role,
    pub content: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<ImagePart>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub audio: Vec<AudioPart>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_calls: Vec<ToolCall>,
    /// Set on `Role::Tool` messages: the call this is the result of.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
}

impl Message {
    pub fn system(content: impl Into<String>) -> Self {
        Self { role: Role::System, content: content.into(), images: vec![], audio: vec![], tool_calls: vec![], tool_call_id: None }
    }
    pub fn user(content: impl Into<String>) -> Self {
        Self { role: Role::User, content: content.into(), images: vec![], audio: vec![], tool_calls: vec![], tool_call_id: None }
    }
    pub fn user_with_images(content: impl Into<String>, images: Vec<ImagePart>) -> Self {
        Self { role: Role::User, content: content.into(), images, audio: vec![], tool_calls: vec![], tool_call_id: None }
    }
    pub fn user_with_audio(content: impl Into<String>, audio: Vec<AudioPart>) -> Self {
        Self { role: Role::User, content: content.into(), images: vec![], audio, tool_calls: vec![], tool_call_id: None }
    }
    pub fn user_with_media(content: impl Into<String>, images: Vec<ImagePart>, audio: Vec<AudioPart>) -> Self {
        Self { role: Role::User, content: content.into(), images, audio, tool_calls: vec![], tool_call_id: None }
    }
    pub fn assistant(content: impl Into<String>, tool_calls: Vec<ToolCall>) -> Self {
        Self { role: Role::Assistant, content: content.into(), images: vec![], audio: vec![], tool_calls, tool_call_id: None }
    }
    pub fn tool_result(call_id: impl Into<String>, content: impl Into<String>) -> Self {
        Self {
            role: Role::Tool,
            content: content.into(),
            images: vec![],
            audio: vec![],
            tool_calls: vec![],
            tool_call_id: Some(call_id.into()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    /// The arguments exactly as the model wrote them (a JSON object as text). Kept as text
    /// so replaying history sends the same bytes back.
    pub arguments: String,
}

/// A tool as shown to the model.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    /// JSON Schema of the arguments object.
    pub parameters: serde_json::Value,
}
