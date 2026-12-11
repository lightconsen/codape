//! What the loop does with an engine event, and the two mod-UI handlers that
//! arrive through the same path.
//!
//! Third slice of the `impl ReplLoop` split.

use super::{
    EngineEvent, InteractiveLive, ModUiFocus, NotificationSupport, ReplLoop, TuiKeyFlow,
    apply_agent_event, clear_permission_overlay, complete_plan, extend_transcript_selection,
    jump_diff_file, permission_activity_label, push_activity_row, record_activity, set_plan_step,
    stash_or_restore_input, sync_permission_overlay, sync_todo_panel, toggle_transcript_fullscreen,
};
use codape_core::engine::{QueryEngine, TerminalReason};
use codape_core::types::{ToolCall, running_status};
use codape_session::mcp_elicitation::TuiElicitationRequest;

impl ReplLoop {
    pub(super) fn apply_engine_event(
        &mut self,
        engine_event: EngineEvent,
        live: &mut InteractiveLive,
        ui_state: &mut codape_ui::state::UiState,
        notify: NotificationSupport,
    ) {
        use codape_ui::message_list::{Message, MessageRole};
        use codape_ui::overlay::Overlay;
        use std::time::{Duration, Instant};

        self.host.record_engine_event_telemetry(&engine_event);
        match engine_event {
            EngineEvent::ThinkingDelta(delta) => {
                // Reasoning is its own row, and it belongs above the answer it
                // explains. The turn's assistant row is pushed when the query
                // starts, before any delta, so appending here would put the
                // reasoning *under* an answer that has not been written yet.
                live.phase.note_text_delta();
                set_plan_step(ui_state, "Thinking through response");
                // The turn's assistant row is pushed empty when the query
                // starts, so the insertion point is that row; without one
                // (a headless path) the reasoning goes at the end.
                let at = ui_state
                    .messages
                    .messages
                    .iter()
                    .rposition(|msg| msg.role == MessageRole::Assistant && msg.content.is_empty())
                    .unwrap_or(ui_state.messages.messages.len());
                // Only the row directly above the answer belongs to this turn;
                // an older thinking row further back is a previous turn's and
                // must not absorb this delta.
                if at > 0 && ui_state.messages.messages[at - 1].role == MessageRole::Thinking {
                    let row = &mut ui_state.messages.messages[at - 1];
                    let mut content = row.content.to_string();
                    content.push_str(&delta);
                    row.content = content.into();
                } else {
                    ui_state.messages.insert(
                        at,
                        Message {
                            role: MessageRole::Thinking,
                            content: delta.into(),
                            tool_name: None,
                            streaming: true,
                            // Folded by default: the answer is what was asked
                            // for, and a page of reasoning above it pushes the
                            // answer off the bottom of the pane.
                            folded: true,
                            image: None,
                        },
                    );
                }
                if live.last_stream_snapshot.elapsed() >= Duration::from_secs(1) {
                    self.persist_interactive_snapshot(ui_state);
                    live.last_stream_snapshot = Instant::now();
                }
            }
            EngineEvent::TextDelta(delta) => {
                live.phase.note_text_delta();
                set_plan_step(ui_state, "Thinking through response");
                if let Some(last) = ui_state
                    .messages
                    .messages
                    .iter_mut()
                    .rev()
                    .find(|msg| msg.role == MessageRole::Assistant)
                {
                    let mut content = last.content.to_string();
                    content.push_str(&delta);
                    last.content = content.into();
                    last.streaming = true;
                }
                if live.last_stream_snapshot.elapsed() >= Duration::from_secs(1) {
                    self.persist_interactive_snapshot(ui_state);
                    live.last_stream_snapshot = Instant::now();
                }
            }
            EngineEvent::ToolUseSummary { id, summary, .. } => {
                // Render with the matching `ToolCallStart`, which
                // also carries the summary. Holding it here keeps
                // the two events from producing duplicate rows
                // while still letting this event drive the label.
                self.host.tools.use_summaries.insert(id, summary);
            }
            EngineEvent::ToolCallStart {
                id,
                name,
                summary,
                input,
            } => {
                let summary = self.host.tools.use_summaries.remove(&id).unwrap_or(summary);
                self.host.tools.names.insert(id.clone(), name.clone());
                // The footer and the plan panel say what kind of work this
                // is; the transcript and the activity log keep the sentence,
                // which is where the detail belongs. `summary` is still the
                // fallback for a tool the phase model does not know.
                let label = running_status(&name, input.as_ref(), &summary);
                live.phase.note_tool_start(&label);
                set_plan_step(ui_state, &label);
                // The log feeds `/activity`; the transcript row is
                // the ToolCall message below, so this must not add
                // a second visible row.
                record_activity(ui_state, &summary);
                ui_state.messages.push(Message {
                    role: MessageRole::ToolCall,
                    content: summary.into(),
                    tool_name: Some(name.into()),
                    streaming: false,
                    folded: false,
                    image: None,
                });
                self.persist_interactive_snapshot(ui_state);
            }
            EngineEvent::ToolCallEnd { id, result } => {
                // A call blocked before its start event never
                // consumed its label; drop it here.
                self.host.tools.use_summaries.remove(&id);
                let tool_name = self
                    .host
                    .tools
                    .names
                    .remove(&id)
                    .unwrap_or_else(|| "Tool".to_string());
                live.phase.note_tool_end();
                complete_plan(ui_state);
                live.pending_confirmation = None;
                clear_permission_overlay(ui_state);
                let content = if result.is_error {
                    // Name the tool and the first line of the
                    // error: "Tool failed" alone cannot be acted
                    // on, and the output lives further up the
                    // transcript.
                    let reason = result
                        .output
                        .lines()
                        .next()
                        .unwrap_or_default()
                        .trim()
                        .chars()
                        .take(80)
                        .collect::<String>();
                    let reason = if reason.is_empty() {
                        "no output".to_string()
                    } else {
                        reason
                    };
                    ui_state
                        .notifications
                        .err(format!("{tool_name} failed: {reason}"));
                    format!("Error: {}", result.output)
                } else {
                    ui_state
                        .notifications
                        .success(format!("{tool_name} completed"));
                    result.output
                };
                // `TodoWrite` writes the list into the dispatcher's store, and
                // the result row alone ("Wrote 3 todo(s)") never shows it. The
                // panel mirrors the store on every result rather than keying
                // off the tool name: the name arrives on a separate
                // `ToolCallStart`, and a lost start would leave the panel
                // empty for the rest of the session. Reading it is a mutex
                // and a clone of a list that is usually a handful of rows.
                ui_state.messages.push(Message {
                    role: MessageRole::ToolResult,
                    content: content.into(),
                    // Kept for syntax highlighting and future
                    // per-tool rendering; the result row does not
                    // print a second `[name]` label.
                    tool_name: Some(tool_name.into()),
                    streaming: false,
                    folded: false,
                    image: None,
                });
                sync_todo_panel(ui_state, self.host.agents.dispatcher.as_deref());
                self.persist_interactive_snapshot(ui_state);
            }
            EngineEvent::PermissionRequest { tool, args, .. } => {
                // `Waiting for permission` names the state and the sentence
                // names the call — deliberately the same words as before the
                // phase model, because a permission prompt is the one surface
                // where the summary *is* the thing being asked about.
                let label = permission_activity_label(&ToolCall::summarize_activity(&tool, &args));
                live.phase.note_permission_request(&tool, &args);
                set_plan_step(ui_state, &label);
                push_activity_row(ui_state, &label);
                ui_state.permission_bar.set_pending(label.clone());
                sync_permission_overlay(
                    ui_state,
                    &tool,
                    &args.to_string(),
                    "Awaiting approval",
                    true,
                );
                ui_state.notifications.warn(label.clone());
                codape_ui::terminal_notification::emit(
                    "Codape",
                    &format!("Permission needed: {label}"),
                    notify.osc9,
                    notify.inside_tmux,
                );
                self.persist_interactive_snapshot(ui_state);
            }
            EngineEvent::AgentEvent { agent_id, event } => {
                apply_agent_event(ui_state, &agent_id, &event);
                self.persist_interactive_snapshot(ui_state);
            }
            EngineEvent::ModUi(elements) => {
                // A mod rendered UI during a hook. The tree is a
                // snapshot, so it renders here without touching
                // the mod runtime. It belongs in the transcript,
                // not on stdout interleaved with the turn.
                let rendered = codape_ui::mod_elements::render_mod_ui_text(
                    &elements,
                    codape_ui::mod_elements::MOD_UI_DEFAULT_WIDTH,
                );
                if rendered.is_empty() {
                    // An empty tree clears what was focusable: there
                    // is no block to route input to.
                    live.mod_ui_focus = ModUiFocus::default();
                } else {
                    ui_state.messages.push(Message {
                        role: MessageRole::System,
                        content: rendered.into(),
                        tool_name: None,
                        streaming: false,
                        folded: false,
                        image: None,
                    });
                    let index = ui_state.messages.messages.len().saturating_sub(1);
                    live.mod_ui_focus.reset(&elements, index);
                    self.persist_interactive_snapshot(ui_state);
                }
            }
            EngineEvent::ModPanel(updates) => {
                // A panel is not transcript content: it takes rows of its own
                // and stays across redraws and `/clear`. Applying it here is
                // all the interactive surface has to do; the next frame draws
                // whatever the store holds.
                let dropped = ui_state.panels.apply(&updates);
                if dropped > 0 {
                    ui_state.notifications.err(format!(
                        "{dropped} mod panel(s) were not shown: at most {} panels at a time",
                        codape_core::ui_protocol::MAX_PANEL_SLOTS
                    ));
                }
            }
            EngineEvent::StreamInterrupted {
                reason,
                partial_len,
                will_retry,
            } => {
                // Only the retry case belongs here. A terminal interruption
                // also ends the turn with `IncompleteAnswer` (or
                // `TokenLimitStop`), and the turn-result handler says so once —
                // repeating it from this event would print the same warning
                // twice. A retry is transient and nothing else reports it, so
                // the person sees *why* the answer pauses instead of a stalled
                // spinner.
                if will_retry {
                    tracing::info!(reason = %reason, partial_len, "stream interrupted; retrying");
                    set_plan_step(
                        ui_state,
                        &format!(
                            "Connection interrupted after {partial_len} characters — retrying"
                        ),
                    );
                }
            }
            EngineEvent::PermissionExplanation { tool, explanation } => {
                // The Risk line carries the deterministic shell
                // analysis when there is one ("Dangerous: rm -rf
                // ..."). The explanation is model prose and arrives
                // on its own schedule; replacing the analysis with
                // it left the user approving a dangerous command
                // whose danger was no longer on screen. It fills
                // the line only when nothing else does.
                let has_analysis = ui_state.permission_detail.as_ref().is_some_and(|detail| {
                    detail.tool.eq_ignore_ascii_case(&tool)
                        && !matches!(detail.risk_summary.trim(), "" | "Awaiting approval")
                });
                if !has_analysis {
                    if let Some(detail) = ui_state.permission_detail.as_mut()
                        && detail.tool.eq_ignore_ascii_case(&tool)
                    {
                        detail.risk_summary.clone_from(&explanation);
                    }
                    if let Some(Overlay::PermissionDialog {
                        tool: open_tool,
                        risk_summary,
                        ..
                    }) = ui_state.overlays.top_mut()
                        && open_tool.eq_ignore_ascii_case(&tool)
                    {
                        risk_summary.clone_from(&explanation);
                    }
                }
                self.persist_interactive_snapshot(ui_state);
            }
            EngineEvent::HistoryRewritten { .. } => {
                // The engine replaced the history (compaction, rewind) and is
                // no longer a transcript writer: the session's sink owns the
                // file, and the shrunken count below `written` is what turns
                // its next job into a rewrite. The engine handed the list
                // over with the event; reading it from the engine keeps one
                // copy of the rule.
                if !self.host.options.no_persistence
                    && let Some(engine) = self.host.session.engine.as_ref()
                {
                    let session = engine.session();
                    self.host
                        .persist_transcript(&session.session_id.to_string(), &session.messages);
                }
            }
            _ => {}
        }
    }

