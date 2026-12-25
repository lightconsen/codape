//! The context-overflow recovery pass: summarize the rejected interval,
//! retry with escalating compact strategies, and land the result back under
//! the context line. Split out of compaction.rs; the triggers, finish pass,
//! and heuristics stay there.

use crate::engine::{
    CompactOutcome, CompactResult, CompactStrategy, CompactTrigger, Message, MeteredClient,
    PromptCompiler, QueryEngine, SubmitOptions, SummaryOutcome, TurnError, TurnRuntime, TurnState,
    compact, compaction_event_from_outcome, escalate_compact_strategy, hook_events,
    summarize_conversation,
};
use crate::stop_hook::{self, StopHookContext, StopHookDecision};

impl QueryEngine {
    /// Summarize a conversation interval via the attached compaction
    /// backend (local/remote dual-track seam).
    ///
    /// With no backend attached this is exactly the built-in local LLM
    /// summary. With a backend attached, a backend failure or empty summary
    /// falls back to the built-in local path — the backend is an
    /// optimization, never a new failure mode. Both paths collapse to
    /// `Result<String, String>` so the PTL retry and rule-based fallback
    /// below treat them uniformly. No remote compaction implementation
    /// exists yet; a backend is opt-in via `set_compaction_backend` and
    /// absent by default.
    pub(in crate::engine) async fn summarize_for_compaction(
        &self,
        conversation: &str,
        max_tokens: u32,
    ) -> Result<String, String> {
        // The summary is a real LLM call the person pays for; meter it the
        // way the turn's main requests are metered (the audit's P2-4).
        let metered = MeteredClient::new(self.api_client.clone_box(), self.cost_tracker.clone());
        summarize_conversation(
            &metered,
            self.compaction_backend.as_ref(),
            conversation,
            max_tokens,
        )
        .await
    }

    /// React to a provider-reported context overflow.
    ///
    /// The provider's error is the one authoritative statement about how large
    /// its window is, so the first thing done here is learning it — every
    /// later request and every later compaction threshold uses the real value
    /// instead of the table's guess. Then the turn compacts once and returns,
    /// leaving the caller to retry the request.
    ///
    /// Returns the original error when no compaction happened, because
    /// retrying an unchanged request fails the same way and only spends a
    /// request.
    pub(in crate::engine) async fn recover_from_context_overflow(
        &mut self,
        turn: &mut TurnRuntime,
        error: TurnError,
        options: &SubmitOptions,
        turn_number: u32,
    ) -> Result<(), TurnError> {
        let TurnError::ContextOverflow { limit, .. } = &error else {
            return Err(error);
        };
        // The limit is the lesson; the measured input was the size just
        // rejected, and learning `max(actual, limit)` raised the window above
        // reality after every overflow. `learn_context_window` applies its
        // own plausibility floor and shrink-only rule.
        if *limit > 0 {
            self.learn_context_window(*limit);
        }
        if turn.recovery_count >= self.compact_config.max_recovery_retries {
            tracing::warn!(
                recovery_count = turn.recovery_count,
                "context overflow with the recovery budget spent — not compacting again"
            );
            return Err(error);
        }

        // The request provably does not fit: whatever the estimate says, a
        // pass that is worth trying must not be skipped as speculative.
        turn.provider_overflowed = true;

        // The turn is past `StartRequest` when the request fails, and the
        // recovery decision is only reachable from there.
        turn.transition_to(TurnState::CompactRecovery);
        let outcome = self
            .run_compact_recovery(turn, options, turn_number, CompactTrigger::TokenThreshold)
            .await;
        if let Some(reason) = outcome.failure_message() {
            // The breaker says compaction has stopped trying; the provider's
            // overflow is still the reason this turn failed, and it is the
            // reason the caller can act on.
            if outcome.is_circuit_breaker_open() {
                return Err(error);
            }
            return Err(TurnError::Fatal { message: reason });
        }
        if !matches!(outcome, CompactOutcome::Compacted { .. }) {
            tracing::warn!(
                outcome = ?outcome,
                "context overflow: compaction made no progress — failing the turn"
            );
            return Err(error);
        }
        Ok(())
    }

