//! The run's stop conditions, evaluated in one place.
//!
//! A run has five ways to stop: the output-token budget, the dollar ceiling,
//! `max_turns`, the wall-clock budget, and the context window. Before the
//! audit's ENG-1 fix, the first two were conflated with the *context* problem
//! — a spent budget was routed into compaction recovery, which shrinks the
//! input history and cannot lower an output-token count, so the loop never
//! stopped.
//!
//! [`Limits`] owns the decisions the engine enforces: the spend side (token
//! budget + dollar ceiling, checked at every continuation point) and the
//! turn-count ceiling (checked at every loop entry). The context window still
//! drives compaction, where the request size is known; the wall clock is
//! advisory — [`TimeBudgetClock`] makes it visible to the model through
//! turn-boundary reminders, and the caller's timeout does the enforcing.

use crate::engine::TerminalReason;
use crate::types::UsageSummary;
use std::time::Duration;

/// The verdict a continuation point acts on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LimitVerdict {
    /// The run may continue.
    Continue,
    /// The run must stop, reporting this reason.
    Stop(TerminalReason),
}

/// The stop conditions the engine enforces, built from a submission.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    /// The submission's dollar ceiling; `0.0` disables it.
    max_budget_usd: f64,
    /// Maximum number of turns to run (0 = unlimited).
    max_turns: u32,
}

impl Limits {
    /// Build from a submission's options.
    #[must_use]
    pub const fn from_options(max_turns: u32, max_budget_usd: f64) -> Self {
        Self {
            max_budget_usd,
            max_turns,
        }
    }

    /// The verdict at a loop entry: has the turn-count ceiling been passed?
    ///
    /// `turn_number` is the number of the turn about to run, counted from 1;
    /// a ceiling of 0 means unlimited.
    #[must_use]
    pub const fn turn_entry(&self, turn_number: u32) -> LimitVerdict {
        if self.max_turns > 0 && turn_number > self.max_turns {
            LimitVerdict::Stop(TerminalReason::MaxTurnsReached)
        } else {
            LimitVerdict::Continue
        }
    }

    /// The spend-side verdict at a continuation point.
    ///
    /// `tokens_exhausted` is `TokenBudget::should_continue()` inverted — the
    /// output-token budget counts only output, and compaction cannot lower
    /// it, so exhaustion is a stop. `known_cost` is the metered total when
    /// every model used has a known price.
    ///
    /// A model whose price is unknown makes the metered total `None`;
    /// enforcement then falls back to a flat $3/M token estimate rather than
    /// silently doing nothing — a governance ceiling that disappears on
    /// unpriced models is fail-open. The estimate errs on the cheap side for
    /// expensive models; that is the honest reading of "unknown".
    #[must_use]
    pub fn spend(
        &self,
        tokens_exhausted: bool,
        known_cost: Option<f64>,
        recorded_usage: &UsageSummary,
    ) -> LimitVerdict {
        if tokens_exhausted {
            return LimitVerdict::Stop(TerminalReason::BudgetExhausted);
        }
        if self.max_budget_usd <= 0.0 {
            return LimitVerdict::Continue;
        }
        let spent = known_cost.unwrap_or_else(|| {
            let tokens = recorded_usage.input_tokens
                + recorded_usage.output_tokens
                + recorded_usage.cache_read_tokens
                + recorded_usage.cache_creation_tokens;
            #[allow(clippy::cast_precision_loss)]
            let total = tokens as f64;
            total * 3.0 / 1_000_000.0
        });
        if spent >= self.max_budget_usd {
            LimitVerdict::Stop(TerminalReason::BudgetExhausted)
        } else {
            LimitVerdict::Continue
        }
    }
}

/// The wall-clock budget, made visible to the model.
///
/// The engine does not enforce the deadline — the caller's `timeout` does.
/// This clock only tells the model how much of the budget has passed, at the
/// milestones, because a run that cannot see how much time is left cannot
/// decide when to stop exploring and write the deliverable.
#[derive(Debug, Clone, Copy)]
pub struct TimeBudgetClock {
    /// When the budget started counting.
    started: std::time::Instant,
    /// How long the run may take.
    budget: Duration,
    /// Milestones already told to the model, in order: 25 %, 50 %, 75 %, 90 %.
    announced: [bool; 4],
}

impl TimeBudgetClock {
    /// Fractions of the budget the model is told about, in order.
    const MILESTONES: [f64; 4] = [0.25, 0.5, 0.75, 0.9];

    /// Start counting from `started`, with `budget` to spend.
    #[must_use]
    pub const fn new(started: std::time::Instant, budget: Duration) -> Self {
        Self {
            started,
            budget,
            announced: [false; 4],
        }
    }

    /// Fraction of the budget already spent, as a number of at least zero.
    fn fraction(&self) -> f64 {
        let budget = self.budget.as_secs_f64();
        if budget <= 0.0 {
            return 1.0;
        }
        (self.started.elapsed().as_secs_f64() / budget).clamp(0.0, 1.0)
    }

    /// The highest milestone crossed since the last call, if any.
    ///
    /// A slow tool call can cross two milestones at once; only the later one
    /// is reported, because the earlier one's advice is already stale.
    fn next_milestone(&mut self) -> Option<u32> {
        let fraction = self.fraction();
        let mut due = None;
        for (index, milestone) in Self::MILESTONES.iter().enumerate() {
            if fraction >= *milestone && !self.announced[index] {
                self.announced[index] = true;
                due = Some(*milestone);
            }
        }
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        due.map(|milestone| (milestone * 100.0) as u32)
    }

