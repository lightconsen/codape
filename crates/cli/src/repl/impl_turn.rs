//! Driving a turn from the terminal's side: starting one, answering a
//! permission prompt, stopping it, and the slash-command paths that run
//! synchronously around it.
//!
//! Eleventh slice of the `impl ReplLoop` split.

use super::*;

impl ReplLoop {
    pub(super) fn start_tui_query(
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
        let mut engine = self.host.session.engine.take().unwrap();
        engine.set_fallback_model(self.host.model.fallback_model.clone());
        // The engine moves into the task below, so the handle is what Ctrl+C
        // can reach: without it the key abandoned the result while the work
        // carried on.
        self.host.running_query = Some(engine.interrupt_handle());
        let (tx, rx) = tokio::sync::oneshot::channel();
        let (elicit_tx, erx) = tokio::sync::mpsc::channel(4);
        let (tui_elicit_tx, terx) = tokio::sync::mpsc::channel(1);
        engine.set_elicitation_handler(Box::new(TuiElicitationHandler::new(tui_elicit_tx)));
        if let Some(ref dispatcher) = self.host.agents.dispatcher {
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

    pub(super) async fn respond_to_confirmation(
        &self,
        request: ConfirmationRequest,
        response: ConfirmationResponse,
        ui_state: &mut codape_ui::state::UiState,
        phase: &mut InteractivePhase,
    ) {
        if let Some(bus) = self.host.permissions.confirmation_bus.as_ref() {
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
    pub(super) fn stop_running_query(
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
        if let Some(handle) = self.host.running_query.take() {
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
        self.host.mcp.pending_elicitation = None;
        self.host.mcp.pending_form = None;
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
        if let Some(ref dispatcher) = self.host.agents.dispatcher {
            dispatcher.set_elicit_tx(None);
        }
    }

    /// Execute a single command through the registry and display the result in the TUI.
    pub(super) fn execute_and_display_command(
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
        let result = self.host.commands.execute(cmd_name, &ctx, args);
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

        if cmd_name == "clear" && self.host.commands.find("clear").is_some() {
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
    pub(super) fn spawn_deferred_work(&mut self) {
        let Some(deferred) = self.host.pending_deferred.take() else {
            return;
        };
        let cwd = self.host.cwd.clone();
        let tx = self.shell_results.tx.clone();
        // `/hooks test` needs the installed executor, which the task cannot
        // borrow from the loop. Both are captured now, before the spawn.
        let hook_executor = self
            .host
            .session
            .engine
            .as_ref()
            .map(codape_core::QueryEngine::hook_executor);
        let session_id = self
            .host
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
                    codape_session::host_structs::SessionHost::install_plugin_from(&cwd, &source)
                        .await,
                ),
                codape_commands::CommandDeferred::McpAdd {
                    name,
                    target,
                    remote,
                } => (
                    format!("/mcp add {name}"),
                    codape_session::host_structs::SessionHost::mcp_add(
                        &cwd, &name, &target, remote,
                    ),
                ),
                codape_commands::CommandDeferred::McpRemove { name } => (
                    format!("/mcp remove {name}"),
                    codape_session::host_structs::SessionHost::mcp_remove(&cwd, &name),
                ),
                codape_commands::CommandDeferred::McpTest { name } => (
                    format!("/mcp test {name}"),
                    codape_session::host_structs::SessionHost::mcp_test(&cwd, &name).await,
                ),
                codape_commands::CommandDeferred::HookFire { event } => {
                    // The engine cannot move into this task, but the executor
                    // it holds is an `Arc`.
                    match hook_executor {
                        Some(executor) => (
                            format!("/hooks test {event}"),
                            codape_session::host_structs::SessionHost::fire_hook_for_test(
                                executor,
                                &event,
                                &session_id,
                            )
                            .await,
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
    pub(super) fn perform_session_clear(&mut self) -> String {
        let removed = self
            .host
            .session
            .engine
            .as_ref()
            .map_or(0, |engine| engine.session().messages.len());

        if let Some(ref mut engine) = self.host.session.engine {
            let mut session = engine.session().clone();
            session.messages.clear();
            engine.set_session(session);
        }
        self.history.clear();
        self.host.session.effects = SessionEffects::default();
        // The todo list belongs to the conversation it was written for. A
        // cleared session that kept the old rows would show a plan nothing in
        // the transcript refers to.
        if let Some(dispatcher) = self.host.agents.dispatcher.as_deref() {
            dispatcher.todo_store().clear();
        }

        if removed == 0 {
            "Session cleared. (There was nothing in it.)".to_string()
        } else {
            format!("Session cleared. ({removed} message(s) removed)")
        }
    }

    fn clear_tui_session(&mut self, ui_state: &mut codape_ui::state::UiState, message: String) {
        let prior_session_id = self.host.current_session_id();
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
        self.host
            .clear_interactive_snapshot(prior_session_id.as_deref());
    }

    /// Execute piped commands: split on `|`, run sequentially, pass output as pipe_input.
    pub(super) fn execute_piped_commands(
        &mut self,
        text: &str,
        ui_state: &mut codape_ui::state::UiState,
    ) {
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

            let result = self.host.commands.execute(cmd_name, &ctx, &args);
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
    pub(super) fn execute_single_command(
        &mut self,
        cmd_str: &str,
        ui_state: &mut codape_ui::state::UiState,
    ) {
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
            let result = self.host.commands.execute(cmd_name, &ctx, &args);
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
    pub(super) fn perform_rewind(&mut self, n: usize) -> Result<(usize, usize, usize), String> {
        let Some(engine) = self.host.session.engine.as_mut() else {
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

        let (restored, removed_files) =
            self.host.checkpoint_store.as_ref().map_or((0, 0), |store| {
                let report = store.restore(&undone_call_ids);
                (report.restored.len(), report.removed.len())
            });
        Ok((removed, restored, removed_files))
    }
}
