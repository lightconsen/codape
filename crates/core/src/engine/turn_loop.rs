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

/// Whether the provider cut the response off at the output ceiling.
///
/// Anthropic spells it `max_tokens`, OpenAI-compatible providers `length`.
/// Either way the model did not choose to stop — its answer (or its
/// thinking, which produces no tool call) simply ran out of room.
#[must_use]
pub fn is_output_truncation(stop_reason: &str) -> bool {
    matches!(stop_reason, "max_tokens" | "length")
}

/// How many truncation continuations one turn may ask for.
///
/// A model that fills the output ceiling three times without acting is not
/// recovering; past this the turn ends as it did before the continuation
/// existed.
pub const MAX_TRUNCATION_CONTINUATIONS: usize = 3;

/// What the engine says when it asks the model to continue a cut-off turn.
pub const TRUNCATION_CONTINUATION_PROMPT: &str = "Your previous response was cut off by the \
output limit before you called any tool. Continue from where you left off: act with tools now \
instead of reasoning further.";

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

    if matches!(reason, TerminalReason::StopHook) {
        // A stop hook decided the conversation should end — that is the one
        // decision the loop must not second-guess into continuing.
        return LoopStep::Break(reason.clone());
    }

    if matches!(reason, TerminalReason::Completed) && last_message_is_tool_result {
        // The older rule: a turn that ended on a tool result is not finished,
        // the model has not seen the result yet.
        return LoopStep::Continue;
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
        return LoopStep::Break(reason.clone());
    }

    // Fail closed: a terminal reason this loop does not recognise ends the
    // run. The old default for an unlisted reason was *continue*, which made
    // any future variant a potential infinite loop — exactly how a never
    // constructed `StopHook` looked today.
    LoopStep::Break(reason.clone())
}

use super::{
    ElicitationResult, Instant, MAX_CONTEXT_OVERFLOW_RETRIES, Message, PendingToolCall,
    QueryEngine, StreamedResponse, SubmitOptions, TurnError, TurnRuntime, TurnState,
    UNAVAILABLE_RETRY_BASE, UNAVAILABLE_RETRY_CEILING, UsageSummary, hook_events,
};
use crate::api_client::ApiResponse;
use crate::types::EngineEvent;
use crate::types::{ThinkingBlock, ToolCall, ToolResult};

impl QueryEngine {
    /// The turn body, written once and run by both pipelines (§2.2 A).
    ///
    /// The two pipelines were two near-copies of the same 280 lines, and the
    /// copies had already drifted — the streaming path skipped structured-
    /// output validation on an elicitation re-ask, the blocking path never
    /// had the `IncompleteAnswer` reporting a dropped stream earns. Both now
    /// run this body; `streaming` chooses only the request pipeline, and
    /// everything from the pre-submit hooks to the continuation decision is
    /// shared. The differences that remain are the ones the two transports
    /// genuinely have: early-executed tool calls and a stream that can die
    /// mid-answer exist only on the streaming one.
    pub(super) async fn execute_turn_streaming(
        &mut self,
        turn: &mut TurnRuntime,
        options: &SubmitOptions,
        turn_number: u32,
    ) -> Result<TerminalReason, TurnError> {
        self.run_turn(turn, options, turn_number, true).await
    }

    /// Execute a single turn through the state machine.
    pub(super) async fn execute_turn(
        &mut self,
        turn: &mut TurnRuntime,
        options: &SubmitOptions,
        turn_number: u32,
    ) -> Result<TerminalReason, TurnError> {
        self.run_turn(turn, options, turn_number, false).await
    }

