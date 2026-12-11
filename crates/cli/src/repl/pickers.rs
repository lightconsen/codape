//! The REPL's modal lists: the pickers a key or a slash command opens
//! (settings, sessions, agents, themes, plugins, jobs, attachments) and the
//! one dispatch that acts on whichever entry the person chose.
//! Split out of the REPL monolith (6.5).

use std::sync::Arc;

use codape_core::types::ModelId;

use super::headless::truncate_for_row;
use super::ui_actions::{
    TuiKeyFlow, core_message_to_ui_message, decoded_size, show_detail_overlay,
};
use super::write_settings_document;

impl super::ReplLoop {
    // ─── Modal lists ────────────────────────────────────────────────────

    /// Push a modal list, unless one is already open.
    ///
    /// Stacking is refused rather than supported: a list is opened by a key
    /// the session reads only when nothing else has the keyboard, so a second
    /// one could only arrive from a race. Refusing keeps the top of the stack
    /// the one the key handler is looking at.
    pub fn open_list(ui_state: &mut codape_ui::state::UiState, picker: codape_ui::picker::Picker) {
        // `has_modal`, not `is_active`: this is the same question every caller
        // asks before it builds the list. The `/` completion palette for the
        // command being typed is up by definition when a command runs, and it
        // does not own the keyboard, so counting it here would make the caller's
        // check pass and this one silently drop the list — the screen kept the
        // command's echo and drew nothing under it.
        if ui_state.overlays.has_modal() {
            return;
        }
        // The palette is stale the moment the command runs: it still lists the
        // command being typed as a completion, and left underneath it would
        // come back when the list closes. Dropped here rather than at each
        // caller so every opener gets the same stack.
        ui_state.overlays.pop_palette();
        ui_state
            .overlays
            .push(codape_ui::overlay::Overlay::List(picker));
    }

    /// The settings menu, built from the settings file and the theme install.
    ///
    /// Read from disk each time it opens rather than from a snapshot: the
    /// commands write the same file mid-session, and a menu showing a value
    /// `/theme` had since changed would make the row look stuck.
    pub fn settings_choices(&self) -> codape_ui::picker::Picker {
        let settings = std::fs::read_to_string(codape_session::plugins::user_settings_path())
            .ok()
            .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
            .unwrap_or_else(|| serde_json::json!({}));
        let themes = self.theme_manager().names();
        crate::settings_menu::rows(&settings, &themes)
    }

    /// Every setting the menu offers, as `(key, current value)`.
    ///
    /// Read from the file each time, like the menu's rows. A key the file does
    /// not hold reads as empty, which is what `/settings <key>` reports rather
    /// than pretending the key is unset-but-known.
    pub fn describe_settings() -> Vec<(String, String)> {
        let settings = std::fs::read_to_string(codape_session::plugins::user_settings_path())
            .ok()
            .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
            .unwrap_or_else(|| serde_json::json!({}));
        crate::settings_menu::ROWS
            .iter()
            .map(|row| {
                (
                    row.key.to_string(),
                    crate::settings_menu::value_at(&settings, row.key),
                )
            })
            .collect()
    }

    /// Set one setting to an exact value, as `/settings <key> <value>`.
    ///
    /// The value is checked against the row's own list rather than taken as
    /// written: a typo in a theme name or a permission mode would otherwise be
    /// persisted and then silently ignored at the next start.
    pub fn set_setting_value(
        &mut self,
        key: &str,
        value: &str,
        ui_state: &mut codape_ui::state::UiState,
    ) {
        let Some(row) = crate::settings_menu::row_for(key) else {
            ui_state
                .notifications
                .warn(format!("No setting named {key}."));
            return;
        };
        let choices = crate::settings_menu::choices_for(row, &self.theme_manager().names());
        // A person typing `/settings model opus` means the model `/model opus`
        // means. Resolve the alias first, so the value is checked against the
        // canonical list while the shorthand still works. Every other row's
        // value is taken as written.
        let value = if row.key == "model" {
            ModelId::from_alias(value).0
        } else {
            value.to_string()
        };
        let value = value.as_str();
        if !choices.iter().any(|choice| choice == value) {
            ui_state
                .notifications
                .warn(format!("{key} takes one of: {}", choices.join(", ")));
            return;
        }
        let path = codape_session::plugins::user_settings_path();
        let mut document = std::fs::read_to_string(&path)
            .ok()
            .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
            .unwrap_or_else(|| serde_json::json!({}));
        crate::settings_menu::set_at(
            &mut document,
            row.key,
            crate::settings_menu::value_to_json(value),
        );
        if let Err(error) = write_settings_document(&path, &document) {
            ui_state
                .notifications
                .err(format!("Could not write {}: {error}", path.display()));
            return;
        }
        match if row.live {
            self.apply_live_setting(row.key, value, ui_state)
        } else {
            None
        } {
            Some(note) => ui_state.notifications.success(note),
            None => ui_state.notifications.info(format!(
                "{}: {value}{}",
                row.label,
                if row.live {
                    ""
                } else {
                    " (applies at the next start)"
                }
            )),
        }
    }

