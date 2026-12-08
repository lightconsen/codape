//! The REPL's session state: ids and titles, the interactive snapshot and
//! transcript persistence, restoring a resumed session into the UI, the
//! command-history persistence, and the config/hook file watchers.
//! Split out of the REPL monolith (6.5).

use super::ui_actions::{
    apply_interactive_snapshot, build_interactive_snapshot, clear_permission_overlay,
    restore_transcript_messages,
};

impl super::ReplLoop {
    pub fn load_session_state(
        &mut self,
        session_id: &str,
        replace_session_id: bool,
    ) -> std::result::Result<
        (
            Vec<codape_core::types::Message>,
            Option<codape_session::session_resume::InteractiveResumeSnapshot>,
        ),
        String,
    > {
        let messages =
            codape_session::session_resume::load_resume_messages(&self.host.cwd, session_id)
                .map_err(|e| e.to_string())?;
        let snapshot = codape_session::session_resume::load_snapshot(&self.host.cwd, session_id);

        if let Some(ref mut engine) = self.host.session.engine {
            let mut session = engine.session().clone();
            if replace_session_id && let Ok(parsed) = uuid::Uuid::parse_str(session_id) {
                session.session_id = parsed;
            }
            session.messages.clone_from(&messages);
            if session.title.is_none() {
                session.title = snapshot
                    .as_ref()
                    .and_then(|state| state.session_title.clone());
            }
            engine.set_session(session);
        }

        self.history = messages
            .iter()
            .filter_map(|message| match (&message.role, &message.content) {
                (
                    codape_core::types::Role::User,
                    codape_core::types::MessageContent::Text(text),
                ) => Some(text.clone()),
                _ => None,
            })
            .collect();

        Ok((messages, snapshot))
    }

    /// Report background work the previous session left behind, and settle it.
    ///
    /// The reference re-attaches to a job because its jobs are separate
    /// processes with recorded PIDs. Codape's run inside this one, so there is
    /// nothing to re-attach to; the honest half is to say what was interrupted
    /// instead of dropping it silently.
    pub fn adopt_background_jobs(&self, ui_state: &mut codape_ui::state::UiState) {
        for text in self.host.background_job_notifications() {
            ui_state.messages.push(codape_ui::message_list::Message {
                role: codape_ui::message_list::MessageRole::System,
                content: text.into(),
                tool_name: None,
                streaming: false,
                folded: false,
                image: None,
            });
        }
    }

    pub fn persist_interactive_snapshot(&self, ui_state: &codape_ui::state::UiState) {
        if self.host.options.no_persistence {
            return;
        }
        let Some(engine) = self.host.session.engine.as_ref() else {
            return;
        };
        let session = engine.session();
        let session_id = session.session_id.to_string();
        self.host.persist_transcript(&session_id, &session.messages);
        let snapshot = build_interactive_snapshot(ui_state, self.host.current_session_title());
        if let Err(err) =
            codape_session::session_resume::save_snapshot(&self.host.cwd, &session_id, &snapshot)
        {
            tracing::warn!("Failed to persist interactive snapshot for {session_id}: {err}");
        }
        // The SQLite index is a search accelerator over the transcript, not a
        // second source of truth: a failure only warns.
        codape_session::session_resume::index_saved_session(
            &self.host.cwd,
            &session_id,
            session.title.as_deref(),
            &session.messages,
        );
        codape_session::session_resume::index_session_usage(
            &self.host.cwd,
            &session_id,
            session.cost_usd,
            i64::try_from(
                session.usage.input_tokens
                    + session.usage.output_tokens
                    + session.usage.cache_read_tokens
                    + session.usage.cache_creation_tokens,
            )
            .unwrap_or(i64::MAX),
        );
    }

