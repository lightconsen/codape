//! What one streamed request produced, and the merger that reconciles a
//! retried attempt against the text already delivered.
//!
//! Split out of the engine monolith (§6.5).

use super::{ThinkingBlock, ToolCall, ToolResult, UsageSummary};

/// What one streamed request produced.
///
/// The stop reason is part of it: the blocking path has always had it on the
/// response, and the streaming path used to drop it — which is why a truncated
/// answer looked like a finished turn.
#[derive(Debug, Clone)]
pub(super) struct StreamedResponse {
    pub(super) content: String,
    pub(super) tool_calls: Vec<ToolCall>,
    /// Calls that were executed while the stream was still running.
    ///
    /// Their `tool_use` messages still have to be written to the session: the
    /// assistant turn and its `tool_result` are a pair, and a history with the
    /// result but not the call is rejected by the provider.
    pub(super) early_calls: Vec<ToolCall>,
    pub(super) early_results: Vec<ToolResult>,
    pub(super) usage: UsageSummary,
    pub(super) stop_reason: String,
    /// Why the stream died before the provider finished the answer, when it
    /// did and what had arrived was returned anyway.
    ///
    /// This cannot be read off `stop_reason`: the fail-open path has no
    /// provider stop reason to report, so it fills in `"end_turn"` — the same
    /// word a finished answer carries. Without this field a caller cannot tell
    /// "the model finished" from "the connection dropped at 60 %", which is
    /// exactly the distinction a reader needs to decide whether to trust the
    /// text.
    pub(super) stream_error: Option<String>,
    /// A thinking block the provider requires to be passed back, if any.
    pub(super) thinking: Option<ThinkingBlock>,
    /// Blocks the provider produced by running its own tools, in order, each
    /// paired with how much text preceded it.
    ///
    /// Nothing local executes these and nothing local reads them; they exist
    /// so the assistant turn that contains them can be sent back whole. The
    /// offset is what keeps that turn whole: a search result sits *before* the
    /// text it supports, and an assistant turn whose blocks arrive reordered
    /// is not the turn the provider produced.
    pub(super) server_blocks: Vec<(usize, serde_json::Value)>,
}

/// The output ceiling a `max_tokens` turn that produced nothing should be
/// re-asked with, if re-asking is worth anything.
///
/// A reasoning model on a hard step can spend the whole ceiling thinking and
/// emit neither text nor a tool call. Re-asking it at the same ceiling is a
/// coin flip that costs a full request, so this only offers a retry when the
/// request can actually carry a larger one. `None` means "do not retry": the
/// turn limits it spent are real and the answer is that this run produced
/// nothing.
///
/// The bound is the provider's own rule — `input + max_tokens ≤ window` — plus
/// the ceiling `CODAPE_MAX_TOKENS` already applies statically: never above half
/// the window. That second bound is not cosmetic. The context size used here is
/// an estimate, and the heuristic under-counts JSON- and code-heavy traffic by
/// 30-40 %, so a request sized to the last available token would be rejected on
/// arrival. Half leaves the estimate room to be wrong, and it is the only
/// ceiling compaction can recover from — the compaction line never drops below
/// half the window, so a ceiling above it would leave nothing to compact into.
///
/// The window comes from the engine rather than the model, so a window the
/// provider stated after an overflow, or one configured in settings, is the
/// one used. A window nobody established is not used at all: guessing one
/// small would invent a limit, and guessing one large would send a request
/// the provider rejects.
#[must_use]
pub(super) fn retry_ceiling(
    used: u32,
    context_tokens: usize,
    window: crate::types::ResolvedContextWindow,
) -> Option<u32> {
    if window.tokens == 0 || window.source.is_guess() {
        return None;
    }
    let available = window.tokens.saturating_sub(context_tokens);
    let recoverable = window.tokens / 2;
    let room = available.min(recoverable);
    let candidate = used
        .saturating_mul(2)
        .min(u32::try_from(room).unwrap_or(u32::MAX));
    // No headroom means a bigger number would be rejected, and the same one
    // would be spent the same way.
    (candidate > used).then_some(candidate)
}