    /// Apply one press of a settings row: step its value, write the file, and
    /// do to the running session what the change means.
    ///
    /// The write comes first and the session change second, in that order on
    /// purpose: a file that could not be written leaves the session alone
    /// rather than applying a setting that would be gone at the next start.
    pub fn apply_setting_row(&mut self, key: &str, ui_state: &mut codape_ui::state::UiState) {
        let Some(row) = crate::settings_menu::row_for(key) else {
            ui_state
                .notifications
                .warn(format!("No setting named {key}."));
            return;
        };
        let path = codape_session::plugins::user_settings_path();
        let mut document = std::fs::read_to_string(&path)
            .ok()
            .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
            .unwrap_or_else(|| serde_json::json!({}));
        let current = crate::settings_menu::value_at(&document, row.key);
        let themes = crate::settings_menu::choices_for(row, &self.theme_manager().names());
        let Some(next) = crate::settings_menu::next_value(row, &themes, &current) else {
            ui_state
                .notifications
                .warn(format!("{} has no value to move to.", row.label));
            return;
        };
        crate::settings_menu::set_at(
            &mut document,
            row.key,
            crate::settings_menu::value_to_json(&next),
        );
        if let Err(error) = write_settings_document(&path, &document) {
            ui_state
                .notifications
                .err(format!("Could not write {}: {error}", path.display()));
            return;
        }
        // What the change means to the running session. Only the rows marked
        // live do anything here; the rest say plainly that they take effect at
        // the next start, which is the truth and better than a notice that
        // implies otherwise.
        let applied = if row.live {
            self.apply_live_setting(row.key, &next, ui_state)
        } else {
            None
        };
        match applied {
            Some(note) => ui_state.notifications.success(note),
            None if row.live => ui_state
                .notifications
                .info(format!("{}: {next}", row.label)),
            None => ui_state
                .notifications
                .info(format!("{}: {next} (applies at the next start)", row.label)),
        }
    }

    /// Do what a live setting change means to the session, if this program has
    /// a way to adopt it.
    ///
    /// Returns a sentence when it did something worth reporting, `None` when
    /// the value was written and the session needs no change beyond the file.
    pub fn apply_live_setting(
        &mut self,
        key: &str,
        value: &str,
        ui_state: &mut codape_ui::state::UiState,
    ) -> Option<String> {
        match key {
            "model" => {
                let model = ModelId::from_alias(value);
                self.set_model(model.clone());
                Some(format!("Model: {}", model.0))
            }
            "permission_mode" => {
                let mode = value
                    .parse::<codape_core::permissions::PermissionMode>()
                    .ok()?;
                ui_state.permission_bar.mode = mode;
                if let Some(ref mut engine) = self.host.session.engine {
                    let checker = engine.permission_checker();
                    if let Ok(mut checker) = checker.lock() {
                        checker.set_mode(mode);
                    }
                }
                Some(format!(
                    "Permission mode: {}",
                    ui_state.permission_bar.label()
                ))
            }
            "vim_mode" => {
                self.ui.vim_mode_enabled = value == "true";
                Some(format!(
                    "Vim mode: {}",
                    if self.ui.vim_mode_enabled {
                        "on"
                    } else {
                        "off"
                    }
                ))
            }
            "statusline.theme" => {
                if self.apply_tui_theme(ui_state, value) {
                    Some(format!("Theme: {value}"))
                } else {
                    Some(format!("Theme {value} could not be loaded"))
                }
            }
            _ => None,
        }
    }

