//! Firing hooks: the lifecycle points a session passes through, the stop
//! hooks, the turn-end hook, and the elicitation request that asks the
//! person a question mid-turn.
//!
//! Split out of the engine monolith (§6.5).

use super::{
    ElicitationResult, EngineEvent, HookFireResult, QueryEngine, ResolvedElicitation, TurnRuntime,
    TurnState, hook_events,
};

impl QueryEngine {
    /// Handle an elicitation request using the configured elicitation handler.
    ///
    /// Transitions the turn to `AwaitElicitation`, sends the elicitation via
    /// the handler, and stores the response.
    pub(super) async fn handle_elicitation(
        &self,
        turn: &mut TurnRuntime,
        request_id: String,
        message: String,
    ) -> ElicitationResult {
        turn.transition_to(TurnState::AwaitElicitation);

        // Emit elicitation event
        let _ = self.event_tx.send(EngineEvent::ElicitationRequest {
            id: request_id.clone(),
            message: message.clone(),
        });

        // The `Elicitation` hook runs with the question, before it is asked.
        let mut ctx = std::collections::HashMap::new();
        ctx.insert("elicitation_id".to_string(), request_id.clone());
        ctx.insert("message".to_string(), message.clone());
        let hook_result = self
            .fire_hook(hook_events::ELICITATION, &request_id, &ctx)
            .await;
        if !hook_result.errors.is_empty() {
            tracing::warn!("Elicitation hook errors: {:?}", hook_result.errors);
        }

        // Use the elicitation handler
        let question = crate::elicitation::ElicitationQuestion {
            question: message,
            header: "Query".into(),
            options: vec![
                crate::elicitation::ElicitationOption {
                    label: "Continue".into(),
                    description: "Proceed with the current approach".into(),
                },
                crate::elicitation::ElicitationOption {
                    label: "Clarify".into(),
                    description: "Provide additional clarification".into(),
                },
            ],
            multi_select: false,
        };

        let result = self.elicitation_handler.request(vec![question]).await;

        // The `ElicitationResult` hook sees what came back, before it is
        // stored on the turn.
        let mut ctx = std::collections::HashMap::new();
        ctx.insert("elicitation_id".to_string(), request_id.clone());
        ctx.insert(
            "outcome".to_string(),
            match &result {
                ElicitationResult::Responded(_) => "responded",
                ElicitationResult::Cancelled => "cancelled",
                ElicitationResult::TimedOut => "timed_out",
            }
            .to_string(),
        );
        if let ElicitationResult::Responded(resp) = &result
            && let Some(answer) = resp
                .other_text
                .clone()
                .or_else(|| resp.selected.first().cloned())
        {
            ctx.insert("response".to_string(), answer);
        }
        let hook_result = self
            .fire_hook(hook_events::ELICITATION_RESULT, &request_id, &ctx)
            .await;
        if !hook_result.errors.is_empty() {
            tracing::warn!("ElicitationResult hook errors: {:?}", hook_result.errors);
        }

        // Store the response
        match &result {
            ElicitationResult::Responded(resp) => {
                turn.pending_elicitation = Some(ResolvedElicitation {
                    request_id,
                    response: resp
                        .other_text
                        .clone()
                        .or_else(|| resp.selected.first().cloned()),
                });
            }
            ElicitationResult::Cancelled | ElicitationResult::TimedOut => {
                turn.pending_elicitation = Some(ResolvedElicitation {
                    request_id,
                    response: None,
                });
            }
        }

        result
    }

    /// Fire a hook event and return the result.
    pub(super) async fn fire_hook(
        &self,
        event_name: &str,
        input: &str,
        context: &std::collections::HashMap<String, String>,
    ) -> HookFireResult {
        let result = self.hooks.fire_hook(event_name, input, context).await;
        // A mod's UI is a snapshot the host can render without the runtime.
        // Only a non-empty tree is worth an event; an empty one would make
        // every ordinary hook look like it wanted to draw something.
        if !result.ui.is_empty() {
            let _ = self.event_tx.send(EngineEvent::ModUi(result.ui.clone()));
        }
        // Panels are a different contract: the host keeps them, so a call that
        // asked for a change must be reported even when it drew no block.
        if !result.panel_updates.is_empty() {
            let _ = self
                .event_tx
                .send(EngineEvent::ModPanel(result.panel_updates.clone()));
        }
        result
    }

    /// Fire a lifecycle hook on behalf of the session that owns this engine.
    ///
    /// Some lifecycle events are not part of a turn. The REPL owns their
    /// triggers — `/init` is the product's setup action, and the settings
    /// watcher reports files that changed — but only the engine owns the hook
    /// executor. This is the supported bridge: the caller passes the event's
    /// wire name (from `HookEvent::as_str`) plus the input and context the
    /// hook should see, and receives the same aggregate the engine's own
    /// firing sites read.
    pub async fn fire_lifecycle_hook(
        &self,
        event_name: &str,
        input: &str,
        context: &std::collections::HashMap<String, String>,
    ) -> HookFireResult {
        self.fire_hook(event_name, input, context).await
    }

