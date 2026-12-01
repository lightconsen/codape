//! The turn loop: its decision functions and its two turn bodies — slices 1
//! and 2 of the engine split (§6.5).
//!
//! The decision half is the pure logic — what a provider's stop reason asks
//! for, whether the last message means "keep going", and what the run does
//! with each terminal reason — readable and testable without the engine's
//! 17k lines around it.
//!
//! The turn-body half holds `execute_turn` and `execute_turn_streaming`, the
//! two pipelines the audit flagged as largely duplicated (§2.2 A): moving
//! them here makes the size of the duplication measurable in one file
//! instead of two buried ranges of mod.rs. Unifying them is the follow-up
//! refactor this slice enables.

use super::TerminalReason;

/// Whether a response produced anything a person or the loop can act on.
///
/// Text and tool calls both count; a thinking block does not. That asymmetry
/// is the whole point of the distinction: thinking is what consumed the
/// budget, not what the run came back with.
#[must_use]
pub fn produced_output(content: &str, tool_calls: usize) -> bool {
    !content.trim().is_empty() || tool_calls > 0
}

/// What a provider's stop reason asks the turn loop to do next.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopDisposition {
    /// The model wants tools run before it can go on.
    RunTools,
    /// The provider paused the turn and expects the same request again: it
    /// ran out of a server-side budget (`pause_turn`) or compacted its own
    /// context (`compaction`). Neither is the end of the turn — treating them
    /// as one silently truncates the answer.
    Resume,
    /// The turn is over, whether the model finished or was cut short.
    Stop,
}

/// Read a provider's stop reason for what it asks the loop to do.
///
/// Anthropic spells the paused cases `pause_turn` and `compaction`; OpenAI
/// compatible providers spell a tool call `tool_calls`. Anything not named
/// here — `end_turn`, `max_tokens`, `length`, `refusal`, `stop`, and whatever
/// a provider invents next — ends the turn, which is the safe default: an
/// unknown reason must not make the loop re-request forever.
#[must_use]
pub fn classify_stop_reason(stop_reason: &str) -> StopDisposition {
    match stop_reason {
        "tool_use" | "tool_calls" => StopDisposition::RunTools,
        "pause_turn" | "compaction" => StopDisposition::Resume,
        _ => StopDisposition::Stop,
    }
}

/// How many provider-paused turns the loop will resume before it gives up.
///
/// A provider that answers `pause_turn` forever must not spin the loop
/// forever; past this many consecutive resumes the pause is reported as the
/// end of the run.
pub const MAX_PROVIDER_RESUMES: u32 = 8;

/// What the outer turn loop does after a turn returns a reason.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoopStep {
    /// Run another turn.
    Continue,
    /// Stop the run, reporting this reason.
    Break(TerminalReason),
}

/// Update the count of provider-paused turns that have run back to back.
///
/// `resumes` must count *consecutive* pauses: a `Resume` increments it, and
/// every other reason resets it to zero. A counter that only ever increments
/// would eventually stop resuming after a handful of unrelated turns, even
/// though the cap is meant to bound one run of provider pauses.
pub const fn track_provider_resumes(reason: &TerminalReason, resumes: &mut u32) {
    if matches!(reason, TerminalReason::Resume) {
        *resumes += 1;
    } else {
        *resumes = 0;
    }
}

/// Decide whether the loop runs another turn after `reason`.
///
/// `last_message_is_tool_result` is the old rule for `Completed`: a turn that
/// ended on a tool result is not finished, the model has not seen the result
/// yet. `resumes` is how many consecutive provider-paused turns have already
/// run, which bounds the `Resume` case.
pub fn next_loop_step(
    reason: &TerminalReason,
    last_message_is_tool_result: bool,
    resumes: u32,
) -> LoopStep {
    let step = next_loop_step_unlogged(reason, last_message_is_tool_result, resumes);
    // The loop's decision is the last thing that happens before a run ends,
    // and it used to leave no trace at all: a run that stopped after a tool
    // result looked identical to one the provider had truncated.
    tracing::debug!(
        reason = %reason,
        last_message_is_tool_result,
        provider_resumes = resumes,
        step = ?step,
        "turn loop decided"
    );
    step
}

