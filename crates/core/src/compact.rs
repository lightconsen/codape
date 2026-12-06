//! Compact strategies for reducing context window size.
//!
//! Every strategy here is **client-side**: it rewrites the message list in
//! this process, before the request is sent. Codape has no server-side
//! context management, so nothing in this module corresponds to the reference
//! implementation's `clear_tool_uses_20250919` context-management instruction,
//! where the request tells the *server* to drop old tool results and the local
//! transcript is left untouched. Do not read these functions as a wrapper over
//! that mechanism — they are the whole of Codape's compaction, and the model
//! sees whatever this code leaves behind.
//!
//! Four strategies are available, ranging from light to aggressive:
//! - **Micro**: Truncate early tool results to their head and tail
//! - **Auto**: Micro + remove pure-text assistant messages
//! - **Reactive**: Auto + truncate older conversation turns
//! - **Snip**: Truncate history at a boundary point, preserving essential context

use crate::prompt::{CompactConfig, PromptCompiler};
use crate::types::{
    ContextWindowResolver, ContextWindowSource, IMAGE_TOKEN_ESTIMATE, Message, MessageContent,
    ModelId, ResolvedContextWindow, Role, ThinkingBlock, ToolResult,
};

// ─── Compact Strategy ───────────────────────────────────────────────────────

/// The opening tag that marks a compaction handoff summary.
const CONTEXT_SUMMARY_OPEN: &str = "<context_summary>";

/// Which compact strategy to apply.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompactStrategy {
    /// Lightest: replace early tool results with summaries.
    Micro,
    /// Moderate: micro + remove pure-text assistant messages.
    Auto,
    /// Aggressive: auto + truncate older turns.
    Reactive,
    /// Most aggressive: truncate history at a snip point.
    Snip,
    /// Last resort: snip, then truncate the largest remaining tool results
    /// and thinking blocks even inside the preserved tail.
    ///
    /// The other strategies preserve recent messages verbatim, which is the
    /// right default but leaves a context that cannot recover when the bulk
    /// sits in the tail. Between dropping a tool output's middle and losing
    /// the session, the former is the cheaper loss. This rung is only used
    /// when the named strategies have stopped making progress.
    LastResort,
}

/// Result of applying a compact strategy.
#[derive(Debug, Clone)]
pub struct CompactResult {
    /// The rung that was requested. This is what the escalation ladder
    /// advances from, so a strategy that falls back to a lighter pass must
    /// still report the rung it was asked to run.
    pub strategy: CompactStrategy,
    /// What actually ran. `Auto` can stop after its micro pass, for example;
    /// the ladder uses `strategy`, while telemetry uses this.
    pub effective: CompactStrategy,
    /// Messages after compaction.
    pub messages: Vec<Message>,
    /// Estimated tokens removed.
    pub tokens_removed: usize,
    /// Whether a compact boundary message was inserted.
    pub boundary_inserted: bool,
    /// Index in the message list where the boundary was inserted.
    pub boundary_index: Option<usize>,
}

// ─── Token estimation for messages ──────────────────────────────────────────

fn message_token_estimate(msg: &Message) -> usize {
    match &msg.content {
        MessageContent::Text(s) => PromptCompiler::estimate_tokens(s),
        MessageContent::ToolCall(tc) => {
            let json = serde_json::to_string(tc).unwrap_or_default();
            PromptCompiler::estimate_tokens(&json)
        }
        MessageContent::ToolResult(tr) => {
            let json = serde_json::to_string(tr).unwrap_or_default();
            PromptCompiler::estimate_tokens(&json)
        }
        MessageContent::Thinking(block) => {
            // Thinking is round-tripped to the provider, so it occupies context
            // even though it is never shown as assistant output.
            PromptCompiler::estimate_tokens(&block.thinking)
                + PromptCompiler::estimate_tokens(&block.signature)
        }
        MessageContent::Image(image) => {
            // Two budgets, not one. The provider bills the image by its pixel
            // tiles, which is what IMAGE_TOKEN_ESTIMATE floors at — but the
            // wire carries the base64 payload and gateways cap the request in
            // *bytes*. A run that accumulates screenshots can sit far under
            // the token window while the request body has long crossed a byte
            // ceiling, and a byte-blind estimate is how a session walks into a
            // 413 with the context meter reading "fine". Charge the larger of
            // the two measures so the compactor sees both budgets.
            PromptCompiler::estimate_tokens(&image.media_type)
                + IMAGE_TOKEN_ESTIMATE.max(PromptCompiler::estimate_tokens(&image.data))
        }
        MessageContent::ServerBlock(server) => {
            // Search results and code-execution output are round-tripped, so
            // they occupy context even though nothing local reads them. The
            // JSON is the closest estimate available: the payload is not a
            // shape this crate models.
            let json = serde_json::to_string(&server.block).unwrap_or_default();
            PromptCompiler::estimate_tokens(&json)
        }
    }
}

fn total_token_estimate(messages: &[Message]) -> usize {
    messages.iter().map(message_token_estimate).sum()
}

// ─── Micro Compact ──────────────────────────────────────────────────────────

/// Parameters for micro compact.
///
/// `head_tokens` and `tail_tokens` split the truncation budget between the two
/// ends of a result (see [`truncate_tool_output`]); only the middle is elided.
#[derive(Debug, Clone, Copy)]
pub struct MicroCompactParams {
    /// Keep the last N tool-result messages verbatim.
    pub keep_recent: usize,
    /// Only truncate tool results larger than this (tokens, chars/4 estimate).
    pub min_result_tokens: usize,
    /// Head tokens kept of a truncated tool result (paths/commands live here).
    pub head_tokens: usize,
    /// Tail tokens kept of a truncated tool result (final output lives here).
    pub tail_tokens: usize,
}

impl Default for MicroCompactParams {
    fn default() -> Self {
        Self {
            keep_recent: 5,
            min_result_tokens: 2_000,
            head_tokens: 1_000,
            tail_tokens: 500,
        }
    }
}

/// Tools whose results micro compact may truncate.
///
/// Only re-derivable results are listed: re-running the command or re-reading
/// the file reconstructs them, so eliding the middle loses nothing that cannot
/// be recovered. Mutating tools (`edit`, `write`, `apply_patch`, …) are
/// deliberately absent — their output records a change that cannot be replayed,
/// and for a diff the elided middle is where the remaining hunks live. A tool
/// that is not listed here keeps its output verbatim.
const MICRO_COMPACT_TOOLS: &[&str] = &[
    "read",
    "shell",
    "bash",
    "grep",
    "rg",
    "glob",
    "websearch",
    "web_search",
    "webfetch",
    "web_fetch",
];

fn is_micro_compactable(name: &str) -> bool {
    MICRO_COMPACT_TOOLS.contains(&name.to_ascii_lowercase().as_str())
}

/// Apply micro compact: shrink early whitelisted tool results in place.
///
/// Keeps the last `keep_recent` tool result messages verbatim. Earlier
/// ones belonging to whitelisted tools and larger than
/// `min_result_tokens` have their output truncated (head + tail kept,
/// middle elided). The message identity — role, `tool_call_id`,
/// `is_error` — is preserved so provider-side tool_use/tool_result
/// pairing survives compaction.
///
/// This edits the transcript itself, so it invalidates any prompt cache over
/// the truncated prefix: only the `keep_recent` results the model most recently
/// saw are left byte-for-byte identical, and everything before the first
/// truncated result is a cache miss on the next request.
#[must_use]
pub fn micro_compact(messages: &[Message], params: MicroCompactParams) -> CompactResult {
    micro_compact_to(messages, params, 0)
}

/// Micro compact that stops once the history is under `target_tokens`.
///
/// Truncating every eligible result removes more than a pass has to: when the
/// landing target is reachable after a third of them, the rest was the model's
/// working set, and rewriting it only buys a cache miss. A zero target keeps
/// the old behaviour (every eligible result).
#[must_use]
pub fn micro_compact_to(
    messages: &[Message],
    params: MicroCompactParams,
    target_tokens: usize,
) -> CompactResult {
    let tokens_before = total_token_estimate(messages);
    let mut current = tokens_before;

    // Map tool_call_id → tool name from the assistant ToolCall messages.
    let tool_names: std::collections::HashMap<&str, &str> = messages
        .iter()
        .filter_map(|m| match &m.content {
            MessageContent::ToolCall(tc) => Some((tc.id.as_str(), tc.name.as_str())),
            _ => None,
        })
        .collect();

    // Find indices of tool result messages
    let tool_result_indices: Vec<usize> = messages
        .iter()
        .enumerate()
        .filter(|(_, m)| matches!(m.role, Role::Tool))
        .map(|(i, _)| i)
        .collect();

    if tool_result_indices.len() <= params.keep_recent {
        // Nothing to compact — all tool results are within keep_recent
        return CompactResult {
            strategy: CompactStrategy::Micro,
            effective: CompactStrategy::Micro,
            messages: messages.to_vec(),
            tokens_removed: 0,
            boundary_inserted: false,
            boundary_index: None,
        };
    }

    // Shrink tool results beyond keep_recent from the end
    let summarize_count = tool_result_indices.len() - params.keep_recent;
    let mut result = messages.to_vec();

    for idx in tool_result_indices.iter().take(summarize_count) {
        if target_tokens > 0 && current <= target_tokens {
            break;
        }
        if let MessageContent::ToolResult(tr) = &result[*idx].content {
            // Conservative: leave unpaired, non-whitelisted or small results
            // intact — never rewrite content we don't actually shrink.
            let name = tool_names.get(tr.tool_call_id.as_str()).copied();
            let Some(name) = name else { continue };
            if !is_micro_compactable(name) {
                continue;
            }
            if PromptCompiler::estimate_tokens(&tr.output) <= params.min_result_tokens {
                continue;
            }
            let before = message_token_estimate(&result[*idx]);
            let truncated =
                truncate_tool_output(&tr.output, params.head_tokens, params.tail_tokens);
            result[*idx] = Message {
                role: Role::Tool,
                content: MessageContent::ToolResult(ToolResult {
                    tool_call_id: tr.tool_call_id.clone(),
                    output: truncated,
                    is_error: tr.is_error,
                    // Text truncation does not touch the image payloads, so
                    // they keep traveling with the compacted result.
                    images: tr.images.clone(),
                }),
            };
            let after = message_token_estimate(&result[*idx]);
            current = current.saturating_sub(before.saturating_sub(after));
        }
    }

    let tokens_after = total_token_estimate(&result);
    CompactResult {
        strategy: CompactStrategy::Micro,
        effective: CompactStrategy::Micro,
        messages: result,
        tokens_removed: tokens_before.saturating_sub(tokens_after),
        boundary_inserted: false,
        boundary_index: None,
    }
}

/// Truncate a tool output keeping head and tail with a token-denominated
/// elision marker.
///
/// Tool outputs tend to start with the command/path (head is signal) and end
/// with the result (tail is signal); the middle is where redundancy lives.
/// The 2:1 head:tail split reflects that tool outputs are more
/// path/command-heavy up front than plain prose.
///
/// Both ends are always kept, which is what makes this safe for the results
/// that matter most: a `cargo test` failure ends with the failing assertion,
/// and a diff ends with its last hunk, so neither is reduced to a bare head.
#[must_use]
pub fn truncate_tool_output(output: &str, head_tokens: usize, tail_tokens: usize) -> String {
    let chars: Vec<char> = output.chars().collect();
    // The budgets are char-denominated (≈ tokens × 4), while the token
    // estimate counts bytes. Clamp both ends to the string and never let them
    // overlap: an overlap duplicates the text and returns something longer
    // than the input, the opposite of what a compact pass is for. When the
    // budgets cover the whole string there is nothing in the middle to elide,
    // so the output passes through untouched.
    let head_chars = (head_tokens * 4).min(chars.len());
    let tail_chars = (tail_tokens * 4).min(chars.len());
    if head_chars + tail_chars >= chars.len() {
        return output.to_string();
    }
    let elided_tokens = PromptCompiler::estimate_tokens(output) - head_tokens - tail_tokens;
    let head_part: String = chars[..head_chars].iter().collect();
    let tail_start = chars.len() - tail_chars;
    let tail_part: String = chars[tail_start..].iter().collect();
    format!("{head_part}\n[... ~{elided_tokens} tokens elided ...]\n{tail_part}")
}

// ─── Auto Compact ───────────────────────────────────────────────────────────

/// Check if auto compact should trigger.
#[must_use]
pub const fn should_auto_compact(
    estimated_tokens: usize,
    threshold: usize,
    _budget: &crate::budget::TokenBudget,
) -> bool {
    estimated_tokens > threshold
}

/// Apply auto compact: micro compact + remove pure-text assistant messages.
///
/// After micro compact, if still over threshold, removes older assistant
/// messages that contain only text (no tool calls).
#[must_use]
pub fn auto_compact(messages: &[Message], threshold: usize) -> CompactResult {
    // First apply micro compact, stopping as soon as the target is met: the
    // results it did not have to touch are the model's working set.
    let micro = micro_compact_to(messages, MicroCompactParams::default(), threshold);

    let tokens_after_micro = total_token_estimate(&micro.messages);
    if tokens_after_micro <= threshold {
        // Report the rung that was requested, not the pass that happened to be
        // enough. Returning a `Micro`-labelled result here made the escalation
        // ladder see `Some(Micro)` on the next turn and choose `Auto` again —
        // the same call with the same arithmetic — so `Auto → Snip` was
        // unreachable exactly when the light passes stopped working.
        return CompactResult {
            strategy: CompactStrategy::Auto,
            effective: CompactStrategy::Micro,
            messages: micro.messages,
            tokens_removed: micro.tokens_removed,
            boundary_inserted: micro.boundary_inserted,
            boundary_index: micro.boundary_index,
        };
    }

    // Additional pass: remove older pure-text assistant messages, oldest
    // first, and stop once the target is met. Removing half unconditionally
    // took a pass from 88 000 tokens to 45 000 against a 70 000 target: the
    // history below the line was deleted for no reason, and the next crossing
    // came sooner.
    let mut result = micro.messages;
    let assistant_text_indices: Vec<usize> = result
        .iter()
        .enumerate()
        .filter(|(_, m)| {
            matches!(m.role, Role::Assistant) && matches!(&m.content, MessageContent::Text(_))
        })
        .map(|(i, _)| i)
        .collect();

    // Half stays the cap: even when the target is unreachable, a single pass
    // does not delete more than the older half of the assistant text.
    let remove_limit = assistant_text_indices.len() / 2;
    let mut to_remove = Vec::new();
    let mut removal = 0usize;
    for idx in assistant_text_indices.iter().take(remove_limit) {
        if tokens_after_micro.saturating_sub(removal) <= threshold {
            break;
        }
        removal = removal.saturating_add(message_token_estimate(&result[*idx]));
        to_remove.push(*idx);
    }
    for idx in to_remove.iter().rev() {
        result.remove(*idx);
    }
    let tokens_after = total_token_estimate(&result);
    CompactResult {
        strategy: CompactStrategy::Auto,
        effective: CompactStrategy::Auto,
        messages: result,
        tokens_removed: tokens_after_micro.saturating_sub(tokens_after),
        boundary_inserted: false,
        boundary_index: None,
    }
}

// ─── Reactive Compact ───────────────────────────────────────────────────────

/// Check if reactive compact should trigger.
#[must_use]
pub fn should_reactive_compact(
    stop_reason: &str,
    estimated_tokens: usize,
    threshold: usize,
) -> bool {
    stop_reason == "max_tokens" || estimated_tokens > threshold
}

