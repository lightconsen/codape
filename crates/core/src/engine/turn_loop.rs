//! The turn loop's decision functions, split out of the engine module.
//!
//! §6.5 first step: the pure loop-decision logic — what a provider's stop
//! reason asks for, whether the last message means "keep going", and what
//! the run does with each terminal reason — lives here, readable and
//! testable without the engine's 17k lines around it. The next slice moves
//! the loop itself.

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

    if matches!(
        reason,
        TerminalReason::Completed
            | TerminalReason::Error(_)
            | TerminalReason::TokenLimitStop { .. }
            | TerminalReason::LoopDetected { .. }
            | TerminalReason::ApiUnavailable { .. }
            | TerminalReason::IncompleteAnswer { .. }
    ) {
        if matches!(reason, TerminalReason::Completed) && last_message_is_tool_result {
            LoopStep::Continue
        } else {
            LoopStep::Break(reason.clone())
        }
    } else {
        LoopStep::Continue
    }
}
