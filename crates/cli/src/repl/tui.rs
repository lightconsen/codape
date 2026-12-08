//! The TUI's keyboard front door: `handle_key_event`, the one dispatch a
//! key press walks through — insert-mode keys, the Vim action arms, modal
//! keys, the command palette — and the `shortcut` wrapper that resolves the
//! user's keybindings first. Split out of the REPL monolith (6.5).

use anyhow::Result;
use codape_core::confirmation_bus::ConfirmationResponse;
use codape_core::engine::{QueryEngine, TerminalReason};
use codape_core::types::ModelId;
use codape_session::mcp_elicitation::TuiElicitationRequest;

use super::headless::{ModUiKeyAction, mod_ui_key_action};
use super::ui_actions::{
    InteractiveLive, TuiKeyFlow, clear_permission_overlay, replace_mention, scroll_a_page,
    selected_palette_command,
};

impl super::ReplLoop {
    /// The shortcut a key performs in a context, if any.
    ///
    /// A thin wrapper so the handler reads as a lookup rather than a chain of
    /// literal key comparisons; the table lives in
    /// [`codape_ui::keybindings`], which also owns the `keybindings.json`
    /// parsing and the defaults these replace.
    pub fn shortcut(
        &self,
        context: codape_ui::keybindings::Context,
        key: &crossterm::event::KeyEvent,
    ) -> Option<codape_ui::keybindings::Action> {
        self.ui.keybindings.resolve(context, key)
    }

