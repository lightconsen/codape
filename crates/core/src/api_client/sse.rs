//! Reading a server-sent-event stream into [`StreamEvent`]s.
//!
//! The provider sends one frame per event; this is the only place that turns
//! those frames into the engine's vocabulary.

use std::collections::BTreeMap;

use crate::prompt::PromptCompiler;
use crate::types::{ThinkingBlock, ToolCall, UsageSummary};

use super::{
    ApiError, ApiResponse, SseParserState, StreamEvent, cache_control, is_server_block_type, triage,
};

/// Attach ephemeral `cache_control` breakpoints to an Anthropic Messages body.
///
/// The Anthropic API caches a request prefix only at a marked breakpoint, and
/// accepts at most four per request. The markers go on, in prefix order:
///
/// 1. the last `system` block (converting the string form to a text block,
///    which is what makes a marker attachable);
/// 2. the last tool definition;
/// 3. the last content block of the last message;
/// 4. the last content block of the second-to-last message, when there is one.
///
/// The last two are a sliding pair: the next request reads the prefix this one
/// just wrote, while the older breakpoint stays a valid read point.
///
/// Empty prefixes are never marked, and the four-breakpoint cap is enforced by
/// construction. Only the Anthropic protocol client calls this — OpenAI-shaped
/// providers reject `cache_control` and cache automatically.
pub(super) fn apply_cache_breakpoints(body: &mut serde_json::Value) {
    let Some(object) = body.as_object_mut() else {
        return;
    };
    let mut breakpoints = 0_usize;

    if let Some(system) = object.get_mut("system") {
        match system {
            serde_json::Value::String(text) if !text.trim().is_empty() => {
                let mut blocks = system_blocks(&std::mem::take(text));
                if mark_stable_system_block(&mut blocks) {
                    *system = serde_json::Value::Array(blocks);
                    breakpoints += 1;
                }
            }
            serde_json::Value::Array(blocks) => {
                split_trailing_system_context(blocks);
                if mark_stable_system_block(blocks) {
                    breakpoints += 1;
                }
            }
            _ => {}
        }
    }

    if let Some(serde_json::Value::Array(tools)) = object.get_mut("tools")
        && mark_last_block(tools)
    {
        breakpoints += 1;
    }

    if let Some(serde_json::Value::Array(messages)) = object.get_mut("messages") {
        if breakpoints < 4
            && let Some(last) = messages.last_mut()
            && mark_message(last)
        {
            breakpoints += 1;
        }
        let message_count = messages.len();
        if breakpoints < 4
            && message_count >= 2
            && let Some(second_to_last) = messages.get_mut(message_count - 2)
        {
            let _ = mark_message(second_to_last);
        }
    }
}

/// Split a system string at the working-tree snapshot, when it has one.
///
/// The separator newlines ahead of the heading belong to the `"\n\n"` join the
/// engine uses, not to the stable text, so they are trimmed off the end of the
/// first block rather than carried into the cache hash.
pub(super) fn system_blocks(system: &str) -> Vec<serde_json::Value> {
    let Some(at) = system.rfind(PromptCompiler::SYSTEM_CONTEXT_MARKER) else {
        return vec![text_block(system)];
    };
    let (stable, snapshot) = system.split_at(at);
    let stable = stable.trim_end();
    if stable.trim().is_empty() {
        // The string is only a snapshot: there is nothing stable to cache.
        return vec![text_block(snapshot)];
    }
    vec![text_block(stable), text_block(snapshot)]
}

/// One `type: "text"` block, with no breakpoint attached.
pub(super) fn text_block(text: &str) -> serde_json::Value {
    serde_json::json!({"type": "text", "text": text})
}

/// Replace a trailing snapshot block with its own block, if it is still fused.
///
/// A caller that builds the block array itself may have put the snapshot in
/// the same block as the stable text. Splitting it here means the breakpoint
/// is placed correctly regardless of how the array was assembled.
pub(super) fn split_trailing_system_context(blocks: &mut Vec<serde_json::Value>) {
    let Some(text) = blocks
        .last()
        .and_then(|block| block.get("text"))
        .and_then(serde_json::Value::as_str)
        .map(str::to_string)
    else {
        return;
    };
    let Some(at) = text.rfind(PromptCompiler::SYSTEM_CONTEXT_MARKER) else {
        return;
    };
    let (stable, snapshot) = text.split_at(at);
    let stable = stable.trim_end();
    if stable.trim().is_empty() {
        // The block is only the snapshot: nothing to separate.
        return;
    }
    *blocks.last_mut().expect("just read") = text_block(stable);
    blocks.push(text_block(snapshot));
}