/// Whether a message is a `<context_summary>` handoff.
///
/// The summary is the only record of the interval a previous compaction
/// elided, so a later pass that drops it loses history no rule-based strategy
/// can reconstruct. The strategies below treat it like the first user message:
/// always kept.
#[must_use]
pub fn is_context_summary(message: &Message) -> bool {
    matches!(
        &message.content,
        MessageContent::Text(text) if text.contains(CONTEXT_SUMMARY_OPEN)
    )
}

/// The `<context_summary>` messages that sit in a range about to be elided.
fn context_summaries_in(messages: &[Message], range: std::ops::Range<usize>) -> Vec<Message> {
    let end = range.end.min(messages.len());
    let start = range.start.min(end);
    messages[start..end]
        .iter()
        .filter(|m| is_context_summary(m))
        .cloned()
        .collect()
}

/// Apply reactive compact: more aggressive than auto.
///
/// Preserves the first user message and the most recent N turns.
/// Removes everything in between.
#[must_use]
pub fn reactive_compact(messages: &[Message], keep_recent_turns: usize) -> CompactResult {
    if messages.is_empty() {
        return CompactResult {
            strategy: CompactStrategy::Reactive,
            effective: CompactStrategy::Reactive,
            messages: Vec::new(),
            tokens_removed: 0,
            boundary_inserted: false,
            boundary_index: None,
        };
    }

    // Always preserve the first user message
    let first_user_idx = messages.iter().position(|m| matches!(m.role, Role::User));

    // Work backwards to find the start of the last N turns
    // A "turn" starts with a User message
    let user_indices: Vec<usize> = messages
        .iter()
        .enumerate()
        .filter(|(_, m)| matches!(m.role, Role::User))
        .map(|(i, _)| i)
        .collect();

    let tokens_before = total_token_estimate(messages);

    if user_indices.len() <= keep_recent_turns + 1 {
        // Not enough turns to truncate
        return CompactResult {
            strategy: CompactStrategy::Reactive,
            effective: CompactStrategy::Reactive,
            messages: messages.to_vec(),
            tokens_removed: 0,
            boundary_inserted: false,
            boundary_index: None,
        };
    }

    // Keep: first user message + last N turns
    let keep_from = user_indices[user_indices.len() - keep_recent_turns];

    let mut result = Vec::new();

    // Add first user message
    if let Some(idx) = first_user_idx {
        result.push(messages[idx].clone());
    }

    // Add boundary marker if there's a gap
    if let Some(first_idx) = first_user_idx
        && keep_from > first_idx + 1
    {
        insert_compact_boundary_messages(&mut result);
        // A handoff summary inside the elided span is the only record of the
        // history before it. Dropping it here would delete that history a
        // second time, with nothing left to reconstruct it.
        result.extend(context_summaries_in(messages, first_idx + 1..keep_from));
    }

    // Add the last N turns
    for msg in &messages[keep_from..] {
        result.push(msg.clone());
    }

    let tokens_after = total_token_estimate(&result);
    CompactResult {
        strategy: CompactStrategy::Reactive,
        effective: CompactStrategy::Reactive,
        messages: result,
        tokens_removed: tokens_before.saturating_sub(tokens_after),
        boundary_inserted: true,
        boundary_index: first_user_idx.map(|i| i + 1),
    }
}

// ─── Snip Compact ───────────────────────────────────────────────────────────

/// Apply snip compact: truncate history, preserve boundaries.
///
/// Walks backwards from the end, accumulating tokens until reaching
/// `target_tokens`. Always preserves the first user message and any
/// `<context_summary>` handoff, which together are all that is left of the
/// history before the snipped span.
#[must_use]
pub fn snip_compact(messages: &[Message], target_tokens: usize) -> CompactResult {
    if messages.is_empty() {
        return CompactResult {
            strategy: CompactStrategy::Snip,
            effective: CompactStrategy::Snip,
            messages: Vec::new(),
            tokens_removed: 0,
            boundary_inserted: false,
            boundary_index: None,
        };
    }

    let tokens_before = total_token_estimate(messages);

    // If already under target, nothing to do
    if tokens_before <= target_tokens {
        return CompactResult {
            strategy: CompactStrategy::Snip,
            effective: CompactStrategy::Snip,
            messages: messages.to_vec(),
            tokens_removed: 0,
            boundary_inserted: false,
            boundary_index: None,
        };
    }

    // Find the first user message (always preserve)
    let first_user_idx = messages.iter().position(|m| matches!(m.role, Role::User));

    // Walk backwards accumulating tokens
    let mut accumulated = 0usize;
    let mut snip_point = messages.len();

    for i in (0..messages.len()).rev() {
        let token_cost = message_token_estimate(&messages[i]);
        accumulated += token_cost;
        if accumulated > target_tokens {
            snip_point = i + 1;
            break;
        }
        snip_point = i;
    }

    // Ensure we don't snip before the first user message
    if let Some(idx) = first_user_idx
        && snip_point <= idx
    {
        snip_point = idx + 1;
    }

    let mut result = Vec::new();

    // Add first user message
    if let Some(idx) = first_user_idx {
        result.push(messages[idx].clone());

        // Add boundary marker if there's a gap
        if snip_point > idx + 1 {
            insert_compact_boundary_messages(&mut result);
            // The summary a previous pass wrote is the only record of the
            // history before it, so it survives a snip even when the span it
            // sits in does not. Without this, escalating from a summary to
            // `Snip` silently deleted the summary and left a boundary marker
            // claiming history had been "summarized" that nothing described.
            result.extend(context_summaries_in(messages, idx + 1..snip_point));
        }
    }

    // Add messages from snip point onward
    for msg in &messages[snip_point..] {
        result.push(msg.clone());
    }

    let tokens_after = total_token_estimate(&result);
    CompactResult {
        strategy: CompactStrategy::Snip,
        effective: CompactStrategy::Snip,
        messages: result,
        tokens_removed: tokens_before.saturating_sub(tokens_after),
        boundary_inserted: true,
        boundary_index: first_user_idx.map(|i| i + 1),
    }
}

/// Apply the last-resort pass: snip to the target, then truncate whatever
/// large tool results the preserved tail still holds.
///
/// Every other strategy deliberately keeps recent messages byte-identical, and
/// that is right while a lighter rung can still reach the line. It is also a
/// dead end when the bulk of the context *is* a recent tool output: `Snip`
/// keeps the tail whole, so its target can be met on paper while the result
/// stays over the line. At that point the choice is between losing the middle
/// of an output the agent can re-derive and losing the session; this pass
/// chooses the former. It makes no model calls and is safe to run when the
/// recovery budget is spent.
#[must_use]
/// What the last-resort pass can shrink: a tool result's output or a
/// thinking block's reasoning. Both carry only the middle of the content
/// away; the head and the tail stay.
enum ShrinkTarget<'a> {
    ToolResult(&'a ToolResult),
    Thinking(&'a ThinkingBlock),
}

/// Apply the last-resort pass: snip to the target, then truncate whatever
/// large tool results and thinking blocks the preserved tail still holds.
pub fn last_resort_compact(messages: &[Message], target_tokens: usize) -> CompactResult {
    let tokens_before = total_token_estimate(messages);
    let mut result = snip_compact(messages, target_tokens);
    let params = MicroCompactParams::default();

    // Snip already cut whole messages. What can remain over target is a single
    // message larger than the target (usually a tool result in the preserved
    // tail), so shrink the largest one repeatedly. Each truncation keeps head
    // and tail, and no result is shrunk below the micro floor.
    let mut total = total_token_estimate(&result.messages);
    while total > target_tokens {
        let largest = result
            .messages
            .iter()
            .enumerate()
            .filter_map(|(index, message)| match &message.content {
                MessageContent::ToolResult(tr)
                    if message_token_estimate(message) > params.min_result_tokens =>
                {
                    let size = message_token_estimate(message);
                    Some((index, size, ShrinkTarget::ToolResult(tr)))
                }
                // A reasoning model's thinking blocks can dwarf every tool
                // result in the history: one turn's thinking reached 26k
                // tokens in a recorded run, and the bulk of that whole
                // session's context was the model's own reasoning (93%). The
                // thinking of a past turn has no future — only the block that
                // pairs with the very next tool call can still matter to the
                // provider, and that block is in the last assistant turn,
                // which this loop reaches last if it reaches it at all.
                MessageContent::Thinking(t)
                    if message_token_estimate(message) > params.min_result_tokens =>
                {
                    let size = message_token_estimate(message);
                    Some((index, size, ShrinkTarget::Thinking(t)))
                }
                _ => None,
            })
            .max_by_key(|(_, size, _)| *size);

        let Some((index, size, target)) = largest else {
            break;
        };
        let new_content = match target {
            ShrinkTarget::ToolResult(tr) => {
                let truncated =
                    truncate_tool_output(&tr.output, params.head_tokens, params.tail_tokens);
                let new_size = PromptCompiler::estimate_tokens(&truncated);
                if truncated == tr.output || new_size >= size {
                    // Nothing left this pass can safely shrink. Stop rather than spin.
                    break;
                }
                Message {
                    role: Role::Tool,
                    content: MessageContent::ToolResult(ToolResult {
                        tool_call_id: tr.tool_call_id.clone(),
                        output: truncated,
                        is_error: tr.is_error,
                        images: tr.images.clone(),
                    }),
                }
            }
            ShrinkTarget::Thinking(t) => {
                let truncated =
                    truncate_tool_output(&t.thinking, params.head_tokens, params.tail_tokens);
                let new_size = PromptCompiler::estimate_tokens(&truncated);
                if truncated == t.thinking || new_size >= size {
                    break;
                }
                Message {
                    role: result.messages[index].role,
                    content: MessageContent::Thinking(ThinkingBlock {
                        thinking: truncated,
                        signature: t.signature.clone(),
                    }),
                }
            }
        };
        result.messages[index] = new_content;
        total = total_token_estimate(&result.messages);
    }

    let tokens_after = total_token_estimate(&result.messages);
    CompactResult {
        strategy: CompactStrategy::LastResort,
        effective: CompactStrategy::LastResort,
        messages: result.messages,
        tokens_removed: tokens_before.saturating_sub(tokens_after),
        boundary_inserted: result.boundary_inserted,
        boundary_index: result.boundary_index,
    }
}

/// Insert a compact boundary marker into the message list.
pub fn insert_compact_boundary(messages: &mut Vec<Message>, at_index: usize) {
    if at_index <= messages.len() {
        messages.insert(at_index, compact_boundary_message());
    } else {
        messages.push(compact_boundary_message());
    }
}

/// Create a compact boundary marker system message.
#[must_use]
pub fn compact_boundary_message() -> Message {
    Message::system(
        "<codape_compact_boundary>\n\
        Previous conversation history was truncated to reduce context size.\n\
        The conversation prior to this point has been summarized and removed.\n\
        Continue the conversation from this point.\n\
        </codape_compact_boundary>",
    )
}

/// Insert boundary marker messages (used internally by compact strategies).
fn insert_compact_boundary_messages(messages: &mut Vec<Message>) {
    messages.push(compact_boundary_message());
}

// ─── Compact Strategy Selection ─────────────────────────────────────────────

/// Where a session's context sits relative to the compaction lines.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContextLevel {
    /// Room to spare.
    Ok,
    /// Approaching the line: worth telling the user, nothing to do yet.
    Warn,
    /// At the line: compact before sending another request.
    Compact,
    /// The window is spent; a request can no longer be sent.
    Blocked,
}

/// The lines a session's context is measured against, in tokens.
///
/// Claude's arithmetic: the window is what the model can hold, some of it is
/// held back for the reply and the system prompt, and compaction has to happen
/// before the two collide.
///
/// The resolved window travels with the lines: whether it is documented or
/// guessed decides whether the `blocked` line may be enforced. A guessed
/// window compacts early (cheap) but must never refuse a request (a working
/// session turned into a failed one).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompactThresholds {
    /// Compaction line: `window − min(output_reserve, 20 000) − 13 000`.
    pub auto: usize,
    /// Warning line, one buffer below the compaction line.
    pub warn: usize,
    /// Blocked line: `window − 3 000`.
    pub blocked: usize,
    /// Where the window came from.
    pub window_source: ContextWindowSource,
}

impl CompactThresholds {
    /// Resolve the lines for a model's context window.
    ///
    /// Uses the default override chain: process environment, the client-data
    /// file, the built-in model table, and finally the conservative unknown
    /// floor. Callers that own settings or experiment state should use
    /// [`Self::resolve_with`] so those sources participate too.
    #[must_use]
    pub fn resolve(model: &ModelId, config: &CompactConfig) -> Self {
        Self::resolve_with(
            model,
            config,
            &ContextWindowResolver::from_env_and_client_data(),
        )
    }

    /// Resolve the lines through an explicit context-window override chain.
    #[must_use]
    pub fn resolve_with(
        model: &ModelId,
        config: &CompactConfig,
        resolver: &ContextWindowResolver,
    ) -> Self {
        Self::resolve_detailed_for(model, config, resolver.resolve_detailed(&model.0))
    }

    /// Resolve the lines for a context window that has already been looked up.
    ///
    /// Useful when a caller has a provider-reported window or a resolved value
    /// in hand and does not want a second lookup. The source defaults to
    /// [`ContextWindowSource::Table`] — it is a known value as far as this
    /// constructor can tell; use [`Self::resolve_detailed`] to say otherwise.
    #[must_use]
    pub const fn resolve_for_window(config: &CompactConfig, window: usize) -> Self {
        Self::resolve_detailed(
            config,
            ResolvedContextWindow::new(window, ContextWindowSource::Table),
        )
    }

    /// Resolve the lines for a window and the source that decided it.
    #[must_use]
    pub const fn resolve_detailed(config: &CompactConfig, window: ResolvedContextWindow) -> Self {
        Self {
            auto: config.resolve_auto_threshold(window.tokens),
            warn: config.resolve_warning_threshold(window.tokens),
            blocked: config.resolve_blocked_threshold(window.tokens),
            window_source: window.source,
        }
    }

    /// Resolve the lines for a window, sizing the reserve from the model.
    ///
    /// The reserve the compaction line holds back for the model's own reply is
    /// `min(maxOutputTokens, 20 000)` on Claude. Using the flat 20 000 for
    /// every model compacts an 8 192-output model 12 000 tokens earlier than it
    /// has to, which is context thrown away for a reply that could never have
    /// used it. See [`CompactConfig::resolve_auto_threshold_for_cap`].
    #[must_use]
    pub fn resolve_detailed_for(
        model: &ModelId,
        config: &CompactConfig,
        window: ResolvedContextWindow,
    ) -> Self {
        let cap = crate::types::table_max_output_tokens(&model.0);
        let auto = config.resolve_auto_threshold_for_cap(window.tokens, cap);
        Self {
            auto,
            warn: config.resolve_warning_threshold_for_auto(auto),
            blocked: config.resolve_blocked_threshold(window.tokens),
            window_source: window.source,
        }
    }

    /// Whether the hard limit may be enforced at all.
    ///
    /// A guessed window is only a hint: enforcing it turns "this session may
    /// compact early" into "this session cannot run", and nothing here knows
    /// enough to make that call.
    #[must_use]
    pub const fn enforces_blocked(&self) -> bool {
        !self.window_source.is_guess()
    }

    /// Where a threshold-triggered pass aims, as opposed to where it starts.
    ///
    /// The `auto` line is the trigger; compacting exactly to it hands the
    /// session back the smallest possible margin, and the next tool result
    /// crosses again. The warning line is one buffer lower and is already a
    /// meaningful amount of context: landing there buys about 20 000 tokens of
    /// room on a 128K window instead of a few hundred. An unknown or guessed
    /// window uses the same relationship between the two lines.
    #[must_use]
    pub const fn landing(&self) -> usize {
        self.warn
    }

