//! The REPL's session state: ids and titles, the interactive snapshot and
//! transcript persistence, restoring a resumed session into the UI, the
//! command-history persistence, and the config/hook file watchers.
//! Split out of the REPL monolith (6.5).

use tokio::sync::mpsc;

use super::ui_actions::{
    apply_interactive_snapshot, build_interactive_snapshot, clear_permission_overlay,
    restore_transcript_messages,
};
use codape_core::types::Message;
use codape_session::session_lifecycle::{
    FileChangeBatch, HeadlessHookWatcher, HookFileWatcher, SnapshotJob, TranscriptSink, Writer,
    default_settings_paths, fire_file_changed_batch,
};

impl super::ReplLoop {
    pub fn current_session_id(&self) -> Option<String> {
        self.host
            .session
            .engine
            .as_ref()
            .map(|engine| engine.session().session_id.to_string())
    }

    pub fn current_session_title(&self) -> Option<String> {
        self.host
            .session
            .engine
            .as_ref()
            .and_then(|engine| engine.session().title.clone())
    }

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
        for text in self.background_job_notifications() {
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

    /// Settle jobs the previous session left behind and return what to tell
    /// the user.
    ///
    /// Both entry paths adopt: a headless start used to skip this entirely, so
    /// a record that still claimed to be running stayed that way and nobody
    /// was told it had been interrupted.
    pub fn background_job_notifications(&self) -> Vec<String> {
        let session_id = self
            .current_session_id()
            .unwrap_or_else(|| "unknown".to_string());
        let store = codape_core::JobStore::new(&self.host.cwd);
        let adopted = match codape_core::adopt_for_session(
            &store,
            codape_core::task::now_ms(),
            &session_id,
        ) {
            Ok(adopted) => adopted,
            Err(error) => {
                tracing::warn!("could not read the background job records: {error}");
                return Vec::new();
            }
        };
        adopted
            .notifications
            .into_iter()
            .map(|notification| notification.text)
            .collect()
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
        self.persist_transcript(&session_id, &session.messages);
        let snapshot = build_interactive_snapshot(ui_state, self.current_session_title());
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

    /// Hand the transcript off to its writer thread.
    ///
    /// The session history normally only grows, so the usual case appends just
    /// the messages the file does not have yet. Anything that shrinks it
    /// (compaction, rewind, a different session) is sent as a rewrite: an
    /// append would leave behind a tail the session no longer has.
    pub fn persist_transcript(&self, session_id: &str, messages: &[Message]) {
        let dir = codape_session::session_resume::transcript_dir(&self.host.cwd);
        let mut slot = self
            .host
            .transcript
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        // A new directory means a different transcript tree, so the writer
        // that points at the old one cannot be reused. Swapping the directory
        // is a session-level event (a `--worktree` move), not a per-turn one,
        // so joining the old thread here is acceptable.
        if slot.as_ref().is_some_and(|sink| sink.dir != dir) {
            *slot = None;
        }
        let store = codape_memory::transcript::TranscriptStore::new(dir.clone());
        let sink = slot.get_or_insert_with(|| TranscriptSink {
            dir: dir.clone(),
            session_id: session_id.to_string(),
            written: 0,
            store,
            writer: Writer::Unstarted,
            inline_failed: false,
        });

        let moved_to_another_session = sink.session_id != session_id;
        if moved_to_another_session {
            sink.session_id = session_id.to_string();
        }

        // A write that failed on disk left the file without the messages the
        // count says it has: the next job must be a rewrite or the gap stays
        // forever, with `/resume` reading a broken history and no hint why.
        let mut write_failed = match &mut sink.writer {
            Writer::Thread(writer) => writer.take_failure(),
            _ => false,
        };
        write_failed |= sink.inline_failed;
        sink.inline_failed = false;
        if moved_to_another_session || messages.len() < sink.written || write_failed {
            // Another session's file, a history that shrank (compaction,
            // rewind), or a failed append: only a rewrite describes it.
            sink.written = messages.len();
            sink.write(SnapshotJob::Rewrite {
                messages: messages.to_vec(),
            });
        } else if messages.len() > sink.written {
            let new = messages[sink.written..].to_vec();
            sink.written = messages.len();
            sink.write(SnapshotJob::Append { messages: new });
        }
    }

    pub fn clear_interactive_snapshot(&self, session_id: Option<&str>) {
        if self.host.options.no_persistence {
            return;
        }
        let session_id = session_id
            .map(ToString::to_string)
            .or_else(|| self.current_session_id());
        if let Some(session_id) = session_id
            && let Err(err) =
                codape_session::session_resume::remove_snapshot(&self.host.cwd, &session_id)
        {
            tracing::warn!("Failed to remove interactive snapshot for {session_id}: {err}");
        }
        // The writer would otherwise keep appending into the file this just
        // removed. Dropping the sink joins the thread, so anything already
        // queued lands before `/clear` reports success — exactly what a person
        // asking to clear expects to be gone.
        if let Ok(mut slot) = self.host.transcript.lock() {
            *slot = None;
        }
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

    /// Resolve a `/resume` argument to a session id.
    ///
    /// An exact transcript id wins; anything else is a title/content fragment
    /// resolved through the session index. One match is used, no match falls
    /// through (so the caller reports "no transcript"), and several matches
    /// list the candidates instead of guessing.
    pub fn resolve_resume_session_id(
        &self,
        requested_session: Option<&str>,
    ) -> std::result::Result<String, String> {
        match requested_session {
            Some(requested)
                if !codape_session::session_resume::transcript_dir(&self.host.cwd)
                    .join(format!("{requested}.jsonl"))
                    .exists() =>
            {
                let matches =
                    codape_session::session_resume::search_sessions(&self.host.cwd, requested, 5);
                match matches.as_slice() {
                    [one] => Ok(one.session_id.clone()),
                    [] => Ok(requested.to_string()),
                    many => {
                        let listed = many
                            .iter()
                            .map(|meta| {
                                format!(
                                    "  {}  {}",
                                    meta.session_id,
                                    meta.ai_title.as_deref().unwrap_or("(untitled)")
                                )
                            })
                            .collect::<Vec<_>>()
                            .join("\n");
                        Err(format!(
                            "'{requested}' matches several sessions:\n{listed}\nUse the exact id."
                        ))
                    }
                }
            }
            Some(requested) => Ok(requested.to_string()),
            None => {
                codape_session::session_resume::latest_session_id(&self.host.cwd).ok_or_else(|| {
                    "No previous sessions found in .codape/transcripts for this workspace."
                        .to_string()
                })
            }
        }
    }

    pub fn resume_tui_session(
        &mut self,
        requested_session: Option<&str>,
        ui_state: &mut codape_ui::state::UiState,
    ) -> std::result::Result<String, String> {
        let session_id = self.resolve_resume_session_id(requested_session)?;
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

    /// Initialize the shared file watcher if the hot-reload feature is on.
    ///
    /// Returns the watcher as well as its receiver: dropping the watcher stops
    /// `notify` (and drops the sender), so the session must keep it alive for
    /// the receiver to ever see a change.
    ///
    /// The watcher is created even when neither settings file exists, so a
    /// path a hook asks for later can still be added. `run_tui` drains the
    /// receiver; a headless run starts its own watcher for the turn.
    #[cfg(feature = "hot-reload")]
    pub fn init_config_watcher(
        cwd: &str,
    ) -> (
        Option<HookFileWatcher>,
        Option<mpsc::UnboundedReceiver<FileChangeBatch>>,
    ) {
        match HookFileWatcher::new(&default_settings_paths(cwd)) {
            Ok((watcher, rx)) => (Some(watcher), Some(rx)),
            Err(e) => {
                tracing::warn!("Failed to initialize config watcher: {e}");
                (None, None)
            }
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

    /// Start a watcher and firing task for the duration of a headless turn.
    ///
    /// `SessionStart` is fired first so a `watchPaths` result is known before
    /// the watcher starts; the lazy call inside the turn is then a no-op. The
    /// task holds a clone of the engine's executor, so firing does not need
    /// the engine the turn is using.
    #[cfg(feature = "hot-reload")]
    pub async fn spawn_headless_file_watcher(&mut self) -> Option<HeadlessHookWatcher> {
        let engine = self.host.session.engine.as_mut()?;
        engine.ensure_session_started().await;

        let hooks = engine.hook_executor();
        let session_id = engine.session().session_id.to_string();
        let mut paths = default_settings_paths(&self.host.cwd);
        paths.extend(
            engine
                .watch_paths()
                .into_iter()
                .map(std::path::PathBuf::from),
        );

        let (watcher, mut rx) = match HookFileWatcher::new(&paths) {
            Ok(pair) => pair,
            Err(error) => {
                tracing::warn!(%error, "headless FileChanged watcher was not started");
                return None;
            }
        };
        let task = tokio::spawn(async move {
            while let Some(batch) = rx.recv().await {
                fire_file_changed_batch(hooks.as_ref(), &session_id, &batch).await;
            }
        });
        Some(HeadlessHookWatcher {
            watcher: Some(watcher),
            task,
        })
    }
}
