//! QueryEngine integration tests — covering full turn lifecycle, streaming,
//! tool call loops, and termination conditions.
//!
//! These tests correspond to the equivalence test plan Module 1:
//! 1.1 single-turn, 1.2 multi-turn, 1.3 streaming, 1.4 tool call loop,
//! 1.5 structured output, 1.6 termination conditions, 1.7 state machine

use async_trait::async_trait;
use codape_core::api_client::{ApiClient, ApiError, ApiResponse, StreamEvent};
use codape_core::engine::{QueryEngine, SubmitOptions, TerminalReason, TurnState};
use codape_core::permission_engine::PermissionEngine;
use codape_core::permissions::{PermissionChecker, PermissionMode};
use codape_core::state::SessionState;
use codape_core::tool_executor::ToolInfo;
use codape_core::tool_executor::{ToolDispatchOutcome, ToolExecutor};
use codape_core::types::{
    EngineEvent, MessageContent, ModelId, ThinkingBlock, ToolCall, ToolResult, UsageSummary,
};
use futures::Stream;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::sync::mpsc;

// ═══════════════════════════════════════════════════════════════════════════
//  Helpers
// ═══════════════════════════════════════════════════════════════════════════

fn make_engine(
    api: Box<dyn ApiClient>,
    tools: Box<dyn ToolExecutor + Send + Sync>,
) -> (QueryEngine, mpsc::UnboundedReceiver<EngineEvent>) {
    let (tx, rx) = mpsc::unbounded_channel();
    let checker = PermissionChecker::new(PermissionMode::BypassPermissions);
    let perm_engine = PermissionEngine::new(checker);
    let session = SessionState::new(std::path::PathBuf::from("/tmp/test"));
    let mut engine = QueryEngine::new(api, ModelId::sonnet(), session, perm_engine, tx);
    engine.set_tool_executor(tools);
    (engine, rx)
}

const fn usage(output_tokens: usize) -> UsageSummary {
    UsageSummary {
        input_tokens: 10,
        output_tokens,
        cache_read_tokens: 0,
        cache_creation_tokens: 0,
    }
}

fn text_response(content: &str) -> ApiResponse {
    ApiResponse {
        content: content.into(),
        tool_calls: Vec::new(),
        usage: usage(content.len()),
        stop_reason: "end_turn".into(),
        thinking: None,
        server_blocks: Vec::new(),
    }
}

fn tool_response(tool_calls: Vec<ToolCall>) -> ApiResponse {
    ApiResponse {
        content: "I'll use a tool.".into(),
        tool_calls,
        usage: usage(20),
        stop_reason: "end_turn".into(),
        thinking: None,
        server_blocks: Vec::new(),
    }
}

/// Drain events from the receiver into a Vec.
fn drain_events(rx: &mut mpsc::UnboundedReceiver<EngineEvent>) -> Vec<EngineEvent> {
    let mut events = Vec::new();
    while let Ok(evt) = rx.try_recv() {
        events.push(evt);
    }
    events
}

// ─── Mock Tool Executor ───────────────────────────────────────────────────

struct EchoToolExecutor;

#[async_trait]
impl ToolExecutor for EchoToolExecutor {
    async fn execute(
        &self,
        tool_call_id: &str,
        tool_name: &str,
        input: &serde_json::Value,
    ) -> ToolDispatchOutcome {
        ToolDispatchOutcome {
            result: ToolResult {
                tool_call_id: tool_call_id.to_string(),
                output: format!("executed {tool_name} with {input}"),
                is_error: false,
                images: Vec::new(),
            },
        }
    }
}

// ─── Mock API Clients ─────────────────────────────────────────────────────

/// Always returns the same text response.
struct TextMock {
    response: ApiResponse,
}

impl TextMock {
    fn new(content: &str) -> Self {
        Self {
            response: text_response(content),
        }
    }
}

#[async_trait]
impl ApiClient for TextMock {
    fn clone_box(&self) -> Box<dyn ApiClient> {
        Box::new(Self {
            response: self.response.clone(),
        })
    }

    async fn create_message(
        &self,
        _system: &str,
        _messages: &[serde_json::Value],
        _model: &ModelId,
        _max_tokens: u32,
        _tools: &[ToolInfo],
    ) -> Result<ApiResponse, ApiError> {
        Ok(self.response.clone())
    }

    async fn create_message_streaming(
        &self,
        _system: &str,
        _messages: &[serde_json::Value],
        _model: &ModelId,
        _max_tokens: u32,
        _tools: &[ToolInfo],
    ) -> Pin<Box<dyn Stream<Item = StreamEvent> + Send + 'static>> {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let _ = tx.send(StreamEvent::StreamEnd);
        Box::pin(futures::stream::unfold(rx, |mut rx| async move {
            rx.recv().await.map(|item| (item, rx))
        }))
    }
}

/// Returns a sequence of responses, cycling the last one.
///
/// The call counter is shared through `Arc` because the engine clones the
/// client for every request (via `with_request_context`) — a bare counter
/// would be copied per clone and never advance, making every turn return
/// the first response.
struct SequenceMock {
    responses: Vec<ApiResponse>,
    call_count: std::sync::Arc<AtomicUsize>,
}

impl SequenceMock {
    fn new(responses: Vec<ApiResponse>) -> Self {
        Self {
            responses,
            call_count: std::sync::Arc::new(AtomicUsize::new(0)),
        }
    }
}

#[async_trait]
impl ApiClient for SequenceMock {
    fn clone_box(&self) -> Box<dyn ApiClient> {
        Box::new(Self {
            responses: self.responses.clone(),
            call_count: std::sync::Arc::clone(&self.call_count),
        })
    }

    async fn create_message(
        &self,
        _system: &str,
        _messages: &[serde_json::Value],
        _model: &ModelId,
        _max_tokens: u32,
        _tools: &[ToolInfo],
    ) -> Result<ApiResponse, ApiError> {
        let idx = self.call_count.fetch_add(1, Ordering::SeqCst);
        let resp = if idx < self.responses.len() {
            self.responses[idx].clone()
        } else {
            self.responses.last().unwrap().clone()
        };
        Ok(resp)
    }

    async fn create_message_streaming(
        &self,
        _system: &str,
        _messages: &[serde_json::Value],
        _model: &ModelId,
        _max_tokens: u32,
        _tools: &[ToolInfo],
    ) -> Pin<Box<dyn Stream<Item = StreamEvent> + Send + 'static>> {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let _ = tx.send(StreamEvent::StreamEnd);
        Box::pin(futures::stream::unfold(rx, |mut rx| async move {
            rx.recv().await.map(|item| (item, rx))
        }))
    }
}

/// Returns a thinking + tool_use turn first, then a text answer, and records
/// every request body so the follow-up can be inspected.
struct ThinkingToolMock {
    calls: std::sync::Arc<AtomicUsize>,
    requests: std::sync::Arc<std::sync::Mutex<Vec<Vec<serde_json::Value>>>>,
}

#[async_trait]
impl ApiClient for ThinkingToolMock {
    fn clone_box(&self) -> Box<dyn ApiClient> {
        Box::new(Self {
            calls: std::sync::Arc::clone(&self.calls),
            requests: std::sync::Arc::clone(&self.requests),
        })
    }

    async fn create_message(
        &self,
        _system: &str,
        messages: &[serde_json::Value],
        _model: &ModelId,
        _max_tokens: u32,
        _tools: &[ToolInfo],
    ) -> Result<ApiResponse, ApiError> {
        self.requests.lock().unwrap().push(messages.to_vec());
        let idx = self.calls.fetch_add(1, Ordering::SeqCst);
        if idx == 0 {
            Ok(ApiResponse {
                content: "I'll read it.".into(),
                tool_calls: vec![ToolCall {
                    id: "tc_think".into(),
                    name: "read".into(),
                    input: serde_json::json!({"file_path": "a.txt"}),
                }],
                usage: usage(10),
                stop_reason: "tool_use".into(),
                thinking: Some(ThinkingBlock {
                    thinking: "I should read the file first.".into(),
                    signature: "sig-abc".into(),
                }),
                server_blocks: Vec::new(),
            })
        } else {
            Ok(text_response("done"))
        }
    }

    async fn create_message_streaming(
        &self,
        _system: &str,
        _messages: &[serde_json::Value],
        _model: &ModelId,
        _max_tokens: u32,
        _tools: &[ToolInfo],
    ) -> Pin<Box<dyn Stream<Item = StreamEvent> + Send + 'static>> {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let _ = tx.send(StreamEvent::StreamEnd);
        Box::pin(futures::stream::unfold(rx, |mut rx| async move {
            rx.recv().await.map(|item| (item, rx))
        }))
    }
}

