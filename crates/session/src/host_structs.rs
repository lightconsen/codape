//! The state a session keeps, as opposed to what a terminal draws.
//!
//! These are the fields `docs/host.md` assigns to the host: the engine and its
//! handles, the plugins and skills that were loaded, memory, permissions,
//! hooks, the mod runtime's loop guard, MCP, and the options the command line
//! resolved.

#![allow(dead_code)]

use codape_agents::manager::{AgentManager, AgentSubscription, ParentContextSnapshot};
use codape_core::confirmation_bus::ConfirmationBus;
use codape_core::permissions::PermissionMode;
use codape_memory::auto_dream::AutoDream;
use codape_memory::long_term::LongTermStore;
use codape_memory::session_memory::SessionMemoryStore;
use codape_memory::team_memory::TeamMemorySyncService;
use codape_tools::RegistryToolDispatcher;

use crate::mcp_elicitation::SessionElicitationHandler;
use crate::runtime_tools::PluginLspDefaults;
use crate::session_lifecycle::{BackgroundTask, BackgroundTaskResult};
use codape_core::api_client::ApiClient;
use codape_core::engine::QueryEngine;
use codape_core::types::EngineEvent;
use codape_core::types::ModelId;
use std::sync::Arc;
use tokio::sync::mpsc;

use crate::runtime_tools::SessionEffects;

#[allow(missing_debug_implementations)] // plumbing that crosses a crate boundary, not API
/// In-flight tool calls, so the activity rows can report duration and labels.
pub struct ToolActivity {
    /// In-flight tool calls, keyed by call id, for duration/success events.
    pub starts: std::collections::HashMap<String, (String, std::time::Instant)>,
    /// Model-written labels from `ToolUseSummary`, keyed by tool-call id.
    ///
    /// `ToolCallStart` consumes the entry so the activity row shows the
    /// summary the engine produced under `tool_use_summaries`; when the flag
    /// is off the map stays empty and the start event's own label is used.
    pub use_summaries: std::collections::HashMap<String, String>,
    /// Names of in-flight tool calls, keyed by call id, so a failure can say
    /// *which* tool failed. `ToolCallEnd` carries only the result.
    pub names: std::collections::HashMap<String, String>,
    /// Session usage at the end of the previous turn, for per-turn deltas.
    pub last_usage: codape_core::types::UsageSummary,
}

#[allow(missing_debug_implementations)] // plumbing that crosses a crate boundary, not API
/// Shell and agent work running off the turn's critical path.
pub struct BackgroundWork {
    /// Active background tasks (observable + cancelable).
    pub tasks: Vec<BackgroundTask>,
    /// Sender for background task results back to the UI thread.
    pub results_tx: Option<mpsc::UnboundedSender<BackgroundTaskResult>>,
    /// Receiver for background task results.
    pub results_rx: Option<mpsc::UnboundedReceiver<BackgroundTaskResult>>,
}

#[allow(missing_debug_implementations)] // plumbing that crosses a crate boundary, not API
/// The tool dispatcher and the sub-agent handles built on top of it.
pub struct AgentRuntime {
    /// Primary tool executor (stored so plugin fallback can be layered on top).
    #[allow(clippy::pub_underscore_fields)]
    // the name records that nothing reads it after construction
    pub _primary_executor: Option<Arc<dyn codape_core::tool_executor::ToolExecutor + Send + Sync>>,
    /// Dispatcher reference for setting per-turn state (e.g., elicitation channel).
    pub dispatcher: Option<Arc<RegistryToolDispatcher>>,
    /// Sub-agent lifecycle manager shared with the registered Agent tool.
    pub manager: Option<Arc<tokio::sync::Mutex<AgentManager>>>,
    /// Parent conversation snapshot read by the Agent tool when it forks a
    /// sub-agent. Updated immediately before each turn so a spawn reuses the
    /// conversation as it was when the turn started.
    pub parent_snapshot: Arc<std::sync::Mutex<Option<ParentContextSnapshot>>>,
    /// Filtered broadcast subscription used to observe sub-agent events
    /// directly (as opposed to lifecycle events forwarded through the parent
    /// engine bus).
    pub observable_rx: Option<AgentSubscription>,
    /// The agents a person pinned to the top of the roster, in pin order.
    ///
    /// Held here rather than in the manager because it is a display
    /// preference about this session's list, not a fact about the agent's
    /// life: the manager would have to grow a field it does not use, and a
    /// pinned agent that ends is still the one being watched.
    pub pinned_agents: Vec<String>,
    /// Names given to agents for the rest of the session, by task id.
    ///
    /// The roster's label only: the id is what the engine, the logs and every
    /// `/agents` subcommand address the agent by, and a rename that replaced
    /// it would rename the agent out of reach of them all.
    pub agent_names: std::collections::HashMap<String, String>,
    /// Groups agents were filed under, by task id.
    pub agent_groups: std::collections::HashMap<String, String>,
}

