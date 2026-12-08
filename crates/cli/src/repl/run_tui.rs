//! `run_tui`, the interactive loop itself: one `select!` over the person's
//! keyboard, the engine's event stream, the voice and team channels, and the
//! background tasks — with the draw call that renders the result of each.
//! Everything the loop consults lives in its own module (the key map in
//! `tui.rs`, the engine-event rules in `session_state.rs`); this file is the
//! loop that ties them together. Split out of the REPL monolith (6.5).

use std::sync::Arc;

use crate::session_resume;
use anyhow::Result;
use codape_core::confirmation_bus::ConfirmationRequest;
use codape_core::engine::{QueryEngine, TerminalReason};
use codape_core::orchestrator::BackgroundFeatureKind;
use codape_core::types::ToolCall;
use codape_session::mcp_elicitation::TuiElicitationRequest;

use super::headless::{MAX_AUTO_MOD_TURNS, ModDrainAction, plan_mod_drain};
use super::ui_actions::{
    InteractiveLive, NotificationSupport, TuiKeyFlow, clear_permission_overlay, complete_plan,
    copy_transcript_to_clipboard, finish_streamed_rows, permission_activity_label,
    permission_request_args, push_activity_row, set_plan_step, show_detail_overlay,
    sync_permission_overlay,
};
use codape_session::session_lifecycle::{TuiActiveGuard, field_type_label};

impl super::ReplLoop {
    /// Run the interactive REPL with full ratatui TUI.
    //
    // Still under 1,000 lines and over the 400-line limit: the engine and key
    // arms are out (see `apply_engine_event` and `handle_key_event`), the
    // draw path is not. Exempted so the rest of the workspace can be held to
    // the limit while this one is split, rather than keeping the lint off
    // everywhere.
    #[allow(clippy::too_many_lines)]
    pub async fn run_tui(&mut self) -> Result<()> {
        use codape_ui::message_list::{Message, MessageRole};
        use codape_ui::state::{TextSelection, UiState};
        use codape_ui::terminal::TerminalUi;
        use codape_ui::vim::VimState;
        use crossterm::event::{Event, MouseButton, MouseEventKind};
        use crossterm::terminal::{disable_raw_mode, enable_raw_mode};
        use std::fmt::Write as _;
        use std::time::Duration;

        // A configuration failure that happened during `apply_cli_config`
        // (`--betas` typo, `--from-pr` fetch, `--worktree`) must stop the
        // interactive path too, not only the headless one.
        if let Some(error) = self.host.setup_error.as_deref() {
            return Err(anyhow::anyhow!("{error}"));
        }

        // Register the signal streams before taking over the terminal, and
        // mark the TUI active so the process-wide SIGTERM handler steps aside
        // and lets this loop restore the terminal.
        #[cfg(unix)]
        let mut terminate =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
        #[cfg(unix)]
        let mut hangup = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup())?;
        let _tui_active = TuiActiveGuard::enter();

        // Static `watch` configuration is known before the first turn; add it
        // now so a FileChanged hook observes it from the start.
        #[cfg(feature = "hot-reload")]
        self.sync_hook_watch_paths();

        // Artifacts are published to a local origin, so the server has to be
        // up before the model can publish anything. It is started here rather
        // than where the registry is built because starting a server needs a
        // runtime; the tools are registered onto the live registry instead.
        self.start_artifact_serving().await;

        enable_raw_mode()?;
        let mut terminal_ui = TerminalUi::new()?;
        terminal_ui.enter()?;

        let mut ui_state = UiState::new();
        // Whether an attached picture can be drawn is a property of the
        // terminal, decided once here: a pipe, a file, or Terminal.app keeps
        // the `[image: …]` caption.
        ui_state.image_protocol = codape_ui::transcript_image::ImageProtocol::from_env();
        // Up/Down recall from the input buffer's own history; seed it with the
        // prompts this session already knows about (resume, queued prompts),
        // so recall works before the first new prompt is submitted.
        ui_state.input.history.clone_from(&self.history);
        self.apply_startup_theme(&mut ui_state);
        // Plugin monitors are persistent watch scripts: arm them with the
        // session and let the supervisor stop them when the loop ends.
        if let Some(monitors) = self.host.plugins.monitors.clone() {
            match codape_session::plugin_monitors::PluginMonitorSupervisor::start(
                &monitors,
                std::path::Path::new(&self.host.cwd),
            ) {
                Ok(supervisor) => {
                    tracing::info!(count = supervisor.running(), "plugin monitors armed");
                    self.host.plugins.supervisor = Some(supervisor);
                }
                Err(error) => tracing::warn!(%error, "plugin monitors were not started"),
            }
        }
        let mut confirmation_rx = if let Some(bus) = self.host.permissions.confirmation_bus.clone()
        {
            if let Some(engine) = self.host.session.engine.as_mut() {
                engine.set_confirmation_bus(bus.clone());
            }
            if let Some(manager) = self.host.agents.manager.as_ref() {
                manager.lock().await.set_confirmation_bus(bus.clone());
            }
            let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<ConfirmationRequest>();
            tokio::spawn(async move {
                while let Some(request) = bus.next_request().await {
                    if tx.send(request).is_err() {
                        break;
                    }
                }
            });
            Some(rx)
        } else {
            None
        };