/// Whether a provider's stop reason means "the answer was cut off".
///
/// Providers spell it two ways: `max_tokens` is Anthropic's, `length` is
/// OpenAI's. Reading only one of them means a truncated answer from the other
/// provider is reported as a finished turn.
#[must_use]
pub(super) fn stop_reason_eq(stop_reason: &str, expected: &str) -> bool {
    match expected {
        "max_tokens" => stop_reason == "max_tokens" || stop_reason == "length",
        other => stop_reason == other,
    }
}

/// Combine text delivered before a retry with the text the retry produced.
///
/// A stream cannot be resumed at a byte offset, so a retry re-requests the
/// turn from the beginning and the model regenerates the opening it already
/// produced. The two texts therefore share a prefix, and taking the longer one
/// keeps the reader from being shown the same sentence twice. When the retry
/// instead picks up past where the first attempt stopped — or diverges — both
/// are kept, so nothing already delivered is lost.
///
/// This is the all-at-once form, kept as the reference behaviour for tests.
/// The streaming loop uses [`StreamTextMerger`], which reaches the same result
/// one delta at a time.
#[cfg(test)]
#[must_use]
pub(super) fn merge_stream_text(delivered: &str, retried: &str) -> String {
    if retried.starts_with(delivered) {
        retried.to_string()
    } else if delivered.starts_with(retried) {
        delivered.to_string()
    } else {
        let mut merged = String::with_capacity(delivered.len() + retried.len());
        merged.push_str(delivered);
        merged.push_str(retried);
        merged
    }
}

/// Incrementally merge the text of a retried stream.
///
/// A retry regenerates the answer from the beginning. Comparing the whole
/// accumulated attempt against the whole delivered text on every delta — as
/// the loop used to — re-applied the repeated opening once per delta, so a
/// divergent retry emitted `x`, then `xy`, then `xyz` instead of the three
/// fragments once, and the output grew quadratically.
///
/// This tracks the attempt separately from what the reader has seen. Each
/// delta is examined exactly once: it is skipped while it still reproduces
/// the delivered prefix, and from the point the retry diverges (or picks up
/// past what was delivered) the new suffix is emitted once and appended to
/// the delivered text.
#[derive(Debug, Default)]
pub(super) struct StreamTextMerger {
    /// Everything emitted to the reader so far, across attempts.
    pub(super) delivered: String,
    /// The current attempt's text. A retry starts it again from empty.
    pub(super) attempt: String,
    /// Set once the attempt stops matching the delivered prefix.
    pub(super) diverged: bool,
}

impl StreamTextMerger {
    pub(super) fn new() -> Self {
        Self::default()
    }

    /// Start a fresh attempt. A retry regenerates the answer from the top, so
    /// the comparison with what was delivered starts over.
    pub(super) fn begin_attempt(&mut self) {
        self.attempt.clear();
        self.diverged = false;
    }

    /// The text emitted to the reader so far.
    pub(super) fn delivered(&self) -> &str {
        &self.delivered
    }

    /// Finish streaming, returning the full delivered text.
    pub(super) fn into_delivered(self) -> String {
        self.delivered
    }

    /// Merge one delta from the current attempt.
    ///
    /// Returns only the bytes the reader has not seen yet, or `None` when the
    /// delta merely repeats the already-delivered opening.
    pub(super) fn push_delta(&mut self, delta: &str) -> Option<String> {
        if delta.is_empty() {
            return None;
        }

        let start = self.attempt.len();
        self.attempt.push_str(delta);

        if self.diverged {
            self.delivered.push_str(delta);
            return Some(delta.to_string());
        }

        // Until the attempt diverges, its prefix matches the delivered text
        // byte for byte, so `position` is a char boundary in both strings.
        let mut position = start;
        for ch in delta.chars() {
            match self
                .delivered
                .get(position..)
                .and_then(|s| s.chars().next())
            {
                Some(delivered_ch) if delivered_ch == ch => {
                    position += ch.len_utf8();
                }
                _ => {
                    // The retry has either diverged from the delivered answer
                    // or run past its end. Everything from here is new.
                    self.diverged = true;
                    let new_text = self.attempt[position..].to_string();
                    self.delivered.push_str(&new_text);
                    return Some(new_text);
                }
            }
        }

        None
    }
}