#[allow(missing_debug_implementations)] // plumbing that crosses a crate boundary, not API
/// The artifact server, kept alive for the session, and where it writes.
pub struct ArtifactPublishing {
    /// The server artifacts are published to, kept alive for the session.
    ///
    /// Dropping it would leave the model publishing pages nobody can open.
    pub server: Option<codape_artifacts::ArtifactServer>,
    /// Where artifacts are stored, when it is not the default location.
    pub store_root: Option<std::path::PathBuf>,
}

#[allow(missing_debug_implementations)] // plumbing that crosses a crate boundary, not API
/// The engine and everything the CLI talks to it through.
pub struct SessionHandles {
    /// QueryEngine for processing user queries (14.1 wired).
    pub engine: Option<QueryEngine>,
    /// Event receiver for streaming output.
    pub event_rx: Option<mpsc::UnboundedReceiver<EngineEvent>>,
    /// Session-level effects from commands.
    pub effects: SessionEffects,
    /// API client for orchestrator side-queries (title, permission explain, etc.).
    pub api_client: Option<Box<dyn ApiClient>>,
    /// Orchestrator for routing AI calls through product-level entry points.
    pub orchestrator: Option<codape_core::orchestrator::Orchestrator>,
}

#[allow(missing_debug_implementations)] // plumbing that crosses a crate boundary, not API
/// Session-shaping flags from the command line, resolved into feature flags.
pub struct SessionOptions {
    /// Disable session persistence (--no-session-persistence).
    pub no_persistence: bool,
    /// Disable slash commands (--disable-slash-commands).
    pub no_slash_commands: bool,
    /// JSON schema for structured output (--json-schema).
    pub json_schema: Option<String>,
    /// Maximum budget in USD for this session (--max-budget-usd).
    pub max_budget_usd: Option<f64>,
    /// Maximum number of turns (--max-turns).
    pub max_turns: Option<u32>,
    /// Wall-clock budget for the run (--time-budget), and when it started.
    pub time_budget: Option<(std::time::Instant, std::time::Duration)>,
    /// Paths the request requires as output (--require-artifact). A headless
    /// turn that ends without them is continued.
    pub require_artifacts: Vec<std::path::PathBuf>,
    /// Whether a headless run reviews its own working-tree diff before it
    /// reports (--verify-on-finish).
    pub verify_on_finish: bool,
    /// Whether stream-json tool-call frames carry the call's own input
    /// (--verbose-tool-input).
    pub verbose_tool_input: bool,
    /// Replay user messages from previous session (--replay-user-messages).
    pub replay_user_messages: bool,
    /// Include partial messages in context (--include-partial-messages).
    pub include_partial_messages: bool,
    /// Beta features enabled (--betas).
    pub betas: Vec<String>,
    /// Feature flags resolved for this session: the environment plus
    /// `--betas` overrides.
    pub feature_flags: codape_config::flags::FeatureFlags,
    /// Capabilities derived from [`Self::feature_flags`].
    pub capabilities: codape_config::flags::CapabilitySet,
    /// Settings-file context-window overrides, layered into the engine's
    /// resolver together with the environment, client data, and experiments.
    pub context_window_settings: codape_core::types::ContextWindowOverrides,
    /// Pull-request context fetched for `--from-pr`.
    pub pr_context: Option<String>,
    /// Chrome integration enabled (--chrome / --no-chrome).
    pub chrome_enabled: bool,
    /// Agent to use (--agent).
    pub agent: Option<String>,
    /// Worktree mode (--worktree).
    pub worktree: bool,
    /// Fork from session ID (--fork-session).
    pub fork_session: Option<String>,
    /// Load context from PR URL (--from-pr).
    pub from_pr: Option<String>,
    /// Session name for transcript naming (--name).
    pub session_name: Option<String>,
    /// Additional directories to include in context (--add-dir).
    pub add_dir: Vec<String>,
    /// Input format for non-interactive mode (--input-format).
    pub input_format: String,
    /// Tmux integration (--tmux).
    pub tmux_enabled: bool,
    /// Debug file path (--debug-file).
    pub debug_file: Option<std::path::PathBuf>,
    /// Session id to resume into the current interactive loop.
    pub resume_session: Option<String>,
}

