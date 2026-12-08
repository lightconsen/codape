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
mod impl_mcp;
mod impl_settings;
mod impl_submit;
mod impl_telemetry;
mod impl_theme;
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

impl ReplLoop {
    /// Sync REPL state into the TUI statusline.
    fn sync_statusline(&self, statusline: &mut codape_ui::statusline::Statusline) {
        statusline.model.clone_from(&self.model.current.0);
        statusline
            .format
            .clone_from(&self.ui.settings_statusline_format);
        statusline.session_title = if self.session.effects.title_generated {
            "Active".into()
        } else {
            "New Session".into()
        };
        statusline.git_branch = commands::current_git_branch(&self.cwd);
        statusline.provider.clone_from(&self.ui.provider_label);
        statusline.cwd = commands::display_cwd(&self.cwd);
        // The two numbers here used to be invented: `self.history` is the list
        // of prompts the user typed, not a token count, and the cost was a
        // literal 0.0. Both read from the engine now, which is the only place
        // the provider's own numbers reach. With no engine yet — before the
        // first turn — there is nothing to report and zero is the truth.
        let (tokens, cost) = self.session.engine.as_ref().map_or((0, None), |engine| {
            let tracker = engine.cost_tracker();
            let usage = tracker.session_usage();
            (
                usage.prompt_tokens().saturating_add(usage.output_tokens),
                tracker.known_total_cost(),
            )
        });
        statusline.total_tokens = tokens;
        statusline.cost_usd = cost;
    }

    /// Sync current permission mode into the TUI permission bar.
    fn sync_permission_bar(&self, bar: &mut codape_ui::permission_bar::PermissionBar) {
        if let Some(ref engine) = self.session.engine {
            let checker = engine.permission_checker();
            if let Ok(c) = checker.lock() {
                bar.mode = c.mode();
            }
        }
    }

    /// Update slash-command suggestion overlay based on current input.
    fn update_slash_suggestions(&self, ui_state: &mut codape_ui::state::UiState) {
        use codape_ui::overlay::Overlay;

        if ui_state.input.text.starts_with('/') {
            let query = ui_state.input.text.trim_start_matches('/');
            let cmds: Vec<String> = self
                .commands
                .list()
                .iter()
                .filter(|c| query.is_empty() || c.name.contains(query))
                .map(|c| format!("/{} - {}", c.name, c.description))
                .collect();
            // Replace existing palette overlay so suggestions stay in sync.
            if let Some(top) = ui_state.overlays.top()
                && matches!(top, Overlay::CommandPalette { .. })
            {
                ui_state.overlays.pop();
            }
            ui_state.overlays.push(Overlay::CommandPalette {
                query: ui_state.input.text.clone(),
                commands: cmds,
                selected: 0,
            });
        } else {
            // Remove palette overlay when input no longer starts with '/'.
            if let Some(top) = ui_state.overlays.top()
                && matches!(top, Overlay::CommandPalette { .. })
            {
                ui_state.overlays.pop();
            }
        }
    }

    /// Sync the `@path` completion overlay with the token under the cursor.
    ///
    /// The list is filtered on every edit rather than only on `@`, because the
    /// query keeps changing while the path is typed. An `@` inside a word is
    /// an email address, not a mention, and [`file_mentions::mention_at`] is
    /// what draws that line — both here and at submit, so the list can never
    /// offer a completion for a token the expansion will not touch.
    fn update_mention_suggestions(
        &self,
        ui_state: &mut codape_ui::state::UiState,
        live: &mut InteractiveLive,
    ) {
        use codape_ui::overlay::Overlay;

        let is_mention_palette =
            matches!(ui_state.overlays.top(), Some(Overlay::FileMention { .. }));
        let Some((_, query)) =
            crate::file_mentions::mention_at(&ui_state.input.text, ui_state.input.cursor)
        else {
            if is_mention_palette {
                ui_state.overlays.pop();
            }
            return;
        };
        let files = live.project_files(&self.cwd);
        let matches = crate::file_mentions::complete(query, &files);
        if is_mention_palette {
            ui_state.overlays.pop();
        }
        // An empty list would paint a two-row palette that says nothing; the
        // input line is still the place to keep typing.
        if matches.is_empty() {
            return;
        }
        ui_state.overlays.push(Overlay::FileMention {
            query: query.to_string(),
            files: matches,
            selected: 0,
        });
    }

    /// Edit, submit, or cancel the open multi-field MCP form.
    ///
    /// Returns whether the key was consumed. Every key is consumed while a
    /// form is open, so a stray key cannot edit the main input line or change
    /// the transcript underneath it.
    fn handle_mcp_form_key(
        &mut self,
        key: &crossterm::event::KeyEvent,
        ui_state: &mut codape_ui::state::UiState,
    ) -> bool {
        use crossterm::event::{KeyCode, KeyModifiers};

        if self.mcp.pending_form.is_none() {
            return false;
        }

        match key.code {
            KeyCode::Esc | KeyCode::Char('c')
                if key.code == KeyCode::Esc || key.modifiers.contains(KeyModifiers::CONTROL) =>
            {
                self.mcp.pending_form = None;
                if let Some(tx) = self.mcp.pending_elicitation.take() {
                    let _ = tx.send(serde_json::json!({ "cancelled": true }));
                }
                ui_state.messages.push(codape_ui::message_list::Message {
                    role: codape_ui::message_list::MessageRole::System,
                    content: "MCP form cancelled.".into(),
                    tool_name: None,
                    streaming: false,
                    folded: false,
                    image: None,
                });
            }
            KeyCode::Tab | KeyCode::Down => {
                if let Some(form) = self.mcp.pending_form.as_mut() {
                    form.move_focus(1);
                    ui_state.notifications.info(form.focus_hint());
                }
            }
            KeyCode::BackTab | KeyCode::Up => {
                if let Some(form) = self.mcp.pending_form.as_mut() {
                    form.move_focus(-1);
                    ui_state.notifications.info(form.focus_hint());
                }
            }
            KeyCode::Enter => {
                let mut form = self.mcp.pending_form.take().expect("form is open");
                match form.submit() {
                    Ok(content) => {
                        if let Some(tx) = self.mcp.pending_elicitation.take() {
                            let _ = tx.send(serde_json::json!({ "content": content }));
                        }
                        ui_state.messages.push(codape_ui::message_list::Message {
                            role: codape_ui::message_list::MessageRole::System,
                            content: "MCP form submitted.".into(),
                            tool_name: None,
                            streaming: false,
                            folded: false,
                            image: None,
                        });
                    }
                    Err(message) => {
                        // Do not send: the schema rejected the answer, and a
                        // server must never receive an invalid `accept`.
                        ui_state.messages.push(codape_ui::message_list::Message {
                            role: codape_ui::message_list::MessageRole::System,
                            content: format!("MCP form: {message}").into(),
                            tool_name: None,
                            streaming: false,
                            folded: false,
                            image: None,
                        });
                        self.mcp.pending_form = Some(form);
                    }
                }
            }
            KeyCode::Backspace => {
                if let Some(form) = self.mcp.pending_form.as_mut() {
                    form.backspace();
                }
            }
            KeyCode::Delete => {
                if let Some(form) = self.mcp.pending_form.as_mut() {
                    form.clear_field();
                }
            }
            KeyCode::Char(c)
                if !key.modifiers.contains(KeyModifiers::CONTROL)
                    && !key.modifiers.contains(KeyModifiers::ALT) =>
            {
                if let Some(form) = self.mcp.pending_form.as_mut() {
                    form.insert_char(c);
                }
            }
            // Left/Right/Home/End and anything else stay inside the form.
            _ => {}
        }
        true
    }

