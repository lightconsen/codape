//! The submit pipeline: running a turn to completion, non-streaming and
//! streaming, and everything it touches on the way — the images attached to
//! it, the tools it executes early, the permissions and elevations it waits
//! on, and how it closes a turn it finished or lost.
//!
//! Split out of the engine monolith (§6.5).

use super::{
    Arc, ConfirmationRequest, ConfirmationResponse, DeniedToolCall, EngineEvent, HashMap, Instant,
    InterruptHandle, LoopStep, MAX_UNAVAILABLE_RETRIES, Message, MeteredClient, PendingElevation,
    PendingToolCall, PermissionMode, PermissionResult, QueryEngine, SharedCostTracker,
    StopDisposition, SubmitOptions, TerminalReason, TokenBudget, ToolCall, ToolResult, TurnCounter,
    TurnError, TurnRuntime, TurnState, UsageSummary, classify_stop_reason, hook_events,
    next_loop_step, permission_context_for, session_holds_work, stop_reason_eq, tool_scheduler,
    track_provider_resumes, unavailable_retry_delay,
};

impl QueryEngine {
    /// Append the turn's attached images to the session, right after the user
    /// text they belong to.
    ///
    /// Each image is its own `MessageContent::Image` message so that every
    /// reader of text stays untouched; [`Self::provider_messages`] merges them
    /// back into the user turn. The model sees the text and the pictures as
    /// one message, which is what a screenshot plus "what is wrong here"
    /// means.
    fn attach_turn_images(&mut self, options: &SubmitOptions) {
        for image in &options.attached_images {
            self.session.messages.push(Message {
                role: crate::types::Role::User,
                content: crate::types::MessageContent::Image(image.clone()),
            });
        }
    }

