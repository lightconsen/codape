//! TurnState state machine — lifecycle states, terminal reasons, and transitions.
//!
//! The turn state machine drives a single conversation turn through:
//! 1. Context building (system prompts, memory, MCP, tools)
//! 2. API request (streaming or non-streaming)
//! 3. Tool execution (with permission checks)
//! 4. Continuation evaluation (should we keep going?)
//! 5. Compact/recovery if needed
//! 6. Finalize and emit events

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::mpsc;
use tokio::time::Instant;

use crate::api_client::{
    ApiClient, ApiError, ApiResponse, MeteredClient, ReasoningEffort, RequestContext, StreamEvent,
};
use crate::budget::TokenBudget;
mod accounting;
mod compaction;
mod context;
mod request;
mod turn_loop;

pub use turn_loop::MAX_PROVIDER_RESUMES;
use turn_loop::{
    LoopStep, MAX_UNAVAILABLE_RETRIES, next_loop_step, produced_output, track_provider_resumes,
    unavailable_retry_delay,
};
pub use turn_loop::{StopDisposition, classify_stop_reason};

use crate::compact::{self, CompactResult, CompactStrategy};
use crate::confirmation_bus::{ConfirmationBus, ConfirmationRequest, ConfirmationResponse};
use crate::cost::{CostTracker, SharedCostTracker};
use crate::elicitation::{ElicitationHandler, ElicitationResult, ReplElicitationHandler};
use crate::hook_events;
use crate::hook_executor::{HookExecutor, HookFireResult, NoOpHookExecutor};
use crate::limits::TimeBudgetClock;
use crate::loop_detector::{LoopDetection, LoopDetector};
use crate::permission_engine::{PermissionEngine, PermissionResponse};
use crate::permissions::{PermissionChecker, PermissionMode, PermissionResult};
use crate::prompt::{AssembledContext, CompactConfig, PromptCompiler, PromptContext};
use crate::state::SessionState;
use crate::tool_executor::{NoOpToolExecutor, PROVIDER_RUN_TOOLS, ToolExecutor, ToolInfo};
use crate::tool_scheduler;
use crate::types::{
    CompactionEvent, ContextWindowResolver, EngineEvent, LearnedTokenRatio, Message, ModelId,
    ThinkingBlock, TokenRatioStore, ToolCall, ToolResult, UsageSummary,
};
use std::path::{Path, PathBuf};

// ─── Structured Output Validation ───────────────────────────────────────────

/// Result of validating output against a JSON schema.
#[derive(Debug, Clone)]
pub enum ValidationResult {
    /// Output is valid according to the schema.
    Valid(serde_json::Value),
    /// Output is invalid — contains the error and retry count.
    Invalid {
        /// Validation error message.
        error: String,
        /// How many times this output has been retried.
        retries: u32,
    },
}

/// Validates structured output against a JSON schema.
///
/// Supports: type checking, required fields, enum constraints,
/// and nested object validation.
#[derive(Debug, Clone)]
pub struct StructuredOutputValidator {
    schema: serde_json::Value,
    max_retries: u32,
}

impl StructuredOutputValidator {
    /// Create a new validator with the given schema.
    #[must_use]
    pub const fn new(schema: serde_json::Value) -> Self {
        Self {
            schema,
            max_retries: 3,
        }
    }

    /// Set the maximum number of retries for invalid output.
    #[must_use]
    pub const fn with_max_retries(mut self, max: u32) -> Self {
        self.max_retries = max;
        self
    }

    /// Validate output against the schema.
    #[must_use]
    pub fn validate(&self, output: &str, retries: u32) -> ValidationResult {
        if retries >= self.max_retries {
            return ValidationResult::Invalid {
                error: format!("max retries ({}) exceeded", self.max_retries),
                retries,
            };
        }

        let value: serde_json::Value = match serde_json::from_str(output) {
            Ok(v) => v,
            Err(e) => {
                return ValidationResult::Invalid {
                    error: format!("invalid JSON: {e}"),
                    retries,
                };
            }
        };

        match Self::validate_value(&value, &self.schema) {
            Ok(()) => ValidationResult::Valid(value),
            Err(error) => ValidationResult::Invalid { error, retries },
        }
    }

    /// Recursively validate a JSON value against a schema.
    fn validate_value(value: &serde_json::Value, schema: &serde_json::Value) -> Result<(), String> {
        let Some(schema_obj) = schema.as_object() else {
            return Ok(());
        };

        // Type check
        if let Some(expected_type) = schema_obj.get("type")
            && let Some(type_str) = expected_type.as_str()
        {
            Self::check_type(value, type_str)?;
        }

        // Enum check
        if let Some(enum_values) = schema_obj.get("enum")
            && let Some(arr) = enum_values.as_array()
            && !arr.contains(value)
        {
            return Err(format!("value not in enum: {value}"));
        }

        // Object required fields
        if let Some(properties) = schema_obj.get("properties")
            && let Some(props) = properties.as_object()
            && let Some(obj) = value.as_object()
        {
            for (key, prop_schema) in props {
                if let Some(val) = obj.get(key) {
                    Self::validate_value(val, prop_schema)?;
                }
            }
        }

        // Required fields check
        if let Some(required) = schema_obj.get("required")
            && let Some(arr) = required.as_array()
            && let Some(obj) = value.as_object()
        {
            for field in arr {
                if let Some(field_str) = field.as_str()
                    && !obj.contains_key(field_str)
                {
                    return Err(format!("missing required field: {field_str}"));
                }
            }
        }

        Ok(())
    }

    /// Check if a value matches the expected JSON type.
    fn check_type(value: &serde_json::Value, expected: &str) -> Result<(), String> {
        let actual = match value {
            serde_json::Value::Null => "null",
            serde_json::Value::Bool(_) => "boolean",
            serde_json::Value::Number(_) => "number",
            serde_json::Value::String(_) => "string",
            serde_json::Value::Array(_) => "array",
            serde_json::Value::Object(_) => "object",
        };
        if actual != expected {
            return Err(format!("expected type '{expected}', got '{actual}'"));
        }
        Ok(())
    }

    /// Generate a retry instruction message for the model.
    #[must_use]
    pub fn retry_instruction(&self, error: &str) -> String {
        format!(
            "Your previous response did not match the required JSON schema. Error: {error}. Please respond with ONLY valid JSON matching the schema."
        )
    }
}

// ─── Streaming Tool Call Assembler ──────────────────────────────────────────

/// Accumulates streaming tool call deltas into complete tool calls.
///
/// During streaming, tool calls arrive incrementally:
/// 1. `ToolCallBlockStart` gives id + name
/// 2. `ToolCallInputDelta` gives JSON fragments
/// 3. `ToolCallBlockEnd` gives complete JSON (or assembler builds it)
#[derive(Debug, Clone)]
pub struct StreamingToolCallAssembler {
    /// Accumulating tool call buffers: id -> (name, input_json_builder).
    pending: HashMap<String, (String, String)>,
    /// Completed tool calls.
    completed: Vec<ToolCall>,
    /// Ids already completed (success or malformed-completion) — duplicate
    /// `ToolCallBlockEnd`s for the same id (OpenAI Responses emits the final
    /// item twice in some paths) are ignored instead of re-completed.
    completed_ids: HashSet<String>,
    /// Number of tool calls whose accumulated JSON failed to parse.
    malformed_count: usize,
    /// Ids of tool calls whose accumulated JSON failed to parse.
    malformed_ids: Vec<String>,
    /// Text content accumulated alongside tool calls.
    text_content: String,
    /// Thinking text accumulated from an extended-thinking block.
    thinking: String,
    /// Signature accumulated for the thinking block.
    thinking_signature: String,
    /// Whether a thinking block was seen at all, even if empty.
    has_thinking: bool,
    /// Whether any tool calls have been seen.
    has_tool_calls: bool,
}

impl StreamingToolCallAssembler {
    /// Create a new assembler.
    #[must_use]
    pub fn new() -> Self {
        Self {
            pending: HashMap::new(),
            completed: Vec::new(),
            text_content: String::new(),
            thinking: String::new(),
            thinking_signature: String::new(),
            has_thinking: false,
            has_tool_calls: false,
            completed_ids: HashSet::new(),
            malformed_count: 0,
            malformed_ids: Vec::new(),
        }
    }

    /// Process a stream event and return any completed tool calls.
    ///
    /// Returns `Vec<ToolCall>` when a tool call is fully assembled.
    /// Also returns `true` if the stream has ended (no more events expected).
    pub fn process_event(&mut self, event: StreamEvent) -> Vec<ToolCall> {
        match event {
            StreamEvent::TextDelta(text) => {
                self.text_content.push_str(&text);
                Vec::new()
            }
            StreamEvent::ThinkingDelta(text) => {
                self.has_thinking = true;
                self.thinking.push_str(&text);
                Vec::new()
            }
            StreamEvent::SignatureDelta(signature) => {
                self.has_thinking = true;
                self.thinking_signature.push_str(&signature);
                Vec::new()
            }
            StreamEvent::ToolCallBlockStart { id, name } => {
                self.has_tool_calls = true;
                self.pending.insert(id, (name, String::new()));
                Vec::new()
            }
            StreamEvent::ToolCallInputDelta { id, delta } => {
                if let Some((_, builder)) = self.pending.get_mut(&id) {
                    builder.push_str(&delta);
                }
                Vec::new()
            }
            StreamEvent::ToolCallBlockEnd { id, input } => {
                let Some((name, builder)) = self.pending.remove(&id) else {
                    if self.completed_ids.contains(&id) {
                        // Duplicate BlockEnd for an already-completed call
                        // (OpenAI Responses emits it twice).
                        return Vec::new();
                    }
                    tracing::warn!("tool call block end for unseen id {id} — ignored");
                    return Vec::new();
                };
                let input = if input.is_null() {
                    match serde_json::from_str(&builder) {
                        Ok(v) => v,
                        Err(e) => {
                            // Complete with empty input instead of dropping:
                            // a dropped call leaves a persisted tool_use
                            // without a tool_result, breaking the next
                            // request's message contract. An empty input
                            // flows through the normal pipeline and fails
                            // cleanly (missing required args -> error
                            // ToolResult back to the model).
                            tracing::warn!(
                                "tool call {id} ({name}) has malformed JSON input: {e}\naccumulated: {builder}"
                            );
                            self.malformed_count += 1;
                            self.malformed_ids.push(id.clone());
                            serde_json::Value::Object(serde_json::Map::default())
                        }
                    }
                } else {
                    input
                };
                self.completed_ids.insert(id.clone());
                let call = ToolCall { id, name, input };
                self.completed.push(call.clone());
                vec![call]
            }
            StreamEvent::StreamEnd => {
                // Finalize any pending tool calls from accumulated JSON
                let mut calls = Vec::new();
                for (id, (name, builder)) in self.pending.drain() {
                    let input = match serde_json::from_str(&builder) {
                        Ok(input) => input,
                        Err(e) => {
                            // Same empty-input completion as BlockEnd: the
                            // message contract must hold.
                            tracing::warn!(
                                "tool call {id} ({name}) has malformed JSON input at stream end: {e}\naccumulated: {builder}"
                            );
                            self.malformed_count += 1;
                            self.malformed_ids.push(id.clone());
                            let call = ToolCall {
                                id: id.clone(),
                                name,
                                input: serde_json::Value::Object(serde_json::Map::default()),
                            };
                            self.completed.push(call.clone());
                            calls.push(call);
                            continue;
                        }
                    };
                    let call = ToolCall { id, name, input };
                    self.completed.push(call.clone());
                    calls.push(call);
                }
                calls
            }
            // Server-tool blocks are carried by the engine, not assembled
            // into a call: there is nothing local to complete.
            StreamEvent::ServerBlock(_)
            | StreamEvent::UsageSummary(_)
            | StreamEvent::Error(_)
            | StreamEvent::StopReason(_) => Vec::new(),
        }
    }

    /// Get the accumulated text content.
    #[must_use]
    pub fn text(&self) -> &str {
        &self.text_content
    }

    /// The thinking block assembled from this stream, if one was seen.
    #[must_use]
    pub fn thinking(&self) -> Option<ThinkingBlock> {
        self.has_thinking.then(|| ThinkingBlock {
            thinking: self.thinking.clone(),
            signature: self.thinking_signature.clone(),
        })
    }

    /// Check if any tool calls have been seen.
    #[must_use]
    pub const fn has_tool_calls(&self) -> bool {
        self.has_tool_calls
    }

    /// Number of tool calls whose accumulated JSON failed to parse.
    #[must_use]
    pub const fn malformed_count(&self) -> usize {
        self.malformed_count
    }

    /// Get completed tool calls (consumes them).
    pub fn take_completed(&mut self) -> Vec<ToolCall> {
        std::mem::take(&mut self.completed)
    }
}

impl Default for StreamingToolCallAssembler {
    fn default() -> Self {
        Self::new()
    }
}

// ─── TurnState ──────────────────────────────────────────────────────────────

/// Lifecycle states for a single conversation turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TurnState {
    /// Initial state — preparing the turn.
    Initialize,
    /// Building the prompt context (system prompts, memory, MCP, etc.).
    BuildContext,
    /// Running pre-submit hooks.
    RunPreSubmitHooks,
    /// Sending the request to the API.
    StartRequest,
    /// Streaming assistant response tokens.
    StreamAssistant,
    /// Parsing and executing tool calls.
    ExecuteTools,
    /// Waiting for user permission to execute a tool.
    AwaitPermission,
    /// Waiting for user elicitation (clarification question).
    AwaitElicitation,
    /// Applying tool results back into the message history.
    ApplyToolResults,
    /// Evaluating whether to continue (more turns/continuations).
    EvaluateContinuation,
    /// Running compact/recovery if context is too large.
    CompactRecovery,
    /// Running stop hooks before finalizing.
    StopHooks,
    /// Finalizing the turn — emitting end events.
    Finalize,
    /// The turn has terminated (successfully or with error).
    Terminated,
}

impl TurnState {
    /// The name of this state, for logs.
    #[must_use]
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::Initialize => "initialize",
            Self::BuildContext => "build_context",
            Self::RunPreSubmitHooks => "run_pre_submit_hooks",
            Self::StartRequest => "start_request",
            Self::StreamAssistant => "stream_assistant",
            Self::ExecuteTools => "execute_tools",
            Self::AwaitPermission => "await_permission",
            Self::AwaitElicitation => "await_elicitation",
            Self::ApplyToolResults => "apply_tool_results",
            Self::EvaluateContinuation => "evaluate_continuation",
            Self::CompactRecovery => "compact_recovery",
            Self::StopHooks => "stop_hooks",
            Self::Finalize => "finalize",
            Self::Terminated => "terminated",
        }
    }

    /// Whether this state may be followed by `next`.
    ///
    /// The graph is what a turn actually does:
    ///
    /// ```text
    /// Initialize → BuildContext → RunPreSubmitHooks → StartRequest → StreamAssistant
    /// StreamAssistant → ExecuteTools → ApplyToolResults → EvaluateContinuation
    /// StreamAssistant → EvaluateContinuation            (no tools to run)
    /// EvaluateContinuation → CompactRecovery → StartRequest   (context too large)
    /// CompactRecovery / StartRequest → StopHooks              (recovery gave up)
    /// EvaluateContinuation → StopHooks → Finalize → Terminated
    /// ExecuteTools → AwaitPermission ─┐                 (a decision is needed)
    /// StartRequest → AwaitElicitation ┘→ back where they came from
    /// ```
    ///
    /// Any state may be terminated, and any state may be re-entered from
    /// `Initialize` for a new turn.
    #[must_use]
    pub const fn can_transition_to(self, next: Self) -> bool {
        // A turn can always end, and a new turn always starts the same way.
        if matches!(next, Self::Terminated) || matches!(self, Self::Initialize) {
            return matches!(next, Self::Terminated | Self::BuildContext);
        }
        match self {
            Self::Initialize => unreachable!(),
            Self::BuildContext => matches!(next, Self::RunPreSubmitHooks),
            // RunPreSubmitHooks → CompactRecovery is the cache-TTL pass: it
            // runs before the request, while the token line has not been
            // crossed.
            Self::RunPreSubmitHooks => matches!(next, Self::StartRequest | Self::CompactRecovery),
            // A recovery retry is re-requested from `StartRequest`; when that
            // retry is still over budget the turn closes from here, so the
            // stop hooks are reachable from this state too.
            Self::StartRequest => matches!(
                next,
                Self::StreamAssistant | Self::AwaitElicitation | Self::StopHooks
            ),
            // A provider that rejected the prompt as too long sends the turn
            // back through compaction and a fresh request — the same recovery
            // move as crossing the token line.
            Self::StreamAssistant => matches!(
                next,
                Self::ExecuteTools
                    | Self::EvaluateContinuation
                    | Self::AwaitElicitation
                    | Self::CompactRecovery
            ),
            // A permission decision is answered and the tools run.
            Self::AwaitPermission => matches!(next, Self::ExecuteTools | Self::ApplyToolResults),
            Self::AwaitElicitation => matches!(next, Self::StreamAssistant | Self::StartRequest),
            Self::ExecuteTools => matches!(next, Self::ApplyToolResults | Self::AwaitPermission),
            Self::ApplyToolResults => matches!(next, Self::EvaluateContinuation),
            // The stop hooks run on the way out, from the last decision point.
            Self::EvaluateContinuation => {
                matches!(next, Self::CompactRecovery | Self::StopHooks)
            }
            // A compaction that fails (circuit breaker open / stop hook) ends
            // the turn from `CompactRecovery`, and the closing path enters
            // the stop hooks from here.
            Self::CompactRecovery => {
                matches!(next, Self::StartRequest | Self::StopHooks | Self::Finalize)
            }
            Self::StopHooks => matches!(next, Self::Finalize),
            // Terminating an ended turn is a no-op, not a mistake.
            Self::Finalize | Self::Terminated => matches!(next, Self::Terminated),
        }
    }

    /// Returns true if this state waits for user input.
    #[must_use]
    pub const fn is_user_waiting(&self) -> bool {
        matches!(self, Self::AwaitPermission | Self::AwaitElicitation)
    }

    /// Returns true if this state is a terminal state.
    #[must_use]
    pub const fn is_terminal(&self) -> bool {
        matches!(self, Self::Terminated)
    }
}

// ─── TerminalReason ─────────────────────────────────────────────────────────

/// Reason why a turn terminated.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TerminalReason {
    /// The turn completed normally (no more tool calls, response finished).
    Completed,
    /// The user interrupted the turn (Ctrl+C or explicit cancel).
    UserInterrupted,
    /// The token budget was exhausted.
    BudgetExhausted,
    /// The maximum number of turns was reached.
    MaxTurnsReached,
    /// An error occurred during execution.
    Error(String),
    /// A stop hook decided the conversation should end.
    StopHook,
    /// The model's response was stopped due to token limit.
    ///
    /// `produced` is the distinction the variant used to lose. A truncated
    /// answer and a turn that spent its whole ceiling thinking are both
    /// `max_tokens`, and only one of them is worth saying anything about: the
    /// first is a real answer cut short, the second is a run that did no work.
    /// Two terminal-bench runs ended this way with zero text and zero tool
    /// calls, and both were reported exactly like a finished task.
    TokenLimitStop {
        /// Whether the turn produced any text or tool call before the ceiling.
        produced: bool,
    },
    /// A repetitive loop of tool calls was detected.
    LoopDetected {
        /// Period of the repeating pattern (1 = exact repeat, 2 = A-B, etc.).
        period: usize,
        /// How many times the pattern repeated.
        repetitions: usize,
    },
    /// The API is unavailable after retry exhaustion.
    ApiUnavailable {
        /// Human-readable explanation.
        message: String,
    },
    /// The provider paused the turn (`pause_turn`/`compaction`) and asked for
    /// the same request again. Not an end: the loop re-sends with the same
    /// context, and this is the signal that says so.
    Resume,
    /// The stream died mid-answer and what had arrived was kept.
    ///
    /// The answer text is real and worth showing; it is just not known to be
    /// the whole answer. This exists because the fail-open path reports the
    /// provider's stop reason as `end_turn` (there is none to report), so
    /// nothing downstream could tell a finished turn from a severed one.
    IncompleteAnswer {
        /// What the stream reported before it died.
        message: String,
    },
}