    /// Run compact recovery when context is too large.
    ///
    /// Returns a named [`CompactOutcome`] for every path, including the ones
    /// that do nothing: "why compaction did not happen" is a question a caller
    /// and a test both need answered, and a log line answers it for neither.
    /// Run compact recovery and report its outcome on the event stream.
    ///
    /// Every path through the recovery — including the ones that do nothing —
    /// emits a [`CompactionEvent`], so a caller can observe why compaction did
    /// or did not happen.
    pub(in crate::engine) async fn run_compact_recovery(
        &mut self,
        turn: &mut TurnRuntime,
        options: &SubmitOptions,
        turn_number: u32,
        trigger: CompactTrigger,
    ) -> CompactOutcome {
        let outcome = self
            .run_compact_recovery_inner(turn, options, turn_number, trigger)
            .await;
        self.emit_compaction(compaction_event_from_outcome(&outcome));
        outcome
    }

    #[allow(clippy::unused_async)]
    pub(in crate::engine) async fn run_compact_recovery_inner(
        &mut self,
        turn: &mut TurnRuntime,
        _options: &SubmitOptions,
        _turn_number: u32,
        trigger: CompactTrigger,
    ) -> CompactOutcome {
        // Only the history is compactable: the preamble, the system prompt and
        // the per-turn injections around it are rebuilt next turn and would
        // both distort the estimate and be lost if the whole list were
        // replaced.
        let history = turn.history().to_vec();
        let prefix_tokens = turn.context_prefix_tokens();
        let estimated_tokens = PromptCompiler::estimate_message_tokens(&history) + prefix_tokens;
        // `estimated_tokens` is the heuristic over the message content; the
        // trigger that brought us here measured the whole request with the
        // provider's own count. They are different rulers: on JSON- and
        // code-heavy tool traffic the provider's tokenizer can report 30–40 %
        // more than `chars / 4`. The thresholds and the strategy ladder are
        // stated in the provider's units, so selection and the strategies'
        // targets are translated into heuristic units below; choosing either
        // from the raw heuristic made a context over the line look like it was
        // still in the `Ok` band and selected a pass that removed nothing.
        let measured_tokens = self.turn_context_tokens(turn);

        let breaker_open = turn.compact_failures >= self.compact_config.max_consecutive_failures;
        let budget_spent = turn.recovery_count >= self.compact_config.max_recovery_retries;
        // A spent budget or an open breaker is compaction's stop signal for
        // the *named* strategies, not permission to stop trying. The last
        // resort makes no model calls and cannot fail the way a summary can,
        // so it is always allowed one attempt — and at the blocked line it is
        // the difference between recovering and abandoning a productive run
        // a few hundred tokens over the line.
        let forced_last_resort =
            trigger == CompactTrigger::TokenThreshold && (breaker_open || budget_spent);

        if trigger == CompactTrigger::CacheTtl && breaker_open {
            return CompactOutcome::CircuitBreakerOpen {
                consecutive_failures: turn.compact_failures,
                max: self.compact_config.max_consecutive_failures,
            };
        }

        // A threshold pass can only rewrite the history. When everything that
        // is not history already fills the landing line, the smallest request
        // a pass could leave is still over it: the target in history space is
        // zero or negative. Running the pass would spend the recovery budget
        // and delete working context to prove arithmetic already known — and
        // then do it again next turn, which is exactly what a 32k guess on a
        // 128k model looked like from the outside (241 passes, 73 of them
        // removing nothing). Report it and let the caller decide; only the
        // blocked line makes it fatal.
        if trigger == CompactTrigger::TokenThreshold {
            let thresholds = self.compact_thresholds();
            // At the blocked line the request cannot be sent at all, and a
            // heavy pass that leaves the history above the landing line can
            // still bring it below the blocked one. Skipping there would turn
            // a recoverable turn into a failed one, so the arithmetic below
            // only stands down when the request can go out as it is.
            let blocked = thresholds.level(measured_tokens) == compact::ContextLevel::Blocked;
            let fixed_tokens =
                self.fixed_overhead_tokens(measured_tokens, estimated_tokens, prefix_tokens);
            let landing_tokens =
                self.heuristic_budget(thresholds.landing(), measured_tokens, estimated_tokens);
            let floor = estimated_tokens.saturating_sub(fixed_tokens) / 4;
            let minimum_tokens = fixed_tokens.saturating_add(floor);
            // When even the smallest possible request (the irreducible fixed
            // overhead plus the quarter-history floor) exceeds the window
            // itself, no pass can ever make it sendable. Retrying compaction
            // every turn just burns budget and working context — report it
            // instead, blocked line included. (A 32K-window stress run with a
            // 15-20K fixed prompt compacted on nearly every turn this way.)
            let window_tokens = self.context_window().tokens;
            let window_heuristic =
                self.heuristic_budget(window_tokens, measured_tokens, estimated_tokens);
            let fills_window = minimum_tokens >= window_heuristic;
            if fills_window
                || (!blocked && !turn.provider_overflowed && landing_tokens <= minimum_tokens)
            {
                tracing::warn!(
                    measured_tokens,
                    fixed_tokens,
                    landing_tokens,
                    minimum_tokens,
                    window_tokens,
                    fills_window,
                    "compaction cannot fit the request; its irreducible fixed part fills the window"
                );
                return CompactOutcome::Uncompactable {
                    fixed_tokens,
                    landing_tokens,
                    minimum_tokens,
                };
            }
        }

        // The strategy follows the trigger. A cold cache is a moment to tidy
        // up cheaply, not a reason to rewrite history: it takes the lightest
        // pass and never calls the summarizer. Crossing the token line takes
        // the strategy the thresholds name.
        // `Reactive` is the strategy for a response the model ran out of room
        // for. It has to see the actual stop reason, not a placeholder.
        let stop_reason = turn.last_stop_reason.as_deref().unwrap_or("end_turn");
        let mut strategy = match trigger {
            CompactTrigger::CacheTtl => CompactStrategy::Micro,
            CompactTrigger::TokenThreshold => self.context_window_resolver.as_ref().map_or_else(
                || {
                    compact::select_compact_strategy(
                        stop_reason,
                        measured_tokens,
                        &self.model,
                        &self.compact_config,
                    )
                },
                |resolver| {
                    compact::select_compact_strategy_with(
                        stop_reason,
                        measured_tokens,
                        &self.model,
                        &self.compact_config,
                        resolver,
                    )
                },
            ),
        };

        // Escalation: a pass that already ran and did not reach the line is
        // repeated with a cheaper, more aggressive strategy. Two `Auto` passes
        // in a row would spend the recovery budget on the same arithmetic that
        // just failed; the rule strategies are monotone in what they remove,
        // so stepping down the ladder is the move that can actually succeed.
        if trigger == CompactTrigger::TokenThreshold && !forced_last_resort {
            strategy = match turn.last_compact_strategy {
                Some(CompactStrategy::Micro) => CompactStrategy::Auto,
                Some(CompactStrategy::Auto | CompactStrategy::Reactive) => CompactStrategy::Snip,
                Some(CompactStrategy::Snip) => CompactStrategy::LastResort,
                _ => strategy,
            };
        }
        if forced_last_resort {
            strategy = CompactStrategy::LastResort;
        }

        // Execute Stop hook with dead loop protection
        let hook_ctx = StopHookContext {
            recovery_count: turn.recovery_count,
            max_recovery_retries: self.compact_config.max_recovery_retries,
            estimated_tokens,
            compact_strategy: strategy,
            stop_reason: stop_reason.to_string(),
        };
        let decision = stop_hook::evaluate_stop_hook(&hook_ctx);

        match decision {
            // The dead-loop guard is aimed at retrying the same paying
            // strategy. The last resort is local and free, and it is what an
            // exhausted budget leaves available, so the guard must not take
            // away the one attempt the budget did not spend.
            StopHookDecision::Terminate { reason } if !forced_last_resort => {
                tracing::warn!("Stop hook: {}", reason);
                return CompactOutcome::StopHookTerminated { reason };
            }
            StopHookDecision::Terminate { reason } => {
                tracing::warn!("Stop hook: {reason}; the last resort is still attempted");
            }
            StopHookDecision::Continue { .. } => {
                tracing::info!(
                    "CompactRecovery: applying {:?} strategy (estimated {} tokens, recovery #{})",
                    strategy,
                    estimated_tokens,
                    turn.recovery_count + 1,
                );
            }
        }

        // Fire PreCompact hook
        let mut ctx = std::collections::HashMap::new();
        ctx.insert("strategy".to_string(), format!("{strategy:?}"));
        ctx.insert("estimated_tokens".to_string(), estimated_tokens.to_string());
        ctx.insert("trigger".to_string(), format!("{trigger:?}"));
        let pre_compact_result = self
            .fire_hook(hook_events::PRE_COMPACT, "compact_recovery", &ctx)
            .await;
        if !pre_compact_result.errors.is_empty() {
            tracing::warn!("PreCompact hook errors: {:?}", pre_compact_result.errors);
        }

        // ── LLM summary compaction (preferred path) ──
        // Preserve head (first user message) and tail (recent turns) verbatim;
        // LLM-summarize the interval in between. Falls back to rule-based
        // strategies on any failure.
        //
        // The TTL trigger skips this: a summary is a model call, and a
        // proactive tidy-up is not worth one — and the lightest rule-based
        // pass is the whole point of compacting while the cache is cold.
        let tokens_before = estimated_tokens;
        let window = self.context_window().tokens;
        let summary_budget = self.compact_config.resolve_summary_input_budget(window);
        // The rule-based targets are computed before the summary path now:
        // the preserved tail is sized from the same landing line the rules
        // trim to, so both ways down the ladder leave the context near it.
        let (auto_target, snip_target) =
            self.rule_based_targets(measured_tokens, estimated_tokens, prefix_tokens);
        let window_tail = self.compact_config.resolve_summary_tail_tokens(window);
        let tail_tokens = Self::summary_tail_tokens(
            auto_target,
            window_tail,
            estimated_tokens.saturating_sub(prefix_tokens),
        );
        let split = compact::summary_split_with_tail_budget(
            &history,
            3,
            self.compact_config.keep_recent_messages,
            tail_tokens,
        );
        let summary_input = compact::build_summary_input(&history, &split, summary_budget);

        let mut summary_failure: Option<SummaryOutcome> = None;
        // The history the rule-based fallback compacts. A summary that did not
        // reach the line is still worth keeping — it elides the interval it
        // covered — so the heavier pass starts from it rather than from the
        // original history, which would throw the paid-for summary away.
        let mut escalated_history: Option<Vec<Message>> = None;
        // The summary is the preferred recovery even at the blocked line: it
        // is the one pass that fits mixed content, and the escalation loop
        // outside falls back to the rules when it fails. (A tight window can
        // make the compact and blocked lines nearly coincide, so a session
        // crossing the line may already be blocked — skipping the summary
        // there would leave nothing but the rules for exactly the sessions
        // that need the summary most.)
        if !forced_last_resort && trigger == CompactTrigger::TokenThreshold {
            if summary_input.len() >= 2 {
                // A summary computed in the background while the context was
                // still below the line describes this exact interval: the
                // whole point of making it early is that this turn does not
                // have to wait for the round-trip. An interval that moved on
                // since is not used — it would elide messages it never saw.
                let prefetched = self.take_matching_summary(&history, &split);
                if prefetched.is_some() {
                    tracing::debug!("CompactRecovery: using the pre-generated summary");
                }
                // PTL resilience: if the summary request fails (e.g., the input
                // itself is too long), retry once with half the input budget —
                // `build_summary_input` re-caps by dropping the oldest messages.
                let mut summary_result = match &prefetched {
                    Some((summary, _)) => Ok(summary.clone()),
                    None => {
                        self.summarize_for_compaction(
                            &summary_input.join("\n\n"),
                            self.compact_config.summary_output_max_tokens,
                        )
                        .await
                    }
                };
                if summary_result.is_err() {
                    tracing::warn!(
                        "CompactRecovery: summary failed — retrying with half input budget"
                    );
                    let halved = compact::build_summary_input(&history, &split, summary_budget / 2);
                    if halved.len() >= 2 {
                        summary_result = self
                            .summarize_for_compaction(
                                &halved.join("\n\n"),
                                self.compact_config.summary_output_max_tokens,
                            )
                            .await;
                    }
                }
                // A pre-generated summary covered the split it was made for,
                // not necessarily today's: keep verbatim whatever lies between
                // its end and the recomputed one.
                let applied_split = prefetched
                    .as_ref()
                    .map_or_else(|| split.clone(), |(_, split)| split.clone());
                match summary_result {
                    Ok(summary_text) if !summary_text.trim().is_empty() => {
                        // Refresh the persistent session memory from the same
                        // summarized interval and merge it into the summary.
                        // Box::pin breaks the future-size cycle through the
                        // nested background-feature call chain.
                        let summary_text =
                            Box::pin(self.refresh_session_memory(&summary_text, &summary_input))
                                .await;
                        let mut result = compact::assemble_summary_result(
                            &history,
                            &applied_split,
                            &summary_text,
                            tokens_before,
                            0,
                        );
                        // Post-compact restore: breadcrumb the file paths whose
                        // contents were compacted away so the agent can re-read.
                        let restored_paths =
                            compact::extract_recent_file_paths(&history, &applied_split, 5);
                        if let Some(restore_msg) = compact::file_restore_message(&restored_paths) {
                            result.messages.push(restore_msg);
                        }
                        // A summary that leaves the context above the line and
                        // removes less than a tenth of it has not recovered
                        // anything. The rules can remove more than the summary
                        // is willing to when the bulk sits in the preserved
                        // tail, so step down the ladder now instead of
                        // spending a whole turn on the same ineffective pass.
                        if !self.result_needs_heavier_pass(turn, &history, &result.messages) {
                            return self
                                .finish_compaction(
                                    turn,
                                    result,
                                    trigger,
                                    SummaryOutcome::Summarized,
                                )
                                .await;
                        }
                        tracing::debug!(
                            "CompactRecovery: summary made no progress — escalating to the rule-based pass"
                        );
                        summary_failure = Some(SummaryOutcome::Summarized);
                        // Keep the summary as the input to the heavier pass.
                        // It cost a model call and already elides the interval
                        // it covered; running the rules over the original
                        // history would discard it and redo that work.
                        escalated_history = Some(result.messages);
                        strategy = escalate_compact_strategy(strategy);
                    }
                    Ok(_) => {
                        summary_failure = Some(SummaryOutcome::Empty);
                        tracing::warn!(
                            "CompactRecovery: LLM summary empty — falling back to rules"
                        );
                    }
                    Err(e) => {
                        summary_failure = Some(SummaryOutcome::Failed { error: e.clone() });
                        tracing::warn!(
                            "CompactRecovery: LLM summary failed ({e}) — falling back to rules"
                        );
                    }
                }
            } else {
                tracing::debug!("CompactRecovery: summarize range too small — rule-based path");
                summary_failure = Some(SummaryOutcome::RangeTooSmall {
                    messages: summary_input.len(),
                });
            }
        }

        // ── Rule-based fallback (existing strategies) ──
        // The targets were computed above, with the same landing line the
        // summary path sized its tail from.
        let history = escalated_history.unwrap_or_else(|| turn.history().to_vec());
        // A maintenance pass is not landing a threshold: the cache is already
        // cold, so trimming everything it can is the point, not an overshoot.
        let (micro_target, auto_threshold) = if trigger == CompactTrigger::TokenThreshold {
            (auto_target, auto_target)
        } else {
            (0, 0)
        };
        let result: CompactResult = match strategy {
            CompactStrategy::Micro => {
                compact::micro_compact_to(&history, self.micro_params(), micro_target)
            }
            CompactStrategy::Auto => compact::auto_compact(&history, auto_threshold),
            CompactStrategy::Reactive => compact::reactive_compact(&history, 3),
            CompactStrategy::Snip => compact::snip_compact(&history, snip_target),
            CompactStrategy::LastResort => compact::last_resort_compact(&history, snip_target),
        };

        let summary = summary_failure.unwrap_or(SummaryOutcome::NotRequested);
        self.finish_compaction(turn, result, trigger, summary).await
    }
}