    /// Submit a user message and run the full turn loop.
    ///
    /// This is the main entry point for conversation turns. It will:
    /// 1. Add the user message to the session
    /// 2. Build context (system prompts, memory, etc.)
    /// 3. Send to API and stream response
    /// 4. Execute any tool calls (with permission checks)
    /// 5. Evaluate continuation
    /// 6. Repeat until done or max_turns reached
    pub async fn submit(
        &mut self,
        prompt: String,
        options: SubmitOptions,
    ) -> Result<TerminalReason, String> {
        let budget = if options.task_budget_tokens > 0 {
            let mut budget = TokenBudget::with_defaults();
            budget.thresholds.max_tokens_per_session = options.task_budget_tokens;
            budget
        } else {
            TokenBudget::with_defaults()
        };

        let mut turn = TurnRuntime::new(budget);
        turn.agent_id = options.agent_id.clone();
        turn.transition_observer = self.transition_observer.clone();
        turn.transition_observer = self.transition_observer.clone();
        let mut turn_number = self.current_turn.load(std::sync::atomic::Ordering::SeqCst) + 1;
        let mut last_reason = TerminalReason::Completed;
        let mut provider_resumes: u32 = 0;
        // Consecutive outages are what the bound is about: a turn that gets an
        // answer resets the allowance, so a long run that meets one flaky
        // minute early on can still ride out a second one later.
        let mut unavailable_retries: u32 = 0;

        // A session that sits idle still has a cache to keep warm; the timer
        // asks for compaction when the TTL is nearly up.
        self.ensure_cache_ttl_timer();
        // The session's first turn is where `SessionStart` fires: the engine
        // has no earlier hook-capable point.
        self.fire_session_start_hook().await;

        // Add user message
        self.session.messages.push(Message::user(prompt.clone()));
        self.attach_turn_images(&options);

        // Main turn loop
        // A request that arrives after an interrupt is a fresh one.
        self.interrupt.clear();

        loop {
            if let crate::limits::LimitVerdict::Stop(reason) =
                crate::limits::Limits::from_options(options.max_turns, options.max_budget_usd)
                    .turn_entry(turn_number)
            {
                turn.terminate(reason);
                break;
            }

            self.cost_tracker.start_turn();
            turn.reset();

            // The model has no clock of its own: hand it the budget at the
            // milestones. The message is part of the next request, so the
            // model reads it before deciding what this turn should be.
            if let Some(reminder) = self.take_time_budget_reminder() {
                self.session.messages.push(Message::user(reminder));
            }
            // Same boundary, different budget: a run that owes deliverables
            // and has spent half its turns without writing them hears about
            // it here rather than only after the budget is gone.
            if let Some(watch) = self.artifact_watch.as_mut()
                && let Some(reminder) = watch.reminder(turn_number, options.max_turns)
            {
                self.session.messages.push(Message::user(reminder));
            }
            // The drift detector's warning belongs on the same boundary: a
            // measurement that keeps being re-run with new parameters hears
            // about it here rather than only after the budget is gone.
            if let Some(warning) = self.take_drift_warning() {
                self.session.messages.push(Message::user(warning));
            }

            // Execute the turn
            match self.execute_turn(&mut turn, &options, turn_number).await {
                Ok(reason) => {
                    self.current_turn
                        .store(turn_number, std::sync::atomic::Ordering::SeqCst);
                    last_reason = reason.clone();
                    // The provider answered: whatever outage allowance was
                    // spent is over. `execute_turn` reports a failed request as
                    // an `Err`, so an `Ok` here is always a real answer.
                    unavailable_retries = 0;

                    // An interrupt that arrived while this turn was running —
                    // during a tool, most often — ends the run here rather
                    // than starting another turn.
                    if self.interrupt.is_interrupted() {
                        turn.terminate(TerminalReason::UserInterrupted);
                        last_reason = TerminalReason::UserInterrupted;
                        break;
                    }

                    // Advance coordinator phase if present
                    if let Some(ref mut coordinator) = self.coordinator {
                        let summary = format!("Turn {turn_number}: {reason}");
                        let _ = coordinator.advance(&summary);
                    }

                    let last_is_tool_result = self
                        .session
                        .messages
                        .last()
                        .is_some_and(|m| matches!(m.role, crate::types::Role::Tool));
                    let step = next_loop_step(&reason, last_is_tool_result, provider_resumes);
                    // Update only after deciding the step: the cap is checked
                    // against the number of resumes that have already run.
                    track_provider_resumes(&reason, &mut provider_resumes);
                    match step {
                        LoopStep::Continue => {
                            turn_number += 1;
                        }
                        LoopStep::Break(reason) => {
                            last_reason = reason;
                            break;
                        }
                    }
                }
                // The error says which kind it is; the loop does not read the
                // message to find out. A failed request still ended a turn:
                // close it through the same hooks and bookkeeping as any
                // other, with no usage because nothing was billed.
                Err(error) => {
                    let reason = error.terminal_reason();
                    let stop_reason = match &error {
                        TurnError::ApiUnavailable { .. } => "api_unavailable",
                        TurnError::ContextOverflow { .. } => "context_overflow",
                        TurnError::Fatal { .. } => "error",
                    };
                    // An outage is the connection's verdict, not the work's.
                    // Decide before closing: the closing path is the same
                    // either way, and a retry is a new attempt at the same
                    // request rather than a new kind of ending.
                    let retry_outage = matches!(error, TurnError::ApiUnavailable { .. })
                        && unavailable_retries < MAX_UNAVAILABLE_RETRIES
                        && session_holds_work(&self.session.messages);
                    let _ = self
                        .finish_turn(
                            &mut turn,
                            turn_number,
                            stop_reason,
                            &UsageSummary::default(),
                            &[],
                            reason.clone(),
                        )
                        .await;
                    self.current_turn
                        .store(turn_number, std::sync::atomic::Ordering::SeqCst);
                    if retry_outage {
                        let delay = unavailable_retry_delay(
                            self.unavailable_retry_base,
                            unavailable_retries,
                        );
                        unavailable_retries += 1;
                        tracing::warn!(
                            retry = unavailable_retries,
                            max = MAX_UNAVAILABLE_RETRIES,
                            ?delay,
                            "provider unavailable — re-asking rather than ending the run"
                        );
                        let _ = self.event_tx.send(EngineEvent::Notification {
                            message: format!(
                                "The AI service is temporarily unavailable; retrying this \
                                 request ({unavailable_retries}/{MAX_UNAVAILABLE_RETRIES}) \
                                 instead of ending the session."
                            ),
                        });
                        self.wait_out_outage(delay).await;
                        turn_number += 1;
                        continue;
                    }
                    return match error {
                        TurnError::ApiUnavailable { .. } | TurnError::ContextOverflow { .. } => {
                            Ok(reason)
                        }
                        TurnError::Fatal { message } => Err(message),
                    };
                }
            }

            if turn.state.is_terminal()
                && let Some(reason) = turn.terminal_reason.take()
            {
                return Ok(reason);
            }
        }

        if !turn.state.is_terminal() {
            turn.terminate(last_reason.clone());
        }
        Ok(turn.terminal_reason.unwrap_or(last_reason))
    }

    /// Wait out a provider outage before re-asking.
    ///
    /// It only sleeps. An interrupt during the wait is not swallowed here: the
    /// wait returns, the loop is re-entered, and the interrupt check at the top
    /// of it is what ends the run.
    async fn wait_out_outage(&self, delay: std::time::Duration) {
        tracing::debug!(?delay, "waiting out a provider outage");
        tokio::time::sleep(delay).await;
    }

