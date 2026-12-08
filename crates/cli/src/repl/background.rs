//! What the loop builds and launches besides the visible turn: the query
//! and submission options for the main agent, the background features
//! (memory update/extraction, agent generation) and their task plumbing,
//! the permission-class install, and compaction in both modes.
//! Split out of the REPL monolith (6.5).

use std::collections::HashMap;
use std::sync::Arc;

use codape_agents::manager::ParentContextSnapshot;
use codape_core::api_client::ApiClient;
use codape_core::engine::{QueryEngine, SubmitOptions};
use codape_core::orchestrator::{
    BackgroundFeatureKind, BackgroundFeatureRequest, background_feature_label,
};
use codape_core::prompts;
use codape_core::query_profiles::{ModelProfile, QueryKind, QueryRequest};
use codape_core::tool_executor::ToolExecutor as _;
use codape_core::types::Message;
use codape_memory::ai_workflow;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use super::ui_actions::restore_transcript_messages;
use codape_session::session_lifecycle::{BackgroundTask, BackgroundTaskResult};

impl super::ReplLoop {
    pub fn build_query_request_for_main_agent(&self) -> QueryRequest {
        QueryRequest {
            kind: QueryKind::MainAgent,
            user_prompt: String::new(), // filled at submit time
            // If override is set, it replaces the base prompt; otherwise None
            custom_system_prompt: self.host.session.effects.override_system_prompt.clone(),
            append_system_prompt: self.composed_append_prompt(),
            prompt_profile: self
                .host
                .session
                .effects
                .prompt_profiles
                .last()
                .copied()
                .unwrap_or_default(),
            allowed_tools: self.host.session.effects.allowed_tools_override.clone(),
            model_profile: ModelProfile::Main,
            inherit_session: true,
            stream: true,
            max_tokens: QueryEngine::DEFAULT_MAX_TOKENS,
            agent_id: None,
            provider_hints: HashMap::new(),
        }
    }