impl std::fmt::Display for TerminalReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Completed => write!(f, "completed"),
            Self::UserInterrupted => write!(f, "user interrupted"),
            Self::BudgetExhausted => write!(f, "budget exhausted"),
            Self::MaxTurnsReached => write!(f, "max turns reached"),
            Self::Error(msg) => write!(f, "error: {msg}"),
            Self::StopHook => write!(f, "stop hook"),
            Self::TokenLimitStop { produced } => {
                if *produced {
                    write!(f, "token limit stop")
                } else {
                    // The reason a headless run shows its operator. "cut off"
                    // would be wrong here: nothing was cut, the ceiling went
                    // to thinking and there was never an answer to truncate.
                    write!(f, "token limit stop (no output)")
                }
            }
            Self::LoopDetected {
                period,
                repetitions,
            } => {
                write!(
                    f,
                    "loop detected (period={period}, repetitions={repetitions})"
                )
            }
            Self::ApiUnavailable { message } => {
                write!(f, "api unavailable: {message}")
            }
            Self::Resume => write!(f, "resumed"),
            Self::IncompleteAnswer { message } => {
                write!(f, "incomplete answer: {message}")
            }
        }
    }
}

// ─── PendingItem ────────────────────────────────────────────────────────────

/// An assembled tool call ready for execution.
#[derive(Debug, Clone)]
pub struct PendingToolCall {
    /// Unique tool call ID.
    pub id: String,
    /// Tool name.
    pub name: String,
    /// JSON input arguments.
    pub input: serde_json::Value,
}

impl From<&ToolCall> for PendingToolCall {
    fn from(tc: &ToolCall) -> Self {
        Self {
            id: tc.id.clone(),
            name: tc.name.clone(),
            input: tc.input.clone(),
        }
    }
}

/// A resolved permission response.
#[derive(Debug, Clone)]
pub struct ResolvedPermission {
    /// The tool call ID this permission is for.
    pub tool_call_id: String,
    /// Whether the user approved.
    pub response: PermissionResponse,
}

/// A pending elevation request awaiting user response.
#[derive(Debug, Clone)]
pub struct PendingElevation {
    /// The tool call ID that needs elevation.
    pub tool_call_id: String,
    /// Tool name.
    pub tool_name: String,
    /// JSON input arguments.
    pub input: serde_json::Value,
    /// Request ID for the event.
    pub request_id: String,
    /// Why this call needs an explicit elevation decision.
    pub reason: String,
}

/// A resolved elicitation response.
#[derive(Debug, Clone)]
pub struct ResolvedElicitation {
    /// The elicitation request ID.
    pub request_id: String,
    /// User's response (if approved).
    pub response: Option<String>,
}

/// One required path that is not yet a deliverable: missing, an empty file,
/// or an empty directory (the deliverable is a file inside it).
fn artifact_missing(path: &Path) -> bool {
    match std::fs::metadata(path) {
        Ok(meta) if meta.is_dir() => {
            std::fs::read_dir(path).is_ok_and(|mut entries| entries.next().is_none())
        }
        Ok(meta) => meta.len() == 0,
        Err(_) => true,
    }
}

/// Watches the deliverable paths a run owes against its turn budget.
///
/// A model that never hears the budget cannot pace itself, and a headless run
/// has nobody to notice that the measurements are done and the file is not
/// written. The reminder fires between turns at the 50 % and 90 % marks while
/// any required path is still missing, and goes quiet once every path exists.
struct ArtifactWatch {
    /// The deliverables the run must leave on disk.
    paths: Vec<PathBuf>,
    /// Milestones already told to the model: 50 % and 90 % of the turn budget.
    announced: [bool; 2],
}

impl ArtifactWatch {
    /// The reminder due at this turn boundary, if any.
    ///
    /// Fires once per milestone and only while a required path is missing — a
    /// deliverable already on disk does not need guarding. The path check is
    /// the CLI's own rule, so the reminder and the end-of-run guard agree on
    /// what "missing" means.
    fn reminder(&mut self, turn_number: u32, max_turns: u32) -> Option<String> {
        const MILESTONES: [u32; 2] = [50, 90];
        if max_turns == 0 {
            return None;
        }
        #[allow(clippy::cast_possible_truncation)]
        let used_percent = (u64::from(turn_number) * 100 / u64::from(max_turns)) as u32;
        let due = MILESTONES
            .iter()
            .enumerate()
            .find(|(index, milestone)| used_percent >= **milestone && !self.announced[*index])
            .map(|(index, _)| index)?;
        let missing: Vec<String> = self
            .paths
            .iter()
            .filter(|path| artifact_missing(path))
            .map(|path| path.display().to_string())
            .collect();
        if missing.is_empty() {
            return None;
        }
        self.announced[due] = true;
        Some(format!(
            "Budget check ({used_percent}% of the turn budget used): the required deliverable \
             is still missing: {}. Write the best version you have now, then keep improving \
             it — do not keep measuring instead of delivering.",
            missing.join("; ")
        ))
    }
}

#[cfg(test)]
mod artifact_watch_tests;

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

// ─── TurnRuntime ────────────────────────────────────────────────────────────

/// Where the request stood when the provider last measured it.
///
/// Compaction needs to know how big the next request will be. Guessing from
/// characters is unreliable — CJK is roughly one token per character where
/// ASCII is one per four, so the same byte count can mean 2–3× the tokens —
/// and the provider already charges for the exact request it received. This
/// records that measurement and the shape of the request it described, so the
/// estimate for the next one is "measured prefix + estimated suffix".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UsageAnchor {
    /// Messages of history the measured request carried.
    pub history_messages: usize,
    /// Estimated tokens outside the history at the time.
    pub prefix_tokens: usize,
    /// Tokens the provider reported for the input, cached parts included.
    pub prompt_tokens: usize,
    /// Provider-measured overhead that is not history.
    ///
    /// This is `prompt_tokens` minus the measured request's estimated history:
    /// the system prompt, the per-turn injections, the serialized tool schemas
    /// and the request scaffolding the tokenizer charges for. It is the part
    /// compaction cannot touch, and targets have to be translated against it
    /// rather than against the message-only prefix — which undercounts a
    /// tool-heavy request by several thousand tokens.
    ///
    /// Zero until the provider answers; `QueryEngine::measured_fixed_tokens`
    /// is how the engine fills it in.
    pub fixed_tokens: usize,
}

/// Per-turn runtime data — state, messages, pending items, budget.
#[allow(missing_debug_implementations)]
pub struct TurnRuntime {
    /// Current state machine state.
    pub state: TurnState,
    /// Messages for this turn.
    pub messages: Vec<Message>,
    /// Where `messages` holds the conversation history.
    ///
    /// `messages` is the whole request — preamble, system prompt, history,
    /// and per-turn injections. `(start, end)` marks the range that came from
    /// `session.messages`; everything outside it is rebuilt every turn and
    /// must survive compaction untouched. `None` means the list was not
    /// assembled by `build_context` (a test, or a caller supplying its own),
    /// and the whole list is treated as history.
    pub history_range: Option<(usize, usize)>,
    /// Estimated tokens the serialized tool schemas add to the request.
    ///
    /// Tools are not messages: the API client sends them in a separate `tools`
    /// array built from the registry. Leaving them out of the prefix made the
    /// estimate look comfortable while the provider measured a request several
    /// thousand tokens larger — on every request of the session.
    pub tool_schema_tokens: usize,
    /// Consecutive compaction passes that removed nothing, and the measured
    /// request size the most recent one ran at.
    ///
    /// A pass that removed nothing will remove nothing again at the same size;
    /// retrying it on every turn is what turned a two-hour benchmark run into
    /// 241 compaction passes and almost no work. See `no_progress_retry_at`.
    pub compact_no_progress: u32,
    /// The measured size at which the last no-progress pass ran.
    pub compact_no_progress_tokens: usize,
    /// Consecutive cache-TTL passes that removed nothing, and the size the most
    /// recent one ran at.
    ///
    /// Kept apart from [`compact_no_progress`](Self::compact_no_progress) on
    /// purpose. The two triggers ask different questions — "can a pass reach
    /// the landing line from here" versus "is a tidy-up at this size going to
    /// do anything at all" — and a maintenance pass below the line says nothing
    /// about whether a threshold pass above it can work. Sharing one counter
    /// would let a quiet tidy-up defer a real recovery, which is the failure
    /// the separate exemption exists to prevent.
    pub compact_ttl_no_progress: u32,
    /// The size at which the last cache-TTL pass removed nothing.
    pub compact_ttl_no_progress_tokens: usize,
    /// The provider rejected this turn's request as over the window.
    ///
    /// Compaction after a rejection is not speculative: the request provably
    /// cannot be sent, whatever the estimate says, so the "no pass can reach
    /// the landing line" stand-down must not apply.
    pub provider_overflowed: bool,
    /// Pending tool calls awaiting execution.
    pub pending_tool_calls: Vec<PendingToolCall>,
    /// Pending permission request.
    pub pending_permission: Option<ResolvedPermission>,
    /// Pending elevation request awaiting user response.
    pub pending_elevation: Option<PendingElevation>,
    /// Pending elicitation request.
    pub pending_elicitation: Option<ResolvedElicitation>,
    /// Token budget tracker.
    pub budget: TokenBudget,
    /// Compact/recovery retry counter.
    pub recovery_count: u32,
    /// Consecutive compact failures (circuit breaker for auto-compaction).
    pub compact_failures: u32,
    /// Whether the stop hook is active.
    pub stop_hook_active: bool,
    /// The agent this turn belongs to, when it is a forked or background run.
    ///
    /// Permission decisions read this: a background run is one the person is
    /// not watching, which is a different question from the one they answer
    /// interactively.
    pub agent_id: Option<String>,
    /// Terminal reason (set when state transitions to Terminated).
    pub terminal_reason: Option<TerminalReason>,
    /// The last provider stop reason, for compaction strategy selection.
    ///
    /// `Reactive` compaction is for a response the model ran out of room for;
    /// that fact lives on the response, not in the context estimate.
    pub last_stop_reason: Option<String>,
    /// The strategy of the last compaction in this turn, if any.
    ///
    /// Strategy selection reads it so a pass that did not bring the context
    /// below the line escalates (the next attempt is more aggressive) rather
    /// than repeating the pass that just failed.
    pub last_compact_strategy: Option<crate::compact::CompactStrategy>,
    /// Optional observer called after every transition.
    pub transition_observer: Option<TransitionObserver>,
    /// How many times this turn re-asked after a `max_tokens` turn produced
    /// nothing.
    ///
    /// Separate from `recovery_count`, which bounds compaction passes: this
    /// one bounds a different resource (output room), and a turn that has
    /// spent its compaction budget has not necessarily spent this one.
    empty_answer_retries: u32,
}

impl TurnRuntime {
    /// Create a new turn runtime.
    #[must_use]
    pub const fn new(budget: TokenBudget) -> Self {
        Self {
            state: TurnState::Initialize,
            messages: Vec::new(),
            history_range: None,
            tool_schema_tokens: 0,
            compact_no_progress: 0,
            compact_no_progress_tokens: 0,
            compact_ttl_no_progress: 0,
            compact_ttl_no_progress_tokens: 0,
            provider_overflowed: false,
            pending_tool_calls: Vec::new(),
            pending_permission: None,
            pending_elevation: None,
            pending_elicitation: None,
            budget,
            recovery_count: 0,
            compact_failures: 0,
            stop_hook_active: false,
            agent_id: None,
            terminal_reason: None,
            last_stop_reason: None,
            last_compact_strategy: None,
            transition_observer: None,
            empty_answer_retries: 0,
        }
    }

    /// The slice of `messages` that is the conversation history.
    ///
    /// `messages` is a per-request list that also carries the parts of the
    /// prompt that are rebuilt every turn: the CLAUDE.md preamble, the system
    /// prompt, and the per-turn injections. Only the range `build_context`
    /// populated from `session.messages` is history, and only history may be
    /// compacted — replacing the whole list would drop the system prompt and
    /// duplicate the preamble on the next turn.
    #[must_use]
    pub fn history(&self) -> &[Message] {
        match self.history_range {
            Some((start, end)) if end <= self.messages.len() => &self.messages[start..end],
            _ => {
                // Not built by `build_context` (tests, callers that assemble
                // their own list): the whole list is the history.
                &self.messages
            }
        }
    }

    /// Replace the conversation history, leaving the preamble and the
    /// per-turn injections in place.
    pub fn replace_history(&mut self, history: Vec<Message>) {
        match self.history_range.take() {
            Some((start, end)) if end <= self.messages.len() => {
                let mut messages =
                    Vec::with_capacity(start + history.len() + (self.messages.len() - end));
                messages.extend(self.messages[..start].iter().cloned());
                messages.extend(history.iter().cloned());
                messages.extend(self.messages[end..].iter().cloned());
                let new_end = start + history.len();
                self.messages = messages;
                self.history_range = Some((start, new_end));
            }
            _ => self.messages = history,
        }
    }

    /// Record where `build_context` put the conversation history.
    pub const fn set_history_range(&mut self, start: usize, end: usize) {
        self.history_range = Some((start, end));
    }

    /// The context outside the history (preamble, system prompt, injections,
    /// serialized tool schemas), as it will be sent with the next request.
    #[must_use]
    pub fn context_prefix_tokens(&self) -> usize {
        let messages = match self.history_range {
            Some((start, end)) if end <= self.messages.len() => {
                PromptCompiler::estimate_message_tokens(&self.messages[..start])
                    + PromptCompiler::estimate_message_tokens(&self.messages[end..])
            }
            _ => 0,
        };
        messages + self.tool_schema_tokens
    }

    /// The request as it will be sent, measured where possible.
    ///
    /// `chars / 4` is a heuristic and it is wrong by 2–3× on CJK text and on
    /// JSON-heavy tool output — which is exactly the workload that decides
    /// when compaction fires. The provider's own count for the last request is
    /// a measurement, so everything it covered is taken as read and only what
    /// was appended since is estimated. With no measurement yet, this is the
    /// heuristic over the whole list.
    ///
    /// The anchor lives on the engine, not the turn: a measurement from the
    /// previous turn still describes the start of this one's history, and that
    /// is the common case — the request that overflows is the one after the
    /// measurement, not the one that produced it. Pass `None` to measure the
    /// whole list heuristically.
    #[must_use]
    pub fn context_tokens(&self, anchor: Option<UsageAnchor>) -> usize {
        // The tool schemas ride outside the message list; without them the
        // estimate is several thousand tokens short of what is sent.
        let whole_list =
            || PromptCompiler::estimate_message_tokens(&self.messages) + self.tool_schema_tokens;
        let Some(anchor) = anchor else {
            return whole_list();
        };
        let history = self.history();
        // A shorter history means compaction replaced the messages the
        // measurement described; the anchor no longer accounts for this list.
        // A zero count means the shape was recorded but the provider has not
        // answered yet.
        if anchor.history_messages > history.len() || anchor.prompt_tokens == 0 {
            return whole_list();
        }
        let appended = PromptCompiler::estimate_message_tokens(&history[anchor.history_messages..]);
        // Per-turn injections (denied-tool summaries, custom system prompts)
        // sit outside the history and are rebuilt each turn. Only growth can
        // make the request bigger than what the provider measured; a shrink
        // over-estimates slightly, which errs toward compacting early.
        let prefix_growth = self
            .context_prefix_tokens()
            .saturating_sub(anchor.prefix_tokens);
        anchor
            .prompt_tokens
            .saturating_add(appended)
            .saturating_add(prefix_growth)
    }

    /// Reset for a new turn.
    ///
    /// `messages` is the per-request message list, rebuilt from scratch by
    /// `build_context` each turn. It must be cleared here: the turn runtime is
    /// reused across the whole `submit_streaming` loop, so a list left in place
    /// would be extended again on every turn — duplicating the context
    /// preamble, the system prompt, and the entire session history once per
    /// turn, and growing the request body superlinearly.
    pub fn reset(&mut self) {
        self.state = TurnState::Initialize;
        self.messages.clear();
        self.history_range = None;
        self.pending_tool_calls.clear();
        self.pending_permission = None;
        self.pending_elevation = None;
        self.pending_elicitation = None;
        self.last_stop_reason = None;
        self.empty_answer_retries = 0;
        self.provider_overflowed = false;
        // `last_compact_strategy` deliberately survives the turn boundary: it
        // is the escalation ladder, and a pass that made no progress must be
        // followed by a heavier one even when the next attempt starts a new
        // turn. Clearing it here made every turn retry the same ineffective
        // strategy, three times, until the circuit breaker ended the run.
        //
        // `compact_ttl_no_progress*` survive for the same reason: the cache
        // goes cold again after the next long tool call, which lands in the
        // next turn, so a backoff cleared at the turn boundary would never
        // defer anything. `compact_no_progress*` are already carried for this
        // reason.
        self.budget.reset_turn();
    }

    /// Transition to a new state, reporting a move the graph does not allow.
    ///
    /// The state is a diagnostic — what the engine is doing, for the UI and for
    /// whoever reads a log — and this used to be a bare assignment, so any
    /// state could follow any other and the value meant nothing. The legal
    /// moves are in [`TurnState::can_transition_to`].
    ///
    /// An illegal move is reported rather than refused: refusing would turn a
    /// bookkeeping mistake into a failed turn, and the work is not what is
    /// wrong.
    pub fn transition_to(&mut self, new_state: TurnState) {
        if let Some(observer) = &self.transition_observer {
            observer(self.state, new_state);
        }
        #[cfg(test)]
        record_transition(self.state, new_state);

        if !self.state.can_transition_to(new_state) {
            tracing::warn!(
                from = self.state.as_str(),
                to = new_state.as_str(),
                "the turn moved between states the graph does not allow"
            );
        }
        self.state = new_state;
    }

    /// Terminate with a reason.
    pub fn terminate(&mut self, reason: TerminalReason) {
        self.transition_to(TurnState::Terminated);
        self.terminal_reason = Some(reason);
    }
}

/// Why a turn could not get a response from the model.
///
/// The turn loop used to tell these apart by reading the message —
/// `Err(e) if e.starts_with("The AI service is temporarily unavailable")` —
/// which meant the two halves of the engine were joined by a sentence: change
/// the wording where it is produced and the loop quietly stops recognising it,
/// reporting a provider outage as a plain error instead.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TurnError {
    /// The provider could not be reached, after retrying. The same request may
    /// work later, and the session is intact.
    ApiUnavailable {
        /// What to show a person.
        message: String,
    },
    /// The request did not fit the model's context window. This is not fatal:
    /// the provider has just said how large its window is, and compacting can
    /// make the request fit, so the turn retries after compaction instead of
    /// ending.
    ContextOverflow {
        /// What to show a person.
        message: String,
        /// The input size the provider measured, when it said so.
        actual: Option<usize>,
        /// The limit the request exceeded; zero when the provider gave none.
        limit: usize,
    },
    /// Anything else: a bad request, a refusal, a bug here.
    Fatal {
        /// What to show a person.
        message: String,
    },
}

impl TurnError {
    /// The message a person sees.
    #[must_use]
    pub fn message(&self) -> &str {
        match self {
            Self::ApiUnavailable { message }
            | Self::ContextOverflow { message, .. }
            | Self::Fatal { message } => message,
        }
    }

    /// The reason this turn ended.
    #[must_use]
    pub fn terminal_reason(&self) -> TerminalReason {
        match self {
            Self::ApiUnavailable { message } => TerminalReason::ApiUnavailable {
                message: message.clone(),
            },
            Self::ContextOverflow { .. } => TerminalReason::ApiUnavailable {
                message: self.message().to_string(),
            },
            Self::Fatal { message } => TerminalReason::Error(message.clone()),
        }
    }

