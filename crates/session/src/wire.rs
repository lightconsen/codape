//! Turning an engine event into a protocol frame.
//!
//! Pure: it reads an event and returns a `codape_events::ProtocolMessage`.

use codape_core::types::EngineEvent;

/// Translate one engine event into a frame of the line-delimited protocol.
///
/// `None` for events that are this process's own business — a permission dialog
/// the host cannot answer, an elevation request — rather than something a
/// consumer outside the process acts on. The protocol is what a host reads to
/// follow the conversation, not a mirror of everything the UI does.
pub fn protocol_frame(
    event: &EngineEvent,
    session_id: &str,
    verbose_tool_input: bool,
) -> Option<codape_events::ProtocolMessage> {
    use codape_events::{
        AssistantFrame, MessageBody, ProtocolMessage, SystemFrame, UserFrame, protocol,
    };

    Some(match event {
        // One frame per delta, as the reference streams them.
        EngineEvent::TextDelta(text) => ProtocolMessage::StreamEvent(protocol::StreamEventFrame {
            event: serde_json::json!({
                "type": "content_block_delta",
                "delta": { "type": "text_delta", "text": text },
            }),
            parent_tool_use_id: None,
            session_id: session_id.to_string(),
        }),
        // The same frame shape the provider sends for reasoning, so a host
        // that already understands an Anthropic stream needs no new case to
        // tell it apart from the answer.
        EngineEvent::ThinkingDelta(text) => {
            ProtocolMessage::StreamEvent(protocol::StreamEventFrame {
                event: serde_json::json!({
                    "type": "content_block_delta",
                    "delta": { "type": "thinking_delta", "thinking": text },
                }),
                parent_tool_use_id: None,
                session_id: session_id.to_string(),
            })
        }
        EngineEvent::ToolCallStart {
            id,
            name,
            summary,
            input,
        } => {
            // The summary is a rendering, not the call: `Bash` becomes
            // "Running a command", and a transcript built from that cannot
            // say which command ran. Off by default because the input can be
            // large; `--verbose-tool-input` sends the model's own arguments
            // so the stream can be audited at call level.
            let block_input = if verbose_tool_input {
                input
                    .clone()
                    .unwrap_or_else(|| serde_json::json!({ "summary": summary }))
            } else {
                serde_json::json!({ "summary": summary })
            };
            ProtocolMessage::Assistant(AssistantFrame {
                message: MessageBody::assistant(vec![protocol::tool_use_block(
                    id,
                    name,
                    block_input,
                )]),
                parent_tool_use_id: None,
                session_id: session_id.to_string(),
            })
        }
        EngineEvent::ToolCallEnd { id, result } => ProtocolMessage::User(UserFrame {
            // The tool result is a user-side message in the protocol: it is
            // what the model is sent back, and the host needs to see it there.
            // Images travel with it, or a stream-json consumer would see less
            // than the model did.
            message: MessageBody::user(vec![protocol::tool_result_block_with_images(
                id,
                &result.output,
                &result
                    .images
                    .iter()
                    .map(|image| (image.media_type.clone(), image.data.clone()))
                    .collect::<Vec<_>>(),
            )]),
            parent_tool_use_id: None,
            session_id: session_id.to_string(),
        }),
        EngineEvent::CompactBoundary => ProtocolMessage::System(SystemFrame {
            subtype: "compact_boundary".to_string(),
            session_id: session_id.to_string(),
            data: serde_json::Map::new(),
        }),
        // Compaction outcomes are advisory to a host, and the boundary frame
        // alone cannot say which rung ran, what it aimed at, or how much it
        // removed. A stream that only shows the boundary forces the analysis
        // back to counting frames; the metadata makes the decision legible in
        // the artifact the run already saves.
        EngineEvent::Compaction(event) => ProtocolMessage::System(SystemFrame {
            subtype: "compaction".to_string(),
            session_id: session_id.to_string(),
            data: serde_json::to_value(event)
                .ok()
                .and_then(|value| value.as_object().cloned())
                .unwrap_or_default(),
        }),
        EngineEvent::Notification { message } => ProtocolMessage::System(SystemFrame {
            subtype: "informational".to_string(),
            session_id: session_id.to_string(),
            data: serde_json::Map::from_iter([(
                "message".to_string(),
                serde_json::Value::String(message.clone()),
            )]),
        }),
        // Mod UI belongs to the surface contract, not to this process: a host
        // following the stream renders the same element tree the terminal
        // does. It travels as a `system` frame because that is the protocol's
        // passthrough for subtype-specific payloads.
        EngineEvent::ModUi(elements) => {
            let elements = serde_json::to_value(elements).ok()?;
            ProtocolMessage::System(SystemFrame {
                subtype: "mod_ui".to_string(),
                session_id: session_id.to_string(),
                data: serde_json::Map::from_iter([("elements".to_string(), elements)]),
            })
        }
        // Panels travel as their own subtype because they are not content: a
        // host that follows the stream applies them to slots it holds rather
        // than appending them, and one that does not keeps the same
        // transcript.
        EngineEvent::ModPanel(updates) => {
            let updates = serde_json::to_value(updates).ok()?;
            ProtocolMessage::System(SystemFrame {
                subtype: "mod_panel".to_string(),
                session_id: session_id.to_string(),
                data: serde_json::Map::from_iter([("updates".to_string(), updates)]),
            })
        }
        // The per-message ledger as an assistant frame with no content blocks
        // and the API's own fields in the message body: `usage` and
        // `stop_reason` are exactly what the provider put on the message, and
        // a content-less assistant frame is already legal in the protocol
        // (the API sends one for a filtered message). Hosts that ignore
        // unknown message fields see an empty assistant turn; hosts that want
        // per-turn accounting have it without parsing the cost tracker.
        EngineEvent::MessageStats { usage, stop_reason } => {
            let mut extra = serde_json::Map::new();
            // Same dual naming the `result` frame's `usage_json` uses — the
            // API spellings plus the internal ones — so one consumer reads
            // both frames with one key list. That helper lives in the CLI
            // crate and the dependency direction forbids importing it here;
            // the shape is duplicated deliberately, and the unit test below
            // pins it against drift.
            extra.insert(
                "usage".to_string(),
                serde_json::json!({
                    "input_tokens": usage.input_tokens,
                    "output_tokens": usage.output_tokens,
                    "cache_read_input_tokens": usage.cache_read_tokens,
                    "cache_creation_input_tokens": usage.cache_creation_tokens,
                    "cache_read_tokens": usage.cache_read_tokens,
                    "cache_creation_tokens": usage.cache_creation_tokens,
                }),
            );
            extra.insert(
                "stop_reason".to_string(),
                serde_json::Value::String(stop_reason.clone()),
            );
            ProtocolMessage::Assistant(AssistantFrame {
                message: MessageBody {
                    role: "assistant".to_string(),
                    content: Vec::new(),
                    extra,
                },
                parent_tool_use_id: None,
                session_id: session_id.to_string(),
            })
        }
        _ => return None,
    })
}

