//! The state one turn accumulates, and the ways a turn can fail.
//!
//! Split out of the engine monolith (§6.5).

#[cfg(test)]
use super::record_transition;
use super::{
    Message, PendingElevation, PendingToolCall, PromptCompiler, ResolvedElicitation,
    ResolvedPermission, TerminalReason, TokenBudget, TransitionObserver, TurnState,
};

// ─── TurnRuntime ────────────────────────────────────────────────────────────

/// Where the request stood when the provider last measured it.
///
/// Compaction needs to know how big the next request will be. Guessing from
/// characters is unreliable — CJK is roughly one token per character where
/// ASCII is one per four, so the same byte count can mean 2–3× the tokens —
/// and the provider already charges for the exact request it received. This
/// records that measurement and the shape of the request it described, so the
/// estimate for the next one is "measured prefix + estimated suffix".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UsageAnchor {
    /// Messages of history the measured request carried.
    pub history_messages: usize,
    /// Estimated tokens outside the history at the time.
    pub prefix_tokens: usize,
    /// Tokens the provider reported for the input, cached parts included.
    pub prompt_tokens: usize,
    /// Provider-measured overhead that is not history.
    ///
    /// This is `prompt_tokens` minus the measured request's estimated history:
    /// the system prompt, the per-turn injections, the serialized tool schemas
    /// and the request scaffolding the tokenizer charges for. It is the part
    /// compaction cannot touch, and targets have to be translated against it
    /// rather than against the message-only prefix — which undercounts a
    /// tool-heavy request by several thousand tokens.
    ///
    /// Zero until the provider answers; `QueryEngine::measured_fixed_tokens`
    /// is how the engine fills it in.
    pub fixed_tokens: usize,
}

/// Per-turn runtime data — state, messages, pending items, budget.
#[allow(missing_debug_implementations)]
pub struct TurnRuntime {
    /// Current state machine state.
    pub state: TurnState,
    /// Messages for this turn.
    pub messages: Vec<Message>,
    /// Where `messages` holds the conversation history.
    ///
    /// `messages` is the whole request — preamble, system prompt, history,
    /// and per-turn injections. `(start, end)` marks the range that came from
    /// `session.messages`; everything outside it is rebuilt every turn and
    /// must survive compaction untouched. `None` means the list was not
    /// assembled by `build_context` (a test, or a caller supplying its own),
    /// and the whole list is treated as history.
    pub history_range: Option<(usize, usize)>,
    /// Estimated tokens the serialized tool schemas add to the request.
    ///
    /// Tools are not messages: the API client sends them in a separate `tools`
    /// array built from the registry. Leaving them out of the prefix made the
    /// estimate look comfortable while the provider measured a request several
    /// thousand tokens larger — on every request of the session.
    pub tool_schema_tokens: usize,
    /// Consecutive compaction passes that removed nothing, and the measured
    /// request size the most recent one ran at.
    ///
    /// A pass that removed nothing will remove nothing again at the same size;
    /// retrying it on every turn is what turned a two-hour benchmark run into
    /// 241 compaction passes and almost no work. See `no_progress_retry_at`.
    pub compact_no_progress: u32,
    /// The measured size at which the last no-progress pass ran.
    pub compact_no_progress_tokens: usize,
    /// Consecutive cache-TTL passes that removed nothing, and the size the most
    /// recent one ran at.
    ///
    /// Kept apart from [`compact_no_progress`](Self::compact_no_progress) on
    /// purpose. The two triggers ask different questions — "can a pass reach
    /// the landing line from here" versus "is a tidy-up at this size going to
    /// do anything at all" — and a maintenance pass below the line says nothing
    /// about whether a threshold pass above it can work. Sharing one counter
    /// would let a quiet tidy-up defer a real recovery, which is the failure
    /// the separate exemption exists to prevent.
    pub compact_ttl_no_progress: u32,
    /// The size at which the last cache-TTL pass removed nothing.
    pub compact_ttl_no_progress_tokens: usize,
    /// The provider rejected this turn's request as over the window.
    ///
    /// Compaction after a rejection is not speculative: the request provably
    /// cannot be sent, whatever the estimate says, so the "no pass can reach
    /// the landing line" stand-down must not apply.
    pub provider_overflowed: bool,
    /// Pending tool calls awaiting execution.
    pub pending_tool_calls: Vec<PendingToolCall>,
    /// Pending permission request.
    pub pending_permission: Option<ResolvedPermission>,
    /// Pending elevation request awaiting user response.
    pub pending_elevation: Option<PendingElevation>,
    /// Pending elicitation request.
    pub pending_elicitation: Option<ResolvedElicitation>,
    /// Token budget tracker.
    pub budget: TokenBudget,
    /// Compact/recovery retry counter.
    pub recovery_count: u32,
    /// Consecutive compact failures (circuit breaker for auto-compaction).
    pub compact_failures: u32,
    /// Whether the stop hook is active.
    pub stop_hook_active: bool,
    /// The agent this turn belongs to, when it is a forked or background run.
    ///
    /// Permission decisions read this: a background run is one the person is
    /// not watching, which is a different question from the one they answer
    /// interactively.
    pub agent_id: Option<String>,
    /// Terminal reason (set when state transitions to Terminated).
    pub terminal_reason: Option<TerminalReason>,
    /// The last provider stop reason, for compaction strategy selection.
    ///
    /// `Reactive` compaction is for a response the model ran out of room for;
    /// that fact lives on the response, not in the context estimate.
    pub last_stop_reason: Option<String>,
    /// The strategy of the last compaction in this turn, if any.
    ///
    /// Strategy selection reads it so a pass that did not bring the context
    /// below the line escalates (the next attempt is more aggressive) rather
    /// than repeating the pass that just failed.
    pub last_compact_strategy: Option<crate::compact::CompactStrategy>,
    /// Optional observer called after every transition.
    pub transition_observer: Option<TransitionObserver>,
    /// How many times this turn re-asked after a `max_tokens` turn produced
    /// nothing.
    ///
    /// Separate from `recovery_count`, which bounds compaction passes: this
    /// one bounds a different resource (output room), and a turn that has
    /// spent its compaction budget has not necessarily spent this one.
    pub(super) empty_answer_retries: u32,
}