    /// The same error as a plain message.
    #[must_use]
    pub fn into_message(self) -> String {
        match self {
            Self::ApiUnavailable { message }
            | Self::ContextOverflow { message, .. }
            | Self::Fatal { message } => message,
        }
    }
}

impl From<String> for TurnError {
    /// A message that is not a provider outage — a tool that could not run, a
    /// hook that failed — is the engine's own trouble.
    fn from(message: String) -> Self {
        Self::Fatal { message }
    }
}

impl From<TurnError> for String {
    fn from(error: TurnError) -> Self {
        error.into_message()
    }
}

impl std::fmt::Display for TurnError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.message())
    }
}

// Every transition a turn made, for the test that checks the graph against
// what the engine actually does.
#[cfg(test)]
thread_local! {
    static RECORDED_TRANSITIONS: std::cell::RefCell<Vec<(TurnState, TurnState)>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

#[cfg(test)]
fn record_transition(from: TurnState, to: TurnState) {
    RECORDED_TRANSITIONS.with(|recorded| recorded.borrow_mut().push((from, to)));
}

#[cfg(test)]
fn take_recorded_transitions() -> Vec<(TurnState, TurnState)> {
    RECORDED_TRANSITIONS.with(|recorded| std::mem::take(&mut *recorded.borrow_mut()))
}

/// What one streamed request produced.
///
/// The stop reason is part of it: the blocking path has always had it on the
/// response, and the streaming path used to drop it — which is why a truncated
/// answer looked like a finished turn.
#[derive(Debug, Clone)]
struct StreamedResponse {
    content: String,
    tool_calls: Vec<ToolCall>,
    /// Calls that were executed while the stream was still running.
    ///
    /// Their `tool_use` messages still have to be written to the session: the
    /// assistant turn and its `tool_result` are a pair, and a history with the
    /// result but not the call is rejected by the provider.
    early_calls: Vec<ToolCall>,
    early_results: Vec<ToolResult>,
    usage: UsageSummary,
    stop_reason: String,
    /// Why the stream died before the provider finished the answer, when it
    /// did and what had arrived was returned anyway.
    ///
    /// This cannot be read off `stop_reason`: the fail-open path has no
    /// provider stop reason to report, so it fills in `"end_turn"` — the same
    /// word a finished answer carries. Without this field a caller cannot tell
    /// "the model finished" from "the connection dropped at 60 %", which is
    /// exactly the distinction a reader needs to decide whether to trust the
    /// text.
    stream_error: Option<String>,
    /// A thinking block the provider requires to be passed back, if any.
    thinking: Option<ThinkingBlock>,
    /// Blocks the provider produced by running its own tools, in order, each
    /// paired with how much text preceded it.
    ///
    /// Nothing local executes these and nothing local reads them; they exist
    /// so the assistant turn that contains them can be sent back whole. The
    /// offset is what keeps that turn whole: a search result sits *before* the
    /// text it supports, and an assistant turn whose blocks arrive reordered
    /// is not the turn the provider produced.
    server_blocks: Vec<(usize, serde_json::Value)>,
}

/// The output ceiling a `max_tokens` turn that produced nothing should be
/// re-asked with, if re-asking is worth anything.
///
/// A reasoning model on a hard step can spend the whole ceiling thinking and
/// emit neither text nor a tool call. Re-asking it at the same ceiling is a
/// coin flip that costs a full request, so this only offers a retry when the
/// request can actually carry a larger one. `None` means "do not retry": the
/// turn limits it spent are real and the answer is that this run produced
/// nothing.
///
/// The bound is the provider's own rule — `input + max_tokens ≤ window` — plus
/// the ceiling `CODAPE_MAX_TOKENS` already applies statically: never above half
/// the window. That second bound is not cosmetic. The context size used here is
/// an estimate, and the heuristic under-counts JSON- and code-heavy traffic by
/// 30-40 %, so a request sized to the last available token would be rejected on
/// arrival. Half leaves the estimate room to be wrong, and it is the only
/// ceiling compaction can recover from — the compaction line never drops below
/// half the window, so a ceiling above it would leave nothing to compact into.
///
/// The window comes from the engine rather than the model, so a window the
/// provider stated after an overflow, or one configured in settings, is the
/// one used. A window nobody established is not used at all: guessing one
/// small would invent a limit, and guessing one large would send a request
/// the provider rejects.
#[must_use]
fn retry_ceiling(
    used: u32,
    context_tokens: usize,
    window: crate::types::ResolvedContextWindow,
) -> Option<u32> {
    if window.tokens == 0 || window.source.is_guess() {
        return None;
    }
    let available = window.tokens.saturating_sub(context_tokens);
    let recoverable = window.tokens / 2;
    let room = available.min(recoverable);
    let candidate = used
        .saturating_mul(2)
        .min(u32::try_from(room).unwrap_or(u32::MAX));
    // No headroom means a bigger number would be rejected, and the same one
    // would be spent the same way.
    (candidate > used).then_some(candidate)
}

/// Whether a provider's stop reason means "the answer was cut off".
///
/// Providers spell it two ways: `max_tokens` is Anthropic's, `length` is
/// OpenAI's. Reading only one of them means a truncated answer from the other
/// provider is reported as a finished turn.
#[must_use]
fn stop_reason_eq(stop_reason: &str, expected: &str) -> bool {
    match expected {
        "max_tokens" => stop_reason == "max_tokens" || stop_reason == "length",
        other => stop_reason == other,
    }
}

/// Combine text delivered before a retry with the text the retry produced.
///
/// A stream cannot be resumed at a byte offset, so a retry re-requests the
/// turn from the beginning and the model regenerates the opening it already
/// produced. The two texts therefore share a prefix, and taking the longer one
/// keeps the reader from being shown the same sentence twice. When the retry
/// instead picks up past where the first attempt stopped — or diverges — both
/// are kept, so nothing already delivered is lost.
///
/// This is the all-at-once form, kept as the reference behaviour for tests.
/// The streaming loop uses [`StreamTextMerger`], which reaches the same result
/// one delta at a time.
#[cfg(test)]
#[must_use]
fn merge_stream_text(delivered: &str, retried: &str) -> String {
    if retried.starts_with(delivered) {
        retried.to_string()
    } else if delivered.starts_with(retried) {
        delivered.to_string()
    } else {
        let mut merged = String::with_capacity(delivered.len() + retried.len());
        merged.push_str(delivered);
        merged.push_str(retried);
        merged
    }
}

/// Incrementally merge the text of a retried stream.
///
/// A retry regenerates the answer from the beginning. Comparing the whole
/// accumulated attempt against the whole delivered text on every delta — as
/// the loop used to — re-applied the repeated opening once per delta, so a
/// divergent retry emitted `x`, then `xy`, then `xyz` instead of the three
/// fragments once, and the output grew quadratically.
///
/// This tracks the attempt separately from what the reader has seen. Each
/// delta is examined exactly once: it is skipped while it still reproduces
/// the delivered prefix, and from the point the retry diverges (or picks up
/// past what was delivered) the new suffix is emitted once and appended to
/// the delivered text.
#[derive(Debug, Default)]
struct StreamTextMerger {
    /// Everything emitted to the reader so far, across attempts.
    delivered: String,
    /// The current attempt's text. A retry starts it again from empty.
    attempt: String,
    /// Set once the attempt stops matching the delivered prefix.
    diverged: bool,
}

impl StreamTextMerger {
    fn new() -> Self {
        Self::default()
    }

    /// Start a fresh attempt. A retry regenerates the answer from the top, so
    /// the comparison with what was delivered starts over.
    fn begin_attempt(&mut self) {
        self.attempt.clear();
        self.diverged = false;
    }

    /// The text emitted to the reader so far.
    fn delivered(&self) -> &str {
        &self.delivered
    }

    /// Finish streaming, returning the full delivered text.
    fn into_delivered(self) -> String {
        self.delivered
    }

    /// Merge one delta from the current attempt.
    ///
    /// Returns only the bytes the reader has not seen yet, or `None` when the
    /// delta merely repeats the already-delivered opening.
    fn push_delta(&mut self, delta: &str) -> Option<String> {
        if delta.is_empty() {
            return None;
        }

        let start = self.attempt.len();
        self.attempt.push_str(delta);

        if self.diverged {
            self.delivered.push_str(delta);
            return Some(delta.to_string());
        }

        // Until the attempt diverges, its prefix matches the delivered text
        // byte for byte, so `position` is a char boundary in both strings.
        let mut position = start;
        for ch in delta.chars() {
            match self
                .delivered
                .get(position..)
                .and_then(|s| s.chars().next())
            {
                Some(delivered_ch) if delivered_ch == ch => {
                    position += ch.len_utf8();
                }
                _ => {
                    // The retry has either diverged from the delivered answer
                    // or run past its end. Everything from here is new.
                    self.diverged = true;
                    let new_text = self.attempt[position..].to_string();
                    self.delivered.push_str(&new_text);
                    return Some(new_text);
                }
            }
        }

        None
    }
}

// ─── Compaction outcome ─────────────────────────────────────────────────────

/// What asked for compaction to be considered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompactTrigger {
    /// The context crossed the token line.
    TokenThreshold,
    /// The prompt cache went cold while the session sat idle.
    CacheTtl,
}

/// What became of the LLM summary step.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SummaryOutcome {
    /// The model wrote the summary.
    Summarized,
    /// The model was not asked — this trigger does not use a summary.
    NotRequested,
    /// There was too little conversation between the preserved head and tail
    /// to be worth a call.
    RangeTooSmall {
        /// Messages available.
        messages: usize,
    },
    /// The summary call failed.
    Failed {
        /// The failure.
        error: String,
    },
    /// The summary came back empty.
    Empty,
}

impl SummaryOutcome {
    /// The stable name this outcome carries on the event stream.
    ///
    /// The error text of a failed summary is useful in logs but is not a stable
    /// protocol value, and the event is what an external host records. The
    /// label says which path the pass took; the failure detail stays in
    /// `tracing`.
    pub const fn label(&self) -> &'static str {
        match self {
            Self::Summarized => "summarized",
            Self::NotRequested => "not_requested",
            Self::RangeTooSmall { .. } => "range_too_small",
            Self::Failed { .. } => "failed",
            Self::Empty => "empty",
        }
    }
}

/// What compaction did, or why it did not happen.
///
/// The engine used to answer this only in `tracing::warn!` strings — a caller
/// cannot act on a log line and a test cannot assert one. Every path through
/// `run_compact_recovery` now returns one of these instead.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CompactOutcome {
    /// Compaction ran and removed tokens.
    Compacted {
        /// The rung that was requested.
        strategy: CompactStrategy,
        /// What actually ran (an `Auto` request can stop after its micro pass).
        effective: CompactStrategy,
        /// What triggered it.
        trigger: CompactTrigger,
        /// Estimated tokens removed.
        tokens_removed: usize,
        /// Messages left after compaction.
        messages_remaining: usize,
        /// What became of the summary step.
        summary: SummaryOutcome,
        /// Whole-request size before the pass.
        tokens_before: usize,
        /// Whole-request size after the pass.
        tokens_after: usize,
        /// The landing line the pass was judged against.
        target_tokens: usize,
        /// The non-compactable prefix included in both sizes.
        prefix_tokens: usize,
        /// Provider-anchored size before the pass, when there is a measurement
        /// to anchor on. `tokens_before` is an estimate; this is the number the
        /// trigger was judged against, and the two can differ by the tokenizer's
        /// ratio. `None` before the first answered request.
        measured_tokens: Option<usize>,
        /// The fixed overhead the targets subtracted, in strategy units.
        fixed_tokens: usize,
    },
    /// The check ran but this trigger stood down: the context is not in the
    /// band this trigger acts on, and the other path owns it.
    ///
    /// The cache-TTL pass is the one that defers — once the token line has
    /// been crossed, compacting for the threshold is the right response and
    /// doing both would compact twice for one reason.
    DeferredToThresholdPath {
        /// Estimated tokens at the time.
        estimated_tokens: usize,
    },
    /// The recovery retry budget is spent.
    SkippedRecoveryBudget {
        /// Recovery attempts already made.
        recovery_count: u32,
        /// The limit.
        max: u32,
    },
    /// Auto-compaction is paused after consecutive failures.
    CircuitBreakerOpen {
        /// Consecutive failures so far.
        consecutive_failures: u32,
        /// The limit.
        max: u32,
    },
    /// The Stop hook ended the turn instead of compacting.
    StopHookTerminated {
        /// The hook's reason.
        reason: String,
    },
    /// A recent pass removed nothing, and the context has not changed enough
    /// for another one to come out differently.
    BackedOff {
        /// Consecutive passes that removed nothing so far.
        consecutive_no_progress: u32,
        /// Measured size of the request now.
        estimated_tokens: usize,
        /// Measured size at which the last no-progress pass ran.
        last_tokens: usize,
        /// Measured size at which a pass is worth another attempt.
        retry_at: usize,
    },
    /// No pass can put the request under the landing line.
    ///
    /// The request's fixed part — system prompt, injections, serialized tool
    /// schemas and request scaffolding — already fills the line, so even a
    /// pass that kept only a quarter of the history would leave the request
    /// above it. Running one would spend the recovery budget and destroy
    /// working context to prove arithmetic that is already known. The caller
    /// decides what a context that cannot be compacted means; only the
    /// blocked line makes it fatal.
    Uncompactable {
        /// The request's non-history overhead (strategy units).
        fixed_tokens: usize,
        /// The landing line the overhead already fills (strategy units).
        landing_tokens: usize,
        /// The smallest whole request a pass keeping a quarter of the history
        /// could leave (strategy units).
        minimum_tokens: usize,
    },
    /// Compaction ran but removed nothing — the context is irrecoverable by
    /// this strategy, and the circuit breaker counts it.
    NoProgress {
        /// The rung that was requested.
        strategy: CompactStrategy,
        /// What actually ran.
        effective: CompactStrategy,
        /// What triggered it.
        trigger: CompactTrigger,
        /// Tokens before.
        tokens_before: usize,
        /// Tokens after.
        tokens_after: usize,
        /// What became of the summary step.
        summary: SummaryOutcome,
    },
}

impl CompactOutcome {
    /// The message to terminate the turn with, when this outcome is a failure.
    ///
    /// This is the only failure test the engine uses: every terminal consumer
    /// needs the reason, and `None` is exactly "not a failure".
    #[must_use]
    pub fn failure_message(&self) -> Option<String> {
        match self {
            Self::CircuitBreakerOpen {
                consecutive_failures,
                max,
            } => Some(format!(
                "CompactRecovery: {consecutive_failures}/{max} consecutive compact failures — \
                 stopping auto-retry. Use /compact manually or start a new session."
            )),
            Self::StopHookTerminated { reason } => Some(reason.clone()),
            _ => None,
        }
    }

    /// Whether this outcome means auto-compaction has been paused.
    ///
    /// The breaker is compaction's own stop signal, not the turn's terminal
    /// reason: a caller that asked for recovery because the token budget is
    /// spent still ends as `BudgetExhausted`, and one that asked because the
    /// provider rejected the request still reports that error.
    #[must_use]
    pub const fn is_circuit_breaker_open(&self) -> bool {
        matches!(self, Self::CircuitBreakerOpen { .. })
    }
}

/// The next, heavier rung of the rule-based compaction ladder.
///
/// The ladder is monotone in what it removes, so stepping down is the move
/// that can actually succeed after a pass failed to make progress. `Reactive`
/// keeps whole recent turns and sits between `Auto` and `Snip` in force.
#[must_use]
const fn escalate_compact_strategy(strategy: CompactStrategy) -> CompactStrategy {
    match strategy {
        CompactStrategy::Micro => CompactStrategy::Auto,
        CompactStrategy::Auto | CompactStrategy::Reactive => CompactStrategy::Snip,
        CompactStrategy::Snip | CompactStrategy::LastResort => CompactStrategy::LastResort,
    }
}

/// The wire name for a compaction trigger.
#[must_use]
const fn compact_trigger_name(trigger: CompactTrigger) -> &'static str {
    match trigger {
        CompactTrigger::TokenThreshold => "token_threshold",
        CompactTrigger::CacheTtl => "cache_ttl",
    }
}

/// Summarize a conversation interval, through a backend when one is attached.
///
/// With no backend this is exactly the built-in local LLM summary. With a
/// backend, a failure or an empty summary falls back to the built-in local
/// path — the backend is an optimization, never a new failure mode. Both paths
/// collapse to `Result<String, String>` so the PTL retry and the rule-based
/// fallback treat them uniformly.
///
/// This is a free function rather than a method because the background
/// pre-generation runs on a spawned task: it has to capture the client and the
/// backend before they are borrowed by anything else, and it holds no engine
/// state.
async fn summarize_conversation(
    api_client: &dyn ApiClient,
    backend: Option<&Arc<dyn crate::compaction_backend::CompactionBackend>>,
    conversation: &str,
    max_tokens: u32,
) -> Result<String, String> {
    let local = || async {
        crate::prompts::generate_compact_summary(api_client, conversation, None, max_tokens)
            .await
            .map_err(|e| e.to_string())
    };
    let Some(backend) = backend else {
        return local().await;
    };
    tracing::info!(
        "CompactRecovery: summarizing via compaction backend '{}'",
        backend.name()
    );
    match backend
        .summarize(crate::compaction_backend::CompactionRequest {
            conversation: conversation.to_string(),
            focus: None,
            max_output_tokens: max_tokens,
        })
        .await
    {
        Ok(text) if !text.trim().is_empty() => Ok(text),
        Ok(_) => {
            tracing::warn!(
                "CompactionBackend '{}': empty summary — falling back to local summary",
                backend.name()
            );
            local().await
        }
        Err(e) => {
            tracing::warn!(
                "CompactionBackend '{}': failed ({e}) — falling back to local summary",
                backend.name()
            );
            local().await
        }
    }
}

/// Project a [`CompactOutcome`] onto the event stream's [`CompactionEvent`].
///
/// The strategies and triggers become strings because the event crosses the
/// wire protocol; the outcome stays the engine's own typed vocabulary.
#[must_use]
fn compaction_event_from_outcome(outcome: &CompactOutcome) -> CompactionEvent {
    match outcome {
        CompactOutcome::Compacted {
            strategy,
            effective,
            trigger,
            tokens_removed,
            messages_remaining,
            summary,
            tokens_before,
            tokens_after,
            target_tokens,
            prefix_tokens,
            measured_tokens,
            fixed_tokens,
        } => CompactionEvent::Compacted {
            strategy: format!("{strategy:?}"),
            effective: format!("{effective:?}"),
            trigger: compact_trigger_name(*trigger).to_string(),
            tokens_removed: *tokens_removed,
            messages_remaining: *messages_remaining,
            tokens_before: *tokens_before,
            tokens_after: *tokens_after,
            target_tokens: *target_tokens,
            prefix_tokens: *prefix_tokens,
            summary: summary.label().to_string(),
            measured_tokens: *measured_tokens,
            fixed_tokens: *fixed_tokens,
        },
        CompactOutcome::DeferredToThresholdPath { estimated_tokens } => {
            CompactionEvent::DeferredToThresholdPath {
                estimated_tokens: *estimated_tokens,
            }
        }
        CompactOutcome::SkippedRecoveryBudget {
            recovery_count,
            max,
        } => CompactionEvent::SkippedRecoveryBudget {
            recovery_count: *recovery_count,
            max: *max,
        },
        CompactOutcome::CircuitBreakerOpen {
            consecutive_failures,
            max,
        } => CompactionEvent::CircuitBreakerOpen {
            consecutive_failures: *consecutive_failures,
            max: *max,
        },
        CompactOutcome::StopHookTerminated { reason } => CompactionEvent::StopHookTerminated {
            reason: reason.clone(),
        },
        CompactOutcome::BackedOff {
            consecutive_no_progress,
            estimated_tokens,
            last_tokens,
            retry_at,
        } => CompactionEvent::BackedOff {
            consecutive_no_progress: *consecutive_no_progress,
            estimated_tokens: *estimated_tokens,
            last_tokens: *last_tokens,
            retry_at: *retry_at,
        },
        CompactOutcome::Uncompactable {
            fixed_tokens,
            landing_tokens,
            minimum_tokens,
        } => CompactionEvent::Uncompactable {
            fixed_tokens: *fixed_tokens,
            landing_tokens: *landing_tokens,
            minimum_tokens: *minimum_tokens,
        },
        CompactOutcome::NoProgress {
            strategy,
            effective,
            trigger,
            tokens_before,
            tokens_after,
            summary: _,
        } => CompactionEvent::NoProgress {
            strategy: format!("{strategy:?}"),
            effective: format!("{effective:?}"),
            trigger: compact_trigger_name(*trigger).to_string(),
            tokens_before: *tokens_before,
            tokens_after: *tokens_after,
        },
    }
}

