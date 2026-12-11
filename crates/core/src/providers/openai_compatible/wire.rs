//! Wire-format translation for OpenAI-compatible endpoints: Anthropic
//! messages to chat-completions or responses shape, and the SSE streams
//! back into [`StreamEvent`]s.

use std::collections::HashMap;

use super::OpenAiCompatibleProvider;
use crate::api_client::{ApiError, StreamEvent};
use crate::types::UsageSummary;
use futures::StreamExt;

/// Convert Anthropic wire messages into OpenAI chat-completions messages.
///
/// `Provider::create_message` carries Anthropic-shaped JSON — `tool_use` and
/// `tool_result` content blocks. OpenAI-compatible endpoints understand none
/// of that: an assistant turn is `tool_calls`, and each result is its own
/// `role: "tool"` message paired by `tool_call_id`. Without this conversion a
/// second tool round is rejected or silently answered without the result.
///
/// The mapping:
/// - text blocks → the message's `content` string
/// - `tool_use` blocks → `tool_calls` entries with stringified `arguments`
/// - `tool_result` blocks → one `role: "tool"` message each; a user message
///   that carried several results becomes several messages
/// - image blocks → `image_url` parts on a user message
/// - thinking blocks → dropped (OpenAI has no place for them)
pub(super) fn anthropic_to_chat(messages: &[serde_json::Value]) -> Vec<serde_json::Value> {
    let mut out: Vec<serde_json::Value> = Vec::new();
    // Text and images that shared a message with tool results cannot ride
    // along with a `role: "tool"` message; they follow it as a user turn.
    let mut trailing: Vec<serde_json::Value> = Vec::new();

    for message in messages {
        let role = message["role"].as_str().unwrap_or("user");
        let Some(blocks) = message["content"].as_array() else {
            let content = &message["content"];
            out.push(serde_json::json!({
                "role": role,
                "content": match content {
                    serde_json::Value::String(text) => text.clone(),
                    serde_json::Value::Null => String::new(),
                    other => other.to_string(),
                },
            }));
            continue;
        };

        let listed_tools = blocks
            .iter()
            .filter(|block| block["type"].as_str() == Some("tool_use"))
            .map(|block| {
                serde_json::json!({
                    "id": block["id"],
                    "type": "function",
                    "function": {
                        "name": block["name"],
                        "arguments": block["input"].to_string(),
                    }
                })
            })
            .collect::<Vec<_>>();

        let text = blocks
            .iter()
            .filter(|block| block["type"].as_str() == Some("text"))
            .filter_map(|block| block["text"].as_str())
            .collect::<Vec<_>>()
            .join("");

        if role == "assistant" {
            if text.is_empty() && listed_tools.is_empty() {
                // An assistant message with neither is rejected by the chat
                // completions API, and carries nothing anyway.
                continue;
            }
            let mut turn = serde_json::Map::new();
            turn.insert("role".into(), "assistant".into());
            turn.insert(
                "content".into(),
                if text.is_empty() {
                    serde_json::Value::Null
                } else {
                    text.into()
                },
            );
            if !listed_tools.is_empty() {
                turn.insert("tool_calls".into(), listed_tools.into());
            }
            out.push(serde_json::Value::Object(turn));
            continue;
        }

        let results: Vec<&serde_json::Value> = blocks
            .iter()
            .filter(|block| block["type"].as_str() == Some("tool_result"))
            .collect();
        for result in &results {
            out.push(serde_json::json!({
                "role": "tool",
                "tool_call_id": result["tool_use_id"],
                "content": render_text_content(&result["content"]),
            }));
            trailing.extend(image_parts(&result["content"]));
        }
        if !text.is_empty() {
            trailing.insert(0, serde_json::json!({"type": "text", "text": text}));
        }
        trailing.extend(image_parts(&message["content"]));
        if !trailing.is_empty() {
            out.push(serde_json::json!({
                "role": "user",
                "content": std::mem::take(&mut trailing),
            }));
        }
    }
    out
}