#[allow(missing_debug_implementations)] // plumbing that crosses a crate boundary, not API
/// Which model to call, how much it may emit, and whether it was chosen.
pub struct ModelSettings {
    /// Current model.
    pub current: ModelId,
    /// Model to retry with once when the primary model is unavailable
    /// (`--fallback-model`).
    pub fallback_model: Option<ModelId>,
    /// Maximum output tokens per provider request.
    ///
    /// A named custom agent may set this; `CODAPE_MAX_TOKENS` may set it too.
    /// The definition wins, because it was written for this session while the
    /// variable is ambient. [`Self::max_tokens_from_agent`] records which
    /// happened, so the environment is not applied over a definition that
    /// happens to equal the default.
    pub max_tokens: u32,
    /// True when a named agent definition supplied [`Self::max_tokens`].
    pub max_tokens_from_agent: bool,
    /// The reasoning effort later requests carry.
    pub reasoning_effort: Option<codape_core::api_client::ReasoningEffort>,
    /// True when `--model` was given. A named custom agent's `model` must not
    /// override an explicitly chosen session model.
    pub explicit_model_override: bool,
}

#[allow(missing_debug_implementations)] // plumbing that crosses a crate boundary, not API
/// What the active plugins contributed: agents, themes, LSP servers and so on.
pub struct PluginState {
    /// Agent definitions contributed by active plugins.
    pub agents: Vec<(String, serde_json::Value)>,
    /// Named workflow scripts contributed by plugins (shared with the tool).
    pub workflows: Option<Arc<std::sync::RwLock<std::collections::HashMap<String, String>>>>,
    /// Plugin themes, as `(name, theme JSON)`.
    pub themes: Vec<(String, serde_json::Value)>,
    /// Plugin output styles, as `(name, style document)`.
    pub output_styles: Vec<(String, serde_json::Value)>,
    /// Plugin monitor declarations, started with the session.
    pub monitors: Option<serde_json::Value>,
    /// The running monitor supervisor, when any monitor was armed.
    pub supervisor: Option<crate::plugin_monitors::PluginMonitorSupervisor>,
    /// Plugin LSP server configurations, as `(name, config)`.
    pub lsp_servers: Vec<(String, serde_json::Value)>,
    /// Default the `LSP` tool applies when a call names no server.
    pub lsp_defaults: Arc<std::sync::RwLock<Option<PluginLspDefaults>>>,
    /// Plugin channels, types, binaries and experimental data, for `/plugin`.
    pub other_components: Vec<(String, Vec<String>)>,
    /// Plugin manager for dynamic plugin commands and tools.
    pub manager: Option<Arc<codape_plugins::plugins::PluginManager>>,
}

#[allow(missing_debug_implementations)] // plumbing that crosses a crate boundary, not API
/// How tool calls are approved for this session.
pub struct SessionPermissions {
    /// Whether a headless turn negotiates tool approvals over stdin.
    ///
    /// Enabled only when the host can answer (see
    /// `with_headless_permission_control`):
    /// a `can_use_tool` request goes out on the protocol sink and a
    /// `control_response` line is read from stdin. When this is off, an `Ask`
    /// keeps the pre-existing headless behaviour (the tool does not run).
    pub headless_control: bool,
    /// Pending destructive command awaiting confirmation.
    pub pending_destructive_cmd: Option<(String, Vec<String>)>,
    /// A `!` command waiting for the person to approve running it.
    ///
    /// A `!` line is a shell command, not a prompt, so it goes through the
    /// same permission decision a `Bash` tool call would — an ask rule, plan
    /// mode, or a dangerous-command default must not be bypassed just because
    /// the command was typed at the prompt.
    pub pending_shell_command: Option<String>,
    /// Confirmation bus for interactive permission requests.
    pub confirmation_bus: Option<ConfirmationBus>,
    /// Skip permission prompts (--dangerously-skip-permissions).
    pub skip: bool,
    /// Permission mode override (--permissions).
    pub mode: Option<PermissionMode>,
    /// Settings-defined allow/deny/ask rules, installed once by
    /// `apply_cli_config`.
    pub rules: Option<codape_config::PermissionsSettings>,
    /// Whether the rules above have already been compiled into the checker.
    pub rules_installed: bool,
}

