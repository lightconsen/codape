//! The slash-command dispatcher and the command handlers it drives:
//! `execute_command` resolves a parsed command against the registry, the
//! piped/macro wrappers run one or many of those, and the `handle_*` family
//! implements the commands that are the REPL's own business (workspace
//! trust, keybindings, teleport, agents, plugins, memory).
//! Split out of the REPL monolith (6.5).

use std::io::Write;
use std::sync::Arc;

use codape_commands::registry::CommandContext;
use codape_core::orchestrator::BackgroundFeatureKind;
use codape_core::permissions::PermissionMode;
use codape_core::state::SessionState;
use codape_core::types::ModelId;
use codape_memory::DreamCheckResult;

use codape_session::session_lifecycle::MacroCommandOutcome;

impl super::ReplLoop {
    pub async fn execute_command(
        &mut self,
        line: &str,
        stdout: &mut (impl Write + Send),
    ) -> std::io::Result<()> {
        // Check for pipe operator
        if line.contains('|') {
            let result = self.execute_piped_commands_non_tui(line, stdout);
            // A pipe may end in `/init` or `/plugin install`; the drain is
            // async and the piped helper is not, so it happens here.
            if let Some(report) = self.drain_pending_deferred().await {
                writeln!(stdout, "\n{report}")?;
            }
            self.host.drain_pending_setup_hook().await;
            return result;
        }

        let parts: Vec<&str> = line.split_whitespace().collect();
        let cmd_name = parts[0].trim_start_matches('/');
        let args: Vec<String> = parts[1..]
            .iter()
            .map(std::string::ToString::to_string)
            .collect();

        // Record before dispatch: the built-in arms below return early, and a
        // history that only recorded registry commands was missing them.
        self.command_history.append(cmd_name, &args);

        // Pick up prompts discovered after the manager was attached (a fresh
        // connection or a `prompts/list_changed` notification).
        if cmd_name == "mcp" || cmd_name.starts_with("mcp__") {
            self.refresh_mcp_prompt_commands();
        }

        // Check for macro expansion. A macro expands into slash commands, so
        // it follows the same switch as the built-ins below.
        if !self.host.options.no_slash_commands
            && self.host.macro_registry.has(cmd_name)
            && let Some(commands) = self.host.macro_registry.get(cmd_name)
        {
            let cmds: Vec<String> = commands.to_vec();
            for macro_cmd in cmds {
                // The full entry path, so a macro segment can be a
                // built-in or a pipe, not only a registry command.
                Box::pin(self.execute_command(&macro_cmd, &mut *stdout)).await?;
            }
            return Ok(());
        }

        // Built-in REPL commands that don't go through registry.
        //
        // A session with slash commands turned off has none of these either:
        // the built-ins are still slash commands, and running one anyway made
        // `--no-slash-commands` a setting that only hid them from /help.
        if !self.host.options.no_slash_commands {
            match cmd_name {
                "exit" | "quit" => {
                    self.host.running = false;
                    writeln!(stdout, "Exiting...")?;
                    return Ok(());
                }
                "help" => {
                    self.show_help(stdout)?;
                    return Ok(());
                }
                "mcp" => {
                    let mut result = self.run_mcp_command(&args);
                    // The registry cannot reach `codape-mcp`, so `add`,
                    // `remove` and `test` arrive as deferred work. This arm
                    // intercepts `/mcp` before the generic drain, so the work
                    // has to be carried out here or its report is lost.
                    if let Some(deferred) = result.deferred.clone() {
                        self.host.pending_deferred = Some(deferred);
                    }
                    if let Some(report) = self.drain_pending_deferred().await {
                        result.output.push('\n');
                        result.output.push_str(&report);
                    }
                    writeln!(stdout, "{}", result.output)?;
                    return Ok(());
                }
                "cancel" => {
                    self.host.cancel_background_tasks();
                    writeln!(stdout, "All background tasks cancelled.")?;
                    return Ok(());
                }
                "compact" => {
                    let msg = self.host.compact_context_non_tui();
                    writeln!(stdout, "{msg}")?;
                    return Ok(());
                }
                "agent-summary" => {
                    let msg = self.spawn_background_feature_by_kind(
                        BackgroundFeatureKind::AgentSummary,
                        "Summarize what the agent has done recently.".into(),
                    );
                    writeln!(stdout, "{msg}")?;
                    return Ok(());
                }
                "magic-docs" => {
                    let msg = self.spawn_background_feature_by_kind(
                        BackgroundFeatureKind::MagicDocs,
                        "Generate documentation for the current codebase.".into(),
                    );
                    writeln!(stdout, "{msg}")?;
                    return Ok(());
                }
                "generate-readme" => {
                    let msg = self.spawn_background_feature_by_kind(
                        BackgroundFeatureKind::ReadmeGeneration,
                        "Generate a README for the current project.".into(),
                    );
                    writeln!(stdout, "{msg}")?;
                    return Ok(());
                }
                "away-summary" => {
                    let msg = self.spawn_background_feature_by_kind(
                        BackgroundFeatureKind::AwaySummary,
                        "Summarize what happened while the user was away.".into(),
                    );
                    writeln!(stdout, "{msg}")?;
                    return Ok(());
                }
                "codebase-overview" => {
                    let msg = self.spawn_background_feature_by_kind(
                        BackgroundFeatureKind::CodebaseOverview,
                        "Generate a high-level overview of the codebase.".into(),
                    );
                    writeln!(stdout, "{msg}")?;
                    return Ok(());
                }
                "update-memory" => {
                    let msg = self.spawn_memory_update_task();
                    writeln!(stdout, "{msg}")?;
                    return Ok(());
                }
                "extract-memories" => {
                    let msg = self.spawn_memory_extraction_task();
                    writeln!(stdout, "{msg}")?;
                    return Ok(());
                }
                "agent-generation" => {
                    let description = args.join(" ");
                    if description.is_empty() {
                        writeln!(stdout, "Usage: /agent-generation <description>")?;
                    } else {
                        let msg = self.host.run_agent_generation(&description).await;
                        writeln!(stdout, "{msg}")?;
                    }
                    return Ok(());
                }
                "auto-dream" => {
                    let msg = self.handle_auto_dream_command(&args);
                    writeln!(stdout, "{msg}")?;
                    return Ok(());
                }
                "team-memory" => {
                    let msg = self.handle_team_memory_command(&args);
                    writeln!(stdout, "{msg}")?;
                    return Ok(());
                }
                "workspace" => {
                    let msg = self.handle_workspace_command(&args);
                    writeln!(stdout, "{msg}")?;
                    return Ok(());
                }
                "recover" => {
                    let msg = self.handle_recover_command();
                    writeln!(stdout, "{msg}")?;
                    return Ok(());
                }
                "trust" => {
                    let msg = self.handle_trust_command(&args);
                    writeln!(stdout, "{msg}")?;
                    return Ok(());
                }
                "update-check" => {
                    let msg = self.handle_update_check_command().await;
                    writeln!(stdout, "{msg}")?;
                    return Ok(());
                }
                "feedback" => {
                    let msg = self.handle_feedback_command(&args).await;
                    writeln!(stdout, "{msg}")?;
                    return Ok(());
                }
                "teleport" => {
                    let msg = self.handle_teleport_command(&args).await;
                    writeln!(stdout, "{msg}")?;
                    return Ok(());
                }
                "agents" => {
                    let msg = self.handle_agents_command(&args).await;
                    writeln!(stdout, "{msg}")?;
                    return Ok(());
                }
                "clear" => {
                    let message = self.perform_session_clear();
                    writeln!(stdout, "{message}")?;
                    return Ok(());
                }
                "resume" => {
                    // Same resolution as the TUI: exact id, unique fragment,
                    // ambiguous (list candidates), or none.
                    let session_id = match self
                        .host
                        .resolve_resume_session_id(args.first().map(String::as_str))
                    {
                        Ok(session_id) => session_id,
                        Err(message) => {
                            writeln!(stdout, "{message}")?;
                            return Ok(());
                        }
                    };
                    if session_id.is_empty() {
                        writeln!(stdout, "No previous sessions found.")?;
                    } else {
                        match self.load_session_state(&session_id, true) {
                            Ok((messages, _)) => {
                                writeln!(
                                    stdout,
                                    "Resumed session: {session_id} ({} messages)",
                                    messages.len()
                                )?;
                            }
                            Err(e) => {
                                writeln!(stdout, "Failed to resume session: {e}")?;
                            }
                        }
                    }
                    return Ok(());
                }
                "rename" => {
                    if args.is_empty() {
                        writeln!(stdout, "Usage: /rename <new-title>")?;
                    } else {
                        let new_title = args.join(" ");
                        if let Some(ref mut engine) = self.host.session.engine {
                            let mut session = engine.session().clone();
                            session.title = Some(new_title.clone());
                            engine.set_session(session);
                        }
                        writeln!(stdout, "Session renamed to: '{new_title}'")?;
                    }
                    return Ok(());
                }
                "rewind" => {
                    if args.is_empty() {
                        writeln!(stdout, "Usage: /rewind <message-number>")?;
                    } else {
                        match args[0].parse::<usize>() {
                            Ok(n) => match self.perform_rewind(n) {
                                Ok((removed, restored, removed_files)) => writeln!(
                                    stdout,
                                    "Rewound to message {n}. {removed} messages removed. \
                                     {restored} file(s) restored, {removed_files} \
                                     created file(s) removed."
                                )?,
                                Err(error) => writeln!(stdout, "{error}")?,
                            },
                            Err(_) => {
                                writeln!(stdout, "Invalid message number.")?;
                            }
                        }
                    }
                    return Ok(());
                }
                "model" => {
                    if args.is_empty() {
                        writeln!(stdout, "Current model: {}", self.host.model.current.0)?;
                        writeln!(
                            stdout,
                            "Usage: /model <opus|sonnet|haiku|opus-4|sonnet-4|haiku-4|id>"
                        )?;
                    } else {
                        let model = ModelId::from_alias(&args[0]);
                        self.set_model(model.clone());
                        writeln!(stdout, "Model switched to: {}", model.0)?;
                    }
                    return Ok(());
                }
                "effort" => {
                    match args.first().map(|arg| arg.to_lowercase()) {
                        None => {
                            let current = self
                                .host
                                .model
                                .reasoning_effort
                                .map_or("off", |effort| effort.as_str());
                            writeln!(stdout, "Reasoning effort: {current}")?;
                        }
                        Some(level) if level == "off" || level == "none" => {
                            self.apply_reasoning_effort(None);
                            writeln!(stdout, "Reasoning effort: off")?;
                        }
                        Some(level)
                            if codape_core::api_client::ReasoningEffort::parse(&level)
                                .is_some() =>
                        {
                            self.apply_reasoning_effort(Some(&level));
                            writeln!(stdout, "Reasoning effort: {level}")?;
                        }
                        Some(level) => {
                            writeln!(
                                stdout,
                                "Unknown effort '{level}': expected off, low, medium, high, \
                                 xhigh or max"
                            )?;
                        }
                    }
                    return Ok(());
                }
                "permissions" => {
                    if args.is_empty() {
                        let mode = if let Some(ref engine) = self.host.session.engine {
                            engine
                                .permission_checker()
                                .lock()
                                .map(|c| c.mode())
                                .unwrap_or_default()
                        } else {
                            self.host.permissions.mode.unwrap_or_default()
                        };
                        writeln!(stdout, "Current permission mode: {mode:?}")?;
                    } else {
                        let mode = match args[0].to_lowercase().as_str() {
                            "default" => PermissionMode::Default,
                            "acceptedits" | "accept_edits" => PermissionMode::AcceptEdits,
                            "bypasspermissions" | "bypass" | "bypass_permissions" => {
                                PermissionMode::BypassPermissions
                            }
                            "dontask" | "dont_ask" => PermissionMode::DontAsk,
                            "plan" | "planmode" | "plan_mode" => PermissionMode::Plan,
                            "auto" => PermissionMode::Auto,
                            _ => {
                                writeln!(
                                    stdout,
                                    "Unknown mode: {}. Available: default, acceptedits, bypasspermissions, dontask, plan, auto",
                                    args[0]
                                )?;
                                return Ok(());
                            }
                        };
                        if let Some(ref engine) = self.host.session.engine
                            && let Ok(mut checker) = engine.permission_checker().lock()
                        {
                            checker.set_mode(mode);
                        }
                        self.host.permissions.mode = Some(mode);
                        writeln!(stdout, "Permission mode set to: {mode:?}")?;
                    }
                    return Ok(());
                }
                "break-cache" => {
                    if let Some(ref mut engine) = self.host.session.engine {
                        let mut session = engine.session().clone();
                        let previous = session.usage.cache_read_tokens;
                        session.usage.cache_read_tokens = 0;
                        session.usage.cache_creation_tokens = 0;
                        engine.set_session(session);
                        writeln!(
                            stdout,
                            "Prompt cache cleared. Previous cache: {previous} tokens"
                        )?;
                    } else {
                        writeln!(stdout, "No engine configured.")?;
                    }
                    return Ok(());
                }
                "ide" => {
                    // Same text as the TUI arm: the snippet plus the daemon a
                    // bridge would reach from here.
                    writeln!(stdout, "{}", crate::ide_bridge::describe())?;
                    return Ok(());
                }
                "style" => {
                    let message = self.handle_output_style_command(&args);
                    writeln!(stdout, "{message}")?;
                    return Ok(());
                }
                "keybindings" => {
                    // Same reason as the TUI arm: print what the session would
                    // do after the file as it is now, not as it was at startup.
                    self.reload_keybindings();
                    let message = self.handle_keybindings_command();
                    writeln!(stdout, "{message}")?;
                    return Ok(());
                }
                "macro" => {
                    match self.handle_macro_command(&args) {
                        MacroCommandOutcome::Message(message) => {
                            writeln!(stdout, "{message}")?;
                        }
                        MacroCommandOutcome::Run(commands) => {
                            for command in commands {
                                // A macro expands into the same entry path;
                                // box the future rather than duplicating it.
                                Box::pin(self.execute_command(&command, &mut *stdout)).await?;
                            }
                        }
                    }
                    return Ok(());
                }
                _ => {}
            }
        }

        let ctx = self.build_context();
        let result = self.host.commands.execute(cmd_name, &ctx, &args);
        self.sync_command_state(cmd_name, &result);
        let mut output = self.with_backfill_report(cmd_name, &result.output);
        // The registry dispatch is synchronous; carry out anything it queued
        // now, while this async entry point owns the manager and the runtime.
        if let Some(report) = self.drain_pending_deferred().await {
            output.push('\n');
            output.push_str(&report);
        }
        writeln!(stdout, "{output}")?;
        // The same drain point for the hook `/init` queued.
        self.host.drain_pending_setup_hook().await;
        Ok(())
    }