    /// Hand the terminal to `$EDITOR` with the prompt, and take back what it
    /// saved.
    ///
    /// Synchronous on purpose, unlike the voice command: the editor needs the
    /// tty the loop is holding, and the text has to be back before the next
    /// frame — there is nothing to draw while the editor is up, because the
    /// editor is drawing.
    ///
    /// The order matters. Raw mode goes off and the alternate screen goes down
    /// first, or the editor draws into a screen it cannot leave; they come back
    /// on afterwards, and the redrawn frame is what restores the transcript.
    /// The event thread is parked for the same reason: a poll still running
    /// while the editor reads the keyboard would swallow its keystrokes.
    ///
    /// A failed editor leaves the prompt exactly as it was. That is why the
    /// text is only read back once the process exited successfully: an editor
    /// that crashed after truncating its buffer has nothing worth keeping, and
    /// the line the person had is worth more than the half-file.
    pub fn run_external_editor(
        &self,
        terminal_ui: &mut codape_ui::terminal::TerminalUi,
        ui_state: &mut codape_ui::state::UiState,
        editor_pause: &std::sync::atomic::AtomicBool,
    ) {
        let settings = std::fs::read_to_string(codape_session::plugins::user_settings_path())
            .ok()
            .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
            .unwrap_or_else(|| serde_json::json!({}));
        let Some(command) =
            crate::external_editor::resolve(&settings, |name| std::env::var(name).ok())
        else {
            ui_state
                .notifications
                .warn("No editor configured: set $EDITOR, $VISUAL or \"visual\" in settings.json.");
            return;
        };
        let mut parts = crate::external_editor::split_command(&command);
        if parts.is_empty() {
            ui_state
                .notifications
                .warn(format!("The configured editor names no program: {command}"));
            return;
        }
        let program = parts.remove(0);

        // The buffer lives in a directory of its own, removed on drop. A path
        // that outlived the session would leave prompts in the temporary
        // directory for anyone to read.
        let Ok(directory) = tempfile::tempdir() else {
            ui_state
                .notifications
                .err("Could not create a temporary file for the editor.");
            return;
        };
        let path = crate::external_editor::prompt_path(directory.path());
        if let Err(error) = std::fs::write(&path, ui_state.input.text.as_bytes()) {
            ui_state.notifications.err(format!(
                "Could not write the prompt for the editor: {error}"
            ));
            return;
        }

        editor_pause.store(true, std::sync::atomic::Ordering::Relaxed);
        let _ = terminal_ui.exit();
        let _ = crossterm::terminal::disable_raw_mode();
        let _ = crossterm::terminal::Clear(crossterm::terminal::ClearType::All);
        let _ = crossterm::execute!(std::io::stdout(), crossterm::cursor::MoveTo(0, 0));

        let outcome = std::process::Command::new(&program)
            .args(&parts)
            .arg(&path)
            .stdin(std::process::Stdio::inherit())
            .stdout(std::process::Stdio::inherit())
            .stderr(std::process::Stdio::inherit())
            .current_dir(&self.host.cwd)
            .status();

        let _ = crossterm::terminal::enable_raw_mode();
        let _ = terminal_ui.enter();
        editor_pause.store(false, std::sync::atomic::Ordering::Relaxed);

        match outcome {
            Err(error) => {
                ui_state
                    .notifications
                    .err(format!("Could not run {program}: {error}"));
            }
            Ok(status) if !status.success() => {
                // A non-zero exit is an editor saying "do not use this". The
                // line keeps what it had.
                ui_state.notifications.warn(format!(
                    "{program} exited with {status}; the prompt is unchanged."
                ));
            }
            Ok(_) => {
                // The file came back empty when the person cleared the line in
                // the editor, which means the line is cleared here too — so
                // both outcomes write the buffer, and the only difference is
                // what the notice says.
                let text = std::fs::read_to_string(&path).unwrap_or_default();
                let loaded = crate::external_editor::prompt_from_file(&text);
                let lines = loaded.as_deref().map_or(0, |prompt| prompt.lines().count());
                ui_state.input.text = loaded.unwrap_or_default();
                ui_state.input.cursor = ui_state.input.text.len();
                ui_state.input.suggestion = None;
                ui_state.input.history_pos = 0;
                if lines > 0 {
                    ui_state.notifications.info(format!(
                        "Prompt loaded from {program} ({lines} line{})",
                        if lines == 1 { "" } else { "s" }
                    ));
                }
            }
        }
    }

    /// The agent roster, built from the live manager.
    pub async fn agent_roster(&self) -> codape_ui::picker::Picker {
        let Some(manager) = self.host.agents.manager.as_ref().map(Arc::clone) else {
            return codape_session::session_lists::agent_rows(&[]);
        };
        let manager = manager.lock().await;
        let rows: Vec<codape_session::session_lists::AgentRow> = manager
            .list_agents()
            .into_iter()
            .map(|agent| codape_session::session_lists::AgentRow {
                id: agent.task_handle.id.clone(),
                kind: format!("{:?}", agent.agent_type),
                status: format!("{:?}", agent.status()).to_lowercase(),
                prompt: agent.prompt.lines().next().unwrap_or("").trim().to_string(),
                resumable: !agent.transcript().is_empty(),
                pinned: self
                    .host
                    .agents
                    .pinned_agents
                    .iter()
                    .any(|pinned| pinned == &agent.task_handle.id),
                name: self
                    .host
                    .agents
                    .agent_names
                    .get(&agent.task_handle.id)
                    .cloned(),
                group: self
                    .host
                    .agents
                    .agent_groups
                    .get(&agent.task_handle.id)
                    .cloned(),
            })
            .collect();
        drop(manager);
        codape_session::session_lists::agent_rows(&rows)
    }

