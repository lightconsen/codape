//! Background work: requests, submit options, sub-agent and memory tasks.
//!
//! `impl SessionHost`. The three methods that drive the terminal's status
//! (trigger, compact, spawn-by-kind) stay in the CLI.

use crate::host_structs::SessionHost;
use crate::session_lifecycle::{BackgroundTask, BackgroundTaskResult};
use codape_agents::manager::ParentContextSnapshot;
use codape_core::api_client::ApiClient;
use codape_core::engine::QueryEngine;
use codape_core::engine::SubmitOptions;
use codape_core::orchestrator::{BackgroundFeatureKind, BackgroundFeatureRequest};
use codape_core::query_profiles::{ModelProfile, QueryKind, QueryRequest};
use codape_core::tool_executor::ToolExecutor;
use codape_core::types::Message;
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

impl SessionHost {
    pub fn build_query_request_for_main_agent(&self) -> QueryRequest {
        QueryRequest {
            kind: QueryKind::MainAgent,
            user_prompt: String::new(), // filled at submit time
            // If override is set, it replaces the base prompt; otherwise None
            custom_system_prompt: self.session.effects.override_system_prompt.clone(),
            append_system_prompt: self.composed_append_prompt(),
            prompt_profile: self
                .session
                .effects
                .prompt_profiles
                .last()
                .copied()
                .unwrap_or_default(),
            allowed_tools: self.session.effects.allowed_tools_override.clone(),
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
        let mut options = if let Some(ref orchestrator) = self.session.orchestrator {
            orchestrator.build_submit_options(&request)
        } else {
            // Fallback when no orchestrator is available
            let mut opts = SubmitOptions::default();
            if let Some(ref override_prompt) = self.session.effects.override_system_prompt {
                // Override takes precedence over profile-based composition
                opts.custom_system_prompt = Some(override_prompt.clone());
            } else if !self.session.effects.prompt_profiles.is_empty() {
                opts.custom_system_prompt =
                    Some(codape_core::prompts::compose_system_prompt_for_profiles(
                        &self.session.effects.prompt_profiles,
                    ));
            }
            if let Some(prompt) = self.composed_append_prompt() {
                opts.append_system_prompt = Some(prompt);
            }
            if let Some(ref tools) = self.session.effects.allowed_tools_override {
                opts.allowed_tools_override = Some(tools.clone());
            } else if let Some(default_tools) =
                codape_core::prompts::default_allowed_tools_for_profiles(
                    &self.session.effects.prompt_profiles,
                )
            {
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
        let adverts = codape_plugins::skills::render_skill_adverts(&self.skills);
        if !adverts.is_empty() {
            options.append_system_prompt = Some(match options.append_system_prompt.take() {
                Some(existing) => format!("{existing}\n\n{adverts}"),
                None => adverts,
            });
        }

        // REPL-specific: extra context from commands is not part of QueryRequest
        if !self.session.effects.extra_context.is_empty() {
            options.replay_user_messages = Some(
                self.session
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
        if !self.session.effects.pending_images.is_empty() {
            options.attached_images = std::mem::take(&mut self.session.effects.pending_images);
        }

        // Apply CLI flag overrides
        if let Some(ref schema) = self.options.json_schema {
            let schema_val: Result<serde_json::Value, _> =
                serde_json::from_str::<serde_json::Value>(schema).or_else(|_| {
                    let contents = std::fs::read_to_string(schema)
                        .map_err(|_| serde_json::from_str::<serde_json::Value>("").unwrap_err())?;
                    serde_json::from_str(&contents)
                });
            if let Ok(val) = schema_val {
                options.json_schema = Some(val.clone());
                // Configure the engine's structured output validator
                if let Some(ref mut engine) = self.session.engine {
                    engine.set_structured_output(val);
                }
            }
        }
        if let Some(budget_usd) = self.options.max_budget_usd
            && budget_usd > 0.0
        {
            // The ceiling is enforced in dollars, against the metered total
            // (`CostTracker::known_total_cost`), priced at each model's real
            // rates. The old conversion to a $3/M output-token budget both
            // mispriced it by an order of magnitude and — through the
            // compact-on-exhaustion loop — could not stop the run at all.
            options.max_budget_usd = budget_usd;
        }
        if let Some(turns) = self.options.max_turns {
            options.max_turns = turns;
        }
        if let Some((started, budget)) = self.options.time_budget
            && let Some(ref mut engine) = self.session.engine
        {
            engine.set_time_budget(started, budget);
        }
        // Hand the engine the same paths the end-of-run artifact guard checks,
        // so the model is reminded at the budget milestones instead of only
        // after the budget is spent.
        if !self.options.require_artifacts.is_empty()
            && let Some(ref mut engine) = self.session.engine
        {
            engine.set_required_artifacts(self.options.require_artifacts.clone());
        }
        options.include_partial_messages = self.options.include_partial_messages;
        // In the interactive REPL, assistant clarification questions should stay in the
        // transcript as normal messages. The engine's fallback elicitation prompt writes to
        // stderr/stdin directly, which breaks the TUI and duplicates the normal next-turn flow.
        options.handle_elicitation = false;

        // Refresh the snapshot the Agent tool reads when it forks a
        // sub-agent. This runs immediately before the turn is submitted, so a
        // delegation inside the turn reuses the parent's prefix as it was
        // when the turn began.
        if let Some(ref engine) = self.session.engine {
            let messages: Vec<serde_json::Value> = engine
                .session()
                .messages
                .iter()
                .filter_map(|message| serde_json::to_value(message).ok())
                .collect();
            let tool_names = self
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
                self.model.current.0.clone(),
                options.custom_system_prompt.clone().unwrap_or_default(),
                tool_names,
            );
            *self.agents.parent_snapshot.lock().unwrap() = Some(snapshot);
        }

        options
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

        self.background.tasks.push(BackgroundTask {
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
        for task in &self.background.tasks {
            task.cancel_token.cancel();
            tracing::info!("Cancelled background task: {} ({:?})", task.id, task.kind);
        }
        self.background.tasks.clear();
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
        self.background
            .tasks
            .retain(|t| !t.cancel_token.is_cancelled());
    }

    /// Poll for completed background task results and return them.
    pub fn poll_background_results(&mut self) -> Vec<BackgroundTaskResult> {
        let mut results = Vec::new();
        if let Some(ref mut rx) = self.background.results_rx {
            while let Ok(result) = rx.try_recv() {
                results.push(result);
            }
        }
        results
    }

    /// Run agent generation synchronously and return the result.
    pub async fn run_agent_generation(&self, description: &str) -> String {
        let Some(ref client) = self.session.api_client else {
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

    /// Compact context in non-TUI mode.
    pub fn compact_context_non_tui(&mut self) -> String {
        let Some(ref mut engine) = self.session.engine else {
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

    pub fn composed_append_prompt(&self) -> Option<String> {
        let parts = [
            self.session.effects.append_system_prompt.as_deref(),
            self.session.effects.output_style_text.as_deref(),
            self.session.effects.system_note.as_deref(),
        ]
        .into_iter()
        .flatten();
        let mut composed: Option<String> = None;
        for part in parts {
            match composed.as_mut() {
                Some(text) => {
                    text.push_str("\n\n");
                    text.push_str(part);
                }
                None => composed = Some(part.to_string()),
            }
        }
        composed
    }
}