    /// The one turn body, parameterized by request pipeline.
    async fn run_turn(
        &mut self,
        turn: &mut TurnRuntime,
        options: &SubmitOptions,
        turn_number: u32,
        streaming: bool,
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

        // Check the context lines before sending: an input that is already
        // past the window cannot be fixed by compacting after the fact.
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

        // Phase 3: RunPreSubmitHooks → StartRequest → StreamAssistant
        turn.transition_to(TurnState::StartRequest);
        turn.transition_to(TurnState::StreamAssistant);
        let mut answer = self
            .request_turn_answer(streaming, turn, options, turn_number)
            .await?;
        turn.last_stop_reason = Some(answer.stop_reason.clone());
        // How the provider says the answer ended decides whether the loop
        // continues. A truncated response (`max_tokens`) and a finished one
        // look the same to the turn: this is the only place that difference
        // is visible, so it is worth a line in the log.
        tracing::debug!(
            turn = turn_number,
            stop_reason = %answer.stop_reason,
            tool_calls = answer.tool_calls.len(),
            early_tool_calls = answer.early_calls.len(),
            content_chars = answer.content.len(),
            "provider answer ended"
        );

        // Record budget and cost
        turn.budget.record_tokens(&answer.usage);
        // The per-message ledger rides the stream: see
        // [`EngineEvent::MessageStats`](crate::types::EngineEvent::MessageStats).
        let _ = self.event_tx.send(EngineEvent::MessageStats {
            usage: answer.usage,
            stop_reason: answer.stop_reason.clone(),
        });
        self.cost_tracker.record_usage(&answer.usage, &self.model);
        self.last_usage = Some(answer.usage);

        // The thinking block belongs to the same assistant turn as the text
        // that follows it and must precede the visible message.
        self.push_thinking_message(turn, answer.thinking.clone());

        // Validate structured output if a schema is configured
        let mut content = self.validate_structured_output(std::mem::take(&mut answer.content));

        // Save assistant message, with any server-tool block in the place it
        // was produced. A search result is emitted before the text that cites
        // it, so writing the text first and the blocks after would hand the
        // provider a turn it never produced — and it validates the replay.
        self.push_assistant_content_with_server_blocks(
            &mut *turn,
            content.clone(),
            &answer.server_blocks,
        );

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
                answer = self
                    .request_turn_answer(streaming, turn, options, turn_number)
                    .await?;
                turn.budget.record_tokens(&answer.usage);
                let _ = self.event_tx.send(EngineEvent::MessageStats {
                    usage: answer.usage,
                    stop_reason: answer.stop_reason.clone(),
                });
                self.cost_tracker.record_usage(&answer.usage, &self.model);
                self.last_usage = Some(answer.usage);
                // The retried answer is validated like the first one: it is
                // the turn's real answer, not just a follow-up.
                content = self.validate_structured_output(std::mem::take(&mut answer.content));
                self.push_thinking_message(turn, answer.thinking.clone());
                turn.last_stop_reason = Some(answer.stop_reason.clone());
                // The retried answer replaces the one it re-asks for, and so
                // do its server blocks: both are that request's own turn.
                self.push_assistant_content_with_server_blocks(
                    &mut *turn,
                    content.clone(),
                    &answer.server_blocks,
                );
            }
        }

        // Apply early-executed tool results immediately so the model can see them.
        // Their `tool_use` messages go first: a tool_result without the call it
        // answers is not a valid assistant/user pair, and the next request
        // would be rejected by the provider.
        self.persist_assistant_tool_calls(turn, &answer.early_calls);
        for result in &answer.early_results {
            let msg = Message::tool(result.clone());
            self.push_history_message(turn, msg);
        }

        // Tool calls are whatever the model emitted, structured on the
        // blocking path and streamed on the streaming one. The engine does
        // not synthesise calls from text or from the user prompt.

        // Loop detection must see every call the model made, including the
        // ones already executed while the stream was open. Recording only the
        // deferred set made a model that repeated an early-executed call look
        // like a model that made no calls at all — and the loop ran forever.
        let pending_for_loop: Vec<PendingToolCall> = answer
            .early_calls
            .iter()
            .chain(answer.tool_calls.iter())
            .map(PendingToolCall::from)
            .collect();

        // A response the provider cut off (`max_tokens`/`length`, or an
        // output count that filled the ceiling whatever the reason claims)
        // that carried no tool call is not a finished turn when it produced
        // text: the ceiling hit while the model was still writing, so it
        // never chose to stop and never acted. Ask it to continue, bounded.
        //
        // The empty case is the request layer's: an answer with no text at
        // all was already re-asked there at a larger ceiling, and when no
        // room is left the turn is reported as the no-op it is. Continuing
        // an empty answer here would only re-spend a ceiling that could not
        // grow.
        let ceiling_filled = answer.usage.output_tokens >= self.max_tokens as usize;
        let mut continuations = 0;
        while answer.tool_calls.is_empty()
            && !content.trim().is_empty()
            && (is_output_truncation(&answer.stop_reason) || ceiling_filled)
            && continuations < MAX_TRUNCATION_CONTINUATIONS
        {
            continuations += 1;
            tracing::info!(
                turn = turn_number,
                continuation = continuations,
                "output ceiling hit with no tool call; resuming the turn"
            );
            self.push_history_message(
                turn,
                Message::user(TRUNCATION_CONTINUATION_PROMPT.to_string()),
            );
            answer = self
                .request_turn_answer(streaming, turn, options, turn_number)
                .await?;
            turn.last_stop_reason = Some(answer.stop_reason.clone());
            turn.budget.record_tokens(&answer.usage);
            // The per-message ledger rides the stream: see
            // [`EngineEvent::MessageStats`](crate::types::EngineEvent::MessageStats).
            let _ = self.event_tx.send(EngineEvent::MessageStats {
                usage: answer.usage,
                stop_reason: answer.stop_reason.clone(),
            });
            self.cost_tracker.record_usage(&answer.usage, &self.model);
            self.last_usage = Some(answer.usage);
            self.push_thinking_message(turn, answer.thinking.clone());
            content = self.validate_structured_output(std::mem::take(&mut answer.content));
            self.push_assistant_content_with_server_blocks(
                &mut *turn,
                content.clone(),
                &answer.server_blocks,
            );
            self.persist_assistant_tool_calls(turn, &answer.early_calls);
            for result in &answer.early_results {
                let msg = Message::tool(result.clone());
                self.push_history_message(turn, msg);
            }
        }

        if answer.tool_calls.is_empty() {
            // No tool calls — turn complete
            turn.transition_to(TurnState::EvaluateContinuation);
            if self.spend_exhausted(turn, options) {
                // The answer is already in the history, and compaction cannot
                // lower an output-token count. The old re-ask here sent a
                // second request after an existing assistant message and
                // dropped whatever tools it called.
                return Ok(self
                    .finish_turn(
                        turn,
                        turn_number,
                        "budget_exhausted",
                        &answer.usage,
                        &pending_for_loop,
                        TerminalReason::BudgetExhausted,
                    )
                    .await);
            }
            // A stream that died before the provider finished produced a
            // partial answer, and that has to be said out loud: `stop_reason`
            // was filled in with `end_turn` on that path, so `reason_for`
            // would report a finished turn. The reason carries the error
            // rather than replacing the answer — the text above is kept, it
            // is simply not known to be complete.
            //
            // Only the no-tool-call case is reported. When the model did emit
            // calls, the loop runs them and asks again, and the turn goes on:
            // ending it here would throw away work the model can still
            // complete.
            if let Some(message) = answer.stream_error {
                return Ok(self
                    .finish_turn(
                        turn,
                        turn_number,
                        &answer.stop_reason,
                        &answer.usage,
                        &pending_for_loop,
                        TerminalReason::IncompleteAnswer { message },
                    )
                    .await);
            }
            // A tool call is output too, including one already executed while
            // the stream was open — it is how the run made progress.
            let produced = produced_output(&content, pending_for_loop.len());
            if let Some(reason) = self
                .close_turn(
                    turn,
                    turn_number,
                    &answer.stop_reason,
                    &answer.usage,
                    &pending_for_loop,
                )
                .await
            {
                return Ok(reason);
            }
            return Ok(Self::reason_for(&answer.stop_reason, produced));
        }

        // Phase 5: Execute tools
        self.persist_assistant_tool_calls(turn, &answer.tool_calls);
        turn.pending_tool_calls = answer
            .tool_calls
            .iter()
            .map(PendingToolCall::from)
            .collect();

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
            // An exhausted output-token budget is a stop, not a context
            // problem: compaction shrinks the input history and cannot bring
            // the count down, so "compact and continue" here was a loop.
            return Ok(self
                .finish_turn(
                    turn,
                    turn_number,
                    "budget_exhausted",
                    &answer.usage,
                    &pending_for_loop,
                    TerminalReason::BudgetExhausted,
                )
                .await);
        }

        if let Some(reason) = self
            .close_turn(
                turn,
                turn_number,
                &answer.stop_reason,
                &answer.usage,
                &pending_for_loop,
            )
            .await
        {
            return Ok(reason);
        }
        // Tool results are pending: the caller starts the next turn.
        Ok(TerminalReason::Completed)
    }

    /// One request for this turn, in the turn's pipeline, normalized into a
    /// [`TurnAnswer`].
    ///
    /// The context-overflow retry loop is shared: a prompt too long for the
    /// provider is the one request failure with a thing to do about it —
    /// learn the real window, compact, and ask again.
    async fn request_turn_answer(
        &mut self,
        streaming: bool,
        turn: &mut TurnRuntime,
        options: &SubmitOptions,
        turn_number: u32,
    ) -> Result<TurnAnswer, TurnError> {
        let mut overflow_retries = 0u32;
        loop {
            let attempted = if streaming {
                self.send_request_streaming(turn, options)
                    .await
                    .map(TurnAnswer::from_streamed)
            } else {
                self.send_request(turn, options)
                    .await
                    .map(TurnAnswer::from_blocking)
            };
            match attempted {
                Ok(answer) => return Ok(answer),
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
        }
    }
}