    /// Process a line of input in the TUI context.
    /// Run a `!` line as a shell command instead of a prompt.
    ///
    /// The gate comes first: a denial is reported and nothing runs, an ask
    /// raises the same Confirmation dialog `/`-destructive commands use, and
    /// only an allow reaches the dispatcher. The command then runs in its own
    /// task so a long build does not freeze the frame — its row is appended by
    /// the loop when the result arrives.
    fn run_bang_command(&mut self, text: &str, ui_state: &mut codape_ui::state::UiState) {
        let command = text.trim_start_matches('!').trim().to_string();
        if command.is_empty() {
            // A toast alone scrolls away; a usage error belongs in the
            // transcript, where the person who typed it will look.
            ui_state.messages.push(codape_ui::message_list::Message {
                role: codape_ui::message_list::MessageRole::System,
                content: "Usage: !<command>".into(),
                tool_name: None,
                streaming: false,
                folded: false,
                image: None,
            });
            ui_state.notifications.warn("Usage: !<command>");
            return;
        }
        self.history.push(text.to_string());
        ui_state.messages.push(codape_ui::message_list::Message {
            role: codape_ui::message_list::MessageRole::ToolCall,
            content: format!("$ {command}").into(),
            tool_name: Some(codape_tools::platform_shell_tool().into()),
            streaming: false,
            folded: false,
            image: None,
        });

        let checker = self
            .session
            .engine
            .as_ref()
            .map(codape_core::QueryEngine::permission_checker);
        let ask = checker.as_ref().and_then(|checker| {
            let checker = checker
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            shell_command_needs_approval(&checker, &command, codape_tools::platform_shell_tool())
        });
        if let Some(reason) = ask {
            // A mode-level refusal (plan mode) says why the command cannot
            // run at all; the same text is the confirmation prompt for an
            // ordinary "this needs approval", where the answer can unblock it.
            let allowed_by_answer = checker.as_ref().is_some_and(|checker| {
                !checker
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .mode()
                    .is_read_only()
            });
            if !allowed_by_answer {
                ui_state.messages.push(codape_ui::message_list::Message {
                    role: codape_ui::message_list::MessageRole::System,
                    content: format!("Not run: {command}\n({reason})").into(),
                    tool_name: None,
                    streaming: false,
                    folded: false,
                    image: None,
                });
                return;
            }
            self.permissions.pending_shell_command = Some(command.clone());
            ui_state
                .overlays
                .push(codape_ui::overlay::Overlay::Confirm {
                    message: format!("Run this command?\n{command}\n\n({reason})"),
                });
            return;
        }
        self.spawn_shell_command(command, ui_state);
    }

    /// Run the configured transcription command and put its text on the line.
    ///
    /// Nothing happens when no command is configured, except a message saying
    /// how to configure one. A key that silently did nothing would read as
    /// broken, and the person pressing it is exactly the one who needs to know
    /// that the microphone belongs to a command they have not written yet.
    fn start_voice_transcription(&self, ui_state: &mut codape_ui::state::UiState) {
        // The same gate `/voice` applies, for the same reason: the flag is how
        // a machine that must not listen says so, and a key that bypassed it
        // would make the flag advisory.
        if !self.options.feature_flags.voice_mode {
            ui_state
                .notifications
                .warn("Voice mode is off. Enable the voice_mode feature flag.");
            return;
        }
        let Some(command) = crate::voice_input::command_from_file(&Self::user_settings_path())
        else {
            ui_state.notifications.warn(
                "No voice command. Set voice.command in settings.json to a \
                 command that prints the transcript.",
            );
            return;
        };
        // A second press while one is running would start a second recorder on
        // one microphone; the state machine already knows it is busy, so the
        // guard is a read of it rather than a second flag.
        if ui_state.voice.is_active() {
            ui_state
                .notifications
                .info("Voice input is already running.");
            return;
        }
        ui_state.voice.start_listening();
        ui_state.voice.begin_transcribing();
        ui_state
            .notifications
            .info("Listening... (transcribing in the background)");

        let tx = self.voice_runs.tx.clone();
        let cwd = self.cwd.clone();
        tokio::spawn(async move {
            let outcome = run_voice_command(&cwd, &command).await;
            // A closed receiver means the TUI is gone; nothing left to tell.
            let _ = tx.send(VoiceResult { outcome });
        });
    }

    /// Put a finished transcription on the prompt line.
    ///
    /// Inserted at the cursor rather than replacing the line: the point of
    /// dictating is usually to add a sentence to what is already typed, and a
    /// replacement would throw away the half-written prompt the person was
    /// looking at when they pressed the key.
    fn apply_voice_result(result: VoiceResult, ui_state: &mut codape_ui::state::UiState) {
        match result.outcome {
            Ok(text) => {
                // `finish_transcribing` is the machine's own exit: it clears
                // the busy state and hands back the text, or keeps listening
                // when the recogniser heard nothing.
                if let Some(text) = ui_state.voice.finish_transcribing(text) {
                    ui_state.input.paste(&text);
                    ui_state
                        .notifications
                        .success("Transcribed onto the prompt.");
                } else {
                    ui_state.notifications.warn("Nothing was transcribed.");
                }
            }
            Err(error) => {
                ui_state.voice.fail(error.clone());
                ui_state
                    .notifications
                    .err(format!("Voice input failed: {error}"));
                // Back to idle so the next press is not refused as "already
                // running" — the error is in the transcript, and the retry is
                // the same key.
                ui_state.voice.retry();
            }
        }
    }