    #[allow(clippy::too_many_lines, clippy::too_many_arguments)]
    pub async fn handle_key_event(
        &mut self,
        key: crossterm::event::KeyEvent,
        ui_state: &mut codape_ui::state::UiState,
        live: &mut InteractiveLive,
        vim: &mut codape_ui::vim::VimState,
        thinking: &mut bool,
        query_done_rx: &mut Option<
            tokio::sync::oneshot::Receiver<(QueryEngine, Result<TerminalReason, String>)>,
        >,
        elicit_rx: &mut Option<tokio::sync::mpsc::Receiver<codape_tools::ElicitRequest>>,
        tui_elicit_rx: &mut Option<tokio::sync::mpsc::Receiver<TuiElicitationRequest>>,
        queued_prompts: &mut std::collections::VecDeque<String>,
    ) -> TuiKeyFlow {
        use codape_ui::input::{InputAction, InputBuffer};
        use codape_ui::keybindings::{Action as Shortcut, ChordStep, Context as ShortcutContext};
        use codape_ui::overlay::Overlay;
        use codape_ui::state::ViewMode;
        use codape_ui::vim::{VimAction, VimMode};
        use crossterm::event::{KeyCode, KeyModifiers};

        // Windows always reports key releases, and the
        // disambiguated protocol can too; acting on them
        // types every character twice.
        let Some(key) = codape_ui::input::key_press(key) else {
            return TuiKeyFlow::Handled;
        };
        // A multi-field MCP form owns the keyboard while
        // it is open: navigation, editing, submit, cancel.
        if self.host.mcp.pending_form.is_some() && self.handle_mcp_form_key(&key, ui_state) {
            return TuiKeyFlow::Handled;
        }
        // Shift is the difference between the two meanings the letter has
        // grown: plain ctrl+c interrupts, and ctrl+shift+c is the transcript
        // copy below. Asking the binding table rather than testing the
        // modifier means an unbound (or rebound) copy action falls back to the
        // interrupt instead of typing a literal `c` into the prompt; a
        // terminal that reports neither SHIFT nor an uppercase letter sends
        // the same event for both, and there the interrupt is the safe
        // reading. The interrupt itself stays hardcoded on purpose — stopping
        // a running turn must not depend on a binding being configured.
        //
        // The guards repeat the copy arm's own, so the key can never be taken
        // for the copy here and then declined there: with a dialog or a
        // pending permission open, ctrl+shift+c is still the way out.
        let copy_key = !ui_state.overlays.is_active()
            && live.pending_confirmation.is_none()
            && self.shortcut(ShortcutContext::Chat, &key) == Some(Shortcut::CopyTranscript);
        if key.code == KeyCode::Char('c')
            && key.modifiers.contains(KeyModifiers::CONTROL)
            && !copy_key
        {
            if let Some(request) = live.pending_confirmation.take() {
                self.respond_to_confirmation(
                    request,
                    ConfirmationResponse::Denied,
                    ui_state,
                    &mut live.phase,
                )
                .await;
                return TuiKeyFlow::Handled;
            }
            if *thinking {
                self.stop_running_query(
                    ui_state,
                    thinking,
                    &mut live.phase,
                    query_done_rx,
                    elicit_rx,
                    tui_elicit_rx,
                    " (interrupted)",
                );
                live.pending_confirmation = None;
                return TuiKeyFlow::Handled;
            }
            if !ui_state.input.text.is_empty() {
                // Clear the line but keep what was
                // submitted: Up should still recall it.
                let history = ui_state.input.history.clone();
                ui_state.input = InputBuffer::new();
                ui_state.input.history = history;
            } else if ui_state.overlays.is_active() {
                ui_state.overlays.clear();
            }
            return TuiKeyFlow::Handled;
        }

        // Ctrl+D is "delete character"/EOF, and the shell's rule applies: it
        // quits only an empty prompt with nothing in flight. The old branch
        // quit unconditionally — a person editing a long prompt lost it, a
        // running turn was abandoned mid-tool, and the SessionEnd hook
        // recorded the abandonment as "completed".
        if key.code == KeyCode::Char('d') && key.modifiers.contains(KeyModifiers::CONTROL) {
            let busy = !ui_state.input.text.is_empty()
                || *thinking
                || live.pending_confirmation.is_some()
                || self.host.mcp.pending_form.is_some()
                || self.host.mcp.pending_elicitation.is_some();
            if busy {
                // The shell's rule: an empty prompt is EOF, anything else
                // means the key belongs to the input buffer, not to quit.
                return TuiKeyFlow::Handled;
            }
            return TuiKeyFlow::Quit;
        }

        // Ctrl+R: reverse search over the input history. While it is open it
        // owns the keyboard, the way the MCP form does, so a query character
        // cannot land on the line behind it.
        if ui_state.history_search.is_none()
            && self.shortcut(codape_ui::keybindings::Context::Chat, &key)
                == Some(codape_ui::keybindings::Action::HistorySearch)
        {
            ui_state.history_search = Some(codape_ui::history_search::HistorySearch::new(
                &ui_state.input.history,
                ui_state.input.text.clone(),
            ));
            return TuiKeyFlow::Handled;
        }
        if ui_state.history_search.is_some() {
            // The search has its own key table: up/down walk the matches,
            // enter/tab put one on the line, esc drops back to what was typed.
            // Keys the table does not name still edit the query below.
            let shortcut = self.shortcut(codape_ui::keybindings::Context::HistorySearch, &key);
            let history = ui_state.input.history.clone();
            let mut accept: Option<String> = None;
            let mut cancel = false;
            if let Some(search) = ui_state.history_search.as_mut() {
                match shortcut {
                    Some(Shortcut::HistorySearchCancel) => cancel = true,
                    // Enter puts the highlighted entry on the line rather
                    // than submitting it: Ctrl+R followed by Enter in a shell
                    // *runs* the command, but here Enter submits a prompt to
                    // the model, and picking from the list is not the same
                    // decision as sending it.
                    Some(Shortcut::HistorySearchAccept) => {
                        accept = Some(
                            search
                                .current()
                                .unwrap_or_else(|| search.original())
                                .to_string(),
                        );
                    }
                    Some(Shortcut::HistorySearchPrevious) => search.move_selection(-1),
                    Some(Shortcut::HistorySearchNext) => search.move_selection(1),
                    _ => match key.code {
                        KeyCode::Backspace => search.pop_char(&history),
                        KeyCode::Char(c)
                            if !key.modifiers.contains(KeyModifiers::CONTROL)
                                && !c.is_control() =>
                        {
                            search.push_char(c, &history);
                        }
                        _ => {}
                    },
                }
            }
            if cancel {
                let original = ui_state
                    .history_search
                    .take()
                    .map_or_else(String::new, |search| search.original().to_string());
                ui_state.input.text = original;
            } else if let Some(text) = accept {
                ui_state.history_search = None;
                ui_state.input.text = text;
            }
            ui_state.input.cursor = ui_state.input.text.len();
            return TuiKeyFlow::Handled;
        }

        // Informational overlays do not own the keyboard.
        // Dismiss one on the next key and handle that key
        // normally, so typing `/status` after a failure
        // both closes the dialog and reaches the input.
        //
        // A detail body can be taller than its box — the help page is roughly
        // twice as tall — so the keys that move through it scroll it instead
        // of closing it. Anything else dismisses, which keeps the old
        // "press any key" behaviour for a body that fits.
        if let Some(codape_ui::overlay::Overlay::Detail { scroll, .. }) =
            ui_state.overlays.top_mut()
        {
            let page = u16::try_from(ui_state.messages.viewport_height.max(1)).unwrap_or(u16::MAX);
            // How far the body moves, as an unsigned row count plus a
            // direction. A signed step would need a lossy cast to apply, and
            // the two directions are not symmetric anyway: one saturates at
            // the top, the other at the bottom.
            let step = match key.code {
                KeyCode::Up => Some((1u16, true)),
                KeyCode::Down => Some((1, false)),
                KeyCode::PageUp => Some((page, true)),
                KeyCode::PageDown => Some((page, false)),
                _ => None,
            };
            if let Some((amount, up)) = step {
                *scroll = if up {
                    scroll.saturating_sub(amount)
                } else {
                    scroll.saturating_add(amount)
                };
                return TuiKeyFlow::Handled;
            }
        }
        if matches!(
            ui_state.overlays.top(),
            Some(
                codape_ui::overlay::Overlay::Detail { .. }
                    | codape_ui::overlay::Overlay::Notification { .. }
            )
        ) {
            ui_state.overlays.clear();
        }

        // A modal list owns the keyboard while it is open: typing narrows it
        // rather than reaching the line, and the arrows move its highlight.
        // Handled before the global shortcuts so an opener cannot stack a
        // second list on top of one already showing rows.
        if matches!(
            ui_state.overlays.top(),
            Some(codape_ui::overlay::Overlay::List(_) | codape_ui::overlay::Overlay::Settings(_))
        ) {
            return self.handle_list_key(&key, ui_state).await;
        }

        // A mod UI block owns Tab/Shift+Tab, Enter and Esc
        // only when it has focus and no overlay is asking
        // for the keyboard. Ordinary characters are never
        // consumed here, so typing still reaches the line.
        if !ui_state.overlays.is_active()
            && live.pending_confirmation.is_none()
            && let Some(action) = mod_ui_key_action(
                key.code,
                key.modifiers,
                live.mod_ui_focus.focused,
                live.mod_ui_focus.button_count(),
            )
        {
            match action {
                ModUiKeyAction::FocusNext | ModUiKeyAction::FocusPrevious => {
                    live.mod_ui_focus
                        .cycle(matches!(action, ModUiKeyAction::FocusNext));
                    self.redraw_mod_ui_focus(ui_state, &mut live.mod_ui_focus);
                }
                ModUiKeyAction::ClearFocus => {
                    live.mod_ui_focus.clear_focus();
                    self.redraw_mod_ui_focus(ui_state, &mut live.mod_ui_focus);
                }
                ModUiKeyAction::Activate => {
                    if let Some(id) = live.mod_ui_focus.focused_id().map(str::to_string) {
                        self.activate_mod_ui_button(ui_state, &mut live.mod_ui_focus, id)
                            .await;
                    }
                }
            }
            return TuiKeyFlow::Handled;
        }

        // Global shortcuts, from the keybindings table rather than a literal
        // key: `Shift+Tab` cycles the permission mode, `Ctrl+O` folds tool
        // output, and `Ctrl+Shift+S` splits the pane. Rebinding one in
        // keybindings.json moves it here.
        //
        // The arms live in `handle_chat_shortcut`, which is one dispatch table
        // rather than a page of `handle_key_event`: every chord "completes"
        // into an action and arrives here, so the table is what a key map
        // reader needs and nothing else.
        let shortcut = match live
            .chord
            .press(&self.ui.keybindings, ShortcutContext::Chat, &key)
        {
            ChordStep::Pending => {
                // The first half of a chord. Held rather than acted on: the
                // key it is may mean something alone, and the timeout in the
                // loop replays it if no second half arrives.
                live.chord_deadline =
                    Some(std::time::Instant::now() + codape_ui::keybindings::CHORD_TIMEOUT);
                return TuiKeyFlow::Handled;
            }
            ChordStep::Complete(action) => {
                live.chord_deadline = None;
                Some(action)
            }
            ChordStep::Pass => {
                live.chord_deadline = None;
                self.shortcut(ShortcutContext::Chat, &key)
            }
        };
        if let Some(shortcut) = shortcut
            && let Some(flow) = self
                .handle_chat_shortcut(
                    shortcut,
                    ui_state,
                    live,
                    thinking,
                    query_done_rx,
                    elicit_rx,
                    tui_elicit_rx,
                    queued_prompts,
                )
                .await
        {
            return flow;
        }

        // The rename field owns the keyboard while it is open: every letter
        // typed is the name, so none of it may reach the input line behind it.
        if matches!(
            ui_state.overlays.top(),
            Some(codape_ui::overlay::Overlay::TextInput(_))
        ) {
            let mut accepted = false;
            let mut cancel = false;
            if let Some(codape_ui::overlay::Overlay::TextInput(field)) = ui_state.overlays.top_mut()
            {
                match key.code {
                    KeyCode::Char(character) => field.push(character),
                    KeyCode::Backspace => field.backspace(),
                    KeyCode::Enter => accepted = true,
                    KeyCode::Esc => cancel = true,
                    _ => {}
                }
            }
            if accepted {
                let (key, text) = match ui_state.overlays.pop() {
                    Some(codape_ui::overlay::Overlay::TextInput(field)) => (field.key, field.text),
                    _ => (String::new(), String::new()),
                };
                // One field, more than one question. The key says which:
                // `<rename|group>:<agent-id>` is a roster label, and the bare
                // install key is a plugin source. Deciding here rather than
                // giving each question its own overlay variant keeps the
                // field's key handling in one place.
                if key == codape_session::session_lists::PLUGIN_INSTALL_KEY {
                    self.start_plugin_install(&text, ui_state);
                } else {
                    self.save_roster_name(&key, &text, ui_state);
                }
            } else if cancel {
                ui_state.overlays.pop();
            }
            return TuiKeyFlow::Handled;
        }

        // The effort slider owns the keyboard while it is open, for the same
        // reason the model picker does: the arrows change a setting.
        if matches!(
            ui_state.overlays.top(),
            Some(codape_ui::overlay::Overlay::EffortSlider(_))
        ) {
            let mut apply = false;
            let mut cancel = false;
            if let Some(codape_ui::overlay::Overlay::EffortSlider(slider)) =
                ui_state.overlays.top_mut()
            {
                match key.code {
                    KeyCode::Left => slider.move_by(-1),
                    KeyCode::Right => slider.move_by(1),
                    KeyCode::Enter => apply = true,
                    KeyCode::Esc => cancel = true,
                    _ => {}
                }
            }
            if apply {
                let effort = match ui_state.overlays.pop() {
                    Some(codape_ui::overlay::Overlay::EffortSlider(slider)) => slider.effort,
                    _ => None,
                };
                self.apply_reasoning_effort(effort.as_deref());
                let shown = effort.as_deref().unwrap_or("off").to_string();
                ui_state
                    .notifications
                    .success(format!("Reasoning effort: {shown}"));
            } else if cancel {
                ui_state.overlays.pop();
            }
            return TuiKeyFlow::Handled;
        }

        // The model picker owns the keyboard while it is open: the arrows
        // change a setting, so a stray keypress must not also reach the input
        // line behind it.
        if matches!(
            ui_state.overlays.top(),
            Some(codape_ui::overlay::Overlay::ModelPicker(_))
        ) {
            let mut apply = false;
            let mut cancel = false;
            if let Some(codape_ui::overlay::Overlay::ModelPicker(picker)) =
                ui_state.overlays.top_mut()
            {
                match key.code {
                    KeyCode::Tab | KeyCode::BackTab => {
                        picker.focus = match picker.focus {
                            codape_ui::overlay::PickerFocus::Model => {
                                codape_ui::overlay::PickerFocus::Effort
                            }
                            codape_ui::overlay::PickerFocus::Effort => {
                                codape_ui::overlay::PickerFocus::Model
                            }
                        };
                    }
                    KeyCode::Left | KeyCode::Right => {
                        let delta = if key.code == KeyCode::Left { -1 } else { 1 };
                        match picker.focus {
                            codape_ui::overlay::PickerFocus::Model => picker.move_model(delta),
                            codape_ui::overlay::PickerFocus::Effort => picker.move_effort(delta),
                        }
                    }
                    KeyCode::Enter => apply = true,
                    KeyCode::Esc => cancel = true,
                    _ => {}
                }
            }
            if apply {
                let (model, effort) = match ui_state.overlays.pop() {
                    Some(codape_ui::overlay::Overlay::ModelPicker(picker)) => {
                        (picker.selected_model().map(str::to_string), picker.effort)
                    }
                    _ => (None, None),
                };
                if let Some(model) = model {
                    self.set_model(ModelId::from_alias(&model));
                }
                self.apply_reasoning_effort(effort.as_deref());
                let effort = effort.as_deref().unwrap_or("off");
                ui_state
                    .notifications
                    .success(format!("{} · effort {effort}", self.host.model.current.0));
            } else if cancel {
                ui_state.overlays.pop();
            }
            return TuiKeyFlow::Handled;
        }

        // Handle Confirm overlay for destructive commands
        if matches!(
            ui_state.overlays.top(),
            Some(codape_ui::overlay::Overlay::Confirm { .. })
        ) {
            // `y` runs, `n` and `esc` cancel — all three from the table, so a
            // person who bound something else to them gets it.
            match self.shortcut(ShortcutContext::Confirmation, &key) {
                Some(Shortcut::ConfirmYes) => {
                    ui_state.overlays.pop();
                    if let Some((cmd, args)) = self.host.permissions.pending_destructive_cmd.take()
                    {
                        self.execute_and_display_command(&cmd, &args, ui_state);
                    } else if let Some(command) = self.host.permissions.pending_shell_command.take()
                    {
                        self.spawn_shell_command(command, ui_state);
                    }
                }
                Some(Shortcut::ConfirmNo) => {
                    ui_state.overlays.pop();
                    self.host.permissions.pending_destructive_cmd = None;
                    if let Some(command) = self.host.permissions.pending_shell_command.take() {
                        ui_state.messages.push(codape_ui::message_list::Message {
                            role: codape_ui::message_list::MessageRole::System,
                            content: format!("Not run: {command}").into(),
                            tool_name: None,
                            streaming: false,
                            folded: false,
                            image: None,
                        });
                    } else {
                        ui_state.messages.push(codape_ui::message_list::Message {
                            role: codape_ui::message_list::MessageRole::System,
                            content: "Command cancelled.".into(),
                            tool_name: None,
                            streaming: false,
                            folded: false,
                            image: None,
                        });
                    }
                }
                _ => {}
            }
            return TuiKeyFlow::Handled;
        }

        if matches!(
            ui_state.overlays.top(),
            Some(codape_ui::overlay::Overlay::PermissionDialog { .. })
        ) {
            match self.shortcut(ShortcutContext::PermissionDialog, &key) {
                Some(Shortcut::PermissionAllow) => {
                    if let Some(request) = live.pending_confirmation.take() {
                        self.respond_to_confirmation(
                            request,
                            ConfirmationResponse::Approved,
                            ui_state,
                            &mut live.phase,
                        )
                        .await;
                    }
                }
                Some(Shortcut::PermissionAllowSession) => {
                    if let Some(request) = live.pending_confirmation.take() {
                        self.respond_to_confirmation(
                            request,
                            ConfirmationResponse::ApproveSession,
                            ui_state,
                            &mut live.phase,
                        )
                        .await;
                    }
                }
                Some(Shortcut::PermissionDeny) => {
                    if let Some(request) = live.pending_confirmation.take() {
                        self.respond_to_confirmation(
                            request,
                            ConfirmationResponse::Denied,
                            ui_state,
                            &mut live.phase,
                        )
                        .await;
                    } else {
                        clear_permission_overlay(ui_state);
                    }
                }
                _ => {}
            }
            return TuiKeyFlow::Handled;
        }

        let inline_palette_active = matches!(
            ui_state.overlays.top(),
            Some(codape_ui::overlay::Overlay::CommandPalette { query, .. })
                if query.starts_with('/')
        );
        if inline_palette_active
            && let Some(shortcut) = self.shortcut(ShortcutContext::Autocomplete, &key)
        {
            match shortcut {
                Shortcut::AutocompletePrevious => {
                    ui_state.overlays.move_palette_selection(-1);
                    return TuiKeyFlow::Handled;
                }
                Shortcut::AutocompleteNext => {
                    ui_state.overlays.move_palette_selection(1);
                    return TuiKeyFlow::Handled;
                }
                Shortcut::AutocompleteAccept => {
                    if let Some(command) = selected_palette_command(ui_state) {
                        ui_state.input.text = format!("{command} ");
                        ui_state.input.cursor = ui_state.input.text.len();
                        self.update_slash_suggestions(ui_state);
                    }
                    return TuiKeyFlow::Handled;
                }
                Shortcut::AutocompleteDismiss if vim.is_insert() => {
                    if matches!(
                        ui_state.overlays.top(),
                        Some(codape_ui::overlay::Overlay::CommandPalette { .. })
                    ) {
                        ui_state.overlays.pop();
                    }
                    return TuiKeyFlow::Handled;
                }
                _ => {}
            }
        }

        // The `@` palette: Up/Down walk the matches, Tab or Enter inserts the
        // highlighted path, Esc drops the list and keeps the text as typed.
        //
        // These four are consumed here rather than falling through, because
        // the end of the handler re-syncs the palette from the input line and
        // a fresh sync would reset the highlight Up/Down just moved.
        if matches!(
            ui_state.overlays.top(),
            Some(codape_ui::overlay::Overlay::FileMention { .. })
        ) {
            // `FileMention` inherits the palette's keys and adds Enter, which
            // is absent from the palette on purpose: in the `/` list Enter
            // submits the line, and only here does it mean "take this entry".
            let shortcut = self.shortcut(ShortcutContext::FileMention, &key);
            let mut insert: Option<String> = None;
            let mut dismiss = false;
            let mut consume = true;
            if let Some(codape_ui::overlay::Overlay::FileMention {
                files, selected, ..
            }) = ui_state.overlays.top_mut()
            {
                match shortcut {
                    Some(Shortcut::AutocompletePrevious) => {
                        *selected = selected.saturating_sub(1);
                    }
                    Some(Shortcut::AutocompleteNext) if !files.is_empty() => {
                        *selected = (*selected + 1).min(files.len() - 1);
                    }
                    Some(Shortcut::FileMentionAccept | Shortcut::AutocompleteAccept) => {
                        insert = files.get(*selected).cloned();
                    }
                    Some(Shortcut::AutocompleteDismiss) => dismiss = true,
                    // Everything else edits the line, which the sync at the
                    // end of the handler then folds into the list.
                    _ => consume = false,
                }
            }
            if let Some(path) = insert {
                ui_state.overlays.pop();
                ui_state.input.text =
                    replace_mention(&ui_state.input.text, ui_state.input.cursor, &path);
                ui_state.input.cursor = ui_state.input.text.len();
                ui_state.input.suggestion = None;
            } else if dismiss {
                ui_state.overlays.pop();
            }
            if consume {
                return TuiKeyFlow::Handled;
            }
        }

        // The cancel key (Esc unless rebound) means "stop the run" whether or
        // not Vim mode is on. Only the Vim path used to reach the interrupt,
        // so in the default mode Esc did nothing while the model was answering
        // — the one moment a person most wants it to.
        if !self.ui.vim_mode_enabled
            && self.shortcut(ShortcutContext::Chat, &key) == Some(Shortcut::Cancel)
        {
            if *thinking {
                self.stop_running_query(
                    ui_state,
                    thinking,
                    &mut live.phase,
                    query_done_rx,
                    elicit_rx,
                    tui_elicit_rx,
                    " (interrupted)",
                );
                live.pending_confirmation = None;
                return TuiKeyFlow::Handled;
            }
            if ui_state.overlays.is_active() {
                ui_state.overlays.clear();
            }
            ui_state.active_view = ViewMode::MainRepl;
            // The cancel key ends a selection too, which is what Esc means in
            // every other surface: "stop doing that". Otherwise it would take
            // a copy, or a click somewhere else, to get rid of it.
            ui_state.selection = None;
            return TuiKeyFlow::Handled;
        }

        let action = vim.handle_key(key);
        match action {
            VimAction::Submit => {
                if let Some(text) = ui_state.input.take() {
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
                    // A successful `/init` queued `Setup`
                    // inside the synchronous dispatch;
                    // this is the async drain point for
                    // the TUI.
                    self.host.drain_pending_setup_hook().await;
                    // `/plugin install` queues its install the same
                    // way; it runs off the draw thread.
                    self.spawn_deferred_work();
                }
            }
            VimAction::Escape => {
                // Esc ends a transcript selection here too, as it does on the
                // non-Vim path: in Vim mode the key leaves insert mode as well,
                // and a highlight that neither that nor an interrupt removed
                // would need a click somewhere else to get rid of.
                ui_state.selection = None;
                if *thinking {
                    self.stop_running_query(
                        ui_state,
                        thinking,
                        &mut live.phase,
                        query_done_rx,
                        elicit_rx,
                        tui_elicit_rx,
                        " (cancelled)",
                    );
                    live.pending_confirmation = None;
                } else if vim.mode == VimMode::Normal {
                    ui_state.overlays.clear();
                    ui_state.active_view = ViewMode::MainRepl;
                }
            }
            VimAction::Insert => {
                if vim.is_insert() {
                    match key.code {
                        // A control character never enters the
                        // single-line buffer, whichever encoding
                        // delivered it. `key_event_to_action` guards
                        // this at the other input boundary; this
                        // inline Vim insert path has to apply the
                        // same rule.
                        KeyCode::Char(c) if !c.is_control() => {
                            ui_state.input.apply(&InputAction::InsertChar(c));
                        }
                        KeyCode::Backspace => {
                            ui_state.input.apply(&InputAction::Backspace);
                        }
                        KeyCode::Delete => {
                            ui_state.input.apply(&InputAction::Delete);
                        }
                        KeyCode::Left => {
                            ui_state.input.apply(&InputAction::CursorLeft);
                        }
                        KeyCode::Right => {
                            ui_state.input.apply(&InputAction::CursorRight);
                        }
                        KeyCode::Up => {
                            ui_state.input.apply(&InputAction::HistoryUp);
                        }
                        KeyCode::Down => {
                            ui_state.input.apply(&InputAction::HistoryDown);
                        }
                        KeyCode::Home => {
                            ui_state.input.apply(&InputAction::MoveToStart);
                        }
                        KeyCode::End => {
                            ui_state.input.apply(&InputAction::MoveToEnd);
                        }
                        KeyCode::PageUp => scroll_a_page(ui_state, true),
                        KeyCode::PageDown => scroll_a_page(ui_state, false),
                        _ => {}
                    }
                } else if self.ui.vim_mode_enabled {
                    vim.mode = VimMode::Insert;
                }
            }
            VimAction::Left(count) => {
                for _ in 0..count {
                    ui_state.input.apply(&InputAction::CursorLeft);
                }
            }
            VimAction::Right(count) => {
                for _ in 0..count {
                    ui_state.input.apply(&InputAction::CursorRight);
                }
            }
            VimAction::Up(count) => {
                // `k` moves to the line above once the
                // buffer has one. A single-line buffer has
                // no line above, so it keeps its original
                // meaning: walk back through history. A
                // Visual selection must never be replaced
                // by a history entry. The count applies to
                // both meanings, as `3k` does in Vim.
                if vim.is_visual() || ui_state.input.line_count() > 1 {
                    for _ in 0..count {
                        ui_state.input.move_line(-1);
                    }
                } else {
                    for _ in 0..count {
                        ui_state.input.apply(&InputAction::HistoryUp);
                    }
                }
            }
            VimAction::Down(count) => {
                if vim.is_visual() || ui_state.input.line_count() > 1 {
                    for _ in 0..count {
                        ui_state.input.move_line(1);
                    }
                } else {
                    for _ in 0..count {
                        ui_state.input.apply(&InputAction::HistoryDown);
                    }
                }
            }
            VimAction::JumpToStart => {
                ui_state.input.apply(&InputAction::MoveToStart);
            }
            VimAction::JumpToEnd => {
                ui_state.input.apply(&InputAction::MoveToEnd);
            }
            VimAction::DeleteToEnd => {
                ui_state.input.apply(&InputAction::KillToEnd);
            }
            VimAction::DeleteLine(count) => {
                // `dd` is a delete *and* a yank, so the
                // removed lines can be put back with `p`.
                let (yanked, linewise) = ui_state.input.yank_lines(count);
                vim.yank(&yanked);
                vim.yank_linewise = linewise;
                ui_state.input.delete_lines(count);
            }
            VimAction::DeleteWordForward(count) => {
                ui_state.input.delete_to_word_forward(count);
            }
            VimAction::DeleteWordBackward(count) => {
                ui_state.input.delete_to_word_backward(count);
            }
            VimAction::DeleteChar(count) => {
                for _ in 0..count {
                    ui_state.input.apply(&InputAction::Delete);
                }
            }
            VimAction::YankLine(count) => {
                let (yanked, linewise) = ui_state.input.yank_lines(count);
                vim.yank(&yanked);
                vim.yank_linewise = linewise;
            }
            VimAction::Paste(count) => {
                let yanked = vim.yanked().to_string();
                if vim.yank_linewise {
                    // A linewise register is put back as
                    // whole lines below the cursor line.
                    ui_state.input.paste_linewise(&yanked, count, true);
                } else {
                    // The register is text from this buffer
                    // today, but paste is still an
                    // insertion path: never let it carry a
                    // control character in.
                    let clean: String = yanked.chars().filter(|c| !c.is_control()).collect();
                    for _ in 0..count {
                        ui_state.input.paste(&clean);
                    }
                }
            }
            VimAction::Undo => {
                if let Some(prev) = vim.pop_undo() {
                    vim.push_undo(&ui_state.input.text);
                    ui_state.input.text = prev;
                    ui_state.input.cursor = ui_state.input.text.len();
                }
            }
            VimAction::PageUp => {
                let page = ui_state.messages.viewport_height.saturating_sub(2).max(1);
                ui_state.messages.scroll_up(page);
            }
            VimAction::PageDown => {
                let page = ui_state.messages.viewport_height.saturating_sub(2).max(1);
                ui_state.messages.scroll_down_by(page);
            }
            VimAction::HalfPageUp => {
                let half_page = (ui_state.messages.viewport_height / 2).max(1);
                ui_state.messages.scroll_up(half_page);
            }
            VimAction::HalfPageDown => {
                let half_page = (ui_state.messages.viewport_height / 2).max(1);
                ui_state.messages.scroll_down_by(half_page);
            }
            VimAction::JumpTop => {
                if vim.is_visual() || ui_state.input.line_count() > 1 {
                    // `gg` moves to the first line of the
                    // buffer.
                    ui_state.input.move_to_buffer_start();
                } else {
                    ui_state.messages.start = 0;
                    ui_state.messages.scroll_offset = usize::MAX;
                }
            }
            VimAction::JumpBottom => {
                if vim.is_visual() || ui_state.input.line_count() > 1 {
                    ui_state.input.move_to_buffer_end();
                } else {
                    ui_state.messages.scroll_to_bottom();
                }
            }
            VimAction::Command => {
                let cmds: Vec<String> = self
                    .host
                    .commands
                    .list()
                    .iter()
                    .map(|c| format!("/{} - {}", c.name, c.description))
                    .collect();
                ui_state.overlays.push(Overlay::CommandPalette {
                    query: ":".into(),
                    commands: cmds,
                    selected: 0,
                });
            }
            VimAction::Search => {
                ui_state.active_view = ViewMode::Search;
            }
            VimAction::ToggleFold => {
                // Toggle fold on the last visible message (or focused if selector active)
                if let Some(msg) = ui_state.messages.messages.last_mut() {
                    msg.folded = !msg.folded;
                }
            }
            VimAction::ToggleSplit => {
                use codape_ui::state::LayoutMode;
                ui_state.layout_mode = match ui_state.layout_mode {
                    LayoutMode::SinglePane => LayoutMode::HorizontalSplit { left_percent: 50 },
                    LayoutMode::HorizontalSplit { .. } => LayoutMode::SinglePane,
                };
            }
            VimAction::SearchNext => {
                ui_state.search.next();
            }
            VimAction::SearchPrev => {
                ui_state.search.prev();
            }
            VimAction::Repeat | VimAction::Ignore => {}
            VimAction::Append => {
                if self.ui.vim_mode_enabled {
                    // `a` inserts after the character under
                    // the cursor — never onto the next line
                    // and never into the middle of a
                    // multi-byte character.
                    let (_, line_end) = ui_state.input.current_line();
                    let cursor = ui_state.input.cursor;
                    if cursor < line_end {
                        let advance = ui_state.input.text[cursor..]
                            .chars()
                            .next()
                            .map_or(1, char::len_utf8);
                        ui_state.input.cursor = cursor + advance;
                    }
                    vim.mode = VimMode::Insert;
                }
            }
            // `o`/`O` open a real line below/above the
            // current one and enter insert mode on it.
            VimAction::OpenLineBelow => {
                if self.ui.vim_mode_enabled {
                    ui_state.input.open_line_below();
                    vim.mode = VimMode::Insert;
                }
            }
            VimAction::OpenLineAbove => {
                if self.ui.vim_mode_enabled {
                    ui_state.input.open_line_above();
                    vim.mode = VimMode::Insert;
                }
            }
            VimAction::InsertAtEnd => {
                if self.ui.vim_mode_enabled {
                    // End of the cursor's line, not of the
                    // buffer.
                    ui_state.input.apply(&InputAction::MoveToEnd);
                    vim.mode = VimMode::Insert;
                }
            }
            VimAction::InsertAtStart => {
                if self.ui.vim_mode_enabled {
                    ui_state.input.apply(&InputAction::MoveToStart);
                    vim.mode = VimMode::Insert;
                }
            }
            VimAction::EnterVisual => {
                ui_state.input.start_visual(false);
            }
            VimAction::EnterVisualLine => {
                ui_state.input.start_visual(true);
            }
            VimAction::ExitVisual => {
                let linewise = ui_state.input.visual_linewise;
                let anchor = ui_state.input.visual_anchor;
                // Vim leaves the cursor at the low end of
                // the range when Visual mode ends: the
                // first line of a linewise selection, the
                // earlier end otherwise.
                let linewise_start = ui_state.input.selection_range().map(|(start, _)| start);
                ui_state.input.clear_visual_selection();
                if linewise {
                    ui_state.input.cursor = linewise_start.unwrap_or(ui_state.input.cursor);
                } else if let Some(anchor) = anchor {
                    ui_state.input.cursor = anchor.min(ui_state.input.cursor);
                }
            }
            VimAction::WordForward(count) => {
                for _ in 0..count {
                    ui_state.input.word_forward();
                }
            }
            VimAction::WordBackward(count) => {
                for _ in 0..count {
                    ui_state.input.word_backward();
                }
            }
            VimAction::WordEnd(count) => {
                for _ in 0..count {
                    ui_state.input.word_end();
                }
            }
            VimAction::YankSelection => {
                let linewise = ui_state.input.visual_linewise;
                if let Some(text) = ui_state.input.yank_selection() {
                    vim.yank(&text);
                    vim.yank_linewise = linewise;
                }
            }
            VimAction::DeleteSelection => {
                let linewise = ui_state.input.visual_linewise;
                if let Some(text) = ui_state.input.delete_selection() {
                    vim.yank(&text);
                    vim.yank_linewise = linewise;
                }
            }
            VimAction::PasteOverSelection => {
                let yanked: String = vim
                    .yanked()
                    .chars()
                    .filter(|c| !c.is_control() || *c == '\n')
                    .collect();
                if let Some(replaced) = ui_state.input.replace_selection(&yanked) {
                    vim.yank(&replaced);
                }
            }
            VimAction::ChangeSelection => {
                let linewise = ui_state.input.visual_linewise;
                if let Some(text) = ui_state.input.delete_selection() {
                    vim.yank(&text);
                    vim.yank_linewise = linewise;
                }
                if self.ui.vim_mode_enabled {
                    vim.mode = VimMode::Insert;
                }
            }
            VimAction::ChangeLine(count) => {
                ui_state.input.change_lines(count);
                if self.ui.vim_mode_enabled {
                    vim.mode = VimMode::Insert;
                }
            }
            VimAction::ChangeWord => {
                ui_state.input.delete_word_end();
                if self.ui.vim_mode_enabled {
                    vim.mode = VimMode::Insert;
                }
            }
            VimAction::ChangeToEnd => {
                ui_state.input.apply(&InputAction::KillToEnd);
                if self.ui.vim_mode_enabled {
                    vim.mode = VimMode::Insert;
                }
            }
            VimAction::Substitute(count) => {
                for _ in 0..count {
                    ui_state.input.apply(&InputAction::Delete);
                }
                if self.ui.vim_mode_enabled {
                    vim.mode = VimMode::Insert;
                }
            }
            VimAction::Indent(count) => {
                ui_state.input.indent(count);
                // `>` ends the Visual range, like every
                // other operator; the badge and highlight
                // must not outlive the mode.
                ui_state.input.clear_visual_selection();
            }
            VimAction::Outdent(count) => {
                ui_state.input.outdent(count);
                ui_state.input.clear_visual_selection();
            }
        }

        // Sync slash-command suggestion overlay when typing in insert mode.
        if vim.is_insert() {
            self.update_slash_suggestions(ui_state);
            self.update_mention_suggestions(ui_state, live);
        }
        TuiKeyFlow::Handled
    }
}