    pub fn show_help(&self, stdout: &mut impl Write) -> std::io::Result<()> {
        writeln!(stdout, "Available commands:")?;
        for cmd in self.host.commands.list() {
            writeln!(stdout, "  /{:<20} {}", cmd.name, cmd.description)?;
        }
        Ok(())
    }

    /// Execute piped commands in non-TUI mode.
    pub fn execute_piped_commands_non_tui(
        &mut self,
        line: &str,
        stdout: &mut impl Write,
    ) -> std::io::Result<()> {
        let segments: Vec<&str> = line.trim_start_matches('/').split('|').collect();
        let mut pipe_input: Option<String> = None;
        let mut written_any = false;

        for segment in &segments {
            let segment = segment.trim();
            if segment.is_empty() {
                continue;
            }
            let parts: Vec<&str> = segment.split_whitespace().collect();
            // Every segment but the first arrives with its slash still on:
            // `/diff | /env` splits into "/diff" and "/env", and the name is
            // what the registry is asked for.
            let cmd_name = parts[0].trim_start_matches('/');
            let args: Vec<String> = parts[1..]
                .iter()
                .map(std::string::ToString::to_string)
                .collect();

            self.command_history.append(cmd_name, &args);
            if cmd_name == "mcp" || cmd_name.starts_with("mcp__") {
                self.refresh_mcp_prompt_commands();
            }

            let mut ctx = self.build_context();
            ctx.pipe_input = pipe_input.take();

            let result = self.host.commands.execute(cmd_name, &ctx, &args);
            self.sync_command_state(cmd_name, &result);
            let output = self.with_backfill_report(cmd_name, &result.output);

            // A separator between segments: in a transcript, two commands'
            // output running together reads as one.
            if written_any {
                writeln!(stdout, "---")?;
            }
            writeln!(stdout, "{output}")?;
            written_any = true;
            pipe_input = Some(output);
        }
        Ok(())
    }