    /// Submit a user message and run the full turn loop using streaming API.
    ///
    /// This is the streaming variant — tokens are emitted as they arrive,
    /// and tool calls are assembled incrementally during the stream.
    pub async fn submit_streaming(
        &mut self,
        prompt: String,
        options: SubmitOptions,
    ) -> Result<TerminalReason, String> {
        let budget = if options.task_budget_tokens > 0 {
            let mut budget = TokenBudget::with_defaults();
            budget.thresholds.max_tokens_per_session = options.task_budget_tokens;
            budget
        } else {
            TokenBudget::with_defaults()
        };

        let mut turn = TurnRuntime::new(budget);
        turn.agent_id = options.agent_id.clone();
        let mut turn_number = self.current_turn.load(std::sync::atomic::Ordering::SeqCst) + 1;
        let mut last_reason = TerminalReason::Completed;
        let mut provider_resumes: u32 = 0;
        // Consecutive outages bound the retry allowance; an answer resets it.
        let mut unavailable_retries: u32 = 0;

        // A session that sits idle still has a cache to keep warm; the timer
        // asks for compaction when the TTL is nearly up.
        self.ensure_cache_ttl_timer();
        // The session's first turn is where `SessionStart` fires: the engine
        // has no earlier hook-capable point.
        self.fire_session_start_hook().await;

        // Add user message
        self.session.messages.push(Message::user(prompt.clone()));
        self.attach_turn_images(&options);

        // Main turn loop
        // A request that arrives after an interrupt is a fresh one.
        self.interrupt.clear();

        loop {
            if let crate::limits::LimitVerdict::Stop(reason) =
                crate::limits::Limits::from_options(options.max_turns, options.max_budget_usd)
                    .turn_entry(turn_number)
            {
                turn.terminate(reason);
                break;
            }

            self.cost_tracker.start_turn();
            turn.reset();

            // The model has no clock of its own: hand it the budget at the
            // milestones. The message is part of the next request, so the
            // model reads it before deciding what this turn should be.
            if let Some(reminder) = self.take_time_budget_reminder() {
                self.session.messages.push(Message::user(reminder));
            }
            // Same boundary, different budget: a run that owes deliverables
            // and has spent half its turns without writing them hears about
            // it here rather than only after the budget is gone.
            if let Some(watch) = self.artifact_watch.as_mut()
                && let Some(reminder) = watch.reminder(turn_number, options.max_turns)
            {
                self.session.messages.push(Message::user(reminder));
            }
            // The drift detector's warning belongs on the same boundary: a
            // measurement that keeps being re-run with new parameters hears
            // about it here rather than only after the budget is gone.
            if let Some(warning) = self.take_drift_warning() {
                self.session.messages.push(Message::user(warning));
            }

            // Execute the turn using streaming
            match self
                .execute_turn_streaming(&mut turn, &options, turn_number)
                .await
            {
                Ok(reason) => {
                    self.current_turn
                        .store(turn_number, std::sync::atomic::Ordering::SeqCst);
                    last_reason = reason.clone();
                    // The provider answered: whatever outage allowance was
                    // spent is over.
                    unavailable_retries = 0;

                    // A turn that was interrupted ends here rather than
                    // continuing into the work it was about to do.
                    if self.interrupt.is_interrupted() {
                        turn.terminate(TerminalReason::UserInterrupted);
                        last_reason = TerminalReason::UserInterrupted;
                        break;
                    }

                    // Advance coordinator phase if present
                    if let Some(ref mut coordinator) = self.coordinator {
                        let summary = format!("Turn {turn_number}: {reason}");
                        let _ = coordinator.advance(&summary);
                    }

                    let last_is_tool_result = self
                        .session
                        .messages
                        .last()
                        .is_some_and(|m| matches!(m.role, crate::types::Role::Tool));
                    let step = next_loop_step(&reason, last_is_tool_result, provider_resumes);
                    // Update only after deciding the step: the cap is checked
                    // against the number of resumes that have already run.
                    track_provider_resumes(&reason, &mut provider_resumes);
                    match step {
                        LoopStep::Continue => {
                            turn_number += 1;
                        }
                        LoopStep::Break(reason) => {
                            last_reason = reason;
                            break;
                        }
                    }
                }
                // The error says which kind it is; the loop does not read the
                // message to find out. As in `submit`, a failed request still
                // closes the turn through Stop/TurnEnd and the cost and loop
                // bookkeeping, with zero usage.
                Err(error) => {
                    let reason = error.terminal_reason();
                    let stop_reason = match &error {
                        TurnError::ApiUnavailable { .. } => "api_unavailable",
                        TurnError::ContextOverflow { .. } => "context_overflow",
                        TurnError::Fatal { .. } => "error",
                    };
                    // Same decision as the non-streaming loop: an outage is
                    // about the connection, so re-ask rather than discard the
                    // session, bounded, and only when there is work to lose.
                    let retry_outage = matches!(error, TurnError::ApiUnavailable { .. })
                        && unavailable_retries < MAX_UNAVAILABLE_RETRIES
                        && session_holds_work(&self.session.messages);
                    let _ = self
                        .finish_turn(
                            &mut turn,
                            turn_number,
                            stop_reason,
                            &UsageSummary::default(),
                            &[],
                            reason.clone(),
                        )
                        .await;
                    self.current_turn
                        .store(turn_number, std::sync::atomic::Ordering::SeqCst);
                    if retry_outage {
                        let delay = unavailable_retry_delay(
                            self.unavailable_retry_base,
                            unavailable_retries,
                        );
                        unavailable_retries += 1;
                        tracing::warn!(
                            retry = unavailable_retries,
                            max = MAX_UNAVAILABLE_RETRIES,
                            ?delay,
                            "provider unavailable — re-asking rather than ending the run"
                        );
                        let _ = self.event_tx.send(EngineEvent::Notification {
                            message: format!(
                                "The AI service is temporarily unavailable; retrying this \
                                 request ({unavailable_retries}/{MAX_UNAVAILABLE_RETRIES}) \
                                 instead of ending the session."
                            ),
                        });
                        self.wait_out_outage(delay).await;
                        turn_number += 1;
                        continue;
                    }
                    return match error {
                        TurnError::ApiUnavailable { .. } | TurnError::ContextOverflow { .. } => {
                            Ok(reason)
                        }
                        TurnError::Fatal { message } => Err(message),
                    };
                }
            }

            if turn.state.is_terminal()
                && let Some(reason) = turn.terminal_reason.take()
            {
                return Ok(reason);
            }
        }

        if !turn.state.is_terminal() {
            turn.terminate(last_reason.clone());
        }
        Ok(turn.terminal_reason.unwrap_or(last_reason))
    }

