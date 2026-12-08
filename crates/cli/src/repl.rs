//! REPL loop — interactive conversation with the QueryEngine.

use crate::session_resume;
use anyhow::Result;
use codape_agents::manager::{AgentManager, ParentContextSnapshot};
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
/// The session state the loop holds, now defined in `codape-session`.
///
/// Re-exported at the `repl` path because the slice files reach them through
/// `use super::*`, and because keeping the name here is what lets the host
/// extraction proceed one struct at a time rather than all at once.
pub(crate) use codape_session::host_structs::{
    AgentRuntime, ArtifactPublishing, BackgroundWork, HookState, McpState, MemoryState, ModState,
    ModelSettings, PluginState, SessionHandles, SessionOptions, SessionPermissions, ToolActivity,
};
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
    BackgroundTaskResult, BetaGatedWorkflowTool, FileChangeBatch, HeadlessTurnGuard,
    HookFileWatcher, MacroCommandOutcome, TranscriptSink, TuiElicitationHandler,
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