    /// `/style [name]` — list or apply an output style.
    ///
    /// The style's text goes into its own `output_style_text` slot and is
    /// joined with the other append sources at submit time, so applying one
    /// adds to the base prompt without erasing a `--append-system-prompt` or
    /// the headless operating note.
    /// Values may be a string or an object with `prompt`/`content`/`text`.
    /// A plugin style is consulted first; the built-ins in
    /// [`crate::output_styles`] are the fallback, which is what makes `/style`
    /// useful on an install with no plugins at all.
    pub fn handle_output_style_command(&mut self, args: &[String]) -> String {
        self.handle_output_style_command_at(args, &codape_session::plugins::user_settings_path())
    }

    /// `/style` against a given settings file. The seam exists so a test can
    /// apply a style without writing the real config home.
    pub fn handle_output_style_command_at(
        &mut self,
        args: &[String],
        settings_path: &std::path::Path,
    ) -> String {
        let plugin_names: Vec<String> = self
            .host
            .plugins
            .output_styles
            .iter()
            .map(|(name, _)| name.clone())
            .collect();
        if args.is_empty() {
            let names = crate::output_styles::available_names(&plugin_names);
            return format!(
                "Output styles: {}\nUse /style <name> to apply one. \
                 (Built-in: default, explanatory, learning.)",
                names.join(", ")
            );
        }
        let name = args[0].as_str();
        // A style name a plugin publishes is its own name; a built-in stores
        // the canonical spelling, so a person typing `/style EXPLANATORY`
        // persists `explanatory` and the next start resolves the same text.
        let canonical = if self
            .host
            .plugins
            .output_styles
            .iter()
            .any(|(s, _)| s == name)
        {
            name.to_string()
        } else if let Some(style) = crate::output_styles::built_in(name) {
            style.name.to_string()
        } else {
            let names = crate::output_styles::available_names(&plugin_names);
            return format!(
                "No output style named '{name}'. Available: {}",
                names.join(", ")
            );
        };
        // A plugin style of this name can exist with no prompt text, which is
        // the one case where the name resolves and the style still cannot be
        // applied. Reported as itself rather than as "no such style".
        let Some(prompt) = self.output_style_prompt(&canonical) else {
            return format!("Output style '{canonical}' has no prompt text.");
        };
        self.host.session.effects.output_style_text = Some(prompt);
        let persisted = Self::persist_output_style_at(&canonical, settings_path);
        let built_in = crate::output_styles::built_in(&canonical).is_some();
        format!(
            "Output style '{canonical}' applied to the system prompt.{}{persisted}",
            if built_in { " (built-in)" } else { "" }
        )
    }