impl TurnRuntime {
    /// Create a new turn runtime.
    #[must_use]
    pub const fn new(budget: TokenBudget) -> Self {
        Self {
            state: TurnState::Initialize,
            messages: Vec::new(),
            history_range: None,
            tool_schema_tokens: 0,
            compact_no_progress: 0,
            compact_no_progress_tokens: 0,
            compact_ttl_no_progress: 0,
            compact_ttl_no_progress_tokens: 0,
            provider_overflowed: false,
            pending_tool_calls: Vec::new(),
            pending_permission: None,
            pending_elevation: None,
            pending_elicitation: None,
            budget,
            recovery_count: 0,
            compact_failures: 0,
            stop_hook_active: false,
            agent_id: None,
            terminal_reason: None,
            last_stop_reason: None,
            last_compact_strategy: None,
            transition_observer: None,
            empty_answer_retries: 0,
        }
    }

    /// The slice of `messages` that is the conversation history.
    ///
    /// `messages` is a per-request list that also carries the parts of the
    /// prompt that are rebuilt every turn: the CLAUDE.md preamble, the system
    /// prompt, and the per-turn injections. Only the range `build_context`
    /// populated from `session.messages` is history, and only history may be
    /// compacted — replacing the whole list would drop the system prompt and
    /// duplicate the preamble on the next turn.
    #[must_use]
    pub fn history(&self) -> &[Message] {
        match self.history_range {
            Some((start, end)) if end <= self.messages.len() => &self.messages[start..end],
            _ => {
                // Not built by `build_context` (tests, callers that assemble
                // their own list): the whole list is the history.
                &self.messages
            }
        }
    }

