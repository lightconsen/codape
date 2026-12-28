//! The compaction vocabulary and its bookkeeping: what asked for a
//! compaction, what the pass produced, the event that reports it, the TTL
//! timer that fires the early one, and the retry ceilings a session that
//! cannot reach its provider waits out.
//!
//! Split out of the engine monolith (§6.5).

use super::{
    ApiClient, Arc, AtomicBool, CompactStrategy, CompactionEvent, Duration, Instant, Ordering,
};

// ─── Compaction outcome ─────────────────────────────────────────────────────

/// What asked for compaction to be considered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompactTrigger {
    /// The context crossed the token line.
    TokenThreshold,
    /// The prompt cache went cold while the session sat idle.
    CacheTtl,
}

/// What became of the LLM summary step.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SummaryOutcome {
    /// The model wrote the summary.
    Summarized,
    /// The model was not asked — this trigger does not use a summary.
    NotRequested,
    /// There was too little conversation between the preserved head and tail
    /// to be worth a call.
    RangeTooSmall {
        /// Messages available.
        messages: usize,
    },
    /// The summary call failed.
    Failed {
        /// The failure.
        error: String,
    },
    /// The summary came back empty.
    Empty,
}

impl SummaryOutcome {
    /// The stable name this outcome carries on the event stream.
    ///
    /// The error text of a failed summary is useful in logs but is not a stable
    /// protocol value, and the event is what an external host records. The
    /// label says which path the pass took; the failure detail stays in
    /// `tracing`.
    pub const fn label(&self) -> &'static str {
        match self {
            Self::Summarized => "summarized",
            Self::NotRequested => "not_requested",
            Self::RangeTooSmall { .. } => "range_too_small",
            Self::Failed { .. } => "failed",
            Self::Empty => "empty",
        }
    }
}

/// What compaction did, or why it did not happen.
///
/// The engine used to answer this only in `tracing::warn!` strings — a caller
/// cannot act on a log line and a test cannot assert one. Every path through
/// `run_compact_recovery` now returns one of these instead.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CompactOutcome {
    /// Compaction ran and removed tokens.
    Compacted {
        /// The rung that was requested.
        strategy: CompactStrategy,
        /// What actually ran (an `Auto` request can stop after its micro pass).
        effective: CompactStrategy,
        /// What triggered it.
        trigger: CompactTrigger,
        /// Estimated tokens removed.
        tokens_removed: usize,
        /// Messages left after compaction.
        messages_remaining: usize,
        /// What became of the summary step.
        summary: SummaryOutcome,
        /// Whole-request size before the pass.
        tokens_before: usize,
        /// Whole-request size after the pass.
        tokens_after: usize,
        /// The landing line the pass was judged against.
        target_tokens: usize,
        /// The non-compactable prefix included in both sizes.
        prefix_tokens: usize,
        /// Provider-anchored size before the pass, when there is a measurement
        /// to anchor on. `tokens_before` is an estimate; this is the number the
        /// trigger was judged against, and the two can differ by the tokenizer's
        /// ratio. `None` before the first answered request.
        measured_tokens: Option<usize>,
        /// The fixed overhead the targets subtracted, in strategy units.
        fixed_tokens: usize,
    },
    /// The check ran but this trigger stood down: the context is not in the
    /// band this trigger acts on, and the other path owns it.
    ///
    /// The cache-TTL pass is the one that defers — once the token line has
    /// been crossed, compacting for the threshold is the right response and
    /// doing both would compact twice for one reason.
    DeferredToThresholdPath {
        /// Estimated tokens at the time.
        estimated_tokens: usize,
    },
    /// The recovery retry budget is spent.
    SkippedRecoveryBudget {
        /// Recovery attempts already made.
        recovery_count: u32,
        /// The limit.
        max: u32,
    },
    /// Auto-compaction is paused after consecutive failures.
    CircuitBreakerOpen {
        /// Consecutive failures so far.
        consecutive_failures: u32,
        /// The limit.
        max: u32,
    },
    /// The Stop hook ended the turn instead of compacting.
    StopHookTerminated {
        /// The hook's reason.
        reason: String,
    },
    /// A recent pass removed nothing, and the context has not changed enough
    /// for another one to come out differently.
    BackedOff {
        /// Consecutive passes that removed nothing so far.
        consecutive_no_progress: u32,
        /// Measured size of the request now.
        estimated_tokens: usize,
        /// Measured size at which the last no-progress pass ran.
        last_tokens: usize,
        /// Measured size at which a pass is worth another attempt.
        retry_at: usize,
    },
    /// No pass can put the request under the landing line.
    ///
    /// The request's fixed part — system prompt, injections, serialized tool
    /// schemas and request scaffolding — already fills the line, so even a
    /// pass that kept only a quarter of the history would leave the request
    /// above it. Running one would spend the recovery budget and destroy
    /// working context to prove arithmetic that is already known. The caller
    /// decides what a context that cannot be compacted means; only the
    /// blocked line makes it fatal.
    Uncompactable {
        /// The request's non-history overhead (strategy units).
        fixed_tokens: usize,
        /// The landing line the overhead already fills (strategy units).
        landing_tokens: usize,
        /// The smallest whole request a pass keeping a quarter of the history
        /// could leave (strategy units).
        minimum_tokens: usize,
    },
    /// Compaction ran but removed nothing — the context is irrecoverable by
    /// this strategy, and the circuit breaker counts it.
    NoProgress {
        /// The rung that was requested.
        strategy: CompactStrategy,
        /// What actually ran.
        effective: CompactStrategy,
        /// What triggered it.
        trigger: CompactTrigger,
        /// Tokens before.
        tokens_before: usize,
        /// Tokens after.
        tokens_after: usize,
        /// What became of the summary step.
        summary: SummaryOutcome,
    },
}