pub fn next_loop_step_unlogged(
    reason: &TerminalReason,
    last_message_is_tool_result: bool,
    resumes: u32,
) -> LoopStep {
    if matches!(reason, TerminalReason::Resume) {
        // A paused turn continues with the same context. The bound keeps a
        // provider that never stops pausing from looping forever.
        return if resumes >= MAX_PROVIDER_RESUMES {
            LoopStep::Break(TerminalReason::Completed)
        } else {
            LoopStep::Continue
        };
    }

    if matches!(
        reason,
        TerminalReason::Completed
            | TerminalReason::Error(_)
            | TerminalReason::TokenLimitStop { .. }
            | TerminalReason::LoopDetected { .. }
            | TerminalReason::ApiUnavailable { .. }
            | TerminalReason::IncompleteAnswer { .. }
    ) {
        if matches!(reason, TerminalReason::Completed) && last_message_is_tool_result {
            LoopStep::Continue
        } else {
            LoopStep::Break(reason.clone())
        }
    } else {
        LoopStep::Continue
    }
}

use super::{
    ElicitationResult, Instant, MAX_CONTEXT_OVERFLOW_RETRIES, Message, PendingToolCall,
    QueryEngine, StreamedResponse, SubmitOptions, TurnError, TurnRuntime, TurnState,
    UNAVAILABLE_RETRY_CEILING, UsageSummary, hook_events,
};