    /// What `/macro` asks the REPL to do.
    ///
    /// Defining and listing are pure bookkeeping; running expands into the
    /// normal command path, which has to happen in the caller because it
    /// needs the session (TUI state or an output stream).
    pub fn handle_macro_command(&mut self, args: &[String]) -> MacroCommandOutcome {
        const USAGE: &str = "Usage: /macro <list | define <name> <command[; command…]> | run <name> | delete <name>>";
        match args.first().map(String::as_str) {
            None | Some("list") => {
                let names = self.host.macro_registry.list();
                if names.is_empty() {
                    MacroCommandOutcome::Message(
                        "No macros defined. Use /macro define <name> <command>.".into(),
                    )
                } else {
                    let mut output = String::from("Macros:");
                    for name in names {
                        output.push_str("\n  ");
                        output.push_str(&name);
                    }
                    MacroCommandOutcome::Message(output)
                }
            }
            Some("define") => {
                if args.len() < 3 {
                    return MacroCommandOutcome::Message(USAGE.into());
                }
                let name = args[1].trim_start_matches('/');
                if name.is_empty() {
                    return MacroCommandOutcome::Message("A macro needs a name.".into());
                }
                let body = args[2..].join(" ");
                let commands: Vec<String> = body
                    .split(';')
                    .map(str::trim)
                    .filter(|command| !command.is_empty())
                    .map(str::to_string)
                    .collect();
                if commands.is_empty() {
                    return MacroCommandOutcome::Message(USAGE.into());
                }
                let count = commands.len();
                self.host.macro_registry.define(name, commands);
                MacroCommandOutcome::Message(format!(
                    "Defined macro '{name}' with {count} command(s). Run it with /{name} or /macro run {name}."
                ))
            }
            Some("delete") => {
                let Some(name) = args.get(1) else {
                    return MacroCommandOutcome::Message(USAGE.into());
                };
                if self
                    .host
                    .macro_registry
                    .delete(name.trim_start_matches('/'))
                {
                    MacroCommandOutcome::Message(format!("Deleted macro '{name}'."))
                } else {
                    MacroCommandOutcome::Message(format!("No macro named '{name}'."))
                }
            }
            Some("run") => {
                let Some(name) = args.get(1) else {
                    return MacroCommandOutcome::Message(USAGE.into());
                };
                self.host
                    .macro_registry
                    .get(name.trim_start_matches('/'))
                    .map_or_else(
                        || MacroCommandOutcome::Message(format!("No macro named '{name}'.")),
                        |commands| MacroCommandOutcome::Run(commands.to_vec()),
                    )
            }
            Some(other) => MacroCommandOutcome::Message(format!(
                "Unknown /macro subcommand '{other}'.\n{USAGE}"
            )),
        }
    }

    pub fn handle_auto_dream_command(&mut self, args: &[String]) -> String {
        let Some(dream) = &self.host.memory.auto_dream else {
            return "Auto-dream is not initialized.".into();
        };

        if args.is_empty() {
            return "Usage: /auto-dream <enable|disable|status>".into();
        }

        match args[0].as_str() {
            "enable" => {
                let mut config = dream.config();
                config.enabled = true;
                if args.len() >= 2
                    && let Ok(n) = args[1].parse::<usize>()
                {
                    config.session_threshold = n;
                }
                if args.len() >= 3
                    && let Ok(n) = args[2].parse::<i64>()
                {
                    config.time_threshold_hours = n;
                }
                // Write the parsed thresholds back: they used to land in a
                // local variable and be echoed without effect — the watcher
                // kept polling the defaults.
                dream.set_config(config.clone());
                // Record a session to trigger immediate check if threshold is 1
                let _ = dream.record_session();

                // Spawn the watcher if API client is available
                if let Some(api) = &self.host.session.api_client {
                    // A previous watcher, if any, is shut down first: the old
                    // sender was simply dropped (no send), leaving the old
                    // loop running — repeated /auto-dream enable stacked
                    // watchers, each polling and each firing its own LLM
                    // call.
                    if let Some(previous) = self.host.memory.dream_shutdown.take() {
                        let _ = previous.send(());
                    }
                    let dream = dream.clone();
                    let api = api.clone_box();
                    let model = self.host.model.current.clone();
                    let _memory_dir = dream.memory_dir.clone();
                    let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel();
                    self.host.memory.dream_shutdown = Some(shutdown_tx);

                    tokio::spawn(async move {
                        let (tx, mut rx) = tokio::sync::mpsc::channel(10);
                        let watcher_handle = tokio::spawn(async move {
                            // Collect recent session summaries as context
                            let recent_sessions: Vec<String> = Vec::new();
                            dream
                                .spawn_watcher_with_model(
                                    tx,
                                    std::time::Duration::from_secs(30),
                                    shutdown_rx,
                                    api.as_ref(),
                                    &model,
                                    recent_sessions,
                                )
                                .await;
                        });

                        // Forward dream results to memory dir
                        while let Some(session) = rx.recv().await {
                            tracing::info!(
                                "Auto-dream completed: analyzed {} sessions",
                                session.sessions_analyzed
                            );
                            // Dream artifacts are already written by complete_dream
                            let _ = session;
                        }
                        let _ = watcher_handle.await;
                    });

                    format!(
                        "Auto-dream enabled (threshold: {} sessions or {}h)",
                        config.session_threshold, config.time_threshold_hours
                    )
                } else {
                    "Auto-dream requires an API client and memory store.".into()
                }
            }
            "disable" => self.host.memory.dream_shutdown.take().map_or_else(
                || "Auto-dream is not running.".into(),
                |tx| {
                    let _ = tx.send(());
                    "Auto-dream disabled.".into()
                },
            ),
            "status" => {
                let config = dream.config();
                let running = self.host.memory.dream_shutdown.is_some();
                let threshold = dream.check_threshold();
                let threshold_msg = match threshold {
                    DreamCheckResult::ShouldDream {
                        sessions_since_last,
                        hours_since_last,
                    } => format!(
                        "thresholds met: {sessions_since_last} sessions, {hours_since_last}h since last dream"
                    ),
                    DreamCheckResult::NotReady => "thresholds not yet met".into(),
                    DreamCheckResult::InProgress => "dream in progress".into(),
                };
                format!(
                    "Auto-dream: {} | config: {} sessions or {}h | {threshold_msg}",
                    if running { "running" } else { "stopped" },
                    config.session_threshold,
                    config.time_threshold_hours,
                )
            }
            _ => "Usage: /auto-dream <enable|disable|status>".into(),
        }
    }