impl CompactOutcome {
    /// The message to terminate the turn with, when this outcome is a failure.
    ///
    /// This is the only failure test the engine uses: every terminal consumer
    /// needs the reason, and `None` is exactly "not a failure".
    #[must_use]
    pub fn failure_message(&self) -> Option<String> {
        match self {
            Self::CircuitBreakerOpen {
                consecutive_failures,
                max,
            } => Some(format!(
                "CompactRecovery: {consecutive_failures}/{max} consecutive compact failures — \
                 stopping auto-retry. Use /compact manually or start a new session."
            )),
            Self::StopHookTerminated { reason } => Some(reason.clone()),
            _ => None,
        }
    }

    /// Whether this outcome means auto-compaction has been paused.
    ///
    /// The breaker is compaction's own stop signal, not the turn's terminal
    /// reason: a caller that asked for recovery because the token budget is
    /// spent still ends as `BudgetExhausted`, and one that asked because the
    /// provider rejected the request still reports that error.
    #[must_use]
    pub const fn is_circuit_breaker_open(&self) -> bool {
        matches!(self, Self::CircuitBreakerOpen { .. })
    }
}

/// The next, heavier rung of the rule-based compaction ladder.
///
/// The ladder is monotone in what it removes, so stepping down is the move
/// that can actually succeed after a pass failed to make progress. `Reactive`
/// keeps whole recent turns and sits between `Auto` and `Snip` in force.
#[must_use]
pub(super) const fn escalate_compact_strategy(strategy: CompactStrategy) -> CompactStrategy {
    match strategy {
        CompactStrategy::Micro => CompactStrategy::Auto,
        CompactStrategy::Auto | CompactStrategy::Reactive => CompactStrategy::Snip,
        CompactStrategy::Snip | CompactStrategy::LastResort => CompactStrategy::LastResort,
    }
}

/// The wire name for a compaction trigger.
#[must_use]
pub(super) const fn compact_trigger_name(trigger: CompactTrigger) -> &'static str {
    match trigger {
        CompactTrigger::TokenThreshold => "token_threshold",
        CompactTrigger::CacheTtl => "cache_ttl",
    }
}