    pub fn reset_restored_ui(ui_state: &mut codape_ui::state::UiState) {
        ui_state.overlays.clear();
        ui_state.notifications.dismiss_all();
        ui_state.input = codape_ui::input::InputBuffer::new();
        ui_state.plan.reset();
        ui_state.todos.clear();
        ui_state.activity_log.clear();
        ui_state.permission_bar.clear_status();
        clear_permission_overlay(ui_state);
        ui_state.layout_mode = codape_ui::state::LayoutMode::SinglePane;
        ui_state.left_pane_content.clear();
        ui_state.left_pane_title.clear();
        ui_state.left_pane_is_diff = false;
        ui_state.left_pane_scroll = 0;
        // A reset session has nothing open, so the shelf goes with the view
        // it was holding; a bar of dead tabs would outlive the conversation
        // they belonged to.
        ui_state.pane_tabs.clear();
        ui_state.pane_tab_index = 0;
        ui_state.statusline.last_duration = None;
        ui_state.statusline.thinking = false;
        ui_state.statusline.thinking_label = None;
    }

    pub fn restore_session_into_ui(
        ui_state: &mut codape_ui::state::UiState,
        messages: &[codape_core::types::Message],
        snapshot: Option<&codape_session::session_resume::InteractiveResumeSnapshot>,
    ) {
        Self::reset_restored_ui(ui_state);
        restore_transcript_messages(ui_state, messages);
        if let Some(snapshot) = snapshot {
            apply_interactive_snapshot(ui_state, snapshot);
        }
    }

    pub fn resume_tui_session(
        &mut self,
        requested_session: Option<&str>,
        ui_state: &mut codape_ui::state::UiState,
    ) -> std::result::Result<String, String> {
        let session_id = self.host.resolve_resume_session_id(requested_session)?;
        let (messages, snapshot) = self.load_session_state(&session_id, true)?;
        Self::restore_session_into_ui(ui_state, &messages, snapshot.as_ref());

        let mut message = format!(
            "Resumed session: {session_id}\nLoaded {} messages from transcript.",
            messages.len()
        );
        if let Some(summary) = snapshot
            .as_ref()
            .and_then(codape_session::session_resume::InteractiveResumeSnapshot::unfinished_context)
        {
            message.push_str("\n\n");
            message.push_str(&summary);
        }

        ui_state.messages.push(codape_ui::message_list::Message {
            role: codape_ui::message_list::MessageRole::System,
            content: message.clone().into(),
            tool_name: None,
            streaming: false,
            folded: false,
            image: None,
        });
        ui_state.notifications.info(format!("Resumed {session_id}"));
        self.persist_interactive_snapshot(ui_state);
        Ok(message)
    }

    /// Load command history and macros from the config home.
    ///
    /// Deliberately **not** called by a constructor. Between them these two
    /// files are written on every slash command (`append`) and every
    /// `/macro define`, so a `ReplLoop` that loads them by default turns
    /// "construct a loop" into "edit the developer's `~/.codape`". Unit tests
    /// and integration tests both construct loops freely, and an integration
    /// test binary is not `cfg!(test)` — it links the library normally — so a
    /// compile-time switch cannot tell them apart from the real binary.
    ///
    /// The binary is what calls this, from the orchestrator's two builders,
    /// which is the same place every other startup-only decision is applied.
    pub fn init_command_persistence(&mut self) {
        let config_dir = codape_config::settings::config_home();
        let history_path = config_dir.join("command_history.jsonl");
        self.command_history.set_file_path(history_path);
        if let Err(e) = self.command_history.load() {
            tracing::warn!("Failed to load command history: {e}");
        }

        let macros_path = config_dir.join("macros.json");
        self.host.macro_registry.set_file_path(macros_path);
        if let Err(e) = self.host.macro_registry.load() {
            tracing::warn!("Failed to load macros: {e}");
        }
    }

    /// Add every path the hooks currently want watched to the shared watcher.
    ///
    /// Static `watch` configuration is present before the first turn;
    /// `SessionStart`'s `watchPaths` appear once the engine has started. The
    /// TUI calls this at start-up and again when a turn releases the engine.
    #[cfg(feature = "hot-reload")]
    pub fn sync_hook_watch_paths(&mut self) {
        let Some(engine) = self.host.session.engine.as_ref() else {
            return;
        };
        let paths: Vec<std::path::PathBuf> = engine
            .watch_paths()
            .into_iter()
            .map(std::path::PathBuf::from)
            .collect();
        if let Some(watcher) = self.config_watcher.as_mut() {
            watcher.add_paths(paths);
        }
    }
}
