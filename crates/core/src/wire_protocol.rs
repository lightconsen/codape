//! Wire protocol — typed event stream for decoupling engine from UI.
//!
//! The wire protocol enables headless/server/IDE integration by serializing
//! engine events as NDJSON (newline-delimited JSON) over any transport.
//!
//! ## Protocol
//!
//! Each line is a self-contained JSON object representing either a
//! `WireEvent` (server → client) or `WireRequest` (client → server).
//!
//! ```ndjson
//! {"type":"text_delta","delta":"Hello"}
//! {"type":"tool_call_start","id":"tc_1","name":"Read"}
//! {"type":"tool_call_end","id":"tc_1","result":{"tool_call_id":"tc_1","output":"...","is_error":false}}
//! {"type":"session_end"}
//! ```
//!
//! ## Status
//!
//! The two halves of this vocabulary have different lives, and the difference
//! is the whole point of writing it down here.
//!
//! **Events are live — as the agent log format.** `run_agent_task` serializes
//! every engine event through [`engine_event_to_wire`](crate::wire_adapter)
//! into `~/.codape/agent_logs/<id>.jsonl`, and `read_agent_log` (the agents
//! crate) reads it back for `/agents logs`. That is a file, not a live
//! channel: the producer and consumer both exist, in the same process.
//! [`WireToolResult`] additionally rides the daemon WebSocket's own
//! `tool_call_end` frame, so part of this module is load-bearing for a
//! shipped transport.
//!
//! **Requests are dormant.** [`WireRequest`], its codec, and with them
//! [`WireTransport`](crate::wire_transport::WireTransport) and its
//! stdio/in-memory backends have no constructor outside tests and test
//! support. This is a decision, not an oversight to work around: the half is
//! *reserved* — the starting point for a future out-of-process request
//! channel other than stream-json or the daemon — and until a binary writes
//! the other end, no host may be pointed at it.

use crate::types::{ImageBlock, ToolResult, UsageSummary};
use crate::ui_protocol::UiElement;
use serde::{Deserialize, Serialize};

/// Events emitted by the engine over the wire.
///
/// This is a serializable mirror of [`EngineEvent`](crate::types::EngineEvent)
/// with stable field names for external consumers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
#[non_exhaustive]
pub enum WireEvent {
    /// A text delta from the assistant.
    TextDelta {
        /// The text chunk.
        delta: String,
    },
    /// A thinking delta from the assistant.
    ///
    /// Distinct from [`TextDelta`](Self::TextDelta) so a wire client can hide
    /// or fold reasoning without having to parse it out of the answer.
    ThinkingDelta {
        /// The reasoning chunk.
        delta: String,
    },
    /// A tool call has started executing.
    ToolCallStart {
        /// Unique call identifier.
        id: String,
        /// Tool name.
        name: String,
        /// Safe activity summary for interactive UI surfaces.
        summary: String,
    },
    /// A tool call has completed.
    ToolCallEnd {
        /// Unique call identifier.
        id: String,
        /// Execution result.
        result: WireToolResult,
    },
    /// A mod contributed a UI block.
    ///
    /// The tree is the same host-owned, validated snapshot the in-process
    /// terminal renders. A wire client picks its own presentation; the surface
    /// abstraction does not require a particular one.
    ModUi {
        /// The element tree, in emission order.
        elements: Vec<UiElement>,
    },
    /// A mod changed one of its persistent panels.
    ///
    /// The panel counterpart of [`ModUi`](Self::ModUi): a wire client that
    /// draws a side pane applies these to the slots it holds, and one that does
    /// not can ignore the frame without losing anything from the transcript.
    ModPanel {
        /// The changes, in emission order.
        updates: Vec<crate::ui_protocol::ModPanelUpdate>,
    },
    /// A compact boundary marker was inserted.
    CompactBoundary,
    /// Compaction was requested, ran, or stood down, and why.
    Compaction(crate::types::CompactionEvent),
    /// A permission request needs user input.
    PermissionRequest {
        /// Unique request identifier.
        id: String,
        /// Tool name.
        tool: String,
        /// Tool arguments.
        args: serde_json::Value,
    },
    /// An elicitation request needs user input.
    ElicitationRequest {
        /// Unique request identifier.
        id: String,
        /// Prompt message.
        message: String,
    },
    /// An elevation request needs user input.
    ElevationRequest {
        /// Unique request identifier.
        id: String,
        /// Tool name requiring elevation.
        tool: String,
        /// Reason for elevation.
        reason: String,
    },
    /// Token usage summary for the turn.
    UsageSummary {
        /// Input tokens consumed.
        input_tokens: usize,
        /// Output tokens produced.
        output_tokens: usize,
        /// Cache read tokens.
        cache_read_tokens: usize,
        /// Cache creation tokens.
        cache_creation_tokens: usize,
    },
    /// The turn has started.
    TurnStart {
        /// Turn number (1-indexed).
        turn_number: u32,
    },
    /// The turn has ended.
    TurnEnd {
        /// Turn number (1-indexed).
        turn_number: u32,
        /// Why the turn ended.
        stop_reason: String,
    },
    /// The session has ended.
    SessionEnd,
    /// A protocol-level error occurred.
    Error {
        /// Error message.
        message: String,
    },
    /// An event from a sub-agent.
    AgentEvent {
        /// Agent identifier.
        agent_id: String,
        /// The lifecycle event.
        event: crate::types::AgentLifecycleEvent,
    },
    /// A notification message.
    Notification {
        /// Notification text.
        message: String,
    },
    /// A permission explanation was generated for a tool request.
    PermissionExplanation {
        /// Tool name.
        tool: String,
        /// Generated explanation text.
        explanation: String,
    },
    /// The streaming response was interrupted mid-turn.
    StreamInterrupted {
        /// "error" or the provider stop reason (e.g. "max_tokens").
        reason: String,
        /// Length of partial text already delivered.
        partial_len: usize,
        /// Whether the engine will automatically re-request.
        will_retry: bool,
    },
}