/// Mark the last block that is *not* the working-tree snapshot.
///
/// This is the block the cached prefix ends at. When the snapshot is the only
/// block, it is marked as before: the request has nothing else to cache, and
/// leaving the prefix unmarked would cost more than the occasional miss.
pub(super) fn mark_stable_system_block(blocks: &mut [serde_json::Value]) -> bool {
    let snapshot_index = blocks
        .iter()
        .position(|block| {
            block
                .get("text")
                .and_then(serde_json::Value::as_str)
                .is_some_and(|text| {
                    text.trim_start()
                        .starts_with(PromptCompiler::SYSTEM_CONTEXT_MARKER)
                })
        })
        .unwrap_or(blocks.len());
    let index = if snapshot_index == 0 {
        0
    } else {
        snapshot_index.saturating_sub(1)
    };
    let Some(block) = blocks.get_mut(index) else {
        return false;
    };
    if block
        .get("text")
        .and_then(serde_json::Value::as_str)
        .is_some_and(|text| text.trim().is_empty())
    {
        return false;
    }
    let Some(block) = block.as_object_mut() else {
        return false;
    };
    block.insert("cache_control".to_string(), cache_control());
    true
}

/// Mark the last cacheable block of a block array.
///
/// Returns whether a marker was attached. An empty array, a non-object block,
/// or an empty text block is left alone: marking it would cache nothing.
pub(super) fn mark_last_block(blocks: &mut [serde_json::Value]) -> bool {
    let Some(last) = blocks.last_mut() else {
        return false;
    };
    if last.get("type").and_then(serde_json::Value::as_str) == Some("text")
        && last
            .get("text")
            .and_then(serde_json::Value::as_str)
            .is_some_and(|text| text.trim().is_empty())
    {
        return false;
    }
    let Some(block) = last.as_object_mut() else {
        return false;
    };
    block.insert("cache_control".to_string(), cache_control());
    true
}

/// Mark the last content block of one message.
///
/// Anthropic accepts message content as a string or an array of blocks; a
/// string is converted to a one-block array so the marker has somewhere to go.
pub(super) fn mark_message(message: &mut serde_json::Value) -> bool {
    let Some(object) = message.as_object_mut() else {
        return false;
    };
    let Some(content) = object.get_mut("content") else {
        return false;
    };
    match content {
        serde_json::Value::String(text) if !text.trim().is_empty() => {
            let text = std::mem::take(text);
            *content = serde_json::json!([{
                "type": "text",
                "text": text,
                "cache_control": cache_control(),
            }]);
            true
        }
        serde_json::Value::Array(blocks) => mark_last_block(blocks),
        _ => false,
    }
}

/// Parse every complete block left in `buffer`, and the unterminated tail
/// after them.
///
/// A block boundary is a blank line, so a provider that closes the body right
/// after the last event's single newline never produced one. That last block is
/// then still in the buffer when the stream ends — complete, and carrying
/// exactly the events a stream has only once: `message_delta` with the stop
/// reason and the usage. Parsing only up to the last boundary dropped it, and
/// the turn ended with no stop reason and no cost.
pub(super) fn drain_sse_buffer(
    buffer: &mut String,
    state: &mut SseParserState,
) -> Vec<StreamEvent> {
    let mut events = Vec::new();
    while let Some(pos) = crate::stream_utils::find_sse_message_boundary(buffer) {
        let message = buffer[..pos].to_string();
        buffer.drain(..=pos);
        events.extend(parse_sse_message(&message, state));
    }
    if !buffer.trim().is_empty() {
        let message = std::mem::take(buffer);
        events.extend(parse_sse_message(&message, state));
    }
    events
}