impl QueryEngine {
    /// Execute a single turn using the streaming API.
    ///
    /// This variant uses `create_message_streaming()` for real-time token
    /// streaming and the `StreamingToolCallAssembler` to incrementally
    /// parse tool calls from the response.
    ///
    /// Key difference from `execute_turn`:
    /// - Text is streamed and emitted as it arrives
    /// - Tool calls are assembled incrementally during the stream
    /// - Early tool execution is possible (tool calls can be executed
    ///   as they complete, before the full response is received)
    pub(super) async fn execute_turn_streaming(
        &mut self,
        turn: &mut TurnRuntime,
        options: &SubmitOptions,
        turn_number: u32,
    ) -> Result<TerminalReason, TurnError> {
        // The turn's own clock. `TurnCost` now carries `model_ms` and
        // `tool_ms`, but neither is the turn: they are the two things a
        // benchmark compares, and the wall clock is what that comparison is
        // against. Logged at the end so a slow turn can be told from a slow
        // provider without re-running it.
        self.turn_started_at = Some(Instant::now());

        // Phase 1: Initialize → BuildContext
        turn.transition_to(TurnState::BuildContext);
        self.build_context(turn, options);

        // Phase 2: BuildContext → RunPreSubmitHooks
        turn.transition_to(TurnState::RunPreSubmitHooks);

        // Fire UserPromptSubmit hook
        let user_prompt = self.submitted_prompt();
        let ctx = std::collections::HashMap::new();
        let hook_result = self
            .fire_hook(hook_events::USER_PROMPT_SUBMIT, &user_prompt, &ctx)
            .await;
        if hook_result.stop {
            tracing::warn!(
                errors = ?hook_result.errors,
                failed = hook_result.failed,
                "UserPromptSubmit hook stopped the turn before a request"
            );
            // See `execute_turn`: a stopped pre-submit turn still closes
            // through Stop/TurnEnd and the bookkeeping.
            if !matches!(turn.state, TurnState::CompactRecovery) {
                turn.transition_to(TurnState::CompactRecovery);
            }
            return Ok(self
                .finish_turn(
                    turn,
                    turn_number,
                    "user_prompt_submit_stop",
                    &UsageSummary::default(),
                    &[],
                    TerminalReason::Completed,
                )
                .await);
        }

        // `updatedInput` replaces the submitted prompt before it reaches the
        // provider. The hook's input was the original, so a hook can normalise
        // or redact what the model sees without changing the visible history.
        if let Some(updated) = hook_result.updated_input.as_deref() {
            self.apply_updated_prompt(turn, updated);
        }

        // The prompt cache may have gone cold while this session sat idle:
        // the cheapest moment to compact is just before a request that is
        // going to miss the cache anyway.
        if let Some(outcome) = self
            .maybe_compact_on_cache_ttl(turn, options, turn_number)
            .await
        {
            tracing::debug!("cache-TTL compaction: {outcome:?}");
        }

        // Check the context lines before sending: an input that is already
        // past the window cannot be fixed by compacting after the fact.
        if let Some(reason) = self
            .maybe_compact_on_threshold(turn, options, turn_number)
            .await
        {
            // See `execute_turn`: a blocked context closes the turn through
            // the normal path so hooks and bookkeeping are not skipped and the
            // loop terminates. The retry-budget exit never reached a
            // compaction, so it still needs the graph-legal predecessor.
            if !matches!(turn.state, TurnState::CompactRecovery) {
                turn.transition_to(TurnState::CompactRecovery);
            }
            return Ok(self
                .finish_turn(
                    turn,
                    turn_number,
                    "context_blocked",
                    &UsageSummary::default(),
                    &[],
                    reason,
                )
                .await);
        }

        // Phase 3: RunPreSubmitHooks → StartRequest → StreamAssistant
        turn.transition_to(TurnState::StartRequest);
        turn.transition_to(TurnState::StreamAssistant);

        // Streaming request. A prompt too long for the provider is the one
        // request failure with a thing to do about it: learn the real window,
        // compact, and ask again.
        let mut overflow_retries = 0u32;
        let streamed = loop {
            match self.send_request_streaming(turn, options).await {
                Ok(response) => break response,
                Err(error @ TurnError::ContextOverflow { .. }) => {
                    overflow_retries += 1;
                    if overflow_retries > MAX_CONTEXT_OVERFLOW_RETRIES {
                        return Err(error);
                    }
                    self.recover_from_context_overflow(turn, error, options, turn_number)
                        .await?;
                    turn.transition_to(TurnState::StartRequest);
                    turn.transition_to(TurnState::StreamAssistant);
                }
                Err(error) => return Err(error),
            }
        };
        let StreamedResponse {
            mut content,
            mut tool_calls,
            mut early_calls,
            mut early_results,
            mut usage,
            mut stop_reason,
            mut stream_error,
            thinking,
            mut server_blocks,
        } = streamed;
        turn.last_stop_reason = Some(stop_reason.clone());
        // How the provider says the answer ended decides whether the loop
        // continues. A truncated response (`max_tokens`) and a finished one
        // look the same to the turn: this is the only place that difference
        // is visible, so it is worth a line in the log.
        tracing::debug!(
            turn = turn_number,
            stop_reason = %stop_reason,
            tool_calls = tool_calls.len(),
            early_tool_calls = early_calls.len(),
            content_chars = content.len(),
            "provider answer ended"
        );

        // Record budget and cost
        turn.budget.record_tokens(&usage);
        self.cost_tracker.record_usage(&usage, &self.model);
        self.last_usage = Some(usage);

        // The thinking block belongs to the same assistant turn as the text
        // that follows it and must precede the visible message.
        self.push_thinking_message(turn, thinking);

        // Validate structured output if a schema is configured
        content = self.validate_structured_output(content);

        // Save assistant message, with any server-tool block in the place it
        // was produced. A search result is emitted before the text that cites
        // it, so writing the text first and the blocks after would hand the
        // provider a turn it never produced — and it validates the replay.
        self.push_assistant_content_with_server_blocks(&mut *turn, content.clone(), &server_blocks);

        // Elicitation heuristic: if the assistant asks a short question, prompt the user
        if options.handle_elicitation && content.trim().ends_with('?') && content.len() < 200 {
            let result = self
                .handle_elicitation(turn, format!("elic_{turn_number}"), content.clone())
                .await;
            if let ElicitationResult::Responded(resp) = result
                && let Some(user_text) = resp.other_text.or_else(|| resp.selected.first().cloned())
            {
                let user_msg = Message::user(user_text);
                self.push_history_message(turn, user_msg);
                // Re-send request with clarified context
                let answered = self.send_request_streaming(turn, options).await?;
                turn.budget.record_tokens(&answered.usage);
                self.cost_tracker.record_usage(&answered.usage, &self.model);
                self.last_usage = Some(answered.usage);
                content = answered.content;
                tool_calls = answered.tool_calls;
                early_calls = answered.early_calls;
                early_results = answered.early_results;
                usage = answered.usage;
                stop_reason = answered.stop_reason;
                stream_error = answered.stream_error;
                self.push_thinking_message(turn, answered.thinking);
                turn.last_stop_reason = Some(stop_reason.clone());
                // The retried answer replaces the one it re-asks for, and so
                // do its server blocks: both are that request's own turn.
                server_blocks = answered.server_blocks;
                self.push_assistant_content_with_server_blocks(
                    &mut *turn,
                    content.clone(),
                    &server_blocks,
                );
            }
        }

        // Apply early-executed tool results immediately so the model can see them.
        // Their `tool_use` messages go first: a tool_result without the call it
        // answers is not a valid assistant/user pair, and the next request
        // would be rejected by the provider.
        tracing::info!("early_results count: {}", early_results.len());
        self.persist_assistant_tool_calls(turn, &early_calls);
        for result in &early_results {
            let msg = Message::tool(result.clone());
            self.push_history_message(turn, msg);
        }
        tracing::info!(
            "session.messages after early_results: {:?}",
            self.session.messages.len()
        );

        // Tool calls are whatever the model emitted during the stream. The
        // engine does not synthesise calls from text or from the user prompt.

        // Loop detection must see every call the model made, including the
        // ones already executed while the stream was open. Recording only the
        // deferred set made a model that repeated an early-executed call look
        // like a model that made no calls at all — and the loop ran forever.
        let pending_for_loop: Vec<PendingToolCall> = early_calls
            .iter()
            .chain(tool_calls.iter())
            .map(PendingToolCall::from)
            .collect();

        if tool_calls.is_empty() {
            // No tool calls — turn complete
            turn.transition_to(TurnState::EvaluateContinuation);
            if self.spend_exhausted(turn, options) {
                // Same as the blocking path: the answer is already in the
                // history, and compaction cannot lower an output-token
                // count. The old re-ask here sent a second request after an
                // existing assistant message and dropped whatever tools it
                // called.
                return Ok(self
                    .finish_turn(
                        turn,
                        turn_number,
                        "budget_exhausted",
                        &usage,
                        &pending_for_loop,
                        TerminalReason::BudgetExhausted,
                    )
                    .await);
            }
            // A stream that died before the provider finished produced a
            // partial answer, and that has to be said out loud: `stop_reason`
            // was filled in with `end_turn` on that path, so `reason_for` would
            // report a finished turn. The reason carries the error rather than
            // replacing the answer — the text above is kept, it is simply not
            // known to be complete.
            //
            // Only the no-tool-call case is reported. When the model did emit
            // calls, the loop runs them and asks again, and the turn goes on:
            // ending it here would throw away work the model can still
            // complete.
            if let Some(message) = stream_error {
                return Ok(self
                    .finish_turn(
                        turn,
                        turn_number,
                        &stop_reason,
                        &usage,
                        &pending_for_loop,
                        TerminalReason::IncompleteAnswer { message },
                    )
                    .await);
            }
            // A tool call is output too, including one already executed while
            // the stream was open — it is how the run made progress.
            let produced = produced_output(&content, early_calls.len() + tool_calls.len());
            if let Some(reason) = self
                .close_turn(turn, turn_number, &stop_reason, &usage, &pending_for_loop)
                .await
            {
                return Ok(reason);
            }
            return Ok(Self::reason_for(&stop_reason, produced));
        }

        // Phase 5: Execute tools
        self.persist_assistant_tool_calls(turn, &tool_calls);
        turn.pending_tool_calls = tool_calls.iter().map(PendingToolCall::from).collect();

        turn.transition_to(TurnState::ExecuteTools);
        let tool_results = self.execute_tool_calls(turn, options).await?;

        // Phase 6: Apply tool results
        turn.transition_to(TurnState::ApplyToolResults);
        for result in &tool_results {
            let msg = Message::tool(result.clone());
            // Both histories: the session's, which is what the next request is
            // built from, and the turn's, which is what `close_turn` reads to
            // pair results with the calls that produced them. Writing only to
            // the session left `close_turn` with no results at all, so every
            // turn's loop fingerprint was built from the calls alone — and a
            // poll whose answer changes each time (`sleep 55; tail …` while a
            // download runs) looked identical to a stuck one and ended the run.
            self.push_history_message(turn, msg);
        }

        // Phase 7: Evaluate continuation
        turn.transition_to(TurnState::EvaluateContinuation);
        if self.spend_exhausted(turn, options) {
            // Same as the blocking tool path: an output-token budget cannot
            // be lowered by compacting the input history, so this is a stop.
            return Ok(self
                .finish_turn(
                    turn,
                    turn_number,
                    "budget_exhausted",
                    &usage,
                    &pending_for_loop,
                    TerminalReason::BudgetExhausted,
                )
                .await);
        }

        if let Some(reason) = self
            .close_turn(turn, turn_number, &stop_reason, &usage, &pending_for_loop)
            .await
        {
            return Ok(reason);
        }
        // Tool results are pending: the caller starts the next turn.
        Ok(TerminalReason::Completed)
    }

