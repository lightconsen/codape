//! The run's accounting: the context window the engine works against (the
//! provider-stated one, the token-ratio calibration, the persisted override)
//! and the cost and usage bookkeeping the status line and the budget
//! enforcement read. Split out of the engine monolith (§6.5).

use super::{QueryEngine, SessionState, SubmitOptions, TurnRuntime};
use crate::types::UsageSummary;

impl QueryEngine {
    /// Get a formatted cost summary from the cost tracker.
    #[must_use]
    pub fn cost_summary(&self) -> String {
        self.cost_tracker.format_summary()
    }

    /// Get a reference to the current session state.
    #[must_use]
    pub const fn session(&self) -> &SessionState {
        &self.session
    }

    /// Whether the submission's dollar ceiling has been reached.
    ///
    /// The ceiling used to be converted to an output-token budget at a fixed
    /// $3/M — a rate the real prices outrun by an order of magnitude, on a
    /// budget that counted only output tokens and (worse) could not stop the
    /// loop at all. The enforcement now reads the metered total, which the
    /// cost tracker prices at each model's real rates and which includes the
    /// input and cache tokens every request pays for. A model with unknown
    /// pricing leaves `known_total_cost` at `None`; enforcement is skipped
    /// rather than guessed.
    /// The spend-side verdict at a continuation point, from the Limits
    /// component.
    /// The spend-side stop decision, from the Limits component.
    ///
    /// The token budget lives on the turn that just ran; the dollar ceiling
    /// reads the metered total. One decision for all four continuation
    /// points.
    pub(super) fn spend_exhausted(&self, turn: &TurnRuntime, options: &SubmitOptions) -> bool {
        let limits = crate::limits::Limits::from_options(options.max_turns, options.max_budget_usd);
        matches!(
            limits.spend(
                !turn.budget.should_continue(),
                self.cost_tracker.known_total_cost(),
                &self.cost_tracker.session_usage(),
            ),
            crate::limits::LimitVerdict::Stop(_)
        )
    }

    /// Get the total token usage accumulated across all completed turns.
    ///
    /// Read from the cost tracker's own accumulator rather than summed over
    /// [`TurnCost`](crate::cost::TurnCost) here: a turn that re-sends its
    /// request records only its last request in the turn history, so the sum
    /// undercounted every run that answered an elicitation or recovered from a
    /// context overflow.
    #[must_use]
    pub fn total_usage(&self) -> UsageSummary {
        self.cost_tracker.session_usage()
    }

    /// Publish the trackers' numbers into [`SessionState`].
    ///
    /// `SessionState.usage` and `SessionState.cost_usd` had no writer in the
    /// engine at all, so every reader of them — the statusline, the
    /// `index_session_usage` call that feeds `/resume`, a snapshot taken for
    /// teleport — saw zeros for a whole session. `CostTracker` is the only
    /// place the numbers exist; this copies them across at the one point a
    /// turn's accounting is final.
    ///
    /// The cost stays `None` when the session touched a model with no known
    /// price. Writing `0.0` there would persist "this run was free" into the
    /// session index, where nobody can tell it from a run that really was.
    pub(super) fn sync_session_accounting(&mut self) {
        self.session.usage = self.cost_tracker.session_usage();
        self.session.cost_usd = self.cost_tracker.known_total_cost();
    }
}
