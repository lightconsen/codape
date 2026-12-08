//! REPL loop — interactive conversation with the QueryEngine.

use crate::session_resume;
use anyhow::Result;
use codape_agents::manager::{AgentManager, AgentSubscription, ParentContextSnapshot};
use codape_commands::registry::{CommandContext, CommandRegistry, CommandResult, SlashCommand};
use codape_commands::{CommandHistory, MacroRegistry};
use codape_core::api_client::ApiClient;
use codape_core::confirmation_bus::{ConfirmationBus, ConfirmationRequest, ConfirmationResponse};
use codape_core::engine::{QueryEngine, TerminalReason};
use codape_core::permission_engine::{
    AutoClassifierHook, BackgroundAgentDenyHook, ExplainPermissionHook, PermissionEngine,
};
use codape_core::permissions::{PermissionChecker, PermissionMode};
use codape_core::prompts;
use codape_core::state::SessionState;
use codape_core::tool_executor::ToolExecutor as _;
use codape_core::types::ModelId;
use codape_core::types::{EngineEvent, ToolCall};
use codape_session::{mcp_elicitation, memory_tools, output_ceiling, tool_sandbox};
use mcp_elicitation::{SessionElicitationHandler, TuiElicitationRequest};

use codape_memory::{
    auto_dream::{AutoDream, DreamConfig},
    long_term::LongTermStore,
    session_memory::SessionMemoryStore,
    team_memory::TeamMemorySyncService,
};
use codape_tools::{
    AgentTool, ChromeClient, CronScheduler, ExecutionContext, RateLimiter, RegistryToolDispatcher,
    SendMessageTool, TaskStore, ToolExecutor as ToolsExecutor, ToolRegistry,
    register_builtin_tools,
};
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::mpsc;

pub(crate) mod background;
pub(crate) mod commands;
pub(crate) mod config;
pub(crate) mod headless;
mod impl_commands;
mod impl_construction;
mod impl_events;
mod impl_hooks;
mod impl_input;
mod impl_mcp;
mod impl_settings;
mod impl_submit;
mod impl_telemetry;
mod impl_theme;
mod impl_turn;
pub(crate) mod pickers;
pub(crate) mod run_tui;
pub(crate) mod session_state;
pub(crate) mod tui;
pub(crate) mod ui_actions;
use codape_session::runtime_tools::{
    LspWithPluginDefaults, PluginLspDefaults, SessionEffects, WorktreeToolState,
    execute_mcp_prompt_command, prompt_command_name, registry_with, teammate_event_to_lifecycle,
};
use codape_session::session_lifecycle::{
    BackgroundTask, BackgroundTaskResult, BetaGatedWorkflowTool, FileChangeBatch,
    HeadlessTurnGuard, HookFileWatcher, MacroCommandOutcome, TranscriptSink, TuiElicitationHandler,
    WorkflowAgentRunner, cached_org_id, configured_org_id, fire_file_changed_batch,
    org_memory_service,
};
use headless::{
    append_mod_ui_block, attach_timing_to_frame, attach_usage_to_frame, unfinished_result_frame,
    write_interrupted_result,
};
use ui_actions::ModUiFocus;
use ui_actions::{
    InteractiveLive, InteractivePhase, NotificationSupport, PermissionSessionApprovals,
    ShellCommandResult, TuiKeyFlow, VoiceResult, VoiceRuns, apply_agent_event,
    clear_permission_overlay, complete_plan, extend_transcript_selection, finish_streamed_rows,
    jump_diff_file, permission_activity_label, permission_request_args, protocol_frame,
    push_activity_row, record_activity, run_voice_command, set_plan_step,
    shell_command_needs_approval, show_detail_overlay, spawn_headless_control_reader,
    stash_or_restore_input, sync_permission_overlay, sync_todo_panel, toggle_transcript_fullscreen,
    wait_for_sigterm, write_settings_document,
};
// The orchestrator builds these before the REPL loop exists and wires
// them into the registry; keep them reachable at the `repl` path.
pub(crate) use codape_session::runtime_tools::RuntimeToolHandles;
// The tracing and orchestrator layers read these outside the REPL.
pub(crate) use codape_session::session_lifecycle::TUI_ACTIVE;
// Its only readers are the unix signal handler; Windows has no SIGTERM path
// and would see the re-export as an unused import.
#[cfg(unix)]
pub(crate) use codape_session::session_lifecycle::HEADLESS_TURN_ACTIVE;