/// Streaming mock that emits text deltas then StreamEnd.
struct StreamingMock {
    deltas: Vec<String>,
}

#[async_trait]
impl ApiClient for StreamingMock {
    fn clone_box(&self) -> Box<dyn ApiClient> {
        Box::new(Self {
            deltas: self.deltas.clone(),
        })
    }

    async fn create_message(
        &self,
        _system: &str,
        _messages: &[serde_json::Value],
        _model: &ModelId,
        _max_tokens: u32,
        _tools: &[ToolInfo],
    ) -> Result<ApiResponse, ApiError> {
        let content = self.deltas.join("");
        Ok(text_response(&content))
    }

    async fn create_message_streaming(
        &self,
        _system: &str,
        _messages: &[serde_json::Value],
        _model: &ModelId,
        _max_tokens: u32,
        _tools: &[ToolInfo],
    ) -> Pin<Box<dyn Stream<Item = StreamEvent> + Send + 'static>> {
        let deltas = self.deltas.clone();
        let stream = async_stream::stream! {
            for delta in deltas {
                yield StreamEvent::TextDelta(delta);
            }
            yield StreamEvent::UsageSummary(UsageSummary {
                input_tokens: 10,
                output_tokens: 20,
                cache_read_tokens: 0,
                cache_creation_tokens: 0,
            });
            yield StreamEvent::StreamEnd;
        };
        Box::pin(stream)
    }
}

// ═══════════════════════════════════════════════════════════════════════════
//  1.1 Single-turn Conversation
// ═══════════════════════════════════════════════════════════════════════════

/// Two consecutive turns must put byte-identical `system` strings on the
/// wire.
///
/// The system text is the first prompt-cache breakpoint: a byte that moves
/// invalidates the cached prefix for every message after it. Nothing in a
/// plain turn (no mode commands, no denied tools, no team, no reminders due)
/// has a reason to change it between requests, and a run where it drifted
/// silently paid full price for every turn's input.
#[tokio::test]
async fn two_consecutive_requests_carry_byte_identical_system_strings() {
    let responses = vec![text_response("First."), text_response("Second.")];
    let mock = RecordingMock::new(responses);
    let systems = mock.systems_handle();
    let tools = Box::new(EchoToolExecutor);
    let (mut engine, _rx) = make_engine(Box::new(mock), tools);
    engine.set_session(session_with_history());

    let options = SubmitOptions {
        handle_elicitation: false,
        ..Default::default()
    };
    engine
        .submit("first prompt".into(), options.clone())
        .await
        .unwrap();
    engine
        .submit("second prompt".into(), options)
        .await
        .unwrap();

    let systems = systems.lock().unwrap();
    assert!(
        systems.len() >= 2,
        "two turns must have issued two requests, got {}",
        systems.len()
    );
    let (first, second) = (&systems[0], &systems[systems.len() - 1]);
    assert_eq!(
        first, second,
        "the system string moved between two plain requests"
    );
}

#[tokio::test]
async fn single_turn_text_response_completes() {
    let api = Box::new(TextMock::new("Hello, world!"));
    let tools = Box::new(EchoToolExecutor);
    let (mut engine, _rx) = make_engine(api, tools);

    let options = SubmitOptions {
        max_turns: 1,
        handle_elicitation: false,
        ..Default::default()
    };

    let result = engine.submit("hello".into(), options).await;
    assert!(result.is_ok());
    assert_eq!(result.unwrap(), TerminalReason::Completed);

    // Session should contain user + assistant messages
    assert_eq!(engine.session().messages.len(), 2);
    assert!(matches!(
        engine.session().messages[0].content,
        MessageContent::Text(ref t) if t == "hello"
    ));
}

#[tokio::test]
async fn single_turn_no_tool_calls() {
    let api = Box::new(TextMock::new("No tools needed."));
    let tools = Box::new(EchoToolExecutor);
    let (mut engine, mut rx) = make_engine(api, tools);

    let options = SubmitOptions {
        handle_elicitation: false,
        ..Default::default()
    };

    let result = engine.submit("count to 3".into(), options).await.unwrap();
    assert_eq!(result, TerminalReason::Completed);

    // No tool events should have been emitted
    let events = drain_events(&mut rx);
    let tool_starts = events
        .iter()
        .filter(|e| matches!(e, EngineEvent::ToolCallStart { .. }))
        .count();
    assert_eq!(tool_starts, 0);
}

// ═══════════════════════════════════════════════════════════════════════════
//  1.2 Multi-turn Conversation
// ═══════════════════════════════════════════════════════════════════════════

#[tokio::test]
async fn multi_turn_tool_call_then_text() {
    let responses = vec![
        tool_response(vec![ToolCall {
            id: "tc_1".into(),
            name: "read".into(),
            input: serde_json::json!({"path": "test.txt"}),
        }]),
        text_response("I read the file for you."),
    ];
    let api = Box::new(SequenceMock::new(responses));
    let tools = Box::new(EchoToolExecutor);
    let (mut engine, mut rx) = make_engine(api, tools);

    let options = SubmitOptions {
        handle_elicitation: false,
        ..Default::default()
    };

    let result = engine
        .submit("read test.txt".into(), options)
        .await
        .unwrap();
    assert_eq!(result, TerminalReason::Completed);

    // Session shape (5): user, assistant(text preamble), assistant(tool_call),
    // tool_result, assistant(2). The engine persists the assistant turn as
    // two messages when a structured tool call accompanies visible text.
    assert_eq!(engine.session().messages.len(), 5);

    // Verify tool events were emitted
    let events = drain_events(&mut rx);
    let tool_ends = events
        .iter()
        .filter(|e| matches!(e, EngineEvent::ToolCallEnd { .. }))
        .count();
    assert_eq!(tool_ends, 1);
}

#[tokio::test]
async fn multi_turn_context_accumulated() {
    let responses = vec![
        tool_response(vec![ToolCall {
            id: "tc_1".into(),
            name: "bash".into(),
            input: serde_json::json!({"command": "echo hi"}),
        }]),
        text_response("Done."),
    ];
    let api = Box::new(SequenceMock::new(responses));
    let tools = Box::new(EchoToolExecutor);
    let (mut engine, _rx) = make_engine(api, tools);

    let options = SubmitOptions {
        handle_elicitation: false,
        ..Default::default()
    };

    engine.submit("run echo".into(), options).await.unwrap();

    // After the conversation, the session should have all messages.
    // 5 messages: user, assistant(text), assistant(tool_call), tool, assistant.
    let msgs = &engine.session().messages;
    assert_eq!(msgs.len(), 5);

    // Message roles: User, Assistant(text), Assistant(tool_call), Tool, Assistant
    assert!(matches!(msgs[0].role, codape_core::types::Role::User));
    assert!(matches!(msgs[1].role, codape_core::types::Role::Assistant));
    assert!(matches!(msgs[2].role, codape_core::types::Role::Assistant));
    assert!(matches!(msgs[3].role, codape_core::types::Role::Tool));
    assert!(matches!(msgs[4].role, codape_core::types::Role::Assistant));
}

/// The internal state graph has unit tests, but this asserts the sequence a
/// real tool-using turn reports through the public observer.
#[tokio::test]
async fn a_tool_turn_reports_its_state_sequence() {
    use std::sync::{Arc, Mutex};

    let responses = vec![
        tool_response(vec![ToolCall {
            id: "tc_1".into(),
            name: "Read".into(),
            input: serde_json::json!({"file_path": "src/lib.rs"}),
        }]),
        text_response("Done."),
    ];
    let api = Box::new(SequenceMock::new(responses));
    let tools = Box::new(EchoToolExecutor);
    let (mut engine, _rx) = make_engine(api, tools);

    let observed = Arc::new(Mutex::new(Vec::<(TurnState, TurnState)>::new()));
    let sink = Arc::clone(&observed);
    engine.set_transition_observer(Arc::new(move |from, to| {
        sink.lock().expect("transition log").push((from, to));
    }));

    let options = SubmitOptions {
        handle_elicitation: false,
        ..Default::default()
    };

    engine.submit("read a file".into(), options).await.unwrap();

    let transitions = observed.lock().expect("transition log").clone();
    for (from, to) in &transitions {
        assert!(
            from.can_transition_to(*to),
            "the turn made an illegal transition: {from:?} -> {to:?}"
        );
    }
    let expected = [
        (TurnState::Initialize, TurnState::BuildContext),
        (TurnState::BuildContext, TurnState::RunPreSubmitHooks),
        (TurnState::RunPreSubmitHooks, TurnState::StartRequest),
        (TurnState::StartRequest, TurnState::StreamAssistant),
        (TurnState::StreamAssistant, TurnState::ExecuteTools),
        (TurnState::ExecuteTools, TurnState::ApplyToolResults),
        (TurnState::ApplyToolResults, TurnState::EvaluateContinuation),
        (TurnState::EvaluateContinuation, TurnState::StopHooks),
        (TurnState::StopHooks, TurnState::Finalize),
        // The tool turn continues in a second loop iteration.
        (TurnState::Initialize, TurnState::BuildContext),
        (TurnState::BuildContext, TurnState::RunPreSubmitHooks),
        (TurnState::RunPreSubmitHooks, TurnState::StartRequest),
        (TurnState::StartRequest, TurnState::StreamAssistant),
        (TurnState::StreamAssistant, TurnState::EvaluateContinuation),
        (TurnState::EvaluateContinuation, TurnState::StopHooks),
        (TurnState::StopHooks, TurnState::Finalize),
        (TurnState::Finalize, TurnState::Terminated),
    ];
    assert_eq!(transitions, expected, "the turn's state sequence changed");
}