    /// Execute a single turn through the state machine.
    pub(super) async fn execute_turn(
        &mut self,
        turn: &mut TurnRuntime,
        options: &SubmitOptions,
        turn_number: u32,
    ) -> Result<TerminalReason, TurnError> {
        // The turn's own clock. `TurnCost` now carries `model_ms` and
        // `tool_ms`, but neither is the turn: they are the two things a
        // benchmark compares, and the wall clock is what that comparison is
        // against. Logged at the end so a slow turn can be told from a slow
        // provider without re-running it.
        self.turn_started_at = Some(Instant::now());

        // Phase 1: Initialize → BuildContext
        turn.transition_to(TurnState::BuildContext);
        self.build_context(turn, options);

        // Phase 2: BuildContext → RunPreSubmitHooks
        turn.transition_to(TurnState::RunPreSubmitHooks);

        // Fire UserPromptSubmit hook
        let user_prompt = self.submitted_prompt();
        let ctx = std::collections::HashMap::new();
        let hook_result = self
            .fire_hook(hook_events::USER_PROMPT_SUBMIT, &user_prompt, &ctx)
            .await;
        if hook_result.stop {
            // Say why a gate closed the turn: without this the only symptom is
            // "no request was made".
            tracing::warn!(
                errors = ?hook_result.errors,
                failed = hook_result.failed,
                "UserPromptSubmit hook stopped the turn before a request"
            );
            // The hook stopped the turn before a request. Close it like any
            // other turn so Stop/TurnEnd and the bookkeeping run; the closing
            // path enters StopHooks from `CompactRecovery`, the graph-legal
            // predecessor reachable from the pre-submit state.
            if !matches!(turn.state, TurnState::CompactRecovery) {
                turn.transition_to(TurnState::CompactRecovery);
            }
            return Ok(self
                .finish_turn(
                    turn,
                    turn_number,
                    "user_prompt_submit_stop",
                    &UsageSummary::default(),
                    &[],
                    TerminalReason::Completed,
                )
                .await);
        }

        // `updatedInput` replaces the submitted prompt before it reaches the
        // provider. The hook's input was the original, so a hook can normalise
        // or redact what the model sees without changing the visible history.
        if let Some(updated) = hook_result.updated_input.as_deref() {
            self.apply_updated_prompt(turn, updated);
        }

        // The prompt cache may have gone cold while this session sat idle:
        // the cheapest moment to compact is just before a request that is
        // going to miss the cache anyway.
        if let Some(outcome) = self
            .maybe_compact_on_cache_ttl(turn, options, turn_number)
            .await
        {
            tracing::debug!("cache-TTL compaction: {outcome:?}");
        }

        // The context-size lines have to be checked before the request, not
        // only after an output-token budget trips: by then the input may
        // already be too large to send.
        if let Some(reason) = self
            .maybe_compact_on_threshold(turn, options, turn_number)
            .await
        {
            // A context that cannot be brought under the window ends the turn
            // here, before a request. Close it like any other turn so the
            // Stop/TurnEnd hooks, cost bookkeeping, and loop check run, and so
            // the loop sees a terminal reason instead of re-running forever.
            //
            // The retry-budget exit returns without having run compaction, so
            // the turn is still in `RunPreSubmitHooks`; StopHooks is not a
            // legal move from there. `CompactRecovery` is the recovery
            // decision this turn reached and the predecessor the closing path
            // leaves from.
            if !matches!(turn.state, TurnState::CompactRecovery) {
                turn.transition_to(TurnState::CompactRecovery);
            }
            return Ok(self
                .finish_turn(
                    turn,
                    turn_number,
                    "context_blocked",
                    &UsageSummary::default(),
                    &[],
                    reason,
                )
                .await);
        }

        // Phase 3: RunPreSubmitHooks → StartRequest
        turn.transition_to(TurnState::StartRequest);

        // Phase 4: StartRequest → StreamAssistant
        turn.transition_to(TurnState::StreamAssistant);
        let mut overflow_retries = 0u32;
        let api_response = loop {
            match self.send_request(turn, options).await {
                Ok(response) => break response,
                Err(error @ TurnError::ContextOverflow { .. }) => {
                    overflow_retries += 1;
                    if overflow_retries > MAX_CONTEXT_OVERFLOW_RETRIES {
                        return Err(error);
                    }
                    self.recover_from_context_overflow(turn, error, options, turn_number)
                        .await?;
                    turn.transition_to(TurnState::StartRequest);
                    turn.transition_to(TurnState::StreamAssistant);
                }
                Err(error) => return Err(error),
            }
        };
        turn.last_stop_reason = Some(api_response.stop_reason.clone());

        // Record budget and cost
        turn.budget.record_tokens(&api_response.usage);
        self.cost_tracker
            .record_usage(&api_response.usage, &self.model);
        self.last_usage = Some(api_response.usage);

        // Parse the response
        let content = self.validate_structured_output(api_response.content.clone());
        self.push_thinking_message(turn, api_response.thinking.clone());
        self.push_assistant_content_with_server_blocks(
            turn,
            content.clone(),
            &api_response.server_blocks,
        );

        // Elicitation heuristic: if the assistant asks a short question, prompt the user
        let mut api_response = api_response;
        if options.handle_elicitation && content.trim().ends_with('?') && content.len() < 200 {
            let result = self
                .handle_elicitation(turn, format!("elic_{turn_number}"), content.clone())
                .await;
            if let ElicitationResult::Responded(resp) = result
                && let Some(user_text) = resp.other_text.or_else(|| resp.selected.first().cloned())
            {
                let user_msg = Message::user(user_text);
                self.push_history_message(turn, user_msg);
                // Re-send request with clarified context
                api_response = self.send_request(turn, options).await?;
                turn.budget.record_tokens(&api_response.usage);
                self.cost_tracker
                    .record_usage(&api_response.usage, &self.model);
                self.last_usage = Some(api_response.usage);
                let new_content = self.validate_structured_output(api_response.content.clone());
                self.push_thinking_message(turn, api_response.thinking.clone());
                self.push_assistant_content_with_server_blocks(
                    turn,
                    new_content,
                    &api_response.server_blocks,
                );
            }
        }

        // Use structured tool calls from the API response (blocking path).
        // Tool calls come from the API response and nowhere else. The model
        // decides what to call; the engine does not re-derive calls from the
        // assistant's prose or from the user's wording.
        let tool_calls = api_response.tool_calls;

        if tool_calls.is_empty() {
            // No tool calls — turn is complete
            turn.transition_to(TurnState::EvaluateContinuation);
            if self.spend_exhausted(turn, options) {
                // The answer is already in the history and the budget is
                // spent. Compaction cannot help — it shrinks the *input*
                // history and `session_tokens` counts only output — so the
                // old retry here resent the whole request after an existing
                // assistant message, dropped the retry's tool calls, and
                // billed twice for a turn that ended over budget anyway.
                return Ok(self
                    .finish_turn(
                        turn,
                        turn_number,
                        "budget_exhausted",
                        &api_response.usage,
                        &[],
                        TerminalReason::BudgetExhausted,
                    )
                    .await);
            }

            if let Some(reason) = self
                .close_turn(
                    turn,
                    turn_number,
                    &api_response.stop_reason,
                    &api_response.usage,
                    &[],
                )
                .await
            {
                return Ok(reason);
            }
            return Ok(Self::reason_for(
                &api_response.stop_reason,
                // Reaching here means no tool call was made, so the answer
                // either has text or has nothing.
                produced_output(&api_response.content, 0),
            ));
        }

        // Phase 5: Execute tools
        self.persist_assistant_tool_calls(turn, &tool_calls);
        turn.pending_tool_calls = tool_calls.iter().map(PendingToolCall::from).collect();
        let pending_for_loop = turn.pending_tool_calls.clone();

        turn.transition_to(TurnState::ExecuteTools);
        let tool_results = self.execute_tool_calls(turn, options).await?;

        // Phase 6: Apply tool results
        turn.transition_to(TurnState::ApplyToolResults);
        for result in &tool_results {
            let msg = Message::tool(result.clone());
            // Both histories: the session's, which is what the next request is
            // built from, and the turn's, which is what `close_turn` reads to
            // pair results with the calls that produced them. Writing only to
            // the session left `close_turn` with no results at all, so every
            // turn's loop fingerprint was built from the calls alone — and a
            // poll whose answer changes each time (`sleep 55; tail …` while a
            // download runs) looked identical to a stuck one and ended the run.
            self.push_history_message(turn, msg);
        }

        // Phase 7: Evaluate continuation
        turn.transition_to(TurnState::EvaluateContinuation);
        if self.spend_exhausted(turn, options) {
            // The budget counts only output tokens; compaction shrinks the
            // input history and cannot bring the count down, so "compact and
            // continue" here was a loop: every further turn re-triggered it,
            // degrading the context while never stopping. An exhausted
            // budget is a stop, not a context problem.
            return Ok(self
                .finish_turn(
                    turn,
                    turn_number,
                    "budget_exhausted",
                    &api_response.usage,
                    &pending_for_loop,
                    TerminalReason::BudgetExhausted,
                )
                .await);
        }

        if let Some(reason) = self
            .close_turn(
                turn,
                turn_number,
                &api_response.stop_reason,
                &api_response.usage,
                &pending_for_loop,
            )
            .await
        {
            return Ok(reason);
        }
        // Tool results are pending: the caller starts the next turn.
        Ok(TerminalReason::Completed)
    }
}