    /// The chat-context shortcuts, one arm per action.
    ///
    /// Split out of `handle_key_event` so the chord path and the plain key
    /// path reach the same table: a chord that completes resolves to an
    /// [`Action`] and is dispatched here exactly as the single key is.
    ///
    /// Every arm carries its own guard rather than sharing one, because the
    /// reasons differ — a dialog owns the keyboard for the pickers, but
    /// stashing a line is useful *while* one is open.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn handle_chat_shortcut(
        &mut self,
        shortcut: codape_ui::keybindings::Action,
        ui_state: &mut codape_ui::state::UiState,
        live: &mut InteractiveLive,
        thinking: &mut bool,
        query_done_rx: &mut Option<
            tokio::sync::oneshot::Receiver<(QueryEngine, Result<TerminalReason, String>)>,
        >,
        elicit_rx: &mut Option<tokio::sync::mpsc::Receiver<codape_tools::ElicitRequest>>,
        tui_elicit_rx: &mut Option<tokio::sync::mpsc::Receiver<TuiElicitationRequest>>,
        queued_prompts: &mut std::collections::VecDeque<String>,
    ) -> Option<TuiKeyFlow> {
        use codape_ui::keybindings::Action as Shortcut;
        use codape_ui::message_list::MessageRole;
        use codape_ui::overlay::Overlay;
        match shortcut {
            Shortcut::ModelPicker
                if !ui_state.overlays.is_active()
                    && live.pending_confirmation.is_none()
                    && self.host.mcp.pending_form.is_none() =>
            {
                self.open_model_picker(ui_state);
                Some(TuiKeyFlow::Handled)
            }
            Shortcut::EffortSlider
                if !ui_state.overlays.is_active()
                    && live.pending_confirmation.is_none()
                    && self.host.mcp.pending_form.is_none() =>
            {
                self.open_effort_slider(ui_state);
                Some(TuiKeyFlow::Handled)
            }
            // The microphone. Guarded like the image keys: it starts a
            // process and writes to the line, so a modal that owns the
            // keyboard must not be interrupted by it.
            Shortcut::VoiceInput
                if !ui_state.overlays.is_active()
                    && live.pending_confirmation.is_none()
                    && self.host.mcp.pending_form.is_none()
                    && self.host.mcp.pending_elicitation.is_none() =>
            {
                self.start_voice_transcription(ui_state);
                Some(TuiKeyFlow::Handled)
            }
            // Writing the prompt with room. The handover itself happens in
            // the loop, which owns the terminal; this only reports that it
            // was asked for. Guarded like the other keys that take the
            // screen away: a dialog owns the keyboard, and an editor
            // started under one would be drawn over and lose the
            // keystrokes typed into it.
            Shortcut::ExternalEditor
                if !ui_state.overlays.is_active()
                    && live.pending_confirmation.is_none()
                    && self.host.mcp.pending_form.is_none()
                    && self.host.mcp.pending_elicitation.is_none() =>
            {
                Some(TuiKeyFlow::ExternalEditor)
            }
            // Put the line aside, or take back the one that was put aside.
            // No overlay guard: this is the one shortcut that is useful
            // *while* something is open, and it touches only the line the
            // session owns. The overlay's own keys are matched before this
            // table is consulted, so a dialog still gets its characters.
            Shortcut::StashInput => {
                stash_or_restore_input(ui_state);
                Some(TuiKeyFlow::Handled)
            }
            // Stop the turn and send what is on the line. Only meaningful
            // while a turn is actually running: with nothing in flight the
            // line is still there for Enter, and stopping an idle session
            // would append an interruption marker to an answer nobody was
            // writing.
            //
            // Interrupting and then submitting in that order is what makes
            // this "send now" rather than "send later". The interrupt hands
            // the engine back to the receiver, so the submit finds no
            // engine and queues — and the idle boundary starts the queued
            // prompt the moment the abandoned turn's result arrives. That
            // is a fraction of a second, not another turn's wait.
            Shortcut::SendNow
                if *thinking
                    && !ui_state.input.text.is_empty()
                    && !ui_state.overlays.is_active() =>
            {
                let text = ui_state.input.take();
                self.stop_running_query(
                    ui_state,
                    thinking,
                    &mut live.phase,
                    query_done_rx,
                    elicit_rx,
                    tui_elicit_rx,
                    " (superseded)",
                );
                live.pending_confirmation = None;
                if let Some(text) = text {
                    self.process_tui_input(
                        &text,
                        ui_state,
                        thinking,
                        &mut live.phase,
                        query_done_rx,
                        elicit_rx,
                        tui_elicit_rx,
                        queued_prompts,
                    );
                    // A command `/upgrade`-like was still a command here:
                    // this path submits the same way Enter does, so it drains
                    // what the synchronous dispatch queued. The Vim submit
                    // arm below does the same for the same reason.
                    self.host.drain_pending_setup_hook().await;
                    self.spawn_deferred_work();
                }
                Some(TuiKeyFlow::Handled)
            }
            // The settings menu. A list like the others, opened from a
            // table built here because it reads the theme install and the
            // settings file.
            Shortcut::SettingsMenu
                if !ui_state.overlays.is_active()
                    && live.pending_confirmation.is_none()
                    && self.host.mcp.pending_form.is_none()
                    && self.host.mcp.pending_elicitation.is_none() =>
            {
                let picker = self.settings_choices();
                if ui_state.overlays.has_modal() {
                    // Left alone rather than stacked; `open_list`'s rule,
                    // stated here because this one opens a `Settings`
                    // rather than a `List`.
                    return Some(TuiKeyFlow::Handled);
                }
                ui_state.overlays.pop_palette();
                ui_state
                    .overlays
                    .push(codape_ui::overlay::Overlay::Settings(picker));
                Some(TuiKeyFlow::Handled)
            }
            // The five list openers. They share one guard because they
            // share one reason for it: each reads the session (the roster,
            // the messages, the themes) at the moment it opens, and a
            // second copy opened over the first would be built from the
            // same facts and cover them.
            Shortcut::AgentsView
            | Shortcut::Help
            | Shortcut::Rewind
            | Shortcut::ThemePicker
            | Shortcut::PluginBrowser
            | Shortcut::SessionPicker
            | Shortcut::AttachmentBrowser
            | Shortcut::JobsPanel
                if !ui_state.overlays.is_active()
                    && live.pending_confirmation.is_none()
                    && self.host.mcp.pending_form.is_none()
                    && self.host.mcp.pending_elicitation.is_none() =>
            {
                match shortcut {
                    Shortcut::AgentsView => {
                        let picker = self.agent_roster().await;
                        Self::open_list(ui_state, picker);
                    }
                    Shortcut::Rewind => {
                        let picker = self.rewind_points();
                        Self::open_list(ui_state, picker);
                    }
                    Shortcut::ThemePicker => {
                        let picker = self.theme_choices(ui_state);
                        Self::open_list(ui_state, picker);
                    }
                    Shortcut::PluginBrowser => {
                        let picker = self.plugin_choices();
                        Self::open_list(ui_state, picker);
                    }
                    Shortcut::SessionPicker => {
                        let picker = self.session_choices();
                        Self::open_list(ui_state, picker);
                    }
                    Shortcut::AttachmentBrowser => {
                        let picker = self.attachment_choices();
                        Self::open_list(ui_state, picker);
                    }
                    Shortcut::JobsPanel => {
                        let picker = self.job_choices();
                        Self::open_list(ui_state, picker);
                    }
                    // The help page is not a picker: nothing is chosen, so
                    // it is the ordinary detail overlay and any key closes
                    // it.
                    _ => {
                        let sources: Vec<String> = self
                            .ui
                            .keybinding_sources
                            .iter()
                            .map(|path| path.display().to_string())
                            .collect();
                        let body = codape_ui::help::render(&self.ui.keybindings, &sources);
                        ui_state.overlays.push(Overlay::Detail {
                            title: "Help".to_string(),
                            body,
                            scroll: 0,
                        });
                    }
                }
                Some(TuiKeyFlow::Handled)
            }
            Shortcut::CyclePermissionMode => {
                ui_state.permission_bar.cycle_mode();
                if let Some(ref mut engine) = self.host.session.engine {
                    let checker = engine.permission_checker();
                    if let Ok(mut c) = checker.lock() {
                        c.set_mode(ui_state.permission_bar.mode);
                    }
                }
                Some(TuiKeyFlow::Handled)
            }
            Shortcut::ToggleToolOutput => {
                let fold = ui_state.messages.messages.iter().any(|message| {
                    matches!(
                        message.role,
                        MessageRole::ToolCall | MessageRole::ToolResult
                    ) && !message.folded
                });
                for message in &mut ui_state.messages.messages {
                    if matches!(
                        message.role,
                        MessageRole::ToolCall | MessageRole::ToolResult
                    ) {
                        message.folded = fold;
                    }
                }
                ui_state.notifications.info(if fold {
                    "Tool output folded (Ctrl+O to expand)"
                } else {
                    "Tool output expanded"
                });
                Some(TuiKeyFlow::Handled)
            }
            Shortcut::ToggleThinking => {
                // Separate from tool output: reasoning is not a tool result,
                // and someone reading the answer usually wants one folded
                // while the other is open.
                let fold = ui_state
                    .messages
                    .messages
                    .iter()
                    .any(|message| message.role == MessageRole::Thinking && !message.folded);
                for message in &mut ui_state.messages.messages {
                    if message.role == MessageRole::Thinking {
                        message.folded = fold;
                    }
                }
                ui_state.notifications.info(if fold {
                    "Thinking folded (Ctrl+E to expand)"
                } else {
                    "Thinking expanded"
                });
                Some(TuiKeyFlow::Handled)
            }
            Shortcut::ToggleSplitPane => {
                use codape_ui::state::LayoutMode;
                ui_state.layout_mode = match ui_state.layout_mode {
                    LayoutMode::SinglePane => LayoutMode::HorizontalSplit { left_percent: 50 },
                    LayoutMode::HorizontalSplit { .. } => LayoutMode::SinglePane,
                };
                Some(TuiKeyFlow::Handled)
            }
            Shortcut::DiffPreviousFile | Shortcut::DiffNextFile => {
                jump_diff_file(ui_state, matches!(shortcut, Shortcut::DiffNextFile));
                Some(TuiKeyFlow::Handled)
            }
            // The pane's tabs. Guarded on an open overlay for the usual
            // reason — the keys belong to whatever has the keyboard — but
            // not on the pane being open: switching does nothing with a
            // single view, and a guard that had to ask would only restate
            // what the switch already knows.
            Shortcut::PanePreviousTab | Shortcut::PaneNextTab if !ui_state.overlays.is_active() => {
                ui_state.pane_cycle(matches!(shortcut, Shortcut::PaneNextTab));
                Some(TuiKeyFlow::Handled)
            }
            Shortcut::TranscriptFullscreen
                if !ui_state.overlays.is_active() && live.pending_confirmation.is_none() =>
            {
                toggle_transcript_fullscreen(ui_state, &self.ui.keybindings);
                Some(TuiKeyFlow::Handled)
            }
            // The todo panel's switch. Guarded on a dialog for the usual
            // reason, and offered even when the list is empty: hiding a panel
            // that has nothing in it is not a thing to tell someone about, and
            // a key that answers "there is nothing there" would be the same
            // refusal every time the model has not written a list yet.
            Shortcut::ToggleTodos
                if !ui_state.overlays.is_active()
                    && live.pending_confirmation.is_none()
                    && self.host.mcp.pending_form.is_none()
                    && self.host.mcp.pending_elicitation.is_none() =>
            {
                ui_state.todos_visible = !ui_state.todos_visible;
                Some(TuiKeyFlow::Handled)
            }
            // The keyboard counterpart of a mouse drag: the caller reads
            // the frame and writes the clipboard, because neither is
            // reachable from here.
            Shortcut::CopyTranscript
                if !ui_state.overlays.is_active() && live.pending_confirmation.is_none() =>
            {
                Some(TuiKeyFlow::CopyTranscript)
            }
            // The keyboard's half of the mouse drag. Guarded like the copy it
            // leads to: a dialog owns the keyboard, and the transcript behind
            // it is not what the person is reading.
            Shortcut::SelectionExtendUp
            | Shortcut::SelectionExtendDown
            | Shortcut::SelectionExtendAll
            | Shortcut::SelectionLast
                if !ui_state.overlays.is_active()
                    && live.pending_confirmation.is_none()
                    && self.host.mcp.pending_form.is_none()
                    && self.host.mcp.pending_elicitation.is_none() =>
            {
                extend_transcript_selection(ui_state, shortcut);
                Some(TuiKeyFlow::Handled)
            }
            Shortcut::ImagePaste
                if !ui_state.overlays.is_active()
                    && live.pending_confirmation.is_none()
                    && self.host.mcp.pending_form.is_none()
                    && self.host.mcp.pending_elicitation.is_none() =>
            {
                match crate::image_input::read_clipboard_image() {
                    Ok(image) => {
                        let media_type = image.media_type.clone();
                        self.host.session.effects.pending_images.push(image);
                        ui_state
                            .notifications
                            .success(format!("Image attached on the next prompt ({media_type})"));
                    }
                    Err(error) => {
                        ui_state
                            .notifications
                            .warn(format!("No image attached: {error}"));
                    }
                }
                Some(TuiKeyFlow::Handled)
            }
            _ => None,
        }
    }

    /// Run a mod UI button's activation handler and append the result.
    ///
    /// Keyboard activation and mouse clicks share this path, so both render the
    /// mod's next UI snapshot (or the failure) the same way.
    pub(super) async fn activate_mod_ui_button(
        &self,
        ui_state: &mut codape_ui::state::UiState,
        focus: &mut ModUiFocus,
        id: String,
    ) {
        let outcome = match self.mod_ui.ui_handle.clone() {
            Some(handle) => match tokio::task::spawn_blocking(move || handle.activate(&id)).await {
                Ok(result) => result,
                Err(error) => Err(format!("the activation task failed: {error}")),
            },
            None => Err("mod UI activation is unavailable in this session".to_string()),
        };
        match outcome {
            Ok(activation) => {
                // A button press is also a chance for the mod to change its
                // panel: both halves came back from the same call, so both are
                // applied before the transcript is redrawn.
                if !activation.panel_updates.is_empty() {
                    ui_state.panels.apply(&activation.panel_updates);
                }
                let elements = activation.elements;
                let rendered = codape_ui::mod_elements::render_mod_ui_text(
                    &elements,
                    codape_ui::mod_elements::MOD_UI_DEFAULT_WIDTH,
                );
                let content = if rendered.is_empty() {
                    "Mod UI action completed with no elements.".to_string()
                } else {
                    rendered
                };
                ui_state.messages.push(codape_ui::message_list::Message {
                    role: codape_ui::message_list::MessageRole::System,
                    content: content.into(),
                    tool_name: None,
                    streaming: false,
                    folded: false,
                    image: None,
                });
                let index = ui_state.messages.messages.len().saturating_sub(1);
                focus.reset(&elements, index);
            }
            Err(error) => {
                ui_state.messages.push(codape_ui::message_list::Message {
                    role: codape_ui::message_list::MessageRole::System,
                    content: format!("Mod UI action failed: {error}").into(),
                    tool_name: None,
                    streaming: false,
                    folded: false,
                    image: None,
                });
            }
        }
        self.persist_interactive_snapshot(ui_state);
    }

    /// Redraw the transcript block that owns the focused mod UI button.
    ///
    /// The transcript stores rendered text, so focus is applied by rendering
    /// the snapshot again rather than by mutating a live widget.
    pub(super) fn redraw_mod_ui_focus(
        &self,
        ui_state: &mut codape_ui::state::UiState,
        focus: &mut ModUiFocus,
    ) {
        let Some(index) = focus.message_index else {
            return;
        };
        let Some(message) = ui_state.messages.messages.get_mut(index) else {
            focus.message_index = None;
            focus.focused = None;
            focus.rendered = None;
            return;
        };
        // The transcript index is only meaningful while the message still
        // holds the block this focus belongs to. A `/clear`, a resume or a
        // rewind can replace it; in that case forget the block rather than
        // rewrite an unrelated message.
        if focus.rendered.as_deref() != Some(message.content.as_str()) {
            focus.message_index = None;
            focus.focused = None;
            focus.rendered = None;
            return;
        }
        let rendered = codape_ui::mod_elements::render_mod_ui_text_with_focus(
            &focus.elements,
            codape_ui::mod_elements::MOD_UI_DEFAULT_WIDTH,
            focus.focused_id(),
        );
        message.content = rendered.clone().into();
        focus.rendered = Some(rendered);
        self.persist_interactive_snapshot(ui_state);
    }
}