    /// Run one shell command in a task and hand its output back to the loop.
    fn spawn_shell_command(&self, command: String, ui_state: &mut codape_ui::state::UiState) {
        let Some(dispatcher) = self.agents.dispatcher.clone() else {
            ui_state.messages.push(codape_ui::message_list::Message {
                role: codape_ui::message_list::MessageRole::System,
                content: "No tool dispatcher is configured for this session.".into(),
                tool_name: None,
                streaming: false,
                folded: false,
                image: None,
            });
            return;
        };
        let tool = codape_tools::platform_shell_tool();
        let tx = self.shell_results.tx.clone();
        ui_state.notifications.info(format!(
            "Running {}",
            command.lines().next().unwrap_or_default()
        ));
        tokio::spawn(async move {
            let outcome = dispatcher
                .execute(
                    &format!("bang-{}", std::process::id()),
                    tool,
                    &serde_json::json!({ "command": command }),
                )
                .await;
            // A closed receiver means the TUI is gone; nothing left to tell.
            let _ = tx.send(ShellCommandResult {
                command,
                output: outcome.result.output,
                is_error: outcome.result.is_error,
            });
        });
    }

    /// Append a finished `!` command's output to the transcript.
    fn apply_shell_result(
        &self,
        result: ShellCommandResult,
        ui_state: &mut codape_ui::state::UiState,
    ) {
        if result.is_error {
            ui_state
                .notifications
                .err(format!("Command failed: {}", result.command));
        } else {
            ui_state
                .notifications
                .success(format!("Command finished: {}", result.command));
        }
        ui_state.messages.push(codape_ui::message_list::Message {
            role: codape_ui::message_list::MessageRole::ToolResult,
            content: result.output.into(),
            tool_name: Some(codape_tools::platform_shell_tool().into()),
            streaming: false,
            folded: false,
            image: None,
        });
        self.persist_interactive_snapshot(ui_state);
    }

    /// Append one system row to the transcript.
    fn push_system_row(
        ui_state: &mut codape_ui::state::UiState,
        content: impl Into<compact_str::CompactString>,
    ) {
        ui_state
            .messages
            .push(codape_ui::message_list::Message::text(
                codape_ui::message_list::MessageRole::System,
                content,
            ));
    }

    /// Add a transcript row for each picture attached to the prompt.
    ///
    /// The content stays the `[image: …]` caption: that is what the row shows
    /// when the terminal cannot draw the picture, and what a copy of the
    /// transcript produces. The decoded bytes live behind `image`, which the
    /// renderer prefers when it can.
    fn push_attached_images(
        ui_state: &mut codape_ui::state::UiState,
        images: &[codape_core::types::ImageBlock],
    ) {
        for image in images {
            let state = codape_ui::transcript_image::ImageState::new(image.clone());
            let caption = state.caption();
            ui_state.messages.push(codape_ui::message_list::Message {
                role: codape_ui::message_list::MessageRole::User,
                content: caption.into(),
                tool_name: None,
                streaming: false,
                folded: false,
                image: Some(state),
            });
        }
    }