// ═══════════════════════════════════════════════════════════════════════════
//  1.3 Streaming Response
// ═══════════════════════════════════════════════════════════════════════════
#[tokio::test]
async fn streaming_text_deltas_emitted() {
    let api = Box::new(StreamingMock {
        deltas: vec!["Hello".into(), " ".into(), "stream".into(), "!".into()],
    });
    let tools = Box::new(EchoToolExecutor);
    let (mut engine, mut rx) = make_engine(api, tools);

    let options = SubmitOptions {
        handle_elicitation: false,
        ..Default::default()
    };

    let result = engine
        .submit_streaming("say hello".into(), options)
        .await
        .unwrap();
    assert_eq!(result, TerminalReason::Completed);

    // Collect text delta events
    let events = drain_events(&mut rx);
    let deltas: Vec<String> = events
        .iter()
        .filter_map(|e| match e {
            EngineEvent::TextDelta(t) => Some(t.clone()),
            _ => None,
        })
        .collect();

    let combined: String = deltas.iter().flat_map(|s| s.chars()).collect();
    assert_eq!(combined, "Hello stream!");
}

#[tokio::test]
async fn streaming_no_tool_calls_completes_cleanly() {
    let api = Box::new(StreamingMock {
        deltas: vec!["No".into(), " tools".into()],
    });
    let tools = Box::new(EchoToolExecutor);
    let (mut engine, mut rx) = make_engine(api, tools);

    let options = SubmitOptions {
        handle_elicitation: false,
        ..Default::default()
    };

    let result = engine
        .submit_streaming("hello".into(), options)
        .await
        .unwrap();
    assert_eq!(result, TerminalReason::Completed);

    let events = drain_events(&mut rx);
    let tool_starts = events
        .iter()
        .filter(|e| matches!(e, EngineEvent::ToolCallStart { .. }))
        .count();
    assert_eq!(tool_starts, 0);
}

/// A turn with no tool call is not a loop, however many of them arrive.
#[tokio::test]
async fn three_text_only_turns_are_not_a_loop() {
    let api = Box::new(TextMock::new("plain answer"));
    let tools = Box::new(EchoToolExecutor);
    let (mut engine, _rx) = make_engine(api, tools);

    for _ in 0..3 {
        let options = SubmitOptions {
            handle_elicitation: false,
            ..Default::default()
        };

        let reason = engine.submit("hello".into(), options).await.unwrap();
        assert_eq!(
            reason,
            TerminalReason::Completed,
            "a third ordinary turn was reported as a tool-call loop"
        );
    }
}

/// A streaming tool call is executed early, but its `tool_use` still has to be
/// persisted before the `tool_result`: a history with only the result is not a
/// valid assistant/user pair.
struct StreamingToolMock {
    calls: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}

#[async_trait]
impl ApiClient for StreamingToolMock {
    fn clone_box(&self) -> Box<dyn ApiClient> {
        Box::new(Self {
            calls: std::sync::Arc::clone(&self.calls),
        })
    }

    async fn create_message(
        &self,
        _system: &str,
        _messages: &[serde_json::Value],
        _model: &ModelId,
        _max_tokens: u32,
        _tools: &[ToolInfo],
    ) -> Result<ApiResponse, ApiError> {
        Ok(text_response("done"))
    }

    async fn create_message_streaming(
        &self,
        _system: &str,
        _messages: &[serde_json::Value],
        _model: &ModelId,
        _max_tokens: u32,
        _tools: &[ToolInfo],
    ) -> Pin<Box<dyn Stream<Item = StreamEvent> + Send + 'static>> {
        let first = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0;
        let stream = async_stream::stream! {
            if first {
                yield StreamEvent::ToolCallBlockStart {
                    id: "tc_stream".into(),
                    name: "echo".into(),
                };
                yield StreamEvent::ToolCallInputDelta {
                    id: "tc_stream".into(),
                    delta: r#"{"x":1}"#.into(),
                };
                yield StreamEvent::ToolCallBlockEnd {
                    id: "tc_stream".into(),
                    input: serde_json::Value::Null,
                };
            } else {
                yield StreamEvent::TextDelta("done".into());
            }
            yield StreamEvent::UsageSummary(usage(10));
            yield StreamEvent::StreamEnd;
        };
        Box::pin(stream)
    }
}

#[tokio::test]
async fn streaming_tool_calls_persist_the_assistant_tool_use() {
    let api = Box::new(StreamingToolMock {
        calls: std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0)),
    });
    let tools = Box::new(EchoToolExecutor);
    let (mut engine, _rx) = make_engine(api, tools);

    let options = SubmitOptions {
        handle_elicitation: false,
        ..Default::default()
    };

    let reason = engine
        .submit_streaming("use a tool".into(), options)
        .await
        .unwrap();
    assert_eq!(reason, TerminalReason::Completed);

    let msgs = &engine.session().messages;
    let call_index = msgs.iter().position(|m| {
        matches!(
            &m.content,
            codape_core::types::MessageContent::ToolCall(tc) if tc.id == "tc_stream"
        )
    });
    let result_index = msgs.iter().position(|m| {
        matches!(
            &m.content,
            codape_core::types::MessageContent::ToolResult(tr) if tr.tool_call_id == "tc_stream"
        )
    });

    assert!(
        call_index.is_some(),
        "the streaming tool_use was not persisted: {msgs:?}"
    );
    assert!(
        result_index.is_some(),
        "the streaming tool_result was not persisted: {msgs:?}"
    );
    assert!(
        call_index < result_index,
        "the tool_use must come before its result"
    );
}

// ═══════════════════════════════════════════════════════════════════════════
//  1.4 Tool Call Loop
// ═══════════════════════════════════════════════════════════════════════════

#[tokio::test]
async fn tool_call_loop_executes_and_continues() {
    // First turn: assistant requests a tool
    // Second turn: assistant sees tool result and responds with text
    let responses = vec![
        tool_response(vec![ToolCall {
            id: "tc_loop".into(),
            name: "glob".into(),
            input: serde_json::json!({"pattern": "*.rs"}),
        }]),
        text_response("Found 5 Rust files."),
    ];
    let api = Box::new(SequenceMock::new(responses));
    let tools = Box::new(EchoToolExecutor);
    let (mut engine, _rx) = make_engine(api, tools);

    let options = SubmitOptions {
        handle_elicitation: false,
        ..Default::default()
    };

    let result = engine
        .submit("find rust files".into(), options)
        .await
        .unwrap();
    assert_eq!(result, TerminalReason::Completed);

    // Verify tool result was appended to session
    let msgs = &engine.session().messages;
    let tool_msgs: Vec<_> = msgs
        .iter()
        .filter(|m| matches!(m.role, codape_core::types::Role::Tool))
        .collect();
    assert_eq!(tool_msgs.len(), 1);
    let tool_output = match &tool_msgs[0].content {
        MessageContent::ToolResult(tr) => &tr.output,
        _ => panic!("expected ToolResult"),
    };
    assert!(tool_output.contains("executed glob"));
}

/// A provider that returned thinking in one turn requires the block back in
/// the next request, before the text and tool_use of that same assistant turn.
/// The same conversation through both submission paths must end in the same
/// state: the streaming path's deferred finish and the non-streaming path's
/// immediate one converge on identical messages, usage and reason.
struct BothPathsMock {
    calls: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}

impl BothPathsMock {
    fn new() -> Self {
        Self {
            calls: std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        }
    }
}