pub struct ReplLoop {
    /// Command registry.
    commands: CommandRegistry,
    /// Which model to call, how much it may emit, and whether it was chosen.
    model: ModelSettings,
    /// Telemetry handle when the session opted in.
    ///
    /// Used to record `tool_used`, `api_call` and `error` events; session
    /// start/end are owned by the orchestrator.
    telemetry: Option<codape_telemetry::TelemetryHandle>,
    /// What the active plugins contributed: agents, themes, LSP servers and so on.
    plugins: PluginState,
    /// Skills discovered at startup, advertised to the model on every turn.
    ///
    /// Enabled skills only, resolved by source precedence. Empty when nothing
    /// was found, in which case no block is added.
    skills: Vec<codape_plugins::skills::Skill>,
    /// Directories `--add-dir` granted.
    ///
    /// Shared with every sub-agent dispatcher built for this session, so a
    /// delegation can work in an added directory exactly as the parent can.
    /// Empty until `apply_cli_config` fills it.
    extra_sandbox_roots: codape_tools::SharedSandboxRoots,
    /// In-flight tool calls, so the activity rows can report duration and labels.
    tools: ToolActivity,
    /// Current working directory.
    cwd: String,
    /// Whether the loop should continue.
    running: bool,
    /// A setup failure that must stop the session before it runs.
    ///
    /// `--worktree` is the current producer: if the isolated checkout cannot
    /// be created, running the prompt in the original checkout is exactly the
    /// silent fallback the flag exists to prevent. Headless mode consults this
    /// instead of relying on `running`, which only the interactive loop reads.
    setup_error: Option<String>,
    /// Why the last submitted turn ended, recorded for the headless driver:
    /// a turn that stalled with no output is sent back once, the same way a
    /// turn that left a required artifact behind is.
    last_terminal: Option<TerminalReason>,
    /// Prompt history.
    history: Vec<String>,
    /// The engine and everything the CLI talks to it through.
    session: SessionHandles,
    /// Shell and agent work running off the turn's critical path.
    background: BackgroundWork,
    /// Session and long-term memory, and the consolidation service behind them.
    memory: MemoryState,
    /// The live file watcher behind `FileChanged`.
    ///
    /// The receiver alone is not enough: `notify` stops watching when its
    /// watcher is dropped, so the session has to keep the watcher alive for
    /// as long as it wants change events. Its path set grows after
    /// `SessionStart` reports `watchPaths`.
    #[cfg(feature = "hot-reload")]
    config_watcher: Option<HookFileWatcher>,
    /// Change batches for the TUI's `select!`.
    ///
    /// Drained by `run_tui`'s event loop, which fires `FileChanged` with the
    /// path and kind the watcher reported. A headless run builds its own
    /// watcher (see [`Self::spawn_headless_file_watcher`]) because it has no
    /// event loop to select on it.
    #[cfg(feature = "hot-reload")]
    config_changed_rx: Option<mpsc::UnboundedReceiver<FileChangeBatch>>,
    /// A lifecycle hook queued by a synchronous command path.
    ///
    /// `/init` runs synchronously inside the registry, while firing a hook is
    /// async. `sync_command_state` records a successful `/init` here and the
    /// async entry points (`execute_command`, and `run_tui` after
    /// `process_tui_input`) take and fire it exactly once.
    pending_setup: Option<String>,
    /// Work a synchronous command handed to this loop.
    ///
    /// `/plugin install` needs the plugin manager and an async installer, and
    /// the command crate depends on neither. `sync_command_state` records the
    /// request; the async entry points carry it out and append the outcome to
    /// the command's own output.
    pending_deferred: Option<codape_commands::CommandDeferred>,
    /// What the last `/backfill-sessions` run did.
    ///
    /// The registry's dispatch is synchronous and does not know where the
    /// index lives, so the report is written here after the write and read
    /// back by the caller that displayed the command.
    last_backfill: Option<String>,
    /// The session's file checkpoint store.
    ///
    /// Edit tools snapshot through it before they write; `/rewind` restores
    /// the files a truncated turn touched, not just the conversation.
    checkpoint_store: Option<Arc<codape_core::checkpoints::CheckpointStore>>,
    /// Command history with persistence.
    command_history: CommandHistory,
    /// Macro registry for user-defined command sequences.
    macro_registry: MacroRegistry,
    /// Lifecycle hooks: what was configured, and how many the executor runs.
    hooks: HookState,
    /// One line per installed hook, in the order they run.
    ///
    /// Built when the registry is installed: the executor is behind a trait
    /// object by then and cannot list itself, and `/hooks` has to name them.
    hook_details: Vec<String>,
    /// Mod runtime state: the UI handle, the submit queue and the loop guard.
    mods: ModState,
    /// What the terminal presents of the mod runtime. See [`ModUiState`].
    mod_ui: ModUiState,
    /// Where the line-delimited protocol goes, when `--output-format
    /// stream-json` was asked for.
    ///
    /// One writer, one consumer outside the process — not a bus. The writer is
    /// boxed rather than pinned to `Stdout` so a test can read back what a turn
    /// emitted.
    protocol_sink: Option<codape_events::MessageSink<Box<dyn std::io::Write + Send + Sync>>>,
    /// How tool calls are approved for this session.
    permissions: SessionPermissions,
    /// The tool dispatcher and the sub-agent handles built on top of it.
    agents: AgentRuntime,
    /// MCP servers, their prompts, and anything waiting on an answer.
    mcp: McpState,
    /// The artifact server, kept alive for the session, and where it writes.
    artifacts: ArtifactPublishing,
    /// The turn currently running in a task, so a key handler can stop it.
    running_query: Option<codape_core::engine::InterruptHandle>,
    /// Receiver for cron job fire events.
    cron_rx: Option<tokio::sync::mpsc::UnboundedReceiver<(String, String)>>,
    /// Teleport manager for session sharing and directory switching.
    teleport_manager: Option<codape_bridge::teleport::TeleportManager>,
    /// Session-shaping flags from the command line, resolved into feature flags.
    options: SessionOptions,
    /// The interactive transcript's writer, started on the first persist.
    ///
    /// A mutex because the persist call sites take `&self`; nothing else
    /// contends for it, and the lock is never held across an `.await`.
    transcript: std::sync::Mutex<Option<TranscriptSink>>,
    /// Shared enable bit of the already-registered Workflow tool.
    ///
    /// The registry is built before `--betas` is applied and cannot be
    /// mutated afterwards, so the tool reads this bit on every call.
    workflow_enabled: Arc<std::sync::atomic::AtomicBool>,
    /// Terminal preferences: keybindings, theme and the elapsed-time clock.
    ui: UiPreferences,
    /// Output of `!` commands running off the turn's critical path.
    ///
    /// A `cargo build` typed at the prompt must not freeze the frame that is
    /// drawing the spinner, so the command runs in a task and its row is
    /// appended when the result reaches the loop.
    shell_results: ShellResults,
    /// Voice transcription runs, off the loop's critical path.
    voice_runs: VoiceRuns,
}