/// What one request for a turn produced, in either pipeline.
///
/// The blocking and streaming request paths return different types, which is
/// why the turn body existed twice. Both normalize into this shape; the
/// fields only the streaming transport can fill — early-executed calls, their
/// results, and the error of a stream that died mid-answer — stay empty and
/// `None` on the blocking one, which is exactly how the blocking path used to
/// behave.
struct TurnAnswer {
    content: String,
    tool_calls: Vec<ToolCall>,
    /// Calls that were executed while the stream was still running.
    early_calls: Vec<ToolCall>,
    early_results: Vec<ToolResult>,
    usage: UsageSummary,
    stop_reason: String,
    /// Why the stream died before the provider finished the answer, when it
    /// did; `None` on the blocking path, where there is no stream to lose.
    stream_error: Option<String>,
    thinking: Option<ThinkingBlock>,
    server_blocks: Vec<(usize, serde_json::Value)>,
}

impl TurnAnswer {
    /// Normalize a blocking response.
    fn from_blocking(response: ApiResponse) -> Self {
        Self {
            content: response.content,
            tool_calls: response.tool_calls,
            early_calls: Vec::new(),
            early_results: Vec::new(),
            usage: response.usage,
            stop_reason: response.stop_reason,
            stream_error: None,
            thinking: response.thinking,
            server_blocks: response.server_blocks,
        }
    }