    fn process_tui_input(
        &mut self,
        text: &str,
        ui_state: &mut codape_ui::state::UiState,
        thinking: &mut bool,
        phase: &mut InteractivePhase,
        query_done_rx: &mut Option<
            tokio::sync::oneshot::Receiver<(QueryEngine, Result<TerminalReason, String>)>,
        >,
        elicit_rx: &mut Option<tokio::sync::mpsc::Receiver<codape_tools::ElicitRequest>>,
        tui_elicit_rx: &mut Option<tokio::sync::mpsc::Receiver<TuiElicitationRequest>>,
        queued_prompts: &mut std::collections::VecDeque<String>,
    ) {
        // Clear previous turn's duration display so it doesn't linger.
        ui_state.statusline.last_duration = None;
        ui_state.statusline.thinking_started = None;
        ui_state.statusline.spinner_frame = 0;
        ui_state.messages.scroll_to_bottom();

        // A multi-field form is edited by the key handler, not by submitting
        // the main input line.
        if self.mcp.pending_form.is_some() {
            return;
        }

        // If there's a pending elicitation, treat this input as the answer.
        if let Some(tx) = self.mcp.pending_elicitation.take() {
            self.history.push(text.to_string());
            ui_state.messages.push(codape_ui::message_list::Message {
                role: codape_ui::message_list::MessageRole::User,
                content: text.into(),
                tool_name: None,
                streaming: false,
                folded: false,
                image: None,
            });
            let answer = serde_json::json!({ "answer": text });
            let _ = tx.send(answer);
            *thinking = true;
            *phase = InteractivePhase::Thinking;
            self.persist_interactive_snapshot(ui_state);
            return;
        }

        // A `!` line is a shell command, not a prompt: it runs through the
        // shell tool and never reaches the model. Checked before the slash
        // path so `!` cannot be captured by a slash command, and after the
        // elicitation answer above, where any text is an answer.
        if text.starts_with('!') {
            self.run_bang_command(text, ui_state);
            return;
        }

        self.history.push(text.to_string());

        // Add user message
        ui_state.messages.push(codape_ui::message_list::Message {
            role: codape_ui::message_list::MessageRole::User,
            content: text.into(),
            tool_name: None,
            streaming: false,
            folded: false,
            image: None,
        });

        // Attach `@path` mentions the way `--file` does: the token becomes a
        // `--- path ---` block before the turn is built, so the model reads
        // the file instead of spending a call finding it. The transcript keeps
        // the line as typed; a path that could not be attached stays in the
        // turn text and the person is told why.
        let mut expanded = text.to_string();
        if !text.starts_with('/') {
            let expansion = crate::file_mentions::expand(text, std::path::Path::new(&self.cwd));
            if expansion.changed_anything() {
                expanded = expansion.text;
            }
            if !expansion.images.is_empty() {
                let count = expansion.images.len();
                self.session.effects.pending_images.extend(expansion.images);
                ui_state.messages.push(codape_ui::message_list::Message {
                    role: codape_ui::message_list::MessageRole::System,
                    content: match count {
                        1 => "Attached 1 image to this prompt".to_string(),
                        other => format!("Attached {other} images to this prompt"),
                    }
                    .into(),
                    tool_name: None,
                    streaming: false,
                    folded: false,
                    image: None,
                });
            }
            if !expansion.skipped.is_empty() {
                ui_state.messages.push(codape_ui::message_list::Message {
                    role: codape_ui::message_list::MessageRole::System,
                    content: format!("Not attached: {}", expansion.skipped.join("; ")).into(),
                    tool_name: None,
                    streaming: false,
                    folded: false,
                    image: None,
                });
            }
            // The pictures this prompt carries belong to it, so they are drawn
            // under the line that attached them. Read, not drained: the turn
            // still has to send the bytes.
            Self::push_attached_images(ui_state, &self.session.effects.pending_images);
        }

        if text.starts_with('/') {
            let parts: Vec<&str> = text.split_whitespace().collect();
            let cmd_name = parts[0].trim_start_matches('/');
            let args: Vec<String> = parts[1..]
                .iter()
                .map(std::string::ToString::to_string)
                .collect();

            // Record here rather than in `execute_and_display_command`: the
            // built-ins below return before reaching it, so a history that
            // only saw registry commands left out half of what people type.
            self.command_history.append(cmd_name, &args);

            // Servers can discover prompts after they connect (and push
            // `prompts/list_changed`). Pick those up before resolving anything
            // that could name one.
            if cmd_name == "mcp" || cmd_name.starts_with("mcp__") {
                self.refresh_mcp_prompt_commands();
            }

            // Built-in REPL commands that bypass the registry. With slash
            // commands disabled none of these run either: they are still slash
            // commands, and executing them anyway made the flag only hide
            // them from `/help` (the non-TUI path already skipped them).
            if !self.options.no_slash_commands {
                match cmd_name {
                    "exit" | "quit" => {
                        self.running = false;
                        return;
                    }
                    "tokens" => {
                        self.execute_and_display_command("usage", &[], ui_state);
                        return;
                    }
                    "mcp" => {
                        let result = self.run_mcp_command(&args);
                        // `add`, `remove` and `test` need the MCP client,
                        // which the synchronous registry cannot reach. This
                        // path is not async, so it hands the work to the same
                        // off-thread channel `/plugin install` uses.
                        if let Some(deferred) = result.deferred.clone() {
                            self.pending_deferred = Some(deferred);
                            self.spawn_deferred_work();
                        }
                        ui_state.messages.push(codape_ui::message_list::Message {
                            role: codape_ui::message_list::MessageRole::System,
                            content: result.output.into(),
                            tool_name: None,
                            streaming: false,
                            folded: false,
                            image: None,
                        });
                        return;
                    }
                    "effort" => {
                        self.apply_effort_command(&args, ui_state);
                        return;
                    }
                    "compact" => {
                        let msg = self.compact_context(ui_state);
                        ui_state.notifications.info(&msg);
                        ui_state.messages.push(codape_ui::message_list::Message {
                            role: codape_ui::message_list::MessageRole::System,
                            content: msg.into(),
                            tool_name: None,
                            streaming: false,
                            folded: false,
                            image: None,
                        });
                        return;
                    }
                    "model" => {
                        if let Some(model) = args.first() {
                            self.set_model(ModelId::from_alias(model));
                            self.execute_and_display_command(cmd_name, &args, ui_state);
                        } else {
                            // Bare `/model` opens the chooser. Printing the
                            // current name and stopping there was what left a
                            // session with no way to change it but to remember
                            // an id.
                            self.open_model_picker(ui_state);
                        }
                        return;
                    }
                    "vim" => {
                        let ctx = self.build_context();
                        let result = self.commands.execute("vim", &ctx, &args);
                        let toggled = self.sync_command_state("vim", &result);
                        if toggled {
                            ui_state.notifications.info(&result.output);
                        }
                        ui_state.messages.push(codape_ui::message_list::Message {
                            role: codape_ui::message_list::MessageRole::System,
                            content: result.output.into(),
                            tool_name: None,
                            streaming: false,
                            folded: false,
                            image: None,
                        });
                        return;
                    }
                    "plan" => {
                        let registry_output =
                            self.commands.execute("plan", &self.build_context(), &args);
                        let body = ui_state.plan.render_detail();
                        show_detail_overlay(ui_state, "Current Plan", body);
                        if !registry_output.output.is_empty() {
                            ui_state.messages.push(codape_ui::message_list::Message {
                                role: codape_ui::message_list::MessageRole::System,
                                content: registry_output.output.into(),
                                tool_name: None,
                                streaming: false,
                                folded: false,
                                image: None,
                            });
                        }
                        return;
                    }
                    "resume" => {
                        if *thinking || query_done_rx.is_some() {
                            let message =
                                "Finish or cancel the active turn before resuming another session.";
                            ui_state.notifications.warn(message);
                            ui_state.messages.push(codape_ui::message_list::Message {
                                role: codape_ui::message_list::MessageRole::System,
                                content: message.into(),
                                tool_name: None,
                                streaming: false,
                                folded: false,
                                image: None,
                            });
                            return;
                        }
                        // With no argument, offer the sessions rather than
                        // silently taking the newest: "resume" with nothing
                        // after it is a request to choose, and picking the
                        // latest on the person's behalf made the one case they
                        // could not see the one that decided for them. The
                        // row accepts through `act_on_list_choice`, which
                        // takes the same path `/resume <id>` does.
                        //
                        // `has_modal`, not `is_active`: the `/` completion
                        // palette for the command being typed is up by
                        // definition, and asking whether *any* overlay existed
                        // made this branch unreachable from the command line.
                        if args.is_empty() && !ui_state.overlays.has_modal() {
                            let picker = self.session_choices();
                            Self::open_list(ui_state, picker);
                            return;
                        }
                        match self.resume_tui_session(args.first().map(String::as_str), ui_state) {
                            Ok(_) => {}
                            Err(err) => {
                                ui_state.notifications.err(&err);
                                ui_state.messages.push(codape_ui::message_list::Message {
                                    role: codape_ui::message_list::MessageRole::System,
                                    content: format!("Error: {err}").into(),
                                    tool_name: None,
                                    streaming: false,
                                    folded: false,
                                    image: None,
                                });
                            }
                        }
                        return;
                    }
                    "activity" => {
                        let body = if ui_state.activity_log.is_empty() {
                            "No recent activity yet.".to_string()
                        } else {
                            ui_state.activity_log.join("\n")
                        };
                        show_detail_overlay(ui_state, "Recent Activity", body);
                        return;
                    }
                    "diff" => {
                        self.show_diff_pane(ui_state, &args);
                        return;
                    }
                    "open" => {
                        if args.is_empty() {
                            ui_state.messages.push(codape_ui::message_list::Message {
                                role: codape_ui::message_list::MessageRole::System,
                                content: "Usage: /open <path>".into(),
                                tool_name: None,
                                streaming: false,
                                folded: false,
                                image: None,
                            });
                            ui_state.notifications.warn("Usage: /open <path>");
                            return;
                        }
                        let raw_path = std::path::PathBuf::from(&args[0]);
                        let path = if raw_path.is_absolute() {
                            raw_path
                        } else {
                            std::path::Path::new(&self.cwd).join(raw_path)
                        };
                        match std::fs::read_to_string(&path) {
                            Ok(content) => {
                                // A view of its own: the diff that was open
                                // stays on the shelf behind it, one tab key
                                // away.
                                ui_state.pane_show(args[0].clone(), content, false);
                                ui_state.layout_mode =
                                    codape_ui::state::LayoutMode::HorizontalSplit {
                                        left_percent: 50,
                                    };
                                ui_state
                                    .notifications
                                    .success(format!("Opened {}", args[0]));
                                push_activity_row(ui_state, &format!("Opened {}", args[0]));
                                self.persist_interactive_snapshot(ui_state);
                            }
                            Err(err) => {
                                let detail = format!("Failed to open {}: {}", args[0], err);
                                ui_state.notifications.err(&detail);
                                show_detail_overlay(ui_state, "Failure Details", detail.clone());
                                ui_state.messages.push(codape_ui::message_list::Message {
                                    role: codape_ui::message_list::MessageRole::System,
                                    content: detail.into(),
                                    tool_name: None,
                                    streaming: false,
                                    folded: false,
                                    image: None,
                                });
                            }
                        }
                        return;
                    }
                    "keybindings" => {
                        // Reading the file again is what makes the command
                        // useful: otherwise the table it prints is only what
                        // startup saw, and a person who just edited the file
                        // would be told their edit did nothing.
                        self.reload_keybindings();
                        Self::push_system_row(ui_state, self.handle_keybindings_command());
                        return;
                    }
                    "ide" => {
                        // The same text `codape ide` prints: the editor's MCP
                        // snippet and the daemon a bridge would reach from here.
                        Self::push_system_row(ui_state, crate::ide_bridge::describe());
                        return;
                    }
                    "style" => {
                        Self::push_system_row(ui_state, self.handle_output_style_command(&args));
                        return;
                    }
                    "macro" => {
                        match self.handle_macro_command(&args) {
                            MacroCommandOutcome::Message(message) => {
                                ui_state.messages.push(codape_ui::message_list::Message {
                                    role: codape_ui::message_list::MessageRole::System,
                                    content: message.into(),
                                    tool_name: None,
                                    streaming: false,
                                    folded: false,
                                    image: None,
                                });
                            }
                            MacroCommandOutcome::Run(commands) => {
                                for command in commands {
                                    self.execute_single_command(&command, &mut *ui_state);
                                }
                            }
                        }
                        return;
                    }
                    _ => {}
                }
            }

            // Check for macro expansion first. A macro expands into slash
            // commands, so it is subject to the same switch.
            if !self.options.no_slash_commands
                && self.macro_registry.has(cmd_name)
                && let Some(commands) = self.macro_registry.get(cmd_name)
            {
                let cmds: Vec<String> = commands.to_vec();
                for macro_cmd in cmds {
                    self.execute_single_command(&macro_cmd, ui_state);
                }
                return;
            }

            // Check for pipe operator
            if text.contains('|') {
                self.execute_piped_commands(text, ui_state);
                return;
            }

            // Check for destructive command confirmation
            if let Some(cmd) = self.commands.find(cmd_name)
                && cmd.destructive
            {
                self.permissions.pending_destructive_cmd = Some((cmd_name.to_string(), args));
                ui_state
                    .overlays
                    .push(codape_ui::overlay::Overlay::Confirm {
                        message: format!(
                            "Are you sure you want to run /{}? This action may be destructive.",
                            cmd.name
                        ),
                    });
                return;
            }

            // Execute the command directly
            self.execute_and_display_command(cmd_name, &args, ui_state);

            // A prompt command (a Markdown file in `.codape/commands/`)
            // expanded into text meant to become a turn. The registry cannot
            // start one — its handlers are synchronous — so it hands the text
            // over here, where the engine is reachable. A turn already running
            // takes precedence: the expansion is queued like a typed prompt,
            // and the idle boundary picks it up when the current turn ends.
            if let Some(prompt) = self.session.effects.pending_submit_prompt.take() {
                ui_state.messages.push(codape_ui::message_list::Message {
                    role: codape_ui::message_list::MessageRole::User,
                    content: prompt.clone().into(),
                    tool_name: None,
                    streaming: false,
                    folded: false,
                    image: None,
                });
                if self.session.engine.is_some()
                    && !*thinking
                    && query_done_rx.is_none()
                    && !ui_state.overlays.is_active()
                {
                    self.mods.auto_turns = 0;
                    self.mods.prompts_this_turn = 0;
                    self.start_tui_query(
                        prompt,
                        ui_state,
                        thinking,
                        phase,
                        query_done_rx,
                        elicit_rx,
                        tui_elicit_rx,
                    );
                } else {
                    queued_prompts.push_back(prompt);
                }
            }
        } else if self.session.engine.is_some() {
            // A person submitted a prompt: the auto-turn chain starts over.
            self.mods.auto_turns = 0;
            self.mods.prompts_this_turn = 0;
            self.start_tui_query(
                expanded,
                ui_state,
                thinking,
                phase,
                query_done_rx,
                elicit_rx,
                tui_elicit_rx,
            );
        } else if *thinking || query_done_rx.is_some() {
            // A person submitted a prompt, even though it waits for the
            // running turn; it resets the loop guard when it is started.
            self.mods.auto_turns = 0;
            self.mods.prompts_this_turn = 0;
            queued_prompts.push_back(expanded);
            ui_state.messages.push(codape_ui::message_list::Message {
                role: codape_ui::message_list::MessageRole::System,
                content: "[Queued until current turn finishes]".into(),
                tool_name: None,
                streaming: false,
                folded: false,
                image: None,
            });
        } else {
            ui_state.messages.push(codape_ui::message_list::Message {
                role: codape_ui::message_list::MessageRole::Assistant,
                content: "[No engine configured]".into(),
                tool_name: None,
                streaming: false,
                folded: false,
                image: None,
            });
        }
    }

