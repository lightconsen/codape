//! What the loop builds and launches besides the visible turn: the query
//! and submission options for the main agent, the background features
//! (memory update/extraction, agent generation) and their task plumbing,
//! the permission-class install, and compaction in both modes.
//! Split out of the REPL monolith (6.5).

use std::sync::Arc;

use codape_core::orchestrator::{
    BackgroundFeatureKind, BackgroundFeatureRequest, background_feature_label,
};

use codape_memory::ai_workflow;
use tokio_util::sync::CancellationToken;

use super::ui_actions::restore_transcript_messages;
use codape_session::session_lifecycle::{BackgroundTask, BackgroundTaskResult};

impl super::ReplLoop {
    /// Trigger background features after a successful turn.
    ///
    /// Tasks are tracked in `self.host.background.tasks` with cancellation tokens.
    /// Results are delivered asynchronously via `self.host.background.results_rx`.
    pub fn trigger_background_features(&mut self, _user_prompt: &str) {
        let client = match &self.host.session.api_client {
            Some(c) => c.clone_box(),
            None => return,
        };
        let tx = match &self.host.background.results_tx {
            Some(t) => t.clone(),
            None => return,
        };

        self.host.cleanup_finished_background_tasks();

        // Trigger prompt suggestions after the user has sent a few messages
        if self.history.len() >= 3 && self.history.len().is_multiple_of(5) {
            let conversation_summary = self
                .history
                .iter()
                .rev()
                .take(5)
                .cloned()
                .collect::<Vec<_>>()
                .join("\n");
            let request = BackgroundFeatureRequest {
                kind: BackgroundFeatureKind::PromptSuggestion,
                system_prompt: "You are a prompt suggestion assistant.".into(),
                user_prompt: format!(
                    "Suggest 1-2 brief follow-up prompts based on this conversation context.\n\
                     Recent messages:\n{conversation_summary}\n\
                     Return only the suggestions, one per line."
                ),
                parent_context: None,
                allowed_tools: None,
                max_tokens: 128,
                writable: false,
            };
            self.host.spawn_background_task(
                "prompt_suggestion",
                BackgroundFeatureKind::PromptSuggestion,
                client,
                request,
                tx,
            );
        }
    }

    /// Compact the session context by truncating older messages.
    /// Keeps the first user message and the most recent 3 turns.
    pub fn compact_context(&mut self, ui_state: &mut codape_ui::state::UiState) -> String {
        let Some(engine) = self.host.session.engine.as_mut() else {
            return "No engine configured.".into();
        };
        let result = engine.compact_session_messages(3);
        if result.tokens_removed == 0 {
            return "Context is already compact.".into();
        }
        // Sync UI message list: rebuild from compacted messages
        restore_transcript_messages(ui_state, &result.messages);
        self.persist_interactive_snapshot(ui_state);
        format!(
            "Context compacted: {} tokens removed, {} messages remaining.",
            result.tokens_removed,
            result.messages.len()
        )
    }

    /// Handle a completed session-memory-update result (no-op: already persisted in task).
    pub const fn handle_memory_update_result(_result: &BackgroundTaskResult) {}

    /// Handle a completed memory-extraction result (no-op: already persisted in task).
    pub const fn handle_memory_extraction_result(_result: &BackgroundTaskResult) {}

    /// Spawn a background feature by kind with a sensible default request.
    pub fn spawn_background_feature_by_kind(
        &mut self,
        kind: BackgroundFeatureKind,
        user_prompt: String,
    ) -> String {
        let client = match &self.host.session.api_client {
            Some(c) => c.clone_box(),
            None => return "No API client configured.".into(),
        };
        let tx = match &self.host.background.results_tx {
            Some(t) => t.clone(),
            None => return "Background task channel not available.".into(),
        };

        self.host.cleanup_finished_background_tasks();

        let (system_prompt, max_tokens) = match kind {
            BackgroundFeatureKind::AgentSummary => (
                "You are a sub-agent summarizer. Produce a concise summary of recent activity."
                    .into(),
                256,
            ),
            BackgroundFeatureKind::AwaySummary => (
                "You are a session summarizer. Summarize what happened while the user was away."
                    .into(),
                256,
            ),
            BackgroundFeatureKind::MagicDocs => (
                "You are a documentation generator. Produce concise code documentation.".into(),
                1024,
            ),
            BackgroundFeatureKind::CodebaseOverview => (
                "You are a codebase analyst. Produce a high-level overview of the project.".into(),
                1024,
            ),
            BackgroundFeatureKind::ReadmeGeneration => (
                "You are a README generator. Produce a project README in Markdown.".into(),
                2048,
            ),
            BackgroundFeatureKind::SessionMemoryUpdate => (
                "You are a memory manager. Update session memory based on recent conversation."
                    .into(),
                512,
            ),
            BackgroundFeatureKind::MemoryExtraction => (
                "You are a memory extractor. Identify long-term memories from this session.".into(),
                512,
            ),
            BackgroundFeatureKind::PromptSuggestion => {
                ("You are a prompt suggestion assistant.".into(), 128)
            }
            BackgroundFeatureKind::NextActionSuggestion => (
                "You are a task planner. Suggest the next best action.".into(),
                128,
            ),
            BackgroundFeatureKind::TeamStatus => ("You are a team status aggregator.".into(), 256),
        };

        let parent_context = if self.history.len() >= 3 {
            Some(
                self.history
                    .iter()
                    .rev()
                    .take(5)
                    .cloned()
                    .collect::<Vec<_>>()
                    .join("\n"),
            )
        } else {
            None
        };

        let request = BackgroundFeatureRequest {
            kind,
            system_prompt,
            user_prompt,
            parent_context,
            allowed_tools: None,
            max_tokens,
            writable: matches!(
                kind,
                BackgroundFeatureKind::SessionMemoryUpdate
                    | BackgroundFeatureKind::MemoryExtraction
            ),
        };

        let id = format!(
            "{}_{}",
            background_feature_label(kind),
            self.host.background.tasks.len()
        );
        self.host
            .spawn_background_task(&id, kind, client, request, tx);
        format!("Background task started: {id}")
    }