/// Summarize a conversation interval, through a backend when one is attached.
///
/// With no backend this is exactly the built-in local LLM summary. With a
/// backend, a failure or an empty summary falls back to the built-in local
/// path — the backend is an optimization, never a new failure mode. Both paths
/// collapse to `Result<String, String>` so the PTL retry and the rule-based
/// fallback treat them uniformly.
///
/// This is a free function rather than a method because the background
/// pre-generation runs on a spawned task: it has to capture the client and the
/// backend before they are borrowed by anything else, and it holds no engine
/// state.
pub(super) async fn summarize_conversation(
    api_client: &dyn ApiClient,
    backend: Option<&Arc<dyn crate::compaction_backend::CompactionBackend>>,
    conversation: &str,
    max_tokens: u32,
) -> Result<String, String> {
    let local = || async {
        crate::prompts::generate_compact_summary(api_client, conversation, None, max_tokens)
            .await
            .map_err(|e| e.to_string())
    };
    let Some(backend) = backend else {
        return local().await;
    };
    tracing::info!(
        "CompactRecovery: summarizing via compaction backend '{}'",
        backend.name()
    );
    match backend
        .summarize(crate::compaction_backend::CompactionRequest {
            conversation: conversation.to_string(),
            focus: None,
            max_output_tokens: max_tokens,
        })
        .await
    {
        Ok(text) if !text.trim().is_empty() => Ok(text),
        Ok(_) => {
            tracing::warn!(
                "CompactionBackend '{}': empty summary — falling back to local summary",
                backend.name()
            );
            local().await
        }
        Err(e) => {
            tracing::warn!(
                "CompactionBackend '{}': failed ({e}) — falling back to local summary",
                backend.name()
            );
            local().await
        }
    }
}

/// Project a [`CompactOutcome`] onto the event stream's [`CompactionEvent`].
///
/// The strategies and triggers become strings because the event crosses the
/// wire protocol; the outcome stays the engine's own typed vocabulary.
#[must_use]
pub(super) fn compaction_event_from_outcome(outcome: &CompactOutcome) -> CompactionEvent {
    match outcome {
        CompactOutcome::Compacted {
            strategy,
            effective,
            trigger,
            tokens_removed,
            messages_remaining,
            summary,
            tokens_before,
            tokens_after,
            target_tokens,
            prefix_tokens,
            measured_tokens,
            fixed_tokens,
        } => CompactionEvent::Compacted {
            strategy: format!("{strategy:?}"),
            effective: format!("{effective:?}"),
            trigger: compact_trigger_name(*trigger).to_string(),
            tokens_removed: *tokens_removed,
            messages_remaining: *messages_remaining,
            tokens_before: *tokens_before,
            tokens_after: *tokens_after,
            target_tokens: *target_tokens,
            prefix_tokens: *prefix_tokens,
            summary: summary.label().to_string(),
            measured_tokens: *measured_tokens,
            fixed_tokens: *fixed_tokens,
        },
        CompactOutcome::DeferredToThresholdPath { estimated_tokens } => {
            CompactionEvent::DeferredToThresholdPath {
                estimated_tokens: *estimated_tokens,
            }
        }
        CompactOutcome::SkippedRecoveryBudget {
            recovery_count,
            max,
        } => CompactionEvent::SkippedRecoveryBudget {
            recovery_count: *recovery_count,
            max: *max,
        },
        CompactOutcome::CircuitBreakerOpen {
            consecutive_failures,
            max,
        } => CompactionEvent::CircuitBreakerOpen {
            consecutive_failures: *consecutive_failures,
            max: *max,
        },
        CompactOutcome::StopHookTerminated { reason } => CompactionEvent::StopHookTerminated {
            reason: reason.clone(),
        },
        CompactOutcome::BackedOff {
            consecutive_no_progress,
            estimated_tokens,
            last_tokens,
            retry_at,
        } => CompactionEvent::BackedOff {
            consecutive_no_progress: *consecutive_no_progress,
            estimated_tokens: *estimated_tokens,
            last_tokens: *last_tokens,
            retry_at: *retry_at,
        },
        CompactOutcome::Uncompactable {
            fixed_tokens,
            landing_tokens,
            minimum_tokens,
        } => CompactionEvent::Uncompactable {
            fixed_tokens: *fixed_tokens,
            landing_tokens: *landing_tokens,
            minimum_tokens: *minimum_tokens,
        },
        CompactOutcome::NoProgress {
            strategy,
            effective,
            trigger,
            tokens_before,
            tokens_after,
            summary: _,
        } => CompactionEvent::NoProgress {
            strategy: format!("{strategy:?}"),
            effective: format!("{effective:?}"),
            trigger: compact_trigger_name(*trigger).to_string(),
            tokens_before: *tokens_before,
            tokens_after: *tokens_after,
        },
    }
}