    /// Normalize a streamed response.
    fn from_streamed(response: StreamedResponse) -> Self {
        let StreamedResponse {
            content,
            tool_calls,
            early_calls,
            early_results,
            usage,
            stop_reason,
            stream_error,
            thinking,
            server_blocks,
        } = response;
        Self {
            content,
            tool_calls,
            early_calls,
            early_results,
            usage,
            stop_reason,
            stream_error,
            thinking,
            server_blocks,
        }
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
///
/// The default is sized for outages measured in minutes rather than seconds:
/// a gateway that answers `429 Upstream model provider is temporarily
/// unavailable` for several minutes at a time (measured 2026-12-28: bursts of
/// 4-11 minutes, through which the per-request retry budget alone gave up)
/// killed multi-hour trials after the old three-retry allowance ran out in
/// about two minutes. Eight retries with a five-minute cap ride out roughly
/// eighteen minutes of outage while still ending the run eventually. The
/// allowance is configurable through [`OUTAGE_RETRIES_ENV`].
pub const MAX_UNAVAILABLE_RETRIES: u32 = 8;

/// Environment override for [`OutageRetryPolicy::max_retries`].
///
/// A non-negative integer: `0` disables the outage retry entirely. Invalid
/// values are ignored with a warning and leave the default in place.
pub const OUTAGE_RETRIES_ENV: &str = "CODAPE_OUTAGE_RETRIES";

/// Environment override for [`OutageRetryPolicy::base`], in milliseconds.
pub const OUTAGE_RETRY_BASE_MS_ENV: &str = "CODAPE_OUTAGE_RETRY_BASE_MS";

/// Environment override for [`OutageRetryPolicy::ceiling`], in milliseconds.
pub const OUTAGE_RETRY_CEILING_MS_ENV: &str = "CODAPE_OUTAGE_RETRY_CEILING_MS";

/// The bounded allowance a run has for riding out a provider outage.
///
/// The retry budget inside one request already covers a short blip, so by the
/// time a turn sees `ApiUnavailable` the provider has been failing for several
/// attempts. These gaps are deliberately longer than a single request's
/// backoff: a gateway that is down for a minute should not burn the whole
/// allowance in a second, and one that is down for ten minutes should still be
/// waited for rather than ending a session that holds hours of work.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OutageRetryPolicy {
    /// Consecutive unavailable turns re-asked before the run ends.
    pub max_retries: u32,
    /// Gap before the first re-ask; doubles per retry, capped at `ceiling`.
    pub base: std::time::Duration,
    /// Longest gap between two re-asks.
    pub ceiling: std::time::Duration,
}

impl Default for OutageRetryPolicy {
    fn default() -> Self {
        Self {
            max_retries: MAX_UNAVAILABLE_RETRIES,
            base: UNAVAILABLE_RETRY_BASE,
            ceiling: UNAVAILABLE_RETRY_CEILING,
        }
    }
}

impl OutageRetryPolicy {
    /// The policy from the process environment, falling back to the defaults.
    #[must_use]
    pub fn from_env() -> Self {
        Self::from_lookup(|name| std::env::var(name).ok())
    }

