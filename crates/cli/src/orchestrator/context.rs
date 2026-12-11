//! The session context: resolved settings, options, and phase-produced state.
//!
//! [`SessionContext`] is the shared state every startup phase reads and
//! writes. Its sixty-odd fields used to live flat on the struct; they are
//! grouped by meaning so each phase's touch points read as a path
//! (`ctx.mcp.manager`, `ctx.limits.max_turns`) instead of one undifferentiated
//! list.

use codape_config::Settings;
#[cfg(feature = "enterprise")]
use codape_config::{LoadingBarrier, RemoteManagedSettings};
use codape_core::types::ModelId;
use codape_session::mcp_elicitation::SessionElicitationHandler;
use std::sync::Arc;

use super::{TelemetrySessionGuard, TelemetryUploaderGuard};

/// Settings and their resolution state.
#[derive(Debug, Default)]
pub struct ResolvedConfig {
    /// Resolved settings after all merges
    /// (defaults → user → project → local → remote).
    pub settings: Option<Settings>,
    /// Whether the workspace was trusted for this run.
    ///
    /// Resolved during LoadSettings. Defaults to `true` so a caller that
    /// never runs that phase keeps the pre-trust behavior; every production
    /// entry point resolves it before InitPlugins, which is what the value
    /// gates: repository-owned `.codape/plugins` are only loaded for a
    /// trusted workspace.
    pub workspace_trusted: bool,
    /// Remote managed settings (if fetched). Enterprise feature only.
    #[cfg(feature = "enterprise")]
    pub remote_settings: Option<RemoteManagedSettings>,
    /// Loading barrier for remote settings (if configured). Enterprise feature only.
    #[cfg(feature = "enterprise")]
    pub remote_barrier: Option<LoadingBarrier>,
    /// Custom settings path.
    pub settings_path: Option<std::path::PathBuf>,
    /// Marketplaces configured in settings.
    pub marketplaces: Vec<codape_config::MarketplaceSetting>,
}

/// Model selection: which model, chosen how, and the reasoning knobs.
#[derive(Debug, Default)]
pub struct ModelSelection {
    /// Resolved model to use.
    pub current: Option<ModelId>,
    /// True when `--model` was given on the command line.
    ///
    /// A named custom agent may supply a model, but an explicit CLI choice is
    /// more specific and wins.
    pub explicit: bool,
    /// Fallback model.
    pub fallback: Option<ModelId>,
    /// Reasoning effort.
    pub effort: Option<String>,
    /// Beta features.
    pub betas: Vec<String>,
}

/// What the run was asked to work with: directories, files, prompts, identity.
#[derive(Debug, Default)]
pub struct SessionInputs {
    /// Working directory for the session.
    pub cwd: String,
    /// Session name for transcript naming.
    pub session_name: Option<String>,
    /// Additional directories in context.
    pub add_dir: Vec<String>,
    /// Files included in context.
    pub file: Vec<std::path::PathBuf>,
    /// Images attached to the prompt (`--image`), already base64-encoded.
    pub images: Vec<codape_core::types::ImageBlock>,
    /// Custom system prompt.
    pub system_prompt: Option<String>,
    /// Text appended to the default system prompt.
    ///
    /// Independent of [`system_prompt`](Self::system_prompt): when both are
    /// set, the replacement supplies the base and this text still applies.
    pub append_system_prompt: Option<String>,
    /// Agent to use.
    pub agent: Option<String>,
    /// Worktree mode.
    pub worktree: bool,
    /// Fork from session.
    pub fork_session: Option<String>,
    /// Load from PR.
    pub from_pr: Option<String>,
    /// The rendered pull-request context fetched for `--from-pr`.
    pub from_pr_context: Option<String>,
    /// Show setting sources.
    pub setting_sources: bool,
    /// True for `--print`, a piped prompt, or any session without a terminal.
    ///
    /// Server-initiated elicitation has nobody to ask in those modes, so the
    /// installed handler declines instead of reaching for stdin.
    pub non_interactive: bool,
}