/// Whether the idle cache-TTL timer should ask for compaction.
///
/// Pure, so the timing rule can be tested without a clock: `true` when there
/// has been a request, the session has been idle for at least `wake_after`,
/// and the timer has not already asked for *this* idle window (its last
/// request predates the last time the timer fired).
#[must_use]
fn cache_ttl_timer_should_request(
    last_request: Option<Instant>,
    last_fired: Option<Instant>,
    wake_after: Duration,
) -> bool {
    let Some(last) = last_request else {
        return false;
    };
    if last.elapsed() < wake_after {
        return false;
    }
    last_fired.is_none_or(|fired| fired < last)
}

/// A running cache-TTL compaction timer.
///
/// Dropping the handle stops the timer; the session that owns the engine keeps
/// it alive for as long as the engine should watch its cache.
#[derive(Debug)]
pub struct CacheTtlTimer {
    cancel: Arc<AtomicBool>,
    handle: tokio::task::JoinHandle<()>,
}

impl Drop for CacheTtlTimer {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::SeqCst);
        self.handle.abort();
    }
}

/// The longest gap between attempts to re-ask an unavailable provider.
pub const UNAVAILABLE_RETRY_CEILING: std::time::Duration = std::time::Duration::from_secs(80);

/// The gap production uses before re-asking an unavailable provider.
pub const UNAVAILABLE_RETRY_BASE: std::time::Duration = std::time::Duration::from_secs(5);

/// Whether the session holds model work worth preserving.
///
/// A session whose only message is the prompt has nothing an outage can
/// destroy, so there is no reason to spend retries on it: the caller can start
/// over for free. Once an assistant turn or a tool result exists, ending the
/// run discards that work — which is what this whole path is about.
fn session_holds_work(messages: &[crate::types::Message]) -> bool {
    messages.iter().any(|message| {
        matches!(
            message.role,
            crate::types::Role::Assistant | crate::types::Role::Tool
        )
    })
}

/// How many times one request is retried after the provider says its input
/// does not fit.
///
/// Each retry is preceded by a compaction, and a compaction may not remove
/// anything — so the retries are bounded separately from the recovery budget,
/// which only spends an attempt when the pass made progress. Two is enough:
/// one pass learns the real window, the second compacts to it.
const MAX_CONTEXT_OVERFLOW_RETRIES: u32 = 2;

/// How many times a turn that produced nothing while truncated is re-asked at
/// a larger output ceiling.
///
/// One. The first re-ask doubles the ceiling (as far as the window allows);
/// a second answer that is still empty says the model cannot finish the step at
/// any ceiling this conversation can carry, and paying twice more to learn the
/// same thing is not worth it.
const MAX_EMPTY_ANSWER_RETRIES: u32 = 1;

// ─── Interrupts ─────────────────────────────────────────────────────────────

/// A way to stop the turn an engine is running, from outside it.
///
/// `QueryEngine::interrupt` used to send an event and nothing else: the event
/// was emitted, nothing listened for it, and the turn ran to completion — so
/// Ctrl+C abandoned the *result* while the work carried on. This handle is
/// what a caller outside the engine (a key handler, a parent task) can hold,
/// and what the turn loop actually looks at.
#[derive(Debug, Clone, Default)]
pub struct InterruptHandle(Arc<std::sync::atomic::AtomicBool>);

impl InterruptHandle {
    /// Ask the running turn to stop at its next safe point.
    pub fn interrupt(&self) {
        self.0.store(true, std::sync::atomic::Ordering::SeqCst);
    }

    /// Whether a stop has been asked for.
    #[must_use]
    pub fn is_interrupted(&self) -> bool {
        self.0.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Clear the request, so the next turn runs.
    pub fn clear(&self) {
        self.0.store(false, std::sync::atomic::Ordering::SeqCst);
    }
}

// ─── Turn counting ──────────────────────────────────────────────────────────

/// A live view of an engine's turn counter, readable after the engine moves.
///
/// The engine is handed to a task for the duration of a turn, so the caller
/// that writes the closing `result` frame no longer holds it. Cloning this
/// handle before the handoff keeps the count visible; it reads the same atomic
/// the engine writes, so it cannot drift.
#[derive(Debug, Clone)]
pub struct TurnCounter(Arc<std::sync::atomic::AtomicU32>);

impl TurnCounter {
    /// A standalone counter starting at `value`.
    ///
    /// Only a test needs this: the production handle always comes from
    /// [`QueryEngine::turn_counter`] and reads the engine's own atomic. A test
    /// that builds a frame for a turn that never finished has no engine — that
    /// is the whole condition being tested — so it would otherwise have to
    /// drive a live turn just to obtain a number.
    #[doc(hidden)]
    #[must_use]
    pub fn testing_at(value: u32) -> Self {
        Self(Arc::new(std::sync::atomic::AtomicU32::new(value)))
    }

    /// The turn number the engine has reached for this session.
    #[must_use]
    pub fn value(&self) -> u32 {
        self.0.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// How many turns were consumed since `self` was captured at `before`.
    #[must_use]
    pub fn consumed_since(&self, before: u32) -> u32 {
        self.value().saturating_sub(before)
    }
}

// ─── QueryEngine ────────────────────────────────────────────────────────────

/// QueryEngine — manages conversation turns with the AI model.
///
/// The engine handles:
/// - Building context from session state
/// - Sending requests to the API
/// - Streaming responses and parsing tool calls
/// - Permission checks before tool execution
/// - Tool execution via the registry
/// - Token budget and cost tracking
/// - Compact/recovery logic
/// - Elicitation requests
#[allow(missing_debug_implementations)]
pub struct QueryEngine {
    /// API client for making requests.
    api_client: Box<dyn ApiClient>,
    /// Model to use for API requests.
    model: ModelId,
    /// Model to retry with, once, when the primary is unavailable.
    ///
    /// After a successful fallback retry the engine keeps using this model for
    /// the rest of the turn and session.
    fallback_model: Option<ModelId>,
    /// Reasoning effort for later requests.
    ///
    /// The engine builds a fresh request context per turn, so a value set
    /// here reaches the wire without rebuilding the client. `None` means the
    /// session chose no level and the provider's default applies.
    reasoning_effort: Option<ReasoningEffort>,
    /// Session state for the current conversation.
    session: SessionState,
    /// Cost tracker for billing, shared so a caller can read it after the
    /// engine has been handed to a task.
    ///
    /// The turn task owns `&mut self` for the duration of a submit, so a plain
    /// field would be unreachable to the REPL — and the frame that reports how
    /// a SIGTERM-ended turn spent its time is exactly the one that needs it.
    cost_tracker: SharedCostTracker,
    /// Whether the running turn has been asked to stop.
    interrupt: InterruptHandle,
    /// Permission engine for tool approval.
    permission_engine: PermissionEngine,
    /// Event sender for streaming events to UI/SDK.
    event_tx: mpsc::UnboundedSender<EngineEvent>,
    /// Current turn number (1-indexed), shared so a caller can read it after
    /// handing the engine to a task. `--max-turns` bounds this counter and the
    /// closing `result` frame reports it, so both must see the same number.
    current_turn: Arc<std::sync::atomic::AtomicU32>,
    /// Denied tool calls from previous turns, injected into next prompt.
    denied_tools: Vec<DeniedToolCall>,
    /// Watches test results so a regression is surfaced to the model.
    test_guard: crate::test_guard::TestGuard,
    /// Finished background jobs that have not yet been reported to the model.
    ///
    /// Shared with whatever supervises the jobs, which is what lets a job that
    /// ends between two tool calls say so on the next request. See
    /// [`crate::job_record::SettledJobs`] for why this is a queue of text.
    settled_jobs: crate::job_record::SettledJobs,
    /// Schema validator for structured output.
    structured_output: Option<StructuredOutputValidator>,
    /// Prompt compiler for system prompt assembly.
    prompt_compiler: PromptCompiler,
    /// Compact configuration.
    compact_config: CompactConfig,
    /// Explicit context-window override chain (settings/experiment included).
    ///
    /// When absent, compaction uses the default resolver (environment, client
    /// data, built-in table). The CLI installs one built from resolved
    /// settings and experiment flags.
    context_window_resolver: Option<ContextWindowResolver>,
    /// The real context window, learned from a provider's overflow error.
    ///
    /// A provider enforces the window itself, and its rejection is the only
    /// authoritative statement of what that window is. When one arrives the
    /// engine records the limit here; from then on thresholds use it instead
    /// of the table or the unknown-model guess. It outlives the turn: the
    /// session already paid for the failed request, and the next turn should
    /// not repeat the mistake.
    learned_context_window: Option<usize>,
    /// Whether a learned window is also written to the client-data file.
    ///
    /// Off by default, on in the product: the engine construction path is also
    /// what unit tests and embedders use, and an engine that writes to the
    /// config home as a side effect of a constructor is a trap — a test suite
    /// would then change the window the next real session starts with. The CLI
    /// turns it on for the sessions it runs, which is where remembering the
    /// window for the next session is the point.
    persist_learned_context_window: bool,
    /// Provider-to-heuristic token ratio learned for this model.
    ///
    /// A live usage report already anchors the current request; this is what
    /// translates budgets before the first report of a session (or after a
    /// compaction reset the anchor), using what earlier sessions observed.
    /// Loaded from the client-data file when persistence is enabled, then
    /// updated from every usable usage report.
    learned_token_ratio: Option<LearnedTokenRatio>,
    /// Hook executor for firing lifecycle hooks.
    ///
    /// Shared rather than owned so a session can hand a clone to a background
    /// observer — the headless `FileChanged` watcher fires through the same
    /// registry while the turn runs.
    hooks: Arc<dyn HookExecutor + Send + Sync>,
    /// Absolute paths a `SessionStart` hook returned in `watchPaths`.
    ///
    /// Merged with the executor's static configuration by
    /// [`watch_paths`](Self::watch_paths).
    session_watch_paths: Vec<String>,
    /// Tool executor for dispatching tool calls.
    tools: Box<dyn ToolExecutor + Send + Sync>,
    /// Handler for elicitation requests.
    elicitation_handler: Box<dyn ElicitationHandler + Send + Sync>,
    /// Optional transcript base path. When set, compact updates the
    /// transcript file on disk by removing old messages and writing a
    /// compact boundary marker.
    transcript_path: Option<PathBuf>,
    /// Usage summary from the most recent model request.
    last_usage: Option<UsageSummary>,
    /// Where the last measured request stood, for token estimation.
    ///
    /// The provider measures the exact request it receives; the next request's
    /// size is that measurement plus an estimate of what was appended since.
    /// Held on the engine because a turn ends between the two, and because a
    /// new turn's history begins with the messages the measurement covered.
    usage_anchor: Option<UsageAnchor>,
    /// Loop detector for detecting repetitive tool call patterns.
    ///
    /// Behind a lock so compaction can clear it from the `&self` methods that
    /// run the compaction path; the detector itself is only touched once per
    /// turn and once per compaction.
    loop_detector: std::sync::Mutex<Option<LoopDetector>>,
    /// Wall-clock budget the model is reminded of, when the caller set one.
    ///
    /// The engine is not what enforces a deadline — the caller's `timeout`
    /// is — but a model that never hears the clock cannot budget. The
    /// reminder is injected between turns, at fixed fractions of the budget.
    time_budget: Option<TimeBudgetClock>,
    /// Deliverables the run owes, watched against the turn budget.
    ///
    /// Set by the caller from the same paths the end-of-run artifact guard
    /// checks, so the model hears about a missing deliverable at the 50 % and
    /// 90 % marks instead of only after the turn budget is spent.
    artifact_watch: Option<ArtifactWatch>,
    /// Last successful response content and usage (for graceful degradation).
    last_successful_response: Option<(String, UsageSummary)>,
    /// Optional team context for multi-agent collaboration.
    ///
    /// Installed by the CLI when `team_collaboration` is on. Each turn reads
    /// its shared notes, in-progress work and recent activity into the request
    /// context. Absent (the default) → no team context is injected.
    team_context: Option<Arc<std::sync::Mutex<crate::team_context::TeamContext>>>,
    /// Execute tool calls while the streaming response is still arriving.
    ///
    /// Off (the default, matching the reference) → calls are assembled during
    /// the stream and executed once it completes. On → `execute_early_tool_call`
    /// runs each completed call while the stream is open.
    streaming_tool_execution: bool,
    /// Ask the lightweight model for a one-line summary of each tool use.
    ///
    /// Off (the default) → `ToolCallStart.summary` is the fixed
    /// `ToolCall::activity_summary()` label. On → the engine emits
    /// [`EngineEvent::ToolUseSummary`] and uses that summary as the label,
    /// falling back to `activity_summary()` when summarization fails.
    tool_use_summaries: bool,
    /// Declare web search and web fetch as tools the *provider* runs.
    ///
    /// Off (the default): the engine advertises only the registry's tools, and
    /// a search is whatever the local `WebSearch` tool does. On: the request
    /// also carries the provider's versioned declarations, and the provider
    /// runs the search inside its own turn. The transport decides whether the
    /// declarations actually go out — an OpenAI-compatible endpoint cannot
    /// express one — so an engine built by an embedder that never calls the
    /// setter stays on the old request shape.
    server_tools: bool,
    /// Tool time executed inside the stream during the turn, in milliseconds.
    ///
    /// With early execution on, a tool call's wall clock overlaps the stream's
    /// own: the provider keeps delivering the rest of the answer while the
    /// tool runs. The streaming wrapper subtracts this from the stream's
    /// elapsed time so `model_ms + tool_ms` stays within the turn.
    early_tool_time: std::time::Duration,
    /// When the turn in progress started, for the wall-clock figure `close_turn`
    /// records alongside the model and tool times.
    turn_started_at: Option<Instant>,
    /// Optional coordinator state for multi-phase workflows.
    coordinator: Option<crate::coordinator::CoordinatorState>,
    /// Optional persistent session memory that survives compaction.
    /// Implemented by `codape-memory`; absent → no memory work happens.
    session_memory: Option<Arc<dyn crate::session_memory::SessionMemoryBackend>>,
    /// Optional compaction backend (the local/remote dual-track seam).
    /// Absent → the built-in local LLM summary path is used.
    compaction_backend: Option<Arc<dyn crate::compaction_backend::CompactionBackend>>,
    /// When the last provider request started, for the prompt-cache TTL
    /// trigger: every request refreshes the cache, so the clock starts there.
    ///
    /// Shared with the cache-TTL timer, which needs the same instant to tell
    /// an idle session from a busy one.
    last_request_at: Arc<Mutex<Option<Instant>>>,
    /// Whether the `SessionStart` hook has run. The engine has no explicit
    /// "the session begins" call, so the session's first turn fires it, once.
    session_started: bool,
    /// Whether the `SessionEnd` hook has already run.
    ///
    /// The session can be closed from more than one place — the interactive
    /// loop's exit, its last headless turn, an interrupt, and the REPL's
    /// shutdown path — and a hook that records the session must run exactly
    /// once, not once per close path.
    session_ended: std::sync::atomic::AtomicBool,
    /// The background prompt-cache TTL timer, once a session has sent a turn
    /// and a TTL is configured. Dropping the engine stops it.
    cache_ttl_timer: Option<CacheTtlTimer>,
    /// A summary computed ahead of the compaction that will spend it.
    ///
    /// Filled by the background pre-generation once the context crosses the
    /// warning line, consumed by the next LLM-summary compaction whose interval
    /// it still describes. Shared because the task that produces it outlives
    /// the call that started it.
    pending_summary: Arc<Mutex<Option<compact::SummaryDigest>>>,
    /// Whether a pre-generation task is already running.
    ///
    /// The warning check runs before every request, several times per turn; a
    /// second task would produce the same summary for the same interval.
    summary_prefetch_in_flight: Arc<AtomicBool>,
    /// Why the background summary could not be produced, for the next
    /// compaction to stop asking for one.
    ///
    /// A provider that refuses a summarization request will refuse it again a
    /// turn later; retrying every turn would spend a request per turn on a
    /// call known to fail.
    summary_prefetch_failure: Arc<Mutex<Option<String>>>,
    /// Maximum output tokens requested from the provider per request.
    ///
    /// Defaults to [`Self::DEFAULT_MAX_TOKENS`]; a session selected with
    /// `--agent` may lower or raise it from the agent definition.
    /// Optional observer for turn state transitions, used by integration tests
    /// and embedders that render the lifecycle.
    transition_observer: Option<TransitionObserver>,
    max_tokens: u32,
    /// Base gap between attempts to re-ask a provider reported unavailable.
    ///
    /// A field rather than the constant so a test can shrink it: the bounded
    /// retry is the behaviour worth proving, and spending real minutes on it
    /// would make the test unrunnable.
    unavailable_retry_base: std::time::Duration,
}

/// A denied tool call that should be summarized in the next turn.
#[derive(Debug, Clone)]
pub struct DeniedToolCall {
    /// Tool name.
    pub name: String,
    /// Reason for denial.
    pub reason: String,
}

/// Error markers that identify the requested model itself as unavailable.
///
/// Deliberately narrow: a transport or authentication failure would fail the
/// same way on another model, so it must not trigger a fallback.
const MODEL_UNAVAILABLE_MARKERS: [&str; 9] = [
    "model_not_found",
    "not_found_error",
    "model not found",
    "unknown model",
    "invalid model",
    "model_not_available",
    "model is not available",
    "unsupported model",
    "overloaded_error",
];

/// Whether an error message says the requested model is unavailable.
#[must_use]
pub fn is_model_unavailable_message(message: &str) -> bool {
    let message = message.to_ascii_lowercase();
    MODEL_UNAVAILABLE_MARKERS
        .iter()
        .any(|marker| message.contains(marker))
}

/// Choose the fallback model for a retry, if `error_message` indicates the
/// primary model itself is unavailable.
///
/// The caller retries at most once: after switching, the primary and fallback
/// are the same model, so this returns `None` for the next failure.
#[must_use]
pub fn fallback_after_model_error(
    primary: &ModelId,
    fallback: Option<&ModelId>,
    error_message: &str,
) -> Option<ModelId> {
    let fallback = fallback?;
    if fallback.0 == primary.0 {
        return None;
    }
    is_model_unavailable_message(error_message).then(|| fallback.clone())
}

/// Normalize a provider content value into a block array.
///
/// A plain string is a single text block; an array is already a block list.
fn content_blocks(value: serde_json::Value) -> Vec<serde_json::Value> {
    match value {
        serde_json::Value::Array(blocks) => blocks,
        serde_json::Value::String(text) => {
            if text.is_empty() {
                Vec::new()
            } else {
                vec![serde_json::json!({"type": "text", "text": text})]
            }
        }
        other => vec![other],
    }
}

/// Prepend a thinking block to an assistant message's content.
fn prepend_thinking_block(block: &ThinkingBlock, content: serde_json::Value) -> serde_json::Value {
    let mut blocks = vec![serde_json::json!({
        "type": "thinking",
        "thinking": &block.thinking,
        "signature": &block.signature,
    })];
    blocks.extend(content_blocks(content));
    serde_json::Value::Array(blocks)
}

/// Append assistant content, merging consecutive assistant messages.
///
/// The engine stores one `Message` per content kind (text, then one per tool
/// call), but a provider turn is a single assistant message whose content is
/// `[thinking, text, tool_use, ...]`.
fn push_assistant_content(out: &mut Vec<(String, serde_json::Value)>, content: serde_json::Value) {
    if let Some((role, existing)) = out.last_mut()
        && role == "assistant"
    {
        let mut blocks = content_blocks(std::mem::take(existing));
        blocks.extend(content_blocks(content));
        *existing = serde_json::Value::Array(blocks);
        return;
    }
    out.push(("assistant".to_string(), content));
}

impl QueryEngine {
    /// Create a new QueryEngine.
    #[must_use]
    pub fn new(
        api_client: Box<dyn ApiClient>,
        model: ModelId,
        session: SessionState,
        mut permission_engine: PermissionEngine,
        event_tx: mpsc::UnboundedSender<EngineEvent>,
    ) -> Self {
        let config = CompactConfig::default();
        let cost_tracker = SharedCostTracker::new(CostTracker::new());
        // The LLM hooks fire inside this engine's permission flow; hand the
        // run's tracker over so their calls are metered with everything else
        // (the audit's P2-4). Hooks that call no model ignore it.
        permission_engine.meter_llm_hooks(cost_tracker.clone());
        Self {
            api_client,
            model,
            fallback_model: None,
            reasoning_effort: None,
            session,
            cost_tracker,
            interrupt: InterruptHandle::default(),
            permission_engine,
            event_tx,
            current_turn: Arc::new(std::sync::atomic::AtomicU32::new(0)),
            denied_tools: Vec::new(),
            test_guard: crate::test_guard::TestGuard::new(),
            settled_jobs: crate::job_record::SettledJobs::new(),
            structured_output: None,
            prompt_compiler: PromptCompiler::new(config),
            compact_config: config,
            context_window_resolver: None,
            learned_context_window: None,
            persist_learned_context_window: false,
            learned_token_ratio: None,
            hooks: Arc::new(NoOpHookExecutor),
            session_watch_paths: Vec::new(),
            tools: Box::new(NoOpToolExecutor),
            elicitation_handler: Box::new(ReplElicitationHandler::default()),
            transcript_path: None,
            last_usage: None,
            usage_anchor: None,
            loop_detector: std::sync::Mutex::new(Some(LoopDetector::new())),
            time_budget: None,
            artifact_watch: None,
            last_successful_response: None,
            team_context: None,
            streaming_tool_execution: false,
            tool_use_summaries: false,
            server_tools: false,
            early_tool_time: std::time::Duration::ZERO,
            turn_started_at: None,
            coordinator: None,
            session_memory: None,
            compaction_backend: None,
            last_request_at: Arc::new(Mutex::new(None)),
            session_started: false,
            session_ended: AtomicBool::new(false),
            cache_ttl_timer: None,
            pending_summary: Arc::new(Mutex::new(None)),
            summary_prefetch_in_flight: Arc::new(AtomicBool::new(false)),
            summary_prefetch_failure: Arc::new(Mutex::new(None)),
            transition_observer: None,
            max_tokens: Self::DEFAULT_MAX_TOKENS,
            unavailable_retry_base: UNAVAILABLE_RETRY_BASE,
        }
    }

