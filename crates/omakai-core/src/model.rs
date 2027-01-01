use crate::message::{Message, ToolSpec};
use anyhow::Result;
use async_trait::async_trait;
use omakai_proto::{ActiveModel, RecipeInfo};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

#[derive(Debug, Clone, Default)]
pub struct ChatRequest {
    pub messages: Vec<Message>,
    /// Sent in the given order. Callers keep the order stable across turns.
    pub tools: Vec<ToolSpec>,
    pub max_tokens: Option<u32>,
    pub temperature: Option<f32>,
    /// How hard a reasoning model should think (`none`, `minimal`, `low`, ...). Sent only when set.
    pub reasoning_effort: Option<String>,
    /// Optional conversation/session identifier used to isolate fallback leg stickiness across chats.
    pub session_key: Option<String>,
    /// Background prompt-cache warm-up call: primes only the primary local leg without failover or breaker penalties.
    pub prime_only: bool,
}

/// Streamed while a chat call runs. The final message arrives as the call's return value.
#[derive(Debug, Clone, PartialEq)]
pub enum ModelEvent {
    TextDelta(String),
    ReasoningDelta(String),
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Usage {
    pub prompt_tokens: u32,
    /// Prompt tokens the server reused from its cache. 0 when the server does not report it.
    pub cached_tokens: u32,
    pub completion_tokens: u32,
    /// Milliseconds from sending the request to the first streamed token.
    pub ttft_ms: Option<u32>,
    pub total_ms: u32,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ChatOutcome {
    /// The assistant message, with any tool calls, ready to append to history.
    pub message: Message,
    pub usage: Usage,
    /// `stop`, `tool_calls`, `length`, ...
    pub finish_reason: String,
}

/// A chat endpoint bound to one model.
#[async_trait]
pub trait ModelClient: Send + Sync {
    /// Run one chat completion, streaming deltas into `events` (send errors are ignored:
    /// the receiver may be gone). Returns early with an error when `cancel` fires.
    async fn chat(
        &self,
        request: ChatRequest,
        events: mpsc::Sender<ModelEvent>,
        cancel: CancellationToken,
    ) -> Result<ChatOutcome>;

    /// Human-readable degradation notice (such as rejected endpoint API keys or active
    /// fallback serving), or `None` when nominal.
    fn health_notice(&self) -> Option<String> {
        None
    }

    /// True when this client has at least one fallback leg configured behind the primary
    /// endpoint, allowing background read-ahead primes on leg 0 to be bounded and preempted
    /// so a stalled primary cannot block failover.
    fn has_fallbacks(&self) -> bool {
        false
    }

    /// Pre-discover `/models` when configured with `model = "auto"` so the resolved model
    /// ID and context window are available before prompt construction begins.
    async fn warm_auto(&self) {}

    /// Dynamically resolved `(model_id, context_tokens)` when configured with
    /// `model = "auto"`, or `None` for fixed-model clients (or before discovery succeeds).
    fn resolved_model(&self) -> Option<(String, Option<u32>)> {
        None
    }

    /// Dynamically resolved `(model_id, context_tokens)` for `session_key` when configured
    /// with `model = "auto"`, isolating per-session model stickiness and context windows.
    fn resolved_model_for(&self, session_key: Option<&str>) -> Option<(String, Option<u32>)> {
        let _ = session_key;
        self.resolved_model()
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct SwitchProgress {
    /// `download`, `stop`, `start`, `check`, `rollback`.
    pub stage: String,
    pub message: String,
}

/// What a person read and agreed to before a switch to a recipe that did not ship with
/// Omakai. Each field is compared, whole, with what the switch is about to run; an empty
/// one agrees to nothing.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Agreement {
    /// The recipe's download command, exactly as shown.
    pub download: Option<String>,
    /// The digest of the custom engine the recipe registers with Keystone (its program and
    /// its manifest), as shown.
    pub engine: Option<String>,
}

/// Owns which model is running: recipes, switching, and the client for the active one.
#[async_trait]
pub trait ModelManager: Send + Sync {
    async fn list(&self) -> Result<Vec<RecipeInfo>>;
    /// The running model, if any. Cheap; called for every status request.
    async fn active(&self) -> Option<ActiveModel>;
    /// Client for the active model. Errors when no model is running.
    async fn client(&self) -> Result<std::sync::Arc<dyn ModelClient>>;
    /// Switch to `recipe`: download if needed, stop the current one, start, run a tool-call
    /// check, and go back to the previous recipe if the check fails.
    async fn use_recipe(&self, recipe: &str, progress: mpsc::Sender<SwitchProgress>) -> Result<ActiveModel>;
    /// [`ModelManager::use_recipe`] for a person who was shown what a recipe that did not
    /// ship with Omakai would run (its download command, its custom engine) and agreed to
    /// it. Only what `agreed` names may then run; without it nothing of the kind is run,
    /// and the switch says how to agree. A manager that runs nothing of the kind need not
    /// override this.
    async fn use_recipe_allowing(&self, recipe: &str, _agreed: &Agreement, progress: mpsc::Sender<SwitchProgress>) -> Result<ActiveModel> {
        self.use_recipe(recipe, progress).await
    }
    async fn stop(&self) -> Result<()>;
    /// Register a recipe from a directory, file or git URL.
    async fn add(&self, source: &str) -> Result<()>;
    /// Remember a named OpenAI-compatible endpoint so it can be listed and switched to.
    async fn add_endpoint(&self, _endpoint: crate::config::EndpointEntry) -> Result<()> {
        anyhow::bail!("This model manager does not keep endpoints.")
    }
    /// Forget an endpoint added with [`ModelManager::add_endpoint`].
    async fn remove_endpoint(&self, _name: &str) -> Result<()> {
        anyhow::bail!("This model manager does not keep endpoints.")
    }
    /// Human-readable degradation notice from the active model client (such as rejected
    /// credentials or active fallback serving), or `None` when nominal.
    fn health_notice(&self) -> Option<String> {
        None
    }
}