    /// Handle /team-memory command.
    pub fn handle_team_memory_command(&self, args: &[String]) -> String {
        let Some(svc) = &self.host.memory.team_sync else {
            return "Team memory sync is not initialized.".into();
        };

        if args.is_empty() {
            return "Usage: /team-memory <upsert|read|list|delete|sync> [args...]".into();
        }

        match args[0].as_str() {
            "upsert" => {
                if args.len() < 3 {
                    return "Usage: /team-memory upsert <topic> <content>".into();
                }
                let topic = &args[1];
                let content = args[2..].join(" ");
                match svc.upsert(topic, &content) {
                    Ok(entry) => format!(
                        "Team memory upserted: '{}' (checksum: {})",
                        entry.topic,
                        entry.checksum.to_hex()
                    ),
                    Err(e) => format!("Failed to upsert team memory: {e}"),
                }
            }
            "read" => {
                if args.len() < 2 {
                    return "Usage: /team-memory read <topic>".into();
                }
                match svc.read(&args[1]) {
                    Ok(Some(entry)) => format!("[{}]\n{}", entry.topic, entry.content),
                    Ok(None) => "No entry found.".into(),
                    Err(e) => format!("Failed to read team memory: {e}"),
                }
            }
            "list" => match svc.list() {
                Ok(entries) if entries.is_empty() => "No team memories.".into(),
                Ok(entries) => entries
                    .iter()
                    .map(|e| {
                        format!(
                            "- {} (updated: {})",
                            e.topic,
                            e.updated_at.format("%Y-%m-%d %H:%M")
                        )
                    })
                    .collect::<Vec<_>>()
                    .join("\n"),
                Err(e) => format!("Failed to list team memories: {e}"),
            },
            "delete" => {
                if args.len() < 2 {
                    return "Usage: /team-memory delete <topic>".into();
                }
                match svc.delete(&args[1]) {
                    Ok(()) => "Team memory deleted.".into(),
                    Err(e) => format!("Failed to delete team memory: {e}"),
                }
            }
            "sync" => {
                // Sync via in-memory relay or HTTP transport
                // For now, show local state info
                match svc.list() {
                    Ok(entries) => {
                        format!(
                            "Local team memories: {} entries. Use /team-memory sync --remote to sync with relay.",
                            entries.len()
                        )
                    }
                    Err(e) => format!("Failed to list for sync: {e}"),
                }
            }
            _ => "Usage: /team-memory <upsert|read|list|delete|sync> [args...]".into(),
        }
    }

    /// Handle /workspace command — switch or show current workspace directory.
    pub fn handle_workspace_command(&mut self, args: &[String]) -> String {
        if args.is_empty() {
            return format!("Current workspace: {}", self.host.cwd);
        }
        let path = &args[0];
        let expanded = if let Some(stripped) = path.strip_prefix('~') {
            if let Some(home) = home::home_dir() {
                home.join(stripped).to_string_lossy().to_string()
            } else {
                return "Could not expand ~ path.".into();
            }
        } else {
            path.clone()
        };
        let target = std::path::Path::new(&expanded);
        if !target.exists() {
            return format!("Workspace path does not exist: {expanded}");
        }
        if !target.is_dir() {
            return format!("Path is not a directory: {expanded}");
        }
        let abs = target
            .canonicalize()
            .unwrap_or_else(|_| target.to_path_buf());
        let old = std::mem::replace(&mut self.host.cwd, abs.to_string_lossy().to_string());
        format!("Workspace switched: {old} → {}", self.host.cwd)
    }

    /// Handle /trust — report or change this workspace's trust decision.
    ///
    /// The decision is what lets a repository's `.codape/settings.json` bring
    /// `hooks`, `permissions.allow` and `mcp_servers`. Changing it does not
    /// reload the running session: the hooks were installed at startup, and
    /// pretending otherwise would show a decision the process is not honouring.
    pub fn handle_trust_command(&self, args: &[String]) -> String {
        self.handle_trust_command_at(args, &codape_config::config_home())
    }

    /// `/trust` against a given config home. The seam exists so a test can
    /// read and write a trust record without touching the real one.
    pub fn handle_trust_command_at(&self, args: &[String], config_dir: &std::path::Path) -> String {
        let record_path = codape_config::trust_record_path(config_dir);
        let mut record = codape_config::TrustRecord::load(&record_path);
        let key = self.host.cwd.clone();

        match args.first().map(String::as_str) {
            None => {
                let request = self.workspace_trust_request();
                let standing = match record.decision(&key) {
                    Some(true) => "trusted".to_string(),
                    Some(false) => "not trusted".to_string(),
                    None => "no decision recorded".to_string(),
                };
                if request.is_empty() {
                    format!(
                        "Workspace {}: {standing}. Its settings grant nothing that needs a \
                         decision (no hooks, no allow rules, no MCP servers).",
                        self.host.cwd
                    )
                } else {
                    format!(
                        "Workspace {}: {standing}. Its settings carry {}.\n\
                         Use /trust yes or /trust no to change it; this session keeps the \
                         decision it started with.",
                        self.host.cwd,
                        request.summary()
                    )
                }
            }
            Some("yes" | "on" | "true") => {
                record.set(&key, true);
                match record.save(&record_path) {
                    Ok(()) => format!(
                        "Workspace {} is trusted. Restart to apply settings that were \
                         withheld at startup.",
                        self.host.cwd
                    ),
                    Err(error) => format!("Could not save the trust record: {error}"),
                }
            }
            Some("no" | "off" | "false" | "forget") => {
                let changed = codape_config::forget(&mut record, &key);
                if !changed {
                    return format!("Workspace {} had no recorded decision.", self.host.cwd);
                }
                match record.save(&record_path) {
                    Ok(()) => format!(
                        "Workspace {} is no longer trusted. Restart to stop applying its \
                         hooks, allow rules and MCP servers.",
                        self.host.cwd
                    ),
                    Err(error) => format!("Could not save the trust record: {error}"),
                }
            }
            Some(other) => format!("Usage: /trust [yes|no] (got '{other}')"),
        }
    }

    /// What this workspace's own settings would grant if it were trusted.
    ///
    /// Read from the files rather than from the resolved settings: the resolved
    /// view has the untrusted keys already removed, so it cannot describe what
    /// a decision would cover.
    pub fn workspace_trust_request(&self) -> codape_config::TrustRequest {
        let mut request = codape_config::TrustRequest::default();
        for name in ["settings.json", "settings.local.json"] {
            let path = std::path::Path::new(&self.host.cwd)
                .join(".codape")
                .join(name);
            let Ok(content) = std::fs::read_to_string(&path) else {
                continue;
            };
            let Ok(value) = serde_json::from_str::<serde_json::Value>(&content) else {
                continue;
            };
            request = request.union(&codape_config::TrustRequest::from_settings_json(&value));
        }
        request
    }

    /// Handle /keybindings — what the shortcuts are and where they came from.
    ///
    /// The table is the session's live keymap, not the defaults: a binding the
    /// person wrote is shown as it was applied (including the ones that were
    /// rejected, which appear as notes). A command that printed only the file
    /// would tell them what they wrote, not what the session does.
    pub fn handle_keybindings_command(&self) -> String {
        use std::fmt::Write as _;

        let mut output = String::from("Keybindings");
        if self.ui.keybinding_sources.is_empty() {
            output.push_str("\nSources: built-in defaults only\nNo keybindings.json was found at ");
            let _ = writeln!(
                output,
                "{} or {}.",
                codape_config::config_home()
                    .join("keybindings.json")
                    .display(),
                std::path::Path::new(&self.host.cwd)
                    .join(".codape/keybindings.json")
                    .display()
            );
        } else {
            output.push_str("\nSources (applied in this order):");
            for path in &self.ui.keybinding_sources {
                let _ = write!(output, "\n  {}", path.display());
            }
        }
        if !self.ui.keybinding_notes.is_empty() {
            let _ = write!(
                output,
                "\n\n{} problem(s) in the files:",
                self.ui.keybinding_notes.len()
            );
            for note in &self.ui.keybinding_notes {
                let _ = write!(output, "\n  {note}");
            }
        }
        output.push_str("\n\nShortcuts:");
        for (action, strokes) in self.ui.keybindings.table() {
            let keys = if strokes.is_empty() {
                "(unbound)".to_string()
            } else {
                strokes.join(", ")
            };
            let _ = write!(
                output,
                "\n  {:<28} {:<32} {}",
                action.as_str(),
                keys,
                action.context().as_str()
            );
        }
        output.push_str(
            "\n\nRebind with keybindings.json: \
             {\"bindings\":[{\"context\":\"Chat\",\"bindings\":{\"ctrl+o\":\"app:toggleToolOutput\"}}]}. \
             A key assigned to another action moves it; `null` removes a binding.",
        );
        output
    }