    /// Which line `estimated_tokens` has reached.
    #[must_use]
    pub const fn level(&self, estimated_tokens: usize) -> ContextLevel {
        if self.enforces_blocked() && estimated_tokens >= self.blocked {
            ContextLevel::Blocked
        } else if estimated_tokens >= self.auto {
            ContextLevel::Compact
        } else if estimated_tokens >= self.warn {
            ContextLevel::Warn
        } else {
            ContextLevel::Ok
        }
    }
}

/// Select the appropriate compact strategy based on current state and model.
///
/// The lines come from the model's context window (see [`CompactThresholds`]),
/// not from a percentage of it: a 200K window compacts at 167K, not at 100K, so
/// context is not thrown away while there is still room for it.
#[must_use]
pub fn select_compact_strategy(
    stop_reason: &str,
    estimated_tokens: usize,
    model: &ModelId,
    config: &CompactConfig,
) -> CompactStrategy {
    select_compact_strategy_with(
        stop_reason,
        estimated_tokens,
        model,
        config,
        &ContextWindowResolver::from_env_and_client_data(),
    )
}

/// Select a compact strategy through an explicit context-window override chain.
///
/// This is the settings/experiment-aware form of
/// [`select_compact_strategy`]; the strategy arithmetic is identical.
#[must_use]
pub fn select_compact_strategy_with(
    stop_reason: &str,
    estimated_tokens: usize,
    model: &ModelId,
    config: &CompactConfig,
    resolver: &ContextWindowResolver,
) -> CompactStrategy {
    if stop_reason == "max_tokens" {
        return CompactStrategy::Reactive;
    }

    let thresholds = CompactThresholds::resolve_with(model, config, resolver);
    match thresholds.level(estimated_tokens) {
        // The window is spent: keep only what still fits.
        ContextLevel::Blocked => CompactStrategy::Snip,
        // `history_snip` asks for the snip strategy as soon as compaction is
        // warranted, not only when the window is spent. With the flag off this
        // arm is unreachable and selection is unchanged.
        ContextLevel::Compact if config.prefer_snip => CompactStrategy::Snip,
        ContextLevel::Compact => CompactStrategy::Auto,
        // Claude warns at this level rather than compacting. When a caller has
        // asked for recovery anyway, the lightest pass is the right floor —
        // never a truncation, which is what the most aggressive strategy does.
        ContextLevel::Warn | ContextLevel::Ok => CompactStrategy::Micro,
    }
}

// ─── Cache TTL trigger ──────────────────────────────────────────────────────

/// How long after the last request the prompt cache counts as cold.
///
/// The reference implementation wakes at 90% of the TTL and exits 30 seconds
/// early; for a 5-minute cache both rules name the same instant. Taking the
/// earlier of the two keeps that true for other TTLs too.
///
/// A TTL shorter than the early-exit window falls back to the 90% rule: an
/// early exit that has already passed would otherwise make every request
/// count as a cold cache.
#[must_use]
pub fn cache_ttl_wake_after(
    ttl: std::time::Duration,
    early_exit: std::time::Duration,
) -> std::time::Duration {
    let ninety_percent = ttl * 9 / 10;
    match ttl.checked_sub(early_exit) {
        Some(early) if !early.is_zero() => {
            if ninety_percent < early {
                ninety_percent
            } else {
                early
            }
        }
        _ => ninety_percent,
    }
}

/// Whether an idle gap has reached the point where the cache is nearly cold.
///
/// This is a *timing* trigger, not a size one: it says "compacting now costs
/// nothing extra", not "the context is too big". It is deliberately
/// independent of [`CompactThresholds`] so the two triggers can be reasoned
/// about separately.
#[must_use]
pub fn should_compact_on_cache_ttl(
    idle: std::time::Duration,
    ttl: std::time::Duration,
    early_exit: std::time::Duration,
) -> bool {
    !ttl.is_zero() && idle >= cache_ttl_wake_after(ttl, early_exit)
}

/// A summary computed ahead of the compaction that will spend it.
///
/// Compaction's most visible cost is latency: crossing the line in the middle
/// of a turn means paying for a summarization round-trip before the next
/// request can start. The interval a summary would cover changes only as new
/// messages arrive, so the work can be done early and reused, provided the
/// record says which messages it described.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SummaryDigest {
    /// Where the summarized interval started.
    pub summarize_from: usize,
    /// How many messages past the start the interval ran.
    pub summarize_len: usize,
    /// The generated summary.
    pub summary: String,
}

impl SummaryDigest {
    /// Build a digest for an interval.
    #[must_use]
    pub fn new(summarize_from: usize, summarize_len: usize, summary: impl Into<String>) -> Self {
        Self {
            summarize_from,
            summarize_len,
            summary: summary.into(),
        }
    }

    /// Whether this digest still describes a prefix of the interval `history`
    /// is about to summarize.
    ///
    /// The preserved head cannot move (it is the first user message), so a
    /// digest stays valid as long as its end is still inside the interval. The
    /// tail grows between the warning line and the compaction that follows —
    /// the whole reason to compute early — and a digest that stopped inside
    /// the old interval still summarizes exactly the messages it was built
    /// from. What it must never do is summarize past its own end: messages it
    /// never saw would be elided.
    #[must_use]
    pub const fn covers(&self, history: &[Message], split: &SummarySplit) -> bool {
        let end = self.summarize_from.saturating_add(self.summarize_len);
        split.summarize_from == self.summarize_from
            && end <= split.summarize_to
            && end <= history.len()
    }

    /// The split this digest summarizes.
    ///
    /// Compaction uses it in place of the recomputed one: the messages past
    /// the digest's end are kept verbatim rather than elided, so a summary
    /// made early never claims to cover more than it read.
    #[must_use]
    pub const fn split(&self) -> SummarySplit {
        SummarySplit {
            summarize_from: self.summarize_from,
            summarize_to: self.summarize_from.saturating_add(self.summarize_len),
        }
    }
}

// ─── LLM Summary Compaction ─────────────────────────────────────────────────

/// The interval of messages that an LLM summary compaction replaces.
///
/// `kept_head` preserves the original intent (first user message region),
/// `kept_tail` preserves the live working set (recent turns). Everything
/// strictly between the two is summarized by the LLM.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SummarySplit {
    /// Index of the first message NOT preserved — where summarization starts.
    pub summarize_from: usize,
    /// Index of the first preserved recent message (end of summarize range).
    pub summarize_to: usize,
}

/// Compute the summarize range for LLM summary compaction.
///
/// Invariants (enforced by tests below):
/// - the first user message is always preserved verbatim,
/// - the last `keep_recent_turns` * complete turns (user + response) are
///   preserved, or — when the conversation has fewer turns than that — at
///   least the last `keep_recent_messages` messages are,
/// - the range is empty when there is nothing worth summarizing.
///
/// The message-count floor is what makes the summary path reachable at all
/// for an agentic session: those have one user message and hundreds of tool
/// exchanges, so a turn-counted tail covers everything and there is never a
/// range to summarize.
#[must_use]
pub fn summary_split(
    messages: &[Message],
    keep_recent_turns: usize,
    keep_recent_messages: usize,
) -> SummarySplit {
    let summarize_from = first_user_index(messages).map_or(0, |i| i + 1);
    let summarize_to = tail_start(messages, keep_recent_turns, keep_recent_messages);
    SummarySplit {
        summarize_from: summarize_from.min(summarize_to),
        summarize_to,
    }
}

/// Compute the summarize range with a token ceiling on the preserved tail.
///
/// [`summary_split`] guarantees a message floor but not a size: eight recent
/// messages can hold most of the context when the tail is tool-heavy, which
/// leaves the summary describing a small fraction of the conversation. A
/// non-zero `tail_max_tokens` caps the tail; the token cap may only make the
/// tail smaller, never larger than the message floor allows.
#[must_use]
pub fn summary_split_bounded(
    messages: &[Message],
    keep_recent_turns: usize,
    keep_recent_messages: usize,
    tail_max_tokens: usize,
) -> SummarySplit {
    let base = summary_split(messages, keep_recent_turns, keep_recent_messages);
    if tail_max_tokens == 0 || messages.is_empty() {
        return base;
    }

    // Walk back from the newest message until the tail would exceed the
    // budget; the tail then starts at the first message that still fits.
    let mut accumulated = 0usize;
    let mut token_start = messages.len();
    for i in (0..messages.len()).rev() {
        let cost = message_token_estimate(&messages[i]);
        if accumulated.saturating_add(cost) > tail_max_tokens {
            token_start = i + 1;
            break;
        }
        accumulated = accumulated.saturating_add(cost);
        token_start = i;
    }

    // Start the tail at a user message when one is available after the
    // token-sized point, so a tool call is not separated from its result. If
    // there is none, the message floor is the better fallback.
    let token_start = (token_start..messages.len())
        .find(|i| matches!(messages[*i].role, Role::User))
        .unwrap_or(base.summarize_to);

    // A later start is a smaller tail: the token cap can tighten the message
    // floor but never loosen it.
    let summarize_to = base.summarize_to.max(token_start);
    SummarySplit {
        summarize_from: base.summarize_from.min(summarize_to),
        summarize_to,
    }
}

/// Compute the summarize range with the preserved tail sized to a token
/// budget rather than capped by one.
///
/// [`summary_split`] guarantees a message floor but not a size, and
/// [`summary_split_bounded`] only ever shrinks the tail. Neither can keep a
/// wide context's tail proportional to the room it has: with a single user
/// prompt, the floor is the last eight messages however large the window, so
/// a summarising pass throws away everything between the head and the last
/// eight messages and lands far below its landing line.
///
/// This split grows the tail *backward* until the budget is spent (newest
/// messages are kept first), and never starts it after the message floor, so
/// the floor remains preserved. It also keeps at most two thirds of the
/// messages: on a token-light history the estimates round to zero and the
/// budget would otherwise "fit" the whole history, turning the pass into a
/// replacement of two messages that leaves the context the same size.
#[must_use]
pub fn summary_split_with_tail_budget(
    messages: &[Message],
    keep_recent_turns: usize,
    keep_recent_messages: usize,
    tail_tokens: usize,
) -> SummarySplit {
    let base = summary_split(messages, keep_recent_turns, keep_recent_messages);
    if tail_tokens == 0 || messages.is_empty() {
        return base;
    }

    // Walk back from the newest message until the next one would exceed the
    // budget; the tail then starts where it still fits.
    let mut accumulated = 0usize;
    let mut token_start = messages.len();
    for i in (0..messages.len()).rev() {
        let cost = message_token_estimate(&messages[i]);
        if accumulated.saturating_add(cost) > tail_tokens {
            token_start = i + 1;
            break;
        }
        accumulated = accumulated.saturating_add(cost);
        token_start = i;
    }

    // Start the tail at a user message when one is available after the
    // token-sized point, so a tool call is not separated from its result.
    let aligned = (token_start..messages.len())
        .find(|i| matches!(messages[*i].role, Role::User))
        .unwrap_or(token_start);
    // Earlier than `base.summarize_to` is a larger tail (the budget allowed
    // it); never later, so the message floor is still preserved. The range
    // keeps the two messages the summary path needs even if the budget would
    // otherwise cover the whole history.
    let sized = base.summarize_from.saturating_add(2);
    let keeps_at_most = messages.len().saturating_mul(2) / 3;
    let keep_share = messages.len().saturating_sub(keeps_at_most);
    let summarize_to = base.summarize_to.min(aligned.max(sized).max(keep_share));
    SummarySplit {
        summarize_from: base.summarize_from.min(summarize_to),
        summarize_to,
    }
}

/// Index of the first user message (preserved verbatim, intent anchor).
fn first_user_index(messages: &[Message]) -> Option<usize> {
    messages.iter().position(|m| matches!(m.role, Role::User))
}

/// Index where the preserved recent tail starts.
///
/// Two floors, and the tail starts at the earlier satisfied one so neither
/// invariant is lost:
///
/// - turn-counted: after `keep_recent_turns` user messages have been seen;
/// - message-counted: back up from the end by `keep_recent_messages`
///   messages, then move forward to the nearest user message so a tool call
///   is never separated from its result.
///
/// Before the message floor existed, a session with a single user message
/// returned 0 here — "preserve everything" — and the summary path never ran;
/// the rule-based fallback then removed 35 tokens per attempt while the
/// context kept growing.
fn tail_start(
    messages: &[Message],
    keep_recent_turns: usize,
    keep_recent_messages: usize,
) -> usize {
    let mut turns_seen = 0usize;
    let mut by_turns = None;
    for i in (0..messages.len()).rev() {
        if matches!(messages[i].role, Role::User) {
            turns_seen += 1;
            if turns_seen > keep_recent_turns {
                by_turns = Some(i + 1);
                break;
            }
        }
    }

    let by_messages = if keep_recent_messages >= messages.len() {
        0
    } else {
        let floor = messages.len() - keep_recent_messages;
        // Never split a tool call from its result: start at the nearest user
        // message at or after the floor (a tool result alone is not a turn
        // start). With no user message after the floor, keep the floor.
        (floor..messages.len())
            .find(|i| matches!(messages[*i].role, Role::User))
            .unwrap_or(floor)
    };

    // The message floor always applies; the turn boundary applies only when
    // the conversation actually has that many turns, and then takes the
    // earlier of the two (i.e. the larger preserved tail).
    by_turns.map_or(by_messages, |turns| turns.min(by_messages))
}

/// Render a message for the summarizer input.
fn render_message_for_summary(msg: &Message) -> String {
    match &msg.content {
        MessageContent::Text(s) => format!("[{:?}] {}", msg.role, s),
        MessageContent::ToolCall(tc) => {
            let json = serde_json::to_string(tc).unwrap_or_default();
            format!("[{:?}] tool call: {}", msg.role, json)
        }
        MessageContent::ToolResult(tr) => format!(
            "[tool result for {}] {}",
            tr.tool_call_id,
            truncate_middle(&tr.output, 1_500)
        ),
        // Thinking is provider state, not conversation the summarizer needs.
        MessageContent::Thinking(_) => String::new(),
        // The summarizer cannot see the pixels either; the label is what
        // carries the fact that there was an image and of what kind.
        MessageContent::Image(image) => {
            format!("[{:?}] [image: {}]", msg.role, image.media_type)
        }
        // A provider-run tool block is the answer's evidence, not the
        // answer: a summary that reproduced forty search results would spend
        // the budget it exists to save. The label keeps the fact that a
        // search or a sandbox run happened.
        MessageContent::ServerBlock(server) => {
            format!("[{:?}] [{}]", msg.role, server.summary())
        }
    }
}