#[allow(missing_debug_implementations)] // plumbing that crosses a crate boundary, not API
/// Lifecycle hooks: what was configured, and how many the executor runs.
pub struct HookState {
    /// Lifecycle hooks from settings, installed on the engine by
    /// `apply_cli_config`.
    pub settings: Option<serde_json::Value>,
    /// The same hooks split by source tier, when the settings service resolved
    /// them.
    ///
    /// [`settings`](HookState::settings) is the merged view kept for
    /// compatibility. When this is present it is authoritative for
    /// installation: managed hooks are installed as
    /// [`HookTier::Managed`](codape_hooks::HookTier::Managed) and the core
    /// document is installed as `Core`, so a managed hook neither loses its
    /// position nor runs a second time through the merged document.
    pub layers: Option<codape_config::settings::HookLayers>,
    /// How many hooks the installed executor is actually running.
    ///
    /// `/hooks` and `/status` used to read `CommandContext.active_hooks`,
    /// which nothing ever assigned, so they always reported zero.
    pub active: usize,
}

#[allow(missing_debug_implementations)] // plumbing that crosses a crate boundary, not API
/// Mod runtime state: the UI handle, the submit queue and the loop guard.
pub struct ModState {
    /// Messages mods queued with `$.session.submit(text)`.
    ///
    /// The engine never drains this queue. The turn loop takes from it at an
    /// idle boundary and submits each message as an ordinary user turn. When
    /// mods are not installed it stays empty.
    ///
    /// A driver drains this whether or not it is a terminal: `headless.rs`
    /// does, and runs the same guard below.
    pub submit_queue: codape_mods::ModSubmitQueue,
    /// Consecutive mod-submitted turns since the last person-initiated prompt.
    ///
    /// The loop guard reads this through `plan_mod_drain`. Reset when a
    /// person submits a prompt.
    pub auto_turns: usize,
    /// Mod messages already drained since the last person-initiated prompt.
    pub prompts_this_turn: usize,
}

#[allow(missing_debug_implementations)] // plumbing that crosses a crate boundary, not API
/// MCP servers, their prompts, and anything waiting on an answer.
pub struct McpState {
    /// The live MCP servers, filled in by `with_mcp_manager`.
    ///
    /// A slot rather than a plain field because the sub-agent tool factory is
    /// built before the MCP servers are attached, and reads this when it later
    /// builds a child registry.
    pub manager: Arc<std::sync::RwLock<Option<Arc<codape_mcp::manager::McpManager>>>>,
    /// Slash-command names already registered for discovered MCP prompts.
    ///
    /// The command registry is append-only, so a refresh records what it has
    /// already added instead of registering the same prompt twice. A prompt
    /// that disappears from a server keeps its command; invoking it fails with
    /// that server's error.
    pub prompt_commands: std::collections::HashSet<String>,
    /// Session handler for questions MCP servers ask, when one was installed.
    ///
    /// The manager already holds the inbound half; the TUI needs the same
    /// object to register its question channel, so the session keeps it too.
    pub elicitation: Option<Arc<SessionElicitationHandler>>,
    /// Pending elicitation response sender — when set, user input is treated as an answer.
    pub pending_elicitation: Option<tokio::sync::oneshot::Sender<serde_json::Value>>,
    /// The multi-field form being filled, when the pending elicitation is one.
    ///
    /// Kept separately from `pending_elicitation` because the TUI edits it
    /// with navigation keys rather than reading one line of free text.
    pub pending_form: Option<crate::mcp_elicitation::McpFormState>,
}

#[allow(missing_debug_implementations)] // plumbing that crosses a crate boundary, not API
/// Session and long-term memory, and the consolidation service behind them.
pub struct MemoryState {
    /// Session memory store for persisting session facts.
    pub session_store: Option<Arc<SessionMemoryStore>>,
    /// Long-term memory store for extracted memories.
    pub long_term: Option<Arc<LongTermStore>>,
    /// Session ID for memory operations.
    pub session_id: Option<uuid::Uuid>,
    /// Auto-dream manager for background session consolidation.
    pub auto_dream: Option<Arc<AutoDream>>,
    /// Shutdown signal for the auto-dream watcher.
    pub dream_shutdown: Option<tokio::sync::oneshot::Sender<()>>,
    /// Team memory sync service for cross-repo memory sharing.
    pub team_sync: Option<Arc<TeamMemorySyncService>>,
    /// Whether the memory tools may write. Cleared by
    /// `--no-session-persistence`, which arrives after the tools are
    /// registered, so the tools read it at call time.
    pub writable: Arc<std::sync::atomic::AtomicBool>,
}