/// Whether the idle cache-TTL timer should ask for compaction.
///
/// Pure, so the timing rule can be tested without a clock: `true` when there
/// has been a request, the session has been idle for at least `wake_after`,
/// and the timer has not already asked for *this* idle window (its last
/// request predates the last time the timer fired).
#[must_use]
pub(super) fn cache_ttl_timer_should_request(
    last_request: Option<Instant>,
    last_fired: Option<Instant>,
    wake_after: Duration,
) -> bool {
    let Some(last) = last_request else {
        return false;
    };
    if last.elapsed() < wake_after {
        return false;
    }
    last_fired.is_none_or(|fired| fired < last)
}

/// A running cache-TTL compaction timer.
///
/// Dropping the handle stops the timer; the session that owns the engine keeps
/// it alive for as long as the engine should watch its cache.
#[derive(Debug)]
pub struct CacheTtlTimer {
    pub(super) cancel: Arc<AtomicBool>,
    pub(super) handle: tokio::task::JoinHandle<()>,
}

impl Drop for CacheTtlTimer {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::SeqCst);
        self.handle.abort();
    }
}

/// The longest gap between attempts to re-ask an unavailable provider.
///
/// Five minutes, not eighty seconds: an upstream gateway that answers 429
/// "temporarily unavailable" for several minutes at a time needs the later
/// retries to stay slow rather than spinning through the whole allowance.
pub const UNAVAILABLE_RETRY_CEILING: std::time::Duration = std::time::Duration::from_secs(300);

/// The gap production uses before re-asking an unavailable provider.
pub const UNAVAILABLE_RETRY_BASE: std::time::Duration = std::time::Duration::from_secs(5);

/// Whether the session holds model work worth preserving.
///
/// A session whose only message is the prompt has nothing an outage can
/// destroy, so there is no reason to spend retries on it: the caller can start
/// over for free. Once an assistant turn or a tool result exists, ending the
/// run discards that work — which is what this whole path is about.
pub(super) fn session_holds_work(messages: &[crate::types::Message]) -> bool {
    messages.iter().any(|message| {
        matches!(
            message.role,
            crate::types::Role::Assistant | crate::types::Role::Tool
        )
    })
}

/// How many times one request is retried after the provider says its input
/// does not fit.
///
/// Each retry is preceded by a compaction, and a compaction may not remove
/// anything — so the retries are bounded separately from the recovery budget,
/// which only spends an attempt when the pass made progress. Two is enough:
/// one pass learns the real window, the second compacts to it.
pub(super) const MAX_CONTEXT_OVERFLOW_RETRIES: u32 = 2;

/// How many times a turn that produced nothing while truncated is re-asked at
/// a larger output ceiling.
///
/// One. The first re-ask doubles the ceiling (as far as the window allows);
/// a second answer that is still empty says the model cannot finish the step at
/// any ceiling this conversation can carry, and paying twice more to learn the
/// same thing is not worth it.
pub(super) const MAX_EMPTY_ANSWER_RETRIES: u32 = 1;