/// Split `events` into the one to yield now and the rest to hand out before
/// the stream is polled again.
pub(super) fn split_first(events: Vec<StreamEvent>) -> Option<(StreamEvent, Vec<StreamEvent>)> {
    let mut it = events.into_iter();
    let first = it.next()?;
    Some((first, it.collect()))
}

/// Parse an Anthropic-shaped response body into an [`ApiResponse`].
///
/// Shared by the blocking request and the Bedrock/Mantle streaming
/// mitigation, which runs the non-streaming endpoint and converts the
/// complete JSON to stream events — one parser, so the two transports
/// cannot drift.
#[must_use]
pub(super) fn parse_anthropic_json(json: &serde_json::Value) -> ApiResponse {
    let content_blocks = json["content"].as_array();
    let mut text_parts = Vec::new();
    let mut text_len = 0usize;
    let mut tool_calls = Vec::new();
    let mut thinking = None;
    let mut server_blocks = Vec::new();
    if let Some(blocks) = content_blocks {
        for block in blocks {
            match block.get("type").and_then(|v| v.as_str()) {
                Some("text") => {
                    if let Some(t) = block["text"].as_str() {
                        text_parts.push(t);
                        text_len += t.len();
                    }
                }
                Some("tool_use") => {
                    if let (Some(id), Some(name)) = (block["id"].as_str(), block["name"].as_str()) {
                        tool_calls.push(ToolCall {
                            id: id.to_string(),
                            name: name.to_string(),
                            input: block["input"].clone(),
                        });
                    }
                }
                Some("thinking") => {
                    // Providers in thinking mode require the block
                    // — including its opaque signature — to be
                    // passed back on the next request.
                    thinking = Some(ThinkingBlock {
                        thinking: block["thinking"].as_str().unwrap_or_default().to_string(),
                        signature: block["signature"].as_str().unwrap_or_default().to_string(),
                    });
                }
                Some(block_type) if is_server_block_type(block_type) => {
                    // The provider ran this one itself. Keep the
                    // block whole — the next request is validated
                    // against exactly the shape that came out —
                    // and remember where in the text it sat.
                    server_blocks.push((text_len, block.clone()));
                }
                _ => {}
            }
        }
    }
    let content = text_parts.join("");

    let stop_reason = json["stop_reason"]
        .as_str()
        .unwrap_or("unknown")
        .to_string();

    #[allow(clippy::cast_possible_truncation)]
    let usage = UsageSummary {
        input_tokens: json["usage"]["input_tokens"].as_u64().unwrap_or(0) as usize,
        output_tokens: json["usage"]["output_tokens"].as_u64().unwrap_or(0) as usize,
        cache_read_tokens: json["usage"]["cache_read_input_tokens"]
            .as_u64()
            .unwrap_or(0) as usize,
        cache_creation_tokens: json["usage"]["cache_creation_input_tokens"]
            .as_u64()
            .unwrap_or(0) as usize,
    };

    ApiResponse {
        content,
        tool_calls,
        usage,
        stop_reason,
        thinking,
        server_blocks,
    }
}

/// Convert a complete response into the stream events the engine consumes.
///
/// Providers whose streaming transport is not SSE (Bedrock and Mantle answer
/// with the AWS event-stream framing) run their non-streaming endpoint and
/// convert here, so the engine's view does not change with the transport.
/// `StopReason` rides after the blocks, mirroring the order a stream emits
/// them in.
#[must_use]
pub fn response_to_stream_events(resp: ApiResponse) -> Vec<StreamEvent> {
    let mut events = Vec::new();
    if let Some(block) = resp.thinking {
        if !block.thinking.is_empty() {
            events.push(StreamEvent::ThinkingDelta(block.thinking));
        }
        if !block.signature.is_empty() {
            events.push(StreamEvent::SignatureDelta(block.signature));
        }
    }
    // Text and provider-run tool blocks go out in the order the provider
    // produced them: a search result precedes the text that cites it, and
    // replaying it afterwards would be a turn the provider never emitted.
    let mut cursor = 0usize;
    for (offset, block) in resp.server_blocks {
        let mut offset = offset.min(resp.content.len());
        while offset > cursor && !resp.content.is_char_boundary(offset) {
            offset -= 1;
        }
        if offset > cursor {
            events.push(StreamEvent::TextDelta(
                resp.content[cursor..offset].to_string(),
            ));
            cursor = offset;
        }
        events.push(StreamEvent::ServerBlock(block));
    }
    if cursor < resp.content.len() {
        events.push(StreamEvent::TextDelta(resp.content[cursor..].to_string()));
    }
    for tc in resp.tool_calls {
        events.push(StreamEvent::ToolCallBlockStart {
            id: tc.id.clone(),
            name: tc.name.clone(),
        });
        events.push(StreamEvent::ToolCallBlockEnd {
            id: tc.id,
            input: tc.input,
        });
    }
    events.push(StreamEvent::UsageSummary(resp.usage));
    events.push(StreamEvent::StopReason(resp.stop_reason));
    events.push(StreamEvent::StreamEnd);
    events
}