    /// Close a turn: stop hooks, finalize, cost, turn-end hook, loop check.
    ///
    /// Both turn paths end here, and they had drifted apart: the streaming one
    /// passed a hardcoded `"end_turn"` as the reason and never reported a
    /// truncated answer as [`TerminalReason::TokenLimitStop`], so a response
    /// the model ran out of room for looked exactly like a finished turn.
    /// Returns a reason when the loop detector has had enough.
    pub(super) async fn close_turn(
        &mut self,
        turn: &mut TurnRuntime,
        turn_number: u32,
        stop_reason: &str,
        usage: &UsageSummary,
        pending_for_loop: &[PendingToolCall],
    ) -> Option<TerminalReason> {
        self.run_stop_hooks(turn, turn_number, stop_reason).await;
        turn.transition_to(TurnState::Finalize);
        self.cost_tracker.end_turn(turn_number, usage, &self.model);
        if let Some(started) = self.turn_started_at.take() {
            tracing::debug!(
                turn = turn_number,
                wall_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
                model_ms = self.cost_tracker.current_turn_timing().0,
                tool_ms = self.cost_tracker.current_turn_timing().1,
                stop_reason,
                "turn timing"
            );
        }
        self.sync_session_accounting();
        let _ = self.fire_turn_end_hook(turn_number, stop_reason).await;

        // A provider-paused turn is not an empty turn. The model answered and
        // the provider asked for the same request again; recording that as a
        // tool-call-free turn would let the loop detector call a legitimate
        // pause a repetition and end the run after three of them.
        if matches!(classify_stop_reason(stop_reason), StopDisposition::Resume) {
            return None;
        }

        // The results belong to the calls of this turn, not to earlier turns
        // whose calls happen to share a direction.
        let pending_ids: std::collections::HashSet<&str> = pending_for_loop
            .iter()
            .map(|call| call.id.as_str())
            .collect();
        let results: Vec<ToolResult> = turn
            .messages
            .iter()
            .filter_map(|message| match &message.content {
                crate::types::MessageContent::ToolResult(result)
                    if pending_ids.contains(result.tool_call_id.as_str()) =>
                {
                    Some(result.clone())
                }
                _ => None,
            })
            .collect();
        self.record_and_check_loop(pending_for_loop, &results)
    }

    /// Close a turn that ends for a reason other than how the model stopped.
    ///
    /// Budget exhaustion, recovery failure, a pre-submit hook stop, and an
    /// outright request failure used to return straight out of the turn loop —
    /// `turn.terminate(...)` and a `return` — without running the Stop/TurnEnd
    /// hooks, the cost bookkeeping, or the loop check every model-ended turn
    /// goes through. They now take the same closing path and terminate
    /// afterwards. Request failures pass zero usage because nothing was billed.
    ///
    /// A loop the detector reports takes precedence over the reason passed in:
    /// it is the more specific diagnosis of why the run must end.
    pub(super) async fn finish_turn(
        &mut self,
        turn: &mut TurnRuntime,
        turn_number: u32,
        stop_reason: &str,
        usage: &UsageSummary,
        pending_for_loop: &[PendingToolCall],
        reason: TerminalReason,
    ) -> TerminalReason {
        let detected = self
            .close_turn(turn, turn_number, stop_reason, usage, pending_for_loop)
            .await;
        let reason = detected.unwrap_or(reason);
        turn.terminate(reason.clone());
        reason
    }

    /// The reason a closed turn reports, given how the model stopped and
    /// whether the turn produced anything.
    ///
    /// A paused turn reports [`TerminalReason::Resume`] rather than
    /// `Completed`: both are "not an error", but only one of them tells the
    /// loop to send the request again.
    ///
    /// `produced` is only consulted for a `max_tokens` stop. It used to be
    /// dropped here, which is why a response that spent its whole ceiling on
    /// thinking reached the host indistinguishable from an answer that was
    /// merely cut short.
    #[must_use]
    pub(super) fn reason_for(stop_reason: &str, produced: bool) -> TerminalReason {
        if stop_reason_eq(stop_reason, "max_tokens") {
            TerminalReason::TokenLimitStop { produced }
        } else if matches!(classify_stop_reason(stop_reason), StopDisposition::Resume) {
            TerminalReason::Resume
        } else {
            TerminalReason::Completed
        }
    }