        // A fresh session leaves the transcript empty; the TUI then paints its
        // welcome page (wordmark, title, provider, model, directory) instead
        // of a banner message that would scroll away with the first turn.
        if let Some(ref engine) = self.host.session.engine
            && !engine.session().messages.is_empty()
        {
            let snapshot = session_resume::load_snapshot(
                &self.host.cwd,
                &engine.session().session_id.to_string(),
            );
            Self::restore_session_into_ui(
                &mut ui_state,
                &engine.session().messages,
                snapshot.as_ref(),
            );
            if self.host.options.resume_session.is_some() {
                let mut note = format!(
                    "Resumed session: {}\nLoaded {} messages from transcript.",
                    engine.session().session_id,
                    engine.session().messages.len()
                );
                if let Some(summary) = snapshot.and_then(|state| state.unfinished_context()) {
                    note.push_str("\n\n");
                    note.push_str(&summary);
                }
                ui_state.messages.push(Message {
                    role: MessageRole::System,
                    content: note.into(),
                    tool_name: None,
                    streaming: false,
                    folded: false,
                    image: None,
                });
            }
        }

        // Adopt what the last session left behind.
        //
        // A background task runs in this process, so a record that still claims
        // to be running belongs to a process that is gone: this session cannot
        // re-attach to it and says so, in the conversation, rather than leaving
        // a task that looks live and never finishes. A cleanly-exited session
        // is not aged out, and a record written by another session is left
        // alone.
        self.adopt_background_jobs(&mut ui_state);

        // Crossterm event channel — read in a blocking thread
        //
        // The pause flag exists for the one feature that takes the terminal
        // away: while `$EDITOR` owns the tty, this thread would keep polling it
        // and swallow the editor's keystrokes into a queue nobody reads until
        // the editor exits — by which point they mean something else. Parked
        // for the handover, resumed after it.
        let editor_pause = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (ct_tx, mut ct_rx) = tokio::sync::mpsc::unbounded_channel::<crossterm::event::Event>();
        let pause_for_editor = Arc::clone(&editor_pause);
        std::thread::spawn(move || {
            loop {
                if pause_for_editor.load(std::sync::atomic::Ordering::Relaxed) {
                    std::thread::sleep(Duration::from_millis(50));
                    continue;
                }
                // A transient terminal error (a resize or a signal delivered
                // between `poll` and `read`) must not end keyboard input for
                // the rest of the session. Only a closed receiver ends the
                // thread; errors back off and retry.
                match crossterm::event::poll(Duration::from_millis(50)) {
                    Ok(true) => match crossterm::event::read() {
                        Ok(event) => {
                            if ct_tx.send(event).is_err() {
                                break;
                            }
                        }
                        Err(error) => {
                            tracing::debug!(
                                %error,
                                "could not read a terminal event; retrying"
                            );
                            std::thread::sleep(Duration::from_millis(50));
                        }
                    },
                    Ok(false) => {}
                    Err(error) => {
                        tracing::debug!(%error, "could not poll terminal events; retrying");
                        std::thread::sleep(Duration::from_millis(50));
                    }
                }
            }
        });

        let mut event_rx = self.host.session.event_rx.take();
        // Take the file-change receiver out of `self` before the loop: the
        // other `select!` branches borrow `self` mutably, so polling a
        // receiver through `self` for the whole loop would fight them. The
        // watcher itself stays in `self` so `notify` keeps running and its
        // path set can grow after `SessionStart`.
        #[cfg(feature = "hot-reload")]
        let mut config_changed_rx = self.config_changed_rx.take();
        // Without the feature there is no watcher; keep the `select!` branch
        // below compiled and permanently disabled rather than duplicating it.
        #[cfg(not(feature = "hot-reload"))]
        let mut config_changed_rx: Option<mpsc::UnboundedReceiver<FileChangeBatch>> = None;
        let mut vim = VimState::new_insert();
        let mut thinking = false;
        let mut query_done_rx: Option<
            tokio::sync::oneshot::Receiver<(QueryEngine, Result<TerminalReason, String>)>,
        > = None;
        let mut elicit_rx: Option<tokio::sync::mpsc::Receiver<codape_tools::ElicitRequest>> = None;
        let mut tui_elicit_rx: Option<tokio::sync::mpsc::Receiver<TuiElicitationRequest>> = None;
        // Questions from MCP servers are session-level: they arrive while a
        // tool is running but are not tied to the engine's per-turn channel.
        // The sender lives in the session handler the manager already has.
        let (mcp_elicit_tx, mut mcp_elicit_rx) =
            tokio::sync::mpsc::channel::<TuiElicitationRequest>(4);
        let mcp_elicitation_active = self.host.mcp.elicitation.is_some();
        if let Some(ref handler) = self.host.mcp.elicitation {
            handler.set_tui_sender(mcp_elicit_tx);
        }
        let mut queued_prompts = std::collections::VecDeque::<String>::new();
        // Mod submissions taken from the runtime queue but not yet submitted.
        // They live here across iterations so a queue accumulated during one
        // turn is drained one auto-turn at a time rather than all at once.
        let mut mod_pending = std::collections::VecDeque::<String>::new();
        // The loop's own mutable state, grouped so the per-event handlers can
        // take one borrow of it instead of six separate `&mut` arguments.
        let mut live = InteractiveLive::new();
        // `!` command output arrives here from the task that ran it. Taken out
        // of `self` for the loop: polling it through `self` would fight the
        // other `select!` branches for the borrow.
        let mut shell_results_rx = self.shell_results.rx.take();
        let mut voice_rx = self.voice_runs.rx.take();