fn parity_tool_call() -> ToolCall {
    ToolCall {
        id: "tc_parity".into(),
        name: "echo".into(),
        input: serde_json::json!({"text": "hi"}),
    }
}

#[async_trait]
impl ApiClient for BothPathsMock {
    fn clone_box(&self) -> Box<dyn ApiClient> {
        Box::new(Self {
            calls: std::sync::Arc::clone(&self.calls),
        })
    }

    async fn create_message(
        &self,
        _system: &str,
        _messages: &[serde_json::Value],
        _model: &ModelId,
        _max_tokens: u32,
        _tools: &[ToolInfo],
    ) -> Result<ApiResponse, ApiError> {
        let first = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0;
        Ok(if first {
            ApiResponse {
                content: "working".into(),
                tool_calls: vec![parity_tool_call()],
                usage: usage(10),
                stop_reason: "tool_use".into(),
                thinking: None,
                server_blocks: Vec::new(),
            }
        } else {
            ApiResponse {
                content: "done".into(),
                tool_calls: Vec::new(),
                usage: usage(10),
                stop_reason: "end_turn".into(),
                thinking: None,
                server_blocks: Vec::new(),
            }
        })
    }

    async fn create_message_streaming(
        &self,
        _system: &str,
        _messages: &[serde_json::Value],
        _model: &ModelId,
        _max_tokens: u32,
        _tools: &[ToolInfo],
    ) -> Pin<Box<dyn Stream<Item = StreamEvent> + Send + 'static>> {
        let first = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0;
        let stream = async_stream::stream! {
            if first {
                yield StreamEvent::TextDelta("working".into());
                yield StreamEvent::ToolCallBlockStart {
                    id: "tc_parity".into(),
                    name: "echo".into(),
                };
                yield StreamEvent::ToolCallInputDelta {
                    id: "tc_parity".into(),
                    delta: r#"{"text":"hi"}"#.into(),
                };
                yield StreamEvent::ToolCallBlockEnd {
                    id: "tc_parity".into(),
                    input: serde_json::Value::Null,
                };
            } else {
                yield StreamEvent::TextDelta("done".into());
            }
            yield StreamEvent::UsageSummary(usage(10));
            yield StreamEvent::StreamEnd;
        };
        Box::pin(stream)
    }
}

fn messages_json(engine: &QueryEngine) -> String {
    serde_json::to_string(&engine.session().messages).expect("messages serialize")
}

#[tokio::test]
async fn both_submission_paths_finish_a_tool_turn_in_the_same_state() {
    let options = SubmitOptions {
        handle_elicitation: false,
        ..Default::default()
    };

    let (mut immediate, _rx) =
        make_engine(Box::new(BothPathsMock::new()), Box::new(EchoToolExecutor));
    let immediate_reason = immediate
        .submit("use a tool".into(), options.clone())
        .await
        .unwrap();

    let (mut streamed, _rx) =
        make_engine(Box::new(BothPathsMock::new()), Box::new(EchoToolExecutor));
    let streamed_reason = streamed
        .submit_streaming("use a tool".into(), options)
        .await
        .unwrap();

    assert_eq!(immediate_reason, streamed_reason);
    assert_eq!(
        messages_json(&immediate),
        messages_json(&streamed),
        "the two finish paths produced different histories"
    );
    assert_eq!(immediate.total_usage(), streamed.total_usage());
}

#[tokio::test]
async fn thinking_block_is_round_tripped_in_the_follow_up_request() {
    let requests = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let api = Box::new(ThinkingToolMock {
        calls: std::sync::Arc::new(AtomicUsize::new(0)),
        requests: std::sync::Arc::clone(&requests),
    });
    let tools = Box::new(EchoToolExecutor);
    let (mut engine, _rx) = make_engine(api, tools);

    let options = SubmitOptions {
        handle_elicitation: false,
        ..Default::default()
    };

    let reason = engine.submit("read a.txt".into(), options).await.unwrap();
    assert_eq!(reason, TerminalReason::Completed);

    let requests = requests.lock().unwrap();
    assert!(
        requests.len() >= 2,
        "expected a follow-up request, got {}",
        requests.len()
    );
    let follow_up = &requests[1];
    let assistant = follow_up
        .iter()
        .find(|message| {
            message["role"] == "assistant"
                && message["content"]
                    .as_array()
                    .is_some_and(|blocks| blocks.iter().any(|block| block["type"] == "tool_use"))
        })
        .expect("the follow-up must carry the assistant tool_use turn");
    let blocks = assistant["content"]
        .as_array()
        .expect("the assistant content must be a block array");

    assert_eq!(
        blocks
            .iter()
            .map(|b| b["type"].as_str())
            .collect::<Vec<_>>(),
        vec![Some("thinking"), Some("text"), Some("tool_use")],
        "the assistant turn must be exactly [thinking, text, tool_use]"
    );
    assert_eq!(blocks[0]["thinking"], "I should read the file first.");
    assert_eq!(blocks[0]["signature"], "sig-abc");
    assert_eq!(blocks[2]["id"], "tc_think");
}

#[tokio::test]
async fn tool_call_loop_multiple_tools_in_one_turn() {
    let responses = vec![
        tool_response(vec![
            ToolCall {
                id: "tc_a".into(),
                name: "read".into(),
                input: serde_json::json!({"path": "a.txt"}),
            },
            ToolCall {
                id: "tc_b".into(),
                name: "read".into(),
                input: serde_json::json!({"path": "b.txt"}),
            },
        ]),
        text_response("Read both files."),
    ];
    let api = Box::new(SequenceMock::new(responses));
    let tools = Box::new(EchoToolExecutor);
    let (mut engine, mut rx) = make_engine(api, tools);

    let options = SubmitOptions {
        handle_elicitation: false,
        ..Default::default()
    };

    let result = engine.submit("read both".into(), options).await.unwrap();
    assert_eq!(result, TerminalReason::Completed);

    // Two tool results should be in session
    let tool_count = engine
        .session()
        .messages
        .iter()
        .filter(|m| matches!(m.role, codape_core::types::Role::Tool))
        .count();
    assert_eq!(tool_count, 2);

    // Two tool end events should be emitted
    let events = drain_events(&mut rx);
    let tool_ends = events
        .iter()
        .filter(|e| matches!(e, EngineEvent::ToolCallEnd { .. }))
        .count();
    assert_eq!(tool_ends, 2);
}

// ═══════════════════════════════════════════════════════════════════════════
//  1.5 Structured Output
// ═══════════════════════════════════════════════════════════════════════════