    /// The default maximum output tokens per provider request.
    ///
    /// `max_tokens` is a ceiling the provider enforces and the model cannot
    /// see: it is not a target to aim at, it is how much room a single answer
    /// is allowed before it is cut off mid-thought. A turn that only needs a
    /// paragraph still costs a paragraph.
    ///
    /// It used to be 4096. A reasoning model spends that budget on thinking
    /// before it emits anything, so a hard step in a long run could return
    /// `max_tokens` with no text and no tool call at all — a turn that is
    /// discarded, and, when it was the last one, a run reported as `success`.
    /// 32K leaves room for reasoning plus a long tool call while staying well
    /// inside the output ceiling of every model Codape targets, and a 120 s
    /// request timeout still bounds a stream that genuinely runs long.
    pub const DEFAULT_MAX_TOKENS: u32 = 32_768;

    /// Set the elicitation handler.
    /// Replace the client requests are sent through.
    ///
    /// Used when a session picks a provider after construction, and by tests
    /// that need a model which behaves a particular way mid-turn.
    pub fn set_api_client(&mut self, client: Box<dyn ApiClient>) {
        self.api_client = client;
    }

    /// Replace the model used for provider requests.
    ///
    /// Used when a named custom agent selected with `--agent` supplies its own
    /// model, and by tests that need to observe the model a request carried.
    pub fn set_model(&mut self, model: ModelId) {
        self.model = model;
    }

    /// The model used for provider requests.
    #[must_use]
    pub const fn model(&self) -> &ModelId {
        &self.model
    }

    /// Replace the reasoning effort stamped on every later request.
    ///
    /// `None` clears it, which is what an unset `--effort` means: the request
    /// carries no thinking configuration and the provider's default applies.
    ///
    /// The effort travels on [`RequestContext`] rather than the client, so this
    /// takes effect on the next request even when the client was built before
    /// it — which is exactly the case for a session that started without
    /// `--effort`.
    pub const fn set_reasoning_effort(&mut self, effort: Option<ReasoningEffort>) {
        self.reasoning_effort = effort;
    }

    /// The reasoning effort later requests will carry.
    #[must_use]
    pub const fn reasoning_effort(&self) -> Option<ReasoningEffort> {
        self.reasoning_effort
    }

    /// Configure the one-retry fallback model (`--fallback-model`).
    ///
    /// The engine retries the same request with this model when the primary
    /// model is unavailable, and then continues the turn and session on it.
    pub fn set_fallback_model(&mut self, fallback: Option<ModelId>) {
        self.fallback_model = fallback;
    }

    /// The configured fallback model, if any.
    #[must_use]
    pub const fn fallback_model(&self) -> Option<&ModelId> {
        self.fallback_model.as_ref()
    }

    /// Replace the elicitation handler — how the engine asks the person a
    /// question mid-turn.
    pub fn set_elicitation_handler(&mut self, handler: Box<dyn ElicitationHandler + Send + Sync>) {
        self.elicitation_handler = handler;
    }

    /// Observe every turn state transition.
    ///
    /// The callback runs on the turn's thread after each legal or illegal
    /// `transition_to` and after `terminate`. It is a diagnostic surface: the
    /// engine does not wait for it and must not be mutated from it.
    pub fn set_transition_observer(&mut self, observer: TransitionObserver) {
        self.transition_observer = Some(observer);
    }

    /// Set the hook executor for lifecycle hooks.
    ///
    /// The executor is shared (`Arc`) so an observer outside the turn — the
    /// headless `FileChanged` watcher — can fire through the same registry.
    pub fn set_hooks(&mut self, hooks: Arc<dyn HookExecutor + Send + Sync>) {
        self.hooks = hooks;
    }

    /// A clone of the installed hook executor.
    ///
    /// Used by the session to fire `FileChanged` from a watcher task while the
    /// turn owns the engine exclusively.
    #[must_use]
    pub fn hook_executor(&self) -> Arc<dyn HookExecutor + Send + Sync> {
        Arc::clone(&self.hooks)
    }

    /// Absolute paths a `FileChanged` hook should observe.
    ///
    /// Merges the static `watch` configuration on the installed hooks with any
    /// `watchPaths` a `SessionStart` hook returned. Relative paths never reach
    /// this list: both sources reject them at parse time.
    #[must_use]
    pub fn watch_paths(&self) -> Vec<String> {
        let mut paths = self.hooks.watch_paths();
        paths.extend(self.session_watch_paths.iter().cloned());
        // Preserve first-seen order while dropping duplicates.
        let mut seen = std::collections::HashSet::new();
        paths.retain(|path| seen.insert(path.clone()));
        paths
    }

    /// Set the tool executor for tool call dispatch.
    pub fn set_tool_executor(&mut self, tools: Box<dyn ToolExecutor + Send + Sync>) {
        self.tools = tools;
        // File tools open a handle and hand its real path back here before
        // using it. If that path is not the one the pre-dispatch check saw, it
        // is checked again; the pre-dispatch path alone is a TOCTOU snapshot.
        let checker = self.permission_engine.checker();
        let verifier: crate::tool_executor::PathVerifier = Arc::new(move |tool, paths| {
            let subjects: Vec<crate::permissions::RuleSubject> = paths
                .iter()
                .map(|path| {
                    crate::permissions::RuleSubject::single(path.to_string_lossy().to_string())
                })
                .collect();
            let checker = checker.lock().unwrap();
            match checker.check_with_subjects(tool, &subjects, None) {
                crate::permissions::PermissionResult::Allow
                | crate::permissions::PermissionResult::AllowForPath { .. } => Ok(()),
                other => Err(format!(
                    "the opened path differs from the permission-checked path and is not                      allowed: {other:?}"
                )),
            }
        });
        self.tools.set_path_verifier(Some(verifier));
    }

    /// The inbox finished background jobs announce themselves through.
    ///
    /// The session hands the same handle to whatever supervises the jobs (the
    /// tool dispatcher, via `ToolContext.extra`). The engine drains it at the
    /// start of every request and pushes what it finds as a system message, so
    /// a job that ends between two tool calls is reported on the next one.
    #[must_use]
    pub fn settled_jobs(&self) -> crate::job_record::SettledJobs {
        self.settled_jobs.clone()
    }

    /// Set the loop detector for detecting repetitive tool call patterns.
    ///
    /// Pass `None` to disable loop detection.
    pub fn set_loop_detector(&mut self, detector: Option<LoopDetector>) {
        *self
            .loop_detector
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = detector;
    }

    /// Start a wall-clock budget the model is told about between turns.
    ///
    /// The engine does not enforce the deadline — the caller's `timeout` does.
    /// This only makes the clock visible to the model, because a run that
    /// cannot see how much time is left cannot decide when to stop exploring
    /// and write the deliverable.
    pub const fn set_time_budget(&mut self, started: std::time::Instant, budget: Duration) {
        self.time_budget = Some(crate::limits::TimeBudgetClock::new(started, budget));
    }

    /// The next budget reminder to hand the model, if one is due.
    ///
    /// Milestones fire once each and are reported on the turn boundary after
    /// they pass, so a long tool call does not delay or repeat them.
    fn take_time_budget_reminder(&mut self) -> Option<String> {
        self.time_budget.as_mut()?.next_reminder()
    }

    /// Register the deliverable paths a run owes.
    ///
    /// Pass the same paths the caller's end-of-run artifact guard checks. With
    /// a turn budget set, the model is reminded between turns at the 50 % and
    /// 90 % marks while any of them is still missing; without required paths
    /// or without a budget this stays silent.
    pub fn set_required_artifacts(&mut self, paths: Vec<PathBuf>) {
        if paths.is_empty() {
            self.artifact_watch = None;
            return;
        }
        // Re-registering the same paths is not a new watch: a continuation
        // submit (the artifact guard) calls this again, and resetting the
        // milestones would re-announce 50 % instead of advancing to 90 %.
        self.artifact_watch = match self.artifact_watch.take() {
            Some(watch) if watch.paths == paths => Some(watch),
            _ => Some(ArtifactWatch {
                paths,
                announced: [false; 2],
            }),
        };
    }

    /// Set the transcript base path for persisting compact boundaries.
    ///
    /// When set, compact recovery will update the transcript file on disk
    /// by removing old messages and writing a compact boundary marker.
    pub fn set_transcript_path(&mut self, path: PathBuf) {
        self.transcript_path = Some(path);
    }

    /// Stop persisting compaction results.
    pub fn clear_transcript_path(&mut self) {
        self.transcript_path = None;
    }

    /// The transcript directory compaction uses, if one is configured.
    #[must_use]
    pub fn transcript_path(&self) -> Option<&std::path::Path> {
        self.transcript_path.as_deref()
    }

    /// Attach a persistent session-memory backend.
    ///
    /// When set (and `CompactConfig::session_memory_enabled`), compaction
    /// refreshes the memory document and injects it alongside the summary.
    pub fn set_session_memory(
        &mut self,
        backend: Arc<dyn crate::session_memory::SessionMemoryBackend>,
    ) {
        self.session_memory = Some(backend);
    }

    /// Attach a compaction backend (the local/remote dual-track seam).
    ///
    /// When set, compaction consults this backend for the summary step
    /// before falling back to the built-in local LLM path; on backend error
    /// or an empty summary the built-in path (then rules) still runs. No
    /// backend attached (the default) → behavior unchanged.
    pub fn set_compaction_backend(
        &mut self,
        backend: Arc<dyn crate::compaction_backend::CompactionBackend>,
    ) {
        self.compaction_backend = Some(backend);
    }

    /// Replace the compaction configuration (thresholds, reserves, retries).
    pub const fn set_compact_config(&mut self, config: CompactConfig) {
        self.compact_config = config;
    }

    /// Install a context-window override chain that includes settings and
    /// experiment values.
    ///
    /// The CLI builds this from the resolved `Settings` and `FeatureFlags`;
    /// without it the engine still honors the environment, client-data file,
    /// and built-in table.
    pub fn set_context_window_resolver(&mut self, resolver: ContextWindowResolver) {
        self.context_window_resolver = Some(resolver);
    }

    /// Whether facts learned from a provider are also read from and written
    /// to the client-data files, for the next session to find.
    ///
    /// Covers both the context window a rejection taught and the
    /// provider-to-heuristic token ratio usage reports teach. Disabled by
    /// default; the CLI enables it. While disabled both are still learned for
    /// the running session, and the config home is never touched — which is
    /// what keeps a test run from changing the window or ratio the next real
    /// session starts with.
    pub fn set_persist_learned_context_window(&mut self, persist: bool) {
        self.persist_learned_context_window = persist;
        if persist && self.learned_token_ratio.is_none() {
            self.learned_token_ratio = TokenRatioStore::load_client_data().resolve(&self.model.0);
        }
    }

    /// Compaction thresholds for this engine's model and override chain.
    ///
    /// A window learned from a provider's overflow error beats every other
    /// source: it is the one value the provider itself stated. Anything else
    /// is resolved through the override chain (env → settings → client data →
    /// experiment → built-in table → unknown guess), and the source travels
    /// with the value so the blocked line is only enforced on a real one.
    fn compact_thresholds(&self) -> compact::CompactThresholds {
        if let Some(window) = self.learned_context_window {
            return compact::CompactThresholds::resolve_detailed(
                &self.compact_config,
                crate::types::ResolvedContextWindow::new(
                    window,
                    crate::types::ContextWindowSource::Experiment,
                ),
            );
        }
        self.context_window_resolver.as_ref().map_or_else(
            || compact::CompactThresholds::resolve(&self.model, &self.compact_config),
            |resolver| {
                compact::CompactThresholds::resolve_with(
                    &self.model,
                    &self.compact_config,
                    resolver,
                )
            },
        )
    }

    /// The context window this engine is currently working against.
    #[must_use]
    pub fn context_window(&self) -> crate::types::ResolvedContextWindow {
        if let Some(window) = self.learned_context_window {
            return crate::types::ResolvedContextWindow::new(
                window,
                crate::types::ContextWindowSource::Experiment,
            );
        }
        self.context_window_resolver.as_ref().map_or_else(
            || {
                crate::types::ContextWindowResolver::from_env_and_client_data()
                    .resolve_detailed(&self.model.0)
            },
            |resolver| resolver.resolve_detailed(&self.model.0),
        )
    }

    /// Record a window the provider stated, so the rest of the session uses it.
    ///
    /// Also writes it to the client-data file (see
    /// `persist_learned_context_window`), so the next session does not have to
    /// be rejected once to learn the same thing.
    pub fn learn_context_window(&mut self, window: usize) {
        // Two guards against a misread message teaching nonsense:
        // a real window is at least 4096 tokens (a smaller "window" is a
        // status code or a fragment of prose), and a lesson may only shrink
        // the learned value — the size a provider just rejected is not the
        // window, and taking the larger number re-inflated it after every
        // overflow.
        const MIN_PLAUSIBLE_WINDOW: usize = 4096;
        if window < MIN_PLAUSIBLE_WINDOW {
            tracing::debug!(
                window,
                "not learning a context window below the plausible minimum"
            );
            return;
        }
        if self
            .learned_context_window
            .is_some_and(|previous| window >= previous)
        {
            return;
        }
        tracing::info!(
            model = %self.model.0,
            previous = ?self.context_window(),
            learned = window,
            "provider reported the real context window"
        );
        self.learned_context_window = Some(window);
        self.persist_window_override(window);
    }

    /// Remember a learned window for the next session.
    ///
    /// A provider that rejects a request has already cost the session that
    /// request; making the next one pay for the same lesson is the whole
    /// complaint this answers. The write goes to the client-data file, which
    /// sits below settings and the environment — an explicit window in either
    /// still wins, and the user's settings file is never edited.
    fn persist_window_override(&self, window: usize) {
        if !self.persist_learned_context_window {
            return;
        }
        if let Err(error) = crate::types::ContextWindowOverrides::remember_provider_window(
            &self.model.0,
            window,
            &crate::types::context_window_client_data_path(),
        ) {
            tracing::warn!(
                model = %self.model.0,
                %error,
                "could not remember the learned context window; this session still uses it"
            );
        }
    }

    /// Fold one provider-vs-heuristic observation into the learned ratio.
    ///
    /// The in-memory ratio always updates; writing it to the client-data file
    /// only happens when persistence is enabled, under the same rule as the
    /// learned window. A failed write is a warning: the session keeps using
    /// the ratio it just learned.
    fn remember_token_ratio(&mut self, sample: LearnedTokenRatio) {
        self.learned_token_ratio
            .get_or_insert_with(LearnedTokenRatio::default)
            .merge(sample);
        let ratio = self.learned_token_ratio.unwrap_or(sample).ratio();
        tracing::debug!(
            model = %self.model.0,
            ratio,
            samples = self.learned_token_ratio.map_or(0, |r| r.samples),
            "learned the provider-to-heuristic token ratio"
        );
        if !self.persist_learned_context_window {
            return;
        }
        match TokenRatioStore::remember_token_ratio(
            &self.model.0,
            sample,
            &crate::types::token_ratio_client_data_path(),
        ) {
            Ok(updated) => self.learned_token_ratio = Some(updated),
            Err(error) => tracing::warn!(
                model = %self.model.0,
                %error,
                "could not remember the learned token ratio; this session still uses it"
            ),
        }
    }

    /// Raise the window estimate to a lower bound an accepted request proved.
    ///
    /// A provider accepts a request only when its input plus the requested
    /// output fits the window, so an accepted request proves
    /// `window >= prompt_tokens + max_tokens`. That is weaker than the exact
    /// value an overflow error states, but it is the only evidence available
    /// before one, and it moves the guess in the safe direction: a window
    /// that is too small costs context, one that is too large loses the
    /// conversation.
    ///
    /// The estimate only ever rises here. A configured window that is larger
    /// than the bound stays in charge; learning only overtakes it when
    /// accepted requests prove the configured value was too small.
    fn raise_context_window_lower_bound(&mut self, lower_bound: usize) {
        let current = self.context_window().tokens;
        if lower_bound <= current {
            return;
        }
        tracing::info!(
            model = %self.model.0,
            previous = current,
            learned = lower_bound,
            "an accepted request raised the context-window lower bound"
        );
        self.learned_context_window = Some(lower_bound);
        self.persist_window_override(lower_bound);
    }