/// How many turns one run may lose to provider unavailability before the run
/// ends.
///
/// An outage is a property of the connection, not of the work: the session's
/// context is intact and the same request may succeed a moment later. Ending
/// the *run* on the first one threw away everything the session had done — one
/// measured benchmark trial re-did its whole 283-step task three times, losing
/// 10.5 MB of stream each time, because a single exhausted retry budget looked
/// exactly like a finished run to whatever drove it.
///
/// So a turn that dies of `ApiUnavailable` is retried from the same context,
/// bounded so a provider that is down for good still ends the run. The retries
/// back off on the same schedule as the transport retries, and the count is
/// consecutive: a turn that succeeds resets it.
pub const MAX_UNAVAILABLE_RETRIES: u32 = 3;

/// The delay before re-asking a provider that was unavailable.
///
/// The retry budget inside one request already covers a short blip, so by the
/// time a turn sees `ApiUnavailable` the provider has been failing for several
/// attempts. These gaps are deliberately longer than a single request's
/// backoff: a gateway that is down for a minute should not burn the whole
/// allowance in a second.
#[must_use]
pub fn unavailable_retry_delay(
    base: std::time::Duration,
    retries_already_run: u32,
) -> std::time::Duration {
    let factor = 1u32 << retries_already_run.min(4);
    base.saturating_mul(factor).min(UNAVAILABLE_RETRY_CEILING)
}