/// Who is allowed to do what without asking.
#[derive(Debug, Default)]
pub struct PermissionOptions {
    /// Whether to skip permission prompts.
    pub skip_permissions: bool,
    /// Allowed tools.
    pub allowed_tools: Vec<String>,
    /// Whether a headless run may negotiate tool approvals over stdin.
    ///
    /// Requires all three of `--print`, `--output-format stream-json`, and a
    /// positional prompt: the protocol sink exists to carry the request out,
    /// and stdin must be free to carry the answer in.
    pub headless_permission_control: bool,
}

/// How the session talks to whoever is watching.
#[derive(Debug, Default)]
pub struct OutputOptions {
    /// Output format preference.
    pub output_format: String,
    /// Input format.
    pub input_format: String,
    /// JSON schema for structured output.
    pub json_schema: Option<String>,
    /// Whether stream-json frames carry each tool call's own input
    /// (`--verbose-tool-input`).
    pub verbose_tool_input: bool,
    /// The surface a headless run presents itself as (`--surface` /
    /// `CODAPE_SURFACE`), validated at parse time. `None` means the run says what
    /// it is: the terminal, in the interactive loop.
    pub surface: Option<String>,
    /// Replay user messages.
    pub replay_user_messages: bool,
    /// Include partial messages.
    pub include_partial_messages: bool,
    /// Whether session persistence is disabled.
    pub no_persistence: bool,
    /// Whether slash commands are disabled.
    pub no_slash_commands: bool,
    /// Debug file path.
    pub debug_file: Option<std::path::PathBuf>,
    /// Verbose mode.
    pub verbose: bool,
    /// Debug mode.
    pub debug: bool,
    /// Bare output (no decorations).
    pub bare: bool,
    /// Brief output (concise).
    pub brief: bool,
}

/// Resource bounds for the run.
#[derive(Debug, Default)]
pub struct RunLimits {
    /// Maximum number of turns.
    pub max_turns: Option<u32>,
    /// Wall-clock budget for the run, in seconds.
    pub time_budget: Option<u64>,
    /// Paths the request requires as output; a headless turn that ends
    /// without them is continued.
    pub require_artifacts: Vec<std::path::PathBuf>,
    /// Whether an existing deliverable that answers with a placeholder counts as
    /// unfinished (--require-values).
    pub require_values: bool,
    /// Whether the request text is read for required output paths. Off for
    /// tasks whose deliverable is the working tree, and for requests that
    /// quote build logs: a path mentioned near an output verb in pasted log
    /// output is not a deliverable, and pursuing it wastes the run.
    pub infer_artifacts: bool,
    /// Whether a headless run reviews its own working-tree diff before it
    /// reports (`--verify-on-finish`).
    pub verify_on_finish: bool,
}

/// MCP state and configuration.
#[derive(Debug, Default)]
pub struct McpContext {
    /// MCP server connections initialized.
    pub ready: bool,
    /// Live MCP servers and their discovered tools, kept for the session so
    /// the tools can be registered into the tool registry.
    pub manager: Option<Arc<codape_mcp::manager::McpManager>>,
    /// Answers questions MCP servers ask of the user, kept for the session.
    pub elicitation: Option<Arc<SessionElicitationHandler>>,
    /// MCP config path.
    pub config_path: Option<std::path::PathBuf>,
    /// MCP debug mode.
    pub debug: bool,
    /// Strict MCP config.
    pub strict_config: bool,
    /// MCP-discovered skills registered during InitMcp.
    pub skills: Vec<codape_plugins::skills::SkillMetadata>,
}