    /// Execute a single tool call immediately during streaming.
    ///
    /// Runs the full validation pipeline (allowed_tools_override, PreToolUse
    /// hook, PermissionEngine) and executes the tool if allowed.
    ///
    /// - `Ok(Some(result))` — the tool was executed, denied, or resolved after
    ///   user interaction.
    /// - `Ok(None)` — reserved for a deferred call with no immediate result.
    pub(super) async fn execute_early_tool_call(
        &mut self,
        turn: &mut TurnRuntime,
        call: ToolCall,
        options: &SubmitOptions,
    ) -> Result<Option<ToolResult>, String> {
        // The interrupt may have arrived while the previous early call was
        // running: no further side effects once the person has asked to stop.
        // The call stays deferred, where the same check records it as an
        // interrupted result instead of running it.
        if self.interrupt.is_interrupted() {
            return Ok(None);
        }
        // 1. allowed_tools_override
        if let Some(ref allowed) = options.allowed_tools_override
            && !allowed.iter().any(|t| t.eq_ignore_ascii_case(&call.name))
        {
            self.denied_tools.push(DeniedToolCall {
                name: call.name.clone(),
                reason: "tool is not in the allowed tools override".to_string(),
            });
            let result = ToolResult {
                tool_call_id: call.id.clone(),
                output: format!(
                    "tool '{}' blocked: not in allowed tools override",
                    call.name
                ),
                is_error: true,
                images: Vec::new(),
            };
            let _ = self.event_tx.send(EngineEvent::ToolCallEnd {
                id: call.id.clone(),
                result: result.clone(),
            });
            return Ok(Some(result));
        }

        // 2. PreToolUse hook
        let mut ctx = std::collections::HashMap::new();
        ctx.insert("tool_call_id".to_string(), call.id.clone());
        ctx.insert("tool_input".to_string(), call.input.to_string());
        let pre_hook = self
            .fire_hook(hook_events::PRE_TOOL_USE, &call.name, &ctx)
            .await;
        if pre_hook.stop {
            self.denied_tools.push(DeniedToolCall {
                name: call.name.clone(),
                reason: "pre-use hook stopped execution".to_string(),
            });
            let result = ToolResult {
                tool_call_id: call.id.clone(),
                output: "tool execution stopped by hook".to_string(),
                is_error: true,
                images: Vec::new(),
            };
            let _ = self.event_tx.send(EngineEvent::ToolCallEnd {
                id: call.id.clone(),
                result: result.clone(),
            });
            return Ok(Some(result));
        }

        // `tool_use_summaries` asks the lightweight model for a one-line
        // label. Failure (including no usable client) falls back to the
        // deterministic activity summary, so a turn never fails over a label.
        let summary = self.tool_use_summary(&call.name, &call.input).await;
        if self.tool_use_summaries {
            let _ = self.event_tx.send(EngineEvent::ToolUseSummary {
                id: call.id.clone(),
                name: call.name.clone(),
                summary: summary.clone(),
            });
        }
        let _ = self.event_tx.send(EngineEvent::ToolCallStart {
            id: call.id.clone(),
            name: call.name.clone(),
            summary,
            input: Some(call.input.clone()),
        });

        // 3. Permission check
        let subjects = self.tools.rule_subjects(&call.name, &call.input);
        self.tools.note_permission_subjects(&call.id, &subjects);
        let (_request, perm_result) = self
            .permission_engine
            .evaluate_with_subjects(
                &call.name,
                call.input.to_string(),
                None,
                crate::tool_scheduler::permission_context_for(turn.agent_id.as_deref(), &call.id),
                subjects,
            )
            .await
            .map_err(|e| format!("permission check failed: {e}"))?;

        match perm_result {
            PermissionResult::Allow | PermissionResult::AllowForPath { .. } => {
                let outcome = self.tools.execute(&call.id, &call.name, &call.input).await;
                let mut result = outcome.result;

                let mut ctx = std::collections::HashMap::new();
                ctx.insert("tool_call_id".to_string(), call.id.clone());
                ctx.insert("tool_input".to_string(), call.input.to_string());
                ctx.insert(
                    "tool_output_len".to_string(),
                    result.output.len().to_string(),
                );
                let post_result = self
                    .fire_hook(hook_events::POST_TOOL_USE, &call.name, &ctx)
                    .await;
                if !post_result.errors.is_empty() {
                    tracing::warn!(
                        "PostToolUse hook errors for {}: {:?}",
                        call.name,
                        post_result.errors
                    );
                }
                // A PostToolUse hook's `updatedToolOutput` replaces what the
                // model sees.
                if let Some(updated) = post_result.updated_tool_output {
                    result.output = updated;
                }

                let _ = self.event_tx.send(EngineEvent::ToolCallEnd {
                    id: call.id.clone(),
                    result: result.clone(),
                });
                Ok(Some(result))
            }
            PermissionResult::Ask { reason } => {
                let _ = self.event_tx.send(EngineEvent::PermissionRequest {
                    id: call.id.clone(),
                    tool: call.name.clone(),
                    args: call.input.clone(),
                });
                self.denied_tools.push(DeniedToolCall {
                    name: call.name.clone(),
                    reason: reason.clone(),
                });
                let result = ToolResult {
                    tool_call_id: call.id.clone(),
                    output: crate::permissions::PermissionResult::unapproved_tool_message(
                        &call.name, &reason,
                    ),
                    is_error: true,
                    images: Vec::new(),
                };
                let mut ctx = std::collections::HashMap::new();
                ctx.insert("tool_call_id".to_string(), call.id.clone());
                ctx.insert("tool_input".to_string(), call.input.to_string());
                ctx.insert("reason".to_string(), reason.clone());
                let fail_result = self
                    .fire_hook(hook_events::POST_TOOL_USE_FAILURE, &call.name, &ctx)
                    .await;
                if !fail_result.errors.is_empty() {
                    tracing::warn!(
                        "PostToolUseFailure hook errors for {}: {:?}",
                        call.name,
                        fail_result.errors
                    );
                }
                let _ = self.event_tx.send(EngineEvent::ToolCallEnd {
                    id: call.id.clone(),
                    result: result.clone(),
                });
                Ok(Some(result))
            }
            PermissionResult::Deny { reason } => {
                self.denied_tools.push(DeniedToolCall {
                    name: call.name.clone(),
                    reason: reason.clone(),
                });
                // The reason is the only thing that tells the model what to
                // do differently.
                let result = ToolResult {
                    tool_call_id: call.id.clone(),
                    output: format!("tool '{}' denied: {reason}", call.name),
                    is_error: true,
                    images: Vec::new(),
                };
                let mut ctx = std::collections::HashMap::new();
                ctx.insert("tool_call_id".to_string(), call.id.clone());
                ctx.insert("tool_input".to_string(), call.input.to_string());
                ctx.insert("reason".to_string(), reason.clone());
                let fail_result = self
                    .fire_hook(hook_events::POST_TOOL_USE_FAILURE, &call.name, &ctx)
                    .await;
                if !fail_result.errors.is_empty() {
                    tracing::warn!(
                        "PostToolUseFailure hook errors for {}: {:?}",
                        call.name,
                        fail_result.errors
                    );
                }
                let _ = self.event_tx.send(EngineEvent::ToolCallEnd {
                    id: call.id.clone(),
                    result: result.clone(),
                });
                Ok(Some(result))
            }
            PermissionResult::Elevated { reason } => {
                let elevation_id = format!("elev_{}", call.id);
                let _ = self.event_tx.send(EngineEvent::ElevationRequest {
                    id: elevation_id.clone(),
                    tool: call.name.clone(),
                    reason: reason.clone(),
                });
                turn.pending_elevation = Some(PendingElevation {
                    tool_call_id: call.id,
                    tool_name: call.name,
                    input: call.input,
                    request_id: elevation_id,
                    reason,
                });
                self.resolve_pending_elevation(turn).await
            }
        }
    }