        // A signalled TUI must not leave the terminal in the alternate screen
        // with raw mode on. Exit through the same cleanup path as Ctrl+D and
        // report the conventional 128+signal status. Windows has no SIGHUP,
        // and its Ctrl+C never reaches here as a signal.
        #[cfg(unix)]
        let signal_wait = async {
            tokio::select! {
                _ = terminate.recv() => 143_i32,
                _ = hangup.recv() => 129_i32,
            }
        };
        #[cfg(not(unix))]
        let signal_wait = std::future::pending::<i32>();
        tokio::pin!(signal_wait);
        let mut signal_exit: Option<i32> = None;

        // Terminal notifications are a property of the environment, computed
        // once. Unsupported terminals simply get no sequence.
        let notify = NotificationSupport {
            osc9: codape_ui::terminal_notification::env_supports_osc9_notification(),
            progress: codape_ui::terminal_notification::env_supports_terminal_progress(),
            inside_tmux: codape_ui::terminal_notification::env_is_inside_tmux(),
        };
        let mut progress_active = false;

        let result = loop {
            if !self.host.running {
                break Ok(());
            }

            // Report thinking as indeterminate progress and clear it when the
            // turn ends, on terminals where OSC 9;4 is safe.
            if thinking != progress_active {
                progress_active = thinking;
                if notify.progress {
                    let sequence = if thinking {
                        codape_ui::terminal_notification::progress_sequence(
                            None,
                            notify.inside_tmux,
                        )
                    } else {
                        codape_ui::terminal_notification::clear_progress_sequence(
                            notify.inside_tmux,
                        )
                    };
                    let _ = codape_ui::terminal_notification::write_sequences(&[sequence]);
                }
            }

            // The timeout circuit breaker is sticky. Tell the person once,
            // without printing on every loop iteration, when it has tripped.
            if !self.mod_ui.disabled_reported {
                let reason = self
                    .mod_ui
                    .ui_handle
                    .as_ref()
                    .and_then(codape_mods::ModUiHandle::disabled_reason);
                if let Some(reason) = reason {
                    self.mod_ui.disabled_reported = true;
                    tracing::warn!("{reason}");
                    ui_state.messages.push(Message {
                        role: MessageRole::System,
                        content: reason.into(),
                        tool_name: None,
                        streaming: false,
                        folded: false,
                        image: None,
                    });
                    self.persist_interactive_snapshot(&ui_state);
                }
            }

            // ── The idle boundary ───────────────────────────────────────────
            // Nothing is running here: the turn's task has handed the engine
            // back, and no overlay or confirmation owns the input. This is the
            // only place mod submissions become turns. Scheduling them from
            // the hook itself would re-enter the engine mid-turn.
            //
            // A person's queued prompt wins over a mod's and resets the loop
            // guard. Otherwise the mod queue is drained under
            // `plan_mod_drain`: at most three consecutive auto-turns, eight
            // messages per person-initiated turn, and a system notice for
            // anything the guard drops.
            //
            // A prompt typed just before a failed turn was recorded is queued
            // before the completion handler opens its "Failure Details"
            // dialog. Informational overlays do not own the keyboard (the key
            // path dismisses them on the next key), so dismiss one here rather
            // than stranding the prompt behind it until another key arrives.
            if !queued_prompts.is_empty()
                && matches!(
                    ui_state.overlays.top(),
                    Some(
                        codape_ui::overlay::Overlay::Detail { .. }
                            | codape_ui::overlay::Overlay::Notification { .. }
                    )
                )
            {
                ui_state.overlays.clear();
            }
            if !thinking
                && query_done_rx.is_none()
                && live.pending_confirmation.is_none()
                && self.host.mcp.pending_elicitation.is_none()
                && self.host.session.engine.is_some()
                && !ui_state.overlays.is_active()
            {
                if let Some(person_prompt) = queued_prompts.pop_front() {
                    // The person's message was added when they typed it; do
                    // not add a second copy here. Their prompt resets the
                    // loop guard.
                    self.host.mods.auto_turns = 0;
                    self.host.mods.prompts_this_turn = 0;
                    self.start_tui_query(
                        person_prompt,
                        &mut ui_state,
                        &mut thinking,
                        &mut live.phase,
                        &mut query_done_rx,
                        &mut elicit_rx,
                        &mut tui_elicit_rx,
                    );
                    continue;
                }

                mod_pending.extend(self.host.mods.submit_queue.take());
                if !mod_pending.is_empty() {
                    let actions = plan_mod_drain(
                        &mut mod_pending,
                        self.host.mods.auto_turns,
                        self.host.mods.prompts_this_turn,
                    );
                    let mut submissions = Vec::new();
                    for action in actions {
                        match action {
                            ModDrainAction::Submit(text) => submissions.push(text),
                            ModDrainAction::Notice(text) => {
                                ui_state.messages.push(Message {
                                    role: MessageRole::System,
                                    content: text.into(),
                                    tool_name: None,
                                    streaming: false,
                                    folded: false,
                                    image: None,
                                });
                            }
                        }
                    }
                    // The plan may allow more than one turn; hold the extras
                    // until this one finishes so the transcript stays ordered.
                    if !submissions.is_empty() {
                        let next = submissions.remove(0);
                        for extra in submissions.into_iter().rev() {
                            mod_pending.push_front(extra);
                        }
                        self.host.mods.auto_turns += 1;
                        self.host.mods.prompts_this_turn += 1;
                        ui_state.messages.push(Message {
                            role: MessageRole::System,
                            content: format!(
                                "[mod] Auto-submitted turn {}/{} from a queued message",
                                self.host.mods.auto_turns, MAX_AUTO_MOD_TURNS
                            )
                            .into(),
                            tool_name: None,
                            streaming: false,
                            folded: false,
                            image: None,
                        });
                        // Mark the message itself too: on resume the prefix is
                        // the only thing distinguishing it from typed input.
                        ui_state.messages.push(Message {
                            role: MessageRole::User,
                            content: format!("[mod] {next}").into(),
                            tool_name: None,
                            streaming: false,
                            folded: false,
                            image: None,
                        });
                        self.start_tui_query(
                            next,
                            &mut ui_state,
                            &mut thinking,
                            &mut live.phase,
                            &mut query_done_rx,
                            &mut elicit_rx,
                            &mut tui_elicit_rx,
                        );
                        continue;
                    }
                }
            }

            // Sync statusline from REPL state
            self.sync_statusline(&mut ui_state.statusline);
            ui_state.statusline.thinking = thinking;
            // The footer's label is the phase, set below. The plan panel's own
            // `Step 2/5: ...` used to be copied in too; it was overwritten in
            // every frame where it was set, so it is gone from `Statusline`.
            if thinking {
                ui_state.statusline.spinner_frame =
                    ui_state.statusline.spinner_frame.wrapping_add(1);
                ui_state.statusline.thinking_label = live
                    .phase
                    .status_label()
                    .or_else(|| Some("Thinking...".into()));
                if ui_state.statusline.thinking_started.is_none() {
                    ui_state.statusline.thinking_started = Some(std::time::Instant::now());
                }
            } else {
                ui_state.statusline.thinking_label = None;
                ui_state.statusline.spinner_frame = 0;
                if ui_state.statusline.thinking_started.is_some() {
                    if let Some(start) = self.ui.query_start_time {
                        ui_state.statusline.last_duration = Some(start.elapsed());
                    }
                    ui_state.statusline.thinking_started = None;
                }
            }
            // Sync permission bar
            self.sync_permission_bar(&mut ui_state.permission_bar);

            // Poll for completed background tasks and route by kind
            for result in self.poll_background_results() {
                // The id is what ties a result to the task whose progress was
                // shown, and it is the only handle on a task that has already
                // been cleaned up by the time its result arrives.
                tracing::debug!(
                    task_id = %result.id,
                    kind = ?result.kind,
                    success = result.success,
                    "background task finished"
                );
                match result.kind {
                    BackgroundFeatureKind::PromptSuggestion => {
                        if result.success {
                            ui_state.input.suggestion = Some(result.content.trim().to_string());
                        }
                    }
                    BackgroundFeatureKind::SessionMemoryUpdate => {
                        Self::handle_memory_update_result(&result);
                        ui_state.messages.push(codape_ui::message_list::Message {
                            role: codape_ui::message_list::MessageRole::System,
                            content: if result.success {
                                "Session memory updated.".into()
                            } else {
                                format!("Session memory update failed: {}", result.content).into()
                            },
                            tool_name: None,
                            streaming: false,
                            folded: false,
                            image: None,
                        });
                    }
                    BackgroundFeatureKind::MemoryExtraction => {
                        Self::handle_memory_extraction_result(&result);
                        ui_state.messages.push(codape_ui::message_list::Message {
                            role: codape_ui::message_list::MessageRole::System,
                            content: if result.success {
                                "Long-term memories extracted.".into()
                            } else {
                                format!("Memory extraction failed: {}", result.content).into()
                            },
                            tool_name: None,
                            streaming: false,
                            folded: false,
                            image: None,
                        });
                    }
                    _ => {
                        let label = format!(
                            "[Background {:?}] {}",
                            result.kind,
                            if result.success { "Done" } else { "Failed" }
                        );
                        ui_state.messages.push(codape_ui::message_list::Message {
                            role: codape_ui::message_list::MessageRole::System,
                            content: format!("{label}\n{}", result.content).into(),
                            tool_name: None,
                            streaming: false,
                            folded: false,
                            image: None,
                        });
                    }
                }
            }

            // Draw frame. The block spec lets the transcript render the live
            // mod UI tree at the pane's width and record where each button
            // landed, so the mouse handler can hit-test the frame the user saw.
            let mod_ui_block = live.mod_ui_focus.spec();
            if let Err(e) = terminal_ui.draw_with_mod_ui(&mut ui_state, mod_ui_block.as_slice()) {
                tracing::warn!("TUI draw error: {e}");
            }

            // `biased` and the engine-event branch first. `select!` otherwise
            // polls its branches in random order, and `query_done` decides
            // "did the provider say anything?" from the transcript. A text
            // delta that lost that coin toss was still in the channel when the
            // answer was judged empty: the turn reported "provider returned no
            // visible response" and the text arrived immediately afterwards,
            // under the notice. Draining the channel before the verdict is the
            // point of the order, not a scheduling preference.
            tokio::select! {
                biased;
                code = &mut signal_wait => {
                    signal_exit = Some(code);
                    break Ok(());
                }
                Some(engine_event) = async {
                    event_rx.as_mut().unwrap().recv().await
                }, if event_rx.is_some() => {
                    self.apply_engine_event(engine_event, &mut live, &mut ui_state, notify);
                }
                Some(event) = ct_rx.recv() => {
                    match event {
                        Event::Key(key) => {
                            // Windows always reports key releases, and the disambiguated
                            // protocol can too; acting on them types every character twice.
                            let Some(key) = codape_ui::input::key_press(key) else {
                                continue;
                            };
                            let flow = self
                                .handle_key_event(
                                    key,
                                    &mut ui_state,
                                    &mut live,
                                    &mut vim,
                                    &mut thinking,
                                    &mut query_done_rx,
                                    &mut elicit_rx,
                                    &mut tui_elicit_rx,
                                    &mut queued_prompts,
                                )
                                .await;
                            if flow == TuiKeyFlow::Quit {
                                break Ok(());
                            }
                            if flow == TuiKeyFlow::ExternalEditor {
                                self.run_external_editor(
                                    &mut terminal_ui,
                                    &mut ui_state,
                                    &editor_pause,
                                );
                            }
                            if flow == TuiKeyFlow::CopyTranscript {
                                copy_transcript_to_clipboard(&terminal_ui, &mut ui_state);
                            }
                        }
                        Event::Mouse(mouse) => {
                            // Wheel scrolling keeps working everywhere. A left
                            // click reaches the transcript only while no modal
                            // or confirmation owns the screen.
                            match mouse.kind {
                                MouseEventKind::ScrollUp => ui_state.messages.scroll_up(3),
                                MouseEventKind::ScrollDown => {
                                    ui_state.messages.scroll_down_by(3);
                                }
                                MouseEventKind::Down(MouseButton::Left)
                                    if !ui_state.overlays.is_active()
                                        && live.pending_confirmation.is_none()
                                        && self.host.mcp.pending_form.is_none() =>
                                {
                                    let target = terminal_ui
                                        .mod_ui_hit_regions()
                                        .iter()
                                        .rev()
                                        .find_map(|region| {
                                            codape_ui::mod_elements::button_at(
                                                region.rect,
                                                region.scroll_offset,
                                                mouse.column,
                                                mouse.row,
                                                &region.hits,
                                            )
                                            .map(str::to_string)
                                        });
                                    if let Some(id) = target {
                                        self.activate_mod_ui_button(
                                            &mut ui_state,
                                            &mut live.mod_ui_focus,
                                            id,
                                        )
                                        .await;
                                    } else {
                                        // Pressing anywhere else starts a text
                                        // selection. Releasing copies it.
                                        ui_state.selection = Some(TextSelection::new(
                                            mouse.column,
                                            mouse.row,
                                        ));
                                    }
                                }
                                MouseEventKind::Drag(MouseButton::Left) => {
                                    if let Some(selection) = ui_state.selection.as_mut() {
                                        selection.drag_to(mouse.column, mouse.row);
                                    }
                                }
                                MouseEventKind::Up(MouseButton::Left) => {
                                    if let Some(selection) = ui_state.selection.take()
                                        && !selection.is_empty() {
                                            let text = terminal_ui
                                                .selected_text(&selection, ui_state.messages.area);
                                            if !text.is_empty() {
                                                match codape_ui::export::copy_to_clipboard(&text)
                                                {
                                                    Ok(()) => {
                                                        ui_state.notifications.success(format!(
                                                            "Copied {} characters",
                                                            text.chars().count()
                                                        ));
                                                    }
                                                    Err(error) => ui_state
                                                        .notifications
                                                        .err(format!("Copy failed: {error}")),
                                                }
                                            }
                                        }
                                }
                                _ => {}
                            }
                        }
                        _ => {}
                    }
                }

                () = tokio::time::sleep(Duration::from_millis(100)), if thinking => {
                    self.host.drain_agent_observable_events();
                }

                // A chord's first half with no second half arriving. The
                // prefix is dropped and the key replays as what it means
                // alone, so `ctrl+x` still opens the editor when
                // `ctrl+x ctrl+e` was also bound and nobody typed the rest.
                //
                // The deadline is `None` whenever no chord is held, and the
                // branch is disabled then, which is the ordinary case: this
                // arm costs nothing unless a prefix is waiting.
                () = async {
                    let deadline = live.chord_deadline.unwrap_or_else(std::time::Instant::now);
                    tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)).await;
                }, if live.chord_deadline.is_some() => {
                    if let Some(expired) = live.chord.expire() {
                        let flow = self
                            .handle_key_event(
                                expired,
                                &mut ui_state,
                                &mut live,
                                &mut vim,
                                &mut thinking,
                                &mut query_done_rx,
                                &mut elicit_rx,
                                &mut tui_elicit_rx,
                                &mut queued_prompts,
                            )
                            .await;
                        if flow == TuiKeyFlow::Quit {
                            break Ok(());
                        }
                        if flow == TuiKeyFlow::ExternalEditor {
                            self.run_external_editor(
                                &mut terminal_ui,
                                &mut ui_state,
                                &editor_pause,
                            );
                        }
                        if flow == TuiKeyFlow::CopyTranscript {
                            copy_transcript_to_clipboard(&terminal_ui, &mut ui_state);
                        }
                    }
                }