/// Plugin state and channel plumbing.
#[derive(Debug, Default)]
pub struct PluginContext {
    /// Plugin manager (initialized during InitPlugins).
    pub manager: Option<Arc<codape_plugins::plugins::PluginManager>>,
    /// Host `userConfig` values from the `plugins` settings key.
    pub settings: Option<serde_json::Value>,
    /// Where plugin `.d.ts` declarations were exported, when any were.
    pub types_dir: Option<String>,
    /// Recent plugin channel notifications, recorded by the production
    /// subscriber (`subscribe_plugin_channels`).
    ///
    /// Bounded, oldest first out. Kept so a session can inspect what its
    /// channels actually delivered rather than only knowing a sink exists.
    pub channel_events: Arc<
        std::sync::Mutex<std::collections::VecDeque<codape_plugins::plugins::PluginChannelEvent>>,
    >,
    /// Webhook sinks for channels that declared a `deliver.url`, with the
    /// counters each one keeps.
    pub channel_webhooks: Vec<(
        String,
        Arc<codape_plugins::channel_delivery::WebhookChannelSink>,
    )>,
    /// Tool sinks for channels that declared `deliver.server` + `deliver.tool`.
    pub channel_tools: Vec<(
        String,
        Arc<codape_plugins::channel_delivery::McpToolChannelSink>,
    )>,
    /// Command sinks for channels that declared `deliver.command`.
    pub channel_commands: Vec<(
        String,
        Arc<codape_plugins::channel_delivery::CommandChannelSink>,
    )>,
    /// Additional plugin directory.
    pub dir: Option<std::path::PathBuf>,
}

/// Tool integrations outside the terminal.
#[derive(Debug, Default)]
pub struct EnvironmentIntegrations {
    /// Chrome integration.
    pub chrome: bool,
    /// No chrome.
    pub no_chrome: bool,
    /// Tmux integration.
    pub tmux: bool,
}

/// State the phases produce and the session consumes.
#[derive(Debug, Default)]
pub struct PhaseState {
    /// Directories that can contribute a Markdown custom command, project
    /// first and user second.
    ///
    /// Resolved during LoadCommands and applied when the REPL is built: the
    /// registry lives in the REPL, so the phase can find the directories but
    /// only the loop can register into them.
    pub command_dirs: Vec<std::path::PathBuf>,
    /// Skills found on disk during LoadSkills, enabled only.
    ///
    /// Kept on the context because the loader needs the working directory and
    /// the config home — both known here — while the session that advertises
    /// them is built later.
    pub skills: Vec<codape_plugins::skills::Skill>,
    /// Memory subsystem initialized.
    pub memory_ready: bool,
    /// Remote services initialized.
    pub remote_services_ready: bool,
    /// Telemetry lifecycle: the handle the session records through, plus the
    /// guards whose drops end the uploader and the session events.
    pub telemetry: TelemetryState,
}

/// Telemetry wiring produced during LoadSettings.
#[derive(Debug, Default)]
pub struct TelemetryState {
    /// Telemetry handle (initialized during LoadSettings).
    pub handle: Option<codape_telemetry::TelemetryHandle>,
    /// Background uploader task, stopped when the session context is dropped.
    pub uploader: Option<TelemetryUploaderGuard>,
    /// Session lifecycle guard (start/end events), dropped with the context.
    pub session: Option<TelemetrySessionGuard>,
}

/// Resolved settings and state passed between startup phases.
#[derive(Debug, Default)]
pub struct SessionContext {
    /// Settings and their resolution state.
    pub config: ResolvedConfig,
    /// Model selection.
    pub model: ModelSelection,
    /// What the run was asked to work with.
    pub input: SessionInputs,
    /// Permission options.
    pub permissions: PermissionOptions,
    /// How the session talks to its watcher.
    pub io: OutputOptions,
    /// Resource bounds.
    pub limits: RunLimits,
    /// MCP state and configuration.
    pub mcp: McpContext,
    /// Plugin state and channel plumbing.
    pub plugins: PluginContext,
    /// Tool integrations outside the terminal.
    pub integrations: EnvironmentIntegrations,
    /// State the phases produce.
    pub state: PhaseState,
}