/// Render the summarize range into summarizer input, capped to
/// `max_tokens` (chars/4 heuristic, matching `PromptCompiler`).
///
/// When over budget, the largest middle messages are dropped first, and only
/// then the oldest. Dropping strictly oldest-first deleted the part of the
/// range closest to the task prompt — the goal, the constraints, the paths
/// already ruled out — while keeping every repetitive tool result at the end.
/// Both ends of the range carry task state; the bulk in the middle is what a
/// summary can most afford to lose.
#[must_use]
pub fn build_summary_input(
    messages: &[Message],
    split: &SummarySplit,
    max_tokens: usize,
) -> Vec<String> {
    let range = messages
        .get(split.summarize_from..split.summarize_to)
        .unwrap_or(&[]);
    let rendered: Vec<String> = range.iter().map(render_message_for_summary).collect();

    let max_chars = max_tokens.saturating_mul(4);
    let mut total = rendered.iter().map(String::len).sum::<usize>();
    let mut keep = vec![true; rendered.len()];

    // Keep the first two and the last render; drop the largest of the rest.
    if rendered.len() > 4 {
        let mut middle: Vec<usize> = (2..rendered.len() - 1).collect();
        while total > max_chars {
            let Some((position, index)) = middle
                .iter()
                .enumerate()
                .max_by_key(|(_, index)| rendered[**index].len())
            else {
                break;
            };
            let index = *index;
            keep[index] = false;
            total -= rendered[index].len();
            middle.swap_remove(position);
        }
    }

    // If the ends alone are over budget, drop from the front but never the
    // newest render: it is the state the model is about to continue from.
    let mut start = 0usize;
    while total > max_chars && start + 1 < rendered.len() {
        if keep[start] {
            total -= rendered[start].len();
            keep[start] = false;
        }
        start += 1;
    }

    rendered
        .into_iter()
        .zip(keep)
        .filter_map(|(rendered, keep)| keep.then_some(rendered))
        .collect()
}

/// Assemble post-compaction messages for LLM summary compaction.
///
/// Result layout: `[preserved head..] [boundary] [summary] [preserved tail..]`
/// — the boundary separates the original head from the generated summary so
/// the model knows everything before it is elided.
#[must_use]
pub fn assemble_summary_result(
    messages: &[Message],
    split: &SummarySplit,
    summary_text: &str,
    tokens_before: usize,
    tokens_after: usize,
) -> CompactResult {
    let mut result: Vec<Message> = Vec::new();
    // Preserved head (original intent).
    result.extend_from_slice(&messages[..split.summarize_from]);
    // Boundary marker between original head and generated summary.
    if split.summarize_from > 0 {
        result.push(compact_boundary_message());
    }
    // Generated summary as a user message (models treat user-provided
    // handoff context as most salient).
    result.push(Message::user(format!(
        "{CONTEXT_SUMMARY_OPEN}\n{summary_text}\n</context_summary>\n\
         (The above is a summary of earlier conversation. Earlier messages \
         have been compacted away. Continue from where the summary leaves off.)"
    )));
    // Preserved tail (live working set).
    result.extend_from_slice(&messages[split.summarize_to..]);

    CompactResult {
        strategy: CompactStrategy::Auto,
        effective: CompactStrategy::Auto,
        messages: result,
        tokens_removed: tokens_before.saturating_sub(tokens_after),
        boundary_inserted: true,
        boundary_index: Some(split.summarize_from),
    }
}

/// Truncate a long string in the middle, keeping head and tail.
///
/// Tool outputs tend to start with the command/path (head is signal) and end
/// with the result (tail is signal); the middle is where redundancy lives.
#[must_use]
pub fn truncate_middle(text: &str, max_chars: usize) -> String {
    const ELIDER_EXTRA: usize = 40; // "\n[... N chars elided ...]\n" headroom

    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    let budget = max_chars.saturating_sub(ELIDER_EXTRA);
    let head = budget * 2 / 3;
    let tail = budget - head;
    let chars: Vec<char> = text.chars().collect();
    let elided = chars.len() - head - tail;
    let head_part: String = chars[..head].iter().collect();
    let tail_part: String = chars[chars.len() - tail..].iter().collect();
    format!("{head_part}\n[... {elided} chars elided ...]\n{tail_part}")
}

// ─── Post-Compact File Restore ──────────────────────────────────────────────

/// File-path-like input keys for read-style tools.
const FILE_PATH_KEYS: &[&str] = &["file_path", "path", "filename", "file"];

/// Extract the most recent file paths read inside the summarized interval.
///
/// Scans tool calls (and tool results echoing their inputs) in
/// `messages[split.summarize_from..split.summarize_to]`, collecting paths
/// from read-style tools; returns at most `max_files`, most recent last.
///
/// Used to build the post-compact restore hint so the agent knows which
/// files' contents were compacted away and can re-read them on demand.
#[must_use]
pub fn extract_recent_file_paths(
    messages: &[Message],
    split: &SummarySplit,
    max_files: usize,
) -> Vec<String> {
    if max_files == 0 {
        return Vec::new();
    }
    let range = messages
        .get(split.summarize_from..split.summarize_to)
        .unwrap_or(&[]);

    let is_read_tool = |name: &str| {
        name.eq_ignore_ascii_case("read")
            || name.eq_ignore_ascii_case("file_read")
            || name.eq_ignore_ascii_case("cat")
    };

    let mut paths: Vec<String> = Vec::new();
    for msg in range {
        if let MessageContent::ToolCall(tc) = &msg.content {
            if !is_read_tool(&tc.name) {
                continue;
            }
            for key in FILE_PATH_KEYS {
                if let Some(path) = tc.input.get(*key).and_then(|v| v.as_str()) {
                    let path = path.trim().to_string();
                    if !path.is_empty() && !paths.contains(&path) {
                        paths.push(path);
                    }
                    break;
                }
            }
        }
    }

    // Most recent files matter most: take from the end.
    let start = paths.len().saturating_sub(max_files);
    paths.split_off(start)
}

