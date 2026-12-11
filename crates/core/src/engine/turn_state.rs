//! The lifecycle states of a single turn, and the reasons it can end.
//!
//! Split out of the engine monolith (§6.5).

// ─── TurnState ──────────────────────────────────────────────────────────────

/// Lifecycle states for a single conversation turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TurnState {
    /// Initial state — preparing the turn.
    Initialize,
    /// Building the prompt context (system prompts, memory, MCP, etc.).
    BuildContext,
    /// Running pre-submit hooks.
    RunPreSubmitHooks,
    /// Sending the request to the API.
    StartRequest,
    /// Streaming assistant response tokens.
    StreamAssistant,
    /// Parsing and executing tool calls.
    ExecuteTools,
    /// Waiting for user permission to execute a tool.
    AwaitPermission,
    /// Waiting for user elicitation (clarification question).
    AwaitElicitation,
    /// Applying tool results back into the message history.
    ApplyToolResults,
    /// Evaluating whether to continue (more turns/continuations).
    EvaluateContinuation,
    /// Running compact/recovery if context is too large.
    CompactRecovery,
    /// Running stop hooks before finalizing.
    StopHooks,
    /// Finalizing the turn — emitting end events.
    Finalize,
    /// The turn has terminated (successfully or with error).
    Terminated,
}

impl TurnState {
    /// The name of this state, for logs.
    #[must_use]
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::Initialize => "initialize",
            Self::BuildContext => "build_context",
            Self::RunPreSubmitHooks => "run_pre_submit_hooks",
            Self::StartRequest => "start_request",
            Self::StreamAssistant => "stream_assistant",
            Self::ExecuteTools => "execute_tools",
            Self::AwaitPermission => "await_permission",
            Self::AwaitElicitation => "await_elicitation",
            Self::ApplyToolResults => "apply_tool_results",
            Self::EvaluateContinuation => "evaluate_continuation",
            Self::CompactRecovery => "compact_recovery",
            Self::StopHooks => "stop_hooks",
            Self::Finalize => "finalize",
            Self::Terminated => "terminated",
        }
    }

    /// Whether this state may be followed by `next`.
    ///
    /// The graph is what a turn actually does:
    ///
    /// ```text
    /// Initialize → BuildContext → RunPreSubmitHooks → StartRequest → StreamAssistant
    /// StreamAssistant → ExecuteTools → ApplyToolResults → EvaluateContinuation
    /// StreamAssistant → EvaluateContinuation            (no tools to run)
    /// EvaluateContinuation → CompactRecovery → StartRequest   (context too large)
    /// CompactRecovery / StartRequest → StopHooks              (recovery gave up)
    /// EvaluateContinuation → StopHooks → Finalize → Terminated
    /// ExecuteTools → AwaitPermission ─┐                 (a decision is needed)
    /// StartRequest → AwaitElicitation ┘→ back where they came from
    /// ```
    ///
    /// Any state may be terminated, and any state may be re-entered from
    /// `Initialize` for a new turn.
    #[must_use]
    pub const fn can_transition_to(self, next: Self) -> bool {
        // A turn can always end, and a new turn always starts the same way.
        if matches!(next, Self::Terminated) || matches!(self, Self::Initialize) {
            return matches!(next, Self::Terminated | Self::BuildContext);
        }
        match self {
            Self::Initialize => unreachable!(),
            Self::BuildContext => matches!(next, Self::RunPreSubmitHooks),
            // RunPreSubmitHooks → CompactRecovery is the cache-TTL pass: it
            // runs before the request, while the token line has not been
            // crossed.
            Self::RunPreSubmitHooks => matches!(next, Self::StartRequest | Self::CompactRecovery),
            // A recovery retry is re-requested from `StartRequest`; when that
            // retry is still over budget the turn closes from here, so the
            // stop hooks are reachable from this state too.
            Self::StartRequest => matches!(
                next,
                Self::StreamAssistant | Self::AwaitElicitation | Self::StopHooks
            ),
            // A provider that rejected the prompt as too long sends the turn
            // back through compaction and a fresh request — the same recovery
            // move as crossing the token line.
            Self::StreamAssistant => matches!(
                next,
                Self::ExecuteTools
                    | Self::EvaluateContinuation
                    | Self::AwaitElicitation
                    | Self::CompactRecovery
            ),
            // A permission decision is answered and the tools run.
            Self::AwaitPermission => matches!(next, Self::ExecuteTools | Self::ApplyToolResults),
            Self::AwaitElicitation => matches!(next, Self::StreamAssistant | Self::StartRequest),
            Self::ExecuteTools => matches!(next, Self::ApplyToolResults | Self::AwaitPermission),
            Self::ApplyToolResults => matches!(next, Self::EvaluateContinuation),
            // The stop hooks run on the way out, from the last decision point.
            Self::EvaluateContinuation => {
                matches!(next, Self::CompactRecovery | Self::StopHooks)
            }
            // A compaction that fails (circuit breaker open / stop hook) ends
            // the turn from `CompactRecovery`, and the closing path enters
            // the stop hooks from here.
            Self::CompactRecovery => {
                matches!(next, Self::StartRequest | Self::StopHooks | Self::Finalize)
            }
            Self::StopHooks => matches!(next, Self::Finalize),
            // Terminating an ended turn is a no-op, not a mistake.
            Self::Finalize | Self::Terminated => matches!(next, Self::Terminated),
        }
    }

    /// Returns true if this state waits for user input.
    #[must_use]
    pub const fn is_user_waiting(&self) -> bool {
        matches!(self, Self::AwaitPermission | Self::AwaitElicitation)
    }

    /// Returns true if this state is a terminal state.
    #[must_use]
    pub const fn is_terminal(&self) -> bool {
        matches!(self, Self::Terminated)
    }
}