    /// Refresh the session-memory document at compaction time and return the
    /// summary text with the memory injected.
    ///
    /// No backend attached (or disabled in config) → returns the summary
    /// unchanged with zero extra LLM calls, which keeps existing mock tests
    /// structurally unaffected. On any LLM or backend failure the summary is
    /// returned unchanged — compaction always succeeds, and stale memory is
    /// never injected as if current.
    async fn refresh_session_memory(&self, summary_text: &str, summary_input: &[String]) -> String {
        let Some(backend) = self
            .session_memory
            .as_ref()
            .filter(|_| self.compact_config.session_memory_enabled)
        else {
            return summary_text.to_string();
        };

        let excerpt = summary_input.join("\n\n");
        let session_id = self.session.session_id.to_string();
        let current = backend.load_memory(&session_id).await.unwrap_or_default();

        // Metered like the turn's main requests: this is an LLM call inside
        // a sub-engine whose own tracker is thrown away (the audit's P2-4).
        let metered = MeteredClient::new(self.api_client.clone_box(), self.cost_tracker.clone());
        let update = if current.trim().is_empty() {
            crate::prompts::create_session_memory(&metered, &excerpt).await
        } else {
            crate::prompts::update_session_memory(&metered, &current, &excerpt).await
        };

        match update {
            Ok(updated) if !updated.trim().is_empty() => {
                backend.save_memory(&session_id, &updated).await;
                format!("{summary_text}\n\n<session_memory>\n{updated}\n</session_memory>")
            }
            Ok(_) => {
                tracing::warn!("SessionMemory: update produced empty content — skipping injection");
                summary_text.to_string()
            }
            Err(e) => {
                tracing::warn!("SessionMemory: update failed ({e}) — skipping injection");
                summary_text.to_string()
            }
        }
    }

    /// Micro-compact parameters derived from `CompactConfig`.
    const fn micro_params(&self) -> compact::MicroCompactParams {
        compact::MicroCompactParams {
            keep_recent: 5,
            min_result_tokens: self.compact_config.micro_min_result_tokens,
            head_tokens: self.compact_config.micro_head_tokens,
            tail_tokens: self.compact_config.micro_tail_tokens,
        }
    }

    /// Set the team context for multi-agent collaboration.
    ///
    /// Installed by the CLI when `team_collaboration` is on. The engine reads
    /// the context in `Self::build_context` and injects its shared notes,
    /// in-progress work and recent activity into the request each turn.
    pub fn set_team_context(
        &mut self,
        context: Arc<std::sync::Mutex<crate::team_context::TeamContext>>,
    ) {
        self.team_context = Some(context);
    }

    /// The installed team context, if any.
    #[must_use]
    pub const fn team_context(
        &self,
    ) -> Option<&Arc<std::sync::Mutex<crate::team_context::TeamContext>>> {
        self.team_context.as_ref()
    }

    /// Execute tool calls while the response stream is still arriving.
    ///
    /// Set by the CLI from `streaming_tool_execution`. Off (the default,
    /// matching the reference) assembles calls during the stream and executes
    /// them after it completes.
    pub const fn set_streaming_tool_execution(&mut self, enabled: bool) {
        self.streaming_tool_execution = enabled;
    }

    /// Whether tool calls execute as they arrive in a streamed response.
    #[must_use]
    pub const fn streaming_tool_execution(&self) -> bool {
        self.streaming_tool_execution
    }

    /// Ask the lightweight model for a one-line summary of each tool use.
    ///
    /// Set by the CLI from `tool_use_summaries`. Off leaves the fixed
    /// `ToolCall::activity_summary()` label byte-for-byte unchanged.
    pub const fn set_tool_use_summaries(&mut self, enabled: bool) {
        self.tool_use_summaries = enabled;
    }

    /// Whether the light model summarizes each tool use.
    #[must_use]
    pub const fn tool_use_summaries(&self) -> bool {
        self.tool_use_summaries
    }

    /// Declare web search and web fetch as tools the provider runs itself.
    ///
    /// Set by the CLI from `server_tools`. Off (the default) keeps every tool
    /// local; on adds the provider's versioned declarations to each request,
    /// but only when the transport says it can carry them — see
    /// [`ApiClient::supports_server_tools`]. A session that asked for them and
    /// got a transport that cannot carry them is told so here, once, rather
    /// than searching locally and never mentioning the flag did nothing.
    pub fn set_server_tools(&mut self, enabled: bool) {
        self.server_tools = enabled;
        if enabled && !self.api_client.supports_server_tools() {
            tracing::warn!(
                "server_tools is on but this endpoint cannot run provider-side tools; \
                 web search stays local"
            );
            eprintln!(
                "warning: 'server_tools' is on, but this endpoint has no provider-side tools; \
                 web search stays local"
            );
        }
    }

    /// Whether provider-run tools are declared when the transport allows it.
    #[must_use]
    pub const fn server_tools(&self) -> bool {
        self.server_tools
    }

    /// Whether this session's requests actually carry provider-run tools.
    ///
    /// Both halves have to hold. It is what decides whether the local web
    /// tools are superseded too: retiring them for a declaration that is
    /// never sent would leave the session with no search at all.
    #[must_use]
    pub fn declares_server_tools(&self) -> bool {
        self.server_tools && self.api_client.supports_server_tools()
    }

    /// The tools a request advertises.
    ///
    /// The registry's own list, plus the provider-run declarations when the
    /// flag is on and the transport can express them. A name the registry
    /// already advertises is never declared twice: a duplicate would be
    /// rejected outright, and the local tool is the one the session can
    /// actually run.
    fn request_tools(&self) -> Vec<ToolInfo> {
        let mut tools = self.tools.list_tools();
        if self.declares_server_tools() {
            for (name, tool_type) in PROVIDER_RUN_TOOLS {
                if tools.iter().all(|tool| tool.name != *name) {
                    tools.push(ToolInfo::server(*name, *tool_type));
                }
            }
        }
        tools
    }

    /// Replace the current session state.
    pub fn set_session(&mut self, session: SessionState) {
        self.session = session;
    }

    /// Get the permission checker (shared, for mode changes).
    #[must_use]
    pub fn permission_checker(&self) -> Arc<std::sync::Mutex<PermissionChecker>> {
        self.permission_engine.checker()
    }

    /// The permission engine, to install the per-call pieces a session owns.
    ///
    /// A rule exemption is a property of a *call* — the same Artifact tool
    /// refuses a whole-tool allow rule for a publish and honours it for a read
    /// — and the engine is where the call's arguments are, so the resolver has
    /// to be installed here rather than copied into the checker's table.
    pub const fn permission_engine_mut(&mut self) -> &mut PermissionEngine {
        &mut self.permission_engine
    }

    /// Configure the confirmation bus used for interactive permission prompts.
    pub fn set_confirmation_bus(&mut self, bus: ConfirmationBus) {
        self.permission_engine.set_confirmation_bus(bus);
    }

    /// Disable interactive confirmation bus routing.
    pub fn clear_confirmation_bus(&mut self) {
        self.permission_engine.clear_confirmation_bus();
    }

    /// Set the coordinator state for multi-phase workflows.
    pub fn set_coordinator(&mut self, coordinator: crate::coordinator::CoordinatorState) {
        self.coordinator = Some(coordinator);
    }

    /// The installed coordinator state, if any.
    ///
    /// Installed by the CLI when `coordinator_mode` is on, which is what makes
    /// the engine's per-turn phase advance run.
    #[must_use]
    pub const fn coordinator(&self) -> Option<&crate::coordinator::CoordinatorState> {
        self.coordinator.as_ref()
    }

    /// Prefer the snip strategy as soon as compaction is warranted.
    ///
    /// Set by the CLI when `history_snip` is on. Off leaves strategy selection
    /// byte-for-byte identical to the pre-flag behaviour.
    pub const fn set_history_snip(&mut self, enabled: bool) {
        self.compact_config.prefer_snip = enabled;
    }

    /// Whether compaction prefers the snip strategy as soon as it is warranted.
    #[must_use]
    pub const fn history_snip(&self) -> bool {
        self.compact_config.prefer_snip
    }

    /// Set the structured output validator from a JSON schema.
    pub fn set_structured_output(&mut self, schema: serde_json::Value) {
        self.structured_output = Some(StructuredOutputValidator::new(schema));
    }

    /// Recover orphaned permission requests from disk and emit them as
    /// `EngineEvent::PermissionRequest` so the UI can surface them.
    pub fn recover_orphaned_permissions(&mut self) {
        let Ok(requests) = self.permission_engine.recover_orphaned() else {
            return;
        };
        for req in requests {
            let _ = self.event_tx.send(EngineEvent::PermissionRequest {
                id: req.id,
                tool: req.tool_name,
                args: req.arguments.parse().unwrap_or(serde_json::Value::Null),
            });
        }
    }

    /// Forget the turn history the loop detector has seen.
    ///
    /// Called after compaction, which replaces the messages the model sees
    /// with a summary: a repeat judged against turns that are no longer in the
    /// context is not a loop. The detector then judges the context the model
    /// actually has.
    fn reset_loop_history(&self) {
        let mut guard = self
            .loop_detector
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(detector) = guard.as_mut() {
            detector.clear();
        }
    }

    /// How many turns the loop detector is holding, for tests.
    #[cfg(test)]
    fn loop_history_len(&self) -> Option<usize> {
        self.loop_detector
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .map(LoopDetector::len)
    }

    /// Take the drift detector's pending warning, if one fired.
    ///
    /// The drift detector watches Bash commands for "same script, drifting
    /// parameters" loops that exact-repeat fingerprints cannot see; its
    /// warning is a reminder, not a terminal reason, and is injected at the
    /// turn boundary like the artifact reminder.
    fn take_drift_warning(&self) -> Option<String> {
        self.loop_detector
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_mut()
            .and_then(LoopDetector::take_drift_warning)
    }

    /// Record tool calls from a turn and check for loops.
    ///
    /// Returns `Some(TerminalReason::LoopDetected)` if a loop is detected.
    fn record_and_check_loop(
        &self,
        tool_calls: &[PendingToolCall],
        results: &[ToolResult],
    ) -> Option<TerminalReason> {
        let mut guard = self
            .loop_detector
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let detector = guard.as_mut()?;

        let calls: Vec<ToolCall> = tool_calls
            .iter()
            .map(|c| ToolCall {
                id: c.id.clone(),
                name: c.name.clone(),
                input: c.input.clone(),
            })
            .collect();

        if calls.is_empty() {
            detector.record_empty_turn();
        } else {
            // The answers are part of the turn: a poll that returns a different
            // status each time is progress, not a loop.
            detector.record_turn_with_results(&calls, results);
        }

        match detector.check() {
            LoopDetection::Ok => None,
            LoopDetection::LoopDetected {
                period,
                repetitions,
                description,
            } => {
                tracing::warn!("Loop detected: {description}");
                Some(TerminalReason::LoopDetected {
                    period,
                    repetitions,
                })
            }
        }
    }

    /// Compact session messages by keeping only the first user message
    /// and the most recent `keep_recent_turns` turns.
    ///
    /// Returns the compact result including how many tokens were removed
    /// and whether a boundary was inserted.
    pub fn compact_session_messages(&mut self, keep_recent_turns: usize) -> CompactResult {
        let result = compact::reactive_compact(&self.session.messages, keep_recent_turns);
        self.session.messages.clone_from(&result.messages);
        result
    }

    /// Handle an elicitation request using the configured elicitation handler.
    ///
    /// Transitions the turn to `AwaitElicitation`, sends the elicitation via
    /// the handler, and stores the response.
    async fn handle_elicitation(
        &self,
        turn: &mut TurnRuntime,
        request_id: String,
        message: String,
    ) -> ElicitationResult {
        turn.transition_to(TurnState::AwaitElicitation);

        // Emit elicitation event
        let _ = self.event_tx.send(EngineEvent::ElicitationRequest {
            id: request_id.clone(),
            message: message.clone(),
        });

        // The `Elicitation` hook runs with the question, before it is asked.
        let mut ctx = std::collections::HashMap::new();
        ctx.insert("elicitation_id".to_string(), request_id.clone());
        ctx.insert("message".to_string(), message.clone());
        let hook_result = self
            .fire_hook(hook_events::ELICITATION, &request_id, &ctx)
            .await;
        if !hook_result.errors.is_empty() {
            tracing::warn!("Elicitation hook errors: {:?}", hook_result.errors);
        }

        // Use the elicitation handler
        let question = crate::elicitation::ElicitationQuestion {
            question: message,
            header: "Query".into(),
            options: vec![
                crate::elicitation::ElicitationOption {
                    label: "Continue".into(),
                    description: "Proceed with the current approach".into(),
                },
                crate::elicitation::ElicitationOption {
                    label: "Clarify".into(),
                    description: "Provide additional clarification".into(),
                },
            ],
            multi_select: false,
        };

        let result = self.elicitation_handler.request(vec![question]).await;

        // The `ElicitationResult` hook sees what came back, before it is
        // stored on the turn.
        let mut ctx = std::collections::HashMap::new();
        ctx.insert("elicitation_id".to_string(), request_id.clone());
        ctx.insert(
            "outcome".to_string(),
            match &result {
                ElicitationResult::Responded(_) => "responded",
                ElicitationResult::Cancelled => "cancelled",
                ElicitationResult::TimedOut => "timed_out",
            }
            .to_string(),
        );
        if let ElicitationResult::Responded(resp) = &result
            && let Some(answer) = resp
                .other_text
                .clone()
                .or_else(|| resp.selected.first().cloned())
        {
            ctx.insert("response".to_string(), answer);
        }
        let hook_result = self
            .fire_hook(hook_events::ELICITATION_RESULT, &request_id, &ctx)
            .await;
        if !hook_result.errors.is_empty() {
            tracing::warn!("ElicitationResult hook errors: {:?}", hook_result.errors);
        }

        // Store the response
        match &result {
            ElicitationResult::Responded(resp) => {
                turn.pending_elicitation = Some(ResolvedElicitation {
                    request_id,
                    response: resp
                        .other_text
                        .clone()
                        .or_else(|| resp.selected.first().cloned()),
                });
            }
            ElicitationResult::Cancelled | ElicitationResult::TimedOut => {
                turn.pending_elicitation = Some(ResolvedElicitation {
                    request_id,
                    response: None,
                });
            }
        }

        result
    }

    /// Fire a hook event and return the result.
    async fn fire_hook(
        &self,
        event_name: &str,
        input: &str,
        context: &std::collections::HashMap<String, String>,
    ) -> HookFireResult {
        let result = self.hooks.fire_hook(event_name, input, context).await;
        // A mod's UI is a snapshot the host can render without the runtime.
        // Only a non-empty tree is worth an event; an empty one would make
        // every ordinary hook look like it wanted to draw something.
        if !result.ui.is_empty() {
            let _ = self.event_tx.send(EngineEvent::ModUi(result.ui.clone()));
        }
        // Panels are a different contract: the host keeps them, so a call that
        // asked for a change must be reported even when it drew no block.
        if !result.panel_updates.is_empty() {
            let _ = self
                .event_tx
                .send(EngineEvent::ModPanel(result.panel_updates.clone()));
        }
        result
    }

    /// Fire a lifecycle hook on behalf of the session that owns this engine.
    ///
    /// Some lifecycle events are not part of a turn. The REPL owns their
    /// triggers — `/init` is the product's setup action, and the settings
    /// watcher reports files that changed — but only the engine owns the hook
    /// executor. This is the supported bridge: the caller passes the event's
    /// wire name (from `HookEvent::as_str`) plus the input and context the
    /// hook should see, and receives the same aggregate the engine's own
    /// firing sites read.
    pub async fn fire_lifecycle_hook(
        &self,
        event_name: &str,
        input: &str,
        context: &std::collections::HashMap<String, String>,
    ) -> HookFireResult {
        self.fire_hook(event_name, input, context).await
    }

    /// Run the stop hooks, and enter the state that names them.
    ///
    /// `TurnState::StopHooks` was declared and never entered, and `Stop` was
    /// one of the hook events nothing fired — the same gap seen from two
    /// sides. The state is real now, and the hook fires in it: this is the
    /// last point at which a hook can say something about the turn before it
    /// is closed.
    async fn run_stop_hooks(&self, turn: &mut TurnRuntime, turn_number: u32, stop_reason: &str) {
        turn.transition_to(TurnState::StopHooks);

        let mut ctx = std::collections::HashMap::new();
        ctx.insert("turn_number".to_string(), turn_number.to_string());
        ctx.insert("stop_reason".to_string(), stop_reason.to_string());
        let result = self
            .fire_hook(hook_events::STOP, &format!("turn_{turn_number}"), &ctx)
            .await;
        if !result.errors.is_empty() {
            tracing::warn!("Stop hook errors: {:?}", result.errors);
        }
    }

    /// Fire the TurnEnd hook.
    async fn fire_turn_end_hook(&self, turn_number: u32, stop_reason: &str) -> HookFireResult {
        let mut ctx = std::collections::HashMap::new();
        ctx.insert("turn_number".to_string(), turn_number.to_string());
        ctx.insert("stop_reason".to_string(), stop_reason.to_string());
        self.fire_hook(hook_events::TURN_END, &format!("turn_{turn_number}"), &ctx)
            .await
    }

    /// Fire `SessionStart`, once, before the session's first turn.
    ///
    /// The engine has no explicit "the session begins" call — a session is
    /// this engine plus the prompts submitted to it — so the first turn is the
    /// earliest honest point at which a session hook can run. Its partner,
    /// `SessionEnd`, has no such problem: it runs when the session is over,
    /// which a host knows before it returns.
    async fn fire_session_start_hook(&mut self) {
        if self.session_started {
            return;
        }
        self.session_started = true;
        let session_id = self.session.session_id.to_string();
        let mut ctx = std::collections::HashMap::new();
        ctx.insert("session_id".to_string(), session_id.clone());
        ctx.insert("cwd".to_string(), self.session.cwd.display().to_string());
        let result = self
            .fire_hook(hook_events::SESSION_START, &session_id, &ctx)
            .await;
        if !result.errors.is_empty() {
            tracing::warn!("SessionStart hook errors: {:?}", result.errors);
        }
        self.session_watch_paths.extend(result.watch_paths);
        let mut seen = std::collections::HashSet::new();
        self.session_watch_paths
            .retain(|path| seen.insert(path.clone()));
    }

    /// Fire `SessionStart` now, before the first turn.
    ///
    /// The engine fires it lazily on the first turn. A workload that must
    /// know the hook's `watchPaths` before that turn starts — the headless
    /// `FileChanged` watcher — calls this explicitly; the lazy call then
    /// becomes a no-op. Firing twice is not observable because of the
    /// `session_started` latch.
    pub async fn ensure_session_started(&mut self) {
        self.fire_session_start_hook().await;
    }

    /// Fire `SessionEnd`, once, when the session is over.
    ///
    /// This is the only hook that runs after the last turn, so it is where a
    /// session-wide record is written. `reason` says how the session closed —
    /// `completed`, `interrupted`, `error` — because a hook that files a run
    /// needs to tell a finished session from an abandoned one.
    ///
    /// Closing from several places is the point: the interactive exit, a
    /// headless run's last turn, and an interrupt all call this, and the
    /// `session_ended` latch makes the second and later calls no-ops. Without
    /// that, a hook that appends a record would write one per close path.
    pub async fn fire_session_end_hook(&self, reason: &str) {
        if self
            .session_ended
            .swap(true, std::sync::atomic::Ordering::SeqCst)
        {
            return;
        }
        let session_id = self.session.session_id.to_string();
        let mut ctx = std::collections::HashMap::new();
        ctx.insert("session_id".to_string(), session_id.clone());
        ctx.insert("cwd".to_string(), self.session.cwd.display().to_string());
        ctx.insert("reason".to_string(), reason.to_string());
        ctx.insert("turns".to_string(), self.current_turn().to_string());
        // The reason is also the hook's `input`, because that is the only
        // free-form field a `command` hook receives on stdin — exactly how
        // `SessionStart` passes its session id. A hook that files a run reads
        // it from there; `turns` and `cwd` stay in the context map, which the
        // executor and an embedder can see.
        let result = self.fire_hook(hook_events::SESSION_END, reason, &ctx).await;
        if !result.errors.is_empty() {
            tracing::warn!("SessionEnd hook errors: {:?}", result.errors);
        }
    }

    /// Set the JSON schema for structured output validation.
    pub fn set_structured_output_schema(&mut self, schema: serde_json::Value) {
        self.structured_output = Some(StructuredOutputValidator::new(schema));
    }