    /// The rewritable points in the conversation.
    ///
    /// Drawn from the engine's session, not from the drawn transcript. The two
    /// are not the same list — command output and notices are drawn but were
    /// never sent, and a turn's text is stored in one message but drawn as
    /// several — and `perform_rewind` truncates the engine's list. Numbering
    /// the drawn one would hand a number to `perform_rewind` that names a
    /// different message.
    pub fn rewind_points(&self) -> codape_ui::picker::Picker {
        let Some(engine) = self.host.session.engine.as_ref() else {
            return codape_session::session_lists::rewind_rows(&[]);
        };
        let session = engine.session();
        let tool_names: std::collections::HashMap<String, String> = session
            .messages
            .iter()
            .filter_map(|message| match &message.content {
                codape_core::types::MessageContent::ToolCall(call) => {
                    Some((call.id.clone(), call.name.clone()))
                }
                _ => None,
            })
            .collect();
        let rows: Vec<codape_session::session_lists::RewindRow> = session
            .messages
            .iter()
            .enumerate()
            .map(|(index, message)| {
                let drawn = core_message_to_ui_message(message, &tool_names);
                codape_session::session_lists::RewindRow {
                    // `perform_rewind` keeps the first `n` messages, so the
                    // row for message index 0 is 1: rewinding to it leaves the
                    // opening message and nothing after it.
                    number: index + 1,
                    role: format!("{:?}", drawn.role),
                    preview: truncate_for_row(&drawn.content, 48),
                }
            })
            .collect();
        codape_session::session_lists::rewind_rows(&rows)
    }

    /// The installed themes, with the session's current one marked.
    pub fn theme_choices(&self, ui_state: &codape_ui::state::UiState) -> codape_ui::picker::Picker {
        let manager = self.theme_manager();
        codape_session::session_lists::theme_rows(&manager.names(), &ui_state.theme.name)
    }

    /// Installed plugins plus the configured marketplaces.
    ///
    /// Marketplaces are read from settings rather than from a startup
    /// snapshot: `/plugin marketplace add` writes the settings file mid-session
    /// and the next open of this list should see it. The on/off and pinned
    /// bits are read the same way for the same reason — the browser itself
    /// writes them, and a list that showed a switch's old state after being
    /// toggled would make the switch look broken.
    pub fn plugin_choices(&self) -> codape_ui::picker::Picker {
        let prefs = codape_session::plugin_prefs::PluginPrefs::load(
            &codape_session::plugins::user_settings_path(),
        );
        let plugins: Vec<codape_session::session_lists::PluginRow> = self
            .host
            .plugins
            .manager
            .as_ref()
            .map(|manager| {
                manager
                    .list_plugins()
                    .into_iter()
                    .map(|name| {
                        // What `/plugin components` calls a component, and what
                        // the row has space to say: the version and the state,
                        // then the path so a person can go look at it.
                        let detail = manager
                            .get_plugin(&name)
                            .map_or_else(String::new, |handle| {
                                format!(
                                    "{version} · {state:?} · {path}",
                                    version = handle.version,
                                    state = handle.state,
                                    path = handle.path.display()
                                )
                            });
                        codape_session::session_lists::PluginRow {
                            enabled: prefs.is_enabled(&name),
                            favorite: prefs.is_favorite(&name),
                            name,
                            detail,
                        }
                    })
                    .collect()
            })
            .unwrap_or_default();
        let marketplaces = self.configured_marketplace_names();
        codape_session::session_lists::plugin_rows(&plugins, &marketplaces)
    }

    /// The background jobs this workspace has a record of, newest first.
    ///
    /// Read from `.codape/jobs` each time rather than from a snapshot: a job
    /// that started or finished since the last open would otherwise show the
    /// state it had then, and the whole point of this list is to see the ones
    /// that are running now.
    pub fn job_choices(&self) -> codape_ui::picker::Picker {
        let store = codape_core::job_record::JobStore::new(&self.host.cwd);
        let mut records = match store.list() {
            Ok(records) => records,
            Err(error) => {
                return codape_ui::picker::Picker::new(
                    "Background jobs",
                    vec![
                        codape_ui::picker::PickerItem::new(
                            "",
                            format!("Could not read the job store: {error}"),
                        )
                        .disabled(""),
                    ],
                );
            }
        };
        // Newest first: the reason to open this list is usually the job just
        // started, and the store sorts by id, which is not a clock.
        records.sort_by_key(|record| std::cmp::Reverse(record.started_at_ms));
        let rows: Vec<codape_session::session_lists::JobRow> = records
            .iter()
            .map(|record| codape_session::session_lists::JobRow {
                id: record.id.clone(),
                kind: record.kind.label().to_string(),
                state: record.state.label().to_string(),
                description: record.description.clone(),
                has_output: record.kind != codape_core::job_record::JobKind::Cron,
            })
            .collect();
        codape_session::session_lists::job_rows(&rows)
    }