// ─── TerminalReason ─────────────────────────────────────────────────────────

/// Reason why a turn terminated.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TerminalReason {
    /// The turn completed normally (no more tool calls, response finished).
    Completed,
    /// The user interrupted the turn (Ctrl+C or explicit cancel).
    UserInterrupted,
    /// The token budget was exhausted.
    BudgetExhausted,
    /// The maximum number of turns was reached.
    MaxTurnsReached,
    /// An error occurred during execution.
    Error(String),
    /// A stop hook decided the conversation should end.
    StopHook,
    /// The model's response was stopped due to token limit.
    ///
    /// `produced` is the distinction the variant used to lose. A truncated
    /// answer and a turn that spent its whole ceiling thinking are both
    /// `max_tokens`, and only one of them is worth saying anything about: the
    /// first is a real answer cut short, the second is a run that did no work.
    /// Two terminal-bench runs ended this way with zero text and zero tool
    /// calls, and both were reported exactly like a finished task.
    TokenLimitStop {
        /// Whether the turn produced any text or tool call before the ceiling.
        produced: bool,
    },
    /// A repetitive loop of tool calls was detected.
    LoopDetected {
        /// Period of the repeating pattern (1 = exact repeat, 2 = A-B, etc.).
        period: usize,
        /// How many times the pattern repeated.
        repetitions: usize,
    },
    /// The API is unavailable after retry exhaustion.
    ApiUnavailable {
        /// Human-readable explanation.
        message: String,
    },
    /// The provider paused the turn (`pause_turn`/`compaction`) and asked for
    /// the same request again. Not an end: the loop re-sends with the same
    /// context, and this is the signal that says so.
    Resume,
    /// The stream died mid-answer and what had arrived was kept.
    ///
    /// The answer text is real and worth showing; it is just not known to be
    /// the whole answer. This exists because the fail-open path reports the
    /// provider's stop reason as `end_turn` (there is none to report), so
    /// nothing downstream could tell a finished turn from a severed one.
    IncompleteAnswer {
        /// What the stream reported before it died.
        message: String,
    },
}

impl std::fmt::Display for TerminalReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Completed => write!(f, "completed"),
            Self::UserInterrupted => write!(f, "user interrupted"),
            Self::BudgetExhausted => write!(f, "budget exhausted"),
            Self::MaxTurnsReached => write!(f, "max turns reached"),
            Self::Error(msg) => write!(f, "error: {msg}"),
            Self::StopHook => write!(f, "stop hook"),
            Self::TokenLimitStop { produced } => {
                if *produced {
                    write!(f, "token limit stop")
                } else {
                    // The reason a headless run shows its operator. "cut off"
                    // would be wrong here: nothing was cut, the ceiling went
                    // to thinking and there was never an answer to truncate.
                    write!(f, "token limit stop (no output)")
                }
            }
            Self::LoopDetected {
                period,
                repetitions,
            } => {
                write!(
                    f,
                    "loop detected (period={period}, repetitions={repetitions})"
                )
            }
            Self::ApiUnavailable { message } => {
                write!(f, "api unavailable: {message}")
            }
            Self::Resume => write!(f, "resumed"),
            Self::IncompleteAnswer { message } => {
                write!(f, "incomplete answer: {message}")
            }
        }
    }
}