/// The channel a `!` command's task reports on.
struct ShellResults {
    /// Cloned into each spawned command.
    tx: mpsc::UnboundedSender<ShellCommandResult>,
    /// Taken out once before the TUI loop's `select!`, because poll it through
    /// `self` would fight the other branches for a borrow.
    rx: Option<mpsc::UnboundedReceiver<ShellCommandResult>>,
}

impl ShellResults {
    /// A channel pair, with the receiving half held for the TUI loop to take.
    fn new() -> Self {
        let (tx, rx) = mpsc::unbounded_channel();
        Self { tx, rx: Some(rx) }
    }
}

/// In-flight tool calls, so the activity rows can report duration and labels.
struct ToolActivity {
    /// In-flight tool calls, keyed by call id, for duration/success events.
    starts: std::collections::HashMap<String, (String, std::time::Instant)>,
    /// Model-written labels from `ToolUseSummary`, keyed by tool-call id.
    ///
    /// `ToolCallStart` consumes the entry so the activity row shows the
    /// summary the engine produced under `tool_use_summaries`; when the flag
    /// is off the map stays empty and the start event's own label is used.
    use_summaries: std::collections::HashMap<String, String>,
    /// Names of in-flight tool calls, keyed by call id, so a failure can say
    /// *which* tool failed. `ToolCallEnd` carries only the result.
    names: std::collections::HashMap<String, String>,
    /// Session usage at the end of the previous turn, for per-turn deltas.
    last_usage: codape_core::types::UsageSummary,
}