    /// Run the stop hooks, and enter the state that names them.
    ///
    /// `TurnState::StopHooks` was declared and never entered, and `Stop` was
    /// one of the hook events nothing fired — the same gap seen from two
    /// sides. The state is real now, and the hook fires in it: this is the
    /// last point at which a hook can say something about the turn before it
    /// is closed.
    pub(super) async fn run_stop_hooks(
        &self,
        turn: &mut TurnRuntime,
        turn_number: u32,
        stop_reason: &str,
    ) {
        turn.transition_to(TurnState::StopHooks);

        let mut ctx = std::collections::HashMap::new();
        ctx.insert("turn_number".to_string(), turn_number.to_string());
        ctx.insert("stop_reason".to_string(), stop_reason.to_string());
        let result = self
            .fire_hook(hook_events::STOP, &format!("turn_{turn_number}"), &ctx)
            .await;
        if !result.errors.is_empty() {
            tracing::warn!("Stop hook errors: {:?}", result.errors);
        }
    }

    /// Fire the TurnEnd hook.
    pub(super) async fn fire_turn_end_hook(
        &self,
        turn_number: u32,
        stop_reason: &str,
    ) -> HookFireResult {
        let mut ctx = std::collections::HashMap::new();
        ctx.insert("turn_number".to_string(), turn_number.to_string());
        ctx.insert("stop_reason".to_string(), stop_reason.to_string());
        self.fire_hook(hook_events::TURN_END, &format!("turn_{turn_number}"), &ctx)
            .await
    }

    /// Fire `SessionStart`, once, before the session's first turn.
    ///
    /// The engine has no explicit "the session begins" call — a session is
    /// this engine plus the prompts submitted to it — so the first turn is the
    /// earliest honest point at which a session hook can run. Its partner,
    /// `SessionEnd`, has no such problem: it runs when the session is over,
    /// which a host knows before it returns.
    pub(super) async fn fire_session_start_hook(&mut self) {
        if self.session_started {
            return;
        }
        self.session_started = true;
        let session_id = self.session.session_id.to_string();
        let mut ctx = std::collections::HashMap::new();
        ctx.insert("session_id".to_string(), session_id.clone());
        ctx.insert("cwd".to_string(), self.session.cwd.display().to_string());
        let result = self
            .fire_hook(hook_events::SESSION_START, &session_id, &ctx)
            .await;
        if !result.errors.is_empty() {
            tracing::warn!("SessionStart hook errors: {:?}", result.errors);
        }
        self.session_watch_paths.extend(result.watch_paths);
        let mut seen = std::collections::HashSet::new();
        self.session_watch_paths
            .retain(|path| seen.insert(path.clone()));
    }

    /// Fire `SessionStart` now, before the first turn.
    ///
    /// The engine fires it lazily on the first turn. A workload that must
    /// know the hook's `watchPaths` before that turn starts — the headless
    /// `FileChanged` watcher — calls this explicitly; the lazy call then
    /// becomes a no-op. Firing twice is not observable because of the
    /// `session_started` latch.
    pub async fn ensure_session_started(&mut self) {
        self.fire_session_start_hook().await;
    }

    /// Fire `SessionEnd`, once, when the session is over.
    ///
    /// This is the only hook that runs after the last turn, so it is where a
    /// session-wide record is written. `reason` says how the session closed —
    /// `completed`, `interrupted`, `error` — because a hook that files a run
    /// needs to tell a finished session from an abandoned one.
    ///
    /// Closing from several places is the point: the interactive exit, a
    /// headless run's last turn, and an interrupt all call this, and the
    /// `session_ended` latch makes the second and later calls no-ops. Without
    /// that, a hook that appends a record would write one per close path.
    pub async fn fire_session_end_hook(&self, reason: &str) {
        if self
            .session_ended
            .swap(true, std::sync::atomic::Ordering::SeqCst)
        {
            return;
        }
        let session_id = self.session.session_id.to_string();
        let mut ctx = std::collections::HashMap::new();
        ctx.insert("session_id".to_string(), session_id.clone());
        ctx.insert("cwd".to_string(), self.session.cwd.display().to_string());
        ctx.insert("reason".to_string(), reason.to_string());
        ctx.insert("turns".to_string(), self.current_turn().to_string());
        // The reason is also the hook's `input`, because that is the only
        // free-form field a `command` hook receives on stdin — exactly how
        // `SessionStart` passes its session id. A hook that files a run reads
        // it from there; `turns` and `cwd` stay in the context map, which the
        // executor and an embedder can see.
        let result = self.fire_hook(hook_events::SESSION_END, reason, &ctx).await;
        if !result.errors.is_empty() {
            tracing::warn!("SessionEnd hook errors: {:?}", result.errors);
        }
    }
}
