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
use turn_loop::{LoopStep, next_loop_step, produced_output, track_provider_resumes};
pub use turn_loop::{
    MAX_UNAVAILABLE_RETRIES, OUTAGE_RETRIES_ENV, OUTAGE_RETRY_BASE_MS_ENV,
    OUTAGE_RETRY_CEILING_MS_ENV, OutageRetryPolicy, StopDisposition, classify_stop_reason,
};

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

mod validation;
pub use validation::*;

mod streaming;
pub use streaming::*;

mod turn_state;
pub use turn_state::*;
mod pending;
pub use pending::*;

#[cfg(test)]
mod artifact_watch_tests;

mod submit_options;
pub use submit_options::*;

mod turn_runtime;
pub use turn_runtime::*;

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
mod hooks;
mod stream_merge;
mod submit;
#[cfg(test)]
use stream_merge::merge_stream_text;
use stream_merge::{StreamTextMerger, StreamedResponse, retry_ceiling, stop_reason_eq};

mod compaction_outcome;
pub use compaction_outcome::*;

mod interrupt;
pub use interrupt::*;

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
    /// Bounded allowance for riding out a provider outage.
    ///
    /// A field rather than constants so a test can shrink the delays: the
    /// bounded retry is the behaviour worth proving, and spending real minutes
    /// on it would make the test unrunnable. Production reads the policy from
    /// the environment (see [`OutageRetryPolicy::from_env`]).
    outage_retry: OutageRetryPolicy,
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
            outage_retry: OutageRetryPolicy::from_env(),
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