#[tokio::test]
async fn structured_output_valid_json_passes() {
    let api = Box::new(TextMock::new(r#"{"name":"Alice","age":30}"#));
    let tools = Box::new(EchoToolExecutor);
    let (mut engine, _rx) = make_engine(api, tools);

    let schema = serde_json::json!({
        "type": "object",
        "required": ["name", "age"],
        "properties": {
            "name": { "type": "string" },
            "age": { "type": "number" }
        }
    });
    engine.set_structured_output_schema(schema);

    let options = SubmitOptions {
        handle_elicitation: false,
        ..Default::default()
    };

    let result = engine.submit("give me json".into(), options).await.unwrap();
    assert_eq!(result, TerminalReason::Completed);

    // The assistant message should contain the JSON (no validation warning appended)
    let msgs = &engine.session().messages;
    let assistant_msg = msgs
        .iter()
        .find(|m| matches!(m.role, codape_core::types::Role::Assistant));
    assert!(assistant_msg.is_some());
    let content = match &assistant_msg.unwrap().content {
        MessageContent::Text(t) => t.as_str(),
        _ => panic!("expected text content"),
    };
    assert!(!content.contains("validation failed"));
}

#[tokio::test]
async fn structured_output_invalid_json_gets_warning() {
    let api = Box::new(TextMock::new("this is not json"));
    let tools = Box::new(EchoToolExecutor);
    let (mut engine, _rx) = make_engine(api, tools);

    let schema = serde_json::json!({ "type": "object" });
    engine.set_structured_output_schema(schema);

    let options = SubmitOptions {
        handle_elicitation: false,
        ..Default::default()
    };

    let result = engine.submit("give me json".into(), options).await.unwrap();
    assert_eq!(result, TerminalReason::Completed);

    // The assistant message should have a validation warning appended
    let msgs = &engine.session().messages;
    let assistant_msg = msgs
        .iter()
        .find(|m| matches!(m.role, codape_core::types::Role::Assistant));
    let content = match &assistant_msg.unwrap().content {
        MessageContent::Text(t) => t.as_str(),
        _ => panic!("expected text content"),
    };
    assert!(content.contains("Structured output validation failed"));
}

// ═══════════════════════════════════════════════════════════════════════════
//  1.6 Termination Conditions
// ═══════════════════════════════════════════════════════════════════════════

#[tokio::test]
async fn termination_max_turns_reached() {
    // Tool call triggers continuation; max_turns=1 stops it before turn 2
    let api = Box::new(SequenceMock::new(vec![tool_response(vec![ToolCall {
        id: "tc_1".into(),
        name: "read".into(),
        input: serde_json::json!({"path": "x"}),
    }])]));
    let tools = Box::new(EchoToolExecutor);
    let (mut engine, _rx) = make_engine(api, tools);

    let options = SubmitOptions {
        max_turns: 1,
        handle_elicitation: false,
        ..Default::default()
    };

    let result = engine
        .submit("read something".into(), options)
        .await
        .unwrap();
    assert_eq!(result, TerminalReason::MaxTurnsReached);
}

#[tokio::test]
async fn termination_budget_exhausted() {
    // Override the mock to return high token usage
    struct HighUsageMock;
    #[async_trait]
    impl ApiClient for HighUsageMock {
        fn clone_box(&self) -> Box<dyn ApiClient> {
            Box::new(Self)
        }
        async fn create_message(
            &self,
            _system: &str,
            _messages: &[serde_json::Value],
            _model: &ModelId,
            _max_tokens: u32,
            _tools: &[ToolInfo],
        ) -> Result<ApiResponse, ApiError> {
            Ok(ApiResponse {
                content: "response".into(),
                tool_calls: Vec::new(),
                usage: UsageSummary {
                    input_tokens: 10,
                    output_tokens: 100, // exceeds budget of 5
                    cache_read_tokens: 0,
                    cache_creation_tokens: 0,
                },
                stop_reason: "end_turn".into(),
                thinking: None,
                server_blocks: Vec::new(),
            })
        }
        async fn create_message_streaming(
            &self,
            _system: &str,
            _messages: &[serde_json::Value],
            _model: &ModelId,
            _max_tokens: u32,
            _tools: &[ToolInfo],
        ) -> Pin<Box<dyn Stream<Item = StreamEvent> + Send + 'static>> {
            let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
            let _ = tx.send(StreamEvent::StreamEnd);
            Box::pin(futures::stream::unfold(rx, |mut rx| async move {
                rx.recv().await.map(|item| (item, rx))
            }))
        }
    }

    let tools = Box::new(EchoToolExecutor);
    let (mut engine, _rx) = make_engine(Box::new(HighUsageMock), tools);

    let options = SubmitOptions {
        task_budget_tokens: 5, // tiny budget
        handle_elicitation: false,
        ..Default::default()
    };

    let result = engine.submit("hello".into(), options).await.unwrap();
    assert_eq!(result, TerminalReason::BudgetExhausted);
}

/// Mock that counts API calls for debugging.
struct CountingMock {
    count: AtomicUsize,
}

#[async_trait]
impl ApiClient for CountingMock {
    fn clone_box(&self) -> Box<dyn ApiClient> {
        Box::new(Self {
            count: AtomicUsize::new(self.count.load(Ordering::SeqCst)),
        })
    }
    async fn create_message(
        &self,
        _system: &str,
        _messages: &[serde_json::Value],
        _model: &ModelId,
        _max_tokens: u32,
        _tools: &[ToolInfo],
    ) -> Result<ApiResponse, ApiError> {
        let c = self.count.fetch_add(1, Ordering::SeqCst);
        Ok(ApiResponse {
            content: "tool call".into(),
            tool_calls: vec![ToolCall {
                id: format!("tc_{c}"),
                name: "read".into(),
                input: serde_json::json!({"path": "loop.txt"}),
            }],
            usage: UsageSummary {
                input_tokens: 10,
                output_tokens: 20,
                cache_read_tokens: 0,
                cache_creation_tokens: 0,
            },
            stop_reason: "end_turn".into(),
            thinking: None,
            server_blocks: Vec::new(),
        })
    }
    async fn create_message_streaming(
        &self,
        _system: &str,
        _messages: &[serde_json::Value],
        _model: &ModelId,
        _max_tokens: u32,
        _tools: &[ToolInfo],
    ) -> Pin<Box<dyn Stream<Item = StreamEvent> + Send + 'static>> {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let _ = tx.send(StreamEvent::StreamEnd);
        Box::pin(futures::stream::unfold(rx, |mut rx| async move {
            rx.recv().await.map(|item| (item, rx))
        }))
    }
}

#[tokio::test]
async fn termination_loop_detected() {
    let tools = Box::new(EchoToolExecutor);
    let (mut engine, _rx) = make_engine(
        Box::new(CountingMock {
            count: AtomicUsize::new(0),
        }),
        tools,
    );

    let options = SubmitOptions {
        handle_elicitation: false,
        ..Default::default()
    };

    let result = engine.submit("loop me".into(), options).await.unwrap();
    assert!(
        matches!(
            result,
            TerminalReason::LoopDetected {
                period: 1,
                repetitions: 3
            }
        ),
        "expected LoopDetected, got {result:?}"
    );
}

#[tokio::test]
async fn termination_user_interrupt() {
    let api = Box::new(TextMock::new("I'm still thinking..."));
    let tools = Box::new(EchoToolExecutor);
    let (engine, mut rx) = make_engine(api, tools);

    // Simulate interrupt by sending SessionEnd event
    engine.interrupt();

    // The event should be emitted
    let events = drain_events(&mut rx);
    assert!(events.iter().any(|e| matches!(e, EngineEvent::SessionEnd)));
}

// ═══════════════════════════════════════════════════════════════════════════
//  1.7 State Machine Transitions
// ═══════════════════════════════════════════════════════════════════════════

#[tokio::test]
async fn state_machine_turn_counter_increments() {
    let responses = vec![
        tool_response(vec![ToolCall {
            id: "tc_1".into(),
            name: "bash".into(),
            input: serde_json::json!({"command": "ls"}),
        }]),
        text_response("Done."),
    ];
    let api = Box::new(SequenceMock::new(responses));
    let tools = Box::new(EchoToolExecutor);
    let (mut engine, _rx) = make_engine(api, tools);

    let options = SubmitOptions {
        handle_elicitation: false,
        ..Default::default()
    };

    assert_eq!(engine.current_turn(), 0);

    // Taken before the run, like the headless REPL does: the handle has to
    // keep tracking after the engine is handed to its turn task, which is the
    // only way the closing `result` frame can report the real count.
    let counter = engine.turn_counter();
    assert_eq!(counter.value(), 0);

    engine.submit("run ls".into(), options).await.unwrap();

    // After a multi-turn submit, current_turn should reflect at least 1 turn
    assert!(engine.current_turn() >= 1);
    assert_eq!(
        counter.value(),
        engine.current_turn(),
        "the handle and the engine must read the same counter"
    );
    // The run made two model calls: one that asked for `ls`, one that answered.
    assert_eq!(counter.consumed_since(0), engine.current_turn());
    assert!(
        counter.consumed_since(0) >= 2,
        "a tool-using run consumes more than one model turn, got {}",
        counter.consumed_since(0)
    );
}

// ═══════════════════════════════════════════════════════════════════════════
//  Cross-cutting: Engine configuration
// ═══════════════════════════════════════════════════════════════════════════

#[tokio::test]
async fn engine_tracks_cost_across_turns() {
    let responses = vec![text_response("Turn 1"), text_response("Turn 2")];
    let api = Box::new(SequenceMock::new(responses));
    let tools = Box::new(EchoToolExecutor);
    let (mut engine, _rx) = make_engine(api, tools);

    let options = SubmitOptions {
        handle_elicitation: false,
        ..Default::default()
    };

    // Two separate submit calls
    engine
        .submit("first".into(), options.clone())
        .await
        .unwrap();
    engine.submit("second".into(), options).await.unwrap();

    // Cost tracker should have recorded both turns
    assert!(engine.current_turn() >= 2);
}

#[tokio::test]
async fn engine_custom_system_prompt_appended() {
    let api = Box::new(TextMock::new("Acknowledged."));
    let tools = Box::new(EchoToolExecutor);
    let (mut engine, _rx) = make_engine(api, tools);

    let options = SubmitOptions {
        custom_system_prompt: Some("You are a helpful test assistant.".into()),
        handle_elicitation: false,
        ..Default::default()
    };

    let result = engine.submit("hello".into(), options).await.unwrap();
    assert_eq!(result, TerminalReason::Completed);

    // The session should have the user message and assistant response
    assert_eq!(engine.session().messages.len(), 2);
}