    /// Handle /recover command — restore session from crash recovery snapshot.
    pub fn handle_recover_command(&self) -> String {
        let Some(state) = crate::recovery::load(&self.host.cwd) else {
            return "No recovery snapshot found.".into();
        };
        format!(
            "Recovery snapshot found: session={}, messages={}, last_input='{}', saved_at={}",
            state.session_id, state.message_count, state.last_input, state.saved_at
        )
    }

    /// Handle /update-check command — check for new versions.
    pub async fn handle_update_check_command(&self) -> String {
        crate::version::check_for_updates()
            .await
            .unwrap_or_else(|| {
                format!(
                    "You are running the latest version ({})",
                    crate::version::CURRENT_VERSION
                )
            })
    }

    /// Handle /feedback command — generate a title for user feedback.
    pub async fn handle_feedback_command(&self, args: &[String]) -> String {
        let text = args.join(" ");
        if text.is_empty() {
            return "Use /feedback <message> to generate a title for your feedback.".into();
        }
        let Some(ref client) = self.host.session.api_client else {
            return "No API client available.".into();
        };
        match codape_core::prompts::generate_session_title(client.as_ref(), &text).await {
            Ok(title) => format!("Feedback title: \"{title}\"\n\nFeedback: {text}"),
            Err(e) => format!("Failed to generate title: {e}"),
        }
    }

    /// Handle the /teleport command: directory switching, share, join, list, revoke.
    ///
    /// Share/join/list/revoke go through the configured rendezvous service when
    /// `CODAPE_TELEPORT_URL` names one, and through the local share directory
    /// otherwise.
    pub async fn handle_teleport_command(&mut self, args: &[String]) -> String {
        let mgr = match self.host.teleport_manager {
            Some(ref mgr) => mgr.clone(),
            None => return "Teleport manager not initialized.".into(),
        };

        if args.is_empty() {
            return "Usage: /teleport <directory> | --share | --join <token> | --list | --revoke <token>".into();
        }

        match args[0].as_str() {
            "--share" => {
                let Some(session) = self
                    .host
                    .session
                    .engine
                    .as_ref()
                    .map(|e| e.session().clone())
                else {
                    return "No active session to share.".into();
                };
                match mgr.share(&session).await {
                    Ok(token) => match mgr.rendezvous() {
                        Some(rendezvous) => {
                            format!(
                                "Share token: {token}\nJoin it from another machine with: \n  CODAPE_TELEPORT_URL={} codape, then /teleport --join {token}",
                                rendezvous.base_url()
                            )
                        }
                        None => format!("Share token: {token}"),
                    },
                    Err(e) => format!("Failed to share session: {e}"),
                }
            }
            "--join" => {
                if args.len() < 2 {
                    return "Usage: /teleport --join <token>".into();
                }
                let token = &args[1];
                match mgr.join(token).await {
                    Ok(state) => {
                        let new_cwd = state.cwd.to_string_lossy().to_string();
                        self.host.cwd.clone_from(&new_cwd);
                        let _ = std::env::set_current_dir(&new_cwd);
                        if let Some(ref mut engine) = self.host.session.engine {
                            engine.set_session(state);
                        }
                        format!("Joined shared session. CWD: {new_cwd}")
                    }
                    Err(e) => format!("Failed to join session: {e}"),
                }
            }
            "--list" => match mgr.list().await {
                Ok(shares) if shares.is_empty() => "No active shares.".into(),
                Ok(shares) => {
                    let listed: Vec<String> = shares
                        .iter()
                        .map(|share| match &share.session_id {
                            Some(session) => format!("{} ({session})", share.token),
                            None => share.token.clone(),
                        })
                        .collect();
                    format!("Active shares: {}", listed.join(", "))
                }
                Err(e) => format!("Failed to list shares: {e}"),
            },
            "--revoke" => {
                if args.len() < 2 {
                    return "Usage: /teleport --revoke <token>".into();
                }
                let token = &args[1];
                match mgr.revoke(token).await {
                    Ok(true) => format!("Revoked share: {token}"),
                    Ok(false) => format!("Share not found: {token}"),
                    Err(e) => format!("Failed to revoke share: {e}"),
                }
            }
            dir => {
                let target_dir = std::path::PathBuf::from(dir);
                if !target_dir.exists() {
                    return format!("Directory does not exist: {dir}");
                }
                if !target_dir.is_dir() {
                    return format!("Not a directory: {dir}");
                }

                // Save current session to current directory
                if let Some(ref engine) = self.host.session.engine {
                    let session = engine.session().clone();
                    if let Err(e) =
                        mgr.save_to_directory(&session, std::path::Path::new(&self.host.cwd))
                    {
                        return format!("Failed to save session: {e}");
                    }
                }

                // Try to load session from target directory
                let loaded = match mgr.load_from_directory(&target_dir) {
                    Ok(state) => state,
                    Err(e) => return format!("Failed to load session: {e}"),
                };

                // Update CWD and process working directory
                let new_cwd = target_dir
                    .canonicalize()
                    .unwrap_or(target_dir)
                    .to_string_lossy()
                    .to_string();
                self.host.cwd.clone_from(&new_cwd);
                let _ = std::env::set_current_dir(&new_cwd);

                if let Some(ref mut engine) = self.host.session.engine {
                    if let Some(state) = loaded {
                        engine.set_session(state);
                    } else {
                        let mut fresh = SessionState::new(std::path::PathBuf::from(&new_cwd));
                        fresh.session_id = engine.session().session_id;
                        engine.set_session(fresh);
                    }
                }

                format!("Teleported to: {new_cwd}")
            }
        }
    }

