//! Startup orchestrator — four-phase initialization.
//!
//! Split across sibling modules: `context` holds the shared state, the
//! phase methods live beside the subsystems they drive, and the
//! subcommand handlers sit in `commands`.

use crate::cli::Cli;
use anyhow::{Result, bail};
#[cfg(feature = "enterprise")]
use codape_config::config_home;
#[cfg(feature = "enterprise")]
use codape_config::{
    LoadingBarrier, RemoteManagedSettings, RemoteManagedSettingsClient, RemoteSettingsManager,
};
use codape_core::types::ModelId;
use std::io::IsTerminal;
use std::sync::Arc;

/// Duration (ms) to wait for remote settings before timing out and failing open.
#[cfg(feature = "enterprise")]
const REMOTE_SETTINGS_TIMEOUT_MS: u64 = 5000;

mod commands;
mod context;
mod phases;
mod plugin_channels;
mod provider;
mod session_setup;
mod settings_merge;
mod telemetry;
mod telemetry_guards;

#[cfg(test)]
mod tests;

pub(crate) use commands::sanitize_for_terminal;
use commands::{run_gateway, run_plugin_typecheck, run_teleport_service};
use context::{
    EnvironmentIntegrations, McpContext, ModelSelection, OutputOptions, PermissionOptions,
    PhaseState, PluginContext, ResolvedConfig, RunLimits, SessionContext, SessionInputs,
};
pub use settings_merge::effective_session_budget;
use settings_merge::headless_permission_control_allowed;
pub(crate) use settings_merge::plugin_manager_with_signing_key;
pub(crate) use telemetry_guards::{TelemetrySessionGuard, TelemetryUploaderGuard};

/// Phases of startup.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StartupPhase {
    /// Core initialization (tracing, signal handlers).
    Bootstrap,
    /// Load config files (user + project settings).
    LoadSettings,
    /// Load remote-managed overrides.
    MergeRemoteManagedSettings,
    /// Build the capability set from resolved settings.
    BuildCapabilities,
    /// Register slash commands.
    LoadCommands,
    /// Register skills.
    LoadSkills,
    /// Initialize plugins.
    InitPlugins,
    /// Reconcile marketplace state.
    ReconcileMarketplaces,
    /// Initialize MCP servers (non-blocking).
    InitMcp,
    /// Initialize memory subsystem.
    InitMemory,
    /// Initialize remote services.
    InitRemoteServices,
    /// All initialization complete.
    Ready,
}

/// Orchestrates the startup sequence.
#[derive(Debug)]
pub struct StartupOrchestrator {
    /// Shared session state across phases.
    pub ctx: SessionContext,
}

impl Default for StartupOrchestrator {
    fn default() -> Self {
        Self::new()
    }
}

impl StartupOrchestrator {
    #[must_use]
    pub fn new() -> Self {
        Self {
            ctx: SessionContext {
                config: ResolvedConfig {
                    workspace_trusted: true,
                    ..Default::default()
                },
                model: ModelSelection::default(),
                input: SessionInputs::default(),
                permissions: PermissionOptions::default(),
                io: OutputOptions {
                    output_format: "text".into(),
                    input_format: "text".into(),
                    ..Default::default()
                },
                limits: RunLimits {
                    require_artifacts: Vec::new(),
                    infer_artifacts: true,
                    ..Default::default()
                },
                mcp: McpContext::default(),
                plugins: PluginContext {
                    channel_events: Arc::new(std::sync::Mutex::new(
                        std::collections::VecDeque::new(),
                    )),
                    ..Default::default()
                },
                integrations: EnvironmentIntegrations::default(),
                state: PhaseState::default(),
            },
        }
    }