/// Convert Anthropic wire messages into OpenAI Responses API `input` items.
///
/// Same problem, different shape: a tool call is a `function_call` item and
/// its result is a `function_call_output` item, not text. Rendering the call
/// as prose (the old behaviour) loses the call/result pairing, so the model
/// cannot tell which output answers which call.
pub(super) fn anthropic_to_responses(messages: &[serde_json::Value]) -> Vec<serde_json::Value> {
    let mut out = Vec::new();

    for message in messages {
        let role = message["role"].as_str().unwrap_or("user");
        let Some(blocks) = message["content"].as_array() else {
            let text_type = if role == "assistant" {
                "output_text"
            } else {
                "input_text"
            };
            out.push(serde_json::json!({
                "role": role,
                "content": [{"type": text_type, "text": message["content"].as_str().unwrap_or_default()}],
            }));
            continue;
        };

        let text = blocks
            .iter()
            .filter(|block| block["type"].as_str() == Some("text"))
            .filter_map(|block| block["text"].as_str())
            .collect::<Vec<_>>()
            .join("");

        if role == "assistant" {
            if !text.is_empty() {
                out.push(serde_json::json!({
                    "role": "assistant",
                    "content": [{"type": "output_text", "text": text}],
                }));
            }
            for block in blocks
                .iter()
                .filter(|block| block["type"].as_str() == Some("tool_use"))
            {
                out.push(serde_json::json!({
                    "type": "function_call",
                    "call_id": block["id"],
                    "name": block["name"],
                    "arguments": block["input"].to_string(),
                }));
            }
            continue;
        }

        for block in blocks {
            if block["type"].as_str() == Some("tool_result") {
                out.push(serde_json::json!({
                    "type": "function_call_output",
                    "call_id": block["tool_use_id"],
                    "output": render_text_content(&block["content"]),
                }));
            }
        }

        let mut content = Vec::new();
        if !text.is_empty() {
            content.push(serde_json::json!({"type": "input_text", "text": text}));
        }
        content.extend(image_parts(&message["content"]));
        if !content.is_empty() {
            out.push(serde_json::json!({"role": "user", "content": content}));
        }
    }
    out
}

/// Render a tool result's `content` (a string, or an array of blocks) as text.
pub(super) fn render_text_content(content: &serde_json::Value) -> String {
    match content {
        serde_json::Value::String(text) => text.clone(),
        serde_json::Value::Array(blocks) => blocks
            .iter()
            .filter(|block| block["type"].as_str() == Some("text"))
            .filter_map(|block| block["text"].as_str())
            .collect::<Vec<_>>()
            .join(""),
        serde_json::Value::Null => String::new(),
        other => other.to_string(),
    }
}