                Some(shell_result) = async {
                    shell_results_rx.as_mut().unwrap().recv().await
                }, if shell_results_rx.is_some() => {
                    self.apply_shell_result(shell_result, &mut ui_state);
                }

                Some(voice_result) = async {
                    voice_rx.as_mut().unwrap().recv().await
                }, if voice_rx.is_some() => {
                    Self::apply_voice_result(voice_result, &mut ui_state);
                }


                Some(request) = async {
                    confirmation_rx.as_mut().unwrap().recv().await
                }, if confirmation_rx.is_some() => {
                    let args = permission_request_args(&request.arguments);
                    let label =
                        permission_activity_label(&ToolCall::summarize_activity(&request.tool_name, &args));
                    live.phase.note_permission_request(&request.tool_name, &args);
                    set_plan_step(&mut ui_state, &label);
                    push_activity_row(&mut ui_state, &label);
                    ui_state.permission_bar.set_pending(label.clone());
                    sync_permission_overlay(
                        &mut ui_state,
                        &request.tool_name,
                        &request.arguments,
                        &request.reason,
                        request.allow_session,
                    );
                    ui_state.notifications.warn(&label);
                    live.pending_confirmation = Some(request);
                    self.persist_interactive_snapshot(&ui_state);
                }

                Some((engine, result)) = async {
                    query_done_rx.as_mut().unwrap().await.ok()
                }, if query_done_rx.is_some()
                    // Drain the turn's events before deciding its answer was
                    // empty: a tool-only turn has no assistant text, and its
                    // ToolCall rows may still be queued. Choosing this branch
                    // first reported a healthy tool turn as "no visible
                    // response".
                    && event_rx.as_ref().is_none_or(tokio::sync::mpsc::UnboundedReceiver::is_empty) => {
                    self.host.session.engine = Some(engine);
                    // The turn may have run `SessionStart` for the first time;
                    // its `watchPaths` are known now, so add them to the live
                    // watcher.
                    #[cfg(feature = "hot-reload")]
                    self.sync_hook_watch_paths();
                    self.host.running_query = None;
                    query_done_rx = None;
                    elicit_rx = None;
                    tui_elicit_rx = None;
                    self.host.mcp.pending_elicitation = None;
                    self.host.record_turn_telemetry(&result);
                    self.host.mcp.pending_form = None;
                    live.pending_confirmation = None;
                    thinking = false;
                    live.phase.reset();
                    complete_plan(&mut ui_state);
                    clear_permission_overlay(&mut ui_state);

                    finish_streamed_rows(&mut ui_state);

                    match result {
                        Ok(TerminalReason::ApiUnavailable { message }) => {
                            ui_state.messages.push(Message {
                                role: MessageRole::System,
                                content: format!(
                                    "The AI service is temporarily unavailable. Your conversation context is preserved. Please try again later.\n({message})"
                                ).into(),
                                tool_name: None,
                                streaming: false,
                                folded: false,
                                image: None,
                            });
                        }
                        // The answer is on screen but the stream died
                        // before the provider said it was finished. Say so
                        // next to it: the text above is what arrived, and
                        // silently treating it as the whole answer is the
                        // failure this arm exists to prevent.
                        Ok(TerminalReason::IncompleteAnswer { message }) => {
                            let notice = format!(
                                "The response ended early — the AI service's connection dropped before the answer finished, so the text above may be incomplete.\n({message})"
                            );
                            ui_state.notifications.warn("Response may be incomplete");
                            ui_state.messages.push(Message {
                                role: MessageRole::System,
                                content: notice.clone().into(),
                                tool_name: None,
                                streaming: false,
                                folded: false,
            image: None,
                            });
                            codape_ui::terminal_notification::emit(
                                "Codape",
                                "Response may be incomplete",
                                notify.osc9,
                                notify.inside_tmux,
                            );
                        }
                        Ok(_) => {
                            let turn_start = ui_state
                                .messages
                                .messages
                                .iter()
                                .rposition(|msg| msg.role == MessageRole::User)
                                .unwrap_or(0);
                            let turn_slice = &ui_state.messages.messages[turn_start..];
                            let assistant_empty = turn_slice
                                .iter()
                                .rev()
                                .find(|msg| msg.role == MessageRole::Assistant)
                                .is_some_and(|msg| msg.content.trim().is_empty());
                            let had_tool_activity = turn_slice.iter().any(|msg| {
                                matches!(
                                    msg.role,
                                    MessageRole::ToolCall | MessageRole::ToolResult
                                )
                            });
                            if assistant_empty && !had_tool_activity {
                                let message =
                                    "Query failed: provider returned no visible response.".to_string();
                                ui_state.notifications.err(&message);
                                ui_state.messages.push(Message {
                                    role: MessageRole::System,
                                    content: message.into(),
                                    tool_name: None,
                                    streaming: false,
                                    folded: false,
            image: None,
                                });
                            }
                            ui_state.notifications.success("Turn completed");
                            codape_ui::terminal_notification::emit(
                                "Codape",
                                "Turn completed",
                                notify.osc9,
                                notify.inside_tmux,
                            );
                            // Trigger background features after successful turn
                            let prompt_text = self.history.last().cloned().unwrap_or_default();
                            self.trigger_background_features(&prompt_text);
                        }
                        Err(e) => {
                            ui_state.notifications.err("Turn failed");
                            codape_ui::terminal_notification::emit(
                                "Codape",
                                &format!("Turn failed: {e}"),
                                notify.osc9,
                                notify.inside_tmux,
                            );
                            ui_state.messages.push(Message {
                                role: MessageRole::System,
                                content: format!("Query failed: {e}").into(),
                                tool_name: None,
                                streaming: false,
                            folded: false,
            image: None,
                            });
                            show_detail_overlay(
                                &mut ui_state,
                                "Failure Details",
                                format!("Query failed: {e}"),
                            );
                        }
                    }

                    self.persist_interactive_snapshot(&ui_state);
                    // The top of the loop picks up a person's queued prompt or
                    // a mod submission now that this turn is idle.
                }