    /// The images waiting to ride on the next turn, as the browser shows them.
    ///
    /// Built from the pending list rather than from the transcript: the
    /// transcript keeps every picture a turn has already sent, and this list
    /// is only about the ones still owed to a turn that has not started.
    pub fn attachment_choices(&self) -> codape_ui::picker::Picker {
        let rows: Vec<codape_session::session_lists::AttachmentRow> = self
            .host
            .session
            .effects
            .pending_images
            .iter()
            .map(|image| codape_session::session_lists::AttachmentRow {
                media_type: image.media_type.clone(),
                bytes: decoded_size(&image.data),
            })
            .collect();
        codape_session::session_lists::attachment_rows(&rows)
    }

    /// Do what an accepted attachment row means.
    ///
    /// `Show` pushes the picture into the transcript — the same row a turn
    /// draws — so the person can recognise it. `Remove` and `RemoveAll` drop
    /// it from the pending list, which is the only thing that stops it being
    /// sent: the transcript row it may already have is a record of what a past
    /// mention attached, and deleting that would edit history rather than the
    /// request.
    pub fn act_on_attachment_choice(
        &mut self,
        choice: codape_session::session_lists::AttachmentChoice,
        ui_state: &mut codape_ui::state::UiState,
    ) {
        use codape_session::session_lists::AttachmentChoice;

        let pending = &mut self.host.session.effects.pending_images;
        match choice {
            AttachmentChoice::Show(index) => {
                let Some(image) = pending.get(index) else {
                    ui_state
                        .notifications
                        .warn("That image is no longer attached.");
                    return;
                };
                Self::push_attached_images(ui_state, std::slice::from_ref(image));
            }
            AttachmentChoice::Remove(index) => {
                if index >= pending.len() {
                    ui_state
                        .notifications
                        .warn("That image is no longer attached.");
                    return;
                }
                let media_type = pending.remove(index).media_type;
                let left = pending.len();
                ui_state.notifications.info(match left {
                    0 => format!("Removed {media_type}; the next turn sends no images."),
                    1 => format!("Removed {media_type}; 1 image still attached."),
                    other => format!("Removed {media_type}; {other} images still attached."),
                });
            }
            AttachmentChoice::RemoveAll => {
                let count = pending.len();
                pending.clear();
                ui_state.notifications.info(format!(
                    "Removed {count} image(s); the next turn sends none."
                ));
            }
        }
    }

    /// Act on one row of the background-job panel.
    ///
    /// The three rows are the three things `JobOutput` and `JobKill` do by id,
    /// reached without remembering one. Output opens in the detail overlay
    /// rather than in the transcript so a long log does not scroll the
    /// conversation away; the overlay is scrollable and closes on the next key.
    pub async fn act_on_job_choice(
        &self,
        choice: codape_session::session_lists::JobChoice,
        ui_state: &mut codape_ui::state::UiState,
    ) {
        use codape_core::job_record::{JobState, JobStore};
        use codape_session::session_lists::JobChoice;

        let store = JobStore::new(&self.host.cwd);
        match choice {
            JobChoice::Output(id) => {
                let path = store.root().join(format!("{id}.out"));
                let text = std::fs::read_to_string(&path).unwrap_or_default();
                let record = store.load(&id).ok().flatten();
                let title = record.as_ref().map_or_else(
                    || format!("Job {id}"),
                    |record| {
                        format!(
                            "Job {id} · {} · {}",
                            record.kind.label(),
                            record.state.label()
                        )
                    },
                );
                let body = if text.trim().is_empty() {
                    format!(
                        "No output yet.\n\nThe job writes to {} while it runs.",
                        path.display()
                    )
                } else {
                    text
                };
                show_detail_overlay(ui_state, title, body);
            }
            JobChoice::Kill(id) => {
                let Some(record) = store.load(&id).ok().flatten() else {
                    ui_state
                        .notifications
                        .warn(format!("Job {id} is no longer in the store."));
                    return;
                };
                if record.state != JobState::Running {
                    ui_state.notifications.info(format!(
                        "Job {id} already ended ({}); nothing to stop.",
                        record.state.label()
                    ));
                    return;
                }
                let message = if let Some(pid) = record
                    .pid
                    .filter(|pid| codape_tools::job_control::group_exists(*pid))
                {
                    codape_tools::job_control::terminate_group(pid).await;
                    let _ = store.settle(
                        &id,
                        JobState::Failed,
                        codape_core::task::now_ms(),
                        None,
                        Some("stopped from the job panel".to_string()),
                    );
                    format!("Stopped job {id} (pid {pid}) and its process group.")
                } else {
                    let _ = store.settle(
                        &id,
                        JobState::Failed,
                        codape_core::task::now_ms(),
                        None,
                        Some("the process was already gone".to_string()),
                    );
                    format!("Job {id} was not running: its process group is already gone.")
                };
                ui_state.notifications.info(message);
            }
            JobChoice::Forget(id) => match store.remove(&id) {
                Ok(true) => ui_state
                    .notifications
                    .info(format!("Forgot job {id} (removed its record).")),
                Ok(false) => ui_state
                    .notifications
                    .warn(format!("Job {id} is no longer in the store.")),
                Err(error) => ui_state
                    .notifications
                    .err(format!("Could not remove job {id}: {error}")),
            },
        }
    }