/// Requests sent by the client over the wire.
///
/// **Dormant**: no shipped binary constructs these, and
/// [`WireTransport`](crate::wire_transport::WireTransport) — the only thing
/// that would read them — is test-only. Reserved vocabulary, see the module
/// docs; hosts must build on stream-json or the daemon protocol instead.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
#[non_exhaustive]
pub enum WireRequest {
    /// Submit a user prompt to the engine.
    Submit {
        /// The user's message.
        prompt: String,
        /// Optional system prompt override.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        system_prompt: Option<String>,
        /// Maximum turns to allow.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_turns: Option<u32>,
    },
    /// Respond to a permission request.
    PermissionResponse {
        /// The request ID being responded to.
        id: String,
        /// Whether permission was granted.
        granted: bool,
    },
    /// Respond to an elicitation request.
    ElicitationResponse {
        /// The request ID being responded to.
        id: String,
        /// The user's response.
        response: String,
    },
    /// Respond to an elevation request.
    ElevationResponse {
        /// The request ID being responded to.
        id: String,
        /// Whether elevation was granted.
        granted: bool,
    },
    /// Interrupt the current turn.
    Interrupt,
    /// Press a button a mod drew.
    ///
    /// The counterpart of [`WireEvent::ModUi`]: that event carries the element
    /// tree including each button's `id`, and this is how the id comes back. The
    /// pairing matters because the wire protocol is what an out-of-process host
    /// builds against — carrying a tree with no way to answer it left the
    /// activation half of the surface contract implemented only for the terminal.
    ///
    /// Nothing answers a press. The mod's handler result arrives as further
    /// [`WireEvent::ModUi`] / [`WireEvent::ModPanel`] events, which is also why
    /// this is a request with no correlation id.
    ModActivate {
        /// The button id, as the element tree named it.
        id: String,
    },
}

/// Serializable tool result for the wire protocol.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct WireToolResult {
    /// The tool call this result corresponds to.
    pub tool_call_id: String,
    /// Output from the tool.
    pub output: String,
    /// Whether the tool execution failed.
    pub is_error: bool,
    /// Images returned by the tool.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<ImageBlock>,
}

impl From<ToolResult> for WireToolResult {
    fn from(r: ToolResult) -> Self {
        Self {
            tool_call_id: r.tool_call_id,
            output: r.output,
            is_error: r.is_error,
            images: r.images,
        }
    }
}

impl From<WireToolResult> for ToolResult {
    fn from(r: WireToolResult) -> Self {
        Self {
            tool_call_id: r.tool_call_id,
            output: r.output,
            is_error: r.is_error,
            images: r.images,
        }
    }
}

impl From<UsageSummary> for WireEvent {
    fn from(u: UsageSummary) -> Self {
        Self::UsageSummary {
            input_tokens: u.input_tokens,
            output_tokens: u.output_tokens,
            cache_read_tokens: u.cache_read_tokens,
            cache_creation_tokens: u.cache_creation_tokens,
        }
    }
}

/// Encode a wire event as an NDJSON line.
#[must_use]
pub fn encode_event(event: &WireEvent) -> String {
    match serde_json::to_string(event) {
        Ok(json) => format!("{json}\n"),
        Err(e) => format!(
            "{{\"type\":\"error\",\"message\":{}}}\n",
            serde_json::json!(e.to_string())
        ),
    }
}