    fn start_tui_query(
        &mut self,
        prompt: String,
        ui_state: &mut codape_ui::state::UiState,
        thinking: &mut bool,
        phase: &mut InteractivePhase,
        query_done_rx: &mut Option<
            tokio::sync::oneshot::Receiver<(QueryEngine, Result<TerminalReason, String>)>,
        >,
        elicit_rx: &mut Option<tokio::sync::mpsc::Receiver<codape_tools::ElicitRequest>>,
        tui_elicit_rx: &mut Option<tokio::sync::mpsc::Receiver<TuiElicitationRequest>>,
    ) {
        ui_state.statusline.last_duration = None;
        ui_state.statusline.thinking_started = None;
        ui_state.statusline.spinner_frame = 0;
        ui_state.messages.scroll_to_bottom();
        ui_state.messages.push(codape_ui::message_list::Message {
            role: codape_ui::message_list::MessageRole::Assistant,
            content: "".into(),
            tool_name: None,
            streaming: true,
            folded: false,
            image: None,
        });

        let options = self.build_submit_options();
        let mut engine = self.session.engine.take().unwrap();
        engine.set_fallback_model(self.model.fallback_model.clone());
        // The engine moves into the task below, so the handle is what Ctrl+C
        // can reach: without it the key abandoned the result while the work
        // carried on.
        self.running_query = Some(engine.interrupt_handle());
        let (tx, rx) = tokio::sync::oneshot::channel();
        let (elicit_tx, erx) = tokio::sync::mpsc::channel(4);
        let (tui_elicit_tx, terx) = tokio::sync::mpsc::channel(1);
        engine.set_elicitation_handler(Box::new(TuiElicitationHandler::new(tui_elicit_tx)));
        if let Some(ref dispatcher) = self.agents.dispatcher {
            dispatcher.set_elicit_tx(Some(elicit_tx));
        }
        self.ui.query_start_time = Some(std::time::Instant::now());
        ui_state.plan.reset();
        ui_state.permission_bar.clear_status();
        set_plan_step(ui_state, "Planning next step");
        push_activity_row(ui_state, "Planning next step");
        self.persist_interactive_snapshot(ui_state);
        tokio::spawn(async move {
            let result = engine.submit_streaming(prompt, options).await;
            let _ = tx.send((engine, result));
        });
        *query_done_rx = Some(rx);
        *elicit_rx = Some(erx);
        *tui_elicit_rx = Some(terx);
        *thinking = true;
        *phase = InteractivePhase::Planning;
    }

