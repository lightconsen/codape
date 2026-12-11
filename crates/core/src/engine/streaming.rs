//! Assembling tool calls out of the deltas a stream delivers them in.
//!
//! Split out of the engine monolith (§6.5).

use super::{HashMap, HashSet, StreamEvent, ThinkingBlock, ToolCall};

// ─── Streaming Tool Call Assembler ──────────────────────────────────────────

/// Accumulates streaming tool call deltas into complete tool calls.
///
/// During streaming, tool calls arrive incrementally:
/// 1. `ToolCallBlockStart` gives id + name
/// 2. `ToolCallInputDelta` gives JSON fragments
/// 3. `ToolCallBlockEnd` gives complete JSON (or assembler builds it)
#[derive(Debug, Clone)]
pub struct StreamingToolCallAssembler {
    /// Accumulating tool call buffers: id -> (name, input_json_builder).
    pub(super) pending: HashMap<String, (String, String)>,
    /// Completed tool calls.
    pub(super) completed: Vec<ToolCall>,
    /// Ids already completed (success or malformed-completion) — duplicate
    /// `ToolCallBlockEnd`s for the same id (OpenAI Responses emits the final
    /// item twice in some paths) are ignored instead of re-completed.
    pub(super) completed_ids: HashSet<String>,
    /// Number of tool calls whose accumulated JSON failed to parse.
    pub(super) malformed_count: usize,
    /// Ids of tool calls whose accumulated JSON failed to parse.
    pub(super) malformed_ids: Vec<String>,
    /// Text content accumulated alongside tool calls.
    pub(super) text_content: String,
    /// Thinking text accumulated from an extended-thinking block.
    pub(super) thinking: String,
    /// Signature accumulated for the thinking block.
    pub(super) thinking_signature: String,
    /// Whether a thinking block was seen at all, even if empty.
    pub(super) has_thinking: bool,
    /// Whether any tool calls have been seen.
    pub(super) has_tool_calls: bool,
}

impl StreamingToolCallAssembler {
    /// Create a new assembler.
    #[must_use]
    pub fn new() -> Self {
        Self {
            pending: HashMap::new(),
            completed: Vec::new(),
            text_content: String::new(),
            thinking: String::new(),
            thinking_signature: String::new(),
            has_thinking: false,
            has_tool_calls: false,
            completed_ids: HashSet::new(),
            malformed_count: 0,
            malformed_ids: Vec::new(),
        }
    }

    /// Process a stream event and return any completed tool calls.
    ///
    /// Returns `Vec<ToolCall>` when a tool call is fully assembled.
    /// Also returns `true` if the stream has ended (no more events expected).
    pub fn process_event(&mut self, event: StreamEvent) -> Vec<ToolCall> {
        match event {
            StreamEvent::TextDelta(text) => {
                self.text_content.push_str(&text);
                Vec::new()
            }
            StreamEvent::ThinkingDelta(text) => {
                self.has_thinking = true;
                self.thinking.push_str(&text);
                Vec::new()
            }
            StreamEvent::SignatureDelta(signature) => {
                self.has_thinking = true;
                self.thinking_signature.push_str(&signature);
                Vec::new()
            }
            StreamEvent::ToolCallBlockStart { id, name } => {
                self.has_tool_calls = true;
                self.pending.insert(id, (name, String::new()));
                Vec::new()
            }
            StreamEvent::ToolCallInputDelta { id, delta } => {
                if let Some((_, builder)) = self.pending.get_mut(&id) {
                    builder.push_str(&delta);
                }
                Vec::new()
            }
            StreamEvent::ToolCallBlockEnd { id, input } => {
                let Some((name, builder)) = self.pending.remove(&id) else {
                    if self.completed_ids.contains(&id) {
                        // Duplicate BlockEnd for an already-completed call
                        // (OpenAI Responses emits it twice).
                        return Vec::new();
                    }
                    tracing::warn!("tool call block end for unseen id {id} — ignored");
                    return Vec::new();
                };
                let input = if input.is_null() {
                    match serde_json::from_str(&builder) {
                        Ok(v) => v,
                        Err(e) => {
                            // Complete with empty input instead of dropping:
                            // a dropped call leaves a persisted tool_use
                            // without a tool_result, breaking the next
                            // request's message contract. An empty input
                            // flows through the normal pipeline and fails
                            // cleanly (missing required args -> error
                            // ToolResult back to the model).
                            tracing::warn!(
                                "tool call {id} ({name}) has malformed JSON input: {e}\naccumulated: {builder}"
                            );
                            self.malformed_count += 1;
                            self.malformed_ids.push(id.clone());
                            serde_json::Value::Object(serde_json::Map::default())
                        }
                    }
                } else {
                    input
                };
                self.completed_ids.insert(id.clone());
                let call = ToolCall { id, name, input };
                self.completed.push(call.clone());
                vec![call]
            }
            StreamEvent::StreamEnd => {
                // Finalize any pending tool calls from accumulated JSON
                let mut calls = Vec::new();
                for (id, (name, builder)) in self.pending.drain() {
                    let input = match serde_json::from_str(&builder) {
                        Ok(input) => input,
                        Err(e) => {
                            // Same empty-input completion as BlockEnd: the
                            // message contract must hold.
                            tracing::warn!(
                                "tool call {id} ({name}) has malformed JSON input at stream end: {e}\naccumulated: {builder}"
                            );
                            self.malformed_count += 1;
                            self.malformed_ids.push(id.clone());
                            let call = ToolCall {
                                id: id.clone(),
                                name,
                                input: serde_json::Value::Object(serde_json::Map::default()),
                            };
                            self.completed.push(call.clone());
                            calls.push(call);
                            continue;
                        }
                    };
                    let call = ToolCall { id, name, input };
                    self.completed.push(call.clone());
                    calls.push(call);
                }
                calls
            }
            // Server-tool blocks are carried by the engine, not assembled
            // into a call: there is nothing local to complete.
            StreamEvent::ServerBlock(_)
            | StreamEvent::UsageSummary(_)
            | StreamEvent::Error(_)
            | StreamEvent::StopReason(_) => Vec::new(),
        }
    }

    /// Get the accumulated text content.
    #[must_use]
    pub fn text(&self) -> &str {
        &self.text_content
    }

    /// The thinking block assembled from this stream, if one was seen.
    #[must_use]
    pub fn thinking(&self) -> Option<ThinkingBlock> {
        self.has_thinking.then(|| ThinkingBlock {
            thinking: self.thinking.clone(),
            signature: self.thinking_signature.clone(),
        })
    }

    /// Check if any tool calls have been seen.
    #[must_use]
    pub const fn has_tool_calls(&self) -> bool {
        self.has_tool_calls
    }

    /// Number of tool calls whose accumulated JSON failed to parse.
    #[must_use]
    pub const fn malformed_count(&self) -> usize {
        self.malformed_count
    }

    /// Get completed tool calls (consumes them).
    pub fn take_completed(&mut self) -> Vec<ToolCall> {
        std::mem::take(&mut self.completed)
    }
}

impl Default for StreamingToolCallAssembler {
    fn default() -> Self {
        Self::new()
    }
}