/// Encode a wire request as an NDJSON line.
///
/// Dormant half of the module: kept so the reserved vocabulary round-trips.
#[must_use]
pub fn encode_request(req: &WireRequest) -> String {
    match serde_json::to_string(req) {
        Ok(json) => format!("{json}\n"),
        Err(e) => format!(
            "{{\"type\":\"error\",\"message\":{}}}\n",
            serde_json::json!(e.to_string())
        ),
    }
}

/// Decode an NDJSON line into a `WireEvent`.
///
/// Returns `None` for empty lines.
pub fn decode_event(line: &str) -> Option<Result<WireEvent, serde_json::Error>> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return None;
    }
    Some(serde_json::from_str(trimmed))
}

/// Decode an NDJSON line into a `WireRequest`.
///
/// Returns `None` for empty lines. Dormant half of the module, like
/// [`encode_request`].
pub fn decode_request(line: &str) -> Option<Result<WireRequest, serde_json::Error>> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return None;
    }
    Some(serde_json::from_str(trimmed))
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn roundtrip_text_delta() {
        let event = WireEvent::TextDelta {
            delta: "hello".into(),
        };
        let json = encode_event(&event);
        let decoded = decode_event(&json).unwrap().unwrap();
        assert_eq!(decoded, event);
    }

    #[test]
    fn roundtrip_tool_call_start() {
        let event = WireEvent::ToolCallStart {
            id: "tc_1".into(),
            name: "Read".into(),
            summary: "Reading src/lib.rs...".into(),
        };
        let json = encode_event(&event);
        let decoded = decode_event(&json).unwrap().unwrap();
        assert_eq!(decoded, event);
    }

    /// A press is the request half of the mod-UI contract, and its wire shape is
    /// what a host writes — pinned here because `WireEvent::ModUi` already shipped
    /// and an asymmetric API would leave a surface able to draw a button it cannot
    /// answer.
    #[test]
    fn roundtrip_mod_activate_request() {
        let req = WireRequest::ModActivate {
            id: "show-details".to_string(),
        };
        let line = encode_request(&req);
        assert_eq!(
            line.trim(),
            r#"{"type":"mod_activate","id":"show-details"}"#
        );
        match decode_request(&line)
            .expect("a line")
            .expect("valid request")
        {
            WireRequest::ModActivate { id } => assert_eq!(id, "show-details"),
            other => panic!("expected a mod press, got {other:?}"),
        }
    }

    #[test]
    fn roundtrip_submit_request() {
        let req = WireRequest::Submit {
            prompt: "hello".into(),
            system_prompt: None,
            max_turns: Some(10),
        };
        let json = encode_request(&req);
        let decoded = decode_request(&json).unwrap().unwrap();
        assert_eq!(decoded, req);
    }

    #[test]
    fn decode_ignores_empty_lines() {
        assert!(decode_event("").is_none());
        assert!(decode_event("   ").is_none());
    }

    #[test]
    fn event_has_snake_case_tag() {
        let json = encode_event(&WireEvent::CompactBoundary);
        assert!(json.contains("\"type\":\"compact_boundary\""));
    }

    proptest! {
        #[test]
        fn text_delta_roundtrips_any_string(delta in any::<String>()) {
            let event = WireEvent::TextDelta { delta };
            let encoded = encode_event(&event);
            let decoded = decode_event(&encoded)
                .expect("one line")
                .expect("valid wire event");
            prop_assert_eq!(decoded, event);
        }

        #[test]
        fn tool_call_start_roundtrips_any_strings(
            id in any::<String>(),
            name in any::<String>(),
            summary in any::<String>(),
        ) {
            let event = WireEvent::ToolCallStart { id, name, summary };
            let encoded = encode_event(&event);
            let decoded = decode_event(&encoded)
                .expect("one line")
                .expect("valid wire event");
            prop_assert_eq!(decoded, event);
        }

        #[test]
        fn usage_summary_roundtrips_any_counts(
            input_tokens in any::<usize>(),
            output_tokens in any::<usize>(),
            cache_read_tokens in any::<usize>(),
            cache_creation_tokens in any::<usize>(),
        ) {
            let event = WireEvent::UsageSummary {
                input_tokens,
                output_tokens,
                cache_read_tokens,
                cache_creation_tokens,
            };
            let encoded = encode_event(&event);
            let decoded = decode_event(&encoded)
                .expect("one line")
                .expect("valid wire event");
            prop_assert_eq!(decoded, event);
        }

        #[test]
        fn submit_request_roundtrips_any_strings(
            prompt in any::<String>(),
            system_prompt in proptest::option::of(any::<String>()),
            max_turns in proptest::option::of(any::<u32>()),
        ) {
            let request = WireRequest::Submit {
                prompt,
                system_prompt,
                max_turns,
            };
            let encoded = encode_request(&request);
            let decoded = decode_request(&encoded)
                .expect("one line")
                .expect("valid wire request");
            prop_assert_eq!(decoded, request);
        }
    }
}