                Some((job_id, prompt)) = async {
                    self.cron_rx.as_mut().unwrap().recv().await
                }, if self.cron_rx.is_some() => {
                    ui_state.messages.push(Message {
                        role: MessageRole::System,
                        content: format!("[Cron {job_id}] {prompt}").into(),
                        tool_name: None,
                        streaming: false,
                        folded: false,
            image: None,
                    });
                    if let Some(scheduler) =
                        self.host.agents.dispatcher.as_ref().and_then(|d| d.cron_scheduler())
                    {
                        scheduler.mark_fired(&job_id);
                    }
                }

                Some(request) = async {
                    elicit_rx.as_mut().unwrap().recv().await
                }, if elicit_rx.is_some() => {
                    for (i, q) in request.questions.iter().enumerate() {
                        let text = q.get("question").and_then(|v| v.as_str()).unwrap_or("?");
                        ui_state.messages.push(Message {
                            role: MessageRole::System,
                            content: format!("[Question {}] {}", i + 1, text).into(),
                            tool_name: None,
                            streaming: false,
                            folded: false,
            image: None,
                        });
                        if let Some(options) = q.get("options").and_then(|v| v.as_array()) {
                            for opt in options {
                                if let (Some(label), Some(desc)) = (
                                    opt.get("label").and_then(|v| v.as_str()),
                                    opt.get("description").and_then(|v| v.as_str()),
                                ) {
                                    ui_state.messages.push(Message {
                                        role: MessageRole::System,
                                        content: format!("  {label} — {desc}").into(),
                                        tool_name: None,
                                        streaming: false,
                                        folded: false,
            image: None,
                                    });
                                }
                            }
                        }
                    }
                    ui_state.messages.push(Message {
                        role: MessageRole::System,
                        content: "Type your answer and press Enter.".into(),
                        tool_name: None,
                        streaming: false,
                        folded: false,
            image: None,
                    });
                    self.host.mcp.pending_elicitation = Some(request.response_tx);
                }