    /// Record the output style `/style` just applied, as `output_style`.
    ///
    /// The name, not the prompt text, so a plugin that revises a style reaches
    /// the next session too. The returned sentence goes on the end of
    /// `/style`'s own output — the application already succeeded, and a write
    /// that failed is a footnote to it, not a reason to report the style as
    /// unapplied.
    ///
    /// `output_style` has to be in `KNOWN_SETTINGS_FIELDS`; a key missing from
    /// that table rejects the whole file at the next load, so writing one that
    /// is not listed would quietly cost the person every other setting.
    pub fn persist_output_style_at(name: &str, path: &std::path::Path) -> String {
        let mut document = std::fs::read_to_string(path)
            .ok()
            .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
            .unwrap_or_else(|| serde_json::json!({}));
        if let Some(object) = document.as_object_mut() {
            object.insert(
                "output_style".to_string(),
                serde_json::Value::String(name.to_string()),
            );
        } else {
            document = serde_json::json!({ "output_style": name });
        }
        match write_settings_document(path, &document) {
            Ok(()) => " Saved to settings.json.".to_string(),
            Err(error) => format!(" Could not save it to settings.json: {error}."),
        }
    }

    /// Every session this workspace has a transcript for, newest first.
    ///
    /// The list the session picker draws. It reads the same merged view
    /// `/resume <fragment>` searches — the index when it has rows, the
    /// transcripts when it does not — because a picker that disagreed with
    /// the command would offer rows the command could not resolve.
    ///
    /// The bound is generous rather than small: the picker filters as you
    /// type, so a list cut short at ten would hide the session someone is
    /// looking for while costing nothing to include.
    pub fn session_choices(&self) -> codape_ui::picker::Picker {
        let metas = codape_session::session_resume::list_recent_sessions(&self.host.cwd, 50);
        let rows = codape_session::session_resume::session_rows_from(&metas, chrono::Utc::now());
        codape_session::session_lists::session_rows(&rows)
    }

    /// The marketplaces the settings files name, as `(name, url)`.
    pub fn configured_marketplace_names(&self) -> Vec<(String, String)> {
        let service = codape_config::settings::ConfigService::new(
            codape_config::config_home().join("settings.json"),
            crate::orchestrator::find_project_config(&self.host.cwd),
        )
        .with_local_config_path(
            std::path::Path::new(&self.host.cwd).join(".codape/settings.local.json"),
        );
        let host = service.load_plugin_host_config();
        crate::orchestrator::configured_marketplaces(&host.marketplaces)
    }

