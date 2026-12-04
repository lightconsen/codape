//! The request pipelines: one blocking, one streaming.
//!
//! `send_request` wraps `send_request_inner` to attribute the call's wall
//! clock to the turn's provider time; the streaming twin does the same while
//! assembling the answer from `StreamEvent`s, executing tools early as they
//! complete, and recording what a stream that died mid-answer reported. The
//! failure classification a turn acts on (`TurnError`) and the fallback-model
//! decision live beside them, because that is where they are exercised.
//! Split out of the engine monolith (§6.5).

use super::{
    ApiError, ApiResponse, EngineEvent, Instant, MAX_EMPTY_ANSWER_RETRIES, QueryEngine,
    StreamEvent, StreamTextMerger, StreamedResponse, StreamingToolCallAssembler, SubmitOptions,
    TurnError, TurnRuntime, fallback_after_model_error, hook_events, produced_output,
    retry_ceiling,
};
use crate::types::{ModelId, ToolCall, ToolResult, UsageSummary};

impl QueryEngine {
    /// Send the request to the API.
    /// Send the request using the blocking API.
    ///
    /// Wraps [`send_request_inner`](Self::send_request_inner) to attribute the
    /// call's wall clock to the turn's provider time. Timing lives here rather
    /// than at the call sites so the overflow retry, the elicitation re-send
    /// and the compaction recovery all land in the turn that paid for them.
    pub(super) async fn send_request(
        &mut self,
        turn: &TurnRuntime,
        options: &SubmitOptions,
    ) -> Result<ApiResponse, TurnError> {
        let started = Instant::now();
        let result = self.send_request_inner(turn, options).await;
        self.cost_tracker.record_model_time(started.elapsed());
        result
    }