    /// Replace the conversation history, leaving the preamble and the
    /// per-turn injections in place.
    pub fn replace_history(&mut self, history: Vec<Message>) {
        match self.history_range.take() {
            Some((start, end)) if end <= self.messages.len() => {
                let mut messages =
                    Vec::with_capacity(start + history.len() + (self.messages.len() - end));
                messages.extend(self.messages[..start].iter().cloned());
                messages.extend(history.iter().cloned());
                messages.extend(self.messages[end..].iter().cloned());
                let new_end = start + history.len();
                self.messages = messages;
                self.history_range = Some((start, new_end));
            }
            _ => self.messages = history,
        }
    }

    /// Record where `build_context` put the conversation history.
    pub const fn set_history_range(&mut self, start: usize, end: usize) {
        self.history_range = Some((start, end));
    }

    /// The context outside the history (preamble, system prompt, injections,
    /// serialized tool schemas), as it will be sent with the next request.
    #[must_use]
    pub fn context_prefix_tokens(&self) -> usize {
        let messages = match self.history_range {
            Some((start, end)) if end <= self.messages.len() => {
                PromptCompiler::estimate_message_tokens(&self.messages[..start])
                    + PromptCompiler::estimate_message_tokens(&self.messages[end..])
            }
            _ => 0,
        };
        messages + self.tool_schema_tokens
    }

    /// The request as it will be sent, measured where possible.
    ///
    /// `chars / 4` is a heuristic and it is wrong by 2–3× on CJK text and on
    /// JSON-heavy tool output — which is exactly the workload that decides
    /// when compaction fires. The provider's own count for the last request is
    /// a measurement, so everything it covered is taken as read and only what
    /// was appended since is estimated. With no measurement yet, this is the
    /// heuristic over the whole list.
    ///
    /// The anchor lives on the engine, not the turn: a measurement from the
    /// previous turn still describes the start of this one's history, and that
    /// is the common case — the request that overflows is the one after the
    /// measurement, not the one that produced it. Pass `None` to measure the
    /// whole list heuristically.
    #[must_use]
    pub fn context_tokens(&self, anchor: Option<UsageAnchor>) -> usize {
        // The tool schemas ride outside the message list; without them the
        // estimate is several thousand tokens short of what is sent.
        let whole_list =
            || PromptCompiler::estimate_message_tokens(&self.messages) + self.tool_schema_tokens;
        let Some(anchor) = anchor else {
            return whole_list();
        };
        let history = self.history();
        // A shorter history means compaction replaced the messages the
        // measurement described; the anchor no longer accounts for this list.
        // A zero count means the shape was recorded but the provider has not
        // answered yet.
        if anchor.history_messages > history.len() || anchor.prompt_tokens == 0 {
            return whole_list();
        }
        let appended = PromptCompiler::estimate_message_tokens(&history[anchor.history_messages..]);
        // Per-turn injections (denied-tool summaries, custom system prompts)
        // sit outside the history and are rebuilt each turn. Only growth can
        // make the request bigger than what the provider measured; a shrink
        // over-estimates slightly, which errs toward compacting early.
        let prefix_growth = self
            .context_prefix_tokens()
            .saturating_sub(anchor.prefix_tokens);
        anchor
            .prompt_tokens
            .saturating_add(appended)
            .saturating_add(prefix_growth)
    }

    /// Reset for a new turn.
    ///
    /// `messages` is the per-request message list, rebuilt from scratch by
    /// `build_context` each turn. It must be cleared here: the turn runtime is
    /// reused across the whole `submit_streaming` loop, so a list left in place
    /// would be extended again on every turn — duplicating the context
    /// preamble, the system prompt, and the entire session history once per
    /// turn, and growing the request body superlinearly.
    pub fn reset(&mut self) {
        self.state = TurnState::Initialize;
        self.messages.clear();
        self.history_range = None;
        self.pending_tool_calls.clear();
        self.pending_permission = None;
        self.pending_elevation = None;
        self.pending_elicitation = None;
        self.last_stop_reason = None;
        self.empty_answer_retries = 0;
        self.provider_overflowed = false;
        // `last_compact_strategy` deliberately survives the turn boundary: it
        // is the escalation ladder, and a pass that made no progress must be
        // followed by a heavier one even when the next attempt starts a new
        // turn. Clearing it here made every turn retry the same ineffective
        // strategy, three times, until the circuit breaker ended the run.
        //
        // `compact_ttl_no_progress*` survive for the same reason: the cache
        // goes cold again after the next long tool call, which lands in the
        // next turn, so a backoff cleared at the turn boundary would never
        // defer anything. `compact_no_progress*` are already carried for this
        // reason.
        self.budget.reset_turn();
    }