    /// Build a policy from a name-to-value lookup.
    ///
    /// Split from [`Self::from_env`] so parsing and the fallback for invalid
    /// values are tested without mutating the process environment.
    #[must_use]
    pub fn from_lookup(lookup: impl Fn(&str) -> Option<String>) -> Self {
        let defaults = Self::default();
        Self {
            max_retries: parse_outage_u32(&lookup, OUTAGE_RETRIES_ENV)
                .unwrap_or(defaults.max_retries),
            base: parse_outage_millis(&lookup, OUTAGE_RETRY_BASE_MS_ENV).unwrap_or(defaults.base),
            ceiling: parse_outage_millis(&lookup, OUTAGE_RETRY_CEILING_MS_ENV)
                .unwrap_or(defaults.ceiling),
        }
    }

    /// The delay before re-asking after `retries_already_run` failed attempts.
    #[must_use]
    pub fn delay(&self, retries_already_run: u32) -> std::time::Duration {
        // The exponent is clamped so a large count cannot overflow the shift;
        // the ceiling bounds the result. Six doublings from the 5 s default
        // reach the 300 s ceiling.
        let factor = 1u32 << retries_already_run.min(16);
        self.base.saturating_mul(factor).min(self.ceiling)
    }

    /// The total time spent sleeping through the full allowance.
    ///
    /// Excludes the time each failed request itself takes; it is the lower
    /// bound on how long a continuous outage is tolerated.
    #[must_use]
    pub fn total_delay(&self) -> std::time::Duration {
        (0..self.max_retries).fold(std::time::Duration::ZERO, |total, attempt| {
            total.saturating_add(self.delay(attempt))
        })
    }
}

fn parse_outage_u32(lookup: &impl Fn(&str) -> Option<String>, name: &str) -> Option<u32> {
    let value = lookup(name)?;
    if let Ok(parsed) = value.trim().parse::<u32>() {
        Some(parsed)
    } else {
        tracing::warn!(
            env = name,
            value = %value,
            "ignoring invalid outage retry setting"
        );
        None
    }
}

fn parse_outage_millis(
    lookup: &impl Fn(&str) -> Option<String>,
    name: &str,
) -> Option<std::time::Duration> {
    parse_outage_u32(lookup, name).map(|ms| std::time::Duration::from_millis(u64::from(ms)))
}
