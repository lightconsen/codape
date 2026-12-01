//! The run's stop conditions, evaluated in one place.
//!
//! A run has five ways to stop: the output-token budget, the dollar ceiling,
//! `max_turns`, the wall-clock budget, and the context window. Before the
//! audit's ENG-1 fix, the first two were conflated with the *context* problem
//! — a spent budget was routed into compaction recovery, which shrinks the
//! input history and cannot lower an output-token count, so the loop never
//! stopped.
//!
//! [`SpendLimits`] owns the spend-side decision (token budget + dollar
//! ceiling). The context window drives compaction elsewhere; `max_turns` and
//! the wall clock are checked at the loop top. Every future stop condition
//! joins the verdict here instead of growing another inline `if` at the four
//! continuation points.

use crate::engine::TerminalReason;
use crate::types::UsageSummary;

/// The verdict a continuation point acts on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LimitVerdict {
    /// The run may continue.
    Continue,
    /// The run must stop, reporting this reason.
    Stop(TerminalReason),
}

/// The spend-side stop conditions: output-token budget and dollar ceiling.
#[derive(Debug, Clone, Copy)]
pub struct SpendLimits {
    /// The submission's dollar ceiling; `0.0` disables it.
    pub max_budget_usd: f64,
}

impl SpendLimits {
    /// Build from a submission's options.
    #[must_use]
    pub const fn from_options(max_budget_usd: f64) -> Self {
        Self { max_budget_usd }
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
    pub fn verdict(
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

#[cfg(test)]
mod tests {
    use super::*;

    fn usage(input: usize, output: usize) -> UsageSummary {
        UsageSummary {
            input_tokens: input,
            output_tokens: output,
            cache_read_tokens: 0,
            cache_creation_tokens: 0,
        }
    }

    #[test]
    fn token_exhaustion_stops_before_the_dollar_check() {
        let limits = SpendLimits::from_options(0.0);
        assert_eq!(
            limits.verdict(true, None, &usage(0, 0)),
            LimitVerdict::Stop(TerminalReason::BudgetExhausted),
            "a spent token budget stops the run even with the ceiling disabled"
        );
    }

    #[test]
    fn a_zero_dollar_ceiling_disables_enforcement() {
        let limits = SpendLimits::from_options(0.0);
        assert_eq!(
            limits.verdict(false, Some(1_000.0), &usage(100, 100)),
            LimitVerdict::Continue
        );
    }

    #[test]
    fn a_known_cost_at_or_above_the_ceiling_stops() {
        let limits = SpendLimits::from_options(1.0);
        assert_eq!(
            limits.verdict(false, Some(1.0), &usage(0, 0)),
            LimitVerdict::Stop(TerminalReason::BudgetExhausted)
        );
        assert_eq!(
            limits.verdict(false, Some(0.99), &usage(0, 0)),
            LimitVerdict::Continue
        );
    }

    #[test]
    fn an_unpriced_model_falls_back_to_the_flat_estimate() {
        // 10k + 10k tokens at $3/M ≈ $0.06 — above the 1¢ ceiling.
        let limits = SpendLimits::from_options(0.01);
        assert_eq!(
            limits.verdict(false, None, &usage(10_000, 10_000)),
            LimitVerdict::Stop(TerminalReason::BudgetExhausted),
            "an unpriced model must not make the ceiling disappear"
        );
        // The same spend under a 1-dollar ceiling continues.
        let limits = SpendLimits::from_options(1.0);
        assert_eq!(
            limits.verdict(false, None, &usage(10_000, 10_000)),
            LimitVerdict::Continue
        );
    }
}