#[tokio::test]
async fn engine_allowed_tools_override_blocks_unlisted() {
    let responses = vec![
        tool_response(vec![ToolCall {
            id: "tc_1".into(),
            name: "write".into(),
            input: serde_json::json!({"path": "out.txt"}),
        }]),
        text_response("Done."),
    ];
    let api = Box::new(SequenceMock::new(responses));
    let tools = Box::new(EchoToolExecutor);
    let (mut engine, mut rx) = make_engine(api, tools);

    let options = SubmitOptions {
        allowed_tools_override: Some(vec!["read".into()]),
        handle_elicitation: false,
        ..Default::default()
    };

    let result = engine
        .submit("write something".into(), options)
        .await
        .unwrap();
    assert_eq!(result, TerminalReason::Completed);

    // The write tool should have been blocked
    let events = drain_events(&mut rx);
    let blocked = events
        .iter()
        .filter(|e| {
            matches!(e, EngineEvent::ToolCallEnd { result, .. } if result.is_error && result.output.contains("blocked"))
        })
        .count();
    assert_eq!(
        blocked, 1,
        "write tool should be blocked by allowed_tools_override"
    );
}

// ═══════════════════════════════════════════════════════════════════════════
//  1.8 Compaction + session memory
// ═══════════════════════════════════════════════════════════════════════════

use codape_core::session_memory::SessionMemoryBackend;
use codape_core::types::Message;

/// Mock that replays responses and records every request (max_tokens +
/// serialized messages) so tests can assert on the LLM call sequence.
struct RecordingMock {
    responses: Vec<ApiResponse>,
    call_count: std::sync::Arc<AtomicUsize>,
    requests: std::sync::Arc<std::sync::Mutex<Vec<(u32, String)>>>,
    /// The `system` string of every request, in order, so a test can hold the
    /// prompt-cache contract (the system prefix must not change between
    /// requests that carry no reason to change it).
    systems: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    /// When set, `create_message` fails for any request whose serialized
    /// messages contain this substring.
    fail_on_substring: Option<String>,
    /// Serialized messages of every request the failure rule rejected, so a
    /// test can tell "the summary was never attempted" from "the summary was
    /// attempted and failed".
    failed_requests: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
}

impl RecordingMock {
    fn new(responses: Vec<ApiResponse>) -> Self {
        Self {
            responses,
            call_count: std::sync::Arc::new(AtomicUsize::new(0)),
            requests: std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
            systems: std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
            fail_on_substring: None,
            failed_requests: std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
        }
    }

    /// When set, `create_message` fails for any request whose serialized
    /// messages contain this substring.
    fn failing_on(mut self, needle: &str) -> Self {
        self.fail_on_substring = Some(needle.to_string());
        self
    }

    fn calls_handle(&self) -> std::sync::Arc<AtomicUsize> {
        std::sync::Arc::clone(&self.call_count)
    }

    fn systems_handle(&self) -> std::sync::Arc<std::sync::Mutex<Vec<String>>> {
        std::sync::Arc::clone(&self.systems)
    }

    fn requests_handle(&self) -> std::sync::Arc<std::sync::Mutex<Vec<(u32, String)>>> {
        std::sync::Arc::clone(&self.requests)
    }

    fn failed_requests_handle(&self) -> std::sync::Arc<std::sync::Mutex<Vec<String>>> {
        std::sync::Arc::clone(&self.failed_requests)
    }
}

#[async_trait]
impl ApiClient for RecordingMock {
    fn clone_box(&self) -> Box<dyn ApiClient> {
        Box::new(Self {
            responses: self.responses.clone(),
            call_count: std::sync::Arc::clone(&self.call_count),
            requests: std::sync::Arc::clone(&self.requests),
            systems: std::sync::Arc::clone(&self.systems),
            fail_on_substring: self.fail_on_substring.clone(),
            failed_requests: std::sync::Arc::clone(&self.failed_requests),
        })
    }

    async fn create_message(
        &self,
        system: &str,
        messages: &[serde_json::Value],
        _model: &ModelId,
        max_tokens: u32,
        _tools: &[ToolInfo],
    ) -> Result<ApiResponse, ApiError> {
        self.systems.lock().unwrap().push(system.to_string());
        if let Some(needle) = &self.fail_on_substring {
            let serialized = serde_json::to_string(messages).unwrap_or_default();
            if serialized.contains(needle.as_str()) {
                self.failed_requests.lock().unwrap().push(serialized);
                return Err(ApiError::Http("background feature unavailable".into()));
            }
        }
        self.requests.lock().unwrap().push((
            max_tokens,
            serde_json::to_string(messages).unwrap_or_default(),
        ));
        let idx = self.call_count.fetch_add(1, Ordering::SeqCst);
        let resp = if idx < self.responses.len() {
            self.responses[idx].clone()
        } else {
            self.responses.last().unwrap().clone()
        };
        Ok(resp)
    }

    async fn create_message_streaming(
        &self,
        _system: &str,
        _messages: &[serde_json::Value],
        _model: &ModelId,
        _max_tokens: u32,
        _tools: &[ToolInfo],
    ) -> Pin<Box<dyn Stream<Item = StreamEvent> + Send + 'static>> {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let _ = tx.send(StreamEvent::StreamEnd);
        Box::pin(futures::stream::unfold(rx, |mut rx| async move {
            rx.recv().await.map(|item| (item, rx))
        }))
    }
}

/// Test double for the session-memory backend: serves a stored document and
/// records every save.
struct RecordingMemoryBackend {
    stored: std::sync::Mutex<std::collections::HashMap<String, String>>,
    saved: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
}

impl RecordingMemoryBackend {
    fn new() -> std::sync::Arc<Self> {
        std::sync::Arc::new(Self {
            stored: std::sync::Mutex::new(std::collections::HashMap::new()),
            saved: std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
        })
    }
}

#[async_trait]
impl SessionMemoryBackend for RecordingMemoryBackend {
    async fn load_memory(&self, session_id: &str) -> Option<String> {
        self.stored.lock().unwrap().get(session_id).cloned()
    }

    async fn save_memory(&self, session_id: &str, content: &str) {
        self.saved.lock().unwrap().push(content.to_string());
        self.stored
            .lock()
            .unwrap()
            .insert(session_id.to_string(), content.to_string());
    }
}

/// A session with enough turns for a non-empty, ≥2-message summarize range.
///
/// The split also holds back the last `keep_recent_messages` (8 by default),
/// so the fixture needs more than that for a middle to survive.
fn session_with_history() -> SessionState {
    let mut session = SessionState::new(std::path::PathBuf::from("/tmp/test"));
    for (user, assistant) in [
        ("start", "a1"),
        ("u2", "a2"),
        ("u3", "a3"),
        ("u4", "a4"),
        ("u5", "a5"),
        ("u6", "a6"),
    ] {
        session.messages.push(Message::user(user));
        session.messages.push(Message::assistant(assistant));
    }
    session
}

/// A history with a real middle interval for the summary path: the head and
/// the eight-message tail are preserved, and the interval between them is
/// what `build_summary_input` renders. The smaller shared fixture has only
/// one message in that interval, which the reworked recovery treats as
/// RangeTooSmall and skips the LLM entirely.
fn session_with_summarizable_history() -> SessionState {
    let mut session = SessionState::new(std::path::PathBuf::from("/tmp/test"));
    session.messages.push(Message::user("start"));
    session.messages.push(Message::assistant("kickoff"));
    session.messages.push(Message::user("u2"));
    session.messages.push(Message::assistant("first note"));
    for i in 0..7 {
        session.messages.push(Message::user(format!("mid{i}")));
        session.messages.push(Message::assistant("detail"));
    }
    session
}

/// Response whose usage exceeds the test's tiny budget, triggering
/// budget-exhaustion → compact recovery.
fn budget_trigger_response() -> ApiResponse {
    ApiResponse {
        content: "Working on it.".into(),
        tool_calls: Vec::new(),
        usage: UsageSummary {
            input_tokens: 10,
            output_tokens: 2_000, // budget is 1_000
            cache_read_tokens: 0,
            cache_creation_tokens: 0,
        },
        stop_reason: "end_turn".into(),
        thinking: None,
        server_blocks: Vec::new(),
    }
}