/// Shell and agent work running off the turn's critical path.
struct BackgroundWork {
    /// Active background tasks (observable + cancelable).
    tasks: Vec<BackgroundTask>,
    /// Sender for background task results back to the UI thread.
    results_tx: Option<mpsc::UnboundedSender<BackgroundTaskResult>>,
    /// Receiver for background task results.
    results_rx: Option<mpsc::UnboundedReceiver<BackgroundTaskResult>>,
}

/// The tool dispatcher and the sub-agent handles built on top of it.
struct AgentRuntime {
    /// Primary tool executor (stored so plugin fallback can be layered on top).
    _primary_executor: Option<Arc<dyn codape_core::tool_executor::ToolExecutor + Send + Sync>>,
    /// Dispatcher reference for setting per-turn state (e.g., elicitation channel).
    dispatcher: Option<Arc<RegistryToolDispatcher>>,
    /// Sub-agent lifecycle manager shared with the registered Agent tool.
    manager: Option<Arc<tokio::sync::Mutex<AgentManager>>>,
    /// Parent conversation snapshot read by the Agent tool when it forks a
    /// sub-agent. Updated immediately before each turn so a spawn reuses the
    /// conversation as it was when the turn started.
    parent_snapshot: Arc<std::sync::Mutex<Option<ParentContextSnapshot>>>,
    /// Filtered broadcast subscription used to observe sub-agent events
    /// directly (as opposed to lifecycle events forwarded through the parent
    /// engine bus).
    observable_rx: Option<AgentSubscription>,
    /// The agents a person pinned to the top of the roster, in pin order.
    ///
    /// Held here rather than in the manager because it is a display
    /// preference about this session's list, not a fact about the agent's
    /// life: the manager would have to grow a field it does not use, and a
    /// pinned agent that ends is still the one being watched.
    pinned_agents: Vec<String>,
    /// Names given to agents for the rest of the session, by task id.
    ///
    /// The roster's label only: the id is what the engine, the logs and every
    /// `/agents` subcommand address the agent by, and a rename that replaced
    /// it would rename the agent out of reach of them all.
    agent_names: std::collections::HashMap<String, String>,
    /// Groups agents were filed under, by task id.
    agent_groups: std::collections::HashMap<String, String>,
}

/// The artifact server, kept alive for the session, and where it writes.
struct ArtifactPublishing {
    /// The server artifacts are published to, kept alive for the session.
    ///
    /// Dropping it would leave the model publishing pages nobody can open.
    server: Option<codape_artifacts::ArtifactServer>,
    /// Where artifacts are stored, when it is not the default location.
    store_root: Option<std::path::PathBuf>,
}

/// The engine and everything the CLI talks to it through.
struct SessionHandles {
    /// QueryEngine for processing user queries (14.1 wired).
    engine: Option<QueryEngine>,
    /// Event receiver for streaming output.
    event_rx: Option<mpsc::UnboundedReceiver<EngineEvent>>,
    /// Session-level effects from commands.
    effects: SessionEffects,
    /// API client for orchestrator side-queries (title, permission explain, etc.).
    api_client: Option<Box<dyn ApiClient>>,
    /// Orchestrator for routing AI calls through product-level entry points.
    orchestrator: Option<codape_core::orchestrator::Orchestrator>,
}