    /// Produce a display label for one tool call.
    ///
    /// With `tool_use_summaries` on, asks the lightweight model for a
    /// one-line description. Any failure — an unavailable client, an API
    /// error, or an empty response — falls back to
    /// [`ToolCall::activity_summary`](crate::types::ToolCall::activity_summary).
    /// This method never returns an error: a summary is a display nicety and
    /// must not fail the turn.
    async fn tool_use_summary(&self, name: &str, input: &serde_json::Value) -> String {
        let fallback = crate::types::ToolCall::summarize_activity(name, input);
        if !self.tool_use_summaries {
            return fallback;
        }
        // Metered like the turn's main requests: this summary is billed to
        // the person even though it is not part of any turn (the audit's
        // P2-4).
        let metered = MeteredClient::new(self.api_client.clone_box(), self.cost_tracker.clone());
        match crate::prompts::generate_tool_use_summary(&metered, name, input).await {
            Ok(summary) if !summary.is_empty() => summary,
            Ok(_) => fallback,
            Err(error) => {
                tracing::debug!(
                    %error,
                    tool = name,
                    "tool use summary unavailable; using activity summary"
                );
                fallback
            }
        }
    }

    /// Charge one early tool call's time to the turn and to the stream.
    ///
    /// Both books are needed: the tracker's `tool_ms` is what the turn spent
    /// on tools, and `early_tool_time` is how much of the *stream's* wall clock
    /// that same work occupied, so the streaming wrapper can subtract it and
    /// leave `model_ms` measuring only waiting for the provider.
    pub(super) fn note_early_tool_time(&mut self, elapsed: std::time::Duration) {
        self.cost_tracker.record_tool_time(elapsed);
        self.early_tool_time = self.early_tool_time.saturating_add(elapsed);
    }