    /// Handle `/agents` — inspect sub-agents and their event logs.
    ///
    /// Three subcommands, all backed by the real `AgentManager`:
    /// - `list` — the agents this session has spawned and their status.
    /// - `logs <id> [count]` — read the agent's NDJSON event log, the same
    ///   file the manager writes while the agent runs. Reading it is the
    ///   production consumer of that log.
    /// - `follow <id|all>` — point the session's observable subscription at a
    ///   single agent (or back at all of them). This is the production user of
    ///   the per-agent filter that used to be exercised only by tests.
    pub async fn handle_agents_command(&mut self, args: &[String]) -> String {
        let Some(manager) = self.host.agents.manager.as_ref().map(Arc::clone) else {
            return "Agent manager not initialized.".into();
        };

        match args.first().map(String::as_str) {
            None | Some("list") => {
                // Definitions first: a session with nothing spawned still has
                // agents it can spawn, and "none spawned" alone reads as
                // "there are no agents". They come from the manager, so the
                // list matches what the Agent tool will resolve.
                let (running, defined) = {
                    let manager = manager.lock().await;
                    (manager.list_agents().len(), manager.custom_agent_names())
                };
                let mut lines = Vec::new();
                if !defined.is_empty() {
                    lines.push(format!("{} agent definition(s):", defined.len()));
                    for name in &defined {
                        lines.push(format!("  {name}"));
                    }
                }
                let manager = manager.lock().await;
                let agents = manager.list_agents();
                if agents.is_empty() {
                    if lines.is_empty() {
                        return "No agents have been spawned in this session, and no agent \
                                definitions were found in .codape/agents/."
                            .into();
                    }
                    lines.push(
                        "\nNo agents have been spawned in this session. Spawn one with the \
                         Agent tool, naming a definition above."
                            .into(),
                    );
                } else {
                    lines.push(format!("\n{running} agent(s) spawned:"));
                    for agent in agents {
                        lines.push(format!(
                            "  {} [{}] {}",
                            agent.task_handle.id,
                            format!("{:?}", agent.status()).to_lowercase(),
                            agent.prompt.lines().next().unwrap_or("").trim()
                        ));
                    }
                }
                // `lines` owns its strings; the borrow of the agent list ends
                // with the loop, so release the manager lock before returning.
                drop(manager);
                lines.join("\n")
            }
            Some("logs") => {
                let Some(agent_id) = args.get(1) else {
                    return "Usage: /agents logs <agent-id> [count]".into();
                };
                let count = match args.get(2) {
                    Some(raw) => match raw.parse::<usize>() {
                        Ok(n) if n > 0 => n,
                        _ => return format!("Invalid count {raw:?}; expected a positive integer."),
                    },
                    None => 20,
                };
                match codape_agents::read_agent_log(agent_id) {
                    Err(error) => format!("Could not read the log for {agent_id}: {error}"),
                    Ok(events) if events.is_empty() => {
                        format!("No logged events for {agent_id}.")
                    }
                    Ok(events) => {
                        let total = events.len();
                        let shown = events.iter().rev().take(count).rev();
                        let mut lines = vec![format!(
                            "{total} event(s) for {agent_id} (showing last {}):",
                            total.min(count)
                        )];
                        for event in shown {
                            lines.push(format!("  {event:?}"));
                        }
                        lines.join("\n")
                    }
                }
            }
            Some("follow") => {
                let Some(target) = args.get(1) else {
                    return "Usage: /agents follow <agent-id|all>".into();
                };
                let manager = manager.lock().await;
                let subscription = manager.subscribe_to_agent(target);
                drop(manager);
                match subscription {
                    Some(rx) => {
                        self.host.agents.observable_rx = Some(rx);
                        if target == "all" {
                            "Following observable events from all agents.".into()
                        } else {
                            format!("Following observable events from agent {target}.")
                        }
                    }
                    None => "The agent manager has no event channel to subscribe to.".into(),
                }
            }
            Some(command @ ("pin" | "unpin")) => {
                let Some(target) = args.get(1) else {
                    return "Usage: /agents <pin|unpin> <agent-id>".into();
                };
                // Named, so idempotent — `/agents pin` twice is still pinned.
                // The roster's row is the toggle; a command that said "pin"
                // and unpinned would be a trap for a script.
                let want = command == "pin";
                let currently = self
                    .host
                    .agents
                    .pinned_agents
                    .iter()
                    .any(|pinned| pinned == target);
                if want != currently {
                    let _ = codape_session::session_lists::toggle_pin(
                        &mut self.host.agents.pinned_agents,
                        target,
                    );
                }
                if want {
                    format!("Pinned agent {target} to the top of the roster.")
                } else {
                    format!("Unpinned agent {target}.")
                }
            }
            Some(other) => {
                format!(
                    "Unknown /agents subcommand {other:?}. \
                     Usage: /agents <list|logs|follow|pin|unpin>"
                )
            }
        }
    }

    /// Connection state and server/conflict lists for the command context.
    pub fn mcp_state(&self) -> (bool, Vec<String>, Vec<String>) {
        let slot = self
            .host
            .mcp
            .manager
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(manager) = slot.as_ref() else {
            return (false, Vec::new(), Vec::new());
        };
        let servers = manager.list_servers();
        let connected = servers.iter().any(|name| manager.is_running(name));
        let conflicts = manager.tool_conflicts();
        drop(slot);
        (connected, servers, conflicts)
    }