pub(super) fn parse_sse_stream(
    stream: impl futures::Stream<Item = Result<bytes::Bytes, reqwest::Error>> + Send + 'static,
) -> impl futures::Stream<Item = StreamEvent> + Send + 'static {
    use crate::stream_utils::Utf8ChunkDecoder;
    use futures::StreamExt;

    let pinned = Box::pin(stream);

    futures::stream::unfold(
        (
            pinned,
            String::new(),
            SseParserState::default(),
            Utf8ChunkDecoder::new(),
            Vec::<StreamEvent>::new(),
            false,
        ),
        |(mut inner, mut buffer, mut state, mut decoder, mut outbox, finished)| async move {
            loop {
                if let Some(event) = (!outbox.is_empty()).then(|| outbox.remove(0)) {
                    return Some((event, (inner, buffer, state, decoder, outbox, finished)));
                }
                // The body is over and its last block has been handed out.
                // Polling a finished stream again is not something a `Stream`
                // promises to survive.
                if finished {
                    return None;
                }

                if let Some(pos) = crate::stream_utils::find_sse_message_boundary(&buffer) {
                    let message = buffer[..pos].to_string();
                    buffer.drain(..=pos);

                    let parsed = parse_sse_message(&message, &mut state);
                    let mut it = parsed.into_iter();
                    if let Some(first) = it.next() {
                        outbox = it.collect();
                        return Some((first, (inner, buffer, state, decoder, outbox, finished)));
                    }
                    continue;
                }

                match inner.next().await {
                    Some(Ok(chunk)) => {
                        // Incremental decode: incomplete trailing multibyte
                        // sequences are held back instead of becoming U+FFFD.
                        buffer.push_str(&decoder.push(&chunk));
                    }
                    Some(Err(e)) => {
                        // The error ends the body, so whatever arrived before
                        // it is flushed rather than dropped with the buffer —
                        // a complete block and a half-received one both stay
                        // useful, and the half-received one parses to nothing.
                        tracing::warn!("SSE stream network error: {e}");
                        buffer.push_str(&decoder.finish());
                        let mut events = drain_sse_buffer(&mut buffer, &mut state);
                        events.push(StreamEvent::Error(ApiError::from(e)));
                        let (first, rest) = split_first(events).expect("the error event");
                        outbox = rest;
                        return Some((first, (inner, buffer, state, decoder, outbox, true)));
                    }
                    None => {
                        buffer.push_str(&decoder.finish());
                        let mut events = drain_sse_buffer(&mut buffer, &mut state);
                        // A body that ends with an open message — the
                        // provider closed the connection after a 200 and
                        // after `message_start` but before `message_stop` —
                        // is a cut-off answer, not a completion. Without
                        // this the half answer reported a clean turn, and
                        // nothing re-asked for the rest.
                        if state.message_opened && !state.message_closed {
                            events.push(StreamEvent::Error(ApiError::Response {
                                status: 500,
                                message:
                                    "the stream ended before the message completed (no message_stop)"
                                        .to_string(),
                            }));
                        }
                        let (first, rest) = split_first(events)?;
                        outbox = rest;
                        return Some((first, (inner, buffer, state, decoder, outbox, true)));
                    }
                }
            }
        },
    )
    .chain(futures::stream::once(async move { StreamEvent::StreamEnd }))
}