/// Build the post-compact file-restore message.
///
/// Returns `None` when there are no file paths to restore.
#[must_use]
pub fn file_restore_message(paths: &[String]) -> Option<Message> {
    if paths.is_empty() {
        return None;
    }
    let list = paths
        .iter()
        .map(|p| format!("- {p}"))
        .collect::<Vec<_>>()
        .join("\n");
    Some(Message::user(format!(
        "<post_compact_file_restore>\n\
         The following files were read earlier in this conversation, but their \
         contents were compacted away with the summarized history:\n\n{list}\n\n\
         Re-read any of them with the Read tool if their contents matter for \
         the current work.\n\
         </post_compact_file_restore>"
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::ImageBlock;
    use proptest::prelude::*;

    fn make_tool_result(output: &str) -> Message {
        Message::tool(ToolResult {
            tool_call_id: "tc_test".into(),
            output: output.to_string(),
            is_error: false,
            images: Vec::new(),
        })
    }

    #[test]
    fn a_large_image_costs_more_than_the_tile_floor() {
        // The wire carries the base64 payload and gateways cap requests in
        // bytes, so a 40 KB base64 image must read as more than the flat
        // tile-based floor — otherwise the compactor cannot see the byte
        // budget at all.
        let image = Message {
            role: Role::User,
            content: MessageContent::Image(ImageBlock {
                media_type: "image/png".into(),
                data: "a".repeat(40_000),
            }),
        };
        assert!(
            message_token_estimate(&image) > IMAGE_TOKEN_ESTIMATE,
            "a large image must exceed the flat floor"
        );
    }

    #[test]
    fn a_small_image_keeps_the_tile_floor() {
        let image = Message {
            role: Role::User,
            content: MessageContent::Image(ImageBlock {
                media_type: "image/png".into(),
                data: "a".repeat(400),
            }),
        };
        assert!(
            message_token_estimate(&image) >= IMAGE_TOKEN_ESTIMATE,
            "the floor still applies to small images"
        );
    }

    /// A stable rendering of a message's content, for assertions. `Message`
    /// does not implement `PartialEq`, and compaction must preserve content
    /// exactly as the provider sees it.
    fn content_json(message: &Message) -> String {
        serde_json::to_string(&message.content).unwrap_or_default()
    }

    /// A paired assistant ToolCall + tool result exchange, as produced by
    /// a real turn. `micro_compact` needs the ToolCall side to resolve the
    /// tool name for the whitelist check.
    fn make_tool_exchange(id: &str, name: &str, output: &str) -> Vec<Message> {
        vec![
            Message {
                role: Role::Assistant,
                content: MessageContent::ToolCall(crate::types::ToolCall {
                    id: id.into(),
                    name: name.into(),
                    input: serde_json::json!({}),
                }),
            },
            Message::tool(ToolResult {
                tool_call_id: id.into(),
                output: output.to_string(),
                is_error: false,
                images: Vec::new(),
            }),
        ]
    }

    fn make_assistant_text(text: &str) -> Message {
        Message::assistant(text)
    }

    fn make_user_text(text: &str) -> Message {
        Message::user(text)
    }

    #[test]
    fn micro_compact_reduces_token_count() {
        let mut messages = Vec::new();
        messages.push(make_user_text("hello"));
        messages.push(make_assistant_text("sure"));
        messages.extend(make_tool_exchange("tc_1", "read", &"x".repeat(40_000))); // large read result
        messages.push(make_user_text("next"));
        messages.push(make_assistant_text("ok"));
        messages.extend(make_tool_exchange("tc_2", "read", "small"));

        let result = micro_compact(
            &messages,
            MicroCompactParams {
                keep_recent: 1,
                ..Default::default()
            },
        );

        // Should have reduced token count
        assert!(result.tokens_removed > 0);
        assert_eq!(result.messages.len(), messages.len()); // same count, output shrunk
    }

    /// Micro compaction is the lightest rung, and truncating a result it does
    /// not need to is a cache miss for nothing: it stops once the history is
    /// already under the target it was given.
    #[test]
    fn micro_compact_to_stops_once_under_the_target() {
        let mut messages = vec![make_user_text("start")];
        for i in 0..9 {
            messages.extend(make_tool_exchange(
                &format!("tc_{i}"),
                "read",
                &"o".repeat(12_000),
            ));
        }
        let params = MicroCompactParams {
            keep_recent: 5,
            ..Default::default()
        };
        let total = total_token_estimate(&messages);

        let none = micro_compact_to(&messages, params, total);
        assert_eq!(
            none.tokens_removed, 0,
            "a target the history already meets must not rewrite anything"
        );

        let full = micro_compact(&messages, params);
        assert!(full.tokens_removed > 0);

        // One truncation saves more than 1 000 tokens, so this target is
        // reached after the first eligible result.
        let partial = micro_compact_to(&messages, params, total - 1_000);
        assert!(partial.tokens_removed > 0, "the pass removed nothing");
        assert!(
            partial.tokens_removed < full.tokens_removed,
            "the targeted pass truncated more than it needed: {} vs {}",
            partial.tokens_removed,
            full.tokens_removed
        );
    }

    #[test]
    fn micro_compact_preserves_recent_tool_results() {
        let mut messages = Vec::new();
        messages.extend(make_tool_exchange("tc_1", "read", &"a".repeat(40_000)));
        messages.extend(make_tool_exchange("tc_2", "read", &"b".repeat(40_000)));
        messages.extend(make_tool_exchange("tc_3", "read", "recent_result"));

        let result = micro_compact(
            &messages,
            MicroCompactParams {
                keep_recent: 1,
                ..Default::default()
            },
        );

        // Last tool result should be intact
        let last = &result.messages[5];
        if let MessageContent::ToolResult(tr) = &last.content {
            assert_eq!(tr.output, "recent_result");
        } else {
            panic!("expected tool result");
        }

        // Earlier ones keep their message identity (Tool role, same id)
        // and their output is shrunk, not converted to a system message.
        let first = &result.messages[1];
        assert!(matches!(first.role, Role::Tool));
        if let MessageContent::ToolResult(tr) = &first.content {
            assert_eq!(tr.tool_call_id, "tc_1");
            assert!(tr.output.contains("tokens elided"));
        } else {
            panic!("expected tool result");
        }
    }

    #[test]
    fn micro_compact_preserves_tool_result_identity() {
        let mut messages = Vec::new();
        messages.extend(make_tool_exchange("tc_1", "read", &"y".repeat(40_000)));
        messages.extend(make_tool_exchange("tc_2", "read", "recent"));

        let result = micro_compact(
            &messages,
            MicroCompactParams {
                keep_recent: 1,
                ..Default::default()
            },
        );

        // Message count unchanged, role/tool_call_id/is_error unchanged.
        assert_eq!(result.messages.len(), messages.len());
        let first = &result.messages[1];
        assert!(matches!(first.role, Role::Tool));
        if let MessageContent::ToolResult(tr) = &first.content {
            assert_eq!(tr.tool_call_id, "tc_1");
            assert!(!tr.is_error);
            assert!(tr.output.len() < 40_000);
            assert!(tr.output.contains("tokens elided"));
        } else {
            panic!("expected tool result");
        }
    }

    #[test]
    fn micro_compact_respects_tool_whitelist() {
        let mut messages = Vec::new();
        messages.extend(make_tool_exchange("tc_1", "task", &"z".repeat(40_000)));
        messages.extend(make_tool_exchange(
            "tc_2",
            "unknown_tool",
            &"z".repeat(40_000),
        ));
        messages.extend(make_tool_exchange("tc_3", "read", "recent"));

        let result = micro_compact(
            &messages,
            MicroCompactParams {
                keep_recent: 1,
                ..Default::default()
            },
        );

        // Non-whitelisted tools keep their output verbatim.
        assert_eq!(result.tokens_removed, 0);
        if let MessageContent::ToolResult(tr) = &result.messages[1].content {
            assert_eq!(tr.output, "z".repeat(40_000));
        } else {
            panic!("expected tool result");
        }
    }

    #[test]
    fn micro_compact_leaves_mutating_tool_results_verbatim() {
        // A mutating tool's output records a change that cannot be replayed,
        // and a large one is usually a diff whose elided middle is where the
        // remaining hunks live. Unlike a re-derivable read/shell result, it
        // must never be truncated.
        for name in ["edit", "write", "apply_patch"] {
            let mut messages = Vec::new();
            messages.extend(make_tool_exchange("tc_1", name, &"d".repeat(40_000)));
            messages.extend(make_tool_exchange("tc_2", "read", "recent"));

            let result = micro_compact(
                &messages,
                MicroCompactParams {
                    keep_recent: 1,
                    ..Default::default()
                },
            );

            assert_eq!(result.tokens_removed, 0, "{name} result was truncated");
            if let MessageContent::ToolResult(tr) = &result.messages[1].content {
                assert_eq!(tr.output, "d".repeat(40_000), "{name} output changed");
            } else {
                panic!("expected tool result for {name}");
            }
        }
    }

    #[test]
    fn micro_compact_leaves_small_results_intact() {
        let mut messages = Vec::new();
        messages.extend(make_tool_exchange("tc_1", "read", "tiny output"));
        messages.extend(make_tool_exchange("tc_2", "read", "recent"));

        let result = micro_compact(
            &messages,
            MicroCompactParams {
                keep_recent: 1,
                ..Default::default()
            },
        );

        // Small results are not rewritten (no-op preserves cache).
        assert_eq!(result.tokens_removed, 0);
        if let MessageContent::ToolResult(tr) = &result.messages[1].content {
            assert_eq!(tr.output, "tiny output");
        } else {
            panic!("expected tool result");
        }
    }

    #[test]
    fn micro_compact_unpaired_result_untouched() {
        let messages = vec![
            make_tool_result(&"orphan".repeat(2000)),
            make_tool_result("recent"),
        ];

        let result = micro_compact(
            &messages,
            MicroCompactParams {
                keep_recent: 1,
                ..Default::default()
            },
        );

        // No paired ToolCall → conservative no-op.
        assert_eq!(result.tokens_removed, 0);
        assert!(matches!(result.messages[0].role, Role::Tool));
    }

    #[test]
    fn truncate_tool_output_keeps_head_and_tail_with_token_marker() {
        let output = format!(
            "{}\n{}\n{}",
            "h".repeat(4000),
            "-".repeat(8000),
            "t".repeat(2000)
        );
        let truncated = truncate_tool_output(&output, 1_000, 500);

        assert!(truncated.len() < output.len());
        assert!(truncated.starts_with(&"h".repeat(4000)));
        assert!(truncated.ends_with(&"t".repeat(2000)));
        assert!(truncated.contains("tokens elided"));
    }

    #[test]
    fn truncate_tool_output_uses_four_chars_per_token() {
        let output = "h".repeat(100) + &"m".repeat(800) + &"t".repeat(100);
        let truncated = truncate_tool_output(&output, 10, 5);
        assert!(truncated.starts_with(&"h".repeat(40)), "{truncated}");
        assert!(truncated.ends_with(&"t".repeat(20)), "{truncated}");
        // 1000 bytes / 4 = 250 tokens, minus the 10 + 5 kept.
        assert!(
            truncated.contains("[... ~235 tokens elided ...]"),
            "{truncated}"
        );
    }

    #[test]
    fn truncate_tool_output_budget_is_the_sum_of_both_ends() {
        // 600 bytes ≈ 150 tokens; head 100 + tail 100 covers it, so nothing
        // is elided even though neither end alone does.
        let output = "x".repeat(600);
        assert_eq!(truncate_tool_output(&output, 100, 100), output);
    }

    #[test]
    fn truncate_tool_output_passthrough_below_threshold() {
        let output = "small output";
        assert_eq!(truncate_tool_output(output, 1_000, 500), output);
    }

    #[test]
    fn truncate_tool_output_multibyte_safe() {
        // Emoji + CJK: naive byte slicing would panic here.
        let output = "🦀".repeat(5000) + &"汉".repeat(5000);
        let truncated = truncate_tool_output(&output, 100, 50);

        assert!(truncated.contains("tokens elided"));
        assert!(truncated.chars().count() < output.chars().count());
    }

    #[test]
    fn truncate_tool_output_never_grows_multibyte_output() {
        // 3 000 CJK chars is 9 000 bytes, so the byte-based token estimate
        // (9 000 / 4 = 2 250) clears the 1 500-token budget, while the char
        // count (3 000) sits below the 4 000 + 2 000 char head+tail budget.
        // Slicing by those budgets made the head and tail overlap, so the
        // "truncated" output came back longer than the input.
        let output = "汉".repeat(3_000);
        let truncated = truncate_tool_output(&output, 1_000, 500);

        assert!(
            truncated.chars().count() <= output.chars().count(),
            "truncation grew the output: {} chars from {}",
            truncated.chars().count(),
            output.chars().count()
        );
    }

    #[test]
    fn reactive_compaction_triggers_on_max_tokens_or_the_threshold() {
        assert!(should_reactive_compact("max_tokens", 0, 100));
        assert!(!should_reactive_compact("end_turn", 100, 100));
        assert!(should_reactive_compact("end_turn", 101, 100));
        for tokens in [0, 99, 100, 101] {
            assert_eq!(
                should_reactive_compact("end_turn", tokens, 100),
                tokens > 100
            );
        }
    }

    #[test]
    fn cache_ttl_wake_uses_the_ninety_percent_rule_at_the_edges() {
        use std::time::Duration;
        // TTL equal to the early-exit window: falling back to 90% is the only
        // non-zero answer.
        assert_eq!(
            cache_ttl_wake_after(Duration::from_secs(30), Duration::from_secs(30)),
            Duration::from_secs(27)
        );
        // A zero early exit means "90% only", not "TTL − 0".
        assert_eq!(
            cache_ttl_wake_after(Duration::from_secs(300), Duration::ZERO),
            Duration::from_secs(270)
        );
        // The earlier of 90% and TTL − early wins; here they are equal.
        assert_eq!(
            cache_ttl_wake_after(Duration::from_secs(100), Duration::from_secs(10)),
            Duration::from_secs(90)
        );
    }

    #[test]
    fn truncate_middle_splits_the_budget_two_to_one() {
        let text = "a".repeat(1000);
        let out = truncate_middle(&text, 340);
        // budget = 340 - 40 = 300; head = 200, tail = 100.
        assert!(out.starts_with(&"a".repeat(200)));
        assert!(out.ends_with(&"a".repeat(100)));
        assert!(out.contains("[... 700 chars elided ...]"), "{out}");
        let head = out.split('\n').next().unwrap();
        let tail = out.rsplit('\n').next().unwrap();
        assert_eq!(head.chars().count(), 200);
        assert_eq!(tail.chars().count(), 100);
    }

    #[test]
    fn truncate_middle_never_panics_on_a_tiny_budget() {
        let out = truncate_middle(&"a".repeat(100), 1);
        assert_ne!(out, "");
        assert!(out.contains("chars elided"));
    }

    #[test]
    fn build_summary_input_is_empty_for_an_empty_range() {
        let messages = make_conversation(2);
        let split = SummarySplit {
            summarize_from: 1,
            summarize_to: 1,
        };
        assert_eq!(
            build_summary_input(&messages, &split, 1_000),
            Vec::<String>::new()
        );
    }

    #[test]
    fn build_summary_input_keeps_the_newest_message_at_the_boundary() {
        let messages = vec![
            make_user_text("a".repeat(400).as_str()),
            make_user_text("b".repeat(400).as_str()),
            make_user_text("c".repeat(400).as_str()),
        ];
        let split = SummarySplit {
            summarize_from: 0,
            summarize_to: 3,
        };
        let all = build_summary_input(&messages, &split, 1_000);
        assert_eq!(all.len(), 3);
        // Exactly two messages' worth of chars: drops the oldest, keeps the
        // newest.
        let two = build_summary_input(&messages, &split, 250);
        assert_eq!(two.len(), 2);
        assert_eq!(two.last(), all.last());
    }

    #[test]
    fn extract_recent_file_paths_ignores_non_read_tools_and_blank_paths() {
        let messages = vec![
            Message {
                role: Role::Assistant,
                content: MessageContent::ToolCall(crate::types::ToolCall {
                    id: "write".into(),
                    name: "Write".into(),
                    input: serde_json::json!({"file_path": "written.rs"}),
                }),
            },
            Message {
                role: Role::Assistant,
                content: MessageContent::ToolCall(crate::types::ToolCall {
                    id: "blank".into(),
                    name: "Read".into(),
                    input: serde_json::json!({"file_path": "  "}),
                }),
            },
        ];
        let split = SummarySplit {
            summarize_from: 0,
            summarize_to: 2,
        };
        assert_eq!(
            extract_recent_file_paths(&messages, &split, 5),
            Vec::<String>::new()
        );
    }

    #[test]
    fn reactive_compact_omits_the_boundary_when_nothing_is_skipped() {
        let messages = vec![
            make_user_text("anchor"),
            make_assistant_text("reply"),
            make_user_text("next"),
            make_assistant_text("reply"),
        ];
        // keep 2 of 2 turns: user_indices.len() == keep + 1 is a no-op.
        let result = reactive_compact(&messages, 2);
        assert!(!result.boundary_inserted);
        assert_eq!(result.messages.len(), messages.len());
    }

    #[test]
    fn reactive_compact_keeps_exactly_keep_plus_one_turns() {
        let messages = vec![
            make_user_text("anchor"),
            make_assistant_text("a"),
            make_user_text("second"),
            make_assistant_text("b"),
            make_user_text("third"),
            make_assistant_text("c"),
        ];
        // Three user messages with keep_recent_turns = 2: len == keep + 1, so
        // this is still the no-op branch.
        let result = reactive_compact(&messages, 2);
        assert_eq!(result.messages.len(), messages.len());
        assert!(!result.boundary_inserted);
    }

    #[test]
    fn reactive_compact_boundary_needs_a_real_gap() {
        // A leading assistant message makes the anchor index 1; the first
        // kept turn starts at index 2, which is *adjacent* to the anchor.
        let messages = vec![
            make_assistant_text("prelude"),
            make_user_text("anchor"),
            make_assistant_text("tail"),
            make_user_text("last"),
        ];
        let result = reactive_compact(&messages, 1);
        assert_eq!(
            content_json(&result.messages[0]),
            content_json(&messages[0])
        );
        assert!(
            !result.boundary_inserted,
            "an adjacent tail must not gain a boundary: {:?}",
            result.messages.len()
        );
        assert_eq!(result.messages.len(), messages.len());
    }

    #[test]
    fn snip_compact_keeps_the_boundary_only_when_messages_are_dropped() {
        let messages = vec![
            make_user_text("anchor"),
            make_assistant_text("middle"),
            make_assistant_text("tail"),
        ];
        let no_drop = snip_compact(&messages, 1_000);
        assert!(!no_drop.boundary_inserted);
        let dropped = snip_compact(&messages, 1);
        assert!(dropped.boundary_inserted);
        assert!(matches!(dropped.messages[1].role, Role::System));
    }

    #[test]
    fn auto_compact_ignores_assistant_messages_that_are_not_text() {
        let messages = vec![
            make_user_text("start"),
            Message {
                role: Role::Assistant,
                content: MessageContent::ToolCall(crate::types::ToolCall {
                    id: "tc".into(),
                    name: "Read".into(),
                    input: serde_json::json!({}),
                }),
            },
            make_user_text("end"),
        ];
        let result = auto_compact(&messages, 1);
        assert_eq!(result.messages.len(), messages.len());
    }

    #[test]
    fn auto_compact_triggers_at_threshold() {
        assert!(!should_auto_compact(
            99,
            100,
            &crate::budget::TokenBudget::with_defaults()
        ));
        assert!(!should_auto_compact(
            100,
            100,
            &crate::budget::TokenBudget::with_defaults()
        ));
        assert!(should_auto_compact(
            101,
            100,
            &crate::budget::TokenBudget::with_defaults()
        ));
        let threshold: usize = 100;
        for tokens in [0, 99, 100, 101, 1_000] {
            assert_eq!(
                should_auto_compact(
                    tokens,
                    threshold,
                    &crate::budget::TokenBudget::with_defaults()
                ),
                tokens > threshold
            );
        }
    }

    #[test]
    fn thinking_tokens_include_both_text_and_signature() {
        use crate::PromptCompiler;
        let block = crate::types::ThinkingBlock {
            thinking: "r".repeat(400),
            signature: "signature-token".into(),
        };
        let message = Message {
            role: Role::Assistant,
            content: MessageContent::Thinking(block.clone()),
        };
        assert_eq!(
            message_token_estimate(&message),
            PromptCompiler::estimate_tokens(&block.thinking)
                + PromptCompiler::estimate_tokens(&block.signature)
        );
        // The signature is not free: a message with only a signature still
        // estimates above zero.
        let signature_only = Message {
            role: Role::Assistant,
            content: MessageContent::Thinking(crate::types::ThinkingBlock {
                thinking: String::new(),
                signature: "s".repeat(400),
            }),
        };
        assert!(message_token_estimate(&signature_only) > 0);
        assert!(
            message_token_estimate(&message) > message_token_estimate(&signature_only),
            "the thinking text must add to the estimate"
        );
    }

    #[test]
    fn micro_compact_truncates_every_result_before_keep_recent() {
        let mut messages = Vec::new();
        for index in 0..4 {
            messages.extend(make_tool_exchange(
                &format!("tc_{index}"),
                "read",
                &"x".repeat(40_000),
            ));
        }
        let result = micro_compact(
            &messages,
            MicroCompactParams {
                keep_recent: 1,
                ..Default::default()
            },
        );
        let truncated = result
            .messages
            .iter()
            .filter_map(|message| match &message.content {
                MessageContent::ToolResult(tool) => Some(tool.output.contains("tokens elided")),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(truncated, vec![true, true, true, false], "{truncated:?}");
    }

    #[test]
    fn auto_compact_does_not_trigger_below_threshold() {
        let messages = vec![make_user_text("hello"), make_assistant_text("world")];

        let result = auto_compact(&messages, 10000);
        // Under threshold, should effectively be a no-op or micro
        assert!(matches!(
            result.strategy,
            CompactStrategy::Micro | CompactStrategy::Auto
        ));
    }

    #[test]
    fn reactive_compact_preserves_first_user() {
        let mut messages = Vec::new();
        messages.push(make_user_text("initial query"));
        for i in 0..10 {
            messages.push(make_assistant_text(&format!("response {i}")));
            messages.push(make_user_text(&format!("follow-up {i}")));
        }

        let result = reactive_compact(&messages, 2);

        // First message should be the initial user query
        assert!(!result.messages.is_empty());
        let first = &result.messages[0];
        assert!(matches!(first.role, Role::User));
        if let MessageContent::Text(s) = &first.content {
            assert_eq!(s, "initial query");
        }
    }

    #[test]
    fn snip_compact_reduces_to_fit_target() {
        let mut messages = Vec::new();
        messages.push(make_user_text("start"));
        for i in 0..20 {
            messages.push(make_assistant_text(
                &format!("long response {i}").repeat(50),
            ));
        }
        messages.push(make_user_text("final"));

        let result = snip_compact(&messages, 500);

        // Result should fit within target
        let tokens = total_token_estimate(&result.messages);
        // Allow some overhead for boundary marker
        assert!(tokens <= 500 + 100);
    }

    /// A handoff summary is the only record of the history before it, so a
    /// snip that elides the span it sits in has to carry it across.
    #[test]
    fn snip_compact_keeps_a_context_summary_inside_the_elided_span() {
        let mut messages = vec![make_user_text("the original task")];
        messages.push(make_user_text(
            "<context_summary>\nfiles touched: src/lib.rs\n</context_summary>",
        ));
        for i in 0..20 {
            messages.push(make_assistant_text(
                &format!("long response {i}").repeat(50),
            ));
        }
        messages.push(make_user_text("final"));

        let result = snip_compact(&messages, 500);

        let kept: Vec<String> = result
            .messages
            .iter()
            .filter_map(|m| match &m.content {
                MessageContent::Text(text) => Some(text.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(kept.first().map(String::as_str), Some("the original task"));
        assert!(
            kept.iter().any(|text| text.contains("<context_summary>")),
            "the snip dropped the handoff summary: {kept:?}"
        );
        assert_eq!(kept.last().map(String::as_str), Some("final"));
    }

    /// The summary is kept even when it is the only message before the snip
    /// point, which is the shape an escalated pass produces.
    #[test]
    fn reactive_compact_keeps_a_context_summary_inside_the_elided_span() {
        let mut messages = vec![make_user_text("the original task")];
        messages.push(make_user_text(
            "<context_summary>\nfirst half of the work\n</context_summary>",
        ));
        messages.push(make_user_text("turn two"));
        messages.push(make_assistant_text("answer two"));
        messages.push(make_user_text("turn three"));
        messages.push(make_assistant_text("answer three"));
        messages.push(make_user_text("turn four"));
        messages.push(make_assistant_text("answer four"));
        messages.push(make_user_text("turn five"));

        let result = reactive_compact(&messages, 2);

        let text = result.messages.iter().any(
            |m| matches!(&m.content, MessageContent::Text(t) if t.contains("<context_summary>")),
        );
        assert!(text, "reactive compact dropped the handoff summary");
    }

    #[test]
    fn snip_compact_preserves_first_user() {
        let messages = vec![
            make_user_text("must preserve this"),
            make_assistant_text(&"x".repeat(500)),
            make_user_text("also this"),
        ];

        let result = snip_compact(&messages, 50);

        assert!(!result.messages.is_empty());
        let first = &result.messages[0];
        assert!(matches!(first.role, Role::User));
        if let MessageContent::Text(s) = &first.content {
            assert_eq!(s, "must preserve this");
        }
    }

    #[test]
    fn auto_compact_below_threshold_is_the_micro_result() {
        let messages = vec![make_user_text("hello"), make_assistant_text("world")];
        let micro = micro_compact(&messages, MicroCompactParams::default());
        let result = auto_compact(&messages, 10000);
        // The requested rung is `Auto` even when the pass stops after its
        // micro step: reporting `Micro` made the ladder believe the lightest
        // rung had already run and select `Auto` again, so `Snip` was never
        // reachable and the same ineffective arithmetic was repeated until
        // the breaker opened.
        assert_eq!(result.strategy, CompactStrategy::Auto);
        assert_eq!(result.effective, CompactStrategy::Micro);
        assert_eq!(result.messages.len(), micro.messages.len());
        assert_eq!(result.tokens_removed, micro.tokens_removed);
    }

    /// Snip cannot drop the first user message, so a tail it leaves behind
    /// because the head alone is over target survives; the last resort's
    /// truncation reaches into that tail and makes the pass count.
    #[test]
    fn the_last_resort_shrinks_a_tail_that_snip_preserves() {
        let messages = vec![
            make_user_text(&"h".repeat(100_000)),
            make_assistant_text("ok"),
            Message::tool(ToolResult::text("call-1", "t".repeat(200_000))),
        ];
        let target = 70_000;

        let snip = snip_compact(&messages, target);
        assert_eq!(
            snip.tokens_removed, 0,
            "fixture: Snip should be unable to reach this target"
        );

        let result = last_resort_compact(&messages, target);
        assert_eq!(result.strategy, CompactStrategy::LastResort);
        assert_eq!(result.effective, CompactStrategy::LastResort);
        assert!(result.tokens_removed > 0, "the last resort shrank nothing");
        assert!(
            total_token_estimate(&result.messages) <= target,
            "the last resort stopped above its target"
        );
        // The head is still the original intent verbatim, and the tool result
        // keeps its identity so provider-side pairing survives.
        assert_eq!(
            content_json(&result.messages[0]),
            content_json(&messages[0])
        );
        let MessageContent::ToolResult(tr) = &result.messages[2].content else {
            panic!("the tool result changed shape");
        };
        assert_eq!(tr.tool_call_id, "call-1");
        assert!(tr.output.len() < 200_000);
    }

    /// A reasoning model's thinking blocks can dwarf every tool result: one
    /// recorded run filled 93% of its context with its own reasoning, the
    /// largest single turn reaching 26k tokens. The last resort shrank only
    /// tool results, so nothing could bring that context below the blocked
    /// line and a productive run died with "still full after compaction".
    /// The pass now shrinks thinking blocks in the preserved tail too — old
    /// reasoning has no future; only the block pairing with the very next
    /// tool call matters, and it is the last one this loop would reach.
    #[test]
    fn the_last_resort_shrinks_a_thinking_block_that_dwarfs_every_tool_result() {
        // The shape a reasoning model produces: a long task prompt, then a
        // turn whose thinking alone is enormous (one recorded run had a
        // 26k-token thinking block, and 93% of the context was the model's
        // own reasoning). Every tool result is tiny. Snip keeps the first
        // user message and the tail whole, so what is over the line is the
        // thinking — and a pass that only shrinks tool results stops without
        // shrinking anything, leaving the run to die at the blocked line.
        let messages = vec![
            make_user_text(&"h".repeat(1_200_000)),
            Message {
                role: Role::Assistant,
                content: MessageContent::Thinking(crate::types::ThinkingBlock {
                    thinking: "r".repeat(800_000),
                    signature: "sig-2".into(),
                }),
            },
            Message::tool(ToolResult::text("call-2", "t".repeat(2_000))),
        ];
        let target = 400_000;

        let snip = snip_compact(&messages, target);
        assert!(
            total_token_estimate(&snip.messages) > target,
            "fixture: Snip alone should stay above the target"
        );

        let result = last_resort_compact(&messages, target);
        assert_eq!(result.strategy, CompactStrategy::LastResort);
        assert!(
            total_token_estimate(&result.messages) <= target,
            "the last resort stopped above its target: {} tokens",
            total_token_estimate(&result.messages)
        );
        // The surviving thinking block is truncated, not removed: head and
        // tail stay, the middle is elided, and the signature round-trips so
        // the provider still accepts the block.
        let shrunk = result
            .messages
            .iter()
            .filter_map(|m| match &m.content {
                MessageContent::Thinking(t) => Some(t),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(shrunk.len(), 1, "the thinking block vanished");
        assert!(
            shrunk[0].thinking.contains("[... ~"),
            "the middle was not elided"
        );
        assert_eq!(
            shrunk[0].signature, "sig-2",
            "the signature must round-trip"
        );
    }

    /// The summary input keeps the interval's head and its newest message,
    /// dropping the largest middles first under a tight budget. Dropping
    /// strictly oldest deleted the task-state that opens the interval.
    #[test]
    fn a_large_middle_is_summarized_without_dropping_the_head() {
        let mut messages = vec![
            make_user_text("HEAD"),
            make_user_text("HEAD2"),
            make_assistant_text(&format!("middle-1 {}", "x".repeat(1_000))),
            make_assistant_text(&format!("middle-2 {}", "x".repeat(1_000))),
            make_assistant_text(&format!("middle-3 {}", "x".repeat(1_000))),
            make_assistant_text(&format!("middle-4 {}", "x".repeat(1_000))),
            make_assistant_text(&format!("middle-5 {}", "x".repeat(1_000))),
            make_assistant_text("TAIL"),
        ];
        let split = SummarySplit {
            summarize_from: 0,
            summarize_to: messages.len(),
        };

        let input = build_summary_input(&messages, &split, 100);

        assert_eq!(input.len(), 3, "only the ends should survive: {input:?}");
        assert!(input[0].contains("HEAD"));
        assert!(input[1].contains("HEAD2"));
        assert!(input[2].contains("TAIL"));
        assert!(
            !input.iter().any(|part| part.contains("middle-")),
            "a middle render survived: {input:?}"
        );

        // The budget bounds the renders, not the message count.
        messages[7] = make_assistant_text(&"y".repeat(10_000));
        let oversized = build_summary_input(&messages, &split, 100);
        assert!(
            oversized.iter().any(|part| part.contains("yyy")),
            "the newest render must never be dropped: {oversized:?}"
        );
    }

    /// Removing half the older assistant text unconditionally is how a pass
    /// took an 88 000-token context to 45 000 against a 70 000 target. The
    /// pass stops as soon as the target is met, and half stays only as a cap
    /// for a target it cannot reach.
    #[test]
    fn auto_compact_stops_removing_assistant_text_once_under_the_target() {
        let messages = vec![
            make_user_text("start"),
            make_assistant_text(&"a".repeat(400)),
            make_assistant_text(&"b".repeat(400)),
            make_assistant_text(&"c".repeat(400)),
            make_assistant_text(&"d".repeat(400)),
            make_user_text("end"),
        ];
        // ~400 tokens of assistant text; removing the oldest message leaves
        // ~300, which meets this target.
        let result = auto_compact(&messages, 350);
        let assistants = result
            .messages
            .iter()
            .filter(|m| matches!(m.role, Role::Assistant))
            .count();
        assert_eq!(
            assistants, 3,
            "the oldest message was enough; the pass removed more than it had to"
        );
        assert!(
            total_token_estimate(&result.messages) <= 350,
            "the pass stopped above its target: {}",
            total_token_estimate(&result.messages)
        );
    }

    #[test]
    fn auto_compact_removes_half_of_the_older_assistant_text() {
        let messages = vec![
            make_user_text("start"),
            make_assistant_text(&"a".repeat(400)),
            make_assistant_text(&"b".repeat(400)),
            make_assistant_text(&"c".repeat(400)),
            make_assistant_text(&"d".repeat(400)),
            make_user_text("end"),
        ];
        let result = auto_compact(&messages, 1);
        assert_eq!(result.strategy, CompactStrategy::Auto);
        // Four assistant text messages: half (two) are removed.
        let assistants = result
            .messages
            .iter()
            .filter(|m| matches!(m.role, Role::Assistant))
            .count();
        assert_eq!(assistants, 2);
        assert!(result.tokens_removed > 0);
    }

    #[test]
    fn auto_compact_with_one_assistant_text_removes_nothing_else() {
        let messages = vec![
            make_user_text("start"),
            make_assistant_text(&"a".repeat(400)),
            make_user_text("end"),
        ];
        let result = auto_compact(&messages, 1);
        assert_eq!(
            result
                .messages
                .iter()
                .filter(|m| matches!(m.role, Role::Assistant))
                .count(),
            1
        );
    }

    #[test]
    fn reactive_compact_removes_the_middle_and_inserts_a_boundary() {
        let mut messages = vec![make_user_text("initial query")];
        for i in 0..10 {
            messages.push(make_assistant_text(&format!("response {i}").repeat(20)));
            messages.push(make_user_text(&format!("follow-up {i}")));
        }
        let result = reactive_compact(&messages, 2);
        assert!(result.boundary_inserted);
        assert_eq!(result.boundary_index, Some(1));
        assert!(
            result
                .messages
                .iter()
                .any(|m| matches!(m.role, Role::System)
                    && matches!(&m.content, MessageContent::Text(t)
                    if t.contains("<codape_compact_boundary>")))
        );
        // The first user message and the last two turns survive.
        assert_eq!(
            content_json(&result.messages[0]),
            content_json(&messages[0])
        );
        assert_eq!(
            content_json(result.messages.last().unwrap()),
            content_json(messages.last().unwrap())
        );
        assert!(result.tokens_removed > 0);
    }

    #[test]
    fn reactive_compact_with_few_turns_is_a_no_op() {
        let messages = vec![
            make_user_text("one"),
            make_assistant_text("reply"),
            make_user_text("two"),
            make_assistant_text("reply"),
        ];
        let result = reactive_compact(&messages, 3);
        assert_eq!(result.messages.len(), messages.len());
        assert!(
            result
                .messages
                .iter()
                .zip(&messages)
                .all(|(left, right)| left.role == right.role
                    && content_json(left) == content_json(right))
        );
        assert_eq!(result.tokens_removed, 0);
        assert!(!result.boundary_inserted);
    }

    #[test]
    fn reactive_compact_always_preserves_the_first_user_message() {
        let messages = vec![
            make_assistant_text("prelude"),
            make_user_text("anchor"),
            make_assistant_text(&"x".repeat(1000)),
            make_user_text("later"),
            make_assistant_text(&"y".repeat(1000)),
            make_user_text("latest"),
        ];
        let result = reactive_compact(&messages, 1);
        assert_eq!(
            content_json(&result.messages[0]),
            content_json(&messages[1])
        );
        assert_eq!(
            result.messages[1].role,
            Role::System,
            "a boundary must separate the anchor from the tail"
        );
    }

    #[test]
    fn snip_compact_stops_after_accumulating_the_target() {
        let messages = vec![
            make_user_text("anchor"),
            make_assistant_text(&"a".repeat(100)),
            make_assistant_text(&"b".repeat(100)),
            make_assistant_text(&"c".repeat(100)),
        ];
        let result = snip_compact(&messages, 30);
        assert!(result.boundary_inserted);
        // The tail is the smallest suffix that reaches the target.
        assert_eq!(
            content_json(&result.messages[0]),
            content_json(&messages[0])
        );
        assert_eq!(
            content_json(result.messages.last().unwrap()),
            content_json(messages.last().unwrap())
        );
        assert!(result.messages.len() < messages.len());
    }

    #[test]
    fn snip_compact_at_the_target_is_a_no_op() {
        let messages = vec![
            make_user_text("anchor"),
            make_assistant_text(&"a".repeat(100)),
        ];
        let tokens = total_token_estimate(&messages);
        let result = snip_compact(&messages, tokens);
        assert_eq!(result.messages.len(), messages.len());
        assert!(
            result
                .messages
                .iter()
                .zip(&messages)
                .all(|(left, right)| left.role == right.role
                    && content_json(left) == content_json(right))
        );
        assert!(!result.boundary_inserted);
    }

    #[test]
    fn boundary_insertion_is_clamped_to_the_list() {
        let mut messages = vec![make_user_text("a")];
        insert_compact_boundary(&mut messages, 0);
        assert!(matches!(messages[0].role, Role::System));
        assert_eq!(messages.len(), 2);
        insert_compact_boundary(&mut messages, usize::MAX);
        assert!(matches!(messages.last().unwrap().role, Role::System));
        assert_eq!(messages.len(), 3);
    }

    #[test]
    fn insert_compact_boundary_messages_adds_a_boundary() {
        let mut messages = Vec::new();
        insert_compact_boundary_messages(&mut messages);
        assert_eq!(messages.len(), 1);
        assert!(matches!(messages[0].role, Role::System));
    }

    #[test]
    fn compact_boundary_message_has_correct_format() {
        let msg = compact_boundary_message();
        assert!(matches!(msg.role, Role::System));
        if let MessageContent::Text(s) = &msg.content {
            assert!(s.contains("<codape_compact_boundary>"));
            assert!(s.contains("truncated"));
            assert!(s.contains("</codape_compact_boundary>"));
        } else {
            panic!("expected text content");
        }
    }

    #[test]
    fn select_strategy_max_tokens_is_reactive() {
        // A stop reason alone wins regardless of how full the window is.
        let strategy = select_compact_strategy(
            "max_tokens",
            50000,
            &ModelId::sonnet(),
            &CompactConfig::default(),
        );
        assert!(matches!(strategy, CompactStrategy::Reactive));
    }

    #[test]
    fn sonnet_lines_come_from_the_window_arithmetic() {
        let thresholds = CompactThresholds::resolve(&ModelId::sonnet(), &CompactConfig::default());

        // Sonnet 5.5 documents a 1M window: 1_000_000 − min(20_000, 20_000)
        // − 13_000. The reserve is capped rather than proportional, so it is
        // the same 20K it was on a 200K window.
        assert_eq!(thresholds.auto, 967_000);
        assert_eq!(thresholds.warn, 947_000);
        assert_eq!(thresholds.blocked, 997_000);
    }

    #[test]
    fn a_200k_model_still_compacts_at_the_200k_arithmetic() {
        // The older family floor is unchanged; only the 1M models moved.
        let model = ModelId("claude-sonnet-4-5".into());
        let thresholds = CompactThresholds::resolve(&model, &CompactConfig::default());
        assert_eq!(thresholds.auto, 167_000);
        assert_eq!(thresholds.warn, 147_000);
        assert_eq!(thresholds.blocked, 197_000);
    }

    #[test]
    fn select_strategy_over_the_compaction_line_is_auto() {
        let strategy = select_compact_strategy(
            "end_turn",
            970_000,
            &ModelId::sonnet(),
            &CompactConfig::default(),
        );
        assert!(matches!(strategy, CompactStrategy::Auto));
    }

    #[test]
    fn select_strategy_below_the_lines_is_the_lightest_pass() {
        // Compacting at half the window is what this used to do; a session
        // well under the compaction line still has room and must not be
        // truncated.
        for tokens in [50_000, 110_000, 946_999] {
            let strategy = select_compact_strategy(
                "end_turn",
                tokens,
                &ModelId::sonnet(),
                &CompactConfig::default(),
            );
            assert!(
                matches!(strategy, CompactStrategy::Micro),
                "{tokens} tokens gave {strategy:?}"
            );
        }
    }

    #[test]
    fn select_strategy_above_the_blocked_line_keeps_only_what_fits() {
        let strategy = select_compact_strategy(
            "end_turn",
            998_000,
            &ModelId::sonnet(),
            &CompactConfig::default(),
        );
        assert!(matches!(strategy, CompactStrategy::Snip));
    }

    #[test]
    fn history_snip_prefers_snip_over_the_compaction_line() {
        let model = ModelId::sonnet();
        // 970_000 is over the 967_000 compaction line but under the 997_000
        // blocked line: the level where the flag changes the outcome.
        let off = select_compact_strategy("end_turn", 970_000, &model, &CompactConfig::default());
        assert!(
            matches!(off, CompactStrategy::Auto),
            "with history_snip off the strategy must be unchanged: {off:?}"
        );

        let on = select_compact_strategy(
            "end_turn",
            970_000,
            &model,
            &CompactConfig {
                prefer_snip: true,
                ..CompactConfig::default()
            },
        );
        assert!(
            matches!(on, CompactStrategy::Snip),
            "with history_snip on compaction must snip earlier: {on:?}"
        );

        // The flag does not disturb the lines below or above the compaction
        // line: still the lightest pass, and still snip once spent.
        let below = CompactConfig {
            prefer_snip: true,
            ..CompactConfig::default()
        };
        assert!(matches!(
            select_compact_strategy("end_turn", 50_000, &model, &below),
            CompactStrategy::Micro
        ));
        assert!(matches!(
            select_compact_strategy("end_turn", 998_000, &model, &below),
            CompactStrategy::Snip
        ));
    }

    /// An unrecognised model must not be assumed to have the largest window we
    /// know about. At a conservative 32K window the reserves would consume the
    /// whole window, so the floor applies and the line lands at half of it.
    #[test]
    fn unknown_model_compacts_against_a_conservative_window() {
        let model = ModelId("custom-model".into());
        assert_eq!(model.context_window(), crate::types::UNKNOWN_CONTEXT_WINDOW);

        let thresholds = CompactThresholds::resolve(&model, &CompactConfig::default());
        assert_eq!(thresholds.auto, 16_000);
        assert_eq!(thresholds.warn, 8_000);
        assert_eq!(thresholds.blocked, 29_000);
        // A guessed window is a hint, not a limit: it may compact early but
        // must never reach the level that refuses to send a request.
        assert_eq!(thresholds.window_source, ContextWindowSource::Unknown);
        assert!(!thresholds.enforces_blocked());
        assert_eq!(
            thresholds.level(110_000),
            ContextLevel::Compact,
            "a guessed window must never report Blocked"
        );

        // Past the guessed window the pass is still the ordinary one; the
        // truncating strategy belongs to a provider-stated window.
        let strategy =
            select_compact_strategy("end_turn", 110_000, &model, &CompactConfig::default());
        assert!(matches!(strategy, CompactStrategy::Auto));
        let known = CompactThresholds::resolve_for_window(&CompactConfig::default(), 32_000);
        assert_eq!(known.level(110_000), ContextLevel::Blocked);

        // Just over the compaction line for that window.
        let strategy =
            select_compact_strategy("end_turn", 17_000, &model, &CompactConfig::default());
        assert!(matches!(strategy, CompactStrategy::Auto));

        // Under every line: the lightest pass, not a truncation.
        let strategy =
            select_compact_strategy("end_turn", 5_000, &model, &CompactConfig::default());
        assert!(matches!(strategy, CompactStrategy::Micro));
    }

    #[test]
    fn a_configured_output_reserve_moves_the_line() {
        let config = CompactConfig {
            output_reserve_tokens: 4_000,
            ..CompactConfig::default()
        };
        let thresholds = CompactThresholds::resolve(&ModelId::sonnet(), &config);
        assert_eq!(thresholds.auto, 1_000_000 - 4_000 - 13_000);
    }

    #[test]
    fn the_output_reserve_is_capped() {
        let config = CompactConfig {
            output_reserve_tokens: 100_000,
            ..CompactConfig::default()
        };
        let thresholds = CompactThresholds::resolve(&ModelId::sonnet(), &config);
        assert_eq!(
            thresholds.auto,
            1_000_000 - CompactConfig::MAX_OUTPUT_RESERVE_TOKENS - 13_000
        );
    }

    /// The reserve is `min(maxOutputTokens, 20 000)` on Claude. A model that
    /// can only emit 8 192 tokens should not hold 20 000 back — doing so
    /// compacts the conversation 12 000 tokens earlier than it has to, which is
    /// context thrown away for a reply that could never have used it.
    #[test]
    fn the_model_output_cap_sizes_the_reserve() {
        let config = CompactConfig::default();

        // Haiku 4.5: a 200k window and a 64k output cap. The cap is above the
        // 20k constant, so the line is unchanged.
        let haiku =
            CompactThresholds::resolve(&ModelId("claude-haiku-4-5-20251001".into()), &config);
        assert_eq!(
            haiku.auto,
            200_000 - CompactConfig::MAX_OUTPUT_RESERVE_TOKENS - 13_000
        );

        // The 3.5 generation: an 8 192 output cap, below the constant.
        let old =
            CompactThresholds::resolve(&ModelId("claude-3-5-sonnet-20241022".into()), &config);
        assert_eq!(
            old.auto,
            200_000 - 8_192 - 13_000,
            "the reserve follows the model's cap"
        );
        assert!(
            old.auto > haiku.auto,
            "a smaller cap must leave more room for the conversation"
        );

        // An unknown model resolves to the 32k guessed window, where the
        // reserves would eat the whole thing. It floors at half the window
        // instead — and because the model has no table entry there is no cap
        // to size the reserve from either way.
        let unknown = CompactThresholds::resolve(&ModelId("gateway-alias".into()), &config);
        assert_eq!(unknown.auto, 32_000 / 2, "an unknown window floors at half");
    }

    #[test]
    fn the_warning_line_keeps_a_band_on_a_small_window() {
        // 20K below a 16K line would leave nothing on either side of it.
        let thresholds =
            CompactThresholds::resolve(&ModelId("custom-model".into()), &CompactConfig::default());
        assert_eq!(thresholds.warn, thresholds.auto / 2);
    }

    /// A gateway alias is unknown by default (32K), so it compacts early. A
    /// per-model override must move every line and change the strategy chosen
    /// for the same token count.
    #[test]
    fn a_context_window_override_moves_the_compaction_lines() {
        let model = ModelId("gateway-alias".into());
        let config = CompactConfig::default();

        let defaults = CompactThresholds::resolve_for_window(
            &config,
            ModelId::table_context_window_for(&model.0),
        );
        assert_eq!(defaults.auto, 16_000);
        assert_eq!(defaults.warn, 8_000);
        assert_eq!(defaults.blocked, 29_000);

        let resolver = ContextWindowResolver::new(
            crate::types::ContextWindowOverrides::from_env_vars([(
                "CODAPE_CONTEXT_WINDOW_GATEWAY_ALIAS",
                "64000",
            )]),
            crate::types::ContextWindowOverrides::default(),
            crate::types::ContextWindowOverrides::default(),
            crate::types::ContextWindowOverrides::default(),
        );
        let overridden = CompactThresholds::resolve_with(&model, &config, &resolver);
        assert_eq!(overridden.auto, config.resolve_auto_threshold(64_000));
        assert_eq!(overridden.warn, config.resolve_warning_threshold(64_000));
        assert_eq!(overridden.blocked, config.resolve_blocked_threshold(64_000));
        assert!(overridden.auto > defaults.auto);

        // 20K tokens: past the 16K line before, still below the 31K line with
        // the override.
        let default_strategy = select_compact_strategy("end_turn", 20_000, &model, &config);
        assert!(matches!(default_strategy, CompactStrategy::Auto));
        let overridden_strategy =
            select_compact_strategy_with("end_turn", 20_000, &model, &config, &resolver);
        assert!(matches!(overridden_strategy, CompactStrategy::Micro));
    }

    #[test]
    fn unknown_window_never_blocks() {
        // The 32K guess is 29K "blocked". Enforcing that would refuse to send
        // a request the provider may well accept — a working session turned
        // into a failed one on the strength of a guess.
        let guessed = CompactThresholds::resolve_for_window(&CompactConfig::default(), 32_000);
        assert_eq!(guessed.window_source, ContextWindowSource::Table);
        assert_eq!(guessed.level(50_000), ContextLevel::Blocked);

        let unknown = CompactThresholds::resolve(
            &ModelId("nobody-has-heard-of-this".into()),
            &CompactConfig::default(),
        );
        assert_eq!(unknown.window_source, ContextWindowSource::Unknown);
        assert!(!unknown.enforces_blocked());
        assert_eq!(unknown.level(50_000), ContextLevel::Compact);
        assert_eq!(unknown.level(usize::MAX), ContextLevel::Compact);
    }

    #[test]
    fn window_source_is_reported() {
        let config = CompactConfig::default();
        let model = ModelId("gateway-alias".into());

        let unknown = CompactThresholds::resolve(&model, &config);
        assert_eq!(unknown.window_source, ContextWindowSource::Unknown);

        let from_table = CompactThresholds::resolve(&ModelId::sonnet(), &config);
        assert_eq!(from_table.window_source, ContextWindowSource::Table);

        let resolver = ContextWindowResolver::new(
            crate::types::ContextWindowOverrides::default(),
            crate::types::ContextWindowOverrides::default(),
            crate::types::ContextWindowOverrides::default(),
            crate::types::ContextWindowOverrides::from_env_vars([(
                "CODAPE_CONTEXT_WINDOW_GATEWAY_ALIAS",
                "64000",
            )]),
        );
        let from_experiment = CompactThresholds::resolve_with(&model, &config, &resolver);
        assert_eq!(
            from_experiment.window_source,
            ContextWindowSource::Experiment
        );
        assert_eq!(from_experiment.window_source.name(), "experiment");
    }

    // ═════════════════════════════════════════════════════════════════════
    //  LLM Summary Compaction
    // ═════════════════════════════════════════════════════════════════════

    fn make_conversation(turns: usize) -> Vec<Message> {
        let mut messages = vec![make_user_text("build the parser module")];
        for i in 0..turns {
            messages.push(make_assistant_text(&format!("working on step {i}")));
            messages.push(make_tool_result(&format!("output {i}").repeat(50)));
            messages.push(make_user_text(&format!("turn {i} feedback")));
        }
        messages
    }

    #[test]
    fn summary_split_preserves_first_user_message_and_tail() {
        let messages = make_conversation(6);
        let split = summary_split(&messages, 3, 8);
        // Head preserved: the first user message.
        assert_eq!(split.summarize_from, 1);
        // Layout: [0]=head user; turn i occupies assistant/tool/user at
        // 3i+1..3i+3, so turn users sit at 3,6,9,12,15,18. The last 3
        // complete turns (turns 3-5) begin at turn 3's assistant, index 10.
        assert_eq!(split.summarize_to, 10);
        // And the summarized interval covers turns 0-2.
        assert_eq!(split.summarize_from.min(split.summarize_to), 1);
    }

    #[test]
    fn summary_split_empty_range_when_few_turns() {
        let messages = make_conversation(2);
        let split = summary_split(&messages, 3, 8);
        // Nothing to summarize: tail covers everything after the head.
        assert!(split.summarize_from >= split.summarize_to);
    }

    #[test]
    fn summary_split_without_a_user_message_starts_at_zero() {
        let messages = vec![make_assistant_text("only a reply")];
        let split = summary_split(&messages, 3, 8);
        assert_eq!(split.summarize_from, 0);
        assert_eq!(split.summarize_to, 0);
    }

    /// An agentic session has one user message and then a long run of tool
    /// exchanges. Turn-counted alone, its tail covers everything after the
    /// anchor and the summarize range is empty — the summary path never runs
    /// and the rule fallback nibbles at the context forever.
    #[test]
    fn summary_split_works_with_a_single_user_message() {
        let mut messages = vec![make_user_text("the one request for the whole run")];
        for i in 0..12 {
            messages.extend(make_tool_exchange(&format!("call {i}"), "read", "output"));
        }
        let split = summary_split(&messages, 3, 8);

        assert_eq!(split.summarize_from, 1, "the request stays the anchor");
        assert_eq!(
            split.summarize_to,
            messages.len() - 8,
            "eight messages are held back for the working set"
        );
        assert!(
            split.summarize_from < split.summarize_to,
            "there is a middle to summarize: {split:?}"
        );
    }

    /// A tail may start at a tool result — it is a user-role message — but it
    /// must never start *between* an assistant's tool call and that result, or
    /// the kept tail contains a result whose call was summarized away.
    #[test]
    fn summary_split_does_not_orphan_a_tool_result() {
        // The 8th message from the end lands on tool result 2; the nearest
        // user message at or after it is turn 3's prompt at index 8.
        let mut messages = vec![make_user_text("start")];
        for i in 0..6 {
            messages.push(make_user_text(&format!("turn {i}")));
            messages.extend(make_tool_exchange(&format!("call {i}"), "read", "result"));
        }
        let split = summary_split(&messages, 100, 7);

        // Layout: [0]=start; turn i is [1+3i]=user, [2+3i]=call,
        // [3+3i]=result. Message len − 7 = 12 lands on a tool result, so the
        // tail has to move forward to the next user message, turn 4's at 13.
        assert_eq!(split.summarize_to, 13, "{split:?}");
        assert!(
            matches!(messages[split.summarize_to].role, Role::User),
            "the tail starts mid-exchange: {:?}",
            messages[split.summarize_to].content
        );
        // The kept tail begins at a turn boundary, not at a result whose
        // call was summarized away.
        assert!(
            !matches!(messages[split.summarize_to].role, Role::Tool),
            "the kept tail begins with a tool result"
        );
    }

    /// An agentic session keeps the same eight-message floor however wide the
    /// window is, so a summary that only honours the floor lands far below the
    /// landing line. A budget larger than the floor grows the tail backward
    /// instead of leaving the interval to be thrown away wholesale.
    #[test]
    fn a_tail_budget_larger_than_the_floor_keeps_more_history() {
        let mut messages = vec![make_user_text("the one request for the whole run")];
        for i in 0..40 {
            messages.extend(make_tool_exchange(
                &format!("call {i}"),
                "read",
                &format!("output {i} ").repeat(20),
            ));
        }
        let floor = summary_split(&messages, 3, 8);
        let budget = 1_500;
        let split = summary_split_with_tail_budget(&messages, 3, 8, budget);

        assert_eq!(split.summarize_from, 1, "the request stays the anchor");
        assert!(
            split.summarize_to < floor.summarize_to,
            "the tail grows past the eight-message floor: {split:?} vs {floor:?}"
        );
        assert!(
            split.summarize_from < split.summarize_to,
            "there is still a middle to summarize: {split:?}"
        );
        let kept: usize = messages[split.summarize_to..]
            .iter()
            .map(message_token_estimate)
            .sum();
        assert!(
            kept <= budget,
            "the kept tail ({kept}) exceeds its budget ({budget})"
        );
    }

    /// A budget below the floor must not shrink the working set: the floor is
    /// the invariant, the budget only decides how much *more* to keep.
    #[test]
    fn a_tail_budget_below_the_floor_never_drops_the_message_floor() {
        let mut messages = vec![make_user_text("start")];
        for i in 0..12 {
            messages.extend(make_tool_exchange(
                &format!("call {i}"),
                "read",
                &"x".repeat(20_000),
            ));
        }
        let floor = summary_split(&messages, 3, 8);
        let split = summary_split_with_tail_budget(&messages, 3, 8, 100);

        assert_eq!(
            split.summarize_to, floor.summarize_to,
            "the message floor survives a budget smaller than it"
        );
    }

    /// Even a budget that could cover the whole history must leave a third of
    /// the messages in the range: on a token-light history the estimates round
    /// to zero, and a pass that only replaces two tiny messages with one is a
    /// no-op with a boundary marker.
    #[test]
    fn a_tail_budget_never_keeps_more_than_two_thirds_of_the_messages() {
        let mut messages = vec![make_user_text("start")];
        for i in 0..10 {
            messages.extend(make_tool_exchange(&format!("call {i}"), "read", "result"));
        }
        let split = summary_split_with_tail_budget(&messages, 3, 8, 1_000_000);

        assert_eq!(split.summarize_from, 1);
        assert_eq!(
            split.summarize_to,
            messages.len() - messages.len() * 2 / 3,
            "the tail keeps two thirds of the messages: {split:?}"
        );
        assert!(
            split.summarize_to >= 3,
            "the summary path needs at least two messages: {split:?}"
        );
    }

    /// A summary computed at the warning line is still usable at the
    /// compaction line: the tail grows in between, and the digest's end stays
    /// a valid boundary inside the new interval.
    #[test]
    fn a_digest_made_earlier_still_covers_a_grown_tail() {
        let mut messages = vec![make_user_text("the task")];
        for i in 0..10 {
            messages.extend(make_tool_exchange(&format!("call {i}"), "read", "output"));
        }
        let early = summary_split(&messages, 3, 8);
        let digest = SummaryDigest::new(
            early.summarize_from,
            early.summarize_to - early.summarize_from,
            "summary of the early interval",
        );

        // The turn continues: more exchanges arrive before compaction fires.
        for i in 10..16 {
            messages.extend(make_tool_exchange(&format!("call {i}"), "read", "output"));
        }
        let late = summary_split(&messages, 3, 8);
        assert!(late.summarize_to > early.summarize_to, "the tail moved");

        assert!(
            digest.covers(&messages, &late),
            "an earlier digest still summarizes a prefix of the interval: \
             early {early:?}, late {late:?}"
        );
        // What it summarizes is its own interval, so the messages between its
        // end and the new one are kept verbatim rather than elided unseen.
        assert_eq!(digest.split(), early);
    }

    /// A digest that would have to summarize past what it read is not usable.
    #[test]
    fn a_digest_does_not_cover_an_interval_that_shrank() {
        let mut messages = vec![make_user_text("the task")];
        for i in 0..10 {
            messages.extend(make_tool_exchange(&format!("call {i}"), "read", "output"));
        }
        let split = summary_split(&messages, 3, 8);
        let digest = SummaryDigest::new(split.summarize_from, split.summarize_to, "x");

        // A later split holds back a larger tail, whose start is now inside
        // what the digest summarized.
        let smaller = SummarySplit {
            summarize_from: split.summarize_from,
            summarize_to: split.summarize_to - 3,
        };
        assert!(!digest.covers(&messages, &smaller));
    }

    /// A new user message moves the anchor; a digest of the old head is not a
    /// summary of the new one.
    #[test]
    fn a_digest_does_not_cover_a_moved_anchor() {
        let messages = vec![
            make_user_text("first intent"),
            make_assistant_text("reply"),
            make_user_text("second intent"),
            make_assistant_text("reply"),
        ];
        let digest = SummaryDigest::new(0, 2, "x");
        let split = SummarySplit {
            summarize_from: 2,
            summarize_to: 4,
        };
        assert!(!digest.covers(&messages, &split));
    }

    #[test]
    fn the_first_user_index_is_found_after_a_leading_assistant() {
        let messages = vec![
            make_assistant_text("prelude"),
            make_user_text("first user"),
            make_user_text("second user"),
        ];
        assert_eq!(first_user_index(&messages), Some(1));
        assert_eq!(first_user_index(&[make_assistant_text("x")]), None);
    }

    #[test]
    fn summary_rendering_describes_each_message_kind() {
        let tool_call = MessageContent::ToolCall(crate::types::ToolCall {
            id: "tc_1".into(),
            name: "Read".into(),
            input: serde_json::json!({"file_path": "src/lib.rs"}),
        });
        let rendered = render_message_for_summary(&Message {
            role: Role::Assistant,
            content: tool_call,
        });
        assert!(rendered.contains("tool call"), "{rendered}");
        assert!(rendered.contains("Read"), "{rendered}");

        let result = render_message_for_summary(&Message::tool(ToolResult {
            tool_call_id: "tc_1".into(),
            output: "x".repeat(5000),
            is_error: false,
            images: Vec::new(),
        }));
        assert!(result.contains("tool result for tc_1"), "{result}");
        assert!(result.contains("chars elided"), "{result}");

        let thinking = render_message_for_summary(&Message {
            role: Role::Assistant,
            content: MessageContent::Thinking(crate::types::ThinkingBlock {
                thinking: "hidden".into(),
                signature: String::new(),
            }),
        });
        assert!(thinking.is_empty(), "thinking must not be summarized");
    }

    #[test]
    fn build_summary_input_drops_old_messages_from_the_front() {
        let messages = make_conversation(6);
        let split = summary_split(&messages, 3, 8);
        let input = build_summary_input(&messages, &split, 1_000);
        let tiny = build_summary_input(&messages, &split, 10);
        assert!(!input.is_empty());
        assert!(tiny.len() <= input.len());
        assert!(
            tiny.is_empty() || tiny.last() == input.last(),
            "the newest message must be kept"
        );
    }

    #[test]
    fn assemble_summary_result_without_a_head_has_no_boundary() {
        let messages = vec![make_user_text("anchor"), make_assistant_text("reply")];
        let split = SummarySplit {
            summarize_from: 0,
            summarize_to: 0,
        };
        let result = assemble_summary_result(&messages, &split, "summary", 10, 5);
        assert!(
            !result
                .messages
                .iter()
                .any(|m| matches!(m.role, Role::System))
        );
        assert_eq!(result.boundary_index, Some(0));
    }

    #[test]
    fn truncate_middle_keeps_the_head_and_tail() {
        let text = format!("{}MIDDLE{}", "h".repeat(400), "t".repeat(200));
        let truncated = truncate_middle(&text, 120);
        assert!(truncated.starts_with('h'));
        assert!(truncated.ends_with('t'));
        assert!(truncated.contains("chars elided"));
        assert!(truncated.chars().count() < text.chars().count());
    }

    #[test]
    fn truncate_middle_passes_short_text_through() {
        assert_eq!(truncate_middle("short", 100), "short");
        assert_eq!(truncate_middle("", 100), "");
    }

    #[test]
    fn extract_recent_file_paths_stops_at_the_interval() {
        let messages = vec![
            make_user_text("anchor"),
            Message {
                role: Role::Assistant,
                content: MessageContent::ToolCall(crate::types::ToolCall {
                    id: "before".into(),
                    name: "Read".into(),
                    input: serde_json::json!({"file_path": "outside.rs"}),
                }),
            },
            Message {
                role: Role::Assistant,
                content: MessageContent::ToolCall(crate::types::ToolCall {
                    id: "inside".into(),
                    name: "Read".into(),
                    input: serde_json::json!({"file_path": "inside.rs"}),
                }),
            },
        ];
        let split = SummarySplit {
            summarize_from: 2,
            summarize_to: 3,
        };
        assert_eq!(
            extract_recent_file_paths(&messages, &split, 5),
            vec!["inside.rs".to_string()]
        );
        assert!(extract_recent_file_paths(&messages, &split, 0).is_empty());
    }

    #[test]
    fn assemble_summary_result_layout() {
        let messages = make_conversation(6);
        let split = summary_split(&messages, 3, 8);
        let result = assemble_summary_result(&messages, &split, "summary text", 1000, 200);
        assert!(result.boundary_inserted);
        assert_eq!(result.strategy, CompactStrategy::Auto);
        // Layout: head..boundary..summary..tail
        let boundary_idx = result.boundary_index.unwrap();
        assert!(boundary_idx > 0);
        let summary_msg = &result.messages[boundary_idx + 1];
        let MessageContent::Text(text) = &summary_msg.content else {
            panic!("summary must be text");
        };
        assert!(text.contains("<context_summary>"));
        assert!(text.contains("summary text"));
        // Tail preserved: last message matches original last message.
        assert_eq!(
            result.messages.last().unwrap().role,
            messages.last().unwrap().role
        );
    }

    #[test]
    fn build_summary_input_respects_token_budget() {
        let messages = make_conversation(8);
        let split = summary_split(&messages, 3, 8);
        // Force a tiny budget: max_tokens in chars/4 units.
        let input = build_summary_input(&messages, &split, 200);
        let total_chars: usize = input.iter().map(String::len).sum();
        assert!(total_chars <= 200 * 4 + 4, "got {total_chars} chars");
        assert!(!input.is_empty());
    }

    #[test]
    fn truncate_middle_keeps_head_and_tail() {
        let long = "a".repeat(500) + "MIDDLE_MARKER" + &"z".repeat(500);
        let out = truncate_middle(&long, 100);
        assert!(!out.contains("MIDDLE_MARKER"));
        assert!(out.starts_with('a'));
        assert!(out.ends_with('z'));
        assert!(out.contains("chars elided"));
        // Short input passes through.
        assert_eq!(truncate_middle("short", 100), "short");
    }

    #[test]
    fn warning_threshold_below_auto_threshold() {
        let cfg = crate::prompt::CompactConfig::default();
        assert!(cfg.warning_threshold() <= cfg.auto_compact_threshold);
    }

    #[test]
    fn resolve_auto_threshold_uses_window_when_known() {
        let cfg = crate::prompt::CompactConfig::default();
        // 200K window − 20K output reserve − 13K buffer
        assert_eq!(cfg.resolve_auto_threshold(200_000), 167_000);
        // Unknown window falls back to configured value.
        assert_eq!(cfg.resolve_auto_threshold(0), cfg.auto_compact_threshold);
    }

    #[test]
    fn resolve_blocked_threshold_leaves_room_for_the_last_request() {
        let cfg = crate::prompt::CompactConfig::default();
        assert_eq!(cfg.resolve_blocked_threshold(200_000), 197_000);
        assert_eq!(
            cfg.resolve_blocked_threshold(0),
            cfg.reactive_compact_threshold
        );
    }

    #[test]
    fn extract_recent_file_paths_from_read_tool_calls() {
        let mut messages = vec![make_user_text("build the parser module")];
        // Summarized interval: two reads, one write, one other read.
        for (name, input) in [
            ("read", serde_json::json!({"file_path": "src/a.rs"})),
            ("Write", serde_json::json!({"file_path": "src/b.rs"})),
            ("read", serde_json::json!({"path": "docs/guide.md"})),
            ("read", serde_json::json!({"file_path": "src/parser.rs"})),
        ] {
            messages.push(Message {
                role: Role::Assistant,
                content: MessageContent::ToolCall(crate::types::ToolCall {
                    id: format!("tc_{name}_{input}"),
                    name: name.into(),
                    input,
                }),
            });
        }
        let split = SummarySplit {
            summarize_from: 1,
            summarize_to: messages.len(),
        };
        let paths = extract_recent_file_paths(&messages, &split, 5);
        // Write excluded; reads captured in order.
        assert_eq!(paths, vec!["src/a.rs", "docs/guide.md", "src/parser.rs"]);
    }

    #[test]
    fn extract_recent_file_paths_caps_and_takes_most_recent() {
        let mut messages = vec![make_user_text("read many files")];
        for i in 0..8 {
            messages.push(Message {
                role: Role::Assistant,
                content: MessageContent::ToolCall(crate::types::ToolCall {
                    id: format!("tc_{i}"),
                    name: "read".into(),
                    input: serde_json::json!({"file_path": format!("f{i}.rs")}),
                }),
            });
        }
        let split = SummarySplit {
            summarize_from: 1,
            summarize_to: messages.len(),
        };
        let paths = extract_recent_file_paths(&messages, &split, 5);
        assert_eq!(paths.len(), 5);
        // Most recent kept: f3..f7.
        assert_eq!(paths.first().unwrap(), "f3.rs");
        assert_eq!(paths.last().unwrap(), "f7.rs");
    }

    #[test]
    fn file_restore_message_empty_when_no_paths() {
        assert!(file_restore_message(&[]).is_none());
    }

    #[test]
    fn file_restore_message_lists_paths() {
        let msg = file_restore_message(&["a.rs".into(), "b.md".into()]).unwrap();
        let MessageContent::Text(text) = &msg.content else {
            panic!("must be text");
        };
        assert!(text.contains("<post_compact_file_restore>"));
        assert!(text.contains("- a.rs"));
        assert!(text.contains("- b.md"));
        assert!(text.contains("Re-read"));
    }

    // ─── Cache TTL trigger ─────────────────────────────────────────────────

    /// The wake point is 90% of the TTL, or 30s early — whichever comes first.
    /// For the 5-minute default both rules name the same instant.
    #[test]
    fn the_cache_ttl_wake_point_is_the_earlier_of_the_two_rules() {
        use std::time::Duration;
        assert_eq!(
            cache_ttl_wake_after(Duration::from_secs(300), Duration::from_secs(30)),
            Duration::from_secs(270)
        );
        // A long TTL: 90% is earlier than TTL − 30s, so 90% wins.
        assert_eq!(
            cache_ttl_wake_after(Duration::from_secs(3600), Duration::from_secs(30)),
            Duration::from_mins(54)
        );
        // A TTL shorter than the early exit falls back to 90% rather than
        // waking at zero, which would call every request cold.
        assert_eq!(
            cache_ttl_wake_after(Duration::from_secs(10), Duration::from_secs(30)),
            Duration::from_secs(9)
        );
        assert_eq!(
            cache_ttl_wake_after(Duration::ZERO, Duration::from_secs(30)),
            Duration::ZERO
        );
    }

    /// The trigger fires at the wake point and not before, and a zero TTL
    /// means "no cache" rather than "always cold".
    #[test]
    fn the_cache_ttl_trigger_fires_at_the_wake_point() {
        use std::time::Duration;
        let ttl = Duration::from_secs(300);
        let early = Duration::from_secs(30);

        assert!(!should_compact_on_cache_ttl(
            Duration::from_secs(269),
            ttl,
            early
        ));
        assert!(should_compact_on_cache_ttl(
            Duration::from_secs(270),
            ttl,
            early
        ));
        assert!(should_compact_on_cache_ttl(
            Duration::from_secs(3600),
            ttl,
            early
        ));
        assert!(!should_compact_on_cache_ttl(
            Duration::from_secs(3600),
            Duration::ZERO,
            early
        ));
    }

    fn level_rank(level: ContextLevel) -> u8 {
        match level {
            ContextLevel::Ok => 0,
            ContextLevel::Warn => 1,
            ContextLevel::Compact => 2,
            ContextLevel::Blocked => 3,
        }
    }

    proptest! {
        #[test]
        fn threshold_lines_stay_ordered_for_realistic_windows(
            window in 20_000usize..1_000_000,
        ) {
            let thresholds = CompactThresholds::resolve_for_window(
                &CompactConfig::default(),
                window,
            );
            prop_assert!(thresholds.warn <= thresholds.auto, "{thresholds:?}");
            prop_assert!(thresholds.auto <= thresholds.blocked, "{thresholds:?}");
            prop_assert!(thresholds.blocked <= window, "{thresholds:?}");
        }

        #[test]
        fn context_level_is_monotonic_in_estimated_tokens(
            window in 20_000usize..1_000_000,
            first in 0usize..1_000_000,
            delta in 0usize..100_000,
        ) {
            let thresholds = CompactThresholds::resolve_for_window(
                &CompactConfig::default(),
                window,
            );
            let second = first.saturating_add(delta);
            prop_assert!(
                level_rank(thresholds.level(first)) <= level_rank(thresholds.level(second)),
                "window={window} first={first} second={second} thresholds={thresholds:?}"
            );
        }

        #[test]
        fn max_tokens_always_selects_reactive_compaction(tokens in 0usize..1_000_000) {
            let strategy = select_compact_strategy(
                "max_tokens",
                tokens,
                &ModelId::sonnet(),
                &CompactConfig::default(),
            );
            prop_assert_eq!(strategy, CompactStrategy::Reactive);
        }
    }
}
