//! Taking input: the status bar and suggestion lists the terminal redraws,
//! the `!` command, voice, shell results, and the one entry point every
//! keystroke and paste goes through.
//!
//! Twelfth slice of the `impl ReplLoop` split.

use super::*;

impl ReplLoop {
    /// Sync REPL state into the TUI statusline.
    pub(super) fn sync_statusline(&self, statusline: &mut codape_ui::statusline::Statusline) {
        statusline.model.clone_from(&self.host.model.current.0);
        statusline
            .format
            .clone_from(&self.ui.settings_statusline_format);
        statusline.session_title = if self.host.session.effects.title_generated {
            "Active".into()
        } else {
            "New Session".into()
        };
        statusline.git_branch = commands::current_git_branch(&self.host.cwd);
        statusline.provider.clone_from(&self.ui.provider_label);
        statusline.cwd = commands::display_cwd(&self.host.cwd);
        // The two numbers here used to be invented: `self.history` is the list
        // of prompts the user typed, not a token count, and the cost was a
        // literal 0.0. Both read from the engine now, which is the only place
        // the provider's own numbers reach. With no engine yet — before the
        // first turn — there is nothing to report and zero is the truth.
        let (tokens, cost) = self
            .host
            .session
            .engine
            .as_ref()
            .map_or((0, None), |engine| {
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
    pub(super) fn sync_permission_bar(&self, bar: &mut codape_ui::permission_bar::PermissionBar) {
        if let Some(ref engine) = self.host.session.engine {
            let checker = engine.permission_checker();
            if let Ok(c) = checker.lock() {
                bar.mode = c.mode();
            }
        }
    }

    /// Update slash-command suggestion overlay based on current input.
    pub(super) fn update_slash_suggestions(&self, ui_state: &mut codape_ui::state::UiState) {
        use codape_ui::overlay::Overlay;

        if ui_state.input.text.starts_with('/') {
            let query = ui_state.input.text.trim_start_matches('/');
            let cmds: Vec<String> = self
                .host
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
    pub(super) fn update_mention_suggestions(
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
        let files = live.project_files(&self.host.cwd);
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
    pub(super) fn handle_mcp_form_key(
        &mut self,
        key: &crossterm::event::KeyEvent,
        ui_state: &mut codape_ui::state::UiState,
    ) -> bool {
        use crossterm::event::{KeyCode, KeyModifiers};

        if self.host.mcp.pending_form.is_none() {
            return false;
        }

        match key.code {
            KeyCode::Esc | KeyCode::Char('c')
                if key.code == KeyCode::Esc || key.modifiers.contains(KeyModifiers::CONTROL) =>
            {
                self.host.mcp.pending_form = None;
                if let Some(tx) = self.host.mcp.pending_elicitation.take() {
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
                if let Some(form) = self.host.mcp.pending_form.as_mut() {
                    form.move_focus(1);
                    ui_state.notifications.info(form.focus_hint());
                }
            }
            KeyCode::BackTab | KeyCode::Up => {
                if let Some(form) = self.host.mcp.pending_form.as_mut() {
                    form.move_focus(-1);
                    ui_state.notifications.info(form.focus_hint());
                }
            }
            KeyCode::Enter => {
                let mut form = self.host.mcp.pending_form.take().expect("form is open");
                match form.submit() {
                    Ok(content) => {
                        if let Some(tx) = self.host.mcp.pending_elicitation.take() {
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
                        self.host.mcp.pending_form = Some(form);
                    }
                }
            }
            KeyCode::Backspace => {
                if let Some(form) = self.host.mcp.pending_form.as_mut() {
                    form.backspace();
                }
            }
            KeyCode::Delete => {
                if let Some(form) = self.host.mcp.pending_form.as_mut() {
                    form.clear_field();
                }
            }
            KeyCode::Char(c)
                if !key.modifiers.contains(KeyModifiers::CONTROL)
                    && !key.modifiers.contains(KeyModifiers::ALT) =>
            {
                if let Some(form) = self.host.mcp.pending_form.as_mut() {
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
            .host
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
            self.host.permissions.pending_shell_command = Some(command.clone());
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
    pub(super) fn start_voice_transcription(&self, ui_state: &mut codape_ui::state::UiState) {
        // The same gate `/voice` applies, for the same reason: the flag is how
        // a machine that must not listen says so, and a key that bypassed it
        // would make the flag advisory.
        if !self.host.options.feature_flags.voice_mode {
            ui_state
                .notifications
                .warn("Voice mode is off. Enable the voice_mode feature flag.");
            return;
        }
        let Some(command) =
            crate::voice_input::command_from_file(&codape_session::plugins::user_settings_path())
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
        let cwd = self.host.cwd.clone();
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
    pub(super) fn apply_voice_result(
        result: VoiceResult,
        ui_state: &mut codape_ui::state::UiState,
    ) {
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
    pub(super) fn spawn_shell_command(
        &self,
        command: String,
        ui_state: &mut codape_ui::state::UiState,
    ) {
        let Some(dispatcher) = self.host.agents.dispatcher.clone() else {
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
    pub(super) fn apply_shell_result(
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
    pub(super) fn push_attached_images(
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

    pub(super) fn process_tui_input(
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
        if self.host.mcp.pending_form.is_some() {
            return;
        }

        // If there's a pending elicitation, treat this input as the answer.
        if let Some(tx) = self.host.mcp.pending_elicitation.take() {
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
            let expansion =
                crate::file_mentions::expand(text, std::path::Path::new(&self.host.cwd));
            if expansion.changed_anything() {
                expanded = expansion.text;
            }
            if !expansion.images.is_empty() {
                let count = expansion.images.len();
                self.host
                    .session
                    .effects
                    .pending_images
                    .extend(expansion.images);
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
            Self::push_attached_images(ui_state, &self.host.session.effects.pending_images);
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
            if !self.host.options.no_slash_commands {
                match cmd_name {
                    "exit" | "quit" => {
                        self.host.running = false;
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
                            self.host.pending_deferred = Some(deferred);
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
                        let result = self.host.commands.execute("vim", &ctx, &args);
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
                            self.host
                                .commands
                                .execute("plan", &self.build_context(), &args);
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
                            std::path::Path::new(&self.host.cwd).join(raw_path)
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
            if !self.host.options.no_slash_commands
                && self.host.macro_registry.has(cmd_name)
                && let Some(commands) = self.host.macro_registry.get(cmd_name)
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
            if let Some(cmd) = self.host.commands.find(cmd_name)
                && cmd.destructive
            {
                self.host.permissions.pending_destructive_cmd = Some((cmd_name.to_string(), args));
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
            if let Some(prompt) = self.host.session.effects.pending_submit_prompt.take() {
                ui_state.messages.push(codape_ui::message_list::Message {
                    role: codape_ui::message_list::MessageRole::User,
                    content: prompt.clone().into(),
                    tool_name: None,
                    streaming: false,
                    folded: false,
                    image: None,
                });
                if self.host.session.engine.is_some()
                    && !*thinking
                    && query_done_rx.is_none()
                    && !ui_state.overlays.is_active()
                {
                    self.host.mods.auto_turns = 0;
                    self.host.mods.prompts_this_turn = 0;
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
        } else if self.host.session.engine.is_some() {
            // A person submitted a prompt: the auto-turn chain starts over.
            self.host.mods.auto_turns = 0;
            self.host.mods.prompts_this_turn = 0;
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
            self.host.mods.auto_turns = 0;
            self.host.mods.prompts_this_turn = 0;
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
}