    /// Handle a key while a modal list owns the keyboard.
    ///
    /// One branch for every list: the type is carried by the row keys, which
    /// `codape_session::session_lists` writes and reads back. That keeps this out of
    /// `handle_key_event`, which is already over the line limit.
    pub async fn handle_list_key(
        &mut self,
        key: &crossterm::event::KeyEvent,
        ui_state: &mut codape_ui::state::UiState,
    ) -> TuiKeyFlow {
        use codape_ui::keybindings::{Action as Shortcut, Context as ShortcutContext};

        let shortcut = self.shortcut(ShortcutContext::List, key);
        // Esc is `Cancel`, which lives in the Chat context; a list is modal,
        // so the chat binding is the one that closes it.
        let cancel = shortcut == Some(Shortcut::Cancel)
            || self.shortcut(ShortcutContext::Chat, key) == Some(Shortcut::Cancel);

        let mut accepted: Option<String> = None;
        let mut refusal: Option<String> = None;

        // The menu keeps its own picker open across an accept; only `accepted`
        // tells the two apart below. Matched as one arm because the
        // interaction — filter, highlight, accept — is the same; what differs
        // is what happens to the box afterwards.
        let menu_open = matches!(
            ui_state.overlays.top(),
            Some(codape_ui::overlay::Overlay::Settings(_))
        );
        if let Some(
            codape_ui::overlay::Overlay::List(picker)
            | codape_ui::overlay::Overlay::Settings(picker),
        ) = ui_state.overlays.top_mut()
        {
            match shortcut {
                Some(Shortcut::ListPrevious) => picker.move_selection(-1),
                Some(Shortcut::ListNext) => picker.move_selection(1),
                Some(Shortcut::ListAccept) => match picker.accept() {
                    Some(key) => accepted = Some(key.to_string()),
                    None => refusal = picker.refusal(),
                },
                _ => match key.code {
                    // Typing filters. Modifiers are excluded so `ctrl+g` and
                    // friends stay openers rather than becoming letters.
                    crossterm::event::KeyCode::Char(character)
                        if !key.modifiers.intersects(
                            crossterm::event::KeyModifiers::CONTROL
                                | crossterm::event::KeyModifiers::ALT,
                        ) =>
                    {
                        picker.push_query(character);
                    }
                    crossterm::event::KeyCode::Backspace => picker.pop_query(),
                    _ => {}
                },
            }
        }

        if cancel {
            ui_state.overlays.pop();
            return TuiKeyFlow::Handled;
        }
        if let Some(message) = refusal {
            ui_state.notifications.warn(message);
            return TuiKeyFlow::Handled;
        }
        if let Some(key) = accepted {
            if !menu_open {
                ui_state.overlays.pop();
            }
            self.act_on_list_choice(&key, ui_state).await;
            return TuiKeyFlow::Handled;
        }
        TuiKeyFlow::Handled
    }