    async fn send_request_inner(
        &mut self,
        turn: &TurnRuntime,
        options: &SubmitOptions,
    ) -> Result<ApiResponse, TurnError> {
        let system = turn
            .messages
            .iter()
            .filter(|m| matches!(m.role, crate::types::Role::System))
            .filter_map(|m| match &m.content {
                crate::types::MessageContent::Text(t) => Some(t.clone()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n\n");

        let messages = Self::provider_messages(&turn.messages);

        let tools = self.request_tools();
        let request_client = self
            .api_client
            .with_request_context(self.build_request_context(
                self.current_turn.load(std::sync::atomic::Ordering::SeqCst),
                options,
            ));
        // Mark the request time: a successful response refreshes the provider's
        // prompt cache, and the TTL trigger measures idleness from here.
        self.note_request_started();
        // Record what this request covers before it is sent: the anchor pairs
        // with the provider's measurement of exactly these messages.
        self.record_request_shape(turn);
        let response = match request_client
            .create_message(&system, &messages, &self.model, self.max_tokens, &tools)
            .await
        {
            Ok(resp) => resp,
            Err(error) => {
                let Some(fallback) = self.fallback_for_api_error(&error) else {
                    return Err(self.turn_error_from_api_error(error).await);
                };
                // One retry of the same request. Switching the engine's model
                // means this turn and every later request stay on the fallback.
                self.switch_to_fallback_model(fallback);
                match request_client
                    .create_message(&system, &messages, &self.model, self.max_tokens, &tools)
                    .await
                {
                    Ok(resp) => resp,
                    Err(error) => return Err(self.turn_error_from_api_error(error).await),
                }
            }
        };

        self.record_prompt_tokens(turn, &response.usage);

        // Cache successful response for graceful degradation
        self.last_successful_response = Some((response.content.clone(), response.usage));

        // Emit text delta event
        let _ = self
            .event_tx
            .send(EngineEvent::TextDelta(response.content.clone()));

        Ok(response)
    }

    /// Send the request using streaming API.
    ///
    /// Returns the accumulated text content, deferred tool calls (for batch
    /// execution after the stream), early-executed tool results, and usage.
    ///
    /// The wrapper attributes the stream's wall clock to the turn's provider
    /// time, minus any time spent executing tool calls inside the stream: with
    /// early execution on, a tool runs while the provider is still delivering
    /// the rest of the answer, and counting that wall clock twice would make
    /// `model_ms + tool_ms` exceed the turn's total.
    pub(super) async fn send_request_streaming(
        &mut self,
        turn: &mut TurnRuntime,
        options: &SubmitOptions,
    ) -> Result<StreamedResponse, TurnError> {
        let started = Instant::now();
        let before = self.early_tool_time;
        let result = self.send_request_streaming_inner(turn, options).await;
        // This call's own tool time, not the turn's: a re-send inside the turn
        // must not have its overlap subtracted from the wrong request.
        let overlapped = self.early_tool_time.saturating_sub(before);
        self.cost_tracker
            .record_model_time(started.elapsed().saturating_sub(overlapped));
        result
    }

    async fn send_request_streaming_inner(
        &mut self,
        turn: &mut TurnRuntime,
        options: &SubmitOptions,
    ) -> Result<StreamedResponse, TurnError> {
        use futures::StreamExt;
        use std::collections::HashSet;

        /// Maximum total attempts for a streaming request:
        /// 1 initial + `MAX_STREAM_ATTEMPTS - 1` auto-retries.
        const MAX_STREAM_ATTEMPTS: u32 = 3;

        let system = turn
            .messages
            .iter()
            .filter(|m| matches!(m.role, crate::types::Role::System))
            .filter_map(|m| match &m.content {
                crate::types::MessageContent::Text(t) => Some(t.clone()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n\n");

        let messages = Self::provider_messages(&turn.messages);
        let tools = self.request_tools();

        // Text survives a retry. A stream cannot be resumed at an offset —
        // the retry re-requests the turn — but what the first attempt already
        // delivered is kept and merged with what the retry produces, so an
        // interruption costs the reader nothing that had already arrived.
        // `StreamTextMerger` emits only the growth, once per delta.
        let mut stream_text = StreamTextMerger::new();
        // Thinking needs the same de-duplication, for the same reason: a retry
        // regenerates it from the top, and a UI that appended every delta
        // would show the reasoning twice.
        let mut stream_thinking = StreamTextMerger::new();

        // The stream's usage report describes the request below, so the anchor
        // has to be taken before the first byte arrives.
        self.record_request_shape(turn);

        let mut attempt: u32 = 0;
        loop {
            attempt += 1;
            // A retry regenerates the answer from the top; start comparing
            // again from the first character.
            stream_text.begin_attempt();
            stream_thinking.begin_attempt();
            let request_client = self
                .api_client
                .with_request_context(self.build_request_context(
                    self.current_turn.load(std::sync::atomic::Ordering::SeqCst),
                    options,
                ));
            let mut stream = request_client
                .create_message_streaming(&system, &messages, &self.model, self.max_tokens, &tools)
                .await;
            self.note_request_started();

            // Per-attempt state. Text is merged into `stream_text` as it
            // arrives; tool calls are the attempt's own — a retry re-asks the
            // model, and executing a call twice because two attempts both
            // proposed it would double its side effects.
            let mut assembler = StreamingToolCallAssembler::new();
            let mut usage = UsageSummary {
                input_tokens: 0,
                output_tokens: 0,
                cache_read_tokens: 0,
                cache_creation_tokens: 0,
            };
            let mut early_calls: Vec<ToolCall> = Vec::new();
            let mut early_results: Vec<ToolResult> = Vec::new();
            let mut deferred_calls: Vec<ToolCall> = Vec::new();
            // Blocks the provider produced by running its own tools. They are
            // kept in the order the provider emitted them: the assistant turn
            // is replayed verbatim, and a `_tool_result` before the
            // `server_tool_use` that asked for it is not a turn the provider
            // will accept back.
            let mut server_blocks: Vec<(usize, serde_json::Value)> = Vec::new();
            let mut stream_failed = false;
            // The message is what turns a failed stream into a reported error
            // instead of an empty, apparently successful turn.
            let mut stream_error: Option<String> = None;
            // The failure itself, kept so the turn can classify it. Reading
            // the rendered message would make "the provider was unreachable
            // for every attempt" indistinguishable from "the provider
            // rejected the request", and those two want opposite handling:
            // one ends the run, the other is worth re-asking.
            let mut stream_failure: Option<crate::api_client::ApiError> = None;
            let mut stop_reason: Option<String> = None;
            let mut retry_requested = false;

            while let Some(event) = stream.next().await {
                // Stop reading a stream the person has asked to abandon: the
                // rest of it is tokens nobody is waiting for.
                if self.interrupt.is_interrupted() {
                    stream_failed = true;
                    break;
                }
                match event.clone() {
                    StreamEvent::TextDelta(ref delta) => {
                        if let Some(new_text) = stream_text.push_delta(delta) {
                            let _ = self.event_tx.send(EngineEvent::TextDelta(new_text));
                        }
                    }
                    StreamEvent::ThinkingDelta(ref delta) => {
                        // The assembler accumulates thinking for the
                        // round-trip below; this branch is what puts it on
                        // screen. Both see every delta: one keeps the block
                        // that goes back to the provider, the other emits
                        // the growth the reader has not had yet.
                        if let Some(new_text) = stream_thinking.push_delta(delta) {
                            let _ = self.event_tx.send(EngineEvent::ThinkingDelta(new_text));
                        }
                    }
                    // Tool-call blocks are assembled elsewhere: the start is
                    // ignored and completion is handled below via
                    // assembler.process_event. Pending tool calls are
                    // finalized after the loop.
                    StreamEvent::ToolCallBlockStart { .. }
                    | StreamEvent::ToolCallBlockEnd { .. }
                    | StreamEvent::StreamEnd
                    | StreamEvent::SignatureDelta(_) => {}
                    // A server-tool block needs no local work: the provider
                    // already ran the call. It is kept — with how much text
                    // had arrived before it — so the assistant turn that
                    // contains it can be sent back in the order it was
                    // produced.
                    StreamEvent::ServerBlock(ref block) => {
                        let offset = stream_text.delivered().len();
                        server_blocks.push((offset, block.clone()));
                    }
                    StreamEvent::ToolCallInputDelta { ref id, ref delta } => {
                        tracing::trace!("tool call input delta for {id}: {} bytes", delta.len());
                    }
                    StreamEvent::UsageSummary(ref u) => {
                        usage = *u;
                    }
                    StreamEvent::StopReason(ref r) => {
                        stop_reason = Some(r.clone());
                    }
                    StreamEvent::Error(ref e) => {
                        // A retry re-asks the model and re-runs what it
                        // proposes. If this attempt already executed a tool,
                        // retrying can repeat its side effects, so the partial
                        // result is returned instead.
                        //
                        // Model unavailability gets one dedicated retry with
                        // the fallback model, independent of the transient
                        // retry budget below. Switching the engine's model
                        // makes a second fallback attempt impossible.
                        if early_calls.is_empty()
                            && let Some(fallback) = self.fallback_for_api_error(e)
                        {
                            self.switch_to_fallback_model(fallback);
                            let _ = self.event_tx.send(EngineEvent::StreamInterrupted {
                                reason: "error".into(),
                                partial_len: stream_text.delivered().len(),
                                will_retry: true,
                            });
                            retry_requested = true;
                            break;
                        }
                        if early_calls.is_empty()
                            && attempt < MAX_STREAM_ATTEMPTS
                            && crate::api_client::is_retryable(e)
                        {
                            tracing::warn!(
                                "streaming network error on attempt {attempt} ({} bytes received): {e} — re-requesting",
                                stream_text.delivered().len()
                            );
                            let _ = self.event_tx.send(EngineEvent::StreamInterrupted {
                                reason: "error".into(),
                                partial_len: stream_text.delivered().len(),
                                will_retry: true,
                            });
                            tokio::time::sleep(std::time::Duration::from_millis(
                                500u64 << (attempt - 1),
                            ))
                            .await;
                            retry_requested = true;
                            // Text carries into the retry; the attempt's tool
                            // calls do not (see the note above the loop).
                            break;
                        }
                        tracing::warn!(
                            "streaming network error ({} bytes received so far): {e}",
                            stream_text.delivered().len()
                        );
                        stream_error = Some(e.to_string());
                        stream_failure = Some(e.clone());
                        stream_failed = true;
                        // Fail-open: stop consuming the stream but return
                        // whatever partial text and tool calls we have.
                        break;
                    }
                }

                // Process event through assembler and, when
                // `streaming_tool_execution` is on, execute completed tool
                // calls immediately while the stream is still running. With
                // it off the assembler still records the calls; they flow
                // through `take_completed` below and execute once the stream
                // has finished.
                for call in assembler.process_event(event) {
                    if !self.streaming_tool_execution {
                        continue;
                    }
                    let recorded = call.clone();
                    let tool_started = Instant::now();
                    let outcome = self.execute_early_tool_call(turn, call, options).await;
                    self.note_early_tool_time(tool_started.elapsed());
                    match outcome {
                        Ok(Some(result)) => {
                            early_calls.push(recorded);
                            early_results.push(result);
                        }
                        Ok(None) => { /* deferred — call already tracked */ }
                        Err(e) => {
                            // An error here is not a reason to drop the call:
                            // the model still has to see a result for the
                            // tool_use, or the history is an invalid pair.
                            tracing::warn!("early tool execution failed: {e}");
                            let id = recorded.id.clone();
                            early_calls.push(recorded);
                            early_results.push(ToolResult {
                                tool_call_id: id,
                                output: format!("tool execution failed: {e}"),
                                is_error: true,
                                images: Vec::new(),
                            });
                        }
                    }
                }
            }

            if !retry_requested {
                // Stream ended — finalize any remaining pending calls. The
                // assembler must see `StreamEnd` either way; whether the
                // finalized calls execute now or after the stream is what
                // `streaming_tool_execution` decides. An interrupt changes
                // that: the person asked for the side effects to stop, so the
                // finalized calls stay deferred — and the deferred executor
                // checks the interrupt again before running any of them.
                let finalized = assembler.process_event(StreamEvent::StreamEnd);
                for call in finalized {
                    if !self.streaming_tool_execution || self.interrupt.is_interrupted() {
                        continue;
                    }
                    let recorded = call.clone();
                    let tool_started = Instant::now();
                    let outcome = self.execute_early_tool_call(turn, call, options).await;
                    self.note_early_tool_time(tool_started.elapsed());
                    match outcome {
                        Ok(Some(result)) => {
                            early_calls.push(recorded);
                            early_results.push(result);
                        }
                        Ok(None) => { /* deferred */ }
                        Err(e) => {
                            tracing::warn!("early tool execution failed: {e}");
                            let id = recorded.id.clone();
                            early_calls.push(recorded);
                            early_results.push(ToolResult {
                                tool_call_id: id,
                                output: format!("tool execution failed: {e}"),
                                is_error: true,
                                images: Vec::new(),
                            });
                        }
                    }
                }
            }

            // A retryable mid-stream error with retry attempts left:
            // restart the request from scratch.
            if retry_requested {
                continue;
            }

            self.record_prompt_tokens(turn, &usage);

            // Partition completed calls: early-executed vs deferred.
            let early_ids: HashSet<String> = early_results
                .iter()
                .map(|r| r.tool_call_id.clone())
                .collect();
            let all_completed = assembler.take_completed();
            for call in all_completed {
                if !early_ids.contains(&call.id) {
                    deferred_calls.push(call);
                }
            }

            if stream_failed
                && stream_text.delivered().is_empty()
                && early_results.is_empty()
                && deferred_calls.is_empty()
                // A prompt the provider rejected does not fit any better as a
                // non-streamed request — it is the same prompt. Leave the
                // failure to the classification below, which maps an overflow
                // to the recoverable `ContextOverflow` the turn loop compacts
                // and retries on. This fallback used to swallow the overflow:
                // it re-requested, accepted whatever came back, and the
                // window the provider had just stated was never learned.
                && stream_failure.as_ref().is_none_or(|failure| {
                    crate::context_overflow::detect_from_error(failure).is_none()
                })
            {
                tracing::info!(
                    "streaming request yielded no usable events; retrying same turn non-streaming"
                );
                if let Ok(resp) = self.send_request(turn, options).await {
                    // The fallback keeps the response's own stop reason: a
                    // truncated answer is still truncated when it arrives this
                    // way.
                    return Ok(StreamedResponse {
                        content: resp.content,
                        tool_calls: resp.tool_calls,
                        early_calls: Vec::new(),
                        early_results: Vec::new(),
                        usage: resp.usage,
                        stop_reason: resp.stop_reason,
                        // The blocking path completed: whatever it reports
                        // about the answer is its own.
                        stream_error: None,
                        thinking: resp.thinking,
                        // The blocking response carries its own server
                        // blocks; the ones this attempt saw belong to a
                        // stream that produced nothing usable.
                        server_blocks: resp.server_blocks,
                    });
                }
            }

            // An interrupt is not a failure: nothing is wrong, the person
            // asked for this to stop, and saying "error" would send whoever
            // reads the event looking for a fault.
            if self.interrupt.is_interrupted() {
                let _ = self.event_tx.send(EngineEvent::StreamInterrupted {
                    reason: "user".into(),
                    partial_len: stream_text.delivered().len(),
                    will_retry: false,
                });
                // Whatever arrived before the interrupt is kept: a partial
                // answer is what the person asked to stop at, and throwing it
                // away would lose the tokens they already paid for.
                return Ok(StreamedResponse {
                    content: stream_text.into_delivered(),
                    tool_calls: deferred_calls,
                    early_calls,
                    early_results,
                    usage,
                    stop_reason: stop_reason.unwrap_or_else(|| "interrupted".to_string()),
                    // Not truncation: the person asked for the answer to
                    // stop, and `UserInterrupted` is what reports that.
                    stream_error: None,
                    thinking: assembler.thinking(),
                    server_blocks,
                });
            }

            if stream_failed {
                let _ = self.event_tx.send(EngineEvent::StreamInterrupted {
                    reason: "error".into(),
                    partial_len: stream_text.delivered().len(),
                    will_retry: false,
                });
            } else if matches!(stop_reason.as_deref(), Some("max_tokens" | "length")) {
                // Legitimate provider-completed truncation: not an error and
                // not retryable (re-requesting would loop and double cost).
                let _ = self.event_tx.send(EngineEvent::StreamInterrupted {
                    reason: stop_reason.clone().unwrap_or_default(),
                    partial_len: stream_text.delivered().len(),
                    will_retry: false,
                });
            }

            let content = stream_text.into_delivered();
            // A failed stream that produced nothing usable is an error, not an
            // empty "end_turn". Reporting it as a finished turn let the caller
            // start another request, which is why a non-retryable HTTP 400
            // looked like a hang instead of failing the turn.
            if stream_failed
                && content.is_empty()
                && deferred_calls.is_empty()
                && early_results.is_empty()
            {
                let message = stream_error
                    .clone()
                    .unwrap_or_else(|| "the provider returned no response".to_string());
                // A stream that failed because the prompt does not fit is not
                // a malformed request: the provider stated its limit, and the
                // turn can retry after compacting.
                // Parse the provider's own error, not the rendered sentence:
                // the sentence carries the same Display prefix the blocking
                // path used to.
                if let Some(overflow) = stream_failure
                    .as_ref()
                    .and_then(crate::context_overflow::detect_from_error)
                {
                    return Err(TurnError::ContextOverflow {
                        message,
                        actual: overflow.actual,
                        limit: overflow.limit,
                    });
                }
                // Classify the failure itself rather than the sentence it
                // rendered as. This used to be a blanket `Fatal`, so a
                // provider that stayed unreachable for the whole streaming
                // retry budget ended the *run* — the one case
                // `ApiUnavailable` exists to describe and the turn loop can
                // now re-ask. A rejected request still fails immediately:
                // `turn_error_from_api_error` maps only exhaustion and
                // retryable classes to an outage.
                if let Some(failure) = stream_failure {
                    return Err(self.turn_error_from_api_error(failure).await);
                }
                return Err(TurnError::Fatal { message });
            }

            // A clean stream can still carry no answer: a provider that ends
            // after a thinking block, or a gateway that closes the body early,
            // produces neither text nor a tool call. That used to fall through
            // as `end_turn`, and because the thinking block is stored as an
            // assistant message the turn loop saw "the last message is not a
            // tool result" and broke with `Completed` — a headless run that
            // wrote nothing exited 0 with an empty result (gpt2-codegolf in
            // terminal-bench). An empty answer is not a completion: ask once
            // more, then fail the turn.
            //
            // A truncated (`max_tokens`) empty answer used to be excluded from
            // this, on the grounds that retrying would spend the same budget
            // again. That is right when the ceiling cannot move — but a
            // reasoning model that spent 32 768 tokens thinking and emitted
            // nothing is exactly the case where a larger ceiling is the fix,
            // and where reporting "your answer was cut off" describes an
            // answer that never existed. So the distinction is not
            // truncated-or-not but *whether there is anywhere to go*:
            // [`retry_ceiling`] offers a bigger ceiling only when the request
            // can carry one, and a turn with no room left is reported as the
            // no-op it was (see `TokenLimitStop { produced: false }`).
            let empty_answer = content.trim().is_empty()
                && deferred_calls.is_empty()
                && early_calls.is_empty()
                && early_results.is_empty();
            if empty_answer {
                // The reason string is the provider's word; a gateway can
                // normalize a cut-off to `stop` and leave the ceiling as the
                // only witness. An output count at or above the ceiling is a
                // truncation whatever the reason claims.
                let ceiling_filled = usage.output_tokens >= self.max_tokens as usize;
                let truncated = ceiling_filled
                    || matches!(stop_reason.as_deref(), Some("max_tokens" | "length"));
                // Only a truncated turn has something to gain from a larger
                // ceiling; an `end_turn` that produced nothing is the
                // provider's answer, not a limit.
                let retry = truncated
                    .then(|| {
                        retry_ceiling(
                            self.max_tokens,
                            self.turn_context_tokens(turn),
                            self.context_window(),
                        )
                    })
                    .flatten()
                    .filter(|_| turn.empty_answer_retries < MAX_EMPTY_ANSWER_RETRIES);
                if let Some(ceiling) = retry {
                    turn.empty_answer_retries += 1;
                    let previous = self.max_tokens;
                    tracing::warn!(
                        previous,
                        ceiling,
                        "the turn produced nothing and was cut off at {previous}; re-asking with {ceiling}"
                    );
                    self.max_tokens = ceiling;
                    let retried = self.send_request(turn, options).await;
                    // The raised ceiling is a retry, not a decision: leaving it
                    // in place would make the next request carry a number
                    // chosen for a failure that has already been resolved.
                    self.max_tokens = previous;
                    let retried = retried?;
                    if produced_output(&retried.content, retried.tool_calls.len()) {
                        return Ok(StreamedResponse {
                            content: retried.content,
                            tool_calls: retried.tool_calls,
                            early_calls: Vec::new(),
                            early_results: Vec::new(),
                            usage: retried.usage,
                            stop_reason: retried.stop_reason,
                            stream_error: None,
                            thinking: retried.thinking,
                            // The blocking retry answered, so the turn is
                            // its own — the failed stream contributed
                            // nothing but the request that led here.
                            server_blocks: retried.server_blocks,
                        });
                    }
                    // Still nothing, at a ceiling this request could not have
                    // carried a second time. Report what actually happened
                    // rather than the generic empty-response error: the
                    // provider answered, and the budget is where it went.
                    //
                    // The stop reason stays the original one when there is one.
                    // A provider that answers `end_turn` with no content would
                    // otherwise report `Completed`, which is the empty-answer
                    // exit this whole branch exists to prevent.
                    let stop_reason = stop_reason.unwrap_or(retried.stop_reason);
                    return Ok(StreamedResponse {
                        content: retried.content,
                        tool_calls: retried.tool_calls,
                        early_calls: Vec::new(),
                        early_results: Vec::new(),
                        usage: retried.usage,
                        stop_reason,
                        stream_error: None,
                        thinking: retried.thinking,
                        server_blocks: retried.server_blocks,
                    });
                }
                if truncated {
                    // No room for a larger ceiling: end the turn as the no-op
                    // it was. The response is returned unchanged so the caller
                    // reports `TokenLimitStop { produced: false }` and the host
                    // can tell this apart from a truncated answer.
                    return Ok(StreamedResponse {
                        content,
                        tool_calls: deferred_calls,
                        early_calls,
                        early_results,
                        usage,
                        stop_reason: stop_reason.unwrap_or_else(|| "end_turn".to_string()),
                        // Empty: there is no answer to call incomplete.
                        stream_error: None,
                        thinking: assembler.thinking(),
                        server_blocks,
                    });
                }
                tracing::warn!(
                    "provider ended the turn with no content and no tool call; retrying non-streaming"
                );
                let retried = self.send_request(turn, options).await?;
                if produced_output(&retried.content, retried.tool_calls.len()) {
                    return Ok(StreamedResponse {
                        content: retried.content,
                        tool_calls: retried.tool_calls,
                        early_calls: Vec::new(),
                        early_results: Vec::new(),
                        usage: retried.usage,
                        stop_reason: retried.stop_reason,
                        stream_error: None,
                        thinking: retried.thinking,
                        server_blocks: retried.server_blocks,
                    });
                }
                return Err(TurnError::Fatal {
                    message: "the provider returned an empty response".to_string(),
                });
            }

            return Ok(StreamedResponse {
                content,
                tool_calls: deferred_calls,
                early_calls,
                early_results,
                usage,
                // The fail-open path is why this field exists. A stream that
                // died without saying whether it was done has no stop reason
                // of its own, so `end_turn` is filled in — the word a
                // finished answer uses. `stream_error` carries the fact the
                // stop reason cannot.
                stop_reason: stop_reason.unwrap_or_else(|| "end_turn".to_string()),
                stream_error,
                thinking: assembler.thinking(),
                server_blocks,
            });
        }
    }

    /// Replace the elicitation handler — how the engine asks the person a
    /// question mid-turn.
    /// The model to retry with for this failure, if the primary is unavailable.
    fn fallback_for_api_error(&self, error: &ApiError) -> Option<ModelId> {
        fallback_after_model_error(
            &self.model,
            self.fallback_model.as_ref(),
            &error.to_string(),
        )
    }

    /// Switch the engine to the fallback model for this and later requests.
    fn switch_to_fallback_model(&mut self, fallback: ModelId) {
        tracing::warn!(
            primary = %self.model.0,
            fallback = %fallback.0,
            "primary model unavailable; retrying once with the fallback model"
        );
        self.model = fallback;
    }

    /// Classify a provider failure the way the turn loop expects.
    ///
    /// A retry-exhausted provider failure is the one case that also raises an
    /// advisory [`EngineEvent::Notification`], so the `Notification` hook fires
    /// with the same message the UI is shown.
    async fn turn_error_from_api_error(&self, error: ApiError) -> TurnError {
        match error {
            ApiError::RetryExhausted {
                attempts,
                last_error_message: _,
            } => {
                let message = format!(
                    "The AI service is temporarily unavailable after {attempts} attempts. Please try again later."
                );
                let _ = self.event_tx.send(EngineEvent::Notification {
                    message: message.clone(),
                });
                let mut ctx = std::collections::HashMap::new();
                ctx.insert("notification".to_string(), message.clone());
                let result = self
                    .fire_hook(hook_events::NOTIFICATION, &message, &ctx)
                    .await;
                if !result.errors.is_empty() {
                    tracing::warn!("Notification hook errors: {:?}", result.errors);
                }
                TurnError::ApiUnavailable { message }
            }
            // The provider said the input does not fit. That is recoverable —
            // compact and retry — and the message carries the real window.
            error
                if matches!(
                    crate::api_client::classify_error(&error),
                    crate::api_client::ErrorClass::ContextOverflow
                ) =>
            {
                let message = error.to_string();
                // Parse the provider's own message, not the Display: the
                // Display's `API error (400): ` prefix used to become the
                // learned window when the body named no limit.
                let overflow = crate::context_overflow::detect_from_error(&error);
                TurnError::ContextOverflow {
                    message,
                    actual: overflow.and_then(|o| o.actual),
                    limit: overflow.map_or(0, |o| o.limit),
                }
            }
            // A transport failure that ran out of retries is the same
            // question — try later — and is classified by kind rather than
            // by reading the message.
            error if crate::api_client::is_retryable(&error) => TurnError::ApiUnavailable {
                message: error.to_string(),
            },
            error => TurnError::Fatal {
                message: error.to_string(),
            },
        }
    }

    /// Set the maximum output tokens requested from the provider.
    pub const fn set_max_tokens(&mut self, max_tokens: u32) {
        self.max_tokens = max_tokens;
    }

    /// The maximum output tokens requested from the provider.
    #[must_use]
    pub const fn max_tokens(&self) -> u32 {
        self.max_tokens
    }
}