    /// Run the full startup sequence.
    // The future borrows the non-`Sync` REPL loop, so it is not `Send`; `main`
    // awaits it on the current task and never spawns it onto another thread.
    #[allow(clippy::future_not_send)]
    pub async fn run(&mut self, args: Cli) -> Result<()> {
        // `--tmux` runs before any startup work. Outside tmux this replaces
        // the process with a tmux session running the same binary; inside
        // tmux it only sets the titles and returns.
        crate::tmux::apply(args.tmux)?;

        // No provider request in this workspace carries a reasoning-effort
        // field. Accepting the flag and silently ignoring it would make
        // `--effort high` look effective when it is not, so fail before any
        // startup work happens.
        Self::validate_effort(args.effort.as_deref())?;

        // Store working directory early
        // Recorded before settings resolution folds the CLI value into the
        // effective model, so `--agent` can tell an explicit choice apart.
        self.ctx.model.explicit = args.model.is_some();
        self.ctx.input.cwd = args.directory.clone().unwrap_or_else(|| {
            std::env::current_dir()
                .unwrap_or_default()
                .to_string_lossy()
                .to_string()
        });

        // Store CLI-derived context
        self.ctx.input.session_name.clone_from(&args.name);
        self.ctx.permissions.skip_permissions = args.dangerously_skip_permissions;
        self.ctx.input.add_dir.clone_from(&args.add_dir);
        self.ctx.input.file.clone_from(&args.file);
        // An image that cannot be attached is a startup failure, not a
        // warning: `--image shot.png` that silently sends a text-only prompt
        // is the failure this flag exists to prevent.
        //
        // `--file` naming an image is the same request under a flag people
        // already reach for, so it is routed the same way instead of failing
        // `read_to_string` later.
        let mut image_paths = args.image.clone();
        for path in &self.ctx.input.file {
            if crate::image_input::is_image_path(path) && !image_paths.contains(path) {
                image_paths.push(path.clone());
            }
        }
        self.ctx.input.images = image_paths
            .iter()
            .map(|path| {
                crate::image_input::load_image(path).map_err(|e| anyhow::anyhow!("--image {e}"))
            })
            .collect::<Result<Vec<_>>>()?;
        self.ctx
            .input
            .file
            .retain(|path| !crate::image_input::is_image_path(path));
        self.ctx.input.system_prompt.clone_from(&args.system_prompt);
        self.ctx
            .input
            .append_system_prompt
            .clone_from(&args.append_system_prompt);
        self.ctx.io.no_persistence = args.no_session_persistence;
        self.ctx.io.no_slash_commands = args.disable_slash_commands;
        self.ctx.io.output_format.clone_from(&args.output_format);
        self.ctx.io.debug_file.clone_from(&args.debug_file);
        self.ctx.config.settings_path.clone_from(&args.settings);
        self.ctx.mcp.config_path.clone_from(&args.mcp_config);
        self.ctx.mcp.debug = args.mcp_debug;
        self.ctx.mcp.strict_config = args.strict_mcp_config;
        self.ctx.plugins.dir.clone_from(&args.plugin_dir);
        self.ctx.io.input_format.clone_from(&args.input_format);
        self.ctx.io.json_schema.clone_from(&args.json_schema);
        self.ctx.limits.max_turns = args.max_turns;
        self.ctx.limits.time_budget = args.time_budget;
        self.ctx
            .limits
            .require_artifacts
            .clone_from(&args.require_artifact);
        self.ctx.limits.infer_artifacts = !args.no_required_artifacts;
        self.ctx.limits.verify_on_finish = args.verify_on_finish;
        self.ctx.io.verbose_tool_input = args.verbose_tool_input;
        self.ctx.io.replay_user_messages = args.replay_user_messages;
        self.ctx.io.include_partial_messages = args.include_partial_messages;
        self.ctx.model.effort.clone_from(&args.effort);
        self.ctx.model.betas.clone_from(&args.betas);
        self.ctx.integrations.chrome = args.chrome;
        self.ctx.integrations.no_chrome = args.no_chrome;
        self.ctx.integrations.tmux = args.tmux;
        self.ctx.input.agent.clone_from(&args.agent);
        // Resolve the name before any startup phase runs. A typo must fail
        // loudly with the configured names, not start a default session that
        // silently ignores the flag.
        if let Some(ref name) = self.ctx.input.agent
            && let Err(error) = crate::agent_selection::resolve_agent_at(
                name,
                std::path::Path::new(&self.ctx.input.cwd),
            )
        {
            bail!("{error}");
        }
        self.ctx.input.worktree = args.worktree;
        self.ctx.input.fork_session.clone_from(&args.fork_session);
        self.ctx.input.from_pr.clone_from(&args.from_pr);
        // Fetch once, before the REPL exists: the headless path prepends the
        // block to the prompt, the interactive path adds it as extra context,
        // and either way a failure stops startup with `gh`'s message instead
        // of pretending the PR was loaded.
        if let Some(ref url) = args.from_pr {
            let context = crate::from_pr::fetch(url)?;
            tracing::info!(
                url = %context.url,
                bytes = context.block.len(),
                "loaded pull-request context"
            );
            self.ctx.input.from_pr_context = Some(context.block);
        }
        self.ctx.input.setting_sources = args.setting_sources;
        self.ctx.io.verbose = args.verbose;
        self.ctx.io.debug = args.debug;
        self.ctx.io.bare = args.bare;
        self.ctx.io.brief = args.brief;
        if let Some(ref tools) = args.allowed_tools {
            self.ctx.permissions.allowed_tools =
                tools.split(',').map(|s| s.trim().to_string()).collect();
        }
        if let Some(ref fb) = args.fallback_model {
            self.ctx.model.fallback = Some(ModelId(fb.clone()));
        }
        // Decided before the phases run because the MCP servers are started
        // there: the handler they get has to know whether a person is there to
        // answer it.
        self.ctx.input.non_interactive =
            args.print || !args.prompt.is_empty() || !std::io::stdin().is_terminal();
        // The control channel needs a protocol sink to ask on and a free
        // stdin to answer on. Both hold only for `--print` with `stream-json`
        // output and a positional prompt; a prompt read from stdin leaves
        // stdin busy, and interactive mode has its own confirmation UI.
        self.ctx.permissions.headless_permission_control = headless_permission_control_allowed(
            args.print,
            &args.output_format,
            args.prompt.is_empty(),
        );

        self.run_phase(StartupPhase::Bootstrap, &args).await?;
        self.run_phase(StartupPhase::LoadSettings, &args).await?;
        #[cfg(feature = "enterprise")]
        self.run_phase(StartupPhase::MergeRemoteManagedSettings, &args)
            .await?;
        self.run_phase(StartupPhase::BuildCapabilities, &args)
            .await?;
        self.run_phase(StartupPhase::LoadCommands, &args).await?;
        self.run_phase(StartupPhase::LoadSkills, &args).await?;
        self.run_phase(StartupPhase::InitPlugins, &args).await?;
        self.run_phase(StartupPhase::ReconcileMarketplaces, &args)
            .await?;
        self.run_phase(StartupPhase::InitMcp, &args).await?;
        self.run_phase(StartupPhase::InitMemory, &args).await?;
        self.run_phase(StartupPhase::InitRemoteServices, &args)
            .await?;
        self.run_phase(StartupPhase::Ready, &args).await?;

        // Non-blocking update check (once per 24h)
        tokio::spawn(async move {
            use crate::version;
            if version::should_check() {
                if let Some(msg) = version::check_for_updates().await {
                    tracing::info!("{msg}");
                }
                version::record_check_time();
            }
        });

        #[cfg(unix)]
        {
            use tokio::signal::unix::{SignalKind, signal};
            let cwd = self.ctx.input.cwd.clone();
            tokio::spawn(async move {
                let Ok(mut sigterm) = signal(SignalKind::terminate()) else {
                    return;
                };
                let Ok(mut sighup) = signal(SignalKind::hangup()) else {
                    return;
                };
                loop {
                    tokio::select! {
                        _ = sigterm.recv() => {
                            if crate::repl::TUI_ACTIVE
                                .load(std::sync::atomic::Ordering::SeqCst)
                            {
                                // The TUI owns the terminal: only it can leave
                                // the alternate screen and raw mode. Its own
                                // SIGTERM branch performs the cleanup and exits
                                // with 143.
                                continue;
                            }
                            if crate::bridge_launcher::BRIDGE_ACTIVE
                                .load(std::sync::atomic::Ordering::SeqCst)
                            {
                                // A bridge worker owns its own SIGTERM
                                // shutdown: `stop_running_sessions` must run
                                // (session subprocesses are separate process
                                // groups and would otherwise be orphaned
                                // mid-turn, with the control plane showing
                                // them running forever).
                                continue;
                            }
                            if crate::repl::HEADLESS_TURN_ACTIVE
                                .load(std::sync::atomic::Ordering::SeqCst)
                            {
                                // A `--print` turn is mid-flight and owns the
                                // closing `result` frame. Exiting here would
                                // skip it and leave the stream stopping on a
                                // tool result, which reads as a crash. That
                                // turn's own branch writes `interrupted`, does
                                // this cleanup, and exits — so this handler
                                // only has to keep out of the way.
                                continue;
                            }
                            tracing::info!("Received SIGTERM — shutting down gracefully");
                            // The PID file is the serve daemon's record, not
                            // this process's: any other codape subcommand
                            // (`bridge`, `mcp`, a headless run still booting)
                            // used to delete it on exit, and the running
                            // `codape serve` lost its address and token —
                            // `serve-stop`/`codape ide` could no longer find
                            // it. Only the process that owns the file may
                            // remove it.
                            if crate::daemon::read_pid()
                                .is_some_and(|pid| pid == std::process::id())
                            {
                                let _ = crate::daemon::remove_pid_file();
                            }
                            // Save recovery snapshot before exit
                            let _ = crate::recovery::remove(&cwd);
                            // `process::exit` runs no destructors, so plugin
                            // monitors are killed explicitly.
                            crate::plugin_monitors::terminate_all_monitors();
                            std::process::exit(0);
                        }
                        _ = sighup.recv() => {
                            tracing::info!("Received SIGHUP — config reload requested");
                            // Config reload is handled by the REPL's settings-file watcher
                        }
                    }
                }
            });
        }

        tracing::info!("Codape ready");

        // Determine model: CODAPE_MODEL / ANTHROPIC_MODEL / OPENAI_MODEL env
        // → --model/settings → default. `fast_mode` only changes the default:
        // an explicitly configured model (`--model`, the model variables, or a
        // settings `model` value) always wins, so the flag is what you get
        // when nothing else chose one.
        let explicit_model = std::env::var("CODAPE_MODEL")
            .or_else(|_| std::env::var("ANTHROPIC_MODEL"))
            .or_else(|_| std::env::var("OPENAI_MODEL"))
            .ok()
            .filter(|m| !m.is_empty())
            .map(ModelId)
            .or_else(|| self.ctx.model.current.clone());
        // `--betas` is a real overlay on the environment-provided flags, and
        // the session model is resolved here — before the REPL applies it —
        // so it has to be folded in for `--betas +fast_mode` to mean anything.
        // A malformed list is the REPL's own `--betas` handling's problem; here
        // a failure just leaves the environment-provided flags in place.
        let mut flags = codape_config::flags::FeatureFlags::from_env();
        if !args.betas.is_empty() {
            let _ = flags.apply_comma_list(&args.betas.join(","));
        }
        let model = Self::resolve_session_model(explicit_model, flags.fast_mode);

        // Handle --resume flag (resume last or specific session)
        if let Some(ref session_id) = args.resume {
            return self
                .run_resume(&self.ctx.input.cwd, session_id, model)
                .await;
        }
        if args.r#continue {
            // Continue most recent session — find latest transcript
            if let Some(latest) = self.find_latest_session() {
                return self.run_resume(&self.ctx.input.cwd, &latest, model).await;
            }
            bail!("No previous session found to continue");
        }