                Some(request) = async {
                    tui_elicit_rx.as_mut().unwrap().recv().await
                }, if tui_elicit_rx.is_some() => {
                    thinking = false;
                    live.phase.reset();
                    finish_streamed_rows(&mut ui_state);
                    ui_state.notifications.info(&request.prompt);
                    self.host.mcp.pending_elicitation = Some(request.response_tx);
                }

                // A server is blocked inside its tool call until this is
                // answered, so the turn stays running; only the prompt and
                // the answer path change.
                Some(request) = mcp_elicit_rx.recv(), if mcp_elicitation_active => {
                    ui_state.messages.push(Message {
                        role: MessageRole::System,
                        content: format!("[MCP question] {}", request.prompt).into(),
                        tool_name: None,
                        streaming: false,
                        folded: false,
            image: None,
                    });

                    if let Some(form) = request.form {
                        // Show the whole form up front: every field, with
                        // required markers and defaults, so the person can see
                        // what the server is asking for before typing.
                        for field in &form.fields {
                            let marker = if field.required { "*" } else { " " };
                            let mut line = format!(
                                "  {marker} {} ({})",
                                field.label(),
                                field_type_label(field)
                            );
                            if let Some(default) = &field.default {
                                let _ = write!(line, " [default: {default}]");
                            }
                            if let Some(description) = &field.description {
                                let _ = write!(line, " — {description}");
                            }
                            ui_state.messages.push(Message {
                                role: MessageRole::System,
                                content: line.into(),
                                tool_name: None,
                                streaming: false,
                                folded: false,
            image: None,
                            });
                        }
                        ui_state.messages.push(Message {
                            role: MessageRole::System,
                            content:
                                "Up/Down or Tab moves between fields; Enter submits; Esc cancels."
                                    .into(),
                            tool_name: None,
                            streaming: false,
                            folded: false,
            image: None,
                        });
                        let state = codape_session::mcp_elicitation::McpFormState::new(form);
                        ui_state.notifications.info(state.focus_hint());
                        self.host.mcp.pending_form = Some(state);
                    } else {
                        self.host.mcp.pending_form = None;
                        ui_state
                            .notifications
                            .info("An MCP server is waiting for an answer");
                    }
                    self.host.mcp.pending_elicitation = Some(request.response_tx);
                }