    /// Execute pending tool calls with permission checks.
    pub(super) async fn execute_tool_calls(
        &mut self,
        turn: &mut TurnRuntime,
        options: &SubmitOptions,
    ) -> Result<Vec<ToolResult>, String> {
        // An interrupt that arrived while the model was answering stops the
        // tools as well: the person asked for this to end, not for one more
        // batch of edits to land.
        if self.interrupt.is_interrupted() {
            return Ok(turn
                .pending_tool_calls
                .iter()
                .map(|call| ToolResult {
                    tool_call_id: call.id.clone(),
                    output: "the turn was interrupted".to_string(),
                    is_error: true,
                    images: Vec::new(),
                })
                .collect());
        }

        // Generate labels before the scheduler emits `ToolCallStart`, so the
        // start event and the preceding `ToolUseSummary` agree. When the flag
        // is off this loop is skipped and the scheduler falls back to its
        // deterministic activity summary.
        let mut summaries = std::collections::HashMap::new();
        if self.tool_use_summaries {
            for call in &turn.pending_tool_calls {
                let summary = self.tool_use_summary(&call.name, &call.input).await;
                let _ = self.event_tx.send(EngineEvent::ToolUseSummary {
                    id: call.id.clone(),
                    name: call.name.clone(),
                    summary: summary.clone(),
                });
                summaries.insert(call.id.clone(), summary);
            }
        }

        // The batch runs after the stream has closed, so this time is the
        // turn's tool time and nothing else's — no stream overlap to net out.
        let batch_started = Instant::now();
        let outcome = tool_scheduler::run_tool_calls(
            &turn.pending_tool_calls,
            self.tools.as_ref(),
            &mut self.permission_engine,
            self.hooks.as_ref(),
            options,
            &self.event_tx,
            &mut self.denied_tools,
            &summaries,
        )
        .await;
        self.cost_tracker.record_tool_time(batch_started.elapsed());
        let outcome = outcome?;

        let mut results = outcome.results;
        for elevation in outcome.pending_elevations {
            let tool_call_id = elevation.tool_call_id.clone();
            turn.pending_elevation = Some(elevation);
            if let Some(result) = self.resolve_pending_elevation(turn).await?
                && let Some(slot) = results
                    .iter_mut()
                    .find(|result| result.tool_call_id == tool_call_id)
            {
                *slot = result;
            }
        }
        // Read the batch before the call list is cleared: a test command's
        // failure count is what lets the next turn say a previously green
        // test went red.
        self.test_guard.observe(&turn.pending_tool_calls, &results);
        turn.pending_tool_calls.clear();
        self.tools.clear_permission_subjects();
        Ok(results)
    }

    /// Ask the interactive frontend for an elevation decision, then resolve it.
    ///
    /// The confirmation bus is the same channel used by ordinary permission
    /// prompts. Keeping the wait inside the engine is important: `submit` and
    /// `submit_streaming` own the [`TurnRuntime`], so an external UI cannot call
    /// [`Self::resolve_elevation`] while a query is running.
    async fn resolve_pending_elevation(
        &mut self,
        turn: &mut TurnRuntime,
    ) -> Result<Option<ToolResult>, String> {
        let Some(elevation) = turn.pending_elevation.clone() else {
            return Ok(None);
        };

        let response = if let Some(bus) = self.permission_engine.confirmation_bus() {
            let previous_state = turn.state;
            turn.transition_to(TurnState::AwaitPermission);
            let response = bus
                .request(ConfirmationRequest {
                    id: elevation.request_id.clone(),
                    tool_name: elevation.tool_name.clone(),
                    arguments: elevation.input.to_string(),
                    path: None,
                    reason: elevation.reason.clone(),
                    allow_session: false,
                    context: HashMap::new(),
                })
                .await;
            turn.transition_to(previous_state);
            response
        } else {
            None
        };

        match response {
            Some(ConfirmationResponse::Approved | ConfirmationResponse::ApproveSession) => {
                self.resolve_elevation(turn, true).await
            }
            Some(ConfirmationResponse::Denied) => self.resolve_elevation(turn, false).await,
            None => Ok(self.abandon_pending_elevation(turn)),
        }
    }

    /// Finish an elevation that could not be presented to a user.
    ///
    /// A missing or closed confirmation channel is not a denial by the user.
    /// Return that distinction to the model instead of leaving the tool call
    /// pending forever or recording a fabricated refusal.
    fn abandon_pending_elevation(&self, turn: &mut TurnRuntime) -> Option<ToolResult> {
        let elevation = turn.pending_elevation.take()?;
        let result = ToolResult {
            tool_call_id: elevation.tool_call_id.clone(),
            output: PermissionResult::unapproved_tool_message(
                &elevation.tool_name,
                &elevation.reason,
            ),
            is_error: true,
            images: Vec::new(),
        };
        let _ = self.event_tx.send(EngineEvent::ToolCallEnd {
            id: elevation.tool_call_id,
            result: result.clone(),
        });
        Some(result)
    }

