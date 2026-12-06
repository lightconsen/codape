//! Compaction: the recovery pass when a provider rejects the request as
//! too large, the threshold and cache-TTL triggers that compact before that,
//! the summary heuristics and their measured calibration, the background
//! summary prefetch, and the TTL timer that fires the early pass. Split out
//! of the engine monolith (§6.5).

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use super::{
    ApiClient, CacheTtlTimer, CompactConfig, CompactOutcome, CompactResult, CompactStrategy,
    CompactTrigger, CompactionEvent, Duration, EngineEvent, Instant, LearnedTokenRatio, Message,
    MeteredClient, PromptCompiler, QueryEngine, SubmitOptions, SummaryOutcome, TerminalReason,
    TurnError, TurnRuntime, TurnState, UsageAnchor, cache_ttl_timer_should_request, compact,
    compact_trigger_name, compaction_event_from_outcome, escalate_compact_strategy, hook_events,
    summarize_conversation,
};
use crate::stop_hook::{self, StopHookContext, StopHookDecision};
use crate::types::UsageSummary;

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
    pub(super) async fn summarize_for_compaction(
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
    pub(super) async fn recover_from_context_overflow(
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
    pub(super) async fn run_compact_recovery(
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
    pub(super) async fn run_compact_recovery_inner(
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
            if !blocked && !turn.provider_overflowed && landing_tokens <= minimum_tokens {
                tracing::warn!(
                    measured_tokens,
                    fixed_tokens,
                    landing_tokens,
                    minimum_tokens,
                    "compaction cannot reach the landing line; the request's fixed part fills it"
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
        // A blocked context skips the summary: the request cannot go out, the
        // escalation ladder needs its rungs spent on passes that cannot fail
        // the way a summary call can, and a summary round-trip on a degraded
        // provider is the wrong place to spend the wall clock.
        let blocked =
            self.compact_thresholds().level(measured_tokens) == compact::ContextLevel::Blocked;
        if !forced_last_resort && !blocked && trigger == CompactTrigger::TokenThreshold {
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

    /// Whether a candidate result should give way to a heavier strategy.
    ///
    /// The judgement is deliberately narrower than [`Self::context_back_below_line`]:
    /// a result already under the line is a recovery even if the summary text
    /// is momentarily larger than the interval it replaced, and escalating
    /// from it would drop the summary for no benefit. The heavier pass is for
    /// a result that is still past the line and removed less than a tenth of
    /// the context.
    pub(super) fn result_needs_heavier_pass(
        &self,
        turn: &TurnRuntime,
        before: &[Message],
        after: &[Message],
    ) -> bool {
        let prefix_tokens = turn.context_prefix_tokens();
        let tokens_before = PromptCompiler::estimate_message_tokens(before) + prefix_tokens;
        let tokens_after = PromptCompiler::estimate_message_tokens(after) + prefix_tokens;
        // The same translated line the progress rule uses: a result that the
        // provider would still measure over the landing line has not recovered
        // the context, however comfortable it looks to `chars / 4`.
        let line = self.heuristic_landing_line(self.turn_context_tokens(turn), tokens_before);
        let below_line = tokens_after <= line;
        let removed = tokens_before.saturating_sub(tokens_after);
        let removed_a_meaningful_share = removed > 0 && removed.saturating_mul(10) >= tokens_before;
        !(below_line || removed_a_meaningful_share)
    }

    /// Translate a token budget stated in the provider's units into the
    /// heuristic units the compaction strategies count in.
    ///
    /// The trigger and the window are provider-measured, while `Auto`, `Snip`
    /// and the strategies' target arithmetic count `chars / 4`. On JSON- and
    /// code-heavy tool traffic the provider's tokenizer can report 30–40 %
    /// more than that heuristic, so a budget copied unchanged is satisfied by
    /// a history the provider still measures over the line — and a strategy
    /// whose target the history already meets removes nothing. Scaling every
    /// budget by the measured ratio puts both on one ruler.
    ///
    /// The translation runs both ways. A provider that counts *less* than the
    /// heuristic (prose-heavy traffic) has more real room than the heuristic
    /// suggests, and shrinking its target would compact history the provider
    /// still has room for. The ratio is bounded
    /// ([`LearnedTokenRatio::from_sample`]), so a measurement that is not
    /// about the same request falls back instead of rescaling wildly.
    ///
    /// Until the session's first usage report there is no measurement; the
    /// ratio earlier sessions learned for this model stands in, which is what
    /// keeps the first compaction decision of a cold session on the
    /// provider's ruler rather than the heuristic's.
    pub(super) fn heuristic_budget(
        &self,
        budget: usize,
        measured: usize,
        heuristic: usize,
    ) -> usize {
        self.token_ratio(measured, heuristic)
            .map_or(budget, |ratio| ratio.translate(budget))
    }

    /// The provider-to-heuristic ratio to translate a budget with.
    ///
    /// A live measurement wins; it describes this request. The two values are
    /// equal exactly when there is no measurement (the heuristic answered for
    /// both sides), and then the ratio learned for the model stands in.
    /// `None` means the budget is already in heuristic units and must be left
    /// alone.
    pub(super) fn token_ratio(
        &self,
        measured: usize,
        heuristic: usize,
    ) -> Option<LearnedTokenRatio> {
        if measured != heuristic
            && let Some(live) = LearnedTokenRatio::from_measurement(measured, heuristic)
        {
            return Some(live);
        }
        self.learned_token_ratio
            .filter(LearnedTokenRatio::is_usable)
    }

    /// The landing line expressed in the heuristic units the strategies use.
    pub(super) fn heuristic_landing_line(&self, measured: usize, heuristic: usize) -> usize {
        self.heuristic_budget(self.compact_thresholds().landing(), measured, heuristic)
    }

    /// The non-history overhead of the request, in the strategies' units.
    ///
    /// Preferred over the message-level prefix when the provider has measured
    /// a request: the measurement covers the serialized tool schemas and the
    /// request scaffolding that the prefix estimate does not, and targets
    /// translated against the smaller number ask the history for room that
    /// the fixed part of the request has already spent.
    pub(super) fn fixed_overhead_tokens(
        &self,
        measured: usize,
        heuristic: usize,
        prefix_tokens: usize,
    ) -> usize {
        self.measured_fixed_tokens().map_or(prefix_tokens, |fixed| {
            self.heuristic_budget(fixed, measured, heuristic)
        })
    }

    /// How much recent history a summarising pass keeps verbatim.
    ///
    /// The message floor keeps the last few messages, and `window / 8` keeps
    /// the live working set, but neither is sized for the room the pass has:
    /// at 128K the floor is a few thousand tokens, so the summary path threw
    /// away everything between the head and the last eight messages and landed
    /// 25–55 K below the landing line. Two thirds of the history budget is
    /// what the pass can keep and still leave the summary room to earn its
    /// call.
    ///
    /// The window-based value is a floor only while it fits inside that
    /// budget: a tail larger than the target it is aiming at cannot land on
    /// the line, and on a 32K window the eighth (8 000) already exceeds the
    /// landing line the pass is trying to reach.
    ///
    /// The tail also never takes more than three quarters of the history. The
    /// target can be much larger than the context when a configured fallback
    /// line was never replaced by a measurement (a fresh 32K guess against a
    /// 10 000-token history still names a 147 000-token target), and a pass
    /// that keeps the whole history summarizes nothing.
    pub(super) fn summary_tail_tokens(
        history_target: usize,
        window_tail: usize,
        history_tokens: usize,
    ) -> usize {
        let goal = history_target.saturating_mul(2) / 3;
        let ceiling = history_tokens.saturating_mul(3) / 4;
        let floor = window_tail.min(history_target);
        goal.max(floor)
            .min(ceiling)
            .min(CompactConfig::MAX_SUMMARY_TAIL_TOKENS)
    }

    /// The targets the rule-based strategies trim to, in the strategies' own
    /// units and in *history* space.
    ///
    /// Two translations happen here, and skipping either produces a target
    /// the pass cannot reach:
    ///
    /// 1. provider units → heuristic units (the strategies count `chars / 4`);
    /// 2. whole request → history (only the history is compactable; the
    ///    preamble and system prompt are not). A target stated for the whole
    ///    request but handed to a history-only strategy is too large by the
    ///    prefix, which is why a pass could "meet" it without removing
    ///    anything.
    ///
    /// The landing line is below the trigger line, so a successful pass buys
    /// real headroom instead of landing exactly where the next tool result
    /// crosses again. `Snip`'s configured target is capped by that line.
    pub(super) fn rule_based_targets(
        &self,
        measured: usize,
        heuristic: usize,
        prefix_tokens: usize,
    ) -> (usize, usize) {
        let thresholds = self.compact_thresholds();
        let landing = thresholds.landing();
        // What the fixed part of the request costs on the strategies' ruler.
        // Measurement first: the prefix alone misses the tool schemas.
        let fixed = self.fixed_overhead_tokens(measured, heuristic, prefix_tokens);
        let history_heuristic = heuristic.saturating_sub(fixed);
        // Never ask a pass to keep less than a quarter of the history: below
        // that it is deleting working state, not reclaiming slack.
        let floor = history_heuristic / 4;

        let auto_target = self
            .heuristic_budget(landing, measured, heuristic)
            .saturating_sub(fixed)
            .max(floor);
        let snip_budget = if self.compact_config.snip_target_tokens < landing {
            self.compact_config.snip_target_tokens
        } else {
            landing
        };
        let snip_target = self
            .heuristic_budget(snip_budget, measured, heuristic)
            .saturating_sub(fixed)
            .max(floor);
        (auto_target, snip_target)
    }

    /// The progress rule shared by every compaction strategy.
    ///
    /// Success is "back under the compaction line, or this pass removed a
    /// meaningful share of the context" — not merely "it got smaller". A pass
    /// that removes 35 tokens of 20 000 is not success: it spends a recovery
    /// attempt, resets the circuit breaker, and lets the next turn grow past
    /// where it started.
    ///
    /// `line` is the translated landing line (`warn`): the heuristic size at
    /// which the provider would measure the request at the landing target.
    /// Landing exactly on the trigger line is not progress — the next tool
    /// result crosses it again.
    pub(super) const fn context_back_below_line(
        tokens_before: usize,
        tokens_after: usize,
        line: usize,
    ) -> bool {
        let below_line = tokens_after <= line;
        let removed = tokens_before.saturating_sub(tokens_after);
        let removed_a_meaningful_share = removed > 0 && removed.saturating_mul(10) >= tokens_before;
        (below_line || removed_a_meaningful_share) && tokens_after < tokens_before
    }

    /// Shared tail of every compaction path: tokens bookkeeping, boundary
    /// event, transcript persistence, retry counters, and the PostCompact hook.
    ///
    /// The compaction-failure circuit breaker is driven here: an attempt that
    /// fails to make real progress counts as a failure and resets on progress,
    /// so `run_compact_recovery` stops retrying once the context is
    /// irrecoverable.
    ///
    /// Progress is "the context is back under the compaction line, or this
    /// pass removed a meaningful share of it" — not merely "it got smaller".
    /// A pass that removes 35 tokens of 20 000 is not success: it spends a
    /// recovery attempt, resets the circuit breaker, and lets the next turn
    /// grow past where it started. That is how a session used to burn its
    /// whole retry budget on passes that never approached the line.
    ///
    /// Only a threshold-triggered compaction spends a recovery retry, and only
    /// when it made progress. A cache-TTL pass is maintenance, and charging it
    /// to the recovery budget would let tidying up starve a real recovery
    /// later.
    pub(super) async fn finish_compaction(
        &mut self,
        turn: &mut TurnRuntime,
        mut result: CompactResult,
        trigger: CompactTrigger,
        summary: SummaryOutcome,
    ) -> CompactOutcome {
        // Recompute tokens removed from the actual post-compaction messages.
        // The estimate includes the context outside the history (system
        // prompt, preamble) because the window is spent on the whole request.
        let prefix_tokens = turn.context_prefix_tokens();
        let history_tokens_before = PromptCompiler::estimate_message_tokens(turn.history());
        let tokens_after =
            PromptCompiler::estimate_message_tokens(&result.messages) + prefix_tokens;
        let tokens_before = history_tokens_before + prefix_tokens;
        result.tokens_removed = tokens_before.saturating_sub(tokens_after);

        // The provider's measurement is taken before the history is replaced,
        // while the anchor still describes it. The strategies count in
        // heuristic units, so the line they are judged against is translated
        // the same way their targets were. It is the *landing* line, not the
        // trigger: landing exactly on the trigger buys no headroom and the
        // next tool result crosses again.
        let measured_tokens = self.turn_context_tokens(turn);
        let line = self.heuristic_landing_line(measured_tokens, tokens_before);
        // The measurement is not the estimate: the provider's tokenizer is the
        // authority on how full the request is, and a run's post-mortem needs
        // both rulers. `None` when no answered request anchors the size yet.
        let measured_before = self
            .usage_anchor
            .filter(|anchor| {
                anchor.prompt_tokens > 0 && anchor.history_messages <= turn.history().len()
            })
            .map(|_| measured_tokens);
        let fixed_tokens =
            self.fixed_overhead_tokens(measured_tokens, tokens_before, prefix_tokens);

        // Circuit breaker accounting: a pass that neither reached the landing
        // line nor removed a tenth of the context counts as a failure.
        let made_progress = Self::context_back_below_line(tokens_before, tokens_after, line);
        let maintenance = trigger == CompactTrigger::CacheTtl;
        let last_resort = matches!(result.effective, CompactStrategy::LastResort);
        if maintenance {
            // A maintenance pass is exempt from the retry budget and the
            // failure breaker — it spends no model call and must not starve a
            // real recovery — but "exempt from the breaker" is not "free to
            // repeat". A tidy-up that removed nothing will remove nothing at
            // the same size, and the cache goes cold again on the very next
            // long tool turn, so without this the pass re-ran and re-emitted
            // its frame every turn for the rest of the session. Recording the
            // no-op is what lets `maybe_compact_on_cache_ttl` stand down.
            if made_progress {
                turn.compact_ttl_no_progress = 0;
                turn.compact_ttl_no_progress_tokens = 0;
            } else {
                turn.compact_ttl_no_progress = turn.compact_ttl_no_progress.saturating_add(1);
                turn.compact_ttl_no_progress_tokens = measured_tokens;
            }
        }
        if !maintenance {
            // The backoff state outlives the pass and the turn: it is what
            // stops the next turn from repeating arithmetic that just failed.
            // A maintenance pass below the line says nothing about whether a
            // threshold pass can work, so it neither sets nor clears it.
            if made_progress {
                turn.compact_no_progress = 0;
                turn.compact_no_progress_tokens = 0;
            } else {
                turn.compact_no_progress = turn.compact_no_progress.saturating_add(1);
                turn.compact_no_progress_tokens = measured_tokens;
            }
            if made_progress {
                turn.compact_failures = 0;
                // The context is back where it belongs; the next crossing
                // starts from the lightest strategy the line allows.
                turn.last_compact_strategy = None;
            } else if !last_resort {
                turn.compact_failures = turn.compact_failures.saturating_add(1);
                // Keep the rung that failed so the next attempt steps down
                // the ladder instead of repeating the same arithmetic. The
                // rung is part of the turn runtime's cross-turn state: a new
                // turn must escalate too, or three turns spend the whole
                // breaker on the same ineffective strategy.
                turn.last_compact_strategy = Some(result.strategy);
            }
            // A forced last-resort pass is the breaker's own escape hatch. It
            // must not add to the count it is trying to clear; if it fails,
            // the caller decides what a still-blocked context means.
        }
        let messages_remaining = result.messages.len();
        let strategy = result.strategy;
        let effective = result.effective;
        // A pass that leaves the history exactly as it found it is not a
        // compaction: writing the same messages back would reset the loop
        // detector, drop a running summary prefetch and rewrite the transcript
        // for nothing. A changed message list counts even when the token
        // estimate is flat — the engine and the session must agree on what the
        // turn actually carries.
        let changed = result.tokens_removed > 0 || result.messages.len() != turn.history().len();
        // The maintenance backoff is a statement about *this* history. A
        // threshold pass just replaced it, so whatever the tidy-up concluded
        // about the old one no longer holds — and with a smaller history the
        // recorded size would sit above it, standing the tidy-up down for the
        // rest of the session. A pass that did not change the history leaves
        // the record alone.
        if trigger == CompactTrigger::TokenThreshold && changed {
            turn.compact_ttl_no_progress = 0;
            turn.compact_ttl_no_progress_tokens = 0;
        }
        if changed {
            // Check if compact boundary was inserted
            if result.boundary_inserted {
                // Emit compact boundary event
                let _ = self.event_tx.send(EngineEvent::CompactBoundary);
                tracing::debug!("CompactRecovery: boundary marker inserted");
            }

            // Replace only the history. The preamble, system prompt and
            // per-turn injections stay where they are, and the session — what
            // the next turn rebuilds from — gets the compacted history too.
            // Without that second write the next turn restores everything this
            // pass removed, which is why an automatic compaction used to last
            // exactly one request.
            turn.replace_history(result.messages);
            // The summary answered the messages it summarized. A pre-generation
            // still running for that interval would describe history that no
            // longer exists, and a stale failure must not block the next
            // attempt either — compaction just made a fresh one possible.
            self.pending_summary
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take();
            self.summary_prefetch_failure
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take();
            self.session.messages.clone_from(&turn.history().to_vec());

            // The detector's history describes turns that are no longer in the
            // context. Keeping it would let a repeat the model can no longer
            // see (because the tool result was compacted away) count toward a
            // loop.
            self.reset_loop_history();

            // Persist compact to the transcript — through the session owner,
            // not by writing the file here. The transcript has exactly one
            // writer (the owner's sink, which appends by count between
            // events); the engine rewriting it mid-stream left the sink
            // appending its stale count after the rewritten prefix, losing
            // every message between the two. The backup still happens here:
            // it writes a sibling file and does not touch the transcript.
            if let Some(ref base_path) = self.transcript_path {
                let session_id_str = self.session.session_id.to_string();
                let transcript_file = base_path.join(format!("{session_id_str}.jsonl"));

                // Back up first: compaction replaces the transcript, and the
                // messages it drops are gone from the live file with no undo.
                match Self::write_transcript_backup(&transcript_file) {
                    Ok(Some(path)) => {
                        tracing::info!("PreCompact: transcript backed up to {}", path.display());
                    }
                    Ok(None) => { /* nothing on disk yet — nothing to lose */ }
                    Err(e) => tracing::warn!("PreCompact: could not back up transcript: {e}"),
                }

                let _ = self.event_tx.send(EngineEvent::HistoryRewritten {
                    messages: self.session.messages.clone(),
                });
            }

            // The measurement described the history that was just replaced. It
            // no longer accounts for what is there now, and pretending it does
            // would undercount a context that shrank rather than grew.
            self.usage_anchor = None;
        }

        // Spend a recovery retry only when the pass made progress, and only
        // for threshold-triggered compaction — see the note on this function.
        //
        // A pass that puts the context back under the line ends the recovery
        // episode, and the budget belongs to the episode: it bounds the passes
        // spent getting back under the line, not the number of times a long
        // session may compact. Charging every successful pass instead made a
        // headless run — one engine turn for the whole task — die after its
        // third compaction with "the compaction retry budget is spent", with
        // work still to do and thousands of tokens of room under the window.
        // The forced last-resort pass is free: it is what the exhausted budget
        // leaves available, not another paid retry.
        if trigger == CompactTrigger::TokenThreshold && made_progress && !last_resort {
            if tokens_after <= line {
                turn.recovery_count = 0;
            } else {
                turn.recovery_count += 1;
            }
        }

        // Fire PostCompact hook
        let mut ctx = std::collections::HashMap::new();
        ctx.insert(
            "tokens_removed".to_string(),
            result.tokens_removed.to_string(),
        );
        ctx.insert(
            "messages_remaining".to_string(),
            messages_remaining.to_string(),
        );
        ctx.insert("strategy".to_string(), format!("{strategy:?}"));
        ctx.insert("effective".to_string(), format!("{effective:?}"));
        ctx.insert("trigger".to_string(), format!("{trigger:?}"));
        ctx.insert("summary".to_string(), format!("{summary:?}"));
        ctx.insert("tokens_before".to_string(), tokens_before.to_string());
        ctx.insert("tokens_after".to_string(), tokens_after.to_string());
        ctx.insert("target_tokens".to_string(), line.to_string());
        ctx.insert("prefix_tokens".to_string(), prefix_tokens.to_string());
        let post_compact_result = self
            .fire_hook(hook_events::POST_COMPACT, "compact_complete", &ctx)
            .await;
        if !post_compact_result.errors.is_empty() {
            tracing::warn!("PostCompact hook errors: {:?}", post_compact_result.errors);
        }

        let outcome = if made_progress {
            CompactOutcome::Compacted {
                strategy,
                effective,
                trigger,
                tokens_removed: result.tokens_removed,
                messages_remaining,
                summary,
                tokens_before,
                tokens_after,
                target_tokens: line,
                prefix_tokens,
                measured_tokens: measured_before,
                fixed_tokens,
            }
        } else {
            CompactOutcome::NoProgress {
                strategy,
                effective,
                trigger,
                tokens_before,
                tokens_after,
                summary,
            }
        };
        tracing::debug!(
            trigger = ?trigger,
            requested = ?strategy,
            effective = ?effective,
            tokens_before,
            tokens_after,
            prefix_tokens,
            target_tokens = line,
            tokens_removed = result.tokens_removed,
            compact_failures = turn.compact_failures,
            recovery_count = turn.recovery_count,
            maintenance,
            "compaction pass"
        );
        tracing::debug!(
            "CompactRecovery: {outcome:?} ({} tokens removed, {} messages remaining)",
            result.tokens_removed,
            turn.messages.len(),
        );
        outcome
    }

    /// Copy the transcript aside before compaction overwrites it.
    ///
    /// Returns the path written, or `None` when there is no transcript on disk
    /// yet. The name is timestamped so a second compaction does not overwrite
    /// the first backup with an already-compacted transcript — the point of a
    /// backup is to keep what the *first* one had.
    pub(super) fn write_transcript_backup(path: &PathBuf) -> std::io::Result<Option<PathBuf>> {
        if !path.exists() {
            return Ok(None);
        }
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("transcript.jsonl");
        let backup_path = path.with_file_name(format!("{name}.backup.{stamp}"));
        std::fs::copy(path, &backup_path)?;
        Ok(Some(backup_path))
    }

    /// Whether the prompt cache has gone cold since the last request.
    pub(super) fn cache_ttl_elapsed(&self) -> bool {
        let Some(last) = self.last_request_at() else {
            return false;
        };
        compact::should_compact_on_cache_ttl(
            last.elapsed(),
            std::time::Duration::from_secs(self.compact_config.cache_ttl_secs),
            std::time::Duration::from_secs(self.compact_config.cache_ttl_early_exit_secs),
        )
    }

    /// Note that a provider request has just started: the prompt cache is
    /// fresh from this instant.
    pub(super) fn note_request_started(&self) {
        *self
            .last_request_at
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Instant::now());
    }

    /// The instant of the last provider request, if there has been one.
    pub(super) fn last_request_at(&self) -> Option<Instant> {
        *self
            .last_request_at
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Set the last-request instant directly (tests only).
    #[cfg(test)]
    pub(super) fn set_last_request_at(&self, at: Instant) {
        *self
            .last_request_at
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(at);
    }

    /// Report a compaction lifecycle event to the event stream.
    pub(super) fn emit_compaction(&self, event: CompactionEvent) {
        let _ = self.event_tx.send(EngineEvent::Compaction(event));
    }

    /// Start the idle cache-TTL timer on the session's first turn.
    ///
    /// Started lazily rather than in [`new`](Self::new) because spawning needs
    /// a tokio runtime, and an engine may be constructed outside one.
    pub(super) fn ensure_cache_ttl_timer(&mut self) {
        if self.cache_ttl_timer.is_none() {
            self.cache_ttl_timer = self.spawn_cache_ttl_timer();
        }
    }

    /// Start the background prompt-cache TTL timer, or `None` when no cache
    /// TTL is configured.
    ///
    /// The reference schedules the cache-TTL trigger on a timer, so a session
    /// that sits idle still compacts before its next request. The engine's
    /// turn loop already checks the same condition at the turn boundary, but a
    /// session that never sends another request never reaches that check —
    /// this is the path that reaches it anyway.
    ///
    /// The engine starts it on the session's first turn (in
    /// `ensure_cache_ttl_timer`), so a session that runs one turn and then
    /// sits idle is covered.
    ///
    /// The timer cannot compact by itself: compaction rewrites the live
    /// conversation and needs `&mut self`. What it can do is *request* it, by
    /// emitting [`CompactionEvent::Requested`] on the event stream, which the
    /// session that owns the engine observes. It fires once per idle window —
    /// after a request refreshes the cache, it arms again.
    ///
    /// With `cache_ttl_secs` at zero there is no cache to keep warm and no
    /// timer is started.
    #[must_use]
    pub fn spawn_cache_ttl_timer(&self) -> Option<CacheTtlTimer> {
        let ttl = Duration::from_secs(self.compact_config.cache_ttl_secs);
        if ttl.is_zero() {
            return None;
        }
        let early_exit = Duration::from_secs(self.compact_config.cache_ttl_early_exit_secs);
        let wake_after = compact::cache_ttl_wake_after(ttl, early_exit);

        let last_request = Arc::clone(&self.last_request_at);
        let events = self.event_tx.clone();
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_task = Arc::clone(&cancel);
        let handle = tokio::spawn(async move {
            let mut last_fired: Option<Instant> = None;
            loop {
                tokio::time::sleep(wake_after).await;
                if cancel_task.load(Ordering::SeqCst) {
                    break;
                }
                let last = last_request
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .to_owned();
                if !cache_ttl_timer_should_request(last, last_fired, wake_after) {
                    continue;
                }
                last_fired = Some(Instant::now());
                let _ = events.send(EngineEvent::Compaction(CompactionEvent::Requested {
                    trigger: compact_trigger_name(CompactTrigger::CacheTtl).to_string(),
                }));
            }
        });
        Some(CacheTtlTimer { cancel, handle })
    }

    /// Start generating the next compaction's summary in the background.
    ///
    /// Compaction's visible cost is latency: the turn that crosses the line
    /// cannot send until a summarization round-trip finishes. Once the context
    /// is past the warning line, the interval the summary would cover is
    /// already known, so the work can be done while the turn continues and
    /// spent later if the interval still matches.
    ///
    /// Nothing here may fail the turn: a pre-generation error is recorded and
    /// the synchronous path runs exactly as it did before.
    pub(super) fn prefetch_summary_if_useful(&self, turn: &TurnRuntime) {
        if !self.compact_config.background_summary {
            return;
        }
        if self
            .summary_prefetch_failure
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_some()
        {
            return;
        }
        if self
            .pending_summary
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_some()
        {
            return;
        }
        if self.summary_prefetch_in_flight.swap(true, Ordering::SeqCst) {
            return;
        }

        let history = turn.history().to_vec();
        let window = self.context_window().tokens;
        let summary_budget = self.compact_config.resolve_summary_input_budget(window);
        // Size the tail exactly as the compaction will: a prefetched summary
        // is only reusable if it describes the same interval the synchronous
        // pass would summarize.
        let prefix_tokens = turn.context_prefix_tokens();
        let estimated_tokens = PromptCompiler::estimate_message_tokens(&history) + prefix_tokens;
        let (auto_target, _) = self.rule_based_targets(
            self.turn_context_tokens(turn),
            estimated_tokens,
            prefix_tokens,
        );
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
        let input = compact::build_summary_input(&history, &split, summary_budget);
        if input.len() < 2 {
            // Too little between the preserved head and tail to summarize;
            // the compaction would fall through to the rule-based path, so
            // there is nothing to compute early.
            self.summary_prefetch_in_flight
                .store(false, Ordering::SeqCst);
            return;
        }

        let slot = Arc::clone(&self.pending_summary);
        let failure = Arc::clone(&self.summary_prefetch_failure);
        let in_flight = Arc::clone(&self.summary_prefetch_in_flight);
        // Metered the same way the turn's main requests are: the prefetch is
        // a real LLM call, and a tracker dropped on the floor is a charge
        // nobody sees (the audit's P2-4).
        let client: Box<dyn ApiClient> = Box::new(MeteredClient::new(
            self.api_client.clone_box(),
            self.cost_tracker.clone(),
        ));
        let backend = self.compaction_backend.clone();
        let max_output = self.compact_config.summary_output_max_tokens;
        let summarize_from = split.summarize_from;
        let summarize_len = split.summarize_to.saturating_sub(split.summarize_from);

        // The task holds its own client, backend and budget: the engine keeps
        // running turns meanwhile, and the summary belongs to the interval it
        // was computed from, not to whatever the context is by the time it
        // arrives.
        tokio::spawn(async move {
            let result = summarize_conversation(
                client.as_ref(),
                backend.as_ref(),
                &input.join("\n\n"),
                max_output,
            )
            .await;
            let mut slot = slot
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            match result {
                Ok(summary) if summary.trim().is_empty() => {
                    tracing::debug!("background summary came back empty; ignoring it");
                }
                Ok(summary) => {
                    tracing::debug!("background summary ready for the next compaction");
                    *slot = Some(compact::SummaryDigest::new(
                        summarize_from,
                        summarize_len,
                        summary,
                    ));
                }
                Err(error) => {
                    tracing::debug!(
                        "background summary failed ({error}); compaction will retry it"
                    );
                    *failure
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(error);
                }
            }
            in_flight.store(false, Ordering::SeqCst);
        });
    }

    /// A pre-generated summary, if one describes exactly this interval.
    ///
    /// The returned split is the digest's own, not the one just computed: the
    /// digest never read the messages past its end, so they must be kept
    /// verbatim rather than elided.
    pub(super) fn take_matching_summary(
        &self,
        history: &[Message],
        split: &compact::SummarySplit,
    ) -> Option<(String, compact::SummarySplit)> {
        let mut slot = self
            .pending_summary
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let digest = slot.take()?;
        if digest.covers(history, split) {
            Some((digest.summary.clone(), digest.split()))
        } else {
            // The interval moved on: what was computed is not a summary of
            // these messages, and using it would elide something it never saw.
            // Dropping it also lets the next warning line start a fresh one.
            tracing::debug!("the pre-generated summary no longer matches; discarding it");
            None
        }
    }

    /// Where a context that has stopped yielding to compaction becomes worth
    /// another attempt.
    ///
    /// `None` while no pass has failed. Once one has, the next attempt has to
    /// wait for measured growth worth a twentieth of the compaction line (at
    /// least 2 000 tokens): a context that has barely moved would meet the
    /// same target with the same result, and repeating that is the failure
    /// mode this guards against. The blocked line bypasses the wait in the
    /// caller — there a request genuinely cannot be sent.
    pub(super) fn no_progress_retry_at(
        turn: &TurnRuntime,
        thresholds: &compact::CompactThresholds,
    ) -> Option<usize> {
        (turn.compact_no_progress > 0).then(|| {
            turn.compact_no_progress_tokens
                .saturating_add((thresholds.auto / 20).max(2_000))
        })
    }

    /// Compact before a request when the estimated context has crossed a line.
    ///
    /// `CompactThresholds` answers "how full is the window"; until this call
    /// existed, only the output-token budget could trigger compaction, so a
    /// large input could overflow a small-window model before anything ran.
    ///
    /// Returns `Some(reason)` only when the context is still blocked after a
    /// compaction attempt; at the compact line the turn continues.
    pub(super) async fn maybe_compact_on_threshold(
        &mut self,
        turn: &mut TurnRuntime,
        options: &SubmitOptions,
        turn_number: u32,
    ) -> Option<TerminalReason> {
        let estimated = self.turn_context_tokens(turn);
        let thresholds = self.compact_thresholds();
        let level = thresholds.level(estimated);

        match level {
            compact::ContextLevel::Ok => return None,
            compact::ContextLevel::Warn => {
                tracing::debug!(
                    estimated_tokens = estimated,
                    warn_at = thresholds.warn,
                    window_source = %thresholds.window_source,
                    "context is approaching the compaction line"
                );
                // The warning is the only early signal before compaction is
                // unavoidable, and it is exactly the moment a summary can be
                // made in the background: its interval is known and only
                // grows, and paying the round-trip now takes it off the
                // critical path of the turn that later has to compact.
                self.prefetch_summary_if_useful(turn);
                return None;
            }
            compact::ContextLevel::Compact => {
                // A pass that removed nothing will remove nothing again at
                // the same size: the arithmetic that set its target has not
                // changed. Retrying it every turn is how a two-hour run spent
                // 241 passes on compaction instead of work. Only a context
                // that has really moved — or one that is now blocked and
                // cannot be sent at all — is worth another attempt.
                if let Some(retry_at) = Self::no_progress_retry_at(turn, &thresholds)
                    && estimated < retry_at
                {
                    let outcome = CompactOutcome::BackedOff {
                        consecutive_no_progress: turn.compact_no_progress,
                        estimated_tokens: estimated,
                        last_tokens: turn.compact_no_progress_tokens,
                        retry_at,
                    };
                    tracing::debug!(
                        estimated_tokens = estimated,
                        last_tokens = turn.compact_no_progress_tokens,
                        retry_at,
                        consecutive_no_progress = turn.compact_no_progress,
                        "a recent compaction removed nothing; not retrying at this size"
                    );
                    self.emit_compaction(compaction_event_from_outcome(&outcome));
                    return None;
                }
            }
            compact::ContextLevel::Blocked => {}
        }

        tracing::debug!(
            estimated_tokens = estimated,
            auto = thresholds.auto,
            blocked = thresholds.blocked,
            window_source = %thresholds.window_source,
            level = ?level,
            "context crossed the compaction line"
        );

        // A spent budget or an open breaker does not end the attempt here. It
        // selects the last-resort pass inside `run_compact_recovery`: the
        // named strategies may have stopped working, but a local snip plus
        // truncation of the largest remaining tool results costs nothing and
        // may still clear the line. Refusing to try turned a context 357
        // tokens over the blocked line into a failed two-hour run.

        // This is compaction, so the turn is in `CompactRecovery` while it
        // runs. Entering the state here does two things the pre-request path
        // needs: it records what actually happened, and it leaves the turn in
        // the state from which either the retry's `StartRequest` or the
        // closing path's `StopHooks` is a legal move. The cache-TTL pass may
        // already have entered it, hence the check.
        if !matches!(turn.state, TurnState::CompactRecovery) {
            turn.transition_to(TurnState::CompactRecovery);
        }
        // At the blocked line the escalation ladder gets to run to its end
        // *inside this turn*. The ladder steps down one rung per attempt
        // (`last_compact_strategy`), and the design hands escalation to "the
        // next attempt" — but a blocked request has no next turn: ending here
        // after one attempt meant a ladder whose later rungs (Snip,
        // LastResort) could not be reached. A recorded run died exactly
        // there: its context was 93% the model's own thinking, the first
        // attempt's rules cannot shrink thinking, and the fatal fired before
        // the rungs that could ever ran. Bounded by the ladder's depth.
        let mut blocked_attempts = 0;
        const MAX_BLOCKED_ESCALATIONS: usize = 4;
        let reason = loop {
            let outcome = self
                .run_compact_recovery(turn, options, turn_number, CompactTrigger::TokenThreshold)
                .await;
            // What actually ran: the ladder's stop signal is the LastResort
            // rung — once it has run, every cheaper rung has been tried and
            // the arithmetic cannot change.
            let effective_last_resort = match &outcome {
                CompactOutcome::Compacted { effective, .. }
                | CompactOutcome::NoProgress { effective, .. } => {
                    *effective == compact::CompactStrategy::LastResort
                }
                _ => false,
            };
            if let Some(reason) = outcome.failure_message() {
                if outcome.is_circuit_breaker_open()
                    && thresholds.level(self.turn_context_tokens(turn))
                        != compact::ContextLevel::Blocked
                {
                    tracing::warn!(
                        "compaction circuit breaker open; continuing with the context as-is"
                    );
                    return None;
                }
                break Some(reason);
            }

            // Re-check at the compaction line too, not only at the blocked
            // one: a pass that left the context above the line means the next
            // turn starts from a worse place, and the retry budget is finite.
            // Only the blocked line is fatal — above the compaction line the
            // request can still be sent, so the turn continues and the next
            // attempt escalates.
            let after = self.turn_context_tokens(turn);
            if thresholds.level(after) != compact::ContextLevel::Blocked {
                return None;
            }
            blocked_attempts += 1;
            if blocked_attempts >= MAX_BLOCKED_ESCALATIONS || effective_last_resort {
                break Some(format!(
                    "context window is still full after compaction ({after} estimated tokens, \
                     blocked line {} from a {} window)",
                    thresholds.blocked, thresholds.window_source,
                ));
            }
            tracing::warn!(
                after,
                attempt = blocked_attempts,
                "still blocked after a compaction pass; escalating the ladder inside the turn"
            );
        };
        return Some(TerminalReason::Error(reason.unwrap_or_else(|| {
            "context window is blocked and compaction did not recover it".to_string()
        })));
    }

    /// The estimated size of the request this turn would send.
    ///
    /// The whole request counts against the window — preamble, system prompt,
    /// history and per-turn injections — not just the history. Measuring only
    /// the compactable part made the numbers look comfortable while the
    /// request was already at the limit. Once the provider has reported a
    /// usage count, [`TurnRuntime::context_tokens`] anchors on it instead of
    /// the character heuristic.
    pub(super) fn turn_context_tokens(&self, turn: &TurnRuntime) -> usize {
        turn.context_tokens(self.usage_anchor)
    }

    /// Capture the shape of the request about to be sent.
    ///
    /// Paired with [`UsageAnchor::measured`] once the provider answers. The
    /// prompt is assembled before the request, so this has to run there, not
    /// when the response arrives — by then the response messages are already
    /// in the list, and the measurement would be anchored past them.
    pub(super) fn record_request_shape(&mut self, turn: &TurnRuntime) {
        self.usage_anchor = Some(UsageAnchor {
            history_messages: turn.history().len(),
            prefix_tokens: turn.context_prefix_tokens(),
            prompt_tokens: 0,
            fixed_tokens: 0,
        });
    }

    /// The provider-measured size of everything compaction cannot touch.
    ///
    /// `None` until the provider has answered a request: the message-level
    /// prefix is a heuristic, and an unmeasured overhead is better left to
    /// `rule_based_targets`' fallback than presented as a measurement.
    pub(super) fn measured_fixed_tokens(&self) -> Option<usize> {
        self.usage_anchor
            .filter(|anchor| anchor.prompt_tokens > 0 && anchor.fixed_tokens > 0)
            .map(|anchor| anchor.fixed_tokens)
    }

    /// Anchor the estimate on a provider's measurement of the last request.
    ///
    /// Two measurements teach nothing and are ignored, so neither can drag the
    /// estimate to an unreachable number: a zero count (a provider that
    /// reports no usage), and a count smaller than the prompt's own prefix —
    /// a request that carries a multi-thousand-token system prompt cannot have
    /// been 100 tokens, so that report is not about the whole request.
    pub(super) fn record_prompt_tokens(&mut self, turn: &TurnRuntime, usage: &UsageSummary) {
        let prompt_tokens = usage.prompt_tokens();
        if prompt_tokens == 0 {
            return;
        }
        let prefix_tokens = turn.context_prefix_tokens();
        // With no history range (an embedder that assembled its own list)
        // there is no separately counted prefix; the system prompt is still a
        // floor no honest count can be below.
        let floor = if prefix_tokens > 0 {
            prefix_tokens
        } else {
            PromptCompiler::estimate_message_tokens(
                &turn
                    .messages
                    .iter()
                    .filter(|m| matches!(m.role, crate::types::Role::System))
                    .cloned()
                    .collect::<Vec<_>>(),
            )
        };
        if prompt_tokens < floor {
            tracing::debug!(
                prompt_tokens,
                floor,
                "provider usage is smaller than the system prompt; not anchoring on it"
            );
            return;
        }
        // What the provider charged beyond the history is the only measurement
        // of the request's fixed cost there is: the system prompt, the
        // per-turn injections and the serialized tools together. Targets must
        // leave this much of the budget alone, or they ask a history-only
        // strategy for room that does not exist.
        let (history_messages, fixed_tokens, heuristic_history) = match self.usage_anchor {
            // The anchor's shape describes the request that was measured; the
            // history may have grown with the response since then.
            Some(anchor) if anchor.history_messages <= turn.history().len() => {
                let measured_history = PromptCompiler::estimate_message_tokens(
                    &turn.history()[..anchor.history_messages],
                );
                (
                    anchor.history_messages,
                    prompt_tokens.saturating_sub(measured_history),
                    measured_history,
                )
            }
            _ => {
                let measured_history = PromptCompiler::estimate_message_tokens(turn.history());
                (
                    turn.history().len(),
                    prompt_tokens.saturating_sub(measured_history),
                    measured_history,
                )
            }
        };
        self.usage_anchor = Some(UsageAnchor {
            history_messages,
            prefix_tokens,
            prompt_tokens,
            fixed_tokens,
        });

        // Same request, two rulers: the provider's count and the heuristic's
        // estimate. Recording the pair is what lets the next cold session
        // translate budgets before its own first measurement.
        let heuristic_tokens = heuristic_history.saturating_add(prefix_tokens);
        if let Some(sample) = LearnedTokenRatio::from_sample(prompt_tokens, heuristic_tokens) {
            self.remember_token_ratio(sample);
        }

        // The request was accepted, which is a statement about the window:
        // input plus the requested output fit inside it. Unknown models
        // otherwise run against [`UNKNOWN_CONTEXT_WINDOW`], a guess that can
        // be four times too small.
        let lower_bound = prompt_tokens.saturating_add(self.max_tokens as usize);
        self.raise_context_window_lower_bound(lower_bound);
    }

    /// Compact proactively when the prompt cache has gone cold.
    ///
    /// Every request refreshes the cache, so a session that sat idle past the
    /// TTL pays a cache miss on its next request whatever happens — which is
    /// the cheapest moment to rewrite the context. This runs *before* the
    /// request, and only while the context is below the token line: at or
    /// above it the threshold path owns compaction, and running both would
    /// compact twice for one reason.
    ///
    /// The reference implementation schedules this on a timer, as does
    /// [`spawn_cache_ttl_timer`](Self::spawn_cache_ttl_timer); this is the
    /// turn-boundary check that catches the case where the timer is not
    /// running, and it is what actually compacts when the next turn arrives.
    ///
    /// On the compacting path the turn is left in `CompactRecovery` — the
    /// caller's next move to `StartRequest` is the one the graph already
    /// allows from there.
    pub(super) async fn maybe_compact_on_cache_ttl(
        &mut self,
        turn: &mut TurnRuntime,
        options: &SubmitOptions,
        turn_number: u32,
    ) -> Option<CompactOutcome> {
        if !self.cache_ttl_elapsed() {
            return None;
        }

        let estimated_tokens = self.turn_context_tokens(turn);
        let thresholds = self.compact_thresholds();
        if matches!(
            thresholds.level(estimated_tokens),
            compact::ContextLevel::Compact | compact::ContextLevel::Blocked
        ) {
            let outcome = CompactOutcome::DeferredToThresholdPath { estimated_tokens };
            self.emit_compaction(compaction_event_from_outcome(&outcome));
            return Some(outcome);
        }

        if turn.recovery_count >= self.compact_config.max_recovery_retries {
            let outcome = CompactOutcome::SkippedRecoveryBudget {
                recovery_count: turn.recovery_count,
                max: self.compact_config.max_recovery_retries,
            };
            self.emit_compaction(compaction_event_from_outcome(&outcome));
            return Some(outcome);
        }

        // A cold cache is a moment to tidy up, and a tidy-up that just came
        // away with nothing will come away with nothing again at the same
        // size. The cache goes cold again after every long tool call, so
        // without this the same empty pass ran on every turn of a session:
        // both compaction hooks, a clone of the whole history, a token
        // estimate over it, and a `compaction` frame in the stream, once per
        // turn, forever. The wait is the same rule the threshold path uses —
        // real growth, not merely a new turn — and it is measured against the
        // history rather than the request, since a tidy-up's size has nothing
        // to do with the fixed prompt.
        if turn.compact_ttl_no_progress > 0 {
            let retry_at = turn
                .compact_ttl_no_progress_tokens
                .saturating_add((estimated_tokens / 20).max(2_000));
            if estimated_tokens < retry_at {
                let outcome = CompactOutcome::BackedOff {
                    consecutive_no_progress: turn.compact_ttl_no_progress,
                    estimated_tokens,
                    last_tokens: turn.compact_ttl_no_progress_tokens,
                    retry_at,
                };
                tracing::debug!(
                    estimated_tokens,
                    last_tokens = turn.compact_ttl_no_progress_tokens,
                    retry_at,
                    "the last cache-TTL tidy-up removed nothing; not retrying at this size"
                );
                self.emit_compaction(compaction_event_from_outcome(&outcome));
                return Some(outcome);
            }
        }

        turn.transition_to(TurnState::CompactRecovery);
        let outcome = self
            .run_compact_recovery(turn, options, turn_number, CompactTrigger::CacheTtl)
            .await;
        // The caller moves on to StartRequest; the graph allows it from here.
        Some(outcome)
    }

    /// Format denied tool calls into a system prompt summary.
    pub(super) fn format_denied_tools_summary(&self) -> String {
        use std::fmt::Write;
        let mut summary =
            String::from("The following tool calls from the previous turn were denied:\n");
        for denied in &self.denied_tools {
            let _ = writeln!(summary, "- `{}`: {}", denied.name, denied.reason);
        }
        summary.push_str("Please do not attempt these tool calls again in the same way. Adjust your approach accordingly.");
        summary
    }
}
