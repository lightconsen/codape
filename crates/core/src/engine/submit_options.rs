//! What a caller can ask a submission for, and how it observes the turn.
//!
//! Split out of the engine monolith (§6.5).

use super::{Arc, HashMap, Message, TurnState};

// ─── SubmitOptions ──────────────────────────────────────────────────────────

/// Options for submitting a turn to the QueryEngine.
#[derive(Debug, Clone)]
pub struct SubmitOptions {
    /// Maximum number of turns to run (0 = unlimited).
    pub max_turns: u32,
    /// Maximum budget in USD for this submission (0 = use session default).
    pub max_budget_usd: f64,
    /// Token budget override (0 = use default thresholds).
    pub task_budget_tokens: u64,
    /// Optional JSON schema for structured output.
    pub json_schema: Option<serde_json::Value>,
    /// Custom system prompt to append.
    pub custom_system_prompt: Option<String>,
    /// System prompt to append for this turn only.
    pub append_system_prompt: Option<String>,
    /// User messages to replay (for session resume).
    pub replay_user_messages: Option<Vec<Message>>,
    /// Images the person attached to this turn (`--image`, a pasted
    /// screenshot, or an image `@path`), in order.
    ///
    /// They are stored as their own messages right after the user text and
    /// merged back into that message when the provider request is built.
    pub attached_images: Vec<crate::types::ImageBlock>,
    /// Include partial messages in output.
    pub include_partial_messages: bool,
    /// Whether to handle elicitation requests.
    pub handle_elicitation: bool,
    /// Recover orphaned permission requests from disk.
    pub orphaned_permission: bool,
    /// Restrict tool execution to the given tool names for this submission.
    pub allowed_tools_override: Option<Vec<String>>,
    /// Optional agent id for forked/background flows.
    pub agent_id: Option<String>,
    /// Provider-specific request hints.
    pub provider_hints: HashMap<String, String>,
}

impl Default for SubmitOptions {
    fn default() -> Self {
        Self {
            max_turns: 0,
            max_budget_usd: 0.0,
            task_budget_tokens: 0,
            json_schema: None,
            custom_system_prompt: None,
            append_system_prompt: None,
            replay_user_messages: None,
            attached_images: Vec::new(),
            include_partial_messages: false,
            handle_elicitation: true,
            orphaned_permission: false,
            allowed_tools_override: None,
            agent_id: None,
            provider_hints: HashMap::new(),
        }
    }
}

/// Callback invoked for every state transition a turn makes.
///
/// The engine's internal recorder is `#[cfg(test)]`; this observer is the
/// production-safe way for an embedder (or an integration test) to see the
/// sequence a real turn took.
pub type TransitionObserver = Arc<dyn Fn(TurnState, TurnState) + Send + Sync>;