    /// Get the denied tool calls summary.
    #[must_use]
    pub fn denied_tools(&self) -> &[DeniedToolCall] {
        &self.denied_tools
    }

    /// Clear denied tool calls (called after they've been injected).
    pub fn clear_denied_tools(&mut self) {
        self.denied_tools.clear();
    }

    /// Get the usage summary recorded for the most recent request.
    #[must_use]
    pub const fn last_usage(&self) -> Option<UsageSummary> {
        self.last_usage
    }

    /// Append the turn's attached images to the session, right after the user
    /// text they belong to.
    ///
    /// Each image is its own `MessageContent::Image` message so that every
    /// reader of text stays untouched; [`Self::provider_messages`] merges them
    /// back into the user turn. The model sees the text and the pictures as
    /// one message, which is what a screenshot plus "what is wrong here"
    /// means.
    fn attach_turn_images(&mut self, options: &SubmitOptions) {
        for image in &options.attached_images {
            self.session.messages.push(Message {
                role: crate::types::Role::User,
                content: crate::types::MessageContent::Image(image.clone()),
            });
        }
    }

    /// Submit a user message and run the full turn loop.
    ///
    /// This is the main entry point for conversation turns. It will:
    /// 1. Add the user message to the session
    /// 2. Build context (system prompts, memory, etc.)
    /// 3. Send to API and stream response
    /// 4. Execute any tool calls (with permission checks)
    /// 5. Evaluate continuation
    /// 6. Repeat until done or max_turns reached
    pub async fn submit(
        &mut self,
        prompt: String,
        options: SubmitOptions,
    ) -> Result<TerminalReason, String> {
        let budget = if options.task_budget_tokens > 0 {
            let mut budget = TokenBudget::with_defaults();
            budget.thresholds.max_tokens_per_session = options.task_budget_tokens;
            budget
        } else {
            TokenBudget::with_defaults()
        };

        let mut turn = TurnRuntime::new(budget);
        turn.agent_id = options.agent_id.clone();
        turn.transition_observer = self.transition_observer.clone();
        turn.transition_observer = self.transition_observer.clone();
        let mut turn_number = self.current_turn.load(std::sync::atomic::Ordering::SeqCst) + 1;
        let mut last_reason = TerminalReason::Completed;
        let mut provider_resumes: u32 = 0;
        // Consecutive outages are what the bound is about: a turn that gets an
        // answer resets the allowance, so a long run that meets one flaky
        // minute early on can still ride out a second one later.
        let mut unavailable_retries: u32 = 0;

        // A session that sits idle still has a cache to keep warm; the timer
        // asks for compaction when the TTL is nearly up.
        self.ensure_cache_ttl_timer();
        // The session's first turn is where `SessionStart` fires: the engine
        // has no earlier hook-capable point.
        self.fire_session_start_hook().await;

        // Add user message
        self.session.messages.push(Message::user(prompt.clone()));
        self.attach_turn_images(&options);

        // Main turn loop
        // A request that arrives after an interrupt is a fresh one.
        self.interrupt.clear();

        loop {
            if let crate::limits::LimitVerdict::Stop(reason) =
                crate::limits::Limits::from_options(options.max_turns, options.max_budget_usd)
                    .turn_entry(turn_number)
            {
                turn.terminate(reason);
                break;
            }

            self.cost_tracker.start_turn();
            turn.reset();

            // The model has no clock of its own: hand it the budget at the
            // milestones. The message is part of the next request, so the
            // model reads it before deciding what this turn should be.
            if let Some(reminder) = self.take_time_budget_reminder() {
                self.session.messages.push(Message::user(reminder));
            }
            // Same boundary, different budget: a run that owes deliverables
            // and has spent half its turns without writing them hears about
            // it here rather than only after the budget is gone.
            if let Some(watch) = self.artifact_watch.as_mut()
                && let Some(reminder) = watch.reminder(turn_number, options.max_turns)
            {
                self.session.messages.push(Message::user(reminder));
            }
            // The drift detector's warning belongs on the same boundary: a
            // measurement that keeps being re-run with new parameters hears
            // about it here rather than only after the budget is gone.
            if let Some(warning) = self.take_drift_warning() {
                self.session.messages.push(Message::user(warning));
            }

            // Execute the turn
            match self.execute_turn(&mut turn, &options, turn_number).await {
                Ok(reason) => {
                    self.current_turn
                        .store(turn_number, std::sync::atomic::Ordering::SeqCst);
                    last_reason = reason.clone();
                    // The provider answered: whatever outage allowance was
                    // spent is over. `execute_turn` reports a failed request as
                    // an `Err`, so an `Ok` here is always a real answer.
                    unavailable_retries = 0;

                    // An interrupt that arrived while this turn was running —
                    // during a tool, most often — ends the run here rather
                    // than starting another turn.
                    if self.interrupt.is_interrupted() {
                        turn.terminate(TerminalReason::UserInterrupted);
                        last_reason = TerminalReason::UserInterrupted;
                        break;
                    }

                    // Advance coordinator phase if present
                    if let Some(ref mut coordinator) = self.coordinator {
                        let summary = format!("Turn {turn_number}: {reason}");
                        let _ = coordinator.advance(&summary);
                    }

                    let last_is_tool_result = self
                        .session
                        .messages
                        .last()
                        .is_some_and(|m| matches!(m.role, crate::types::Role::Tool));
                    let step = next_loop_step(&reason, last_is_tool_result, provider_resumes);
                    // Update only after deciding the step: the cap is checked
                    // against the number of resumes that have already run.
                    track_provider_resumes(&reason, &mut provider_resumes);
                    match step {
                        LoopStep::Continue => {
                            turn_number += 1;
                        }
                        LoopStep::Break(reason) => {
                            last_reason = reason;
                            break;
                        }
                    }
                }
                // The error says which kind it is; the loop does not read the
                // message to find out. A failed request still ended a turn:
                // close it through the same hooks and bookkeeping as any
                // other, with no usage because nothing was billed.
                Err(error) => {
                    let reason = error.terminal_reason();
                    let stop_reason = match &error {
                        TurnError::ApiUnavailable { .. } => "api_unavailable",
                        TurnError::ContextOverflow { .. } => "context_overflow",
                        TurnError::Fatal { .. } => "error",
                    };
                    // An outage is the connection's verdict, not the work's.
                    // Decide before closing: the closing path is the same
                    // either way, and a retry is a new attempt at the same
                    // request rather than a new kind of ending.
                    let retry_outage = matches!(error, TurnError::ApiUnavailable { .. })
                        && unavailable_retries < MAX_UNAVAILABLE_RETRIES
                        && session_holds_work(&self.session.messages);
                    let _ = self
                        .finish_turn(
                            &mut turn,
                            turn_number,
                            stop_reason,
                            &UsageSummary::default(),
                            &[],
                            reason.clone(),
                        )
                        .await;
                    self.current_turn
                        .store(turn_number, std::sync::atomic::Ordering::SeqCst);
                    if retry_outage {
                        let delay = unavailable_retry_delay(
                            self.unavailable_retry_base,
                            unavailable_retries,
                        );
                        unavailable_retries += 1;
                        tracing::warn!(
                            retry = unavailable_retries,
                            max = MAX_UNAVAILABLE_RETRIES,
                            ?delay,
                            "provider unavailable — re-asking rather than ending the run"
                        );
                        let _ = self.event_tx.send(EngineEvent::Notification {
                            message: format!(
                                "The AI service is temporarily unavailable; retrying this \
                                 request ({unavailable_retries}/{MAX_UNAVAILABLE_RETRIES}) \
                                 instead of ending the session."
                            ),
                        });
                        self.wait_out_outage(delay).await;
                        turn_number += 1;
                        continue;
                    }
                    return match error {
                        TurnError::ApiUnavailable { .. } | TurnError::ContextOverflow { .. } => {
                            Ok(reason)
                        }
                        TurnError::Fatal { message } => Err(message),
                    };
                }
            }

            if turn.state.is_terminal()
                && let Some(reason) = turn.terminal_reason.take()
            {
                return Ok(reason);
            }
        }

        if !turn.state.is_terminal() {
            turn.terminate(last_reason.clone());
        }
        Ok(turn.terminal_reason.unwrap_or(last_reason))
    }

    /// Wait out a provider outage before re-asking.
    ///
    /// It only sleeps. An interrupt during the wait is not swallowed here: the
    /// wait returns, the loop is re-entered, and the interrupt check at the top
    /// of it is what ends the run.
    async fn wait_out_outage(&self, delay: std::time::Duration) {
        tracing::debug!(?delay, "waiting out a provider outage");
        tokio::time::sleep(delay).await;
    }

    /// Submit a user message and run the full turn loop using streaming API.
    ///
    /// This is the streaming variant — tokens are emitted as they arrive,
    /// and tool calls are assembled incrementally during the stream.
    pub async fn submit_streaming(
        &mut self,
        prompt: String,
        options: SubmitOptions,
    ) -> Result<TerminalReason, String> {
        let budget = if options.task_budget_tokens > 0 {
            let mut budget = TokenBudget::with_defaults();
            budget.thresholds.max_tokens_per_session = options.task_budget_tokens;
            budget
        } else {
            TokenBudget::with_defaults()
        };

        let mut turn = TurnRuntime::new(budget);
        turn.agent_id = options.agent_id.clone();
        let mut turn_number = self.current_turn.load(std::sync::atomic::Ordering::SeqCst) + 1;
        let mut last_reason = TerminalReason::Completed;
        let mut provider_resumes: u32 = 0;
        // Consecutive outages bound the retry allowance; an answer resets it.
        let mut unavailable_retries: u32 = 0;

        // A session that sits idle still has a cache to keep warm; the timer
        // asks for compaction when the TTL is nearly up.
        self.ensure_cache_ttl_timer();
        // The session's first turn is where `SessionStart` fires: the engine
        // has no earlier hook-capable point.
        self.fire_session_start_hook().await;

        // Add user message
        self.session.messages.push(Message::user(prompt.clone()));
        self.attach_turn_images(&options);

        // Main turn loop
        // A request that arrives after an interrupt is a fresh one.
        self.interrupt.clear();

        loop {
            if let crate::limits::LimitVerdict::Stop(reason) =
                crate::limits::Limits::from_options(options.max_turns, options.max_budget_usd)
                    .turn_entry(turn_number)
            {
                turn.terminate(reason);
                break;
            }

            self.cost_tracker.start_turn();
            turn.reset();

            // The model has no clock of its own: hand it the budget at the
            // milestones. The message is part of the next request, so the
            // model reads it before deciding what this turn should be.
            if let Some(reminder) = self.take_time_budget_reminder() {
                self.session.messages.push(Message::user(reminder));
            }
            // Same boundary, different budget: a run that owes deliverables
            // and has spent half its turns without writing them hears about
            // it here rather than only after the budget is gone.
            if let Some(watch) = self.artifact_watch.as_mut()
                && let Some(reminder) = watch.reminder(turn_number, options.max_turns)
            {
                self.session.messages.push(Message::user(reminder));
            }
            // The drift detector's warning belongs on the same boundary: a
            // measurement that keeps being re-run with new parameters hears
            // about it here rather than only after the budget is gone.
            if let Some(warning) = self.take_drift_warning() {
                self.session.messages.push(Message::user(warning));
            }

            // Execute the turn using streaming
            match self
                .execute_turn_streaming(&mut turn, &options, turn_number)
                .await
            {
                Ok(reason) => {
                    self.current_turn
                        .store(turn_number, std::sync::atomic::Ordering::SeqCst);
                    last_reason = reason.clone();
                    // The provider answered: whatever outage allowance was
                    // spent is over.
                    unavailable_retries = 0;

                    // A turn that was interrupted ends here rather than
                    // continuing into the work it was about to do.
                    if self.interrupt.is_interrupted() {
                        turn.terminate(TerminalReason::UserInterrupted);
                        last_reason = TerminalReason::UserInterrupted;
                        break;
                    }

                    // Advance coordinator phase if present
                    if let Some(ref mut coordinator) = self.coordinator {
                        let summary = format!("Turn {turn_number}: {reason}");
                        let _ = coordinator.advance(&summary);
                    }

                    let last_is_tool_result = self
                        .session
                        .messages
                        .last()
                        .is_some_and(|m| matches!(m.role, crate::types::Role::Tool));
                    let step = next_loop_step(&reason, last_is_tool_result, provider_resumes);
                    // Update only after deciding the step: the cap is checked
                    // against the number of resumes that have already run.
                    track_provider_resumes(&reason, &mut provider_resumes);
                    match step {
                        LoopStep::Continue => {
                            turn_number += 1;
                        }
                        LoopStep::Break(reason) => {
                            last_reason = reason;
                            break;
                        }
                    }
                }
                // The error says which kind it is; the loop does not read the
                // message to find out. As in `submit`, a failed request still
                // closes the turn through Stop/TurnEnd and the cost and loop
                // bookkeeping, with zero usage.
                Err(error) => {
                    let reason = error.terminal_reason();
                    let stop_reason = match &error {
                        TurnError::ApiUnavailable { .. } => "api_unavailable",
                        TurnError::ContextOverflow { .. } => "context_overflow",
                        TurnError::Fatal { .. } => "error",
                    };
                    // Same decision as the non-streaming loop: an outage is
                    // about the connection, so re-ask rather than discard the
                    // session, bounded, and only when there is work to lose.
                    let retry_outage = matches!(error, TurnError::ApiUnavailable { .. })
                        && unavailable_retries < MAX_UNAVAILABLE_RETRIES
                        && session_holds_work(&self.session.messages);
                    let _ = self
                        .finish_turn(
                            &mut turn,
                            turn_number,
                            stop_reason,
                            &UsageSummary::default(),
                            &[],
                            reason.clone(),
                        )
                        .await;
                    self.current_turn
                        .store(turn_number, std::sync::atomic::Ordering::SeqCst);
                    if retry_outage {
                        let delay = unavailable_retry_delay(
                            self.unavailable_retry_base,
                            unavailable_retries,
                        );
                        unavailable_retries += 1;
                        tracing::warn!(
                            retry = unavailable_retries,
                            max = MAX_UNAVAILABLE_RETRIES,
                            ?delay,
                            "provider unavailable — re-asking rather than ending the run"
                        );
                        let _ = self.event_tx.send(EngineEvent::Notification {
                            message: format!(
                                "The AI service is temporarily unavailable; retrying this \
                                 request ({unavailable_retries}/{MAX_UNAVAILABLE_RETRIES}) \
                                 instead of ending the session."
                            ),
                        });
                        self.wait_out_outage(delay).await;
                        turn_number += 1;
                        continue;
                    }
                    return match error {
                        TurnError::ApiUnavailable { .. } | TurnError::ContextOverflow { .. } => {
                            Ok(reason)
                        }
                        TurnError::Fatal { message } => Err(message),
                    };
                }
            }

            if turn.state.is_terminal()
                && let Some(reason) = turn.terminal_reason.take()
            {
                return Ok(reason);
            }
        }

        if !turn.state.is_terminal() {
            turn.terminate(last_reason.clone());
        }
        Ok(turn.terminal_reason.unwrap_or(last_reason))
    }

    /// Close a turn: stop hooks, finalize, cost, turn-end hook, loop check.
    ///
    /// Both turn paths end here, and they had drifted apart: the streaming one
    /// passed a hardcoded `"end_turn"` as the reason and never reported a
    /// truncated answer as [`TerminalReason::TokenLimitStop`], so a response
    /// the model ran out of room for looked exactly like a finished turn.
    /// Returns a reason when the loop detector has had enough.
    async fn close_turn(
        &mut self,
        turn: &mut TurnRuntime,
        turn_number: u32,
        stop_reason: &str,
        usage: &UsageSummary,
        pending_for_loop: &[PendingToolCall],
    ) -> Option<TerminalReason> {
        self.run_stop_hooks(turn, turn_number, stop_reason).await;
        turn.transition_to(TurnState::Finalize);
        self.cost_tracker.end_turn(turn_number, usage, &self.model);
        if let Some(started) = self.turn_started_at.take() {
            tracing::debug!(
                turn = turn_number,
                wall_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
                model_ms = self.cost_tracker.current_turn_timing().0,
                tool_ms = self.cost_tracker.current_turn_timing().1,
                stop_reason,
                "turn timing"
            );
        }
        self.sync_session_accounting();
        let _ = self.fire_turn_end_hook(turn_number, stop_reason).await;

        // A provider-paused turn is not an empty turn. The model answered and
        // the provider asked for the same request again; recording that as a
        // tool-call-free turn would let the loop detector call a legitimate
        // pause a repetition and end the run after three of them.
        if matches!(classify_stop_reason(stop_reason), StopDisposition::Resume) {
            return None;
        }

        // The results belong to the calls of this turn, not to earlier turns
        // whose calls happen to share a direction.
        let pending_ids: std::collections::HashSet<&str> = pending_for_loop
            .iter()
            .map(|call| call.id.as_str())
            .collect();
        let results: Vec<ToolResult> = turn
            .messages
            .iter()
            .filter_map(|message| match &message.content {
                crate::types::MessageContent::ToolResult(result)
                    if pending_ids.contains(result.tool_call_id.as_str()) =>
                {
                    Some(result.clone())
                }
                _ => None,
            })
            .collect();
        self.record_and_check_loop(pending_for_loop, &results)
    }

    /// Close a turn that ends for a reason other than how the model stopped.
    ///
    /// Budget exhaustion, recovery failure, a pre-submit hook stop, and an
    /// outright request failure used to return straight out of the turn loop —
    /// `turn.terminate(...)` and a `return` — without running the Stop/TurnEnd
    /// hooks, the cost bookkeeping, or the loop check every model-ended turn
    /// goes through. They now take the same closing path and terminate
    /// afterwards. Request failures pass zero usage because nothing was billed.
    ///
    /// A loop the detector reports takes precedence over the reason passed in:
    /// it is the more specific diagnosis of why the run must end.
    async fn finish_turn(
        &mut self,
        turn: &mut TurnRuntime,
        turn_number: u32,
        stop_reason: &str,
        usage: &UsageSummary,
        pending_for_loop: &[PendingToolCall],
        reason: TerminalReason,
    ) -> TerminalReason {
        let detected = self
            .close_turn(turn, turn_number, stop_reason, usage, pending_for_loop)
            .await;
        let reason = detected.unwrap_or(reason);
        turn.terminate(reason.clone());
        reason
    }

    /// The reason a closed turn reports, given how the model stopped and
    /// whether the turn produced anything.
    ///
    /// A paused turn reports [`TerminalReason::Resume`] rather than
    /// `Completed`: both are "not an error", but only one of them tells the
    /// loop to send the request again.
    ///
    /// `produced` is only consulted for a `max_tokens` stop. It used to be
    /// dropped here, which is why a response that spent its whole ceiling on
    /// thinking reached the host indistinguishable from an answer that was
    /// merely cut short.
    #[must_use]
    fn reason_for(stop_reason: &str, produced: bool) -> TerminalReason {
        if stop_reason_eq(stop_reason, "max_tokens") {
            TerminalReason::TokenLimitStop { produced }
        } else if matches!(classify_stop_reason(stop_reason), StopDisposition::Resume) {
            TerminalReason::Resume
        } else {
            TerminalReason::Completed
        }
    }