    /// Build SubmitOptions incorporating active command effects.
    ///
    /// Routes through the Orchestrator so that prompt profiles, model selection,
    /// and tool whitelists are applied consistently with side/forked queries.
    pub fn build_submit_options(&mut self) -> SubmitOptions {
        let request = self.build_query_request_for_main_agent();
        let mut options = if let Some(ref orchestrator) = self.host.session.orchestrator {
            orchestrator.build_submit_options(&request)
        } else {
            // Fallback when no orchestrator is available
            let mut opts = SubmitOptions::default();
            if let Some(ref override_prompt) = self.host.session.effects.override_system_prompt {
                // Override takes precedence over profile-based composition
                opts.custom_system_prompt = Some(override_prompt.clone());
            } else if !self.host.session.effects.prompt_profiles.is_empty() {
                opts.custom_system_prompt = Some(prompts::compose_system_prompt_for_profiles(
                    &self.host.session.effects.prompt_profiles,
                ));
            }
            if let Some(prompt) = self.composed_append_prompt() {
                opts.append_system_prompt = Some(prompt);
            }
            if let Some(ref tools) = self.host.session.effects.allowed_tools_override {
                opts.allowed_tools_override = Some(tools.clone());
            } else if let Some(default_tools) = prompts::default_allowed_tools_for_profiles(
                &self.host.session.effects.prompt_profiles,
            ) {
                opts.allowed_tools_override = Some(default_tools);
            }
            opts
        };

        // Name the skills this session found. The advert rides on the
        // per-turn append rather than on `SessionEffects` because it answers
        // "what did this session discover", which is not session state, and so
        // a skill found at startup still reaches a turn submitted through the
        // orchestrator path. `render_skill_adverts` returns an empty string
        // when there is nothing to say, which leaves the prompt untouched.
        let adverts = codape_plugins::skills::render_skill_adverts(&self.host.skills);
        if !adverts.is_empty() {
            options.append_system_prompt = Some(match options.append_system_prompt.take() {
                Some(existing) => format!("{existing}\n\n{adverts}"),
                None => adverts,
            });
        }

        // REPL-specific: extra context from commands is not part of QueryRequest
        if !self.host.session.effects.extra_context.is_empty() {
            options.replay_user_messages = Some(
                self.host
                    .session
                    .effects
                    .extra_context
                    .iter()
                    .map(|ctx| Message::user(format!("Additional context: {ctx}")))
                    .collect(),
            );
        }

        // An image belongs to the turn it was attached for. Draining here
        // means a retry after a failure does not silently send it twice, and
        // a later unrelated prompt does not carry a stale screenshot.
        if !self.host.session.effects.pending_images.is_empty() {
            options.attached_images = std::mem::take(&mut self.host.session.effects.pending_images);
        }

        // Apply CLI flag overrides
        if let Some(ref schema) = self.host.options.json_schema {
            let schema_val: Result<serde_json::Value, _> =
                serde_json::from_str::<serde_json::Value>(schema).or_else(|_| {
                    let contents = std::fs::read_to_string(schema)
                        .map_err(|_| serde_json::from_str::<serde_json::Value>("").unwrap_err())?;
                    serde_json::from_str(&contents)
                });
            if let Ok(val) = schema_val {
                options.json_schema = Some(val.clone());
                // Configure the engine's structured output validator
                if let Some(ref mut engine) = self.host.session.engine {
                    engine.set_structured_output(val);
                }
            }
        }
        if let Some(budget_usd) = self.host.options.max_budget_usd
            && budget_usd > 0.0
        {
            // The ceiling is enforced in dollars, against the metered total
            // (`CostTracker::known_total_cost`), priced at each model's real
            // rates. The old conversion to a $3/M output-token budget both
            // mispriced it by an order of magnitude and — through the
            // compact-on-exhaustion loop — could not stop the run at all.
            options.max_budget_usd = budget_usd;
        }
        if let Some(turns) = self.host.options.max_turns {
            options.max_turns = turns;
        }
        if let Some((started, budget)) = self.host.options.time_budget
            && let Some(ref mut engine) = self.host.session.engine
        {
            engine.set_time_budget(started, budget);
        }
        // Hand the engine the same paths the end-of-run artifact guard checks,
        // so the model is reminded at the budget milestones instead of only
        // after the budget is spent.
        if !self.host.options.require_artifacts.is_empty()
            && let Some(ref mut engine) = self.host.session.engine
        {
            engine.set_required_artifacts(self.host.options.require_artifacts.clone());
        }
        options.include_partial_messages = self.host.options.include_partial_messages;
        // In the interactive REPL, assistant clarification questions should stay in the
        // transcript as normal messages. The engine's fallback elicitation prompt writes to
        // stderr/stdin directly, which breaks the TUI and duplicates the normal next-turn flow.
        options.handle_elicitation = false;

        // Refresh the snapshot the Agent tool reads when it forks a
        // sub-agent. This runs immediately before the turn is submitted, so a
        // delegation inside the turn reuses the parent's prefix as it was
        // when the turn began.
        if let Some(ref engine) = self.host.session.engine {
            let messages: Vec<serde_json::Value> = engine
                .session()
                .messages
                .iter()
                .filter_map(|message| serde_json::to_value(message).ok())
                .collect();
            let tool_names = self
                .host
                .agents
                .dispatcher
                .as_ref()
                .map(|dispatcher| {
                    dispatcher
                        .list_tools()
                        .into_iter()
                        .map(|tool| tool.name)
                        .collect()
                })
                .unwrap_or_default();
            let snapshot = ParentContextSnapshot::new(
                messages,
                self.host.model.current.0.clone(),
                options.custom_system_prompt.clone().unwrap_or_default(),
                tool_names,
            );
            *self.host.agents.parent_snapshot.lock().unwrap() = Some(snapshot);
        }

        options
    }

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