    async fn respond_to_confirmation(
        &self,
        request: ConfirmationRequest,
        response: ConfirmationResponse,
        ui_state: &mut codape_ui::state::UiState,
        phase: &mut InteractivePhase,
    ) {
        if let Some(bus) = self.permissions.confirmation_bus.as_ref() {
            let _ = bus.respond(&request.id, response).await;
        }

        let args = permission_request_args(&request.arguments);
        let activity = ToolCall::summarize_activity(&request.tool_name, &args);
        let approved = matches!(
            response,
            ConfirmationResponse::Approved | ConfirmationResponse::ApproveSession
        );
        let resolution = match response {
            ConfirmationResponse::Approved => format!("approved {activity}"),
            ConfirmationResponse::ApproveSession => {
                format!("approved {activity} for the session")
            }
            ConfirmationResponse::Denied => format!("denied {activity}"),
        };

        clear_permission_overlay(ui_state);
        ui_state.permission_bar.set_resolution(approved, activity);
        push_activity_row(ui_state, &resolution);
        phase.note_tool_end();

        if approved {
            ui_state.notifications.success(&resolution);
        } else {
            ui_state.notifications.warn(&resolution);
        }
        self.persist_interactive_snapshot(ui_state);
    }

    /// Stop the running query, and close the TUI's side of it.
    ///
    /// Ctrl+C and Esc mean the same thing here — end the turn — and the two
    /// sequences had already drifted into near-duplicates that differed only in
    /// the word appended to the streaming message. Esc in the *default*
    /// (non-Vim) mode never reached either of them, so "Esc stops the run" was
    /// only true with Vim mode on.
    // `query_done_rx` is taken by reference only to keep the receiver alive;
    // the caller needs the same binding mutably for the next turn, so the
    // signature stays `&mut`.
    #[allow(clippy::needless_pass_by_ref_mut)]
    fn stop_running_query(
        &mut self,
        ui_state: &mut codape_ui::state::UiState,
        thinking: &mut bool,
        phase: &mut InteractivePhase,
        query_done_rx: &mut Option<
            tokio::sync::oneshot::Receiver<(QueryEngine, Result<TerminalReason, String>)>,
        >,
        elicit_rx: &mut Option<tokio::sync::mpsc::Receiver<codape_tools::ElicitRequest>>,
        tui_elicit_rx: &mut Option<tokio::sync::mpsc::Receiver<TuiElicitationRequest>>,
        marker: &str,
    ) {
        // Tell the engine to stop before letting go of its result: the turn is
        // abandoned *and* ended.
        if let Some(handle) = self.running_query.take() {
            handle.interrupt();
        }
        *thinking = false;
        phase.reset();
        // The engine is inside the spawned turn task. Dropping the receiver
        // here would drop the engine with it, so the next prompt would find
        // "No engine configured". Keep the receiver: the normal completion
        // branch restores the engine; a prompt typed meanwhile is queued and
        // starts once it is back.
        let _ = query_done_rx;
        *elicit_rx = None;
        *tui_elicit_rx = None;
        self.mcp.pending_elicitation = None;
        self.mcp.pending_form = None;
        clear_permission_overlay(ui_state);
        if let Some(last) = ui_state.messages.messages.iter_mut().rev().find(|msg| {
            msg.role == codape_ui::message_list::MessageRole::Assistant && msg.streaming
        }) {
            let mut msg = last.content.to_string();
            msg.push_str(marker);
            last.content = msg.into();
        }
        // Clears the streaming flag on the answer row the marker was just
        // appended to, and on the reasoning row that ended with the same
        // stream: left streaming, it keeps drawing dim, which reads as "still
        // arriving".
        finish_streamed_rows(ui_state);
        if let Some(ref dispatcher) = self.agents.dispatcher {
            dispatcher.set_elicit_tx(None);
        }
    }