/// Session-shaping flags from the command line, resolved into feature flags.
struct SessionOptions {
    /// Disable session persistence (--no-session-persistence).
    no_persistence: bool,
    /// Disable slash commands (--disable-slash-commands).
    no_slash_commands: bool,
    /// JSON schema for structured output (--json-schema).
    json_schema: Option<String>,
    /// Maximum budget in USD for this session (--max-budget-usd).
    max_budget_usd: Option<f64>,
    /// Maximum number of turns (--max-turns).
    max_turns: Option<u32>,
    /// Wall-clock budget for the run (--time-budget), and when it started.
    time_budget: Option<(std::time::Instant, std::time::Duration)>,
    /// Paths the request requires as output (--require-artifact). A headless
    /// turn that ends without them is continued.
    require_artifacts: Vec<std::path::PathBuf>,
    /// Whether a headless run reviews its own working-tree diff before it
    /// reports (--verify-on-finish).
    verify_on_finish: bool,
    /// Whether stream-json tool-call frames carry the call's own input
    /// (--verbose-tool-input).
    verbose_tool_input: bool,
    /// Replay user messages from previous session (--replay-user-messages).
    replay_user_messages: bool,
    /// Include partial messages in context (--include-partial-messages).
    include_partial_messages: bool,
    /// Beta features enabled (--betas).
    betas: Vec<String>,
    /// Feature flags resolved for this session: the environment plus
    /// `--betas` overrides.
    feature_flags: codape_config::flags::FeatureFlags,
    /// Capabilities derived from [`Self::feature_flags`].
    capabilities: codape_config::flags::CapabilitySet,
    /// Settings-file context-window overrides, layered into the engine's
    /// resolver together with the environment, client data, and experiments.
    context_window_settings: codape_core::types::ContextWindowOverrides,
    /// Pull-request context fetched for `--from-pr`.
    pr_context: Option<String>,
    /// Chrome integration enabled (--chrome / --no-chrome).
    chrome_enabled: bool,
    /// Agent to use (--agent).
    agent: Option<String>,
    /// Worktree mode (--worktree).
    worktree: bool,
    /// Fork from session ID (--fork-session).
    fork_session: Option<String>,
    /// Load context from PR URL (--from-pr).
    from_pr: Option<String>,
    /// Session name for transcript naming (--name).
    session_name: Option<String>,
    /// Additional directories to include in context (--add-dir).
    add_dir: Vec<String>,
    /// Input format for non-interactive mode (--input-format).
    input_format: String,
    /// Tmux integration (--tmux).
    tmux_enabled: bool,
    /// Debug file path (--debug-file).
    debug_file: Option<std::path::PathBuf>,
    /// Session id to resume into the current interactive loop.
    resume_session: Option<String>,
}

/// Terminal preferences: keybindings, theme and the elapsed-time clock.
struct UiPreferences {
    /// When the current query started (for elapsed-time display).
    query_start_time: Option<std::time::Instant>,
    /// Whether Vim keybindings are enabled for interactive input.
    vim_mode_enabled: bool,
    /// Active TUI theme name.
    current_theme: String,
    /// `vim_mode` from settings, applied at startup.
    settings_vim_mode: Option<bool>,
    /// `statusline.theme` from settings, applied at startup.
    settings_statusline_theme: Option<String>,
    /// `statusline.format` from settings, applied at startup.
    settings_statusline_format: Option<String>,
    /// Who answers this session's requests, as the welcome page names them.
    ///
    /// The orchestrator sets it from the provider configuration it built the
    /// client from (`ProviderConfig::display_label`); a loop built without a
    /// client keeps it empty and the page omits the row. It is a fact about
    /// startup, so it is not recomputed per frame.
    provider_label: String,
    /// The directory `--worktree` moved the session out of, replayed into
    /// `CwdChanged` once the hooks are installed.
    worktree_previous_cwd: Option<std::path::PathBuf>,
    /// The shortcuts this session answers to.
    ///
    /// Loaded from `keybindings.json` in the config home and the project, over
    /// the built-in defaults. `apply_cli_config` fills it in; until then the
    /// defaults are what `Default` builds, so a session that never runs the
    /// loader still has working keys.
    keybindings: codape_ui::keybindings::KeyBindings,
    /// What loading `keybindings.json` reported, shown by `/keybindings`.
    keybinding_notes: Vec<String>,
    /// Files the keybindings were read from, in application order.
    keybinding_sources: Vec<std::path::PathBuf>,
}

/// Which model to call, how much it may emit, and whether it was chosen.
struct ModelSettings {
    /// Current model.
    current: ModelId,
    /// Model to retry with once when the primary model is unavailable
    /// (`--fallback-model`).
    fallback_model: Option<ModelId>,
    /// Maximum output tokens per provider request.
    ///
    /// A named custom agent may set this; `CODAPE_MAX_TOKENS` may set it too.
    /// The definition wins, because it was written for this session while the
    /// variable is ambient. [`Self::max_tokens_from_agent`] records which
    /// happened, so the environment is not applied over a definition that
    /// happens to equal the default.
    max_tokens: u32,
    /// True when a named agent definition supplied [`Self::max_tokens`].
    max_tokens_from_agent: bool,
    /// The reasoning effort later requests carry.
    reasoning_effort: Option<codape_core::api_client::ReasoningEffort>,
    /// True when `--model` was given. A named custom agent's `model` must not
    /// override an explicitly chosen session model.
    explicit_model_override: bool,
}