    /// Transition to a new state, reporting a move the graph does not allow.
    ///
    /// The state is a diagnostic — what the engine is doing, for the UI and for
    /// whoever reads a log — and this used to be a bare assignment, so any
    /// state could follow any other and the value meant nothing. The legal
    /// moves are in [`TurnState::can_transition_to`].
    ///
    /// An illegal move is reported rather than refused: refusing would turn a
    /// bookkeeping mistake into a failed turn, and the work is not what is
    /// wrong.
    pub fn transition_to(&mut self, new_state: TurnState) {
        if let Some(observer) = &self.transition_observer {
            observer(self.state, new_state);
        }
        #[cfg(test)]
        record_transition(self.state, new_state);

        if !self.state.can_transition_to(new_state) {
            tracing::warn!(
                from = self.state.as_str(),
                to = new_state.as_str(),
                "the turn moved between states the graph does not allow"
            );
        }
        self.state = new_state;
    }

    /// Terminate with a reason.
    pub fn terminate(&mut self, reason: TerminalReason) {
        self.transition_to(TurnState::Terminated);
        self.terminal_reason = Some(reason);
    }
}

/// Why a turn could not get a response from the model.
///
/// The turn loop used to tell these apart by reading the message —
/// `Err(e) if e.starts_with("The AI service is temporarily unavailable")` —
/// which meant the two halves of the engine were joined by a sentence: change
/// the wording where it is produced and the loop quietly stops recognising it,
/// reporting a provider outage as a plain error instead.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TurnError {
    /// The provider could not be reached, after retrying. The same request may
    /// work later, and the session is intact.
    ApiUnavailable {
        /// What to show a person.
        message: String,
    },
    /// The request did not fit the model's context window. This is not fatal:
    /// the provider has just said how large its window is, and compacting can
    /// make the request fit, so the turn retries after compaction instead of
    /// ending.
    ContextOverflow {
        /// What to show a person.
        message: String,
        /// The input size the provider measured, when it said so.
        actual: Option<usize>,
        /// The limit the request exceeded; zero when the provider gave none.
        limit: usize,
    },
    /// Anything else: a bad request, a refusal, a bug here.
    Fatal {
        /// What to show a person.
        message: String,
    },
}

impl TurnError {
    /// The message a person sees.
    #[must_use]
    pub fn message(&self) -> &str {
        match self {
            Self::ApiUnavailable { message }
            | Self::ContextOverflow { message, .. }
            | Self::Fatal { message } => message,
        }
    }

    /// The reason this turn ended.
    #[must_use]
    pub fn terminal_reason(&self) -> TerminalReason {
        match self {
            Self::ApiUnavailable { message } => TerminalReason::ApiUnavailable {
                message: message.clone(),
            },
            Self::ContextOverflow { .. } => TerminalReason::ApiUnavailable {
                message: self.message().to_string(),
            },
            Self::Fatal { message } => TerminalReason::Error(message.clone()),
        }
    }

    /// The same error as a plain message.
    #[must_use]
    pub fn into_message(self) -> String {
        match self {
            Self::ApiUnavailable { message }
            | Self::ContextOverflow { message, .. }
            | Self::Fatal { message } => message,
        }
    }
}

impl From<String> for TurnError {
    /// A message that is not a provider outage — a tool that could not run, a
    /// hook that failed — is the engine's own trouble.
    fn from(message: String) -> Self {
        Self::Fatal { message }
    }
}

impl From<TurnError> for String {
    fn from(error: TurnError) -> Self {
        error.into_message()
    }
}

impl std::fmt::Display for TurnError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.message())
    }
}