    /// Execute a single command through the registry and display the result in the TUI.
    fn execute_and_display_command(
        &mut self,
        cmd_name: &str,
        args: &[String],
        ui_state: &mut codape_ui::state::UiState,
    ) {
        // `/rewind` needs the session and the checkpoint store, which the
        // registry cannot reach; it is handled here so the TUI path restores
        // files the same way the non-TUI path does.
        if cmd_name == "rewind" {
            // With no number, the command opens the same list its key does.
            // Printing the usage line was the old behaviour, and it made a
            // person read the count off the usage text and retype a number.
            if args.is_empty() {
                let picker = self.rewind_points();
                Self::open_list(ui_state, picker);
                return;
            }
            let message = args
                .first()
                .and_then(|value| value.parse::<usize>().ok())
                .map_or_else(
                    || "Usage: /rewind [<message-number>]".to_string(),
                    |n| match self.perform_rewind(n) {
                        Ok((removed, restored, removed_files)) => format!(
                            "Rewound to message {n}. {removed} messages removed. {restored} \
                             file(s) restored, {removed_files} created file(s) removed."
                        ),
                        Err(error) => error,
                    },
                );
            ui_state.messages.push(codape_ui::message_list::Message {
                role: codape_ui::message_list::MessageRole::System,
                content: message.into(),
                tool_name: None,
                streaming: false,
                folded: false,
                image: None,
            });
            return;
        }
        // A bare `/theme` and a bare `/plugin` open the list rather than
        // printing one. Both commands' no-argument forms exist to answer "what
        // is there and what am I on", which is a question a list answers
        // better than a paragraph — and the row is the way to change it.
        if args.is_empty()
            && matches!(cmd_name, "theme" | "plugin")
            && !ui_state.overlays.has_modal()
        {
            let picker = if cmd_name == "theme" {
                self.theme_choices(ui_state)
            } else {
                self.plugin_choices()
            };
            Self::open_list(ui_state, picker);
            return;
        }
        // `/settings` is the menu under its command name, plus the direct form
        // for a script or for a person who would rather type the value than
        // cycle to it: a bare name is for browsing, and forcing an argument
        // through a dialog would only make the command worse than the file.
        if cmd_name == "settings" {
            match args {
                [] => {
                    if ui_state.overlays.has_modal() {
                        return;
                    }
                    let picker = self.settings_choices();
                    ui_state.overlays.pop_palette();
                    ui_state
                        .overlays
                        .push(codape_ui::overlay::Overlay::Settings(picker));
                }
                [key] => {
                    let lines = Self::describe_settings();
                    let found = lines
                        .into_iter()
                        .find(|line| line.0 == *key)
                        .map(|line| line.1);
                    match found {
                        Some(value) => ui_state.notifications.info(format!("{key}: {value}")),
                        None => ui_state
                            .notifications
                            .warn(format!("No setting named {key}.")),
                    }
                }
                [key, rest @ ..] => {
                    self.set_setting_value(key, &rest.join(" "), ui_state);
                }
            }
            return;
        }
        let ctx = self.build_context();
        let result = self.commands.execute(cmd_name, &ctx, args);
        self.sync_command_state(cmd_name, &result);
        if cmd_name == "theme"
            && result.state_changed
            && let Some(theme_name) = args.first()
        {
            if self.apply_tui_theme(ui_state, theme_name) {
                ui_state
                    .notifications
                    .info(format!("Theme changed to: {theme_name}"));
            } else {
                // The command accepted the name (it is installed), but
                // the file failed to parse or register. The settings file
                // already holds the name; say the theme is not live.
                ui_state
                    .notifications
                    .warn(format!("Theme could not be loaded: {theme_name}"));
            }
        }

        if cmd_name == "clear" && self.commands.find("clear").is_some() {
            // Whatever the registry said about the message count, the session
            // is cleared here, and the message says that rather than echoing
            // how empty it already was.
            let message = self.perform_session_clear();
            self.clear_tui_session(ui_state, message);
            return;
        }

        let output = self.with_backfill_report(cmd_name, &result.output);
        ui_state.messages.push(codape_ui::message_list::Message {
            role: if result.scrollable {
                codape_ui::message_list::MessageRole::Assistant
            } else {
                codape_ui::message_list::MessageRole::System
            },
            content: output.into(),
            tool_name: None,
            streaming: false,
            folded: false,
            image: None,
        });
    }

    /// Carry out queued work in the TUI and put its report on screen.
    ///
    /// The install runs in a task: cloning a repository or downloading an
    /// archive must not freeze the frame that is drawing the spinner. The
    /// result arrives through the same channel a `!` command uses.
    fn spawn_deferred_work(&mut self) {
        let Some(deferred) = self.pending_deferred.take() else {
            return;
        };
        let cwd = self.cwd.clone();
        let tx = self.shell_results.tx.clone();
        // `/hooks test` needs the installed executor, which the task cannot
        // borrow from the loop. Both are captured now, before the spawn.
        let hook_executor = self
            .session
            .engine
            .as_ref()
            .map(codape_core::QueryEngine::hook_executor);
        let session_id = self
            .session
            .engine
            .as_ref()
            .map_or_else(String::new, |engine| {
                engine.session().session_id.to_string()
            });
        tokio::spawn(async move {
            // The report goes back through the shell-result channel, which
            // every off-thread command already uses; a closed receiver means
            // the TUI is gone and there is nobody left to tell.
            let (command, output) = match deferred {
                codape_commands::CommandDeferred::PluginInstall { source } => (
                    format!("/plugin install {source}"),
                    Self::install_plugin_from(&cwd, &source).await,
                ),
                codape_commands::CommandDeferred::McpAdd {
                    name,
                    target,
                    remote,
                } => (
                    format!("/mcp add {name}"),
                    Self::mcp_add(&cwd, &name, &target, remote),
                ),
                codape_commands::CommandDeferred::McpRemove { name } => {
                    (format!("/mcp remove {name}"), Self::mcp_remove(&cwd, &name))
                }
                codape_commands::CommandDeferred::McpTest { name } => (
                    format!("/mcp test {name}"),
                    Self::mcp_test(&cwd, &name).await,
                ),
                codape_commands::CommandDeferred::HookFire { event } => {
                    // The engine cannot move into this task, but the executor
                    // it holds is an `Arc`.
                    match hook_executor {
                        Some(executor) => (
                            format!("/hooks test {event}"),
                            Self::fire_hook_for_test(executor, &event, &session_id).await,
                        ),
                        None => (
                            format!("/hooks test {event}"),
                            format!("No session engine, so the '{event}' hook cannot be fired."),
                        ),
                    }
                }
                // Both reach the network, so they run in this task rather
                // than on the loop that draws the frame.
                codape_commands::CommandDeferred::Upgrade => {
                    ("/upgrade".to_string(), Self::upgrade().await)
                }
                codape_commands::CommandDeferred::ReleaseNotes => {
                    ("/release-notes".to_string(), Self::release_notes().await)
                }
            };
            let _ = tx.send(ShellCommandResult {
                command,
                output,
                is_error: false,
            });
        });
    }