#[cfg(test)]
mod stats_frame_tests {
    use super::protocol_frame;
    use codape_core::types::{EngineEvent, UsageSummary};

    /// The budget frame Codape now rides on the stream: a content-less
    /// assistant message whose `usage`/`stop_reason` are the provider's own.
    #[test]
    fn message_stats_frame_shape() {
        let usage = UsageSummary {
            input_tokens: 10,
            output_tokens: 4_096,
            cache_read_tokens: 7,
            cache_creation_tokens: 3,
        };
        let frame = protocol_frame(
            &EngineEvent::MessageStats {
                usage,
                stop_reason: "max_tokens".to_string(),
            },
            "s-1",
            false,
        )
        .expect("stats must produce a frame, not be dropped");
        let json: serde_json::Value =
            serde_json::from_str(&frame.to_line()).expect("frame serializes");
        assert_eq!(json["type"], "assistant");
        assert!(json["message"]["content"].as_array().unwrap().is_empty());
        assert_eq!(json["message"]["stop_reason"], "max_tokens");
        assert_eq!(json["message"]["usage"]["output_tokens"], 4_096);
        // Both name families, exactly as the result frame emits them: a
        // consumer that reads API spellings must not see null here.
        assert_eq!(json["message"]["usage"]["cache_read_input_tokens"], 7);
        assert_eq!(json["message"]["usage"]["cache_read_tokens"], 7);
        assert_eq!(json["message"]["usage"]["cache_creation_tokens"], 3);
        assert_eq!(json["session_id"], "s-1");
    }
}