    /// Do what an accepted row means.
    ///
    /// The key's prefix says which list it came from, so the lists do not need
    /// a parallel enum threaded through the UI crate.
    pub async fn act_on_list_choice(
        &mut self,
        key: &str,
        ui_state: &mut codape_ui::state::UiState,
    ) -> bool {
        use codape_session::session_lists::AgentChoice;

        // A settings row is not a choice that closes the menu: a person
        // adjusting settings changes several in a row, and a menu that closed
        // after each press would make the second cost a reopen. The row is
        // written, then the box is replaced in place with one rebuilt from the
        // file — so the value column shows what the file now says, and the
        // highlight stays on the row being adjusted.
        if let Some(setting) = crate::settings_menu::key_from_row(key).map(str::to_string) {
            let (selected, query) = match ui_state.overlays.top() {
                Some(codape_ui::overlay::Overlay::Settings(picker)) => {
                    (picker.selected, picker.query.clone())
                }
                _ => (0, String::new()),
            };
            self.apply_setting_row(&setting, ui_state);
            let mut picker = self.settings_choices();
            // The filter survives the rebuild: a person who narrowed the menu
            // to step one setting twice would otherwise have to retype it, and
            // the highlight means the row they just changed.
            picker.set_query(query);
            picker.selected = selected.min(picker.visible().len().saturating_sub(1));
            ui_state.overlays.pop();
            ui_state
                .overlays
                .push(codape_ui::overlay::Overlay::Settings(picker));
            return true;
        }

        if let Some(choice) = AgentChoice::parse(key) {
            match choice {
                AgentChoice::Logs(id) => {
                    let text = match codape_agents::read_agent_log(&id) {
                        Err(error) => format!("Could not read the log for {id}: {error}"),
                        Ok(events) if events.is_empty() => format!("No logged events for {id}."),
                        Ok(events) => {
                            let total = events.len();
                            let mut lines = vec![format!("{total} event(s) for {id} (last 20):")];
                            for event in events.iter().rev().take(20).rev() {
                                lines.push(format!("  {event:?}"));
                            }
                            lines.join("\n")
                        }
                    };
                    ui_state.messages.push(codape_ui::message_list::Message {
                        role: codape_ui::message_list::MessageRole::Assistant,
                        content: text.into(),
                        tool_name: None,
                        streaming: false,
                        folded: false,
                        image: None,
                    });
                }
                AgentChoice::Follow(id) => {
                    // Same path `/agents follow <id>` takes. The manager hands
                    // out a receiver synchronously, so the lock is held only
                    // long enough to take one.
                    let Some(manager) = self.host.agents.manager.as_ref().map(Arc::clone) else {
                        ui_state
                            .notifications
                            .warn("No agent manager is running in this session.");
                        return true;
                    };
                    let subscription = manager.lock().await.subscribe_to_agent(&id);
                    match subscription {
                        Some(receiver) => {
                            self.host.agents.observable_rx = Some(receiver);
                            ui_state
                                .notifications
                                .info(format!("Following observable events from agent {id}."));
                        }
                        None => ui_state
                            .notifications
                            .warn(format!("Agent {id} has no event channel to subscribe to.")),
                    }
                }
                AgentChoice::TogglePin(id) => {
                    // Flip the preference and say which way it went. Pinning
                    // orders the *next* roster — the open list is a snapshot
                    // taken when the key was pressed — so the notice is what
                    // confirms the row did something.
                    let pinned = codape_session::session_lists::toggle_pin(
                        &mut self.host.agents.pinned_agents,
                        &id,
                    );
                    ui_state.notifications.info(if pinned {
                        format!("Pinned agent {id} to the top of the roster.")
                    } else {
                        format!("Unpinned agent {id}.")
                    });
                }
                AgentChoice::Rename(id) => {
                    // The list closes and a field opens over the transcript:
                    // the answer is a string the roster cannot enumerate, so
                    // there is no row to pick.
                    let current = self
                        .host
                        .agents
                        .agent_names
                        .get(&id)
                        .cloned()
                        .unwrap_or_default();
                    ui_state.overlays.clear();
                    Self::open_agent_name_field(
                        &id,
                        "Rename this agent",
                        &current,
                        "rename",
                        ui_state,
                    );
                }
                AgentChoice::Group(id) => {
                    let current = self
                        .host
                        .agents
                        .agent_groups
                        .get(&id)
                        .cloned()
                        .unwrap_or_default();
                    ui_state.overlays.clear();
                    Self::open_agent_name_field(
                        &id,
                        "Move this agent into a group (empty to remove)",
                        &current,
                        "group",
                        ui_state,
                    );
                }
            }
            return true;
        }
        // A rewind row is a bare message number.
        if let Ok(number) = key.parse::<usize>() {
            let message = match self.perform_rewind(number) {
                Ok((removed, restored, removed_files)) => format!(
                    "Rewound to message {number}. {removed} messages removed. {restored} \
                     file(s) restored, {removed_files} created file(s) removed."
                ),
                Err(error) => error,
            };
            ui_state.messages.push(codape_ui::message_list::Message {
                role: codape_ui::message_list::MessageRole::System,
                content: message.into(),
                tool_name: None,
                streaming: false,
                folded: false,
                image: None,
            });
            return true;
        }
        if let Some(choice) = codape_session::session_lists::PluginChoice::parse(key) {
            self.act_on_plugin_choice(choice, ui_state);
            return true;
        }
        if let Some(choice) = codape_session::session_lists::AttachmentChoice::parse(key) {
            self.act_on_attachment_choice(choice, ui_state);
            return true;
        }
        if let Some(choice) = codape_session::session_lists::JobChoice::parse(key) {
            self.act_on_job_choice(choice, ui_state).await;
            return true;
        }
        if let Some(session_id) = codape_session::session_lists::session_id_from_key(key) {
            // The same path `/resume <id>` takes, including the "a turn is
            // running" guard. That check lives on the slash-command arm, but
            // the engine is moved into the running task and `resume_tui_session`
            // would find nothing to load it back into — so the guard has to be
            // here too, not only where the command is typed.
            if self.host.running_query.is_some() {
                ui_state
                    .notifications
                    .warn("Finish or cancel the active turn before resuming another session.");
                return true;
            }
            // `resume_tui_session` pushes the transcript row itself when it
            // succeeds; a failure has no row and would otherwise be visible
            // only as a notification beside a picker that just closed.
            if let Err(error) = self.resume_tui_session(Some(session_id), ui_state) {
                ui_state.notifications.err(&error);
                ui_state.messages.push(codape_ui::message_list::Message {
                    role: codape_ui::message_list::MessageRole::System,
                    content: format!("Error: {error}").into(),
                    tool_name: None,
                    streaming: false,
                    folded: false,
                    image: None,
                });
            }
            return true;
        }
        if let Some(name) = key.strip_prefix("marketplace:") {
            ui_state.notifications.info(format!(
                "Marketplace: {name} · /plugin marketplace add <name> <url> to add more"
            ));
            return true;
        }
        // A theme row is a bare theme name. Tried last, so a numeric key is a
        // message number rather than a theme.
        if self.apply_tui_theme(ui_state, key) {
            ui_state
                .notifications
                .info(format!("Theme changed to: {key}"));
            return true;
        }
        false
    }
}