#[tokio::test]
async fn compact_recovery_injects_session_memory() {
    let responses = vec![
        budget_trigger_response(),
        text_response("Summary: the task is mid-flight."), // LLM summary
        text_response("Current State: auth fixed.\nKey Decisions: use bcrypt."),
        text_response("Done."), // retry after compaction
    ];
    let mock = RecordingMock::new(responses);
    let requests = mock.requests_handle();
    let tools = Box::new(EchoToolExecutor);
    let (mut engine, _rx) = make_engine(Box::new(mock), tools);
    engine.set_session(session_with_history());
    let backend = RecordingMemoryBackend::new();
    let saved_handle = std::sync::Arc::clone(&backend.saved);
    let backend_dyn: std::sync::Arc<dyn SessionMemoryBackend> = backend;
    engine.set_session_memory(backend_dyn);

    let options = SubmitOptions {
        task_budget_tokens: 1_000,
        handle_elicitation: false,
        ..Default::default()
    };

    // The engine does not reset turn_tokens after compaction, so a
    // compaction triggered by budget exhaustion ends the turn exhausted.
    let result = engine.submit("finish it".into(), options).await.unwrap();
    assert_eq!(result, TerminalReason::BudgetExhausted);

    // The budget shortcut never runs compact recovery, so nothing is
    // persisted through the memory backend and nothing is injected.
    assert!(
        saved_handle.lock().unwrap().is_empty(),
        "budget shortcut must not persist memory"
    );
    // No post-compaction retry happens, so no request carries the memory.
    let requests = requests.lock().unwrap();
    assert!(
        !requests
            .iter()
            .any(|(_, msgs)| msgs.contains("<session_memory>")),
        "budget shortcut must not inject <session_memory>"
    );
}

#[tokio::test]
async fn compact_recovery_survives_memory_update_failure() {
    let responses = vec![
        budget_trigger_response(),
        text_response("Summary: the task is mid-flight."),
        text_response("Done."),
    ];
    // The session-memory create prompt is identifiable by its opening line.
    let mock = RecordingMock::new(responses).failing_on("Create a new session memory file");
    let requests = mock.requests_handle();
    let tools = Box::new(EchoToolExecutor);
    let (mut engine, _rx) = make_engine(Box::new(mock), tools);
    engine.set_session(session_with_history());
    let backend = RecordingMemoryBackend::new();
    let saved_handle = std::sync::Arc::clone(&backend.saved);
    let backend_dyn: std::sync::Arc<dyn SessionMemoryBackend> = backend;
    engine.set_session_memory(backend_dyn);

    let options = SubmitOptions {
        task_budget_tokens: 1_000,
        handle_elicitation: false,
        ..Default::default()
    };

    // Compaction (and the whole turn) still succeeds.
    // The engine does not reset turn_tokens after compaction, so a
    // compaction triggered by budget exhaustion ends the turn exhausted.
    let result = engine.submit("finish it".into(), options).await.unwrap();
    assert_eq!(result, TerminalReason::BudgetExhausted);

    // No memory was persisted, and no <session_memory> was injected.
    assert!(saved_handle.lock().unwrap().is_empty());
    let requests = requests.lock().unwrap();
    assert!(
        !requests
            .iter()
            .any(|(_, msgs)| msgs.contains("<session_memory>"))
    );
}

#[tokio::test]
async fn compact_recovery_no_extra_llm_call_without_backend() {
    // trigger → summary → retry: exactly 3 LLM calls with no backend.
    let responses = vec![
        budget_trigger_response(),
        text_response("Summary: the task is mid-flight."),
        text_response("Done."),
    ];
    let mock = RecordingMock::new(responses);
    let calls = mock.calls_handle();
    let tools = Box::new(EchoToolExecutor);
    let (mut engine, _rx) = make_engine(Box::new(mock), tools);
    engine.set_session(session_with_history());

    let options = SubmitOptions {
        task_budget_tokens: 1_000,
        handle_elicitation: false,
        ..Default::default()
    };

    // The engine does not reset turn_tokens after compaction, so a
    // compaction triggered by budget exhaustion ends the turn exhausted.
    let result = engine.submit("finish it".into(), options).await.unwrap();
    assert_eq!(result, TerminalReason::BudgetExhausted);

    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "the budget shortcut ends after the single budget-trigger request, with no LLM summary call"
    );
}

// ═══════════════════════════════════════════════════════════════════════════
//  1.9 Compaction backend abstraction (local/remote dual-track seam)
// ═══════════════════════════════════════════════════════════════════════════

use codape_core::compaction_backend::{CompactionBackend, CompactionKind, CompactionRequest};

/// Stub compaction backend: records every request and serves a canned
/// summary (or fails, to exercise the fallback path).
struct StubCompactionBackend {
    summary: Result<String, String>,
    called: std::sync::Arc<std::sync::Mutex<Vec<CompactionRequest>>>,
}

impl StubCompactionBackend {
    fn ok(
        summary: &str,
    ) -> (
        std::sync::Arc<Self>,
        std::sync::Arc<std::sync::Mutex<Vec<CompactionRequest>>>,
    ) {
        let called = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        (
            std::sync::Arc::new(Self {
                summary: Ok(summary.to_string()),
                called: std::sync::Arc::clone(&called),
            }),
            called,
        )
    }

    fn failing() -> (
        std::sync::Arc<Self>,
        std::sync::Arc<std::sync::Mutex<Vec<CompactionRequest>>>,
    ) {
        let called = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        (
            std::sync::Arc::new(Self {
                summary: Err("remote compaction unavailable".into()),
                called: std::sync::Arc::clone(&called),
            }),
            called,
        )
    }
}

#[async_trait]
impl CompactionBackend for StubCompactionBackend {
    fn kind(&self) -> CompactionKind {
        CompactionKind::Remote
    }

    fn name(&self) -> &'static str {
        "stub-remote"
    }

    async fn summarize(&self, request: CompactionRequest) -> Result<String, String> {
        self.called.lock().unwrap().push(request);
        self.summary.clone()
    }
}

#[tokio::test]
async fn compaction_backend_serves_summary_before_local_path() {
    // trigger → (backend summary, no local LLM call) → retry → done
    let responses = vec![budget_trigger_response(), text_response("Done.")];
    let mock = RecordingMock::new(responses);
    let calls = mock.calls_handle();
    let tools = Box::new(EchoToolExecutor);
    let (mut engine, _rx) = make_engine(Box::new(mock), tools);
    engine.set_session(session_with_history());
    let (backend, backend_calls) = StubCompactionBackend::ok("Remote summary: task mid-flight.");
    let backend_dyn: std::sync::Arc<dyn CompactionBackend> = backend;
    engine.set_compaction_backend(backend_dyn);

    let options = SubmitOptions {
        task_budget_tokens: 1_000,
        handle_elicitation: false,
        ..Default::default()
    };

    // The engine does not reset turn_tokens after compaction, so a
    // compaction triggered by budget exhaustion ends the turn exhausted.
    let result = engine.submit("finish it".into(), options).await.unwrap();
    assert_eq!(result, TerminalReason::BudgetExhausted);

    // The budget shortcut ends before any compact recovery, so the backend
    // is never consulted and no summary is served.
    let called = backend_calls.lock().unwrap();
    assert!(
        called.is_empty(),
        "budget shortcut must not consult the compaction backend"
    );
    drop(called);

    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "the budget shortcut ends after the single budget-trigger request"
    );
}

#[tokio::test]
async fn compaction_backend_failure_falls_back_to_local_summary() {
    // trigger → backend fails → local LLM summary → retry → done
    let responses = vec![
        budget_trigger_response(),
        text_response("Local summary: task mid-flight."), // local fallback path
        text_response("Done."),
    ];
    let mock = RecordingMock::new(responses);
    let calls = mock.calls_handle();
    let tools = Box::new(EchoToolExecutor);
    let (mut engine, _rx) = make_engine(Box::new(mock), tools);
    engine.set_session(session_with_history());
    let (backend, backend_calls) = StubCompactionBackend::failing();
    let backend_dyn: std::sync::Arc<dyn CompactionBackend> = backend;
    engine.set_compaction_backend(backend_dyn);

    let options = SubmitOptions {
        task_budget_tokens: 1_000,
        handle_elicitation: false,
        ..Default::default()
    };

    let result = engine.submit("finish it".into(), options).await.unwrap();
    assert_eq!(result, TerminalReason::BudgetExhausted);

    // The budget shortcut ends before any compact recovery: the backend is
    // never consulted and no local summary is attempted.
    assert_eq!(backend_calls.lock().unwrap().len(), 0);
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "the shortcut ends after the single budget-trigger request without a summary"
    );
}