/// Parse a single SSE message block into zero or more `StreamEvent`s.
///
/// Read a usage object into the tracker's shape.
///
/// The two events that report usage do not use the same field set:
/// `message_start` carries the required `input_tokens` and the cache counters,
/// while `message_delta` is only obliged to carry the cumulative
/// `output_tokens`. A field absent here reads as zero, which is the right
/// default for a provider that omitted it — the caller decides what to fall
/// back to.
#[allow(clippy::cast_possible_truncation)]
pub(super) fn usage_from_json(u: &serde_json::Value) -> UsageSummary {
    let count = |key: &str| u.get(key).and_then(serde_json::Value::as_u64).unwrap_or(0) as usize;
    UsageSummary {
        input_tokens: count("input_tokens"),
        output_tokens: count("output_tokens"),
        cache_read_tokens: count("cache_read_input_tokens"),
        cache_creation_tokens: count("cache_creation_input_tokens"),
    }
}

/// `message_delta` may carry both usage and stop reason; callers consume the
/// returned events in order.
pub(super) fn parse_sse_message(message: &str, state: &mut SseParserState) -> Vec<StreamEvent> {
    // SSE allows one event to carry several `data:` lines, joined with a
    // newline into the event's payload. Taking only the first dropped every
    // field of a payload a proxy had re-wrapped.
    let mut data_lines: Vec<&str> = message
        .lines()
        .filter(|line| {
            let trimmed = line.trim();
            !trimmed.is_empty() && !trimmed.starts_with(':') && trimmed.starts_with("data:")
        })
        .collect();
    if data_lines.is_empty() {
        return Vec::new();
    }
    let joined = data_lines
        .iter_mut()
        .map(|line| line.strip_prefix("data:").unwrap_or(*line).trim_start())
        .collect::<Vec<_>>()
        .join("\n");
    let Ok(value) = serde_json::from_str::<serde_json::Value>(&joined) else {
        return Vec::new();
    };
    parse_stream_event(&value, state)
}