                // A watched file changed. This main loop drains the shared
                // watcher; a headless run uses its own task for the duration
                // of the turn. Each event names the path and the kind.
                changed = async {
                    match config_changed_rx.as_mut() {
                        Some(rx) => rx.recv().await,
                        None => std::future::pending().await,
                    }
                }, if config_changed_rx.is_some() => {
                    match changed {
                        Some(batch) => self.fire_file_changed_hook(&batch).await,
                        // The watcher (and its sender) is gone. Drop the
                        // closed receiver so the branch stops polling; a
                        // ready `None` would otherwise spin the loop.
                        None => config_changed_rx = None,
                    }
                }

                else => break Ok(()),
            }
        };

        // Cleanup
        if let Some(ref handler) = self.host.mcp.elicitation {
            // The event loop is going away; later server questions must not
            // wait on a channel nobody is reading.
            handler.clear_tui_sender();
        }
        let _ = terminal_ui.exit();
        let _ = disable_raw_mode();

        // The session is over. A hook that records it runs here, after the
        // terminal is restored — and the engine latches, so a headless run's
        // own completion and an interrupt cannot make it run twice. A
        // terminating signal counts as an interruption: the person did not
        // close the session, something did.
        let end_reason = match (&result, signal_exit) {
            (Err(_), _) => "error",
            (_, Some(_)) => "interrupted",
            _ => "completed",
        };
        if let Some(engine) = self.host.session.engine.as_ref() {
            engine.fire_session_end_hook(end_reason).await;
        }
        self.host.session.event_rx = event_rx;
        self.stop_artifact_serving().await;
        // The dream watcher polls forever until told to stop; leaving it
        // running after the REPL exits kept a tokio task (and its 30 s LLM
        // loop) alive behind a dead session.
        if let Some(shutdown) = self.host.memory.dream_shutdown.take() {
            let _ = shutdown.send(());
        }

        if let Some(code) = signal_exit {
            std::process::exit(code);
        }
        result
    }
}