    /// Spawn a background task that updates session memory via ai_workflow.
    pub fn spawn_memory_update_task(&mut self) -> String {
        let client = match &self.host.session.api_client {
            Some(c) => c.clone_box(),
            None => return "No API client configured.".into(),
        };
        let tx = match &self.host.background.results_tx {
            Some(t) => t.clone(),
            None => return "Background task channel not available.".into(),
        };
        let store = match &self.host.memory.session_store {
            Some(s) => Arc::clone(s),
            None => return "Session memory store not available.".into(),
        };
        let Some(session_id) = self.host.memory.session_id else {
            return "Session ID not available.".into();
        };
        let conversation = self
            .history
            .iter()
            .rev()
            .take(10)
            .cloned()
            .collect::<Vec<_>>()
            .join("\n");
        let current_memory = store
            .get_facts(session_id)
            .into_iter()
            .map(|f| f.fact)
            .collect::<Vec<_>>()
            .join("\n");

        self.host.cleanup_finished_background_tasks();
        let task_id = format!("memory_update_{}", self.host.background.tasks.len());
        let cancel_token = CancellationToken::new();
        let task_cancel = cancel_token.clone();
        self.host.background.tasks.push(BackgroundTask {
            id: task_id.clone(),
            kind: BackgroundFeatureKind::SessionMemoryUpdate,
            cancel_token,
        });

        let task_id_clone = task_id.clone();
        tokio::spawn(async move {
            let result = tokio::select! {
                biased;
                () = task_cancel.cancelled() => {
                    Err(codape_core::orchestrator::OrchestratorError::Config(
                        "Cancelled by user".into()
                    ))
                }
                res = ai_workflow::update_session_memory_ai(
                    client.as_ref(), &store, session_id, &current_memory, &conversation
                ) => res.map_err(|e| codape_core::orchestrator::OrchestratorError::Config(e.to_string())),
            };
            let (success, content) = match result {
                Ok(text) => (true, text),
                Err(e) => (false, e.to_string()),
            };
            let _ = tx.send(BackgroundTaskResult {
                id: task_id_clone,
                kind: BackgroundFeatureKind::SessionMemoryUpdate,
                success,
                content,
            });
        });
        format!("Background task started: {task_id}")
    }

    /// Spawn a background task that extracts long-term memories via ai_workflow.
    pub fn spawn_memory_extraction_task(&mut self) -> String {
        let client = match &self.host.session.api_client {
            Some(c) => c.clone_box(),
            None => return "No API client configured.".into(),
        };
        let tx = match &self.host.background.results_tx {
            Some(t) => t.clone(),
            None => return "Background task channel not available.".into(),
        };
        let store = match &self.host.memory.long_term {
            Some(s) => Arc::clone(s),
            None => return "Long-term memory store not available.".into(),
        };
        let conversation = self
            .history
            .iter()
            .rev()
            .take(10)
            .cloned()
            .collect::<Vec<_>>()
            .join("\n");

        self.host.cleanup_finished_background_tasks();
        let task_id = format!("memory_extraction_{}", self.host.background.tasks.len());
        let cancel_token = CancellationToken::new();
        let task_cancel = cancel_token.clone();
        self.host.background.tasks.push(BackgroundTask {
            id: task_id.clone(),
            kind: BackgroundFeatureKind::MemoryExtraction,
            cancel_token,
        });

        let task_id_clone = task_id.clone();
        tokio::spawn(async move {
            let result = tokio::select! {
                biased;
                () = task_cancel.cancelled() => {
                    Err(codape_core::orchestrator::OrchestratorError::Config(
                        "Cancelled by user".into()
                    ))
                }
                res = ai_workflow::extract_long_term_memories_ai(
                    client.as_ref(), &store, &conversation
                ) => res.map_err(|e| codape_core::orchestrator::OrchestratorError::Config(e.to_string())),
            };
            let (success, content) = match result {
                Ok(topics) => (true, topics.join(", ")),
                Err(e) => (false, e.to_string()),
            };
            let _ = tx.send(BackgroundTaskResult {
                id: task_id_clone,
                kind: BackgroundFeatureKind::MemoryExtraction,
                success,
                content,
            });
        });
        format!("Background task started: {task_id}")
    }
}