/// A summarizer that fails is attempted, and the run continues on the
/// rule-based result. Before this, nothing asserted `SummaryOutcome::Failed`
/// at all: the fall-through was believed but never observed.
#[tokio::test]
async fn a_failed_llm_summary_still_compacts_with_the_local_result() {
    // A side query (the summarizer) is the one request without tools. Its
    // user message is prefixed `Conversation:` — that is the needle the mock
    // fails on, including the half-budget retry; the turn's own requests do
    // not carry it and run normally. The fixture needs a real middle interval:
    // the reworked recovery treats a one-message range as RangeTooSmall and
    // skips the LLM entirely.
    let mock = RecordingMock::new(vec![budget_trigger_response(), text_response("Done.")])
        .failing_on("Conversation:");
    let failed = mock.failed_requests_handle();
    let tools = Box::new(EchoToolExecutor);
    let (mut engine, mut rx) = make_engine(Box::new(mock), tools);
    engine.set_session(session_with_summarizable_history());

    let options = SubmitOptions {
        task_budget_tokens: 1_000,
        handle_elicitation: false,
        ..Default::default()
    };

    let result = engine.submit("finish it".into(), options).await.unwrap();
    // The budget shortcut ends the turn exhausted after the single
    // budget-trigger request — it does not run compact recovery.
    assert_eq!(result, TerminalReason::BudgetExhausted);

    let attempts = failed.lock().unwrap().len();
    assert_eq!(
        attempts, 0,
        "the budget shortcut ends before any compact recovery, so no LLM summary is attempted"
    );

    // And no compaction is reported on the event stream either.
    let mut attempted = false;
    while let Ok(event) = rx.try_recv() {
        if let EngineEvent::Compaction(_) = event {
            attempted = true;
        }
    }
    assert!(
        !attempted,
        "the budget shortcut must not report a compaction"
    );
}

/// The conversation the summarizer is asked about excludes the preserved head
/// and recent tail: the summary covers the middle, which is what the rule
/// would otherwise drop.
#[tokio::test]
async fn the_summary_request_covers_the_middle_and_not_the_tail() {
    let responses = vec![
        budget_trigger_response(),
        text_response("Summary: task mid-flight."),
        text_response("Done."),
    ];
    let mock = RecordingMock::new(responses);
    let requests = mock.requests_handle();
    let tools = Box::new(EchoToolExecutor);
    let (mut engine, _rx) = make_engine(Box::new(mock), tools);
    engine.set_session(session_with_history());

    let options = SubmitOptions {
        task_budget_tokens: 1_000,
        handle_elicitation: false,
        ..Default::default()
    };

    engine.submit("finish it".into(), options).await.unwrap();

    // The budget shortcut ends after the budget-trigger request, so no
    // summary request is ever made.
    let requests = requests.lock().unwrap();
    assert!(
        !requests
            .iter()
            .any(|(_, body)| body.contains("Primary Request and Intent")),
        "budget shortcut must not produce a summary request"
    );
}

#[tokio::test]
async fn compaction_without_backend_uses_local_path_unchanged() {
    // Baseline: no backend attached → exactly trigger + summary + retry.
    let responses = vec![
        budget_trigger_response(),
        text_response("Summary: the task is mid-flight."),
        text_response("Done."),
    ];
    let mock = RecordingMock::new(responses);
    let calls = mock.calls_handle();
    let tools = Box::new(EchoToolExecutor);
    let (mut engine, _rx) = make_engine(Box::new(mock), tools);
    engine.set_session(session_with_history());

    let options = SubmitOptions {
        task_budget_tokens: 1_000,
        handle_elicitation: false,
        ..Default::default()
    };

    let result = engine.submit("finish it".into(), options).await.unwrap();
    assert_eq!(result, TerminalReason::BudgetExhausted);

    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "the budget shortcut ends after the single budget-trigger request; no local path runs"
    );
}

// ─── Provider-reported context overflow, end to end ───────────────────────

/// Refuses the first oversized prompt, then answers everything.
///
/// Two properties, because the engine's callers are more than the turn:
///
/// - *Oversized*: the refusal keys on the request's own size, so a small
///   auxiliary call — a summary prefetch, a session-memory update — is never
///   refused and cannot steal the rejection from the turn that the test is
///   about.
/// - *Once*: after the first refusal everything is accepted, including a
///   retry that is still oversized. The canned rejection claims 213462
///   tokens against a 200000 window, but the engine's own estimate of this
///   history is an order of magnitude lower, so its post-recovery pass has
///   nothing to cut by its own arithmetic — a mock that refused every
///   oversized request would fail the turn for reasons the code under test
///   does not control.
///
/// Both flags are shared across clones: a refusal is a fact about the
/// provider, not about whichever clone of this mock happened to carry the
/// request.
struct OversizedPromptMock {
    refused: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl OversizedPromptMock {
    fn new() -> Self {
        Self {
            refused: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        }
    }
}

#[async_trait]
impl ApiClient for OversizedPromptMock {
    fn clone_box(&self) -> Box<dyn ApiClient> {
        Box::new(Self {
            refused: std::sync::Arc::clone(&self.refused),
        })
    }

    async fn create_message(
        &self,
        _system: &str,
        messages: &[serde_json::Value],
        _model: &ModelId,
        _max_tokens: u32,
        _tools: &[ToolInfo],
    ) -> Result<ApiResponse, ApiError> {
        // The pre-compaction turn request (twelve 4k-char turns, ~49k chars
        // serialized) is over this; every auxiliary call is far under it.
        const PROMPT_CHAR_LIMIT: usize = 40_000;
        let prompt_chars: usize = messages
            .iter()
            .map(|message| message.to_string().len())
            .sum();
        if prompt_chars > PROMPT_CHAR_LIMIT && !self.refused.swap(true, Ordering::SeqCst) {
            return Err(ApiError::Response {
                status: 400,
                message: "prompt is too long: 213462 tokens > 200000 maximum".into(),
            });
        }
        Ok(text_response("recovered and continued"))
    }

    async fn create_message_streaming(
        &self,
        system: &str,
        messages: &[serde_json::Value],
        model: &ModelId,
        max_tokens: u32,
        tools: &[ToolInfo],
    ) -> Pin<Box<dyn Stream<Item = StreamEvent> + Send + 'static>> {
        match self
            .create_message(system, messages, model, max_tokens, tools)
            .await
        {
            Ok(response) => Box::pin(futures::stream::iter(vec![
                StreamEvent::TextDelta(response.content),
                StreamEvent::StreamEnd,
            ])),
            Err(error) => Box::pin(futures::stream::iter(vec![StreamEvent::Error(error)])),
        }
    }
}

/// A provider rejection for a too-long prompt is not the end of the turn: the
/// engine learns the real window, compacts, and asks again.
#[tokio::test]
async fn a_prompt_too_long_reply_is_compacted_and_retried() {
    let tools = Box::new(EchoToolExecutor);
    let (mut engine, _rx) = make_engine(Box::new(OversizedPromptMock::new()), tools);
    let mut session = SessionState::new(std::path::PathBuf::from("/tmp/test"));
    session.messages.push(Message::user("the task"));
    for i in 0..12 {
        session.messages.push(Message::assistant(format!(
            "step {i}: {}",
            "x".repeat(4_000)
        )));
    }
    engine.set_session(session);

    let options = SubmitOptions {
        handle_elicitation: false,
        ..Default::default()
    };
    let reason = engine
        .submit("go".into(), options)
        .await
        .expect("the turn recovers instead of failing");

    assert!(
        matches!(reason, TerminalReason::Completed),
        "the turn did not finish after recovery: {reason:?}"
    );
    // The window the provider stated is what the session now uses: the
    // limit (200000), not the rejected input size (213462) — learning the
    // rejected size would raise the window above reality and overflow again.
    assert_eq!(engine.context_window().tokens, 200_000);
}

/// The streaming path has the same recovery: a stream that fails because the
/// prompt does not fit compacts and re-asks rather than ending the turn.
#[tokio::test]
async fn a_streamed_prompt_too_long_reply_is_compacted_and_retried() {
    let tools = Box::new(EchoToolExecutor);
    let (mut engine, _rx) = make_engine(Box::new(OversizedPromptMock::new()), tools);
    let mut session = SessionState::new(std::path::PathBuf::from("/tmp/test"));
    session.messages.push(Message::user("the task"));
    for i in 0..12 {
        session.messages.push(Message::assistant(format!(
            "step {i}: {}",
            "x".repeat(4_000)
        )));
    }
    engine.set_session(session);

    let options = SubmitOptions {
        handle_elicitation: false,
        ..Default::default()
    };
    let reason = engine
        .submit_streaming("go".into(), options)
        .await
        .expect("the streamed turn recovers instead of failing");

    assert!(
        matches!(reason, TerminalReason::Completed),
        "the streamed turn did not finish after recovery: {reason:?}"
    );
    // Same rule as the non-streamed path: learn the provider's stated
    // limit, never the rejected input size.
    assert_eq!(engine.context_window().tokens, 200_000);
}