/// One Anthropic streaming event's JSON, decoded into `StreamEvent`s.
///
/// Shared by the SSE parser and the event-stream decoder: Bedrock carries
/// the same event JSON, one object per binary frame, and both transports
/// must decode it identically.
pub(super) fn parse_stream_event(
    value: &serde_json::Value,
    state: &mut SseParserState,
) -> Vec<StreamEvent> {
    let Some(event_type) = value.get("type").and_then(|v| v.as_str()) else {
        return Vec::new();
    };

    // Any event that belongs to a message proves the message has opened, even
    // when the stream omits the `message_start` bookend some proxies drop. The
    // EOF check in `parse_sse_stream` treats "opened but never closed" as a
    // cut-off answer; without this an events-only stream that ended on a clean
    // EOF was reported as a successful partial answer.
    if matches!(
        event_type,
        "message_start"
            | "content_block_start"
            | "content_block_delta"
            | "content_block_stop"
            | "message_delta"
            | "message_stop"
    ) {
        state.message_opened = true;
    }

    match event_type {
        "content_block_start" => {
            let Some(index) = value
                .get("index")
                .and_then(serde_json::Value::as_u64)
                .and_then(|i| usize::try_from(i).ok())
            else {
                return Vec::new();
            };
            let Some(block) = value.get("content_block") else {
                return Vec::new();
            };
            match block.get("type").and_then(serde_json::Value::as_str) {
                // A thinking block may carry an initial fragment before the
                // delta stream; emit it through the same channels so the
                // assembler sees one ordered stream of thinking text.
                Some("thinking") => {
                    let mut out = Vec::new();
                    if let Some(thinking) = block
                        .get("thinking")
                        .and_then(serde_json::Value::as_str)
                        .filter(|t| !t.is_empty())
                    {
                        out.push(StreamEvent::ThinkingDelta(thinking.to_string()));
                    }
                    if let Some(signature) = block
                        .get("signature")
                        .and_then(serde_json::Value::as_str)
                        .filter(|s| !s.is_empty())
                    {
                        out.push(StreamEvent::SignatureDelta(signature.to_string()));
                    }
                    out
                }
                Some("tool_use") => {
                    let Some(id) = block.get("id").and_then(serde_json::Value::as_str) else {
                        return Vec::new();
                    };
                    let Some(name) = block.get("name").and_then(serde_json::Value::as_str) else {
                        return Vec::new();
                    };
                    let id = id.to_string();
                    state.index_to_id.insert(index, id.clone());
                    let mut out = vec![StreamEvent::ToolCallBlockStart {
                        id: id.clone(),
                        name: name.to_string(),
                    }];
                    // Flush any input deltas that arrived before the mapping existed.
                    let deferred = std::mem::take(&mut state.deferred_deltas);
                    for (didx, delta) in deferred {
                        if didx == index {
                            out.push(StreamEvent::ToolCallInputDelta {
                                id: id.clone(),
                                delta,
                            });
                        } else {
                            state.deferred_deltas.push((didx, delta));
                        }
                    }
                    out
                }
                // A block the provider produced by running a tool itself.
                // There is nothing to assemble and nothing to execute: the
                // block arrives finished, and the only thing that matters is
                // that it goes back into the assistant turn unchanged.
                Some(block_type) if is_server_block_type(block_type) => {
                    vec![StreamEvent::ServerBlock(block.clone())]
                }
                _ => Vec::new(),
            }
        }
        "content_block_delta" => {
            let Some(index) = value
                .get("index")
                .and_then(serde_json::Value::as_u64)
                .and_then(|i| usize::try_from(i).ok())
            else {
                return Vec::new();
            };
            let Some(delta) = value.get("delta") else {
                return Vec::new();
            };
            let Some(delta_type) = delta.get("type").and_then(serde_json::Value::as_str) else {
                return Vec::new();
            };
            match delta_type {
                "text_delta" => {
                    let Some(text) = delta.get("text").and_then(serde_json::Value::as_str) else {
                        return Vec::new();
                    };
                    if text.is_empty() {
                        Vec::new()
                    } else {
                        vec![StreamEvent::TextDelta(text.to_string())]
                    }
                }
                "thinking_delta" => {
                    let Some(thinking) = delta.get("thinking").and_then(serde_json::Value::as_str)
                    else {
                        return Vec::new();
                    };
                    if thinking.is_empty() {
                        Vec::new()
                    } else {
                        vec![StreamEvent::ThinkingDelta(thinking.to_string())]
                    }
                }
                "signature_delta" => {
                    let Some(signature) =
                        delta.get("signature").and_then(serde_json::Value::as_str)
                    else {
                        return Vec::new();
                    };
                    if signature.is_empty() {
                        Vec::new()
                    } else {
                        vec![StreamEvent::SignatureDelta(signature.to_string())]
                    }
                }
                "input_json_delta" => {
                    let Some(partial_json) = delta
                        .get("partial_json")
                        .and_then(serde_json::Value::as_str)
                    else {
                        return Vec::new();
                    };
                    let partial_json = partial_json.to_string();
                    if let Some(id) = state.index_to_id.get(&index) {
                        vec![StreamEvent::ToolCallInputDelta {
                            id: id.clone(),
                            delta: partial_json,
                        }]
                    } else {
                        // Mapping not yet established: buffer the delta
                        // until `content_block_start` registers the index.
                        state.deferred_deltas.push((index, partial_json));
                        Vec::new()
                    }
                }
                _ => Vec::new(),
            }
        }
        "content_block_stop" => {
            let Some(index) = value
                .get("index")
                .and_then(serde_json::Value::as_u64)
                .and_then(|i| usize::try_from(i).ok())
            else {
                return Vec::new();
            };
            let Some(id) = state.index_to_id.remove(&index) else {
                return Vec::new();
            };
            vec![StreamEvent::ToolCallBlockEnd {
                id,
                input: serde_json::Value::Null,
            }]
        }
        "message_start" => {
            // Hold the request's input tokens. Nothing is billable until a
            // `message_delta` closes the message, so emitting here would
            // double-count the moment the delta arrives.
            state.message_opened = true;
            state.start_usage = value
                .get("message")
                .and_then(|m| m.get("usage"))
                .map(usage_from_json);
            state.start_usage_spent = false;
            Vec::new()
        }
        "message_stop" => {
            // The message closed cleanly. Nothing to emit: the usage and the
            // stop reason already went out with `message_delta`, and the
            // engine treats `StreamEnd` as the finish line.
            state.message_closed = true;
            Vec::new()
        }
        "error" => {
            // Anthropic reports mid-stream failures after a 200 —
            // `overloaded_error` at peak hours is the common one. Dropping
            // the event made the half answer look like a finished turn, and
            // none of the engine's retry or fallback machinery saw it. The
            // subtype maps to an HTTP status so `is_retryable` decides, not
            // this parser.
            let subtype = value
                .get("error")
                .and_then(|e| e.get("type"))
                .and_then(serde_json::Value::as_str)
                .unwrap_or("api_error");
            let message = value
                .get("error")
                .and_then(|e| e.get("message"))
                .and_then(serde_json::Value::as_str)
                .unwrap_or(subtype)
                .to_string();
            let status = match subtype {
                "overloaded_error" => 529,
                "rate_limit_error" => 429,
                "invalid_request_error" => 400,
                _ => 500,
            };
            vec![StreamEvent::Error(ApiError::Response { status, message })]
        }
        "message_delta" => {
            #[allow(clippy::cast_possible_truncation)]
            let usage = value.get("usage").map(|u| {
                let mut reported = usage_from_json(u);
                // The delta carries the cumulative output side, and the input
                // side only when the provider chooses to repeat it — the API
                // declares that field optional. Fall back to what
                // `message_start` declared, but never overwrite a value the
                // delta actually sent.
                if let Some(start) = state
                    .start_usage
                    .as_ref()
                    .filter(|_| !state.start_usage_spent)
                {
                    if u.get("input_tokens").is_none() {
                        reported.input_tokens = start.input_tokens;
                    }
                    if u.get("cache_read_input_tokens").is_none() {
                        reported.cache_read_tokens = start.cache_read_tokens;
                    }
                    if u.get("cache_creation_input_tokens").is_none() {
                        reported.cache_creation_tokens = start.cache_creation_tokens;
                    }
                }
                reported
            });
            // The held usage belongs to exactly one message.
            let start_was_spent = state.start_usage_spent;
            state.start_usage_spent = true;
            let stop_reason = value
                .get("delta")
                .and_then(|d| d.get("stop_reason"))
                .and_then(serde_json::Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            // A stream that says nothing about usage at all still gets a
            // summary when it ends, provided `message_start` declared one.
            // Otherwise the engine's `usage` stays at its zero default and the
            // run reports zero tokens for work that was certainly billed —
            // indistinguishable, in the frame, from a provider that really did
            // charge nothing. The stop reason is what closes a message, so it
            // is the point at which the fallback is safe to emit.
            let usage = usage.or_else(|| {
                let start = state.start_usage.filter(|_| !start_was_spent)?;
                stop_reason.as_ref()?;
                Some(start)
            });
            let mut events = Vec::with_capacity(2);
            if let Some(u) = usage {
                if u.cache_read_tokens > 0 {
                    tracing::debug!(
                        provider = "anthropic",
                        cache_read_input_tokens = u.cache_read_tokens,
                        cache_creation_input_tokens = u.cache_creation_tokens,
                        "prompt cache hit"
                    );
                }
                events.push(StreamEvent::UsageSummary(u));
            }
            if let Some(r) = stop_reason {
                events.push(StreamEvent::StopReason(r));
            }
            events
        }
        _ => Vec::new(),
    }
}
/// Classify an error as retryable (transient): timeouts, name-resolution and
/// connection failures, cut-off streams, server errors and rate limits.
/// Auth/policy, TLS, decode and other 4xx errors are not.
///
/// This is the triage table's decision — there is one place that decides, so
/// the retry rule and the backoff rule cannot drift apart.
#[must_use]
pub fn is_retryable(error: &ApiError) -> bool {
    triage(error).is_retry()
}

pub(super) fn parse_custom_headers(raw: &str) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some((k, v)) = trimmed.split_once(':') {
            let key = k.trim();
            let val = v.trim();
            if !key.is_empty() {
                out.insert(key.to_string(), val.to_string());
            }
        }
    }
    out
}

pub(super) fn parse_custom_headers_env() -> BTreeMap<String, String> {
    std::env::var("CODAPE_CUSTOM_HEADERS")
        .map_or_else(|_| BTreeMap::new(), |value| parse_custom_headers(&value))
}