/// What the active plugins contributed: agents, themes, LSP servers and so on.
struct PluginState {
    /// Agent definitions contributed by active plugins.
    agents: Vec<(String, serde_json::Value)>,
    /// Named workflow scripts contributed by plugins (shared with the tool).
    workflows: Option<Arc<std::sync::RwLock<std::collections::HashMap<String, String>>>>,
    /// Plugin themes, as `(name, theme JSON)`.
    themes: Vec<(String, serde_json::Value)>,
    /// Plugin output styles, as `(name, style document)`.
    output_styles: Vec<(String, serde_json::Value)>,
    /// Plugin monitor declarations, started with the session.
    monitors: Option<serde_json::Value>,
    /// The running monitor supervisor, when any monitor was armed.
    supervisor: Option<crate::plugin_monitors::PluginMonitorSupervisor>,
    /// Plugin LSP server configurations, as `(name, config)`.
    lsp_servers: Vec<(String, serde_json::Value)>,
    /// Default the `LSP` tool applies when a call names no server.
    lsp_defaults: Arc<std::sync::RwLock<Option<PluginLspDefaults>>>,
    /// Plugin channels, types, binaries and experimental data, for `/plugin`.
    other_components: Vec<(String, Vec<String>)>,
    /// Plugin manager for dynamic plugin commands and tools.
    manager: Option<Arc<codape_plugins::plugins::PluginManager>>,
}

/// How tool calls are approved for this session.
struct SessionPermissions {
    /// Whether a headless turn negotiates tool approvals over stdin.
    ///
    /// Enabled only when the host can answer (see
    /// [`with_headless_permission_control`](ReplLoop::with_headless_permission_control)):
    /// a `can_use_tool` request goes out on the protocol sink and a
    /// `control_response` line is read from stdin. When this is off, an `Ask`
    /// keeps the pre-existing headless behaviour (the tool does not run).
    headless_control: bool,
    /// Pending destructive command awaiting confirmation.
    pending_destructive_cmd: Option<(String, Vec<String>)>,
    /// A `!` command waiting for the person to approve running it.
    ///
    /// A `!` line is a shell command, not a prompt, so it goes through the
    /// same permission decision a `Bash` tool call would — an ask rule, plan
    /// mode, or a dangerous-command default must not be bypassed just because
    /// the command was typed at the prompt.
    pending_shell_command: Option<String>,
    /// Confirmation bus for interactive permission requests.
    confirmation_bus: Option<ConfirmationBus>,
    /// Skip permission prompts (--dangerously-skip-permissions).
    skip: bool,
    /// Permission mode override (--permissions).
    mode: Option<PermissionMode>,
    /// Settings-defined allow/deny/ask rules, installed once by
    /// `apply_cli_config`.
    rules: Option<codape_config::PermissionsSettings>,
    /// Whether the rules above have already been compiled into the checker.
    rules_installed: bool,
}

/// Lifecycle hooks: what was configured, and how many the executor runs.
struct HookState {
    /// Lifecycle hooks from settings, installed on the engine by
    /// [`apply_cli_config`](ReplLoop::apply_cli_config).
    settings: Option<serde_json::Value>,
    /// The same hooks split by source tier, when the settings service resolved
    /// them.
    ///
    /// [`settings`](HookState::settings) is the merged view kept for
    /// compatibility. When this is present it is authoritative for
    /// installation: managed hooks are installed as
    /// [`HookTier::Managed`](codape_hooks::HookTier::Managed) and the core
    /// document is installed as `Core`, so a managed hook neither loses its
    /// position nor runs a second time through the merged document.
    layers: Option<codape_config::settings::HookLayers>,
    /// How many hooks the installed executor is actually running.
    ///
    /// `/hooks` and `/status` used to read `CommandContext.active_hooks`,
    /// which nothing ever assigned, so they always reported zero.
    active: usize,
}

