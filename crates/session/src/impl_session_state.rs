//! Session identity, persistence and resume — the state half.
//!
//! `impl SessionHost`. The methods that write prompt history, the command
//! history, the config watcher or a `UiState` stay in the CLI.

use crate::host_structs::SessionHost;
use crate::session_lifecycle::{
    FileChangeBatch, HeadlessHookWatcher, HookFileWatcher, SnapshotJob, TranscriptSink, Writer,
    default_settings_paths, fire_file_changed_batch,
};
use codape_core::types::Message;
use tokio::sync::mpsc;

impl SessionHost {
    pub fn current_session_id(&self) -> Option<String> {
        self.session
            .engine
            .as_ref()
            .map(|engine| engine.session().session_id.to_string())
    }

    pub fn current_session_title(&self) -> Option<String> {
        self.session
            .engine
            .as_ref()
            .and_then(|engine| engine.session().title.clone())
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
        let store = codape_core::JobStore::new(&self.cwd);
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

    /// Hand the transcript off to its writer thread.
    ///
    /// The session history normally only grows, so the usual case appends just
    /// the messages the file does not have yet. Anything that shrinks it
    /// (compaction, rewind, a different session) is sent as a rewrite: an
    /// append would leave behind a tail the session no longer has.
    pub fn persist_transcript(&self, session_id: &str, messages: &[Message]) {
        let dir = crate::session_resume::transcript_dir(&self.cwd);
        let mut slot = self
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
        if self.options.no_persistence {
            return;
        }
        let session_id = session_id
            .map(ToString::to_string)
            .or_else(|| self.current_session_id());
        if let Some(session_id) = session_id
            && let Err(err) = crate::session_resume::remove_snapshot(&self.cwd, &session_id)
        {
            tracing::warn!("Failed to remove interactive snapshot for {session_id}: {err}");
        }
        // The writer would otherwise keep appending into the file this just
        // removed. Dropping the sink joins the thread, so anything already
        // queued lands before `/clear` reports success — exactly what a person
        // asking to clear expects to be gone.
        if let Ok(mut slot) = self.transcript.lock() {
            *slot = None;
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
                if !crate::session_resume::transcript_dir(&self.cwd)
                    .join(format!("{requested}.jsonl"))
                    .exists() =>
            {
                let matches = crate::session_resume::search_sessions(&self.cwd, requested, 5);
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
            None => crate::session_resume::latest_session_id(&self.cwd).ok_or_else(|| {
                "No previous sessions found in .codape/transcripts for this workspace.".to_string()
            }),
        }
    }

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

    pub async fn spawn_headless_file_watcher(&mut self) -> Option<HeadlessHookWatcher> {
        let engine = self.session.engine.as_mut()?;
        engine.ensure_session_started().await;

        let hooks = engine.hook_executor();
        let session_id = engine.session().session_id.to_string();
        let mut paths = default_settings_paths(&self.cwd);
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