    /// Clear the session and say what happened.
    ///
    /// One implementation for every entry point, because `/clear` that reports
    /// success and leaves the conversation in place is worse than no `/clear`
    /// at all — and the interactive, headless, and scripted paths had drifted
    /// into exactly that: only the interactive one cleared anything.
    fn perform_session_clear(&mut self) -> String {
        let removed = self
            .session
            .engine
            .as_ref()
            .map_or(0, |engine| engine.session().messages.len());

        if let Some(ref mut engine) = self.session.engine {
            let mut session = engine.session().clone();
            session.messages.clear();
            engine.set_session(session);
        }
        self.history.clear();
        self.session.effects = SessionEffects::default();
        // The todo list belongs to the conversation it was written for. A
        // cleared session that kept the old rows would show a plan nothing in
        // the transcript refers to.
        if let Some(dispatcher) = self.agents.dispatcher.as_deref() {
            dispatcher.todo_store().clear();
        }

        if removed == 0 {
            "Session cleared. (There was nothing in it.)".to_string()
        } else {
            format!("Session cleared. ({removed} message(s) removed)")
        }
    }

    fn clear_tui_session(&mut self, ui_state: &mut codape_ui::state::UiState, message: String) {
        let prior_session_id = self.current_session_id();
        self.history.clear();
        ui_state.messages = codape_ui::message_list::MessageView::new(1000);
        ui_state.overlays.clear();
        ui_state.notifications.dismiss_all();
        ui_state.input = codape_ui::input::InputBuffer::new();
        ui_state.plan.reset();
        ui_state.todos.clear();
        ui_state.activity_log.clear();
        ui_state.permission_bar.clear_status();
        clear_permission_overlay(ui_state);
        ui_state.statusline.last_duration = None;
        ui_state.statusline.thinking = false;
        ui_state.statusline.thinking_label = None;
        ui_state.messages.push(codape_ui::message_list::Message {
            role: codape_ui::message_list::MessageRole::System,
            content: message.into(),
            tool_name: None,
            streaming: false,
            folded: false,
            image: None,
        });
        self.clear_interactive_snapshot(prior_session_id.as_deref());
    }

    /// Execute piped commands: split on `|`, run sequentially, pass output as pipe_input.
    fn execute_piped_commands(&mut self, text: &str, ui_state: &mut codape_ui::state::UiState) {
        let segments: Vec<&str> = text.trim_start_matches('/').split('|').collect();
        let mut pipe_input: Option<String> = None;
        let mut outputs = Vec::new();

        for segment in &segments {
            let segment = segment.trim();
            if segment.is_empty() {
                continue;
            }
            let parts: Vec<&str> = segment.split_whitespace().collect();
            // Every segment but the first still carries its slash: the whole
            // line was trimmed once, not per segment, so `/version | /env`
            // splits into "/version" and "/env".
            let cmd_name = parts[0].trim_start_matches('/');
            let args: Vec<String> = parts[1..]
                .iter()
                .map(std::string::ToString::to_string)
                .collect();

            self.command_history.append(cmd_name, &args);

            let mut ctx = self.build_context();
            ctx.pipe_input = pipe_input;

            let result = self.commands.execute(cmd_name, &ctx, &args);
            self.sync_command_state(cmd_name, &result);
            outputs.push(result.output.clone());
            pipe_input = Some(result.output);
        }

        let combined = outputs.join("\n---\n");
        ui_state.messages.push(codape_ui::message_list::Message {
            role: codape_ui::message_list::MessageRole::Assistant,
            content: combined.into(),
            tool_name: None,
            streaming: false,
            folded: false,
            image: None,
        });
    }

    /// Execute a single command string (from macro expansion) in the TUI.
    fn execute_single_command(&mut self, cmd_str: &str, ui_state: &mut codape_ui::state::UiState) {
        let trimmed = cmd_str.trim();
        if trimmed.starts_with('/') {
            let parts: Vec<&str> = trimmed.split_whitespace().collect();
            let cmd_name = parts[0].trim_start_matches('/');
            let args: Vec<String> = parts[1..]
                .iter()
                .map(std::string::ToString::to_string)
                .collect();
            self.command_history.append(cmd_name, &args);
            if cmd_name.starts_with("mcp__") {
                self.refresh_mcp_prompt_commands();
            }
            let ctx = self.build_context();
            let result = self.commands.execute(cmd_name, &ctx, &args);
            self.sync_command_state(cmd_name, &result);
            ui_state.messages.push(codape_ui::message_list::Message {
                role: if result.scrollable {
                    codape_ui::message_list::MessageRole::Assistant
                } else {
                    codape_ui::message_list::MessageRole::System
                },
                content: result.output.into(),
                tool_name: None,
                streaming: false,
                folded: false,
                image: None,
            });
        } else {
            // Non-command string: treat as a user message
            ui_state.messages.push(codape_ui::message_list::Message {
                role: codape_ui::message_list::MessageRole::System,
                content: format!("[Macro] {trimmed}").into(),
                tool_name: None,
                streaming: false,
                folded: false,
                image: None,
            });
        }
    }

    /// Apply `/rewind <n>`: truncate the conversation and undo the file edits
    /// the removed tool calls made.
    ///
    /// `n` is how many messages to keep, so `n == message_count` is a no-op
    /// rather than an error — the registry's `/rewind` has always said so, and
    /// the rewind list offers the newest message as its first row, which is
    /// exactly that number. Rejecting it made the row the highlight starts on
    /// fail every time.
    ///
    /// Returns `(messages_removed, files_restored, created_files_removed)`.
    fn perform_rewind(&mut self, n: usize) -> Result<(usize, usize, usize), String> {
        let Some(engine) = self.session.engine.as_mut() else {
            return Err("No engine configured.".to_string());
        };
        let mut session = engine.session().clone();
        if n > session.messages.len() {
            return Err(format!(
                "Message {n} not found. Session has {} messages.",
                session.messages.len()
            ));
        }
        let removed = session.messages.len() - n;
        // The tool calls this rewind undoes, by id: the checkpoint store can
        // then restore the files those calls wrote.
        let undone_call_ids: std::collections::HashSet<String> = session
            .messages
            .iter()
            .skip(n)
            .filter_map(|message| match &message.content {
                codape_core::types::MessageContent::ToolCall(call) => Some(call.id.clone()),
                codape_core::types::MessageContent::ToolResult(result) => {
                    Some(result.tool_call_id.clone())
                }
                _ => None,
            })
            .collect();
        session.messages.truncate(n);
        engine.set_session(session);
        // Only a rewind that removed something touches the prompt history. A
        // no-op rewind (`n == message_count`) must not: history holds one entry
        // per prompt, not per message, so truncating it by a message count
        // would cut prompts the rewrite never asked to remove.
        if removed > 0 {
            self.history.truncate(n);
        }

        let (restored, removed_files) = self.checkpoint_store.as_ref().map_or((0, 0), |store| {
            let report = store.restore(&undone_call_ids);
            (report.restored.len(), report.removed.len())
        });
        Ok((removed, restored, removed_files))
    }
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