    /// Resolve a pending elevation request and retry the tool call with elevated permissions.
    ///
    /// After the user approves elevation, this temporarily grants bypass-level
    /// permissions for the specific tool call and re-executes it.
    pub async fn resolve_elevation(
        &mut self,
        turn: &mut TurnRuntime,
        approved: bool,
    ) -> Result<Option<ToolResult>, String> {
        let Some(elevation) = turn.pending_elevation.take() else {
            return Ok(None);
        };

        if !approved {
            // User denied elevation — treat as permanent denial
            self.denied_tools.push(DeniedToolCall {
                name: elevation.tool_name.clone(),
                reason: "elevation denied by user".to_string(),
            });
            let result = ToolResult {
                tool_call_id: elevation.tool_call_id.clone(),
                output: format!("tool '{}' elevation denied", elevation.tool_name),
                is_error: true,
                images: Vec::new(),
            };
            let _ = self.event_tx.send(EngineEvent::ToolCallEnd {
                id: elevation.tool_call_id,
                result: result.clone(),
            });
            return Ok(Some(result));
        }

        // Temporarily switch to BypassPermissions for the elevated call
        let checker = self.permission_engine.checker();
        let prev_mode = {
            let mut c = checker.lock().unwrap();
            let prev = c.mode();
            c.set_mode(PermissionMode::BypassPermissions);
            prev
        };

        // Fire PreToolUse hook
        let mut ctx = std::collections::HashMap::new();
        ctx.insert("tool_call_id".to_string(), elevation.tool_call_id.clone());
        ctx.insert("tool_input".to_string(), elevation.input.to_string());
        let pre_hook = self
            .fire_hook(hook_events::PRE_TOOL_USE, &elevation.tool_name, &ctx)
            .await;
        if pre_hook.stop {
            // Restore mode
            {
                let mut c = checker.lock().unwrap();
                c.set_mode(prev_mode);
            }
            let result = ToolResult {
                tool_call_id: elevation.tool_call_id.clone(),
                output: "elevated tool execution stopped by hook".to_string(),
                is_error: true,
                images: Vec::new(),
            };
            let _ = self.event_tx.send(EngineEvent::ToolCallEnd {
                id: elevation.tool_call_id,
                result: result.clone(),
            });
            return Ok(Some(result));
        }

        // Re-run permission check (should now pass with BypassPermissions).
        // Capture the result before `?` so an evaluation error cannot leave the
        // shared checker stuck in BypassPermissions.
        let subjects = self
            .tools
            .rule_subjects(&elevation.tool_name, &elevation.input);
        self.tools
            .note_permission_subjects(&elevation.tool_call_id, &subjects);
        let permission_result = self
            .permission_engine
            .evaluate_with_subjects(
                &elevation.tool_name,
                elevation.input.to_string(),
                None,
                permission_context_for(turn.agent_id.as_deref(), &elevation.tool_call_id),
                subjects,
            )
            .await;

        // Restore original mode
        {
            let mut c = checker.lock().unwrap();
            c.set_mode(prev_mode);
        }

        let (_request, perm_result) =
            permission_result.map_err(|e| format!("permission check failed: {e}"))?;

        let result = match perm_result {
            PermissionResult::Allow | PermissionResult::AllowForPath { .. } => {
                let outcome = self
                    .tools
                    .execute(
                        &elevation.tool_call_id,
                        &elevation.tool_name,
                        &elevation.input,
                    )
                    .await;
                outcome.result
            }
            _ => {
                self.denied_tools.push(DeniedToolCall {
                    name: elevation.tool_name.clone(),
                    reason: "elevated permission check still denied".to_string(),
                });
                ToolResult {
                    tool_call_id: elevation.tool_call_id.clone(),
                    output: format!("tool '{}' elevated execution denied", elevation.tool_name),
                    is_error: true,
                    images: Vec::new(),
                }
            }
        };

        let _ = self.event_tx.send(EngineEvent::ToolCallEnd {
            id: elevation.tool_call_id.clone(),
            result: result.clone(),
        });
        Ok(Some(result))
    }

    /// The session's cost tracker, readable while the engine is elsewhere.
    #[must_use]
    pub const fn cost_tracker(&self) -> &SharedCostTracker {
        &self.cost_tracker
    }

    /// Get the current turn number.
    #[must_use]
    pub fn current_turn(&self) -> u32 {
        self.current_turn.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// A handle that keeps tracking the turn count after the engine is moved.
    ///
    /// The headless turn task owns the engine while it runs, so the REPL
    /// cannot call [`Self::current_turn`] at the moment it writes the closing
    /// `result` frame — and a SIGTERM can cut the turn short while the task
    /// still owns it. Both paths need the number.
    #[must_use]
    pub fn turn_counter(&self) -> TurnCounter {
        TurnCounter(Arc::clone(&self.current_turn))
    }

    /// Interrupt the current turn (e.g., from Ctrl+C).
    ///
    /// Sets the flag the turn loop reads *and* emits the event: the event
    /// tells a UI the session is ending, the flag is what actually stops the
    /// work.
    pub fn interrupt(&self) {
        self.interrupt_handle().interrupt();
        let _ = self.event_tx.send(EngineEvent::SessionEnd);
    }

    /// A handle for interrupting this engine from outside it.
    ///
    /// A caller that has moved the engine into a task — the TUI does — keeps
    /// one of these instead, because it can no longer call `interrupt` on an
    /// engine it does not own.
    #[must_use]
    pub fn interrupt_handle(&self) -> InterruptHandle {
        self.interrupt.clone()
    }
}