/// Anthropic `image` blocks as OpenAI `image_url` parts.
pub(super) fn image_parts(content: &serde_json::Value) -> Vec<serde_json::Value> {
    content
        .as_array()
        .map(|blocks| {
            blocks
                .iter()
                .filter(|block| block["type"].as_str() == Some("image"))
                .map(|block| {
                    let media_type = block["source"]["media_type"]
                        .as_str()
                        .unwrap_or("image/png");
                    let data = block["source"]["data"].as_str().unwrap_or_default();
                    serde_json::json!({
                        "type": "image_url",
                        "image_url": {"url": format!("data:{media_type};base64,{data}")},
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

#[derive(Debug, Default)]
pub(super) struct OpenAiSseState {
    tool_calls: HashMap<usize, OpenAiToolCallState>,
}

#[derive(Debug, Default)]
pub(super) struct OpenAiToolCallState {
    id: Option<String>,
    name: Option<String>,
    buffered_arguments: String,
    start_emitted: bool,
}

/// Whether a non-success status on the streaming request may trigger the
/// non-streaming retry.
///
/// A non-2xx is an error, not a "streaming unsupported" signal: a 400 (bad
/// parameter, over-length context) or a 401 re-sent the same request and
/// re-billed it, and a 429 immediately doubled the pressure on a rate
/// limit. Only a response that says streaming is not available here — a
/// 404/405 on the stream route, or a 4xx whose body mentions it — may
/// trigger the fallback; everything else surfaces as the error it is,
/// through the shared triage.
#[must_use]
pub(super) fn may_fall_back_to_non_streaming(status: u16, body: &str) -> bool {
    matches!(status, 404 | 405)
        || ((400..=499).contains(&status) && body.to_ascii_lowercase().contains("stream"))
}

pub(super) fn parse_openai_chat_sse_stream(
    stream: impl futures::Stream<Item = Result<bytes::Bytes, reqwest::Error>> + Send + 'static,
) -> impl futures::Stream<Item = StreamEvent> + Send + 'static {
    use crate::stream_utils::Utf8ChunkDecoder;

    async_stream::stream! {
        let mut inner = Box::pin(stream);
        let mut buffer = String::new();
        let mut state = OpenAiSseState::default();
        let mut decoder = Utf8ChunkDecoder::new();

        loop {
            if let Some(pos) = crate::stream_utils::find_sse_message_boundary(&buffer) {
                let message = buffer[..pos].to_string();
                buffer.drain(..=pos);
                for event in parse_openai_chat_sse_message(&message, &mut state) {
                    yield event;
                }
                continue;
            }

            match inner.next().await {
                Some(Ok(chunk)) => {
                    // Incremental decode: incomplete trailing multibyte
                    // sequences are held back instead of becoming U+FFFD.
                    buffer.push_str(&decoder.push(&chunk));
                }
                Some(Err(err)) => {
                    buffer.push_str(&decoder.finish());
                    yield StreamEvent::Error(ApiError::from(err));
                    break;
                }
                None => {
                    buffer.push_str(&decoder.finish());
                    break;
                }
            }
        }

        for event in finish_openai_chat_tool_calls(&mut state) {
            yield event;
        }
        yield StreamEvent::StreamEnd;
    }
}

pub(super) fn parse_openai_chat_sse_message(
    message: &str,
    state: &mut OpenAiSseState,
) -> Vec<StreamEvent> {
    let payload = message
        .lines()
        .filter_map(|line| line.strip_prefix("data:").map(str::trim_start))
        .collect::<Vec<_>>()
        .join("\n");
    if payload.is_empty() || payload == "[DONE]" {
        return Vec::new();
    }

    let Ok(value) = serde_json::from_str::<serde_json::Value>(&payload) else {
        return Vec::new();
    };

    let mut events = Vec::new();
    // A chunk may carry a top-level `error` object instead of choices — how
    // gateways report an in-stream failure. Ignoring it made the half answer
    // a finished turn; the engine's retry and fallback machinery never saw
    // the failure.
    if let Some(error) = value.get("error").filter(|e| e.is_object()) {
        let message = error
            .get("message")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("the provider reported a stream error")
            .to_string();
        let code = error
            .get("code")
            .and_then(serde_json::Value::as_i64)
            .map_or(500, |code| u16::try_from(code).unwrap_or(500));
        events.push(StreamEvent::Error(ApiError::Response {
            status: code,
            message,
        }));
    }
    if let Some(choices) = value.get("choices").and_then(serde_json::Value::as_array) {
        for choice in choices {
            let finish_reason = choice
                .get("finish_reason")
                .or_else(|| {
                    choice
                        .get("delta")
                        .and_then(|delta| delta.get("finish_reason"))
                })
                .and_then(serde_json::Value::as_str)
                .filter(|reason| !reason.is_empty());
            // OpenRouter reports an in-stream failure as
            // `finish_reason: "error"`; the recorded shape was
            // `error_finish`. Both mean failure.
            let error_finish = matches!(finish_reason, Some("error_finish" | "error"));

            if let Some(delta) = choice.get("delta") {
                // Reasoning precedes the visible answer when a model emits
                // both; keep that order within a single chunk.
                if let Some(reasoning) = delta
                    .get("reasoning_content")
                    .or_else(|| delta.get("reasoning"))
                    .and_then(serde_json::Value::as_str)
                    && !reasoning.is_empty()
                {
                    events.push(StreamEvent::ThinkingDelta(reasoning.to_string()));
                }
                if let Some(content) = delta.get("content").and_then(serde_json::Value::as_str)
                    && !content.is_empty()
                {
                    if error_finish {
                        // An in-band failure carries the error text in
                        // `content` with `finish_reason: "error_finish"`.
                        // Surface it as an error, not as answer text.
                        events.push(StreamEvent::Error(ApiError::Http(content.to_string())));
                    } else {
                        events.push(StreamEvent::TextDelta(content.to_string()));
                    }
                }
                if let Some(tool_calls) = delta
                    .get("tool_calls")
                    .and_then(serde_json::Value::as_array)
                {
                    for tool_delta in tool_calls {
                        events.extend(handle_openai_chat_tool_delta(tool_delta, state));
                    }
                }
            }

            if let Some(reason) = finish_reason {
                if error_finish {
                    // If the error text arrived in an earlier chunk, still
                    // report a failure so the turn does not end silently.
                    // The in-flight tool calls are NOT closed here: closing
                    // them fabricated a `BlockEnd` that the assembler
                    // completed with an empty `{}` input and may have run.
                    if !events
                        .iter()
                        .any(|event| matches!(event, StreamEvent::Error(_)))
                    {
                        events.push(StreamEvent::Error(ApiError::Http(
                            "the provider ended the stream with an error".into(),
                        )));
                    }
                } else {
                    events.extend(finish_openai_chat_tool_calls(state));
                    events.push(StreamEvent::StopReason(reason.to_string()));
                }
            }
        }
    }

    if let Some(usage) = value.get("usage") {
        events.push(StreamEvent::UsageSummary(
            OpenAiCompatibleProvider::parse_usage(usage),
        ));
    }

    events
}

pub(super) fn handle_openai_chat_tool_delta(
    tool_delta: &serde_json::Value,
    state: &mut OpenAiSseState,
) -> Vec<StreamEvent> {
    let Some(index) = tool_delta
        .get("index")
        .and_then(serde_json::Value::as_u64)
        .and_then(|v| usize::try_from(v).ok())
    else {
        return Vec::new();
    };

    let tool_state = state.tool_calls.entry(index).or_default();
    if let Some(id) = tool_delta.get("id").and_then(serde_json::Value::as_str)
        && !id.is_empty()
    {
        tool_state.id = Some(id.to_string());
    }
    if let Some(name) = tool_delta
        .get("function")
        .and_then(|f| f.get("name"))
        .and_then(serde_json::Value::as_str)
        && !name.is_empty()
    {
        tool_state.name = Some(name.to_string());
    }

    let mut events = Vec::new();
    if !tool_state.start_emitted
        && let (Some(id), Some(name)) = (tool_state.id.clone(), tool_state.name.clone())
    {
        events.push(StreamEvent::ToolCallBlockStart {
            id: id.clone(),
            name,
        });
        tool_state.start_emitted = true;
        if !tool_state.buffered_arguments.is_empty() {
            events.push(StreamEvent::ToolCallInputDelta {
                id,
                delta: std::mem::take(&mut tool_state.buffered_arguments),
            });
        }
    }

    if let Some(arguments) = tool_delta
        .get("function")
        .and_then(|f| f.get("arguments"))
        .and_then(serde_json::Value::as_str)
        && !arguments.is_empty()
    {
        if tool_state.start_emitted {
            if let Some(id) = tool_state.id.clone() {
                events.push(StreamEvent::ToolCallInputDelta {
                    id,
                    delta: arguments.to_string(),
                });
            }
        } else {
            tool_state.buffered_arguments.push_str(arguments);
        }
    }

    events
}

pub(super) fn finish_openai_chat_tool_calls(state: &mut OpenAiSseState) -> Vec<StreamEvent> {
    let mut entries: Vec<_> = state.tool_calls.drain().collect();
    entries.sort_by_key(|(index, _)| *index);

    let mut events = Vec::new();
    for (_, mut tool_state) in entries {
        if !tool_state.start_emitted
            && let (Some(id), Some(name)) = (tool_state.id.clone(), tool_state.name.clone())
        {
            events.push(StreamEvent::ToolCallBlockStart {
                id: id.clone(),
                name,
            });
            tool_state.start_emitted = true;
            if !tool_state.buffered_arguments.is_empty() {
                events.push(StreamEvent::ToolCallInputDelta {
                    id: id.clone(),
                    delta: std::mem::take(&mut tool_state.buffered_arguments),
                });
            }
        }

        if tool_state.start_emitted
            && let Some(id) = tool_state.id
        {
            events.push(StreamEvent::ToolCallBlockEnd {
                id,
                input: serde_json::Value::Null,
            });
        }
    }

    events
}

pub(super) fn parse_openai_responses_sse_stream(
    stream: impl futures::Stream<Item = Result<bytes::Bytes, reqwest::Error>> + Send + 'static,
) -> impl futures::Stream<Item = StreamEvent> + Send + 'static {
    use crate::stream_utils::Utf8ChunkDecoder;

    async_stream::stream! {
        let mut inner = Box::pin(stream);
        let mut buffer = String::new();
        let mut tool_state = std::collections::HashMap::<String, (String, String, bool)>::new();
        let mut decoder = Utf8ChunkDecoder::new();

        loop {
            if let Some(pos) = crate::stream_utils::find_sse_message_boundary(&buffer) {
                let message = buffer[..pos].to_string();
                buffer.drain(..=pos);
                for event in parse_openai_responses_sse_message(&message, &mut tool_state) {
                    yield event;
                }
                continue;
            }

            match inner.next().await {
                Some(Ok(chunk)) => {
                    // Incremental decode: incomplete trailing multibyte
                    // sequences are held back instead of becoming U+FFFD.
                    buffer.push_str(&decoder.push(&chunk));
                }
                Some(Err(err)) => {
                    buffer.push_str(&decoder.finish());
                    yield StreamEvent::Error(ApiError::from(err));
                    break;
                }
                None => {
                    buffer.push_str(&decoder.finish());
                    break;
                }
            }
        }

        for (id, (_, _, started)) in tool_state {
            if started {
                yield StreamEvent::ToolCallBlockEnd {
                    id,
                    input: serde_json::Value::Null,
                };
            }
        }
        yield StreamEvent::StreamEnd;
    }
}

pub(super) fn parse_openai_responses_sse_message(
    message: &str,
    tool_state: &mut std::collections::HashMap<String, (String, String, bool)>,
) -> Vec<StreamEvent> {
    let payload = message
        .lines()
        .filter_map(|line| line.strip_prefix("data:").map(str::trim_start))
        .collect::<Vec<_>>()
        .join("\n");
    if payload.is_empty() || payload == "[DONE]" {
        return Vec::new();
    }

    let Ok(value) = serde_json::from_str::<serde_json::Value>(&payload) else {
        return Vec::new();
    };

    let mut events = Vec::new();
    match value["type"].as_str() {
        Some("response.output_text.delta") => {
            if let Some(delta) = value["delta"].as_str() {
                events.push(StreamEvent::TextDelta(delta.to_string()));
            }
        }
        Some("response.function_call_arguments.delta") => {
            let id = value["item_id"].as_str().unwrap_or_default().to_string();
            let delta = value["delta"].as_str().unwrap_or_default().to_string();
            if let Some((_, buffered, started)) = tool_state.get_mut(&id) {
                buffered.push_str(&delta);
                if *started {
                    events.push(StreamEvent::ToolCallInputDelta { id, delta });
                }
            }
        }
        Some("response.output_item.added") => {
            let item = &value["item"];
            if item["type"].as_str() == Some("function_call") {
                let id = item["call_id"]
                    .as_str()
                    .or_else(|| item["id"].as_str())
                    .unwrap_or_default()
                    .to_string();
                let name = item["name"].as_str().unwrap_or_default().to_string();
                tool_state.insert(id.clone(), (name.clone(), String::new(), true));
                // `function_call_arguments.delta` addresses the call by the
                // item id (`fc_…`), not the `call_id` (`call_…`) this table
                // is keyed on. Recording both spellings is what lets the
                // deltas land; without it they were dropped and the input
                // only ever arrived from the final `output_item.done`.
                if let Some(item_id) = item["id"].as_str()
                    && item_id != id
                {
                    tool_state.insert(item_id.to_string(), (name.clone(), String::new(), true));
                }
                events.push(StreamEvent::ToolCallBlockStart { id, name });
            }
        }
        Some("response.output_item.done") => {
            let item = &value["item"];
            if item["type"].as_str() == Some("function_call") {
                let id = item["call_id"]
                    .as_str()
                    .or_else(|| item["id"].as_str())
                    .unwrap_or_default()
                    .to_string();
                if let Some((_, buffered, _)) = tool_state.get(&id) {
                    if buffered.is_empty() {
                        let input = item["arguments"]
                            .as_str()
                            .and_then(|args| serde_json::from_str(args).ok())
                            .unwrap_or(serde_json::Value::Null);
                        events.push(StreamEvent::ToolCallBlockEnd {
                            id: id.clone(),
                            input,
                        });
                    } else {
                        events.push(StreamEvent::ToolCallBlockEnd {
                            id: id.clone(),
                            input: serde_json::from_str(buffered)
                                .unwrap_or(serde_json::Value::Null),
                        });
                    }
                }
                tool_state.remove(&id);
            }
        }
        Some("response.completed") => {
            if let Some(usage) = value
                .get("response")
                .and_then(|response| response.get("usage"))
            {
                events.push(StreamEvent::UsageSummary(UsageSummary {
                    input_tokens: usize::try_from(usage["input_tokens"].as_u64().unwrap_or(0))
                        .unwrap_or(usize::MAX),
                    output_tokens: usize::try_from(usage["output_tokens"].as_u64().unwrap_or(0))
                        .unwrap_or(usize::MAX),
                    cache_read_tokens: 0,
                    cache_creation_tokens: 0,
                }));
            }
            if let Some(status) = value
                .get("response")
                .and_then(|response| response.get("status"))
                .and_then(serde_json::Value::as_str)
                && !status.is_empty()
            {
                events.push(StreamEvent::StopReason(status.to_string()));
            }
        }
        Some("response.incomplete") => {
            // `max_output_tokens` is OpenAI's name for what every other
            // surface calls `max_tokens`/`length`; passing it through raw
            // made the engine report a silently truncated answer as
            // complete.
            let reason = value
                .get("response")
                .and_then(|response| response.get("incomplete_details"))
                .and_then(|details| details.get("reason"))
                .and_then(serde_json::Value::as_str)
                .map_or("incomplete", |reason| match reason {
                    "max_output_tokens" => "max_tokens",
                    other => other,
                });
            events.push(StreamEvent::StopReason(reason.to_string()));
        }
        Some("response.failed") => {
            let message = value["response"]["error"]["message"]
                .as_str()
                .unwrap_or("responses stream failed")
                .to_string();
            events.push(StreamEvent::Error(ApiError::Http(message)));
        }
        _ => {}
    }

    events
}