    /// The next budget reminder to hand the model, if one is due.
    ///
    /// Milestones fire once each and are reported on the turn boundary after
    /// they pass, so a long tool call does not delay or repeat them.
    #[must_use]
    pub fn next_reminder(&mut self) -> Option<String> {
        let percent = self.next_milestone()?;
        let budget = self.budget.as_secs();
        let used = self.started.elapsed().as_secs().min(budget);
        let left = budget.saturating_sub(used);
        let urgency = if percent >= 90 {
            "The budget is nearly spent: stop exploring and make sure the deliverable is on disk"
        } else if percent >= 50 {
            "If the deliverable is not on disk yet, write the best version you have before continuing"
        } else {
            "Keep the remaining work inside the budget"
        };
        Some(format!(
            "Time check ({percent} % of the budget used): {used} s of {budget} s have passed, \
             about {left} s remain. {urgency}."
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    fn usage(input: usize, output: usize) -> UsageSummary {
        UsageSummary {
            input_tokens: input,
            output_tokens: output,
            cache_read_tokens: 0,
            cache_creation_tokens: 0,
        }
    }

    fn clock_at(elapsed_secs: u64) -> TimeBudgetClock {
        TimeBudgetClock {
            started: Instant::now()
                .checked_sub(Duration::from_secs(elapsed_secs))
                .expect("instant arithmetic"),
            budget: Duration::from_secs(100),
            announced: [false; 4],
        }
    }

    #[test]
    fn token_exhaustion_stops_before_the_dollar_check() {
        let limits = Limits::from_options(0, 0.0);
        assert_eq!(
            limits.spend(true, None, &usage(0, 0)),
            LimitVerdict::Stop(TerminalReason::BudgetExhausted),
            "a spent token budget stops the run even with the ceiling disabled"
        );
    }

    #[test]
    fn a_zero_dollar_ceiling_disables_enforcement() {
        let limits = Limits::from_options(0, 0.0);
        assert_eq!(
            limits.spend(false, Some(1_000.0), &usage(100, 100)),
            LimitVerdict::Continue
        );
    }

    #[test]
    fn a_known_cost_at_or_above_the_ceiling_stops() {
        let limits = Limits::from_options(0, 1.0);
        assert_eq!(
            limits.spend(false, Some(1.0), &usage(0, 0)),
            LimitVerdict::Stop(TerminalReason::BudgetExhausted)
        );
        assert_eq!(
            limits.spend(false, Some(0.99), &usage(0, 0)),
            LimitVerdict::Continue
        );
    }

    #[test]
    fn an_unpriced_model_falls_back_to_the_flat_estimate() {
        // 10k + 10k tokens at $3/M ≈ $0.06 — above the 1¢ ceiling.
        let limits = Limits::from_options(0, 0.01);
        assert_eq!(
            limits.spend(false, None, &usage(10_000, 10_000)),
            LimitVerdict::Stop(TerminalReason::BudgetExhausted),
            "an unpriced model must not make the ceiling disappear"
        );
        // The same spend under a 1-dollar ceiling continues.
        let limits = Limits::from_options(0, 1.0);
        assert_eq!(
            limits.spend(false, None, &usage(10_000, 10_000)),
            LimitVerdict::Continue
        );
    }

    #[test]
    fn an_unlimited_turn_count_never_stops() {
        let limits = Limits::from_options(0, 0.0);
        assert_eq!(limits.turn_entry(1), LimitVerdict::Continue);
        assert_eq!(limits.turn_entry(u32::MAX), LimitVerdict::Continue);
    }

    #[test]
    fn the_turn_ceiling_stops_on_the_turn_after_it() {
        let limits = Limits::from_options(3, 0.0);
        assert_eq!(limits.turn_entry(3), LimitVerdict::Continue);
        assert_eq!(
            limits.turn_entry(4),
            LimitVerdict::Stop(TerminalReason::MaxTurnsReached)
        );
    }

    #[test]
    fn each_milestone_is_reported_once() {
        let mut clock = clock_at(30);
        assert_eq!(clock.next_milestone(), Some(25));
        assert_eq!(clock.next_milestone(), None);
        assert!((clock.fraction() - 0.3).abs() < 0.05);
    }

    #[test]
    fn crossing_two_milestones_reports_only_the_later_one() {
        let mut clock = clock_at(60);
        assert_eq!(clock.next_milestone(), Some(50));
        assert_eq!(clock.next_milestone(), None);
    }

    #[test]
    fn the_last_stretch_is_announced() {
        let mut clock = clock_at(95);
        assert_eq!(clock.next_milestone(), Some(90));
        assert_eq!(clock.next_milestone(), None);
    }

    #[test]
    fn the_reminder_carries_the_numbers_and_the_urgency() {
        let mut clock = clock_at(30);
        let reminder = clock.next_reminder().expect("a milestone is due");
        assert!(reminder.contains("25 % of the budget used"), "{reminder}");
        assert!(reminder.contains("about 70 s remain"), "{reminder}");
        assert!(reminder.contains("Keep the remaining work"), "{reminder}");

        // The next turn, with no milestone crossed, is quiet.
        assert_eq!(clock.next_reminder(), None);
    }
}