        self.cleanup_finished_background_tasks();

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
            self.spawn_background_task(
                "prompt_suggestion",
                BackgroundFeatureKind::PromptSuggestion,
                client,
                request,
                tx,
            );
        }
    }

    /// Spawn a tracked background task with cancellation support.
    pub fn spawn_background_task(
        &mut self,
        id: &str,
        kind: BackgroundFeatureKind,
        client: Box<dyn ApiClient>,
        request: BackgroundFeatureRequest,
        result_tx: mpsc::UnboundedSender<BackgroundTaskResult>,
    ) {
        let cancel_token = CancellationToken::new();
        let task_id = id.to_string();
        let task_cancel = cancel_token.clone();

        self.host.background.tasks.push(BackgroundTask {
            id: task_id.clone(),
            kind,
            cancel_token,
        });

        tokio::spawn(async move {
            let result = tokio::select! {
                biased;
                () = task_cancel.cancelled() => {
                    Err(codape_core::orchestrator::OrchestratorError::Config(
                        "Cancelled by user".into()
                    ))
                }
                res = codape_core::orchestrator::run_background_feature(
                    client.as_ref(), request
                ) => res,
            };

            let (success, content) = match result {
                Ok(r) => (true, r.content),
                Err(e) => (false, e.to_string()),
            };

            let _ = result_tx.send(BackgroundTaskResult {
                id: task_id,
                kind,
                success,
                content,
            });
        });
    }

    /// Cancel all running background tasks.
    pub fn cancel_background_tasks(&mut self) {
        for task in &self.host.background.tasks {
            task.cancel_token.cancel();
            tracing::info!("Cancelled background task: {} ({:?})", task.id, task.kind);
        }
        self.host.background.tasks.clear();
    }

    /// Remove finished (cancelled or completed) background tasks from tracking.
    /// Install the registry's declared permission classes into a checker.
    pub fn install_permission_classes(
        checker: std::sync::Arc<std::sync::Mutex<codape_core::permissions::PermissionChecker>>,
        registry: &Arc<codape_tools::ToolRegistry>,
    ) {
        checker
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .set_permission_classes(codape_tools::tool_permission_classes(registry));
    }

    pub fn cleanup_finished_background_tasks(&mut self) {
        self.host
            .background
            .tasks
            .retain(|t| !t.cancel_token.is_cancelled());
    }

    /// Poll for completed background task results and return them.
    pub fn poll_background_results(&mut self) -> Vec<BackgroundTaskResult> {
        let mut results = Vec::new();
        if let Some(ref mut rx) = self.host.background.results_rx {
            while let Ok(result) = rx.try_recv() {
                results.push(result);
            }
        }
        results
    }

    /// Run agent generation synchronously and return the result.
    pub async fn run_agent_generation(&self, description: &str) -> String {
        let Some(ref client) = self.host.session.api_client else {
            return "No API client configured.".into();
        };
        match codape_core::prompts::generate_agent(client.as_ref(), description).await {
            Ok(spec) => format!(
                "Agent Generated\n──────────────\nName: {}\nDescription: {}\nModel: {}\nAllowed Tools: {}\n\nSystem Prompt:\n{}",
                spec.name,
                spec.description,
                spec.model_profile,
                spec.allowed_tools
                    .as_ref()
                    .map_or_else(|| "all".into(), |t| t.join(", ")),
                spec.system_prompt
            ),
            Err(e) => format!("Agent generation failed: {e}"),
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

    /// Compact context in non-TUI mode.
    pub fn compact_context_non_tui(&mut self) -> String {
        let Some(ref mut engine) = self.host.session.engine else {
            return "No engine configured.".into();
        };
        let result = engine.compact_session_messages(3);
        if result.tokens_removed == 0 {
            return "Context is already compact.".into();
        }
        format!(
            "Context compacted: {} tokens removed, {} messages remaining.",
            result.tokens_removed,
            result.messages.len()
        )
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

        self.cleanup_finished_background_tasks();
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

        self.cleanup_finished_background_tasks();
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

        self.cleanup_finished_background_tasks();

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
        self.spawn_background_task(&id, kind, client, request, tx);
        format!("Background task started: {id}")
    }
}