/// Mod runtime state: the UI handle, the submit queue and the loop guard.
struct ModState {
    /// Messages mods queued with `$.session.submit(text)`.
    ///
    /// The engine never drains this queue. The turn loop takes from it at an
    /// idle boundary and submits each message as an ordinary user turn. When
    /// mods are not installed it stays empty.
    ///
    /// A driver drains this whether or not it is a terminal: `headless.rs`
    /// does, and runs the same guard below.
    submit_queue: codape_mods::ModSubmitQueue,
    /// Consecutive mod-submitted turns since the last person-initiated prompt.
    ///
    /// The loop guard reads this through [`plan_mod_drain`]. Reset when a
    /// person submits a prompt.
    auto_turns: usize,
    /// Mod messages already drained since the last person-initiated prompt.
    prompts_this_turn: usize,
}

/// The mod contribution only a terminal presents: the handle that delivers a
/// button press to the mod worker, and whether the breaker's notice has been
/// shown.
///
/// Kept apart from [`ModState`] because the driver that drains that state is
/// not necessarily a terminal — a mod submitting a turn is a session mechanic,
/// while pressing the button a mod drew is not.
#[derive(Default)]
struct ModUiState {
    /// Handle for delivering mod UI button activations to the mod worker.
    ///
    /// Kept after the executor is installed so the terminal can press a
    /// button without reaching into the engine.
    ui_handle: Option<codape_mods::ModUiHandle>,
    /// Whether the person has already been told that the timeout breaker
    /// disabled mods. The breaker is sticky, so the message is shown once.
    disabled_reported: bool,
}

/// MCP servers, their prompts, and anything waiting on an answer.
struct McpState {
    /// The live MCP servers, filled in by `with_mcp_manager`.
    ///
    /// A slot rather than a plain field because the sub-agent tool factory is
    /// built before the MCP servers are attached, and reads this when it later
    /// builds a child registry.
    manager: Arc<std::sync::RwLock<Option<Arc<codape_mcp::manager::McpManager>>>>,
    /// Slash-command names already registered for discovered MCP prompts.
    ///
    /// The command registry is append-only, so a refresh records what it has
    /// already added instead of registering the same prompt twice. A prompt
    /// that disappears from a server keeps its command; invoking it fails with
    /// that server's error.
    prompt_commands: std::collections::HashSet<String>,
    /// Session handler for questions MCP servers ask, when one was installed.
    ///
    /// The manager already holds the inbound half; the TUI needs the same
    /// object to register its question channel, so the session keeps it too.
    elicitation: Option<Arc<SessionElicitationHandler>>,
    /// Pending elicitation response sender — when set, user input is treated as an answer.
    pending_elicitation: Option<tokio::sync::oneshot::Sender<serde_json::Value>>,
    /// The multi-field form being filled, when the pending elicitation is one.
    ///
    /// Kept separately from `pending_elicitation` because the TUI edits it
    /// with navigation keys rather than reading one line of free text.
    pending_form: Option<mcp_elicitation::McpFormState>,
}

/// Session and long-term memory, and the consolidation service behind them.
struct MemoryState {
    /// Session memory store for persisting session facts.
    session_store: Option<Arc<SessionMemoryStore>>,
    /// Long-term memory store for extracted memories.
    long_term: Option<Arc<LongTermStore>>,
    /// Session ID for memory operations.
    session_id: Option<uuid::Uuid>,
    /// Auto-dream manager for background session consolidation.
    auto_dream: Option<Arc<AutoDream>>,
    /// Shutdown signal for the auto-dream watcher.
    dream_shutdown: Option<tokio::sync::oneshot::Sender<()>>,
    /// Team memory sync service for cross-repo memory sharing.
    team_sync: Option<Arc<TeamMemorySyncService>>,
    /// Whether the memory tools may write. Cleared by
    /// `--no-session-persistence`, which arrives after the tools are
    /// registered, so the tools read it at call time.
    writable: Arc<std::sync::atomic::AtomicBool>,
}

// Manual impl: many fields (trait objects, channels, locks) are not `Debug`,
// so we print only the type name rather than deriving.
impl std::fmt::Debug for ReplLoop {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ReplLoop").finish_non_exhaustive()
    }
}

/// Wrapper that implements `ToolExecutor` for `Arc<dyn ToolExecutor>`.
///
/// Needed because `Arc<dyn Trait>` does not automatically implement `Trait`.
#[derive(Clone)]
struct ArcToolExecutor(Arc<dyn codape_core::tool_executor::ToolExecutor + Send + Sync>);