        // Route based on CLI args
        if args.print || !args.prompt.is_empty() {
            // Non-interactive: read the whole prompt from stdin, or use the
            // positional one.
            //
            // This used to call `read_line`, which reads *one line*. A piped
            // prompt is a multi-line document — a task description, a pasted
            // spec, a diff — and only its first line reached the model, which
            // then answered the half of the request it could see. The stream
            // still ended cleanly, so nothing downstream could tell.
            let prompt = if args.prompt.is_empty() {
                let mut stdin = String::new();
                std::io::Read::read_to_string(&mut std::io::stdin(), &mut stdin)?;
                stdin.trim().to_string()
            } else {
                args.prompt.join(" ")
            };
            if prompt.is_empty() {
                bail!("No input provided");
            }
            self.run_headless_with_prompt(&self.ctx.input.cwd, model, &prompt)
                .await?;
            Ok(())
        } else if let Some(cmd) = args.command {
            match cmd {
                crate::cli::Command::Repl => self.run_repl(&self.ctx.input.cwd, model).await,
                crate::cli::Command::Serve { port } => {
                    self.run_server(&self.ctx.input.cwd, port).await
                }
                crate::cli::Command::ServeStop => self.run_serve_stop().await,
                crate::cli::Command::ServeStatus => self.run_serve_status().await,
                crate::cli::Command::Ide { action } => {
                    // Both spellings print the same thing: the connection
                    // snippet, plus where the daemon the bridge will reach is.
                    // A separate action would only be a second name for it.
                    let _ = action;
                    println!("{}", crate::ide_bridge::describe());
                    Ok(())
                }
                crate::cli::Command::Agents { detailed } => self.run_agents(detailed).await,
                crate::cli::Command::Auth => self.run_auth().await,
                crate::cli::Command::Doctor => self.run_doctor().await,
                crate::cli::Command::Update { check } => self.run_update(check).await,
                crate::cli::Command::TeleportService { port, ttl_secs } => {
                    run_teleport_service(port, ttl_secs).await
                }
                crate::cli::Command::Gateway { port } => run_gateway(port).await,
                crate::cli::Command::PluginTypecheck { dir } => {
                    run_plugin_typecheck(dir);
                    Ok(())
                }
                crate::cli::Command::Mcp { action } => self.run_mcp(action).await,
                crate::cli::Command::Plugin { action } => self.run_plugin(action).await,
                crate::cli::Command::AutoMode => self.run_auto_mode().await,
                crate::cli::Command::Telemetry { action } => self.run_telemetry(action).await,
                crate::cli::Command::Bridge(args) => {
                    crate::bridge_launcher::run(args, std::path::Path::new(&self.ctx.input.cwd))
                        .await
                }
            }
        } else {
            // Interactive REPL
            self.run_repl(&self.ctx.input.cwd, model).await
        }
    }

    /// Marketplaces configured in settings plus the legacy environment pair.
    ///
    /// Later duplicates (by name or URL) are dropped so a settings entry wins
    /// over the environment fallback rather than being registered twice.
    pub(crate) fn configured_marketplaces(
        configured: &[codape_config::MarketplaceSetting],
    ) -> Vec<(String, String)> {
        let mut entries: Vec<(String, String)> = configured
            .iter()
            .filter_map(|marketplace| {
                let name = marketplace.name.trim();
                let url = marketplace.url.trim();
                (!name.is_empty() && !url.is_empty()).then(|| (name.to_string(), url.to_string()))
            })
            .collect();

        if let Ok(url) = std::env::var("CODAPE_MARKETPLACE_URL") {
            let url = url.trim().to_string();
            if !url.is_empty() {
                let name =
                    std::env::var("CODAPE_MARKETPLACE_NAME").unwrap_or_else(|_| "default".into());
                entries.push((name, url));
            }
        }

        let mut seen_names = std::collections::HashSet::new();
        let mut seen_urls = std::collections::HashSet::new();
        entries.retain(|(name, url)| {
            let new_name = seen_names.insert(name.clone());
            let new_url = seen_urls.insert(url.clone());
            new_name && new_url
        });
        entries
    }

    /// Register configured marketplaces on a plugin manager.
    ///
    /// A registration failure (for example an HTTP URL) is reported and
    /// skipped; it must not stop an install that may still be a direct URL.
    pub(crate) fn register_marketplaces(
        manager: &codape_plugins::plugins::PluginManager,
        marketplaces: &[(String, String)],
    ) {
        for (name, url) in marketplaces {
            match manager.register_marketplace(name.clone(), url.clone()) {
                Ok(()) => tracing::info!(marketplace = %name, "registered plugin marketplace"),
                Err(error) => {
                    tracing::warn!(marketplace = %name, %url, "marketplace not registered: {error}");
                }
            }
        }
    }

    /// Find project config in CWD or nearest ancestor.
    ///
    /// The walk stops at the home directory. Without that, a session started
    /// anywhere under `$HOME` — which is where most repositories live — found
    /// `~/.codape/settings.json` as the nearest ancestor and treated the user's
    /// own file as *project* config. The two files are loaded by different
    /// paths, and the project one is migrated and written back on load, so
    /// simply running `codape` rewrote `~/.codape/settings.json` with a
    /// migration merge every time. The user file is the fallback for
    /// [`config_home`](codape_config::config_home), never a project override.
    pub(crate) fn find_project_config(cwd: &str) -> Option<std::path::PathBuf> {
        // Both boundaries matter: `CLAUDE_CONFIG_DIR` may point outside the
        // home directory, and the user's file may be under either one.
        let user_file = codape_config::config_home().join("settings.json");
        let boundaries = [
            codape_config::config_home(),
            home::home_dir().unwrap_or_default(),
        ];
        Self::find_project_config_bounded(cwd, &user_file, &boundaries)
    }
}