    /// Execute a single tool call immediately during streaming.
    ///
    /// Runs the full validation pipeline (allowed_tools_override, PreToolUse
    /// hook, PermissionEngine) and executes the tool if allowed.
    ///
    /// - `Ok(Some(result))` — the tool was executed, denied, or resolved after
    ///   user interaction.
    /// - `Ok(None)` — reserved for a deferred call with no immediate result.
    async fn execute_early_tool_call(
        &mut self,
        turn: &mut TurnRuntime,
        call: ToolCall,
        options: &SubmitOptions,
    ) -> Result<Option<ToolResult>, String> {
        // The interrupt may have arrived while the previous early call was
        // running: no further side effects once the person has asked to stop.
        // The call stays deferred, where the same check records it as an
        // interrupted result instead of running it.
        if self.interrupt.is_interrupted() {
            return Ok(None);
        }
        // 1. allowed_tools_override
        if let Some(ref allowed) = options.allowed_tools_override
            && !allowed.iter().any(|t| t.eq_ignore_ascii_case(&call.name))
        {
            self.denied_tools.push(DeniedToolCall {
                name: call.name.clone(),
                reason: "tool is not in the allowed tools override".to_string(),
            });
            let result = ToolResult {
                tool_call_id: call.id.clone(),
                output: format!(
                    "tool '{}' blocked: not in allowed tools override",
                    call.name
                ),
                is_error: true,
                images: Vec::new(),
            };
            let _ = self.event_tx.send(EngineEvent::ToolCallEnd {
                id: call.id.clone(),
                result: result.clone(),
            });
            return Ok(Some(result));
        }

        // 2. PreToolUse hook
        let mut ctx = std::collections::HashMap::new();
        ctx.insert("tool_call_id".to_string(), call.id.clone());
        ctx.insert("tool_input".to_string(), call.input.to_string());
        let pre_hook = self
            .fire_hook(hook_events::PRE_TOOL_USE, &call.name, &ctx)
            .await;
        if pre_hook.stop {
            self.denied_tools.push(DeniedToolCall {
                name: call.name.clone(),
                reason: "pre-use hook stopped execution".to_string(),
            });
            let result = ToolResult {
                tool_call_id: call.id.clone(),
                output: "tool execution stopped by hook".to_string(),
                is_error: true,
                images: Vec::new(),
            };
            let _ = self.event_tx.send(EngineEvent::ToolCallEnd {
                id: call.id.clone(),
                result: result.clone(),
            });
            return Ok(Some(result));
        }

        // `tool_use_summaries` asks the lightweight model for a one-line
        // label. Failure (including no usable client) falls back to the
        // deterministic activity summary, so a turn never fails over a label.
        let summary = self.tool_use_summary(&call.name, &call.input).await;
        if self.tool_use_summaries {
            let _ = self.event_tx.send(EngineEvent::ToolUseSummary {
                id: call.id.clone(),
                name: call.name.clone(),
                summary: summary.clone(),
            });
        }
        let _ = self.event_tx.send(EngineEvent::ToolCallStart {
            id: call.id.clone(),
            name: call.name.clone(),
            summary,
            input: Some(call.input.clone()),
        });

        // 3. Permission check
        let subjects = self.tools.rule_subjects(&call.name, &call.input);
        self.tools.note_permission_subjects(&call.id, &subjects);
        let (_request, perm_result) = self
            .permission_engine
            .evaluate_with_subjects(
                &call.name,
                call.input.to_string(),
                None,
                crate::tool_scheduler::permission_context_for(turn.agent_id.as_deref(), &call.id),
                subjects,
            )
            .await
            .map_err(|e| format!("permission check failed: {e}"))?;

        match perm_result {
            PermissionResult::Allow | PermissionResult::AllowForPath { .. } => {
                let outcome = self.tools.execute(&call.id, &call.name, &call.input).await;
                let mut result = outcome.result;

                let mut ctx = std::collections::HashMap::new();
                ctx.insert("tool_call_id".to_string(), call.id.clone());
                ctx.insert("tool_input".to_string(), call.input.to_string());
                ctx.insert(
                    "tool_output_len".to_string(),
                    result.output.len().to_string(),
                );
                let post_result = self
                    .fire_hook(hook_events::POST_TOOL_USE, &call.name, &ctx)
                    .await;
                if !post_result.errors.is_empty() {
                    tracing::warn!(
                        "PostToolUse hook errors for {}: {:?}",
                        call.name,
                        post_result.errors
                    );
                }
                // A PostToolUse hook's `updatedToolOutput` replaces what the
                // model sees.
                if let Some(updated) = post_result.updated_tool_output {
                    result.output = updated;
                }

                let _ = self.event_tx.send(EngineEvent::ToolCallEnd {
                    id: call.id.clone(),
                    result: result.clone(),
                });
                Ok(Some(result))
            }
            PermissionResult::Ask { reason } => {
                let _ = self.event_tx.send(EngineEvent::PermissionRequest {
                    id: call.id.clone(),
                    tool: call.name.clone(),
                    args: call.input.clone(),
                });
                self.denied_tools.push(DeniedToolCall {
                    name: call.name.clone(),
                    reason: reason.clone(),
                });
                let result = ToolResult {
                    tool_call_id: call.id.clone(),
                    output: crate::permissions::PermissionResult::unapproved_tool_message(
                        &call.name, &reason,
                    ),
                    is_error: true,
                    images: Vec::new(),
                };
                let mut ctx = std::collections::HashMap::new();
                ctx.insert("tool_call_id".to_string(), call.id.clone());
                ctx.insert("tool_input".to_string(), call.input.to_string());
                ctx.insert("reason".to_string(), reason.clone());
                let fail_result = self
                    .fire_hook(hook_events::POST_TOOL_USE_FAILURE, &call.name, &ctx)
                    .await;
                if !fail_result.errors.is_empty() {
                    tracing::warn!(
                        "PostToolUseFailure hook errors for {}: {:?}",
                        call.name,
                        fail_result.errors
                    );
                }
                let _ = self.event_tx.send(EngineEvent::ToolCallEnd {
                    id: call.id.clone(),
                    result: result.clone(),
                });
                Ok(Some(result))
            }
            PermissionResult::Deny { reason } => {
                self.denied_tools.push(DeniedToolCall {
                    name: call.name.clone(),
                    reason: reason.clone(),
                });
                // The reason is the only thing that tells the model what to
                // do differently.
                let result = ToolResult {
                    tool_call_id: call.id.clone(),
                    output: format!("tool '{}' denied: {reason}", call.name),
                    is_error: true,
                    images: Vec::new(),
                };
                let mut ctx = std::collections::HashMap::new();
                ctx.insert("tool_call_id".to_string(), call.id.clone());
                ctx.insert("tool_input".to_string(), call.input.to_string());
                ctx.insert("reason".to_string(), reason.clone());
                let fail_result = self
                    .fire_hook(hook_events::POST_TOOL_USE_FAILURE, &call.name, &ctx)
                    .await;
                if !fail_result.errors.is_empty() {
                    tracing::warn!(
                        "PostToolUseFailure hook errors for {}: {:?}",
                        call.name,
                        fail_result.errors
                    );
                }
                let _ = self.event_tx.send(EngineEvent::ToolCallEnd {
                    id: call.id.clone(),
                    result: result.clone(),
                });
                Ok(Some(result))
            }
            PermissionResult::Elevated { reason } => {
                let elevation_id = format!("elev_{}", call.id);
                let _ = self.event_tx.send(EngineEvent::ElevationRequest {
                    id: elevation_id.clone(),
                    tool: call.name.clone(),
                    reason: reason.clone(),
                });
                turn.pending_elevation = Some(PendingElevation {
                    tool_call_id: call.id,
                    tool_name: call.name,
                    input: call.input,
                    request_id: elevation_id,
                    reason,
                });
                self.resolve_pending_elevation(turn).await
            }
        }
    }

    /// Produce a display label for one tool call.
    ///
    /// With `tool_use_summaries` on, asks the lightweight model for a
    /// one-line description. Any failure — an unavailable client, an API
    /// error, or an empty response — falls back to
    /// [`ToolCall::activity_summary`](crate::types::ToolCall::activity_summary).
    /// This method never returns an error: a summary is a display nicety and
    /// must not fail the turn.
    async fn tool_use_summary(&self, name: &str, input: &serde_json::Value) -> String {
        let fallback = crate::types::ToolCall::summarize_activity(name, input);
        if !self.tool_use_summaries {
            return fallback;
        }
        // Metered like the turn's main requests: this summary is billed to
        // the person even though it is not part of any turn (the audit's
        // P2-4).
        let metered = MeteredClient::new(self.api_client.clone_box(), self.cost_tracker.clone());
        match crate::prompts::generate_tool_use_summary(&metered, name, input).await {
            Ok(summary) if !summary.is_empty() => summary,
            Ok(_) => fallback,
            Err(error) => {
                tracing::debug!(
                    %error,
                    tool = name,
                    "tool use summary unavailable; using activity summary"
                );
                fallback
            }
        }
    }

    /// Charge one early tool call's time to the turn and to the stream.
    ///
    /// Both books are needed: the tracker's `tool_ms` is what the turn spent
    /// on tools, and `early_tool_time` is how much of the *stream's* wall clock
    /// that same work occupied, so the streaming wrapper can subtract it and
    /// leave `model_ms` measuring only waiting for the provider.
    fn note_early_tool_time(&mut self, elapsed: std::time::Duration) {
        self.cost_tracker.record_tool_time(elapsed);
        self.early_tool_time = self.early_tool_time.saturating_add(elapsed);
    }

    /// Execute pending tool calls with permission checks.
    async fn execute_tool_calls(
        &mut self,
        turn: &mut TurnRuntime,
        options: &SubmitOptions,
    ) -> Result<Vec<ToolResult>, String> {
        // An interrupt that arrived while the model was answering stops the
        // tools as well: the person asked for this to end, not for one more
        // batch of edits to land.
        if self.interrupt.is_interrupted() {
            return Ok(turn
                .pending_tool_calls
                .iter()
                .map(|call| ToolResult {
                    tool_call_id: call.id.clone(),
                    output: "the turn was interrupted".to_string(),
                    is_error: true,
                    images: Vec::new(),
                })
                .collect());
        }

        // Generate labels before the scheduler emits `ToolCallStart`, so the
        // start event and the preceding `ToolUseSummary` agree. When the flag
        // is off this loop is skipped and the scheduler falls back to its
        // deterministic activity summary.
        let mut summaries = std::collections::HashMap::new();
        if self.tool_use_summaries {
            for call in &turn.pending_tool_calls {
                let summary = self.tool_use_summary(&call.name, &call.input).await;
                let _ = self.event_tx.send(EngineEvent::ToolUseSummary {
                    id: call.id.clone(),
                    name: call.name.clone(),
                    summary: summary.clone(),
                });
                summaries.insert(call.id.clone(), summary);
            }
        }

        // The batch runs after the stream has closed, so this time is the
        // turn's tool time and nothing else's — no stream overlap to net out.
        let batch_started = Instant::now();
        let outcome = tool_scheduler::run_tool_calls(
            &turn.pending_tool_calls,
            self.tools.as_ref(),
            &mut self.permission_engine,
            self.hooks.as_ref(),
            options,
            &self.event_tx,
            &mut self.denied_tools,
            &summaries,
        )
        .await;
        self.cost_tracker.record_tool_time(batch_started.elapsed());
        let outcome = outcome?;

        let mut results = outcome.results;
        for elevation in outcome.pending_elevations {
            let tool_call_id = elevation.tool_call_id.clone();
            turn.pending_elevation = Some(elevation);
            if let Some(result) = self.resolve_pending_elevation(turn).await?
                && let Some(slot) = results
                    .iter_mut()
                    .find(|result| result.tool_call_id == tool_call_id)
            {
                *slot = result;
            }
        }
        // Read the batch before the call list is cleared: a test command's
        // failure count is what lets the next turn say a previously green
        // test went red.
        self.test_guard.observe(&turn.pending_tool_calls, &results);
        turn.pending_tool_calls.clear();
        self.tools.clear_permission_subjects();
        Ok(results)
    }

    /// Ask the interactive frontend for an elevation decision, then resolve it.
    ///
    /// The confirmation bus is the same channel used by ordinary permission
    /// prompts. Keeping the wait inside the engine is important: `submit` and
    /// `submit_streaming` own the [`TurnRuntime`], so an external UI cannot call
    /// [`Self::resolve_elevation`] while a query is running.
    async fn resolve_pending_elevation(
        &mut self,
        turn: &mut TurnRuntime,
    ) -> Result<Option<ToolResult>, String> {
        let Some(elevation) = turn.pending_elevation.clone() else {
            return Ok(None);
        };

        let response = if let Some(bus) = self.permission_engine.confirmation_bus() {
            let previous_state = turn.state;
            turn.transition_to(TurnState::AwaitPermission);
            let response = bus
                .request(ConfirmationRequest {
                    id: elevation.request_id.clone(),
                    tool_name: elevation.tool_name.clone(),
                    arguments: elevation.input.to_string(),
                    path: None,
                    reason: elevation.reason.clone(),
                    allow_session: false,
                    context: HashMap::new(),
                })
                .await;
            turn.transition_to(previous_state);
            response
        } else {
            None
        };

        match response {
            Some(ConfirmationResponse::Approved | ConfirmationResponse::ApproveSession) => {
                self.resolve_elevation(turn, true).await
            }
            Some(ConfirmationResponse::Denied) => self.resolve_elevation(turn, false).await,
            None => Ok(self.abandon_pending_elevation(turn)),
        }
    }

    /// Finish an elevation that could not be presented to a user.
    ///
    /// A missing or closed confirmation channel is not a denial by the user.
    /// Return that distinction to the model instead of leaving the tool call
    /// pending forever or recording a fabricated refusal.
    fn abandon_pending_elevation(&self, turn: &mut TurnRuntime) -> Option<ToolResult> {
        let elevation = turn.pending_elevation.take()?;
        let result = ToolResult {
            tool_call_id: elevation.tool_call_id.clone(),
            output: PermissionResult::unapproved_tool_message(
                &elevation.tool_name,
                &elevation.reason,
            ),
            is_error: true,
            images: Vec::new(),
        };
        let _ = self.event_tx.send(EngineEvent::ToolCallEnd {
            id: elevation.tool_call_id,
            result: result.clone(),
        });
        Some(result)
    }

    /// Resolve a pending elevation request and retry the tool call with elevated permissions.
    ///
    /// After the user approves elevation, this temporarily grants bypass-level
    /// permissions for the specific tool call and re-executes it.
    pub async fn resolve_elevation(
        &mut self,
        turn: &mut TurnRuntime,
        approved: bool,
    ) -> Result<Option<ToolResult>, String> {
        let Some(elevation) = turn.pending_elevation.take() else {
            return Ok(None);
        };

        if !approved {
            // User denied elevation — treat as permanent denial
            self.denied_tools.push(DeniedToolCall {
                name: elevation.tool_name.clone(),
                reason: "elevation denied by user".to_string(),
            });
            let result = ToolResult {
                tool_call_id: elevation.tool_call_id.clone(),
                output: format!("tool '{}' elevation denied", elevation.tool_name),
                is_error: true,
                images: Vec::new(),
            };
            let _ = self.event_tx.send(EngineEvent::ToolCallEnd {
                id: elevation.tool_call_id,
                result: result.clone(),
            });
            return Ok(Some(result));
        }

        // Temporarily switch to BypassPermissions for the elevated call
        let checker = self.permission_engine.checker();
        let prev_mode = {
            let mut c = checker.lock().unwrap();
            let prev = c.mode();
            c.set_mode(PermissionMode::BypassPermissions);
            prev
        };

        // Fire PreToolUse hook
        let mut ctx = std::collections::HashMap::new();
        ctx.insert("tool_call_id".to_string(), elevation.tool_call_id.clone());
        ctx.insert("tool_input".to_string(), elevation.input.to_string());
        let pre_hook = self
            .fire_hook(hook_events::PRE_TOOL_USE, &elevation.tool_name, &ctx)
            .await;
        if pre_hook.stop {
            // Restore mode
            {
                let mut c = checker.lock().unwrap();
                c.set_mode(prev_mode);
            }
            let result = ToolResult {
                tool_call_id: elevation.tool_call_id.clone(),
                output: "elevated tool execution stopped by hook".to_string(),
                is_error: true,
                images: Vec::new(),
            };
            let _ = self.event_tx.send(EngineEvent::ToolCallEnd {
                id: elevation.tool_call_id,
                result: result.clone(),
            });
            return Ok(Some(result));
        }

        // Re-run permission check (should now pass with BypassPermissions).
        // Capture the result before `?` so an evaluation error cannot leave the
        // shared checker stuck in BypassPermissions.
        let subjects = self
            .tools
            .rule_subjects(&elevation.tool_name, &elevation.input);
        self.tools
            .note_permission_subjects(&elevation.tool_call_id, &subjects);
        let permission_result = self
            .permission_engine
            .evaluate_with_subjects(
                &elevation.tool_name,
                elevation.input.to_string(),
                None,
                permission_context_for(turn.agent_id.as_deref(), &elevation.tool_call_id),
                subjects,
            )
            .await;

        // Restore original mode
        {
            let mut c = checker.lock().unwrap();
            c.set_mode(prev_mode);
        }

        let (_request, perm_result) =
            permission_result.map_err(|e| format!("permission check failed: {e}"))?;

        let result = match perm_result {
            PermissionResult::Allow | PermissionResult::AllowForPath { .. } => {
                let outcome = self
                    .tools
                    .execute(
                        &elevation.tool_call_id,
                        &elevation.tool_name,
                        &elevation.input,
                    )
                    .await;
                outcome.result
            }
            _ => {
                self.denied_tools.push(DeniedToolCall {
                    name: elevation.tool_name.clone(),
                    reason: "elevated permission check still denied".to_string(),
                });
                ToolResult {
                    tool_call_id: elevation.tool_call_id.clone(),
                    output: format!("tool '{}' elevated execution denied", elevation.tool_name),
                    is_error: true,
                    images: Vec::new(),
                }
            }
        };

        let _ = self.event_tx.send(EngineEvent::ToolCallEnd {
            id: elevation.tool_call_id.clone(),
            result: result.clone(),
        });
        Ok(Some(result))
    }

    /// The session's cost tracker, readable while the engine is elsewhere.
    #[must_use]
    pub const fn cost_tracker(&self) -> &SharedCostTracker {
        &self.cost_tracker
    }

    /// Get the current turn number.
    #[must_use]
    pub fn current_turn(&self) -> u32 {
        self.current_turn.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// A handle that keeps tracking the turn count after the engine is moved.
    ///
    /// The headless turn task owns the engine while it runs, so the REPL
    /// cannot call [`Self::current_turn`] at the moment it writes the closing
    /// `result` frame — and a SIGTERM can cut the turn short while the task
    /// still owns it. Both paths need the number.
    #[must_use]
    pub fn turn_counter(&self) -> TurnCounter {
        TurnCounter(Arc::clone(&self.current_turn))
    }

    /// Interrupt the current turn (e.g., from Ctrl+C).
    ///
    /// Sets the flag the turn loop reads *and* emits the event: the event
    /// tells a UI the session is ending, the flag is what actually stops the
    /// work.
    pub fn interrupt(&self) {
        self.interrupt_handle().interrupt();
        let _ = self.event_tx.send(EngineEvent::SessionEnd);
    }

    /// A handle for interrupting this engine from outside it.
    ///
    /// A caller that has moved the engine into a task — the TUI does — keeps
    /// one of these instead, because it can no longer call `interrupt` on an
    /// engine it does not own.
    #[must_use]
    pub fn interrupt_handle(&self) -> InterruptHandle {
        self.interrupt.clone()
    }
}

/// The context a permission decision is made in.
///
/// `BackgroundAgentDenyHook` reads `execution_mode` to refuse tools in a
/// background run, and every call site passed an empty map — so a hook that
/// was written, registered, and documented could never fire. The mode comes
/// from the run this call belongs to: one with an agent id is a forked or
/// background flow, one without is the person's own turn.
fn permission_context_for(
    agent_id: Option<&str>,
    tool_call_id: &str,
) -> std::collections::HashMap<String, String> {
    let mut context = std::collections::HashMap::new();
    context.insert(
        "execution_mode".to_string(),
        if agent_id.is_some() {
            "background".to_string()
        } else {
            "interactive".to_string()
        },
    );
    context.insert("tool_call_id".to_string(), tool_call_id.to_string());
    if let Some(agent_id) = agent_id {
        context.insert("agent_id".to_string(), agent_id.to_string());
    }
    context
}

#[cfg(test)]
mod tests;