#[async_trait::async_trait]
impl codape_core::tool_executor::ToolExecutor for ArcToolExecutor {
    fn list_tools(&self) -> Vec<codape_core::tool_executor::ToolInfo> {
        self.0.list_tools()
    }

    async fn execute(
        &self,
        tool_call_id: &str,
        tool_name: &str,
        input: &serde_json::Value,
    ) -> codape_core::tool_executor::ToolDispatchOutcome {
        self.0.execute(tool_call_id, tool_name, input).await
    }

    fn rule_subjects(
        &self,
        tool_name: &str,
        input: &serde_json::Value,
    ) -> Vec<codape_core::permissions::RuleSubject> {
        self.0.rule_subjects(tool_name, input)
    }

    fn set_path_verifier(&self, verifier: Option<codape_core::tool_executor::PathVerifier>) {
        self.0.set_path_verifier(verifier);
    }

    fn note_permission_subjects(
        &self,
        call_id: &str,
        subjects: &[codape_core::permissions::RuleSubject],
    ) {
        self.0.note_permission_subjects(call_id, subjects);
    }

    fn clear_permission_subjects(&self) {
        self.0.clear_permission_subjects();
    }
}

/// Tool executor that falls back to plugin tools when the primary reports "not found".
#[derive(Clone)]
struct PluginToolFallbackExecutor {
    primary: ArcToolExecutor,
    plugin: Arc<codape_plugins::tool_executor::PluginToolExecutor>,
}

#[async_trait::async_trait]
impl codape_core::tool_executor::ToolExecutor for PluginToolFallbackExecutor {
    fn list_tools(&self) -> Vec<codape_core::tool_executor::ToolInfo> {
        self.primary.list_tools()
    }

    async fn execute(
        &self,
        tool_call_id: &str,
        tool_name: &str,
        input: &serde_json::Value,
    ) -> codape_core::tool_executor::ToolDispatchOutcome {
        let primary = self.primary.execute(tool_call_id, tool_name, input).await;

        if primary.result.is_error && primary_tool_was_missing(&primary.result.output, tool_name) {
            self.plugin.execute(tool_call_id, tool_name, input).await
        } else {
            primary
        }
    }

    fn rule_subjects(
        &self,
        tool_name: &str,
        input: &serde_json::Value,
    ) -> Vec<codape_core::permissions::RuleSubject> {
        let primary = self.primary.rule_subjects(tool_name, input);
        if primary.is_empty() {
            self.plugin.rule_subjects(tool_name, input)
        } else {
            primary
        }
    }

    fn set_path_verifier(&self, verifier: Option<codape_core::tool_executor::PathVerifier>) {
        self.primary.set_path_verifier(verifier);
    }

    fn note_permission_subjects(
        &self,
        call_id: &str,
        subjects: &[codape_core::permissions::RuleSubject],
    ) {
        self.primary.note_permission_subjects(call_id, subjects);
    }

    fn clear_permission_subjects(&self) {
        self.primary.clear_permission_subjects();
    }
}

fn primary_tool_was_missing(output: &str, tool_name: &str) -> bool {
    output == format!("tool '{tool_name}' not found in registry")
        || output.starts_with(&format!(
            "tool '{tool_name}' is not registered in this engine;"
        ))
}

/// Session state for the REPL.
#[derive(Debug)]
pub struct ReplSession {
    /// The session ID.
    pub id: String,
    /// The session title.
    pub title: String,
    /// Whether the session is active.
    pub active: bool,
    /// Message count.
    pub message_count: usize,
}

impl ReplSession {
    /// Create a new session.
    #[must_use]
    pub const fn new(id: String, title: String) -> Self {
        Self {
            id,
            title,
            active: true,
            message_count: 0,
        }
    }
}

/// Parse a line of input into a command and arguments.
#[must_use]
pub fn parse_input(line: &str) -> Option<(&str, Vec<String>)> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.starts_with('/') {
        let parts: Vec<&str> = trimmed.split_whitespace().collect();
        let cmd = parts[0].trim_start_matches('/');
        let args: Vec<String> = parts[1..]
            .iter()
            .map(std::string::ToString::to_string)
            .collect();
        Some((cmd, args))
    } else {
        Some(("message", vec![trimmed.to_string()]))
    }
}

#[cfg(test)]
mod tests;