    pub fn build_context(&self) -> CommandContext {
        let (session_id, session_title, message_count, permission_mode) =
            self.host.session.engine.as_ref().map_or_else(
                || {
                    (
                        "repl_session".to_string(),
                        "REPL Session".to_string(),
                        self.history.len(),
                        PermissionMode::default(),
                    )
                },
                |engine| {
                    let session = engine.session();
                    let permission_mode = engine
                        .permission_checker()
                        .lock()
                        .map(|checker| checker.mode())
                        .unwrap_or_default();
                    (
                        session.session_id.to_string(),
                        session
                            .title
                            .clone()
                            .unwrap_or_else(|| "REPL Session".to_string()),
                        session.messages.len(),
                        permission_mode,
                    )
                },
            );

        let mut ctx = CommandContext::new(
            self.host.cwd.clone(),
            session_id,
            session_title,
            self.host.model.current.clone(),
        );
        ctx.message_count = message_count;
        ctx.permission_mode = permission_mode;
        ctx.vim_mode = self.ui.vim_mode_enabled;
        ctx.theme.clone_from(&self.ui.current_theme);
        ctx.git_branch = current_git_branch(&self.host.cwd);
        ctx.version = env!("CARGO_PKG_VERSION").to_string();
        // Commands gate themselves by name (`is_feature_enabled`), so the
        // resolved flags have to reach the context. Leaving this empty made
        // every flag-gated command dead in production, even when the user
        // passed `--betas` or `CODAPE_FEATURE_FLAGS`.
        ctx.feature_flags = self.host.options.feature_flags.as_map();
        // These two fields were never assigned, so `/mcp`, `/status`,
        // `/doctor`, `/config` always said "disconnected" and `/hooks`
        // always said zero.
        ctx.active_hooks = self.host.hooks.active;
        ctx.active_hook_details.clone_from(&self.host.hook_details);
        let (mcp_connected, mcp_servers, mcp_conflicts) = self.mcp_state();
        ctx.mcp_connected = mcp_connected;
        ctx.mcp_servers = mcp_servers;
        ctx.mcp_conflicts = mcp_conflicts;
        let mut components: Vec<(String, String)> = Vec::new();
        for (name, _) in &self.host.plugins.themes {
            components.push(("theme".into(), name.clone()));
        }
        for (name, _) in &self.host.plugins.output_styles {
            components.push(("output-style".into(), name.clone()));
        }
        for (name, _) in &self.host.plugins.lsp_servers {
            components.push(("lsp-server".into(), name.clone()));
        }
        if let Some(monitors) = self
            .host
            .plugins
            .monitors
            .as_ref()
            .and_then(|m| m.as_object())
        {
            for name in monitors.keys() {
                components.push(("monitor".into(), name.clone()));
            }
        }
        for (kind, names) in &self.host.plugins.other_components {
            for name in names {
                components.push((kind.clone(), name.clone()));
            }
        }
        ctx.plugin_components = components;
        ctx.plugin_themes = self
            .host
            .plugins
            .themes
            .iter()
            .map(|(name, _)| name.clone())
            .collect();
        // Remote environment variables live in their own file, never in
        // settings (a repository-controlled settings file must not be able to
        // inject environment variables).
        ctx.env = codape_commands::load_remote_env();
        // `/todos` prints the real list, which lives in the dispatcher's store.
        // The panel draws the same rows from the same store through
        // `sync_todo_panel`; a command that read anything else could disagree
        // with what is on screen.
        ctx.todos = self
            .host
            .agents
            .dispatcher
            .as_deref()
            .map(|dispatcher| {
                dispatcher
                    .todo_store()
                    .get_all()
                    .into_iter()
                    .map(|item| codape_commands::TodoRow {
                        subject: item.subject,
                        description: item.description,
                        status: match item.status {
                            codape_tools::TodoStatus::Pending => {
                                codape_commands::TodoStatus::Pending
                            }
                            codape_tools::TodoStatus::InProgress => {
                                codape_commands::TodoStatus::InProgress
                            }
                            codape_tools::TodoStatus::Completed => {
                                codape_commands::TodoStatus::Completed
                            }
                        },
                    })
                    .collect()
            })
            .unwrap_or_default();
        ctx.recent_commands = self
            .command_history
            .list(1000)
            .iter()
            .map(|entry| {
                if entry.args.is_empty() {
                    format!("/{}", entry.cmd)
                } else {
                    format!("/{} {}", entry.cmd, entry.args.join(" "))
                }
            })
            .collect();
        ctx.api_key_set = self.host.session.api_client.is_some();
        // The surface commands report what is presenting the session, and the
        // built-in presenter is the terminal. Its descriptor is built the way
        // the mod session builds it, so `/desktop` and `/mobile` cannot
        // disagree with what a mod sees as `e.surface` — including whether
        // this terminal can draw images.
        ctx.surface = {
            use codape_core::surface::UiSurface as _;
            codape_ui::surface::TerminalSurface::new()
                .descriptor()
                .clone()
        };
        // `/terminal-setup` reports the same detection that chose the key
        // encoding, so the command cannot describe a terminal the session is
        // not on. The id test is the surface's question: a host presenting a
        // session somewhere other than a terminal has none to identify.
        ctx.terminal =
            (ctx.surface.id.as_str() == codape_core::surface::SurfaceId::TERMINAL).then(|| {
                let profile = codape_ui::terminal_profile::TerminalProfile::from_env();
                codape_commands::TerminalReport {
                    name: profile.name().to_string(),
                    kind: profile.kind.label().to_string(),
                    disambiguating: matches!(
                        profile.keyboard_protocol,
                        codape_ui::terminal_profile::KeyboardProtocol::Disambiguate
                    ),
                    supports_disambiguation: profile.kind.supports_kitty_keyboard(),
                    override_env: codape_ui::terminal_profile::KEYBOARD_PROTOCOL_ENV.to_string(),
                    override_value: std::env::var(
                        codape_ui::terminal_profile::KEYBOARD_PROTOCOL_ENV,
                    )
                    .ok()
                    .filter(|value| !value.trim().is_empty()),
                }
            });
        ctx.elapsed_secs = self
            .ui
            .query_start_time
            .map_or(0, |t| t.elapsed().as_secs());
        if let Some(ref engine) = self.host.session.engine {
            ctx.cost_summary = engine.cost_summary();
            let usage = engine.total_usage();
            ctx.input_tokens = usage.input_tokens;
            ctx.output_tokens = usage.output_tokens;
            ctx.cache_read_tokens = usage.cache_read_tokens;
            ctx.cache_creation_tokens = usage.cache_creation_tokens;
            // `None` when the session touched a model with no known price;
            // `/cost` prints that as `n/a (model price unknown)` rather than
            // as a dollar figure built on Sonnet's fallback rate.
            ctx.cost_usd = engine.cost_tracker().known_total_cost();
            // `/copy` needs the text itself. `message_count` above is the size
            // of the same list and cannot stand in for it: the handler used to
            // have nothing but the count, which is why it copied a placeholder.
            ctx.transcript.clone_from(&engine.session().messages);
        }
        ctx
    }
}

/// Run one command line outside the TUI.
///
/// Unlike the interactive path, this does not stop to confirm a command
/// marked `destructive`: there is nobody to ask. An interactive session
/// asks first (the `Confirm` overlay before running the command); a
/// headless run carries out what it was told to, which is what running it
/// without a person present means.
/// Get the current git branch for the statusline.
pub fn current_git_branch(cwd: &str) -> String {
    codape_core::git_hardening::git_command()
        .args(["branch", "--show-current"])
        .current_dir(cwd)
        .output()
        .ok()
        .and_then(|o| {
            if o.status.success() {
                Some(String::from_utf8_lossy(&o.stdout).trim().to_string())
            } else {
                None
            }
        })
        .unwrap_or_default()
}

/// A directory as the welcome page shows it: the home directory written `~`.
///
/// The comparison is on whole path components, not on a string prefix: a home
/// at `/Users/sam` must not turn `/Users/samantha/project` into
/// `~antha/project`. A path outside the home, or one where the home cannot be
/// determined, is returned unchanged.
pub fn display_cwd(cwd: &str) -> String {
    let Some(home) = home::home_dir() else {
        return cwd.to_string();
    };
    let path = std::path::Path::new(cwd);
    match path.strip_prefix(&home) {
        Ok(rest) if rest.as_os_str().is_empty() => "~".to_string(),
        Ok(rest) => format!("~/{}", rest.display()),
        Err(_) => cwd.to_string(),
    }
}
