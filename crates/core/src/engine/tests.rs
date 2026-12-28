use super::*;
use crate::api_client::StreamEvent;
use crate::permission_engine::PermissionEngine;
use crate::permissions::{PermissionChecker, PermissionMode};

/// The handle keeps reading the engine's counter after the engine moves.
///
/// This is the shape the headless REPL depends on: it captures the handle
/// before handing the engine to the turn task, then reports the difference
/// in the closing `result` frame. Hardcoding that frame's `num_turns` to 1
/// is what made a 30-call benchmark trial report a single turn.
#[test]
fn a_turn_counter_handle_tracks_the_engine_after_the_handoff() {
    let (engine, _rx, _session) = make_test_engine();
    let counter = engine.turn_counter();
    assert_eq!(counter.value(), 0);

    // Advance the engine, as the turn task does while the caller holds
    // only the handle.
    engine
        .current_turn
        .store(4, std::sync::atomic::Ordering::SeqCst);

    assert_eq!(counter.value(), 4);
    assert_eq!(counter.consumed_since(0), 4);
    assert_eq!(counter.consumed_since(3), 1);
    // A later submit in the same session starts from where the last one
    // ended, so a baseline from the future must not underflow.
    assert_eq!(counter.consumed_since(9), 0);
}

/// A history micro compaction can actually shrink: `count` whitelisted
/// tool results, each large enough for truncation, paired with their
/// calls so the tool identity survives.
fn read_result_history(count: usize) -> Vec<Message> {
    let mut messages = vec![Message::user("read the files")];
    for i in 0..count {
        let id = format!("call-{i}");
        messages.push(Message {
            role: crate::types::Role::Assistant,
            content: crate::types::MessageContent::ToolCall(ToolCall {
                id: id.clone(),
                name: "Read".into(),
                input: serde_json::json!({"file_path": format!("src/file{i}.rs")}),
            }),
        });
        messages.push(Message::tool(ToolResult::text(id, "x".repeat(20_000))));
    }
    messages
}

fn make_test_engine() -> (
    QueryEngine,
    mpsc::UnboundedReceiver<EngineEvent>,
    SessionState,
) {
    let (tx, rx) = mpsc::unbounded_channel();
    let checker = PermissionChecker::new(PermissionMode::BypassPermissions);
    let perm_engine = PermissionEngine::new(checker);
    let session = SessionState::new(std::path::PathBuf::from("/tmp/test"));
    let api = MockApiClient;
    let mut engine = QueryEngine::new(
        Box::new(api),
        ModelId::sonnet(),
        session.clone(),
        perm_engine,
        tx,
    );
    engine.set_tool_executor(Box::new(StubOkToolExecutor));
    (engine, rx, session)
}

/// An API client scripted per call: the nth `create_message` returns the
/// nth response. The truncation-continuation tests drive two- and
/// four-call conversations through it.
struct ScriptedApiClient {
    responses: std::sync::Arc<std::sync::Mutex<Vec<ApiResponse>>>,
}

impl ScriptedApiClient {
    /// A response that looks cut off: thinking spent the whole ceiling
    /// and no tool call followed.
    fn truncated(content: &str) -> ApiResponse {
        ApiResponse {
            content: content.into(),
            tool_calls: Vec::new(),
            usage: UsageSummary {
                input_tokens: 100,
                output_tokens: 32_000,
                cache_read_tokens: 0,
                cache_creation_tokens: 0,
            },
            stop_reason: "max_tokens".into(),
            thinking: Some(crate::types::ThinkingBlock {
                thinking: "long reasoning".into(),
                signature: "sig".into(),
            }),
            server_blocks: Vec::new(),
        }
    }

    fn finished(content: &str) -> ApiResponse {
        ApiResponse {
            content: content.into(),
            tool_calls: Vec::new(),
            usage: UsageSummary {
                input_tokens: 100,
                output_tokens: 50,
                cache_read_tokens: 0,
                cache_creation_tokens: 0,
            },
            stop_reason: "end_turn".into(),
            thinking: None,
            server_blocks: Vec::new(),
        }
    }
}

#[async_trait::async_trait]
impl ApiClient for ScriptedApiClient {
    fn clone_box(&self) -> Box<dyn ApiClient> {
        Box::new(Self {
            responses: std::sync::Arc::clone(&self.responses),
        })
    }

    async fn create_message(
        &self,
        _system: &str,
        _messages: &[serde_json::Value],
        _model: &ModelId,
        _max_tokens: u32,
        _tools: &[crate::tool_executor::ToolInfo],
    ) -> Result<ApiResponse, crate::api_client::ApiError> {
        let mut responses = self
            .responses
            .lock()
            .expect("the scripted responses lock is not poisoned");
        let Some(response) = (!responses.is_empty()).then(|| responses.remove(0)) else {
            return Err(crate::api_client::ApiError::Http("script exhausted".into()));
        };
        Ok(response)
    }

    async fn create_message_streaming(
        &self,
        system: &str,
        messages: &[serde_json::Value],
        model: &ModelId,
        max_tokens: u32,
        tools: &[crate::tool_executor::ToolInfo],
    ) -> std::pin::Pin<Box<dyn futures::Stream<Item = StreamEvent> + Send + 'static>> {
        let _ = self
            .create_message(system, messages, model, max_tokens, tools)
            .await;
        Box::pin(futures::stream::iter(vec![StreamEvent::StreamEnd]))
    }
}

/// A turn whose first response was cut off at the output ceiling without
/// a tool call is not over: the engine asks the model to continue and the
/// turn completes on the continued answer. This is the shape that killed
/// a graded vf2 run at step two — the whole ceiling spent thinking, no
/// tool call, and the turn recorded as delivered.
#[tokio::test]
async fn a_truncated_no_tool_call_response_is_continued_not_final() {
    let (tx, _rx) = mpsc::unbounded_channel();
    let checker = PermissionChecker::new(PermissionMode::BypassPermissions);
    let perm_engine = PermissionEngine::new(checker);
    let session = SessionState::new(std::path::PathBuf::from("/tmp/test"));
    let api = ScriptedApiClient {
        responses: std::sync::Arc::new(std::sync::Mutex::new(vec![
            ScriptedApiClient::truncated("I should probably look at"),
            ScriptedApiClient::finished("Done: the deliverable is written."),
        ])),
    };
    let mut engine = QueryEngine::new(
        Box::new(api),
        ModelId::sonnet(),
        session.clone(),
        perm_engine,
        tx,
    );
    engine.set_tool_executor(Box::new(StubOkToolExecutor));

    let reason = engine
        .submit("do the task".into(), SubmitOptions::default())
        .await
        .expect("the continued turn completes");
    assert!(matches!(reason, TerminalReason::Completed), "{reason:?}");

    let history = &engine.session().messages;
    let text_at = |i: usize| match &history[i].content {
        crate::types::MessageContent::Text(text) => text.clone(),
        other => panic!("message {i} is not text: {other:?}"),
    };
    // user task, truncated assistant (thinking + text), continuation
    // nudge, final assistant.
    assert_eq!(history.len(), 5, "history: {history:?}");
    assert!(
        text_at(3).contains("cut off by the output limit"),
        "the continuation prompt is on the history: {history:?}"
    );
    assert!(
        text_at(4).contains("the deliverable is written"),
        "the final answer replaces the truncated one: {history:?}"
    );
}

/// The continuation is bounded: a model that fills the ceiling again and
/// again ends the turn after the cap instead of spinning.
#[tokio::test]
async fn truncation_continuations_are_bounded() {
    let (tx, _rx) = mpsc::unbounded_channel();
    let checker = PermissionChecker::new(PermissionMode::BypassPermissions);
    let perm_engine = PermissionEngine::new(checker);
    let session = SessionState::new(std::path::PathBuf::from("/tmp/test"));
    let rounds = super::turn_loop::MAX_TRUNCATION_CONTINUATIONS;
    let api = ScriptedApiClient {
        responses: std::sync::Arc::new(std::sync::Mutex::new(
            std::iter::repeat_n(ScriptedApiClient::truncated("still reasoning"), rounds + 1)
                .collect(),
        )),
    };
    let mut engine = QueryEngine::new(
        Box::new(api),
        ModelId::sonnet(),
        session.clone(),
        perm_engine,
        tx,
    );
    engine.set_tool_executor(Box::new(StubOkToolExecutor));

    let reason = engine
        .submit("do the task".into(), SubmitOptions::default())
        .await
        .expect("the bounded turn still finishes");
    // The turn ends without claiming completion: the model never acted.
    assert!(
        !matches!(reason, TerminalReason::Completed),
        "a never-acted turn must not report Completed: {reason:?}"
    );
    let history = &engine.session().messages;
    // Each round records a thinking block and a text message from the
    // truncated answer plus the nudge; the turn closes on one more
    // truncated answer with no nudge after it.
    assert_eq!(history.len(), 1 + 3 * rounds + 2, "history: {history:?}");
}

/// A mod's UI is forwarded as an engine event, but only when the hook
/// actually contributed something. An empty tree would make every
/// ordinary hook look like it wanted to draw.
#[tokio::test]
async fn a_hook_that_returns_ui_emits_mod_ui_only_when_non_empty() {
    struct UiHooks;

    #[async_trait::async_trait]
    impl HookExecutor for UiHooks {
        async fn fire_hook(
            &self,
            event_name: &str,
            _input: &str,
            _context: &HashMap<String, String>,
        ) -> HookFireResult {
            if event_name == "WithUi" {
                HookFireResult {
                    ui: vec![crate::ui_protocol::UiElement::Text {
                        text: "hello".to_string(),
                        style: crate::ui_protocol::UiStyle::Bold,
                    }],
                    ..HookFireResult::default()
                }
            } else {
                HookFireResult::default()
            }
        }
    }

    let (mut engine, mut events, _session) = make_test_engine();
    engine.set_hooks(Arc::new(UiHooks));

    let with_ui = engine.fire_hook("WithUi", "input", &HashMap::new()).await;
    let without_ui = engine
        .fire_hook("WithoutUi", "input", &HashMap::new())
        .await;

    assert_eq!(with_ui.ui.len(), 1);
    assert!(without_ui.ui.is_empty());

    let mut mod_ui = Vec::new();
    while let Ok(event) = events.try_recv() {
        if let EngineEvent::ModUi(elements) = event {
            mod_ui.push(elements);
        }
    }
    assert_eq!(mod_ui.len(), 1, "only the non-empty result may emit");
    assert_eq!(mod_ui[0], with_ui.ui);
}

/// A hook executor that records the events the engine fires and their
/// context, so tests can assert that lifecycle hooks really ran.
struct RecordingHooks {
    events: Arc<std::sync::Mutex<Vec<(String, HashMap<String, String>)>>>,
}

impl RecordingHooks {
    fn new() -> (
        Self,
        Arc<std::sync::Mutex<Vec<(String, HashMap<String, String>)>>>,
    ) {
        let events = Arc::new(std::sync::Mutex::new(Vec::new()));
        (
            Self {
                events: Arc::clone(&events),
            },
            events,
        )
    }
}

#[async_trait::async_trait]
impl HookExecutor for RecordingHooks {
    async fn fire_hook(
        &self,
        event_name: &str,
        _input: &str,
        context: &HashMap<String, String>,
    ) -> HookFireResult {
        self.events
            .lock()
            .expect("the recording hook lock is not poisoned")
            .push((event_name.to_string(), context.clone()));
        HookFireResult::default()
    }
}

fn recorded_event_names(
    events: &Arc<std::sync::Mutex<Vec<(String, HashMap<String, String>)>>>,
) -> Vec<String> {
    events
        .lock()
        .expect("the recording hook lock is not poisoned")
        .iter()
        .map(|(name, _)| name.clone())
        .collect()
}

/// A streaming client whose response consumes more than a one-token
/// budget, so the turn loop reaches its budget-exhausted exits.
struct BudgetStreamMock;

#[async_trait::async_trait]
impl ApiClient for BudgetStreamMock {
    fn clone_box(&self) -> Box<dyn ApiClient> {
        Box::new(Self)
    }

    async fn create_message(
        &self,
        _system: &str,
        _messages: &[serde_json::Value],
        _model: &ModelId,
        _max_tokens: u32,
        _tools: &[crate::tool_executor::ToolInfo],
    ) -> Result<ApiResponse, crate::api_client::ApiError> {
        Ok(ApiResponse {
            content: "budgeted answer".into(),
            tool_calls: Vec::new(),
            usage: UsageSummary {
                input_tokens: 10,
                output_tokens: 50,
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
        _tools: &[crate::tool_executor::ToolInfo],
    ) -> std::pin::Pin<Box<dyn futures::Stream<Item = StreamEvent> + Send + 'static>> {
        Box::pin(futures::stream::iter(vec![
            StreamEvent::UsageSummary(UsageSummary {
                input_tokens: 10,
                output_tokens: 50,
                cache_read_tokens: 0,
                cache_creation_tokens: 0,
            }),
            StreamEvent::StopReason("end_turn".into()),
            StreamEvent::StreamEnd,
        ]))
    }
}

/// A streaming mock that answers with one tool call and nothing else: the
/// shape that used to keep a spent-budget run alive through the compaction
/// retry loop.
struct ToolCallStreamMock;

#[async_trait::async_trait]
impl ApiClient for ToolCallStreamMock {
    fn clone_box(&self) -> Box<dyn ApiClient> {
        Box::new(Self)
    }

    async fn create_message(
        &self,
        _system: &str,
        _messages: &[serde_json::Value],
        _model: &ModelId,
        _max_tokens: u32,
        _tools: &[crate::tool_executor::ToolInfo],
    ) -> Result<ApiResponse, crate::api_client::ApiError> {
        Ok(ApiResponse {
            content: String::new(),
            tool_calls: vec![crate::types::ToolCall {
                id: "call_1".into(),
                name: "Echo".into(),
                input: serde_json::json!({}),
            }],
            usage: UsageSummary {
                input_tokens: 10,
                output_tokens: 50,
                cache_read_tokens: 0,
                cache_creation_tokens: 0,
            },
            stop_reason: "tool_use".into(),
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
        _tools: &[crate::tool_executor::ToolInfo],
    ) -> std::pin::Pin<Box<dyn futures::Stream<Item = StreamEvent> + Send + 'static>> {
        Box::pin(futures::stream::iter(vec![
            StreamEvent::ToolCallBlockStart {
                id: "call_1".into(),
                name: "Echo".into(),
            },
            StreamEvent::ToolCallInputDelta {
                id: "call_1".into(),
                delta: "{}".into(),
            },
            StreamEvent::ToolCallBlockEnd {
                id: "call_1".into(),
                input: serde_json::json!({}),
            },
            StreamEvent::UsageSummary(UsageSummary {
                input_tokens: 10,
                output_tokens: 50,
                cache_read_tokens: 0,
                cache_creation_tokens: 0,
            }),
            StreamEvent::StopReason("tool_use".into()),
            StreamEvent::StreamEnd,
        ]))
    }
}

/// Test-only tool executor that echoes back a successful result so
/// permission/elevation flow tests can observe the allow path.
struct StubOkToolExecutor;

#[async_trait::async_trait]
impl crate::tool_executor::ToolExecutor for StubOkToolExecutor {
    async fn execute(
        &self,
        tool_call_id: &str,
        tool_name: &str,
        _input: &serde_json::Value,
    ) -> crate::tool_executor::ToolDispatchOutcome {
        crate::tool_executor::ToolDispatchOutcome {
            result: ToolResult {
                tool_call_id: tool_call_id.to_string(),
                output: format!("stub ok: {tool_name}"),
                is_error: false,
                images: Vec::new(),
            },
        }
    }
}

// ─── Mock API Client ─────────────────────────────────────────────

struct MockApiClient;

#[async_trait::async_trait]
impl ApiClient for MockApiClient {
    fn clone_box(&self) -> Box<dyn ApiClient> {
        Box::new(Self)
    }

    async fn create_message(
        &self,
        _system: &str,
        _messages: &[serde_json::Value],
        _model: &ModelId,
        _max_tokens: u32,
        _tools: &[crate::tool_executor::ToolInfo],
    ) -> Result<ApiResponse, crate::api_client::ApiError> {
        Ok(ApiResponse {
            content: "Hello from the mock assistant.".into(),
            tool_calls: Vec::new(),
            usage: UsageSummary {
                input_tokens: 100,
                output_tokens: 50,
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
        _tools: &[crate::tool_executor::ToolInfo],
    ) -> std::pin::Pin<Box<dyn futures::Stream<Item = StreamEvent> + Send + 'static>> {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let _ = tx.send(StreamEvent::StreamEnd);
        Box::pin(futures::stream::unfold(rx, |mut rx| async move {
            rx.recv().await.map(|item| (item, rx))
        }))
    }
}

// ─── Provider-run tool declarations ──────────────────────────────

/// An engine whose transport can carry server tools.
#[tokio::test]
async fn server_tools_are_declared_when_the_flag_and_transport_allow() {
    let (mut engine, _rx, _session) = make_test_engine();
    engine.set_server_tools(true);
    // The mock transport says no, so nothing is declared and the flag
    // costs the request nothing.
    assert!(engine.request_tools().iter().all(|t| !t.kind.is_server()));
}

struct ServerToolTransport;

#[async_trait::async_trait]
impl ApiClient for ServerToolTransport {
    fn clone_box(&self) -> Box<dyn ApiClient> {
        Box::new(Self)
    }

    fn supports_server_tools(&self) -> bool {
        true
    }

    async fn create_message(
        &self,
        _system: &str,
        _messages: &[serde_json::Value],
        _model: &ModelId,
        _max_tokens: u32,
        _tools: &[crate::tool_executor::ToolInfo],
    ) -> Result<ApiResponse, crate::api_client::ApiError> {
        Ok(ApiResponse {
            content: String::new(),
            tool_calls: Vec::new(),
            usage: UsageSummary {
                input_tokens: 0,
                output_tokens: 0,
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
        _tools: &[crate::tool_executor::ToolInfo],
    ) -> std::pin::Pin<Box<dyn futures::Stream<Item = StreamEvent> + Send + 'static>> {
        Box::pin(futures::stream::empty())
    }
}

struct RegisteredTool;

#[async_trait::async_trait]
impl crate::tool_executor::ToolExecutor for RegisteredTool {
    fn list_tools(&self) -> Vec<crate::tool_executor::ToolInfo> {
        vec![crate::tool_executor::ToolInfo {
            name: "web_search".to_string(),
            description: "local search".to_string(),
            input_schema: serde_json::json!({"type": "object"}),
            kind: crate::tool_executor::ToolKind::Client,
        }]
    }

    async fn execute(
        &self,
        tool_call_id: &str,
        _tool_name: &str,
        _input: &serde_json::Value,
    ) -> crate::tool_executor::ToolDispatchOutcome {
        crate::tool_executor::ToolDispatchOutcome {
            result: ToolResult {
                tool_call_id: tool_call_id.to_string(),
                output: String::new(),
                is_error: false,
                images: Vec::new(),
            },
        }
    }
}

/// On a transport that carries them, the provider's declarations follow
/// the registry's tools; a registry tool with the same name wins, because
/// declaring both is a request the provider rejects.
#[tokio::test]
async fn a_supported_transport_gets_the_provider_declarations() {
    let (tx, _rx) = mpsc::unbounded_channel();
    let mut engine = QueryEngine::new(
        Box::new(ServerToolTransport),
        ModelId::sonnet(),
        SessionState::new(std::path::PathBuf::from("/tmp/test")),
        PermissionEngine::new(PermissionChecker::new(PermissionMode::BypassPermissions)),
        tx,
    );
    engine.set_server_tools(true);
    let tools = engine.request_tools();
    let declarations: Vec<serde_json::Value> =
        tools.iter().map(ToolInfo::request_declaration).collect();
    assert!(
        declarations
            .iter()
            .any(|d| d["type"] == "web_search_20260209" && d["name"] == "web_search")
    );
    assert!(
        declarations
            .iter()
            .any(|d| d["type"] == "web_fetch_20260209" && d["name"] == "web_fetch")
    );
    // Dynamic filtering is built into the `_20260209` web tools; a
    // standalone code-execution declaration would open a second
    // environment and is deliberately absent.
    assert!(
        declarations
            .iter()
            .all(|d| !d.to_string().contains("code_execution"))
    );

    engine.set_server_tools(false);
    assert!(engine.request_tools().iter().all(|t| !t.kind.is_server()));
}

/// The local search tool and the provider's declaration are one job. When
/// the registry advertises a name the provider also declares, only the
/// local one goes out.
#[tokio::test]
async fn a_registry_tool_with_the_same_name_is_not_declared_twice() {
    let (tx, _rx) = mpsc::unbounded_channel();
    let mut engine = QueryEngine::new(
        Box::new(ServerToolTransport),
        ModelId::sonnet(),
        SessionState::new(std::path::PathBuf::from("/tmp/test")),
        PermissionEngine::new(PermissionChecker::new(PermissionMode::BypassPermissions)),
        tx,
    );
    engine.set_tool_executor(Box::new(RegisteredTool));
    engine.set_server_tools(true);

    let tools = engine.request_tools();
    let web_search: Vec<&ToolInfo> = tools.iter().filter(|t| t.name == "web_search").collect();
    assert_eq!(web_search.len(), 1);
    assert!(!web_search[0].kind.is_server(), "the runnable one wins");
    assert!(
        tools
            .iter()
            .any(|t| t.name == "web_fetch" && t.kind.is_server())
    );
}

struct EmptyStreamingApiClient;

#[async_trait::async_trait]
impl ApiClient for EmptyStreamingApiClient {
    fn clone_box(&self) -> Box<dyn ApiClient> {
        Box::new(Self)
    }

    async fn create_message(
        &self,
        _system: &str,
        _messages: &[serde_json::Value],
        _model: &ModelId,
        _max_tokens: u32,
        _tools: &[crate::tool_executor::ToolInfo],
    ) -> Result<ApiResponse, crate::api_client::ApiError> {
        Ok(ApiResponse {
            content: String::new(),
            tool_calls: Vec::new(),
            usage: UsageSummary {
                input_tokens: 1,
                output_tokens: 0,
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
        _tools: &[crate::tool_executor::ToolInfo],
    ) -> std::pin::Pin<Box<dyn futures::Stream<Item = StreamEvent> + Send + 'static>> {
        Box::pin(futures::stream::iter([StreamEvent::StreamEnd]))
    }
}

#[test]
fn turn_state_user_waiting_only_on_specific_states() {
    assert!(TurnState::AwaitPermission.is_user_waiting());
    assert!(TurnState::AwaitElicitation.is_user_waiting());
    assert!(!TurnState::Initialize.is_user_waiting());
    assert!(!TurnState::StreamAssistant.is_user_waiting());
}

#[test]
fn turn_state_terminal_only_on_terminated() {
    assert!(TurnState::Terminated.is_terminal());
    assert!(!TurnState::Finalize.is_terminal());
    assert!(!TurnState::CompactRecovery.is_terminal());
}

#[test]
fn terminal_reason_display_formats() {
    assert_eq!(format!("{}", TerminalReason::Completed), "completed");
    assert_eq!(
        format!("{}", TerminalReason::Error("something broke".into())),
        "error: something broke"
    );
    assert_eq!(
        format!("{}", TerminalReason::MaxTurnsReached),
        "max turns reached"
    );
}

#[test]
fn turn_runtime_new_starts_at_initialize() {
    let budget = TokenBudget::with_defaults();
    let turn = TurnRuntime::new(budget);
    assert_eq!(turn.state, TurnState::Initialize);
    assert!(turn.messages.is_empty());
    assert!(turn.pending_tool_calls.is_empty());
    assert!(turn.pending_permission.is_none());
    assert!(turn.terminal_reason.is_none());
}

#[test]
fn turn_runtime_transition_to_works() {
    let budget = TokenBudget::with_defaults();
    let mut turn = TurnRuntime::new(budget);
    turn.transition_to(TurnState::BuildContext);
    assert_eq!(turn.state, TurnState::BuildContext);
}

/// The provider emits a search result before the text that cites it, and
/// validates the replay. The turn must therefore hold segment, block,
/// segment in that order — not the text first.
#[test]
fn server_blocks_are_replayed_in_the_order_they_arrived() {
    let (mut engine, _rx, _session) = make_test_engine();
    let mut turn = TurnRuntime::new(TokenBudget::with_defaults());

    let result = serde_json::json!({"type": "web_search_tool_result", "tool_use_id": "s1"});
    engine.push_assistant_content_with_server_blocks(
        &mut turn,
        "before after".to_string(),
        &[(7, result)],
    );

    let kinds: Vec<String> = turn
        .messages
        .iter()
        .map(|m| match &m.content {
            crate::types::MessageContent::Text(t) => t.clone(),
            crate::types::MessageContent::ServerBlock(b) => b.summary(),
            other => format!("{other:?}"),
        })
        .collect();
    assert_eq!(kinds, vec!["before ", "web search tool result", "after"]);
    assert_eq!(turn.messages.len(), engine.session().messages.len());
}

/// An offset inside a multi-byte character is clamped back to a boundary.
/// The provider is not obliged to report offsets in our terms, and a
/// panic here would lose the whole turn rather than a character of order.
#[test]
fn a_mid_character_offset_does_not_panic() {
    let (mut engine, _rx, _session) = make_test_engine();
    let mut turn = TurnRuntime::new(TokenBudget::with_defaults());

    // The é is two bytes, so offset 5 and 6 fall inside it.
    let content = "aébc".to_string();
    let block = serde_json::json!({"type": "server_tool_use", "id": "s1"});
    engine.push_assistant_content_with_server_blocks(&mut turn, content, &[(5, block)]);

    let text: String = turn
        .messages
        .iter()
        .filter_map(|m| match &m.content {
            crate::types::MessageContent::Text(t) => Some(t.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(text, "aébc", "no text is lost to the clamp");
    assert_eq!(turn.messages.len(), 2);
}

/// No blocks is the ordinary path: one message, unchanged.
#[test]
fn without_server_blocks_the_turn_is_untouched() {
    let (mut engine, _rx, _session) = make_test_engine();
    let mut turn = TurnRuntime::new(TokenBudget::with_defaults());
    engine.push_assistant_content_with_server_blocks(&mut turn, "hello".into(), &[]);
    assert_eq!(turn.messages.len(), 1);
}

#[test]
fn turn_runtime_terminate_sets_reason() {
    let budget = TokenBudget::with_defaults();
    let mut turn = TurnRuntime::new(budget);
    turn.terminate(TerminalReason::UserInterrupted);
    assert_eq!(turn.state, TurnState::Terminated);
    assert!(matches!(
        turn.terminal_reason,
        Some(TerminalReason::UserInterrupted)
    ));
}

#[test]
fn turn_runtime_reset_clears_turn_data() {
    let budget = TokenBudget::with_defaults();
    let mut turn = TurnRuntime::new(budget);
    turn.messages.push(Message::user("hello"));
    turn.pending_tool_calls.push(PendingToolCall {
        id: "tc_1".into(),
        name: "bash".into(),
        input: serde_json::json!({}),
    });
    turn.budget.record_tokens(&UsageSummary {
        input_tokens: 0,
        output_tokens: 500,
        cache_read_tokens: 0,
        cache_creation_tokens: 0,
    });

    turn.reset();

    assert_eq!(turn.state, TurnState::Initialize);
    assert!(turn.pending_tool_calls.is_empty());
    assert_eq!(turn.budget.turn_tokens, 0);
    // `turn.messages` is the per-request list, not the session history —
    // the session's messages live in `session.messages` and are re-extended
    // by `build_context`. Leaving them here duplicated the preamble, system
    // prompt and history once per turn.
    assert!(
        turn.messages.is_empty(),
        "reset must clear the per-request message list"
    );
}

/// Regression: the turn runtime is reused across the whole submit loop, so
/// a second `build_context` for the same runtime must not see the first
/// one's messages.
#[test]
fn rebuild_context_does_not_accumulate_messages() {
    let (mut engine, _rx, mut session) = make_test_engine();
    session.messages.push(Message::user("first"));

    let mut turn = TurnRuntime::new(TokenBudget::with_defaults());

    engine.build_context(&mut turn, &SubmitOptions::default());
    let after_first = turn.messages.len();

    // Same turn runtime reused for the next turn, as the submit loop does.
    turn.reset();
    engine.build_context(&mut turn, &SubmitOptions::default());
    let after_second = turn.messages.len();

    assert_eq!(
        after_first, after_second,
        "rebuilding context must be idempotent per turn, not append"
    );
}

/// A background job that ended since the last request is news on the next
/// one — and only on that one.
///
/// This is the whole contract of the sink: what the supervisor publishes
/// arrives as a system message the model reads before deciding anything,
/// and is drained so a later turn does not repeat it.
#[test]
fn a_settled_job_is_announced_once_on_the_next_request() {
    let (mut engine, _rx, mut session) = make_test_engine();
    session.messages.push(Message::user("start the server"));

    let mut record = crate::job_record::JobRecord::new(
        "shell-42",
        crate::job_record::JobKind::Shell,
        "npm run dev",
        "/tmp/test",
        Some("sess_a"),
        0,
    );
    record.settle(crate::job_record::JobState::Done, 5, Some(0), None);
    engine
        .settled_jobs()
        .push(crate::job_record::settled_notice(&record));

    let mut turn = TurnRuntime::new(TokenBudget::with_defaults());
    engine.build_context(&mut turn, &SubmitOptions::default());

    let notices: Vec<String> = turn
        .messages
        .iter()
        .filter(|m| matches!(m.role, crate::types::Role::System))
        .filter_map(|m| match &m.content {
            crate::types::MessageContent::Text(text) => Some(text.clone()),
            _ => None,
        })
        .filter(|text| text.contains("shell-42"))
        .collect();
    assert_eq!(notices.len(), 1, "one request, one notice: {notices:?}");
    assert!(notices[0].contains("do not poll or sleep"), "{notices:?}");

    // The next request must not repeat it: a notice is about an event, and
    // the event already arrived.
    turn.reset();
    engine.build_context(&mut turn, &SubmitOptions::default());
    assert!(
        !turn
            .messages
            .iter()
            .filter_map(|m| match &m.content {
                crate::types::MessageContent::Text(text) => Some(text.clone()),
                _ => None,
            })
            .any(|text| text.contains("shell-42")),
        "the notice was delivered twice"
    );
}

/// The working-tree snapshot is the last system message.
///
/// The request builder joins every system message into one `system` string
/// and then, in the Anthropic client, splits that string at
/// [`PromptCompiler::SYSTEM_CONTEXT_MARKER`] so the cache breakpoint lands
/// on the stable text ahead of the snapshot. That split only excludes the
/// snapshot if the marker is genuinely last: anything stable pushed *after*
/// it would land in the uncached block instead, and stability would be
/// lost from the other side. This pins the placement the split depends on.
///
/// It used to sit second — `assemble` folded it into the prompt it returns,
/// and `build_context` pushes that *before* the caller's own system
/// messages. Measured on the wire, the snapshot was at byte 53 of a
/// 7 394-byte system string with ~7.2 KB of stable instructions after it.
#[test]
fn the_working_tree_snapshot_is_the_last_system_message() {
    // A real repository, because the snapshot comes from git: a fixed
    // path such as `make_test_engine`'s `/tmp/test` is not a repository,
    // so the compiler emits no snapshot and the ordering would go
    // untested.
    let repo = tempfile::tempdir().unwrap();
    let git = |args: &[&str]| {
        assert!(
            std::process::Command::new("git")
                .args(args)
                .current_dir(repo.path())
                .status()
                .unwrap()
                .success(),
            "git {args:?} failed, so there is no repository to snapshot"
        );
    };
    git(&["init", "-q"]);
    // An untracked file, so `git status --short` reports something and
    // the snapshot is non-empty on the first turn too.
    std::fs::write(repo.path().join("work-in-progress.rs"), "// edited\n").unwrap();

    let (mut engine, _rx, mut session) = make_test_engine();
    engine.session.cwd = repo.path().to_path_buf();
    session.messages.push(Message::user("hello"));
    let mut turn = TurnRuntime::new(TokenBudget::with_defaults());
    let options = SubmitOptions {
        custom_system_prompt: Some("BASE INSTRUCTIONS".to_string()),
        ..SubmitOptions::default()
    };

    engine.build_context(&mut turn, &options);

    let system: Vec<String> = turn
        .messages
        .iter()
        .filter(|m| matches!(m.role, crate::types::Role::System))
        .filter_map(|m| match &m.content {
            crate::types::MessageContent::Text(text) => Some(text.clone()),
            _ => None,
        })
        .collect();
    let last = system.last().expect("at least one system message");
    assert!(
        last.starts_with(PromptCompiler::SYSTEM_CONTEXT_MARKER),
        "the snapshot must be the last system message, not {last:.80}"
    );
    assert!(
        last.contains("work-in-progress.rs"),
        "the last system message must be the working-tree snapshot: {last:?}"
    );
    assert!(
        !system[0].contains("work-in-progress.rs"),
        "the snapshot must not sit in the stable prompt: {:?}",
        system[0]
    );

    // The property the cache depends on: everything before the snapshot is
    // byte-identical to what the next turn sends.
    let stable_prefix = system[..system.len() - 1].join("\n\n");
    turn.reset();
    engine.build_context(&mut turn, &options);
    let rebuilt: Vec<String> = turn
        .messages
        .iter()
        .filter(|m| matches!(m.role, crate::types::Role::System))
        .filter_map(|m| match &m.content {
            crate::types::MessageContent::Text(text) => Some(text.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(
        rebuilt[..rebuilt.len() - 1].join("\n\n"),
        stable_prefix,
        "the cached prefix changed between turns"
    );
}

#[test]
fn fallback_is_used_only_for_model_unavailability() {
    let primary = ModelId("claude-opus-4-6".into());
    let fallback = ModelId("claude-haiku-4-5-20251001".into());

    assert_eq!(
        fallback_after_model_error(
            &primary,
            Some(&fallback),
            "404 model_not_found: claude-opus-4-6"
        )
        .map(|model| model.0),
        Some(fallback.0.clone())
    );
    assert!(
        fallback_after_model_error(&primary, Some(&fallback), "connection reset by peer").is_none(),
        "a transport error is not evidence the model is unavailable"
    );
    assert!(fallback_after_model_error(&primary, Some(&primary), "model_not_found").is_none());
    assert!(fallback_after_model_error(&primary, None, "model_not_found").is_none());
}

/// The engine retries the same request exactly once when the primary model
/// is unavailable, then continues on the fallback.
#[tokio::test]
async fn unavailable_primary_retries_once_with_the_fallback_model() {
    struct FallbackMock {
        primary: String,
        models: Arc<std::sync::Mutex<Vec<String>>>,
    }

    #[async_trait::async_trait]
    impl ApiClient for FallbackMock {
        fn clone_box(&self) -> Box<dyn ApiClient> {
            Box::new(Self {
                primary: self.primary.clone(),
                models: Arc::clone(&self.models),
            })
        }

        async fn create_message(
            &self,
            _system: &str,
            _messages: &[serde_json::Value],
            model: &ModelId,
            _max_tokens: u32,
            _tools: &[crate::tool_executor::ToolInfo],
        ) -> Result<ApiResponse, crate::api_client::ApiError> {
            self.models
                .lock()
                .expect("the request log lock is not poisoned")
                .push(model.0.clone());
            if model.0 == self.primary {
                Err(crate::api_client::ApiError::InvalidModel(
                    "model_not_found".into(),
                ))
            } else {
                Ok(ApiResponse {
                    content: "fallback answer".into(),
                    tool_calls: Vec::new(),
                    usage: UsageSummary {
                        input_tokens: 10,
                        output_tokens: 5,
                        cache_read_tokens: 0,
                        cache_creation_tokens: 0,
                    },
                    stop_reason: "end_turn".into(),
                    thinking: None,
                    server_blocks: Vec::new(),
                })
            }
        }

        async fn create_message_streaming(
            &self,
            _system: &str,
            _messages: &[serde_json::Value],
            _model: &ModelId,
            _max_tokens: u32,
            _tools: &[crate::tool_executor::ToolInfo],
        ) -> std::pin::Pin<Box<dyn futures::Stream<Item = StreamEvent> + Send + 'static>> {
            Box::pin(futures::stream::iter(vec![StreamEvent::StreamEnd]))
        }
    }

    let models = Arc::new(std::sync::Mutex::new(Vec::new()));
    let (tx, _rx) = mpsc::unbounded_channel();
    let checker = PermissionChecker::new(PermissionMode::BypassPermissions);
    let permission_engine = PermissionEngine::new(checker);
    let session = SessionState::new(std::path::PathBuf::from("/tmp/test"));
    let mut engine = QueryEngine::new(
        Box::new(FallbackMock {
            primary: "primary-model".into(),
            models: Arc::clone(&models),
        }),
        ModelId("primary-model".into()),
        session,
        permission_engine,
        tx,
    );
    engine.set_tool_executor(Box::new(StubOkToolExecutor));
    engine.set_fallback_model(Some(ModelId("fallback-model".into())));

    let options = SubmitOptions {
        handle_elicitation: false,
        ..SubmitOptions::default()
    };
    let result = engine.submit("hello".into(), options).await;
    assert!(
        matches!(result, Ok(TerminalReason::Completed)),
        "expected the fallback response to complete the turn, got {result:?}"
    );
    assert_eq!(
        *models.lock().expect("the request log lock is not poisoned"),
        vec!["primary-model".to_string(), "fallback-model".to_string()],
        "the request is retried once, with the fallback"
    );
    assert_eq!(engine.model().0, "fallback-model");
}

#[test]
fn submit_options_defaults_are_sane() {
    let opts = SubmitOptions::default();
    assert_eq!(opts.max_turns, 0);
    assert_eq!(opts.max_budget_usd, 0.0);
    assert!(opts.json_schema.is_none());
    assert!(opts.custom_system_prompt.is_none());
    assert!(opts.handle_elicitation);
}

/// `coordinator_mode` installs a `CoordinatorState` on the session engine;
/// the engine's per-turn advance then moves the phase. Without an
/// installed coordinator nothing runs, which is what made the flag inert.
#[tokio::test]
async fn coordinator_advances_a_phase_per_turn_when_installed() {
    let (mut engine, _rx, _session) = make_test_engine();
    assert!(
        engine.coordinator().is_none(),
        "no coordinator is installed by default"
    );

    let mut coordinator = crate::coordinator::CoordinatorState::new();
    coordinator.start();
    engine.set_coordinator(coordinator);

    let reason = engine
        .submit("hello".into(), SubmitOptions::default())
        .await
        .expect("the mock turn completes");
    assert!(matches!(reason, TerminalReason::Completed), "{reason:?}");

    let coordinator = engine
        .coordinator()
        .expect("the coordinator stays installed after the turn");
    assert_eq!(
        coordinator.current_phase,
        crate::coordinator::CoordinatorPhase::Synthesis,
        "one completed turn advances Research → Synthesis"
    );
    assert_eq!(coordinator.phases_completed(), 1);
}

#[test]
fn history_snip_setter_toggles_the_compact_config() {
    let (mut engine, _rx, _session) = make_test_engine();
    assert!(!engine.history_snip(), "snip preference is off by default");
    engine.set_history_snip(true);
    assert!(engine.history_snip());
    engine.set_history_snip(false);
    assert!(!engine.history_snip());
}

#[test]
fn build_context_loads_session_messages() {
    let (engine, _rx, _session) = make_test_engine();
    // Verify that session() returns a reference to the session
    let session = engine.session();
    assert!(session.messages.is_empty());
    // New sessions start with no messages, build_context would copy them
}

#[tokio::test]
async fn send_request_returns_mock_response() {
    let (mut engine, _rx, _session) = make_test_engine();
    let budget = TokenBudget::with_defaults();
    let mut turn = TurnRuntime::new(budget);
    turn.messages.push(Message::user("hello"));
    let opts = SubmitOptions::default();

    let result = engine.send_request(&turn, &opts).await;
    assert!(result.is_ok());
    let resp = result.unwrap();
    assert!(!resp.content.is_empty());
    assert!(resp.usage.output_tokens > 0);
}

/// An interrupt stops the work rather than only announcing itself. The
/// engine used to emit an event nothing listened for, so the turn ran to
/// completion while the caller believed it had stopped.
/// A model that interrupts the engine while it is answering — which is
/// when a person actually presses Ctrl+C.
struct InterruptingMock {
    handle: InterruptHandle,
    calls: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}

#[async_trait::async_trait]
impl ApiClient for InterruptingMock {
    fn clone_box(&self) -> Box<dyn ApiClient> {
        Box::new(Self {
            handle: self.handle.clone(),
            calls: std::sync::Arc::clone(&self.calls),
        })
    }

    async fn create_message(
        &self,
        _system: &str,
        _messages: &[serde_json::Value],
        _model: &ModelId,
        _max_tokens: u32,
        _tools: &[crate::tool_executor::ToolInfo],
    ) -> Result<ApiResponse, crate::api_client::ApiError> {
        self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        // The interrupt lands while the model is answering.
        self.handle.interrupt();
        Ok(ApiResponse {
            content: "a first answer".into(),
            tool_calls: Vec::new(),
            usage: UsageSummary {
                input_tokens: 10,
                output_tokens: 5,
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
        system: &str,
        messages: &[serde_json::Value],
        model: &ModelId,
        max_tokens: u32,
        tools: &[crate::tool_executor::ToolInfo],
    ) -> std::pin::Pin<
        Box<dyn futures::Stream<Item = crate::api_client::StreamEvent> + Send + 'static>,
    > {
        let response = self
            .create_message(system, messages, model, max_tokens, tools)
            .await
            .expect("the interrupting mock answers");
        Box::pin(futures::stream::iter(vec![
            crate::api_client::StreamEvent::TextDelta(response.content),
            crate::api_client::StreamEvent::StopReason(response.stop_reason),
            crate::api_client::StreamEvent::StreamEnd,
        ]))
    }
}

/// A truncated answer ends the turn as `TokenLimitStop` — on both paths.
/// The streaming path lost this: it passed a hardcoded `"end_turn"` as the
/// stop reason and never checked for truncation, so a response the model
/// ran out of room for looked exactly like a finished turn.
#[tokio::test]
async fn a_truncated_answer_stops_the_turn_on_the_streaming_path() {
    /// Answers, and says it ran out of room.
    struct TruncatingMock;

    #[async_trait::async_trait]
    impl ApiClient for TruncatingMock {
        fn clone_box(&self) -> Box<dyn ApiClient> {
            Box::new(Self)
        }

        async fn create_message(
            &self,
            _system: &str,
            _messages: &[serde_json::Value],
            _model: &ModelId,
            _max_tokens: u32,
            _tools: &[crate::tool_executor::ToolInfo],
        ) -> Result<ApiResponse, crate::api_client::ApiError> {
            Ok(ApiResponse {
                content: "a half-finished ans".into(),
                tool_calls: Vec::new(),
                usage: UsageSummary {
                    input_tokens: 10,
                    output_tokens: 5,
                    cache_read_tokens: 0,
                    cache_creation_tokens: 0,
                },
                stop_reason: "max_tokens".into(),
                thinking: None,
                server_blocks: Vec::new(),
            })
        }

        async fn create_message_streaming(
            &self,
            system: &str,
            messages: &[serde_json::Value],
            model: &ModelId,
            max_tokens: u32,
            tools: &[crate::tool_executor::ToolInfo],
        ) -> std::pin::Pin<
            Box<dyn futures::Stream<Item = crate::api_client::StreamEvent> + Send + 'static>,
        > {
            let response = self
                .create_message(system, messages, model, max_tokens, tools)
                .await
                .expect("the mock answers");
            Box::pin(futures::stream::iter(vec![
                crate::api_client::StreamEvent::TextDelta(response.content),
                crate::api_client::StreamEvent::StopReason(response.stop_reason),
                crate::api_client::StreamEvent::StreamEnd,
            ]))
        }
    }

    let (tx, _rx) = mpsc::unbounded_channel();
    let session = SessionState::new(std::path::PathBuf::from("/tmp/test"));
    let checker = PermissionChecker::new(PermissionMode::BypassPermissions);
    let mut engine = QueryEngine::new(
        Box::new(TruncatingMock),
        ModelId::sonnet(),
        session,
        PermissionEngine::new(checker),
        tx,
    );

    let streamed = engine
        .submit_streaming("write something long".into(), SubmitOptions::default())
        .await
        .unwrap();
    assert!(
        matches!(streamed, TerminalReason::TokenLimitStop { produced: true }),
        "streaming reported {streamed:?}"
    );

    // And the blocking path agrees, which is the property that was lost.
    let blocked = engine
        .submit("write something long".into(), SubmitOptions::default())
        .await
        .unwrap();
    assert!(
        matches!(blocked, TerminalReason::TokenLimitStop { produced: true }),
        "blocking reported {blocked:?}"
    );
}

/// A stream that dies mid-answer reports the answer as incomplete, not as
/// a finished one.
///
/// The fail-open path keeps the partial text, which is right, but it has no
/// provider stop reason to report and fills in `end_turn`. Before this the
/// turn then closed as `Completed`: a reader was handed 60 % of an answer
/// with nothing saying so.
#[tokio::test]
async fn a_stream_that_dies_mid_answer_reports_an_incomplete_answer() {
    /// Answers half of it, then the connection drops for good.
    struct SeveredMock;

    fn severed() -> crate::api_client::ApiError {
        crate::api_client::ApiError::Response {
            status: 500,
            message: "connection reset mid-body".into(),
        }
    }

    #[async_trait::async_trait]
    impl ApiClient for SeveredMock {
        fn clone_box(&self) -> Box<dyn ApiClient> {
            Box::new(Self)
        }

        async fn create_message(
            &self,
            _system: &str,
            _messages: &[serde_json::Value],
            _model: &ModelId,
            _max_tokens: u32,
            _tools: &[crate::tool_executor::ToolInfo],
        ) -> Result<ApiResponse, crate::api_client::ApiError> {
            // The non-streaming recovery must not rescue this: the point
            // is what the streaming path reports on its own.
            Err(severed())
        }

        async fn create_message_streaming(
            &self,
            _system: &str,
            _messages: &[serde_json::Value],
            _model: &ModelId,
            _max_tokens: u32,
            _tools: &[crate::tool_executor::ToolInfo],
        ) -> std::pin::Pin<
            Box<dyn futures::Stream<Item = crate::api_client::StreamEvent> + Send + 'static>,
        > {
            // 500 is not retryable, so the stream gives up on the first
            // attempt and fail-open returns what it has.
            Box::pin(futures::stream::iter(vec![
                crate::api_client::StreamEvent::TextDelta("the first half".into()),
                crate::api_client::StreamEvent::Error(severed()),
            ]))
        }
    }

    let (tx, _rx) = mpsc::unbounded_channel();
    let session = SessionState::new(std::path::PathBuf::from("/tmp/test"));
    let checker = PermissionChecker::new(PermissionMode::BypassPermissions);
    let mut engine = QueryEngine::new(
        Box::new(SeveredMock),
        ModelId::sonnet(),
        session,
        PermissionEngine::new(checker),
        tx,
    );

    let reason = engine
        .submit_streaming("explain something".into(), SubmitOptions::default())
        .await
        .unwrap();
    assert!(
        matches!(reason, TerminalReason::IncompleteAnswer { .. }),
        "a severed stream reported {reason:?}"
    );
    // The text that did arrive is kept: throwing it away would lose work
    // the run already paid for.
    let text = engine
        .session()
        .messages
        .iter()
        .filter_map(|message| match &message.content {
            crate::types::MessageContent::Text(text) => Some(text.as_str()),
            _ => None,
        })
        .collect::<String>();
    assert!(
        text.contains("the first half"),
        "the partial answer was dropped: {text:?}"
    );
}

/// Providers spell "cut off" two ways; both count.
#[test]
fn a_cut_off_answer_is_recognised_whichever_way_it_is_spelled() {
    assert!(stop_reason_eq("max_tokens", "max_tokens"));
    assert!(stop_reason_eq("length", "max_tokens"));
    assert!(!stop_reason_eq("end_turn", "max_tokens"));
    assert!(!stop_reason_eq("", "max_tokens"));

    assert!(matches!(
        QueryEngine::reason_for("max_tokens", true),
        TerminalReason::TokenLimitStop { produced: true }
    ));
    assert!(matches!(
        QueryEngine::reason_for("length", true),
        TerminalReason::TokenLimitStop { produced: true }
    ));
    assert!(matches!(
        QueryEngine::reason_for("end_turn", true),
        TerminalReason::Completed
    ));
}

/// A turn that spent its whole ceiling thinking is not a truncated answer.
///
/// Both arrive as `max_tokens`; only one of them produced something. The
/// reason carried this bit nowhere before, so a headless run that emitted
/// nothing exited looking like a task with an answer that was merely cut
/// short.
#[test]
fn a_cut_off_turn_reports_whether_it_produced_anything() {
    assert!(matches!(
        QueryEngine::reason_for("max_tokens", true),
        TerminalReason::TokenLimitStop { produced: true }
    ));
    assert!(matches!(
        QueryEngine::reason_for("max_tokens", false),
        TerminalReason::TokenLimitStop { produced: false }
    ));
    // The bit means nothing for any other stop reason.
    assert!(matches!(
        QueryEngine::reason_for("end_turn", false),
        TerminalReason::Completed
    ));
    assert!(matches!(
        QueryEngine::reason_for("pause_turn", false),
        TerminalReason::Resume
    ));
}

#[test]
fn only_text_or_a_tool_call_counts_as_output() {
    assert!(!produced_output("", 0));
    assert!(!produced_output("   \n\t ", 0));
    assert!(produced_output("an answer", 0));
    assert!(produced_output("", 1));
    assert!(produced_output("an answer", 2));
}

/// A no-op turn is only worth re-asking when the request can carry a
/// larger ceiling. The default configuration never can, which is what
/// keeps behaviour byte-identical unless somebody asked for more room.
#[test]
fn a_retry_ceiling_needs_room_the_request_does_not_have() {
    use crate::types::{ContextWindowSource, ResolvedContextWindow};

    let known = |tokens| ResolvedContextWindow::new(tokens, ContextWindowSource::Env);

    // A 20 000-token input on a 64 000 window leaves 44 000, but only
    // half the window (32 000) is a ceiling compaction can recover from,
    // so a doubling from 8 192 stops there.
    assert_eq!(retry_ceiling(8_192, 20_000, known(64_000)), Some(16_384));
    assert_eq!(retry_ceiling(20_000, 20_000, known(64_000)), Some(32_000));
    // The static clamp: nothing crosses half the window even with all of
    // it free.
    assert_eq!(retry_ceiling(20_000, 0, known(64_000)), Some(32_000));

    // The default engine ceiling against a full half-window is the
    // configuration a DeepSeek session actually runs: no room to grow, so
    // nothing is retried and the turn reports the no-op it was.
    assert_eq!(retry_ceiling(32_768, 40_000, known(64_000)), None);

    // A window nobody established is not evidence of room.
    assert_eq!(retry_ceiling(32_768, 1_000, known(0)), None);
    assert_eq!(
        retry_ceiling(
            32_768,
            1_000,
            ResolvedContextWindow::new(64_000, ContextWindowSource::Unknown)
        ),
        None
    );

    // The candidate is never the same number twice: re-asking at an
    // unchanged ceiling spends the same budget the same way.
    assert_eq!(retry_ceiling(u32::MAX, 0, known(200_000)), None);
    // Room for only a token or two is not worth a request.
    assert_eq!(retry_ceiling(31_999, 1_000, known(64_000)), Some(32_000));
    assert_eq!(retry_ceiling(32_768, 1_000, known(64_000)), None);
}

/// The model table's `deepseek-v4` entry is load-bearing, not cosmetic: it
/// is what lets a reasoning model that spent its whole ceiling thinking be
/// re-asked with a larger one.
///
/// `retry_ceiling` refuses a guessed window outright, so while
/// `deepseek-v4.1-flash` was absent from the table a turn that produced
/// nothing could not retry at all — the window was `Unknown` at 32 000
/// tokens, the compaction line was half that, and the run ended as
/// `error_no_output`. Two Terminal-Bench trials ended exactly that way
/// (`biped-contact-dynamics`, `ks-solver-cpp`), burning 100 576 and
/// 131 196 output tokens on turns with no text and no tool call.
///
/// The whole chain is asserted here rather than the number alone, because
/// the number was never the point: a table hit must come back `Table`, and
/// only a non-guess source lets the ceiling through.
#[test]
fn a_model_in_the_table_can_recover_from_an_empty_answer() {
    use crate::types::{
        ContextWindowResolver, ContextWindowSource, ResolvedContextWindow, UNKNOWN_CONTEXT_WINDOW,
    };

    // No overrides attached: this is the resolution a run gets from the
    // table alone, which is the case the entry fixes.
    let window = ContextWindowResolver::default().resolve_detailed("deepseek-v4.1-flash");
    assert_eq!(window.tokens, 1_000_000);
    assert_eq!(window.source, ContextWindowSource::Table);

    // The default 32 768-token engine ceiling, doubled against 1M of room.
    assert_eq!(retry_ceiling(32_768, 40_000, window), Some(65_536));
    // With nothing in the context yet the ceiling still stops at half the
    // window, which 1M makes no obstacle.
    assert_eq!(retry_ceiling(32_768, 0, window), Some(65_536));

    // The control: the guess the entry replaced. Same numbers, same
    // request, no retry — the branch the two trials died in.
    let guessed = ResolvedContextWindow::new(UNKNOWN_CONTEXT_WINDOW, ContextWindowSource::Unknown);
    assert_eq!(retry_ceiling(32_768, 40_000, guessed), None);
}

/// The coq-block-bound branch, now reachable.
///
/// That trial died with `error_no_output` after a thinking-only answer, and the
/// cause was upstream of the engine: the model id was `z-ai/glm-5.3-flash`, the
/// router namespace kept it off the context-window table, the resolution came back
/// `Unknown`, and [`retry_ceiling`] refuses to raise a ceiling it considers a guess
/// — so an answer that had only ever thought ended the turn instead of being asked
/// again with room. Resolving the same id through the `glm-5` family entry is the
/// fix; the paired Claude Code arm passed the same task on the same gateway and
/// model, so the deeper ceiling was reachable, not the limit.
#[test]
fn a_gateway_namespaced_model_can_still_raise_its_own_ceiling() {
    use crate::types::{
        ContextWindowResolver, ContextWindowSource, ResolvedContextWindow, UNKNOWN_CONTEXT_WINDOW,
    };

    let window = ContextWindowResolver::default().resolve_detailed("z-ai/glm-5.3-flash");
    assert_eq!(window.source, ContextWindowSource::Table);
    assert_eq!(window.tokens, 200_000);
    assert_eq!(retry_ceiling(32_768, 40_000, window), Some(65_536));

    // The state the trial actually ran in, kept as the control: a guessed window
    // offers no ceiling, and that is what turned one empty answer into a failure.
    let guessed = ResolvedContextWindow::new(UNKNOWN_CONTEXT_WINDOW, ContextWindowSource::Unknown);
    assert_eq!(retry_ceiling(32_768, 40_000, guessed), None);
}

/// A provider outage ends the turn as `ApiUnavailable`, whatever the
/// message says. The turn loop used to decide by reading the message —
/// `e.starts_with("The AI service is temporarily unavailable")` — so the
/// two halves of the engine were joined by a sentence.
#[tokio::test]
async fn an_unreachable_provider_is_reported_as_temporarily_unavailable() {
    /// Fails every request the way no network does.
    struct UnreachableMock;

    #[async_trait::async_trait]
    impl ApiClient for UnreachableMock {
        fn clone_box(&self) -> Box<dyn ApiClient> {
            Box::new(Self)
        }

        async fn create_message(
            &self,
            _system: &str,
            _messages: &[serde_json::Value],
            _model: &ModelId,
            _max_tokens: u32,
            _tools: &[crate::tool_executor::ToolInfo],
        ) -> Result<ApiResponse, crate::api_client::ApiError> {
            Err(crate::api_client::ApiError::Transport {
                kind: crate::api_client::TransportError::Connect,
                class: crate::api_client::ErrorClass::Connection,
                // Deliberately not the sentence the loop used to look for.
                message: "the far side is not answering".to_string(),
            })
        }

        async fn create_message_streaming(
            &self,
            system: &str,
            messages: &[serde_json::Value],
            model: &ModelId,
            max_tokens: u32,
            tools: &[crate::tool_executor::ToolInfo],
        ) -> std::pin::Pin<
            Box<dyn futures::Stream<Item = crate::api_client::StreamEvent> + Send + 'static>,
        > {
            match self
                .create_message(system, messages, model, max_tokens, tools)
                .await
            {
                Ok(response) => Box::pin(futures::stream::iter(vec![
                    crate::api_client::StreamEvent::TextDelta(response.content),
                    crate::api_client::StreamEvent::StreamEnd,
                ])),
                Err(error) => Box::pin(futures::stream::iter(vec![
                    crate::api_client::StreamEvent::Error(error),
                ])),
            }
        }
    }

    let (tx, _rx) = mpsc::unbounded_channel();
    let session = SessionState::new(std::path::PathBuf::from("/tmp/test"));
    let checker = PermissionChecker::new(PermissionMode::BypassPermissions);
    let mut engine = QueryEngine::new(
        Box::new(UnreachableMock),
        ModelId::sonnet(),
        session,
        PermissionEngine::new(checker),
        tx,
    );

    let reason = engine
        .submit("say something".into(), SubmitOptions::default())
        .await
        .unwrap();

    assert!(
        matches!(reason, TerminalReason::ApiUnavailable { .. }),
        "an unreachable provider came back as {reason:?}"
    );
}

/// An engine with the supplied API client and a hook executor that records
/// lifecycle events.
fn engine_with_recording_hooks(api: Box<dyn ApiClient>) -> (QueryEngine, RecordedEvents) {
    let (tx, _rx) = mpsc::unbounded_channel();
    let checker = PermissionChecker::new(PermissionMode::BypassPermissions);
    let mut engine = QueryEngine::new(
        api,
        ModelId::sonnet(),
        SessionState::new(std::path::PathBuf::from("/tmp/test")),
        PermissionEngine::new(checker),
        tx,
    );
    engine.set_tool_executor(Box::new(StubOkToolExecutor));
    let (hooks, recorded) = RecordingHooks::new();
    engine.set_hooks(Arc::new(hooks));
    (engine, recorded)
}

/// Both hooks the closing path owns must have run, with the reason the
/// turn closed.
fn assert_closing_hooks_ran(recorded: &RecordedEvents, stop_reason: &str) {
    let events = recorded
        .lock()
        .expect("the recording hook lock is not poisoned");
    let stop = events
        .iter()
        .find(|(name, _)| name == hook_events::STOP)
        .unwrap_or_else(|| panic!("the Stop hook did not fire: {events:?}"));
    let turn_end = events
        .iter()
        .find(|(name, _)| name == hook_events::TURN_END)
        .unwrap_or_else(|| panic!("the TurnEnd hook did not fire: {events:?}"));
    assert_eq!(
        stop.1.get("stop_reason").map(String::as_str),
        Some(stop_reason),
        "Stop saw the wrong stop reason: {events:?}"
    );
    assert_eq!(
        turn_end.1.get("stop_reason").map(String::as_str),
        Some(stop_reason),
        "TurnEnd saw the wrong stop reason: {events:?}"
    );
}

/// A fatal request error used to return straight out of `submit`, past the
/// Stop/TurnEnd hooks and the cost and loop bookkeeping.
#[tokio::test]
async fn a_fatal_error_runs_stop_and_turn_end_hooks() {
    struct FatalMock;

    fn failure() -> crate::api_client::ApiError {
        crate::api_client::ApiError::Response {
            status: 400,
            message: "messages: field required".into(),
        }
    }

    #[async_trait::async_trait]
    impl ApiClient for FatalMock {
        fn clone_box(&self) -> Box<dyn ApiClient> {
            Box::new(Self)
        }

        async fn create_message(
            &self,
            _system: &str,
            _messages: &[serde_json::Value],
            _model: &ModelId,
            _max_tokens: u32,
            _tools: &[crate::tool_executor::ToolInfo],
        ) -> Result<ApiResponse, crate::api_client::ApiError> {
            Err(failure())
        }

        async fn create_message_streaming(
            &self,
            _system: &str,
            _messages: &[serde_json::Value],
            _model: &ModelId,
            _max_tokens: u32,
            _tools: &[crate::tool_executor::ToolInfo],
        ) -> std::pin::Pin<Box<dyn futures::Stream<Item = StreamEvent> + Send + 'static>> {
            Box::pin(futures::stream::iter(vec![StreamEvent::Error(failure())]))
        }
    }

    let (mut engine, recorded) = engine_with_recording_hooks(Box::new(FatalMock));
    let outcome = engine
        .submit("hello".into(), SubmitOptions::default())
        .await;

    assert!(
        outcome.is_err(),
        "a fatal error was reported as: {outcome:?}"
    );
    assert_closing_hooks_ran(&recorded, "error");
}

/// An unavailable provider is still an error the caller may recover from,
/// but the turn it ended closes like any other.
#[tokio::test]
async fn an_api_unavailable_error_runs_stop_and_turn_end_hooks() {
    struct UnavailableMock;

    fn failure() -> crate::api_client::ApiError {
        crate::api_client::ApiError::RetryExhausted {
            attempts: 3,
            last_error_message: "connection refused".into(),
        }
    }

    #[async_trait::async_trait]
    impl ApiClient for UnavailableMock {
        fn clone_box(&self) -> Box<dyn ApiClient> {
            Box::new(Self)
        }

        async fn create_message(
            &self,
            _system: &str,
            _messages: &[serde_json::Value],
            _model: &ModelId,
            _max_tokens: u32,
            _tools: &[crate::tool_executor::ToolInfo],
        ) -> Result<ApiResponse, crate::api_client::ApiError> {
            Err(failure())
        }

        async fn create_message_streaming(
            &self,
            _system: &str,
            _messages: &[serde_json::Value],
            _model: &ModelId,
            _max_tokens: u32,
            _tools: &[crate::tool_executor::ToolInfo],
        ) -> std::pin::Pin<Box<dyn futures::Stream<Item = StreamEvent> + Send + 'static>> {
            Box::pin(futures::stream::iter(vec![StreamEvent::Error(failure())]))
        }
    }

    let (mut engine, recorded) = engine_with_recording_hooks(Box::new(UnavailableMock));
    let reason = engine
        .submit("hello".into(), SubmitOptions::default())
        .await
        .expect("provider unavailability remains a recoverable outcome");

    assert!(
        matches!(reason, TerminalReason::ApiUnavailable { .. }),
        "an unavailable provider came back as {reason:?}"
    );
    assert_closing_hooks_ran(&recorded, "api_unavailable");

    // The user is told the provider is unavailable, and the Notification
    // hook runs with the message that was shown.
    let events = recorded
        .lock()
        .expect("the recording hook lock is not poisoned");
    let notification = events
        .iter()
        .find(|(name, _)| name == hook_events::NOTIFICATION)
        .unwrap_or_else(|| panic!("the Notification hook did not fire: {events:?}"));
    assert!(
        notification
            .1
            .get("notification")
            .is_some_and(|message| message.contains("temporarily unavailable")),
        "the Notification hook saw the wrong message: {notification:?}"
    );
}

/// And a failure that is ours is not dressed up as a provider outage.
#[tokio::test]
async fn a_bad_request_is_not_reported_as_a_provider_outage() {
    struct RejectingMock;

    #[async_trait::async_trait]
    impl ApiClient for RejectingMock {
        fn clone_box(&self) -> Box<dyn ApiClient> {
            Box::new(Self)
        }

        async fn create_message(
            &self,
            _system: &str,
            _messages: &[serde_json::Value],
            _model: &ModelId,
            _max_tokens: u32,
            _tools: &[crate::tool_executor::ToolInfo],
        ) -> Result<ApiResponse, crate::api_client::ApiError> {
            Err(crate::api_client::ApiError::Response {
                status: 400,
                message: "messages: field required".to_string(),
            })
        }

        async fn create_message_streaming(
            &self,
            system: &str,
            messages: &[serde_json::Value],
            model: &ModelId,
            max_tokens: u32,
            tools: &[crate::tool_executor::ToolInfo],
        ) -> std::pin::Pin<
            Box<dyn futures::Stream<Item = crate::api_client::StreamEvent> + Send + 'static>,
        > {
            match self
                .create_message(system, messages, model, max_tokens, tools)
                .await
            {
                Ok(response) => Box::pin(futures::stream::iter(vec![
                    crate::api_client::StreamEvent::TextDelta(response.content),
                    crate::api_client::StreamEvent::StreamEnd,
                ])),
                Err(error) => Box::pin(futures::stream::iter(vec![
                    crate::api_client::StreamEvent::Error(error),
                ])),
            }
        }
    }

    let (tx, _rx) = mpsc::unbounded_channel();
    let session = SessionState::new(std::path::PathBuf::from("/tmp/test"));
    let checker = PermissionChecker::new(PermissionMode::BypassPermissions);
    let mut engine = QueryEngine::new(
        Box::new(RejectingMock),
        ModelId::sonnet(),
        session,
        PermissionEngine::new(checker),
        tx,
    );

    let outcome = engine
        .submit("say something".into(), SubmitOptions::default())
        .await;

    assert!(
        outcome.is_err(),
        "a bad request was reported as recoverable: {outcome:?}"
    );
}

#[test]
fn a_turn_error_says_which_kind_it_is() {
    let unavailable = TurnError::ApiUnavailable {
        message: "later".into(),
    };
    assert!(matches!(
        unavailable.terminal_reason(),
        TerminalReason::ApiUnavailable { .. }
    ));
    assert_eq!(unavailable.message(), "later");

    let fatal = TurnError::Fatal {
        message: "our bug".into(),
    };
    assert!(matches!(fatal.terminal_reason(), TerminalReason::Error(_)));
    // A plain message from the engine's own layers is fatal.
    assert!(matches!(
        TurnError::from("tool failed".to_string()),
        TurnError::Fatal { .. }
    ));
}

/// The transition graph describes what a turn does: every step of a real
/// turn is a legal move.
#[test]
fn the_legal_transitions_are_the_ones_a_turn_makes() {
    use TurnState as S;

    // The happy path, in order, twice round the tool loop.
    let path = [
        S::Initialize,
        S::BuildContext,
        S::RunPreSubmitHooks,
        S::StartRequest,
        S::StreamAssistant,
        S::ExecuteTools,
        S::ApplyToolResults,
        S::EvaluateContinuation,
        S::CompactRecovery,
        S::StartRequest,
        S::StreamAssistant,
        S::EvaluateContinuation,
        S::StopHooks,
        S::Finalize,
        S::Terminated,
    ];
    for pair in path.windows(2) {
        assert!(
            pair[0].can_transition_to(pair[1]),
            "{} → {} is not allowed",
            pair[0].as_str(),
            pair[1].as_str()
        );
    }

    // Waiting for a decision is a detour, not a dead end.
    assert!(S::ExecuteTools.can_transition_to(S::AwaitPermission));
    assert!(S::AwaitPermission.can_transition_to(S::ExecuteTools));
    assert!(S::StartRequest.can_transition_to(S::AwaitElicitation));
    assert!(S::AwaitElicitation.can_transition_to(S::StreamAssistant));

    // A turn can always end.
    for state in [
        S::BuildContext,
        S::StartRequest,
        S::StreamAssistant,
        S::ExecuteTools,
        S::AwaitPermission,
        S::AwaitElicitation,
        S::ApplyToolResults,
        S::EvaluateContinuation,
        S::CompactRecovery,
        S::StopHooks,
        S::Finalize,
    ] {
        assert!(
            state.can_transition_to(S::Terminated),
            "{} cannot end",
            state.as_str()
        );
    }
}

/// The graph is checked against a turn that really ran, not against a path
/// written by hand to match it.
#[tokio::test]
async fn a_real_turn_only_makes_legal_moves() {
    struct ToolThenText {
        calls: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    }

    #[async_trait::async_trait]
    impl ApiClient for ToolThenText {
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
            _tools: &[crate::tool_executor::ToolInfo],
        ) -> Result<ApiResponse, crate::api_client::ApiError> {
            let call = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(ApiResponse {
                content: if call == 0 {
                    String::new()
                } else {
                    "done".into()
                },
                tool_calls: if call == 0 {
                    vec![crate::types::ToolCall {
                        id: "tc_1".into(),
                        name: "bash".into(),
                        input: serde_json::json!({"command": "true"}),
                    }]
                } else {
                    Vec::new()
                },
                usage: UsageSummary {
                    input_tokens: 10,
                    output_tokens: 5,
                    cache_read_tokens: 0,
                    cache_creation_tokens: 0,
                },
                stop_reason: if call == 0 { "tool_use" } else { "end_turn" }.into(),
                thinking: None,
                server_blocks: Vec::new(),
            })
        }

        async fn create_message_streaming(
            &self,
            system: &str,
            messages: &[serde_json::Value],
            model: &ModelId,
            max_tokens: u32,
            tools: &[crate::tool_executor::ToolInfo],
        ) -> std::pin::Pin<
            Box<dyn futures::Stream<Item = crate::api_client::StreamEvent> + Send + 'static>,
        > {
            let response = self
                .create_message(system, messages, model, max_tokens, tools)
                .await
                .expect("the mock answers");
            let mut events = Vec::new();
            if !response.content.is_empty() {
                events.push(crate::api_client::StreamEvent::TextDelta(
                    response.content.clone(),
                ));
            }
            events.push(crate::api_client::StreamEvent::StopReason(
                response.stop_reason.clone(),
            ));
            for call in &response.tool_calls {
                events.insert(
                    0,
                    crate::api_client::StreamEvent::ToolCallBlockStart {
                        id: call.id.clone(),
                        name: call.name.clone(),
                    },
                );
                events.insert(
                    1,
                    crate::api_client::StreamEvent::ToolCallBlockEnd {
                        id: call.id.clone(),
                        input: call.input.clone(),
                    },
                );
            }
            events.push(crate::api_client::StreamEvent::StreamEnd);
            Box::pin(futures::stream::iter(events))
        }
    }

    let (tx, _rx) = mpsc::unbounded_channel();
    let session = SessionState::new(std::path::PathBuf::from("/tmp/test"));
    let checker = PermissionChecker::new(PermissionMode::BypassPermissions);
    let mut engine = QueryEngine::new(
        Box::new(ToolThenText {
            calls: std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        }),
        ModelId::sonnet(),
        session,
        PermissionEngine::new(checker),
        tx,
    );

    let _ = take_recorded_transitions();
    engine
        .submit_streaming("run something".into(), SubmitOptions::default())
        .await
        .unwrap();

    let recorded = take_recorded_transitions();
    assert!(recorded.len() > 5, "the turn barely moved: {recorded:?}");
    for (from, to) in &recorded {
        assert!(
            from.can_transition_to(*to),
            "a real turn went {} → {}, which the graph refuses",
            from.as_str(),
            to.as_str()
        );
    }
}

/// A budget-exhausted streaming turn terminates directly: no compaction
/// recovery. The old path retried the request after an existing answer
/// and — on the tool path — degraded the context every turn without ever
/// stopping, because compaction shrinks the input history and the budget
/// counts only output tokens. The `CompactRecovery` edges the graph still
/// has belong to the context-overflow path, which `budget_spent_turn`
/// exercises.
#[tokio::test]
async fn a_budget_spent_turn_terminates_without_compaction_recovery() {
    let (tx, _rx) = mpsc::unbounded_channel();
    let session = SessionState::new(std::path::PathBuf::from("/tmp/test"));
    let checker = PermissionChecker::new(PermissionMode::BypassPermissions);
    let mut engine = QueryEngine::new(
        Box::new(BudgetStreamMock),
        ModelId::sonnet(),
        session,
        PermissionEngine::new(checker),
        tx,
    );

    let mut budget = TokenBudget::with_defaults();
    budget.thresholds.max_tokens_per_session = 1;
    let mut turn = TurnRuntime::new(budget);

    let _ = take_recorded_transitions();
    let reason = engine
        .execute_turn_streaming(&mut turn, &SubmitOptions::default(), 1)
        .await
        .unwrap();
    assert_eq!(reason, TerminalReason::BudgetExhausted);

    let recorded = take_recorded_transitions();
    assert!(
        !recorded
            .iter()
            .any(|(from, _)| matches!(from, TurnState::CompactRecovery)),
        "a spent budget must not enter compaction recovery: {recorded:?}"
    );
    assert!(
        recorded
            .iter()
            .any(|(_, to)| matches!(to, TurnState::StopHooks)),
        "the turn never entered the stop hooks: {recorded:?}"
    );
    for (from, to) in &recorded {
        assert!(
            from.can_transition_to(*to),
            "a real turn went {} → {}, which the graph refuses",
            from.as_str(),
            to.as_str()
        );
    }
}

/// An interrupt that arrives after a tool call has streamed in but before
/// the stream ends must not run the tool. The call is finalized on the
/// way out of the loop, and the old path executed it right there — a
/// person pressing Ctrl+C over a proposed `Bash` call watched it run
/// anyway. It stays deferred, where the same interrupt check records it
/// as an interrupted result without side effects.
#[tokio::test]
async fn an_interrupt_stops_a_streamed_tool_call_from_running() {
    struct InterruptStreamMock {
        gate: Arc<tokio::sync::Notify>,
    }

    #[async_trait::async_trait]
    impl ApiClient for InterruptStreamMock {
        fn clone_box(&self) -> Box<dyn ApiClient> {
            Box::new(Self {
                gate: Arc::clone(&self.gate),
            })
        }

        async fn create_message(
            &self,
            _system: &str,
            _messages: &[serde_json::Value],
            _model: &ModelId,
            _max_tokens: u32,
            _tools: &[crate::tool_executor::ToolInfo],
        ) -> Result<ApiResponse, crate::api_client::ApiError> {
            Err(crate::api_client::ApiError::Http(
                "not used in this test".into(),
            ))
        }

        async fn create_message_streaming(
            &self,
            _system: &str,
            _messages: &[serde_json::Value],
            _model: &ModelId,
            _max_tokens: u32,
            _tools: &[crate::tool_executor::ToolInfo],
        ) -> std::pin::Pin<Box<dyn futures::Stream<Item = StreamEvent> + Send + 'static>> {
            // A complete tool call block, then a hold: the interrupt is
            // set while the stream is parked here, and the next event
            // (the end) trips the loop's interrupt check.
            let gate = Arc::clone(&self.gate);
            Box::pin(futures::stream::unfold(0_u8, move |state| {
                let gate = Arc::clone(&gate);
                async move {
                    match state {
                        0 => Some((
                            StreamEvent::ToolCallBlockStart {
                                id: "call_i".into(),
                                name: "Echo".into(),
                            },
                            1_u8,
                        )),
                        1 => Some((
                            StreamEvent::ToolCallInputDelta {
                                id: "call_i".into(),
                                delta: "{}".into(),
                            },
                            2_u8,
                        )),
                        // The block never completes: the assembler
                        // holds it as pending, the stream parks here,
                        // and the interrupt is set while parked. The end
                        // that follows trips the loop's interrupt check,
                        // so the pending call is only ever seen by the
                        // post-loop finalize — the path the fix keeps
                        // from executing it.
                        2 => {
                            gate.notified().await;
                            Some((StreamEvent::StreamEnd, 3_u8))
                        }
                        _ => None,
                    }
                }
            }))
        }
    }

    let gate = Arc::new(tokio::sync::Notify::new());
    let (tx, mut rx) = mpsc::unbounded_channel();
    let session = SessionState::new(std::path::PathBuf::from("/tmp/test"));
    let checker = PermissionChecker::new(PermissionMode::BypassPermissions);
    let mut engine = QueryEngine::new(
        Box::new(InterruptStreamMock {
            gate: Arc::clone(&gate),
        }),
        ModelId::sonnet(),
        session,
        PermissionEngine::new(checker),
        tx,
    );
    engine.set_tool_executor(Box::new(StubOkToolExecutor));
    engine.set_streaming_tool_execution(true);
    let handle = engine.interrupt_handle();

    let run = tokio::spawn(async move {
        let reason = engine
            .submit_streaming("read then interrupt".into(), SubmitOptions::default())
            .await
            .unwrap();
        // The deferred executor records the interrupt on the call instead
        // of running it; the result lands in the session history.
        let recorded =
            engine
                .session()
                .messages
                .iter()
                .rev()
                .find_map(|message| match &message.content {
                    crate::types::MessageContent::ToolResult(result) => Some(result.output.clone()),
                    _ => None,
                });
        (reason, recorded)
    });

    // Let the stream deliver the tool-call block and park on the gate.
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    handle.interrupt();
    gate.notify_one();

    let (reason, recorded) = run.await.unwrap();
    // The call never executed: no `ToolCallStart` for it, and no
    // `ToolCallEnd` carrying the executor's output.
    let mut started = 0;
    let mut ended: Vec<String> = Vec::new();
    while let Ok(event) = rx.try_recv() {
        match event {
            EngineEvent::ToolCallStart { .. } => started += 1,
            EngineEvent::ToolCallEnd { result, .. } => ended.push(result.output),
            _ => {}
        }
    }
    assert_eq!(started, 0, "an interrupted call must not start");
    assert!(
        ended.iter().all(|output| !output.contains("stub ok")),
        "the executor never ran: {ended:?}"
    );
    assert_eq!(
        recorded.as_deref(),
        Some("the turn was interrupted"),
        "the call is recorded as interrupted, not run"
    );
    assert!(
        matches!(
            reason,
            TerminalReason::UserInterrupted | TerminalReason::Completed
        ),
        "{reason:?}"
    );
}

/// A model that keeps calling tools on a spent budget cannot keep the run
/// alive: the stop happens at the continuation check, after the first
/// turn, and the stop hooks still run.
#[tokio::test]
async fn a_tool_loop_on_a_spent_budget_terminates() {
    let (tx, _rx) = mpsc::unbounded_channel();
    let session = SessionState::new(std::path::PathBuf::from("/tmp/test"));
    let checker = PermissionChecker::new(PermissionMode::BypassPermissions);
    let mut engine = QueryEngine::new(
        Box::new(ToolCallStreamMock),
        ModelId::sonnet(),
        session,
        PermissionEngine::new(checker),
        tx,
    );
    engine.set_tool_executor(Box::new(StubOkToolExecutor));

    let options = SubmitOptions {
        task_budget_tokens: 1,
        ..SubmitOptions::default()
    };
    let reason = engine
        .submit_streaming("keep calling tools".into(), options)
        .await
        .unwrap();

    assert_eq!(reason, TerminalReason::BudgetExhausted);
    // One turn's worth of history: prompt, assistant tool_use, tool
    // result — not a loop that ran to `max_turns`.
    assert!(
        engine.session().messages.len() <= 4,
        "the loop ran on: {:?}",
        engine.session().messages.len()
    );
}

/// The dollar ceiling stops the run on its own, priced at the model's
/// real rates — not through the output-token conversion that outran it by
/// an order of magnitude and could not stop the loop at all.
#[tokio::test]
async fn a_dollar_budget_stops_the_run_and_zero_disables_it() {
    // First: a run with no configured ceiling completes normally.
    let (mut engine, _rx, _session) = make_test_engine();
    let reason = engine
        .submit("plain question".into(), SubmitOptions::default())
        .await
        .unwrap();
    assert_eq!(reason, TerminalReason::Completed);

    // Then the same spend with a ceiling below it stops the next turn.
    let (mut engine, _rx, _session) = make_test_engine();
    let options = SubmitOptions {
        max_budget_usd: 0.000_000_1,
        ..SubmitOptions::default()
    };
    let reason = engine
        .submit("plain question".into(), options)
        .await
        .unwrap();
    assert_eq!(reason, TerminalReason::BudgetExhausted);
}

/// Ending a turn on a spent budget does not resend the request after the
/// answer is already in the history — the old retry produced two
/// consecutive assistant messages and billed the turn twice.
#[tokio::test]
async fn a_budget_exhausted_answer_leaves_one_assistant_message() {
    let (mut engine, _rx, _session) = make_test_engine();
    engine.compact_config.max_recovery_retries = 3;

    let options = SubmitOptions {
        task_budget_tokens: 1,
        ..SubmitOptions::default()
    };
    let reason = engine
        .submit("plain question".into(), options)
        .await
        .unwrap();

    assert_eq!(reason, TerminalReason::BudgetExhausted);
    let messages = &engine.session().messages;
    for pair in messages.windows(2) {
        assert!(
            !(matches!(pair[0].role, crate::types::Role::Assistant)
                && matches!(pair[1].role, crate::types::Role::Assistant)),
            "two consecutive assistant messages: the turn re-sent after answering"
        );
    }
}

/// A budget-exhausted turn still runs the Stop and TurnEnd hooks: it used
/// to return straight out of the loop, past every closing step.
#[tokio::test]
async fn a_budget_exhausted_turn_runs_stop_and_turn_end_hooks() {
    let (mut engine, _rx, _session) = make_test_engine();
    let (hooks, recorded) = RecordingHooks::new();
    engine.set_hooks(Arc::new(hooks));
    // No recovery budget, so the turn takes the direct budget exit.
    engine.compact_config.max_recovery_retries = 0;

    let mut budget = TokenBudget::with_defaults();
    budget.thresholds.max_tokens_per_session = 1;
    let mut turn = TurnRuntime::new(budget);

    let reason = engine
        .execute_turn(&mut turn, &SubmitOptions::default(), 1)
        .await
        .unwrap();

    assert_eq!(reason, TerminalReason::BudgetExhausted);
    let names = recorded_event_names(&recorded);
    assert!(
        names.iter().any(|name| name == hook_events::STOP),
        "the Stop hook did not fire: {names:?}"
    );
    assert!(
        names.iter().any(|name| name == hook_events::TURN_END),
        "the TurnEnd hook did not fire: {names:?}"
    );
    assert!(matches!(turn.state, TurnState::Terminated));
    assert_eq!(turn.terminal_reason, Some(TerminalReason::BudgetExhausted));
}

/// The streaming path's post-recovery over-budget exit closes through the
/// same hooks as a normal end of turn.
#[tokio::test]
async fn a_budget_exhausted_streaming_turn_runs_stop_and_turn_end_hooks() {
    let (tx, _rx) = mpsc::unbounded_channel();
    let session = SessionState::new(std::path::PathBuf::from("/tmp/test"));
    let checker = PermissionChecker::new(PermissionMode::BypassPermissions);
    let mut engine = QueryEngine::new(
        Box::new(BudgetStreamMock),
        ModelId::sonnet(),
        session,
        PermissionEngine::new(checker),
        tx,
    );
    let (hooks, recorded) = RecordingHooks::new();
    engine.set_hooks(Arc::new(hooks));

    let mut budget = TokenBudget::with_defaults();
    budget.thresholds.max_tokens_per_session = 1;
    let mut turn = TurnRuntime::new(budget);

    let reason = engine
        .execute_turn_streaming(&mut turn, &SubmitOptions::default(), 1)
        .await
        .unwrap();

    assert_eq!(reason, TerminalReason::BudgetExhausted);
    let names = recorded_event_names(&recorded);
    assert!(
        names.iter().any(|name| name == hook_events::STOP),
        "the Stop hook did not fire: {names:?}"
    );
    assert!(
        names.iter().any(|name| name == hook_events::TURN_END),
        "the TurnEnd hook did not fire: {names:?}"
    );
    assert_eq!(turn.terminal_reason, Some(TerminalReason::BudgetExhausted));
}

/// A paused compaction still closes the turn through the hooks, from
/// `CompactRecovery` (an edge the graph did not have). The budget is what
/// ended the turn, so that is the reason reported; compaction's own
/// message is not the turn's story.
#[tokio::test]
async fn a_recovery_failure_runs_stop_and_turn_end_hooks() {
    let (mut engine, _rx, _session) = make_test_engine();
    let (hooks, recorded) = RecordingHooks::new();
    engine.set_hooks(Arc::new(hooks));

    let mut budget = TokenBudget::with_defaults();
    budget.thresholds.max_tokens_per_session = 1;
    let mut turn = TurnRuntime::new(budget);
    turn.compact_failures = engine.compact_config.max_consecutive_failures;

    let reason = engine
        .execute_turn(&mut turn, &SubmitOptions::default(), 1)
        .await
        .unwrap();

    assert_eq!(reason, TerminalReason::BudgetExhausted, "{reason:?}");
    let names = recorded_event_names(&recorded);
    assert!(
        names.iter().any(|name| name == hook_events::STOP),
        "the Stop hook did not fire: {names:?}"
    );
    assert!(
        names.iter().any(|name| name == hook_events::TURN_END),
        "the TurnEnd hook did not fire: {names:?}"
    );
}

/// The exact graph, state by state.
///
/// Written as the whole set rather than a few `assert!(!...)` lines: a
/// spot check passes whether the graph is right or merely missing an
/// entry, which is how `evaluate_continuation → stop_hooks` went unnoticed
/// until a real turn was recorded.
#[test]
fn the_legal_moves_are_exactly_these() {
    use TurnState as S;

    let expected: &[(S, &[S])] = &[
        (S::Initialize, &[S::BuildContext, S::Terminated]),
        (S::BuildContext, &[S::RunPreSubmitHooks, S::Terminated]),
        (
            S::RunPreSubmitHooks,
            &[S::StartRequest, S::CompactRecovery, S::Terminated],
        ),
        (
            S::StartRequest,
            &[
                S::StreamAssistant,
                S::AwaitElicitation,
                S::StopHooks,
                S::Terminated,
            ],
        ),
        (
            S::StreamAssistant,
            &[
                S::ExecuteTools,
                S::EvaluateContinuation,
                S::AwaitElicitation,
                // The provider refused the request as too large: the one
                // recovery not decided by this turn's own accounting.
                S::CompactRecovery,
                S::Terminated,
            ],
        ),
        (
            S::ExecuteTools,
            &[S::ApplyToolResults, S::AwaitPermission, S::Terminated],
        ),
        (
            S::AwaitPermission,
            &[S::ExecuteTools, S::ApplyToolResults, S::Terminated],
        ),
        (
            S::AwaitElicitation,
            &[S::StreamAssistant, S::StartRequest, S::Terminated],
        ),
        (
            S::ApplyToolResults,
            &[S::EvaluateContinuation, S::Terminated],
        ),
        (
            S::EvaluateContinuation,
            &[S::CompactRecovery, S::StopHooks, S::Terminated],
        ),
        (
            S::CompactRecovery,
            &[S::StartRequest, S::StopHooks, S::Finalize, S::Terminated],
        ),
        (S::StopHooks, &[S::Finalize, S::Terminated]),
        (S::Finalize, &[S::Terminated]),
        (S::Terminated, &[S::Terminated]),
    ];

    let all = [
        S::Initialize,
        S::BuildContext,
        S::RunPreSubmitHooks,
        S::StartRequest,
        S::StreamAssistant,
        S::ExecuteTools,
        S::AwaitPermission,
        S::AwaitElicitation,
        S::ApplyToolResults,
        S::EvaluateContinuation,
        S::CompactRecovery,
        S::StopHooks,
        S::Finalize,
        S::Terminated,
    ];

    for (from, allowed) in expected {
        for to in all {
            assert_eq!(
                from.can_transition_to(to),
                allowed.contains(&to),
                "{} → {} should be {}",
                from.as_str(),
                to.as_str(),
                if allowed.contains(&to) {
                    "allowed"
                } else {
                    "refused"
                }
            );
        }
    }
}

#[test]
fn an_illegal_transition_is_reported_and_does_not_stop_the_turn() {
    let budget = TokenBudget::with_defaults();
    let mut turn = TurnRuntime::new(budget);

    // Nothing legitimate goes straight from a fresh turn to the end.
    assert!(!turn.state.can_transition_to(TurnState::Finalize));
    turn.transition_to(TurnState::Finalize);

    // It moved, and the turn is not poisoned by the report.
    assert!(matches!(turn.state, TurnState::Finalize));
    turn.transition_to(TurnState::Terminated);
    assert!(matches!(turn.state, TurnState::Terminated));
}

/// `interrupt()` sets the flag the turn loop reads, not only the event.
/// The event is what a UI listens for; the flag is what stops the work.
#[tokio::test]
async fn interrupting_the_engine_sets_the_flag_it_reads() {
    let (engine, _rx, _session) = make_test_engine();
    assert!(!engine.interrupt_handle().is_interrupted());

    engine.interrupt();

    assert!(engine.interrupt_handle().is_interrupted());
}

/// A poll whose answer keeps changing is progress, not a loop.
///
/// Waiting for a long install is done by asking the same question
/// repeatedly — `sleep 55; tail -3 install.log` — and the answer moves on
/// each time as the download progresses. The detector already knew that
/// (`from_tool_call_and_result`), but the engine never handed it the
/// answers: `close_turn` reads results from `turn.messages`, and the
/// streaming path wrote them only to `session.messages`. Every turn's
/// fingerprint was therefore built from its calls alone, and three
/// identical-looking polls ended the run.
#[tokio::test]
async fn polling_a_changing_answer_is_not_treated_as_a_loop() {
    /// Answers with a poll call whose result differs every time, then
    /// finishes.
    struct PollThenFinish {
        calls: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    }

    #[async_trait::async_trait]
    impl ApiClient for PollThenFinish {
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
            _tools: &[crate::tool_executor::ToolInfo],
        ) -> Result<ApiResponse, crate::api_client::ApiError> {
            let call = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(ApiResponse {
                // The final answer must carry text: an empty one leaves the
                // last message a tool result, which the loop reads as "the
                // model has not seen it yet" and keeps running.
                content: if call < 4 {
                    String::new()
                } else {
                    "installed".into()
                },
                tool_calls: if call < 4 {
                    vec![crate::types::ToolCall {
                        id: format!("tc_{call}"),
                        name: "bash".into(),
                        // The model literally repeats the same command:
                        // the input carries no turn number.
                        input: serde_json::json!({"command": "sleep 55; tail -3 install.log"}),
                    }]
                } else {
                    Vec::new()
                },
                usage: UsageSummary {
                    input_tokens: 10,
                    output_tokens: 5,
                    cache_read_tokens: 0,
                    cache_creation_tokens: 0,
                },
                stop_reason: if call < 4 { "tool_use" } else { "end_turn" }.into(),
                thinking: None,
                server_blocks: Vec::new(),
            })
        }

        async fn create_message_streaming(
            &self,
            system: &str,
            messages: &[serde_json::Value],
            model: &ModelId,
            max_tokens: u32,
            tools: &[crate::tool_executor::ToolInfo],
        ) -> std::pin::Pin<
            Box<dyn futures::Stream<Item = crate::api_client::StreamEvent> + Send + 'static>,
        > {
            let response = self
                .create_message(system, messages, model, max_tokens, tools)
                .await
                .expect("the mock answers");
            let mut events = Vec::new();
            if !response.content.is_empty() {
                events.push(crate::api_client::StreamEvent::TextDelta(
                    response.content.clone(),
                ));
            }
            events.push(crate::api_client::StreamEvent::StopReason(
                response.stop_reason.clone(),
            ));
            for call in &response.tool_calls {
                events.insert(
                    0,
                    crate::api_client::StreamEvent::ToolCallBlockStart {
                        id: call.id.clone(),
                        name: call.name.clone(),
                    },
                );
                events.insert(
                    1,
                    crate::api_client::StreamEvent::ToolCallBlockEnd {
                        id: call.id.clone(),
                        input: call.input.clone(),
                    },
                );
            }
            events.push(crate::api_client::StreamEvent::StreamEnd);
            Box::pin(futures::stream::iter(events))
        }
    }

    /// Returns a different progress line on every call.
    struct ProgressingInstall(std::sync::Arc<std::sync::atomic::AtomicUsize>);

    #[async_trait::async_trait]
    impl crate::tool_executor::ToolExecutor for ProgressingInstall {
        async fn execute(
            &self,
            tool_call_id: &str,
            _tool_name: &str,
            _input: &serde_json::Value,
        ) -> crate::tool_executor::ToolDispatchOutcome {
            let step = self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            crate::tool_executor::ToolDispatchOutcome {
                result: ToolResult {
                    tool_call_id: tool_call_id.to_string(),
                    output: format!("downloaded {step} of 40 MB"),
                    is_error: false,
                    images: Vec::new(),
                },
            }
        }

        fn list_tools(&self) -> Vec<crate::tool_executor::ToolInfo> {
            Vec::new()
        }
    }

    let (tx, _rx) = mpsc::unbounded_channel();
    let session = SessionState::new(std::path::PathBuf::from("/tmp/test"));
    let checker = PermissionChecker::new(PermissionMode::BypassPermissions);
    let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let mut engine = QueryEngine::new(
        Box::new(PollThenFinish {
            calls: std::sync::Arc::clone(&calls),
        }),
        ModelId::sonnet(),
        session,
        PermissionEngine::new(checker),
        tx,
    );
    engine.set_tool_executor(Box::new(ProgressingInstall(std::sync::Arc::new(
        std::sync::atomic::AtomicUsize::new(0),
    ))));

    let reason = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        engine.submit_streaming("install it".into(), SubmitOptions::default()),
    )
    .await
    .expect("the run must finish; a hang here is the bug this test exists for")
    .expect("the run finishes");

    assert!(
        !matches!(reason, TerminalReason::LoopDetected { .. }),
        "a poll whose answer changes was called a loop: {reason:?}"
    );
    assert_eq!(
        reason,
        TerminalReason::Completed,
        "the run did not finish normally: {reason:?}"
    );
}

/// An interrupt that lands *between* turns — while a tool is running —
/// stops the run before the next request is sent. This is the window the
/// loop-top check exists for: without it the engine would ask the model
/// for another answer after the person had asked it to stop.
#[tokio::test]
async fn an_interrupt_between_turns_stops_before_the_next_request() {
    /// Answers with a tool call once, then with text.
    struct ToolThenText {
        calls: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    }

    #[async_trait::async_trait]
    impl ApiClient for ToolThenText {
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
            _tools: &[crate::tool_executor::ToolInfo],
        ) -> Result<ApiResponse, crate::api_client::ApiError> {
            let call = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(ApiResponse {
                content: if call == 0 {
                    String::new()
                } else {
                    "done".into()
                },
                tool_calls: if call == 0 {
                    vec![crate::types::ToolCall {
                        id: "tc_1".into(),
                        name: "bash".into(),
                        input: serde_json::json!({"command": "true"}),
                    }]
                } else {
                    Vec::new()
                },
                usage: UsageSummary {
                    input_tokens: 10,
                    output_tokens: 5,
                    cache_read_tokens: 0,
                    cache_creation_tokens: 0,
                },
                stop_reason: if call == 0 { "tool_use" } else { "end_turn" }.into(),
                thinking: None,
                server_blocks: Vec::new(),
            })
        }

        async fn create_message_streaming(
            &self,
            system: &str,
            messages: &[serde_json::Value],
            model: &ModelId,
            max_tokens: u32,
            tools: &[crate::tool_executor::ToolInfo],
        ) -> std::pin::Pin<
            Box<dyn futures::Stream<Item = crate::api_client::StreamEvent> + Send + 'static>,
        > {
            let response = self
                .create_message(system, messages, model, max_tokens, tools)
                .await
                .expect("the mock answers");
            let mut events = Vec::new();
            if !response.content.is_empty() {
                events.push(crate::api_client::StreamEvent::TextDelta(
                    response.content.clone(),
                ));
            }
            events.push(crate::api_client::StreamEvent::StopReason(
                response.stop_reason.clone(),
            ));
            for call in &response.tool_calls {
                // A call needs its start, its input, and its end: the
                // assembler builds the call from the whole sequence.
                events.insert(
                    0,
                    crate::api_client::StreamEvent::ToolCallBlockStart {
                        id: call.id.clone(),
                        name: call.name.clone(),
                    },
                );
                events.insert(
                    1,
                    crate::api_client::StreamEvent::ToolCallBlockEnd {
                        id: call.id.clone(),
                        input: call.input.clone(),
                    },
                );
            }
            events.push(crate::api_client::StreamEvent::StreamEnd);
            Box::pin(futures::stream::iter(events))
        }
    }

    /// Interrupts the engine when the tool runs — the person pressing
    /// Ctrl+C while something is executing.
    struct InterruptingTools(InterruptHandle);

    #[async_trait::async_trait]
    impl crate::tool_executor::ToolExecutor for InterruptingTools {
        async fn execute(
            &self,
            tool_call_id: &str,
            _tool_name: &str,
            _input: &serde_json::Value,
        ) -> crate::tool_executor::ToolDispatchOutcome {
            self.0.interrupt();
            crate::tool_executor::ToolDispatchOutcome {
                result: ToolResult {
                    tool_call_id: tool_call_id.to_string(),
                    output: "the tool ran".to_string(),
                    is_error: false,
                    images: Vec::new(),
                },
            }
        }

        fn list_tools(&self) -> Vec<crate::tool_executor::ToolInfo> {
            Vec::new()
        }
    }

    let (tx, _rx) = mpsc::unbounded_channel();
    let session = SessionState::new(std::path::PathBuf::from("/tmp/test"));
    let checker = PermissionChecker::new(PermissionMode::BypassPermissions);
    let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let mut engine = QueryEngine::new(
        Box::new(ToolThenText {
            calls: std::sync::Arc::clone(&calls),
        }),
        ModelId::sonnet(),
        session,
        PermissionEngine::new(checker),
        tx,
    );
    engine.set_tool_executor(Box::new(InterruptingTools(engine.interrupt_handle())));

    let reason = engine
        .submit_streaming("run something".into(), SubmitOptions::default())
        .await
        .unwrap();

    assert!(
        matches!(reason, TerminalReason::UserInterrupted),
        "expected an interrupt, got {reason:?}"
    );
    assert_eq!(
        calls.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "the model was asked for another answer after the interrupt"
    );
}

#[tokio::test]
async fn an_interrupt_ends_the_turn_it_arrives_during() {
    let (tx, _rx) = mpsc::unbounded_channel();
    let session = SessionState::new(std::path::PathBuf::from("/tmp/test"));
    let checker = PermissionChecker::new(PermissionMode::BypassPermissions);
    let mut engine = QueryEngine::new(
        Box::new(MockApiClient),
        ModelId::sonnet(),
        session,
        PermissionEngine::new(checker),
        tx,
    );

    let handle = engine.interrupt_handle();
    engine.set_api_client(Box::new(InterruptingMock {
        handle,
        calls: std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0)),
    }));

    let reason = engine
        .submit_streaming("say something".into(), SubmitOptions::default())
        .await
        .unwrap();

    assert!(
        matches!(reason, TerminalReason::UserInterrupted),
        "expected an interrupt, got {reason:?}"
    );
}

/// And the next turn runs: a request that arrives after an interrupt is a
/// fresh one, not a continuation of the stopped one.
#[tokio::test]
async fn a_turn_after_an_interrupt_still_runs() {
    let (mut engine, _rx, _session) = make_test_engine();
    engine.interrupt();
    let _ = engine
        .submit_streaming("first".into(), SubmitOptions::default())
        .await;

    let reason = engine
        .submit_streaming("second".into(), SubmitOptions::default())
        .await
        .unwrap();

    assert!(
        !matches!(reason, TerminalReason::UserInterrupted),
        "the interrupt outlived the turn it was meant for: {reason:?}"
    );
}

/// An interrupt that lands before the tools run stops them: the person
/// asked for the turn to end, not for one more batch of edits.
#[tokio::test]
async fn an_interrupt_stops_the_tools_from_running() {
    let (mut engine, _rx, _session) = make_test_engine();
    let budget = TokenBudget::with_defaults();
    let mut turn = TurnRuntime::new(budget);
    turn.pending_tool_calls.push(PendingToolCall {
        id: "tc_1".into(),
        name: "bash".into(),
        input: serde_json::json!({"command": "touch /tmp/should-not-exist"}),
    });

    engine.interrupt_handle().interrupt();
    let results = engine
        .execute_tool_calls(&mut turn, &SubmitOptions::default())
        .await
        .unwrap();

    assert_eq!(results.len(), 1);
    assert!(results[0].is_error);
    assert!(
        results[0].output.contains("interrupted"),
        "{}",
        results[0].output
    );
}

/// `TurnState::StopHooks` is entered before a turn closes, and the Stop
/// hook fires in it — the state and the event were both declared, and
/// neither happened.
#[tokio::test]
async fn a_finished_turn_runs_the_stop_hooks() {
    let (engine, _rx, _session) = make_test_engine();
    let budget = TokenBudget::with_defaults();
    let mut turn = TurnRuntime::new(budget);

    engine.run_stop_hooks(&mut turn, 1, "end_turn").await;

    assert!(
        matches!(turn.state, TurnState::StopHooks),
        "{:?}",
        turn.state
    );
}

#[tokio::test]
async fn execute_tool_calls_with_bypass_permission() {
    let (mut engine, _rx, _session) = make_test_engine();
    let budget = TokenBudget::with_defaults();
    let mut turn = TurnRuntime::new(budget);
    turn.pending_tool_calls.push(PendingToolCall {
        id: "tc_mock".into(),
        name: "read".into(),
        input: serde_json::json!({"path": "test.txt"}),
    });
    let opts = SubmitOptions::default();

    let results = engine.execute_tool_calls(&mut turn, &opts).await;
    assert!(results.is_ok());
    let results = results.unwrap();
    assert_eq!(results.len(), 1);
    assert!(!results[0].is_error);
}

#[tokio::test]
async fn api_unavailable_returns_graceful_reason() {
    struct FailingMock;

    #[async_trait::async_trait]
    impl ApiClient for FailingMock {
        fn clone_box(&self) -> Box<dyn ApiClient> {
            Box::new(Self)
        }

        async fn create_message(
            &self,
            _system: &str,
            _messages: &[serde_json::Value],
            _model: &ModelId,
            _max_tokens: u32,
            _tools: &[crate::tool_executor::ToolInfo],
        ) -> Result<ApiResponse, crate::api_client::ApiError> {
            Err(crate::api_client::ApiError::RetryExhausted {
                attempts: 3,
                last_error_message: "connection refused".into(),
            })
        }

        async fn create_message_streaming(
            &self,
            _system: &str,
            _messages: &[serde_json::Value],
            _model: &ModelId,
            _max_tokens: u32,
            _tools: &[crate::tool_executor::ToolInfo],
        ) -> std::pin::Pin<Box<dyn futures::Stream<Item = StreamEvent> + Send + 'static>> {
            let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
            let _ = tx.send(StreamEvent::StreamEnd);
            Box::pin(futures::stream::unfold(rx, |mut rx| async move {
                rx.recv().await.map(|item| (item, rx))
            }))
        }
    }

    let (tx, mut rx) = mpsc::unbounded_channel();
    let checker = PermissionChecker::new(PermissionMode::BypassPermissions);
    let perm_engine = PermissionEngine::new(checker);
    let session = SessionState::new(std::path::PathBuf::from("/tmp/test"));
    let mut engine = QueryEngine::new(
        Box::new(FailingMock),
        ModelId::sonnet(),
        session,
        perm_engine,
        tx,
    );
    engine.set_tool_executor(Box::new(StubOkToolExecutor));

    let options = SubmitOptions {
        handle_elicitation: false,
        ..Default::default()
    };

    let result = engine.submit("hello".into(), options).await;

    assert!(
        matches!(result, Ok(TerminalReason::ApiUnavailable { .. })),
        "expected ApiUnavailable, got {result:?}"
    );

    // Verify a Notification event was emitted
    let mut found_notification = false;
    while let Ok(event) = rx.try_recv() {
        if matches!(event, EngineEvent::Notification { .. }) {
            found_notification = true;
            break;
        }
    }
    assert!(
        found_notification,
        "expected Notification event to be emitted"
    );
}

// ─── Surviving a provider outage ─────────────────────────────────────

/// How many times the mock was asked, split by path.
///
/// The streaming path has a rescue of its own: a stream that fails with
/// nothing usable is retried once non-streaming inside the same turn, so
/// one outage costs the provider two calls. Counting the two separately
/// is what makes "one attempt" mean one attempt.
#[derive(Default)]
struct Attempts {
    streaming: std::sync::atomic::AtomicUsize,
    blocking: std::sync::atomic::AtomicUsize,
}

impl Attempts {
    fn streams(&self) -> usize {
        self.streaming.load(std::sync::atomic::Ordering::SeqCst)
    }

    fn blocks(&self) -> usize {
        self.blocking.load(std::sync::atomic::Ordering::SeqCst)
    }
}

/// A provider that fails the first `failures` streamed requests, then
/// answers. The non-streaming rescue always fails, so the outage the test
/// is about is the one the stream reports.
struct FlakyProvider {
    failures: usize,
    attempts: std::sync::Arc<Attempts>,
}

fn unavailable() -> crate::api_client::ApiError {
    crate::api_client::ApiError::RetryExhausted {
        attempts: 4,
        last_error_message: "connection refused".into(),
    }
}

impl FlakyProvider {
    fn flaky(failures: usize) -> (Box<dyn ApiClient>, std::sync::Arc<Attempts>) {
        let attempts = std::sync::Arc::new(Attempts::default());
        (
            Box::new(Self {
                failures,
                attempts: std::sync::Arc::clone(&attempts),
            }),
            attempts,
        )
    }
}

#[async_trait::async_trait]
impl ApiClient for FlakyProvider {
    fn clone_box(&self) -> Box<dyn ApiClient> {
        Box::new(Self {
            failures: self.failures,
            attempts: std::sync::Arc::clone(&self.attempts),
        })
    }

    async fn create_message(
        &self,
        _system: &str,
        _messages: &[serde_json::Value],
        _model: &ModelId,
        _max_tokens: u32,
        _tools: &[crate::tool_executor::ToolInfo],
    ) -> Result<ApiResponse, crate::api_client::ApiError> {
        self.attempts
            .blocking
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Err(unavailable())
    }

    async fn create_message_streaming(
        &self,
        _system: &str,
        _messages: &[serde_json::Value],
        _model: &ModelId,
        _max_tokens: u32,
        _tools: &[crate::tool_executor::ToolInfo],
    ) -> std::pin::Pin<Box<dyn futures::Stream<Item = StreamEvent> + Send + 'static>> {
        let n = self
            .attempts
            .streaming
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if n < self.failures {
            return Box::pin(futures::stream::iter(vec![StreamEvent::Error(
                unavailable(),
            )]));
        }
        Box::pin(futures::stream::iter(vec![
            StreamEvent::TextDelta("the answer".into()),
            StreamEvent::StopReason("end_turn".into()),
            StreamEvent::StreamEnd,
        ]))
    }
}

/// An engine whose outage retries cost milliseconds rather than seconds,
/// with work already in the session so the allowance applies.
fn engine_surviving_outages(
    api: Box<dyn ApiClient>,
) -> (QueryEngine, mpsc::UnboundedReceiver<EngineEvent>) {
    let (mut engine, rx) = test_engine_with_api(api);
    engine.outage_retry.base = std::time::Duration::from_millis(1);
    // A tool result is the cheapest non-empty history: the session has
    // done something an outage would destroy.
    engine.session.messages = vec![
        Message::user("work on the task"),
        Message::assistant("asking the shell"),
        Message::tool(ToolResult::text("call-0", "the tool ran")),
    ];
    (engine, rx)
}

/// An outage no longer ends the run: the turn is re-asked from the same
/// context and the work survives.
///
/// This is the defect the whole path exists for. One exhausted retry
/// budget used to `break` the turn loop, so a benchmark trial re-did its
/// entire task from scratch — measured at three runs and 10.5 MB of
/// stream for one 283-step trial.
#[tokio::test]
async fn a_short_outage_is_re_asked_instead_of_ending_the_run() {
    let (api, attempts) = FlakyProvider::flaky(1);
    let (mut engine, mut rx) = engine_surviving_outages(api);

    let reason = engine
        .submit_streaming("keep going".into(), SubmitOptions::default())
        .await
        .expect("an outage is a recoverable outcome, not a fatal error");

    assert!(
        matches!(reason, TerminalReason::Completed),
        "the session should have ridden out the outage, not ended: {reason:?}"
    );
    assert_eq!(
        attempts.streams(),
        2,
        "the failed request should have been asked exactly once more"
    );

    // The reader is told, and told which attempt this is.
    let notices: Vec<String> = drain_events(&mut rx)
        .into_iter()
        .filter_map(|event| match event {
            EngineEvent::Notification { message } => Some(message),
            _ => None,
        })
        .filter(|message| message.contains("retrying this request"))
        .collect();
    assert_eq!(notices.len(), 1, "expected one retry notice: {notices:?}");
    assert!(
        notices[0].contains(&format!("(1/{MAX_UNAVAILABLE_RETRIES})")),
        "the notice should count the attempt: {}",
        notices[0]
    );

    // The work the outage interrupted is still there, and the answer the
    // retry produced was added to it rather than replacing it.
    assert!(
        engine.session.messages.len() > 4,
        "the pre-outage history was lost: {:?}",
        engine.session.messages
    );
}

/// The retry gaps grow from the base and stop growing at the ceiling, so
/// a provider that is down for a minute cannot be re-asked in a tenth of
/// a second.
#[test]
fn the_outage_gaps_grow_and_are_bounded() {
    let policy = OutageRetryPolicy::default();
    assert_eq!(policy.base, std::time::Duration::from_secs(5));
    assert_eq!(policy.ceiling, std::time::Duration::from_secs(300));
    assert_eq!(policy.delay(0), std::time::Duration::from_secs(5));
    assert_eq!(policy.delay(1), std::time::Duration::from_secs(10));
    assert_eq!(policy.delay(2), std::time::Duration::from_secs(20));
    assert_eq!(policy.delay(3), std::time::Duration::from_secs(40));
    assert_eq!(policy.delay(4), std::time::Duration::from_secs(80));
    assert_eq!(policy.delay(5), std::time::Duration::from_secs(160));
    assert_eq!(policy.delay(6), std::time::Duration::from_secs(300));
    assert_eq!(policy.delay(7), std::time::Duration::from_secs(300));

    // The exponent is clamped, and so is the result: a large base or a
    // large count must not overflow or wait for hours.
    assert_eq!(policy.delay(u32::MAX), UNAVAILABLE_RETRY_CEILING);
    let huge_base = OutageRetryPolicy {
        base: std::time::Duration::from_secs(u64::MAX / 2),
        ..policy
    };
    assert_eq!(huge_base.delay(4), UNAVAILABLE_RETRY_CEILING);

    // A custom ceiling is respected too.
    let short = OutageRetryPolicy {
        base: std::time::Duration::from_secs(5),
        ceiling: std::time::Duration::from_secs(15),
        ..policy
    };
    assert_eq!(short.delay(0), std::time::Duration::from_secs(5));
    assert_eq!(short.delay(1), std::time::Duration::from_secs(10));
    assert_eq!(short.delay(2), std::time::Duration::from_secs(15));
}

/// The default allowance must ride out an outage lasting minutes. Eight
/// retries at 5 s doubling to a 300 s cap spend 15 minutes and 15 seconds
/// asleep before the final request, not the ~35 s the old three-retry policy
/// allowed. The failed requests themselves add more on top.
#[test]
fn the_default_outage_allowance_tolerates_a_multi_minute_outage() {
    let policy = OutageRetryPolicy::default();
    assert_eq!(policy.max_retries, MAX_UNAVAILABLE_RETRIES);
    assert_eq!(policy.max_retries, 8);
    assert!(
        policy.total_delay() >= std::time::Duration::from_mins(15),
        "default allowance only waits {:?}",
        policy.total_delay()
    );
    // Still bounded: a provider that is down for good ends the run in well
    // under an hour.
    assert!(policy.total_delay() <= std::time::Duration::from_mins(30));
}

/// The policy reads the documented environment overrides and ignores bad
/// values without changing the defaults.
#[test]
fn outage_retry_policy_reads_environment_overrides() {
    let from = |pairs: &[(&str, &str)]| {
        let owned: Vec<(String, String)> = pairs
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect();
        OutageRetryPolicy::from_lookup(|name| {
            owned
                .iter()
                .find(|(key, _)| key == name)
                .map(|(_, value)| value.clone())
        })
    };

    assert_eq!(from(&[]), OutageRetryPolicy::default());
    assert_eq!(
        from(&[
            (OUTAGE_RETRIES_ENV, "12"),
            (OUTAGE_RETRY_BASE_MS_ENV, "250"),
            (OUTAGE_RETRY_CEILING_MS_ENV, "60000"),
        ]),
        OutageRetryPolicy {
            max_retries: 12,
            base: std::time::Duration::from_millis(250),
            ceiling: std::time::Duration::from_secs(60),
        }
    );

    // Zero retries is a deliberate way to turn the allowance off.
    assert_eq!(from(&[(OUTAGE_RETRIES_ENV, "0")]).max_retries, 0);

    // Non-numeric, negative, and partly malformed values leave that field at
    // its default instead of failing the session or producing a zero delay.
    let bad = from(&[
        (OUTAGE_RETRIES_ENV, "many"),
        (OUTAGE_RETRY_BASE_MS_ENV, "-5"),
        (OUTAGE_RETRY_CEILING_MS_ENV, "10s"),
    ]);
    assert_eq!(bad, OutageRetryPolicy::default());

    // Values are trimmed before parsing.
    assert_eq!(from(&[(OUTAGE_RETRIES_ENV, " 4 ")]).max_retries, 4);
}

/// A configured allowance is the one the engine actually spends: five
/// failures with a five-retry policy complete, and every retry is announced
/// against the configured maximum.
#[tokio::test]
async fn a_configured_outage_allowance_is_honored() {
    let (api, attempts) = FlakyProvider::flaky(5);
    let (mut engine, mut rx) = engine_surviving_outages(api);
    engine.outage_retry = OutageRetryPolicy {
        max_retries: 5,
        base: std::time::Duration::from_millis(1),
        ceiling: std::time::Duration::from_millis(2),
    };

    let reason = engine
        .submit_streaming("keep going".into(), SubmitOptions::default())
        .await
        .expect("the configured allowance should cover five failures");

    assert!(matches!(reason, TerminalReason::Completed), "{reason:?}");
    assert_eq!(attempts.streams(), 6);
    let notices: Vec<String> = drain_events(&mut rx)
        .into_iter()
        .filter_map(|event| match event {
            EngineEvent::Notification { message } => Some(message),
            _ => None,
        })
        .filter(|message| message.contains("retrying this request"))
        .collect();
    assert_eq!(
        notices.len(),
        5,
        "every retry should be announced: {notices:?}"
    );
    assert!(notices.last().unwrap().contains("(5/5)"), "{notices:?}");
}

/// Only real work earns an outage retry. A session holding just the
/// prompt can be re-run for nothing, so it is not worth waiting for.
#[test]
fn a_session_holds_work_only_after_the_model_did_something() {
    assert!(!session_holds_work(&[Message::user("just a prompt")]));
    assert!(!session_holds_work(&[]));
    assert!(session_holds_work(&[
        Message::user("the prompt"),
        Message::assistant("the model spoke"),
    ]));
    // A tool result alone counts too: a turn that was cut off between
    // the call and its answer left side effects on the disk.
    assert!(session_holds_work(&[Message::tool(ToolResult::text(
        "call-0",
        "the tool ran"
    ))]));
}

/// The allowance is a bound, not a promise: a provider that is down for
/// good still ends the run, and the run ends as `ApiUnavailable` so the
/// caller knows to try later rather than think the task finished.
#[tokio::test]
async fn an_outage_that_never_lifts_still_ends_the_run() {
    let (api, attempts) = FlakyProvider::flaky(usize::MAX);
    let (mut engine, _rx) = engine_surviving_outages(api);

    let reason = engine
        .submit_streaming("keep going".into(), SubmitOptions::default())
        .await
        .expect("an unrecoverable outage is reported, not raised");

    assert!(
        matches!(reason, TerminalReason::ApiUnavailable { .. }),
        "a permanent outage reported {reason:?}"
    );
    assert_eq!(
        attempts.streams() as u32,
        1 + MAX_UNAVAILABLE_RETRIES,
        "the first attempt plus exactly the allowance"
    );
}

/// An outage on a session that has done nothing is not retried: there is
/// nothing to preserve, and the caller can start over for free. This is
/// what keeps the three pre-existing outage tests fast and unchanged.
#[tokio::test]
async fn an_outage_before_any_work_is_not_retried() {
    let (api, attempts) = FlakyProvider::flaky(usize::MAX);
    let (mut engine, _rx) = test_engine_with_api(api);
    engine.outage_retry.base = std::time::Duration::from_millis(1);

    let reason = engine
        .submit_streaming("hello".into(), SubmitOptions::default())
        .await
        .expect("the outage is reported as a reason");

    assert!(
        matches!(reason, TerminalReason::ApiUnavailable { .. }),
        "reported {reason:?}"
    );
    assert_eq!(
        attempts.streams(),
        1,
        "a session with nothing to lose should not spend a retry"
    );
    // The one blocking call is the streaming path's own rescue from a
    // stream that produced nothing usable, inside the same attempt — not
    // a second attempt. Counting the two paths together is how a test
    // concludes an outage was retried when it was not.
    assert_eq!(
        attempts.blocks(),
        1,
        "one attempt, one rescue: the outage was not retried"
    );
}

/// A success in between resets the allowance, so a long run that meets
/// two separate outages is not ended by the second one just because the
/// first spent the budget.
#[tokio::test]
async fn a_successful_turn_resets_the_outage_allowance() {
    // Fails, succeeds, fails, succeeds.
    let (api, attempts) = FlakyProvider::flaky(2);
    let (mut engine, _rx) = engine_surviving_outages(api);

    let first = engine
        .submit_streaming("keep going".into(), SubmitOptions::default())
        .await
        .expect("the first outage is recoverable");
    assert!(matches!(first, TerminalReason::Completed), "{first:?}");

    // The second submission's own first attempt fails: without the reset
    // this outage would have no allowance left and end the run.
    let second = engine
        .submit_streaming("keep going".into(), SubmitOptions::default())
        .await
        .expect("the second outage is recoverable too");
    assert!(
        matches!(second, TerminalReason::Completed),
        "the second outage ended the run: {second:?}"
    );
    assert_eq!(
        attempts.streams(),
        4,
        "two failures and two answers — the reset allowed the second retry"
    );
}

/// A request the provider *rejects* is not an outage: classifying the
/// failure, rather than reading its message, is what keeps the retry from
/// spending its allowance on a 400.
#[tokio::test]
async fn a_rejected_request_is_not_retried_as_an_outage() {
    struct Rejecting(std::sync::Arc<Attempts>);

    #[async_trait::async_trait]
    impl ApiClient for Rejecting {
        fn clone_box(&self) -> Box<dyn ApiClient> {
            Box::new(Self(std::sync::Arc::clone(&self.0)))
        }

        async fn create_message(
            &self,
            _system: &str,
            _messages: &[serde_json::Value],
            _model: &ModelId,
            _max_tokens: u32,
            _tools: &[crate::tool_executor::ToolInfo],
        ) -> Result<ApiResponse, crate::api_client::ApiError> {
            self.0
                .blocking
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Err(crate::api_client::ApiError::Response {
                status: 400,
                message: "messages: field required".into(),
            })
        }

        async fn create_message_streaming(
            &self,
            _system: &str,
            _messages: &[serde_json::Value],
            _model: &ModelId,
            _max_tokens: u32,
            _tools: &[crate::tool_executor::ToolInfo],
        ) -> std::pin::Pin<Box<dyn futures::Stream<Item = StreamEvent> + Send + 'static>> {
            self.0
                .streaming
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Box::pin(futures::stream::iter(vec![
                StreamEvent::Error(crate::api_client::ApiError::Response {
                    status: 400,
                    message: "messages: field required".into(),
                }),
                StreamEvent::StreamEnd,
            ]))
        }
    }

    let attempts = std::sync::Arc::new(Attempts::default());
    let (mut engine, _rx) =
        engine_surviving_outages(Box::new(Rejecting(std::sync::Arc::clone(&attempts))));

    let outcome = engine
        .submit_streaming("keep going".into(), SubmitOptions::default())
        .await;

    assert!(
        outcome.is_err(),
        "a rejected request must fail the run, not be retried: {outcome:?}"
    );
    assert_eq!(
        attempts.streams(),
        1,
        "the request should not have been asked again"
    );
}

#[tokio::test]
async fn execute_tool_calls_respects_allowed_tools_override() {
    let (mut engine, _rx, _session) = make_test_engine();
    let budget = TokenBudget::with_defaults();
    let mut turn = TurnRuntime::new(budget);
    turn.pending_tool_calls.push(PendingToolCall {
        id: "tc_blocked".into(),
        name: "write".into(),
        input: serde_json::json!({"path": "blocked.txt"}),
    });

    let opts = SubmitOptions {
        allowed_tools_override: Some(vec!["read".into()]),
        ..SubmitOptions::default()
    };

    let results = engine.execute_tool_calls(&mut turn, &opts).await.unwrap();
    assert_eq!(results.len(), 1);
    assert!(results[0].is_error);
    assert!(results[0].output.contains("blocked"));
}

#[tokio::test]
async fn empty_streaming_response_fails_without_persisting_a_message() {
    let (tx, _rx) = mpsc::unbounded_channel();
    let checker = PermissionChecker::new(PermissionMode::BypassPermissions);
    let perm_engine = PermissionEngine::new(checker);
    let session = SessionState::new(std::path::PathBuf::from("/tmp/test"));
    let mut engine = QueryEngine::new(
        Box::new(EmptyStreamingApiClient),
        ModelId::sonnet(),
        session,
        perm_engine,
        tx,
    );
    engine.set_tool_executor(Box::new(StubOkToolExecutor));

    // An empty answer is a failed turn (it is not a finished one), and it
    // must not leave an assistant message behind: the next request starts
    // from the user's text, not from an empty reply.
    let first = engine
        .submit_streaming("first".into(), SubmitOptions::default())
        .await;
    assert!(
        first.is_err(),
        "an empty answer must not succeed: {first:?}"
    );
    let second = engine
        .submit_streaming("second".into(), SubmitOptions::default())
        .await;
    assert!(
        second.is_err(),
        "an empty answer must not succeed: {second:?}"
    );

    let roles = engine
        .session
        .messages
        .iter()
        .map(|msg| msg.role)
        .collect::<Vec<_>>();
    assert_eq!(
        roles,
        vec![crate::types::Role::User, crate::types::Role::User]
    );
}

#[test]
fn pending_tool_call_from_tool_call() {
    let tc = ToolCall {
        id: "tc_x".into(),
        name: "write".into(),
        input: serde_json::json!({"path": "out.txt", "content": "hi"}),
    };
    let pending = PendingToolCall::from(&tc);
    assert_eq!(pending.id, "tc_x");
    assert_eq!(pending.name, "write");
    assert_eq!(pending.input["path"], "out.txt");
}

#[test]
fn turn_runtime_recovery_count_starts_at_zero() {
    let budget = TokenBudget::with_defaults();
    let turn = TurnRuntime::new(budget);
    assert_eq!(turn.recovery_count, 0);
    assert!(!turn.stop_hook_active);
}

// ─── Structured Output Validation ─────────────────────────────────────

#[test]
fn structured_output_validator_validates_valid_json() {
    let schema = serde_json::json!({
        "type": "object",
        "required": ["name", "age"],
        "properties": {
            "name": { "type": "string" },
            "age": { "type": "number" }
        }
    });
    let validator = StructuredOutputValidator::new(schema);
    let output = r#"{"name": "Alice", "age": 30}"#;
    let result = validator.validate(output, 0);
    assert!(matches!(result, ValidationResult::Valid(_)));
}

#[test]
fn structured_output_validator_rejects_invalid_json() {
    let schema = serde_json::json!({
        "type": "object",
        "required": ["name"],
        "properties": {
            "name": { "type": "string" }
        }
    });
    let validator = StructuredOutputValidator::new(schema);
    let result = validator.validate("not json at all", 0);
    assert!(matches!(result, ValidationResult::Invalid { .. }));
}

#[test]
fn structured_output_validator_rejects_missing_required_field() {
    let schema = serde_json::json!({
        "type": "object",
        "required": ["name", "email"],
        "properties": {
            "name": { "type": "string" },
            "email": { "type": "string" }
        }
    });
    let validator = StructuredOutputValidator::new(schema);
    let result = validator.validate(r#"{"name": "Alice"}"#, 0);
    assert!(matches!(result, ValidationResult::Invalid { .. }));
}

#[test]
fn structured_output_validator_rejects_wrong_type() {
    let schema = serde_json::json!({
        "type": "object",
        "properties": {
            "count": { "type": "number" }
        }
    });
    let validator = StructuredOutputValidator::new(schema);
    let result = validator.validate(r#"{"count": "not a number"}"#, 0);
    assert!(matches!(result, ValidationResult::Invalid { .. }));
}

#[test]
fn structured_output_validator_respects_max_retries() {
    let schema = serde_json::json!({ "type": "object" });
    let validator = StructuredOutputValidator::new(schema).with_max_retries(2);
    let result = validator.validate("bad", 2);
    assert!(matches!(result, ValidationResult::Invalid { retries, .. } if retries == 2));
}

#[test]
fn structured_output_validator_retry_instruction() {
    let schema = serde_json::json!({ "type": "object" });
    let validator = StructuredOutputValidator::new(schema);
    let instruction = validator.retry_instruction("missing required field: name");
    assert!(instruction.contains("missing required field: name"));
    assert!(instruction.contains("JSON schema"));
}

// ─── Permission Denial Tracking ─────────────────────────────────────

#[test]
fn query_engine_tracks_denied_tools() {
    let (mut engine, _rx, _session) = make_test_engine();
    engine.denied_tools.push(DeniedToolCall {
        name: "bash".into(),
        reason: "requires approval".into(),
    });
    assert_eq!(engine.denied_tools.len(), 1);
    assert_eq!(engine.denied_tools[0].name, "bash");
}

#[test]
fn query_engine_denied_tools_summary_format() {
    let (engine, _rx, _session) = make_test_engine();
    let summary = engine.format_denied_tools_summary();
    assert!(summary.contains("The following tool calls"));
    assert!(summary.contains("denied"));

    // With denied tools
    let (mut engine, _rx, _session) = make_test_engine();
    engine.denied_tools.push(DeniedToolCall {
        name: "write".into(),
        reason: "permission denied".into(),
    });
    let summary = engine.format_denied_tools_summary();
    assert!(summary.contains("`write`"));
    assert!(summary.contains("permission denied"));
}

#[test]
fn query_engine_clear_denied_tools() {
    let (mut engine, _rx, _session) = make_test_engine();
    engine.denied_tools.push(DeniedToolCall {
        name: "test".into(),
        reason: "test".into(),
    });
    engine.clear_denied_tools();
    assert!(engine.denied_tools().is_empty());
}

// ─── Elevation Flow ────────────────────────────────────────────────────

/// The wiring, not just the helper: a turn that belongs to an agent runs
/// its tools through the permission engine with a background context, and
/// the hook that refuses tools in a background run refuses this one.
/// The wiring, not just the helper: a turn that belongs to an agent runs
/// its tools with a background context, and the hook that refuses tools in
/// a background run refuses this one. The same call in the person's own
/// turn is allowed.
#[tokio::test]
async fn a_background_turn_has_its_tools_denied_by_the_hook() {
    let (mut engine, _rx, _session) = make_test_engine();
    // As the session does.
    engine.permission_engine.add_hook(std::sync::Arc::new(
        crate::permission_engine::BackgroundAgentDenyHook,
    ));
    let budget = TokenBudget::with_defaults();

    let background = SubmitOptions {
        agent_id: Some("task_7".into()),
        ..SubmitOptions::default()
    };
    let mut turn = TurnRuntime::new(budget.clone());
    turn.agent_id = background.agent_id.clone();
    turn.pending_tool_calls.push(PendingToolCall {
        id: "tc_1".into(),
        name: "bash".into(),
        input: serde_json::json!({"command": "whoami"}),
    });

    let denied = engine
        .execute_tool_calls(&mut turn, &background)
        .await
        .unwrap();
    assert_eq!(denied.len(), 1);
    assert!(denied[0].is_error, "{:?}", denied[0]);
    assert!(
        denied[0].output.contains("background"),
        "expected a denial naming the background run, got {}",
        denied[0].output
    );

    // The same call in the person's own turn runs.
    let interactive = SubmitOptions::default();
    let mut turn = TurnRuntime::new(budget);
    turn.pending_tool_calls.push(PendingToolCall {
        id: "tc_2".into(),
        name: "bash".into(),
        input: serde_json::json!({"command": "whoami"}),
    });

    let allowed = engine
        .execute_tool_calls(&mut turn, &interactive)
        .await
        .unwrap();
    assert_eq!(allowed.len(), 1);
    assert!(!allowed[0].is_error, "{:?}", allowed[0]);
}

/// The hook that refuses tools in a background run reads `execution_mode`
/// from the permission context. Every call site used to hand it an empty
/// map, so it could never fire; these pin what it is handed now.
#[test]
fn a_permission_context_says_which_run_it_belongs_to() {
    let interactive = permission_context_for(None, "tc_1");
    assert_eq!(interactive["execution_mode"], "interactive");
    assert_eq!(interactive["tool_call_id"], "tc_1");
    assert!(!interactive.contains_key("agent_id"));

    let background = permission_context_for(Some("task_7"), "tc_2");
    assert_eq!(background["execution_mode"], "background");
    assert_eq!(background["agent_id"], "task_7");
}

/// And the hook acts on it.
#[tokio::test]
async fn the_background_deny_hook_fires_when_the_run_is_a_background_one() {
    use crate::permission_engine::PermissionRequest;
    use crate::permission_engine::{BackgroundAgentDenyHook, PermissionHook};
    use crate::permissions::PermissionMode;

    let hook = BackgroundAgentDenyHook;
    let request = |context: std::collections::HashMap<String, String>| PermissionRequest {
        id: "req_1".into(),
        tool_name: "Bash".into(),
        arguments: "{}".into(),
        path: None,
        context,
        created_at: chrono::Utc::now(),
    };

    let denied = hook
        .evaluate(
            &request(permission_context_for(Some("task_7"), "tc_1")),
            PermissionMode::Default,
        )
        .await
        .unwrap();
    assert!(
        matches!(
            denied,
            Some(crate::permissions::PermissionResult::Deny { .. })
        ),
        "{denied:?}"
    );

    let allowed = hook
        .evaluate(
            &request(permission_context_for(None, "tc_1")),
            PermissionMode::Default,
        )
        .await
        .unwrap();
    assert!(allowed.is_none(), "{allowed:?}");
}

#[tokio::test]
async fn resolve_elevation_approved_succeeds_with_bypass() {
    let (mut engine, _rx, _session) = make_test_engine();
    let budget = TokenBudget::with_defaults();
    let mut turn = TurnRuntime::new(budget);
    turn.pending_elevation = Some(PendingElevation {
        tool_call_id: "tc_elev".into(),
        tool_name: "bash".into(),
        input: serde_json::json!({"command": "whoami"}),
        request_id: "elev_tc_elev".into(),
        reason: "test elevation".into(),
    });

    let result = engine.resolve_elevation(&mut turn, true).await;
    assert!(result.is_ok());
    let result = result.unwrap();
    assert!(result.is_some());
    let r = result.unwrap();
    assert!(!r.is_error);
}

#[tokio::test]
async fn resolve_elevation_denied_returns_error() {
    let (mut engine, _rx, _session) = make_test_engine();
    let budget = TokenBudget::with_defaults();
    let mut turn = TurnRuntime::new(budget);
    turn.pending_elevation = Some(PendingElevation {
        tool_call_id: "tc_elev".into(),
        tool_name: "write".into(),
        input: serde_json::json!({}),
        request_id: "elev_tc_elev".into(),
        reason: "test elevation".into(),
    });

    let result = engine.resolve_elevation(&mut turn, false).await;
    assert!(result.is_ok());
    let result = result.unwrap().unwrap();
    assert!(result.is_error);
}

#[tokio::test]
async fn resolve_elevation_no_pending_returns_none() {
    let (mut engine, _rx, _session) = make_test_engine();
    let budget = TokenBudget::with_defaults();
    let mut turn = TurnRuntime::new(budget);

    let result = engine.resolve_elevation(&mut turn, true).await;
    assert!(result.is_ok());
    assert!(result.unwrap().is_none());
}

#[tokio::test]
async fn execute_tool_calls_drives_every_elevation_through_the_confirmation_bus() {
    let (mut engine, mut rx, _session) = make_test_engine();
    engine
        .permission_checker()
        .lock()
        .unwrap()
        .set_mode(PermissionMode::Default);
    let bus = ConfirmationBus::new(4);
    engine.set_confirmation_bus(bus.clone());

    let responder = tokio::spawn(async move {
        for expected_id in ["elev_tc_one", "elev_tc_two"] {
            let request = bus.next_request().await.expect("elevation request");
            assert_eq!(request.id, expected_id);
            assert!(!request.allow_session);
            assert!(request.reason.contains("sudo"));
            assert!(
                bus.respond(&request.id, ConfirmationResponse::Approved)
                    .await
            );
        }
    });

    let mut turn = TurnRuntime::new(TokenBudget::with_defaults());
    turn.pending_tool_calls = vec![
        PendingToolCall {
            id: "tc_one".into(),
            name: "bash".into(),
            input: serde_json::json!({"command": "sudo whoami"}),
        },
        PendingToolCall {
            id: "tc_two".into(),
            name: "bash".into(),
            input: serde_json::json!({"command": "sudo id"}),
        },
    ];

    let results = engine
        .execute_tool_calls(&mut turn, &SubmitOptions::default())
        .await
        .unwrap();
    responder.await.unwrap();

    assert_eq!(results.len(), 2);
    assert!(results.iter().all(|result| !result.is_error));
    assert!(turn.pending_elevation.is_none());
    assert_eq!(
        engine.permission_checker().lock().unwrap().mode(),
        PermissionMode::Default
    );

    let mut events = Vec::new();
    while let Ok(event) = rx.try_recv() {
        events.push(event);
    }
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event, EngineEvent::ToolCallStart { .. }))
            .count(),
        2,
        "retries must not duplicate ToolCallStart: {events:?}"
    );
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event, EngineEvent::ElevationRequest { .. }))
            .count(),
        2
    );
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event, EngineEvent::ToolCallEnd { .. }))
            .count(),
        2,
        "each elevated call must finish exactly once: {events:?}"
    );
}

#[tokio::test]
async fn elevation_without_a_confirmation_channel_is_not_a_user_denial() {
    let (mut engine, mut rx, _session) = make_test_engine();
    engine
        .permission_checker()
        .lock()
        .unwrap()
        .set_mode(PermissionMode::Default);
    let mut turn = TurnRuntime::new(TokenBudget::with_defaults());
    turn.pending_tool_calls = vec![PendingToolCall {
        id: "tc_no_bus".into(),
        name: "bash".into(),
        input: serde_json::json!({"command": "sudo whoami"}),
    }];

    let results = engine
        .execute_tool_calls(&mut turn, &SubmitOptions::default())
        .await
        .unwrap();

    assert_eq!(results.len(), 1);
    assert!(results[0].is_error);
    assert!(results[0].output.contains("no confirmation channel"));
    assert!(!results[0].output.contains("denied by user"));
    assert!(engine.denied_tools().is_empty());
    assert!(turn.pending_elevation.is_none());

    let mut events = Vec::new();
    while let Ok(event) = rx.try_recv() {
        events.push(event);
    }
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event, EngineEvent::ToolCallEnd { .. }))
            .count(),
        1,
        "an unresolved call still needs a terminal event: {events:?}"
    );
}

#[tokio::test]
async fn early_streaming_elevation_waits_for_approval_and_executes() {
    let (mut engine, _rx, _session) = make_test_engine();
    engine
        .permission_checker()
        .lock()
        .unwrap()
        .set_mode(PermissionMode::Default);
    let bus = ConfirmationBus::new(1);
    engine.set_confirmation_bus(bus.clone());
    let responder = tokio::spawn(async move {
        let request = bus.next_request().await.expect("elevation request");
        assert_eq!(request.id, "elev_tc_early");
        bus.respond(&request.id, ConfirmationResponse::Approved)
            .await;
    });
    let mut turn = TurnRuntime::new(TokenBudget::with_defaults());

    let result = engine
        .execute_early_tool_call(
            &mut turn,
            ToolCall {
                id: "tc_early".into(),
                name: "bash".into(),
                input: serde_json::json!({"command": "sudo whoami"}),
            },
            &SubmitOptions::default(),
        )
        .await
        .unwrap()
        .expect("resolved tool result");
    responder.await.unwrap();

    assert!(!result.is_error, "{}", result.output);
    assert_eq!(result.output, "stub ok: bash");
    assert!(turn.pending_elevation.is_none());
}

#[test]
fn pending_elevation_struct_fields() {
    let elev = PendingElevation {
        tool_call_id: "tc_1".into(),
        tool_name: "bash".into(),
        input: serde_json::json!({}),
        request_id: "elev_1".into(),
        reason: "test elevation".into(),
    };
    assert_eq!(elev.tool_call_id, "tc_1");
    assert_eq!(elev.tool_name, "bash");
}

// ─── Streaming Tool Call Assembler ─────────────────────────────────────

#[test]
fn streaming_assembler_accumulates_text() {
    let mut assembler = StreamingToolCallAssembler::new();
    assembler.process_event(StreamEvent::TextDelta("Hello".into()));
    assembler.process_event(StreamEvent::TextDelta(" world".into()));
    assert_eq!(assembler.text(), "Hello world");
}

/// Reasoning reaches the reader, not just the assembler.
///
/// The assembler kept the block for the round trip, but the delta never
/// left the engine, so the transcript had no way to show it. This drives
/// the real streaming path and reads the events it emits.
#[tokio::test]
async fn thinking_deltas_are_emitted_to_the_reader() {
    /// Streams reasoning, then an answer.
    struct ThinkingMock;

    #[async_trait::async_trait]
    impl ApiClient for ThinkingMock {
        fn clone_box(&self) -> Box<dyn ApiClient> {
            Box::new(Self)
        }

        async fn create_message(
            &self,
            _system: &str,
            _messages: &[serde_json::Value],
            _model: &ModelId,
            _max_tokens: u32,
            _tools: &[crate::tool_executor::ToolInfo],
        ) -> Result<ApiResponse, crate::api_client::ApiError> {
            Ok(ApiResponse {
                content: "Answer.".into(),
                tool_calls: Vec::new(),
                usage: UsageSummary {
                    input_tokens: 1,
                    output_tokens: 1,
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
            _tools: &[crate::tool_executor::ToolInfo],
        ) -> std::pin::Pin<
            Box<dyn futures::Stream<Item = crate::api_client::StreamEvent> + Send + 'static>,
        > {
            Box::pin(futures::stream::iter(vec![
                StreamEvent::ThinkingDelta("Let me ".into()),
                StreamEvent::ThinkingDelta("look.".into()),
                StreamEvent::TextDelta("Answer.".into()),
                StreamEvent::StopReason("end_turn".into()),
                StreamEvent::StreamEnd,
            ]))
        }
    }

    let (tx, mut rx) = mpsc::unbounded_channel();
    let checker = PermissionChecker::new(PermissionMode::BypassPermissions);
    let mut engine = QueryEngine::new(
        Box::new(ThinkingMock),
        ModelId::sonnet(),
        SessionState::new(std::path::PathBuf::from("/tmp/test")),
        PermissionEngine::new(checker),
        tx,
    );
    engine.set_tool_executor(Box::new(StubOkToolExecutor));
    engine
        .submit_streaming("hi".into(), SubmitOptions::default())
        .await
        .expect("streaming turn");

    // The response still carries the block for the round trip…
    let stored = engine.session.messages.iter().find_map(|msg| {
        if let crate::types::MessageContent::Thinking(block) = &msg.content {
            Some(block.thinking.clone())
        } else {
            None
        }
    });
    assert_eq!(stored.as_deref(), Some("Let me look."));

    // …and the reader saw it as its own event, ahead of the answer.
    let mut thinking = String::new();
    let mut answer = String::new();
    let mut order = Vec::new();
    while let Ok(event) = rx.try_recv() {
        match event {
            EngineEvent::ThinkingDelta(text) => {
                thinking.push_str(&text);
                order.push("thinking");
            }
            EngineEvent::TextDelta(text) => {
                answer.push_str(&text);
                order.push("answer");
            }
            _ => {}
        }
    }
    assert_eq!(thinking, "Let me look.");
    assert_eq!(answer, "Answer.");
    assert_eq!(&order[..3], ["thinking", "thinking", "answer"]);
}

/// A session-level effort reaches the request the engine actually sends.
///
/// The engine builds a fresh [`RequestContext`] per turn, so an effort set
/// on it after construction must appear on the next request without the
/// client being rebuilt. That is the whole point of an in-session control:
/// the client was made at startup, before anyone could choose a level.
#[tokio::test]
async fn a_session_effort_is_stamped_on_the_next_request() {
    let (tx, _rx) = mpsc::unbounded_channel();
    let checker = PermissionChecker::new(PermissionMode::BypassPermissions);
    let mut engine = QueryEngine::new(
        Box::new(MockApiClient),
        ModelId::sonnet(),
        SessionState::new(std::path::PathBuf::from("/tmp/test")),
        PermissionEngine::new(checker),
        tx,
    );

    let before = engine.build_request_context(1, &SubmitOptions::default());
    assert!(before.reasoning_effort().is_none());

    engine.set_reasoning_effort(Some(ReasoningEffort::High));
    let after = engine.build_request_context(1, &SubmitOptions::default());
    assert_eq!(after.reasoning_effort(), Some(ReasoningEffort::High));

    // A per-turn choice still wins over the session default.
    let mut options = SubmitOptions::default();
    options
        .provider_hints
        .insert("reasoning_effort".to_string(), "low".to_string());
    let per_turn = engine.build_request_context(1, &options);
    assert_eq!(per_turn.reasoning_effort(), Some(ReasoningEffort::Low));

    // Clearing it goes back to the provider default.
    engine.set_reasoning_effort(None);
    let cleared = engine.build_request_context(1, &SubmitOptions::default());
    assert!(cleared.reasoning_effort().is_none());
}

#[test]
fn streaming_assembler_accumulates_thinking_and_signature() {
    let mut assembler = StreamingToolCallAssembler::new();
    assembler.process_event(StreamEvent::ThinkingDelta("Let me ".into()));
    assembler.process_event(StreamEvent::ThinkingDelta("think.".into()));
    assembler.process_event(StreamEvent::SignatureDelta("sig-".into()));
    assembler.process_event(StreamEvent::SignatureDelta("abc".into()));

    let thinking = assembler.thinking().expect("a thinking block");
    assert_eq!(thinking.thinking, "Let me think.");
    assert_eq!(thinking.signature, "sig-abc");
}

#[test]
fn streaming_assembler_assembles_tool_call_from_deltas() {
    let mut assembler = StreamingToolCallAssembler::new();
    assembler.process_event(StreamEvent::ToolCallBlockStart {
        id: "tc_1".into(),
        name: "read".into(),
    });
    assembler.process_event(StreamEvent::ToolCallInputDelta {
        id: "tc_1".into(),
        delta: r#"{"path":"test.txt"}"#.into(),
    });
    let completed = assembler.process_event(StreamEvent::ToolCallBlockEnd {
        id: "tc_1".into(),
        input: serde_json::json!({"path": "test.txt"}),
    });
    assert_eq!(completed.len(), 1);
    assert_eq!(completed[0].name, "read");
    assert!(assembler.has_tool_calls());
}

#[test]
fn streaming_assembler_finalizes_pending_on_stream_end() {
    let mut assembler = StreamingToolCallAssembler::new();
    assembler.process_event(StreamEvent::ToolCallBlockStart {
        id: "tc_2".into(),
        name: "bash".into(),
    });
    assembler.process_event(StreamEvent::ToolCallInputDelta {
        id: "tc_2".into(),
        delta: r#"{"command":"ls"}"#.into(),
    });
    // StreamEnd finalizes pending tool calls
    let finalized = assembler.process_event(StreamEvent::StreamEnd);
    assert_eq!(finalized.len(), 1);
    assert_eq!(finalized[0].name, "bash");
}

#[test]
fn streaming_assembler_no_tool_calls_for_text_only() {
    let mut assembler = StreamingToolCallAssembler::new();
    assembler.process_event(StreamEvent::TextDelta("text only".into()));
    assert!(!assembler.has_tool_calls());
    assert!(assembler.take_completed().is_empty());
}

#[test]
fn streaming_assembler_takes_completed() {
    let mut assembler = StreamingToolCallAssembler::new();
    assembler.process_event(StreamEvent::ToolCallBlockStart {
        id: "tc_1".into(),
        name: "read".into(),
    });
    let _c = assembler.process_event(StreamEvent::ToolCallBlockEnd {
        id: "tc_1".into(),
        input: serde_json::json!({}),
    });
    // take_completed returns already-completed calls
    let taken = assembler.take_completed();
    assert_eq!(taken.len(), 1);
    // Second take is empty
    assert!(assembler.take_completed().is_empty());
}

#[test]
fn provider_messages_prepend_thinking_and_merge_the_assistant_turn() {
    let thinking = ThinkingBlock {
        thinking: "I should read the file.".into(),
        signature: "sig-abc".into(),
    };
    let tool_call = ToolCall {
        id: "tc_1".into(),
        name: "Read".into(),
        input: serde_json::json!({"file_path": "src/lib.rs"}),
    };
    let messages = QueryEngine::provider_messages(&[
        Message::user("Read src/lib.rs"),
        Message {
            role: crate::types::Role::Assistant,
            content: crate::types::MessageContent::Thinking(thinking),
        },
        Message::assistant("I'll read it."),
        Message {
            role: crate::types::Role::Assistant,
            content: crate::types::MessageContent::ToolCall(tool_call),
        },
    ]);

    assert_eq!(messages.len(), 2, "one user turn, one assistant turn");
    let content = messages[1]["content"]
        .as_array()
        .expect("the assistant turn must be a block array");
    assert_eq!(
        content
            .iter()
            .map(|b| b["type"].as_str())
            .collect::<Vec<_>>(),
        vec![Some("thinking"), Some("text"), Some("tool_use")],
        "thinking, text, and tool_use are one assistant turn in order"
    );
    assert_eq!(content[0]["thinking"], "I should read the file.");
    assert_eq!(content[0]["signature"], "sig-abc");
    assert_eq!(content[1]["text"], "I'll read it.");
    assert_eq!(content[2]["id"], "tc_1");
}

#[test]
fn provider_messages_drop_pending_thinking_without_a_following_assistant() {
    let messages = QueryEngine::provider_messages(&[
        Message {
            role: crate::types::Role::Assistant,
            content: crate::types::MessageContent::Thinking(ThinkingBlock {
                thinking: "unfinished thought".into(),
                signature: "sig-abc".into(),
            }),
        },
        Message::user("next request"),
    ]);

    assert_eq!(messages.len(), 1, "the thinking block is not a message");
    assert_eq!(messages[0]["role"], "user");
    assert_eq!(messages[0]["content"], "next request");
}

#[test]
fn provider_messages_map_tool_result_to_user_role() {
    let tool_call = ToolCall {
        id: "tc_1".into(),
        name: "Read".into(),
        input: serde_json::json!({"file_path": "src/lib.rs"}),
    };
    let tool_result = ToolResult {
        tool_call_id: "tc_1".into(),
        output: "file body".into(),
        is_error: false,
        images: Vec::new(),
    };
    let messages = QueryEngine::provider_messages(&[
        Message::user("Read src/lib.rs"),
        Message {
            role: crate::types::Role::Assistant,
            content: crate::types::MessageContent::ToolCall(tool_call),
        },
        Message::tool(tool_result),
    ]);

    assert_eq!(messages.len(), 3);
    assert_eq!(messages[0]["role"], "user");
    assert_eq!(messages[1]["role"], "assistant");
    assert_eq!(messages[1]["content"][0]["type"], "tool_use");
    assert_eq!(messages[2]["role"], "user");
    assert_eq!(messages[2]["content"][0]["type"], "tool_result");
    assert_eq!(messages[2]["content"][0]["tool_use_id"], "tc_1");
}

/// Two calls in one assistant turn must arrive as two `tool_use` blocks
/// answered by two `tool_result` blocks in *one* following message.
#[test]
fn provider_messages_merge_parallel_tool_results() {
    let call = |id: &str| ToolCall {
        id: id.into(),
        name: "Read".into(),
        input: serde_json::json!({"file_path": "src/lib.rs"}),
    };
    let result = |id: &str| ToolResult {
        tool_call_id: id.into(),
        output: "denied".into(),
        is_error: true,
        images: Vec::new(),
    };

    let messages = QueryEngine::provider_messages(&[
        Message::user("read two files"),
        Message {
            role: crate::types::Role::Assistant,
            content: crate::types::MessageContent::ToolCall(call("tc_a")),
        },
        Message {
            role: crate::types::Role::Assistant,
            content: crate::types::MessageContent::ToolCall(call("tc_b")),
        },
        Message::tool(result("tc_a")),
        Message::tool(result("tc_b")),
    ]);

    assert_eq!(messages.len(), 3, "{messages:#?}");
    let tool_uses = messages[1]["content"].as_array().unwrap();
    assert_eq!(tool_uses.len(), 2);
    let tool_results = messages[2]["content"].as_array().unwrap();
    assert_eq!(tool_results.len(), 2);
    assert_eq!(tool_results[0]["tool_use_id"], "tc_a");
    assert_eq!(tool_results[1]["tool_use_id"], "tc_b");
}

/// An attached image joins the user turn it belongs to: the model has to
/// see the text and the picture as one message, which is what a screenshot
/// plus "what is wrong here" means.
#[test]
fn provider_messages_merge_an_attached_image_into_the_user_turn() {
    let messages = QueryEngine::provider_messages(&[
        Message::user("what is wrong with this?"),
        Message {
            role: crate::types::Role::User,
            content: crate::types::MessageContent::Image(crate::types::ImageBlock {
                media_type: "image/png".into(),
                data: "aGVsbG8=".into(),
            }),
        },
    ]);

    assert_eq!(messages.len(), 1, "one user turn: {}", messages.len());
    let content = messages[0]["content"]
        .as_array()
        .expect("text plus an image must be a block array");
    assert_eq!(content.len(), 2);
    assert_eq!(content[0]["type"], "text");
    assert_eq!(content[0]["text"], "what is wrong with this?");
    assert_eq!(content[1]["type"], "image");
    assert_eq!(content[1]["source"]["media_type"], "image/png");
    assert_eq!(content[1]["source"]["data"], "aGVsbG8=");
}

/// An image with no preceding user text still becomes a user turn of its
/// own rather than being dropped.
#[test]
fn provider_messages_keep_an_image_with_no_preceding_text() {
    let messages = QueryEngine::provider_messages(&[Message {
        role: crate::types::Role::User,
        content: crate::types::MessageContent::Image(crate::types::ImageBlock {
            media_type: "image/jpeg".into(),
            data: "aGVsbG8=".into(),
        }),
    }]);

    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0]["role"], "user");
    let content = messages[0]["content"].as_array().expect("block array");
    assert_eq!(content.len(), 1);
    assert_eq!(content[0]["type"], "image");
    // The same base64 must not also be sent as text.
    assert!(!messages[0].to_string().contains("\"text\""));
}

/// After a tool result, the image starts a new user message: the tool
/// result's blocks are already ordered for the provider and cannot be
/// mixed with turn content.
#[test]
fn provider_messages_do_not_merge_an_image_into_a_tool_result_message() {
    let tool_result = ToolResult {
        tool_call_id: "tc_1".into(),
        output: "done".into(),
        is_error: false,
        images: Vec::new(),
    };
    let messages = QueryEngine::provider_messages(&[
        Message::user("look"),
        Message {
            role: crate::types::Role::Tool,
            content: crate::types::MessageContent::ToolResult(tool_result),
        },
        Message {
            role: crate::types::Role::User,
            content: crate::types::MessageContent::Image(crate::types::ImageBlock {
                media_type: "image/png".into(),
                data: "aGVsbG8=".into(),
            }),
        },
    ]);

    assert_eq!(messages.len(), 3, "{messages:#?}");
    assert_eq!(messages[1]["content"][0]["type"], "tool_result");
    assert_eq!(messages[2]["role"], "user");
    assert_eq!(messages[2]["content"][0]["type"], "image");
}

#[test]
fn provider_messages_keep_consecutive_user_text_messages_separate() {
    let messages = QueryEngine::provider_messages(&[Message::user("one"), Message::user("two")]);
    assert_eq!(messages.len(), 2);
}

#[test]
fn provider_messages_serialize_tool_result_images_as_image_blocks() {
    let tool_result = ToolResult {
        tool_call_id: "tc_img".into(),
        output: "screenshot taken".into(),
        is_error: false,
        images: vec![crate::types::ImageBlock {
            media_type: "image/png".into(),
            data: "aGVsbG8=".into(),
        }],
    };
    let messages = QueryEngine::provider_messages(&[Message::tool(tool_result)]);

    let block = &messages[0]["content"][0];
    assert_eq!(block["type"], "tool_result");
    assert_eq!(block["tool_use_id"], "tc_img");
    let content = block["content"]
        .as_array()
        .expect("image results must use content blocks");
    assert_eq!(content.len(), 2);
    assert_eq!(content[0]["type"], "text");
    assert_eq!(content[0]["text"], "screenshot taken");
    assert_eq!(content[1]["type"], "image");
    assert_eq!(content[1]["source"]["type"], "base64");
    assert_eq!(content[1]["source"]["media_type"], "image/png");
    assert_eq!(content[1]["source"]["data"], "aGVsbG8=");
}

#[test]
fn provider_messages_omit_empty_text_before_image_blocks() {
    let tool_result = ToolResult {
        tool_call_id: "tc_img".into(),
        output: String::new(),
        is_error: false,
        images: vec![crate::types::ImageBlock {
            media_type: "image/jpeg".into(),
            data: "aGVsbG8=".into(),
        }],
    };
    let messages = QueryEngine::provider_messages(&[Message::tool(tool_result)]);

    let content = messages[0]["content"][0]["content"]
        .as_array()
        .expect("image results must use content blocks");
    assert_eq!(content.len(), 1);
    assert_eq!(content[0]["type"], "image");
}

/// The context-size line is checked before a request, not only after an
/// output-token budget trips. A small-window model with a large input must
/// compact before sending.
#[tokio::test]
async fn the_context_threshold_compacts_before_a_request() {
    let (tx, _rx) = mpsc::unbounded_channel();
    let checker = PermissionChecker::new(PermissionMode::BypassPermissions);
    let mut engine = QueryEngine::new(
        Box::new(MockApiClient),
        ModelId("unknown-small-window".into()),
        SessionState::new(std::path::PathBuf::from("/tmp/test")),
        PermissionEngine::new(checker),
        tx,
    );
    engine.set_tool_executor(Box::new(StubOkToolExecutor));

    let mut turn = TurnRuntime::new(TokenBudget::with_defaults());
    turn.messages
        .push(Message::user("the original request that must be preserved"));
    for i in 0..10 {
        turn.messages.push(Message {
            role: crate::types::Role::Assistant,
            content: crate::types::MessageContent::Text(format!(
                "assistant turn {i}: {}",
                "x".repeat(10_000)
            )),
        });
    }

    let before = PromptCompiler::estimate_message_tokens(&turn.messages);
    assert!(before > 16_000, "the test context is too small: {before}");

    let reason = engine
        .maybe_compact_on_threshold(&mut turn, &SubmitOptions::default(), 1)
        .await;
    assert!(
        reason.is_none(),
        "an over-line context was refused: {reason:?}"
    );

    let after = PromptCompiler::estimate_message_tokens(&turn.messages);
    assert!(
        after < before,
        "the context was not reduced: {before} -> {after}"
    );
    // This fixture was never sent, so there is no provider measurement and
    // the pass is judged on the unanchored line: it removes more than a
    // tenth but the request still sits just over the line, which is an
    // in-episode pass and spends a retry. Reaching the line ends the
    // episode and restores the budget — see
    // `a_pass_back_under_the_line_replenishes_the_recovery_budget`.
    assert_eq!(turn.recovery_count, 1, "the compaction was not recorded");
    assert_eq!(turn.compact_failures, 0);
}

/// A pass that brings the context back under the line ends the recovery
/// episode, and the retry budget belongs to the episode. A long headless
/// run is one engine turn for the whole task, so without this it could
/// compact only `max_recovery_retries` times in its entire life and then
/// died mid-work with "the compaction retry budget is spent" while its
/// context was still growing.
#[tokio::test]
async fn a_pass_back_under_the_line_replenishes_the_recovery_budget() {
    let (mut engine, _rx, _session) = make_test_engine();
    engine.learn_context_window(32_000);
    let max = engine.compact_config.max_recovery_retries;
    assert!(max > 0, "the fixture needs a real budget");

    let mut turn = TurnRuntime::new(TokenBudget::with_defaults());
    turn.messages = vec![Message::user("x".repeat(400_000))];
    turn.set_history_range(0, turn.messages.len());
    turn.recovery_count = max;

    let outcome = engine
        .finish_compaction(
            &mut turn,
            CompactResult {
                strategy: CompactStrategy::Auto,
                effective: CompactStrategy::Auto,
                messages: vec![Message::user("x".repeat(8_000))],
                tokens_removed: 0,
                boundary_inserted: false,
                boundary_index: None,
            },
            CompactTrigger::TokenThreshold,
            SummaryOutcome::NotRequested,
        )
        .await;

    assert!(
        matches!(outcome, CompactOutcome::Compacted { .. }),
        "{outcome:?}"
    );
    assert_eq!(
        turn.recovery_count, 0,
        "the episode ended under the line; the budget was not restored"
    );
}

/// A pass that removes a meaningful share but leaves the context over the
/// line is still inside the episode and spends a retry.
#[tokio::test]
async fn a_pass_that_stays_over_the_line_spends_a_recovery_retry() {
    let (mut engine, _rx, _session) = make_test_engine();
    engine.learn_context_window(32_000);

    let mut turn = TurnRuntime::new(TokenBudget::with_defaults());
    turn.messages = vec![Message::user("x".repeat(400_000))];
    turn.set_history_range(0, turn.messages.len());
    turn.recovery_count = 0;

    let outcome = engine
        .finish_compaction(
            &mut turn,
            CompactResult {
                strategy: CompactStrategy::Micro,
                effective: CompactStrategy::Micro,
                messages: vec![Message::user("x".repeat(320_000))],
                tokens_removed: 0,
                boundary_inserted: false,
                boundary_index: None,
            },
            CompactTrigger::TokenThreshold,
            SummaryOutcome::NotRequested,
        )
        .await;

    assert!(
        matches!(outcome, CompactOutcome::Compacted { .. }),
        "{outcome:?}"
    );
    assert_eq!(
        turn.recovery_count, 1,
        "a pass that stayed over the line must spend a retry"
    );
}

/// Compaction hands the replacement history to the session owner instead
/// of writing the transcript itself. The owner's sink appends by count
/// between turns; the engine rewriting the file underneath it made the
/// sink append its stale tail after the rewritten prefix, losing every
/// message between the two counts — and the `tool_use`/`tool_result`
/// pairs they held — from disk.
#[tokio::test]
async fn compaction_hands_the_history_to_the_owner_not_the_file() {
    let tmp = tempfile::tempdir().unwrap();
    let (mut engine, mut rx, _session) = make_test_engine();
    engine.set_transcript_path(tmp.path().to_path_buf());

    // A transcript the sink has "written": four lines on disk.
    let session_id = engine.session().session_id.to_string();
    let transcript = tmp.path().join(format!("{session_id}.jsonl"));
    let on_disk: Vec<Message> = (0..4).map(|i| Message::user(format!("kept {i}"))).collect();
    seed_transcript(&transcript, &on_disk);

    let mut turn = TurnRuntime::new(TokenBudget::with_defaults());
    turn.messages = vec![Message::user("x".repeat(400_000))];
    turn.set_history_range(0, turn.messages.len());

    let replacement = vec![Message::user("compacted"), Message::assistant("summary")];
    let outcome = engine
        .finish_compaction(
            &mut turn,
            CompactResult {
                strategy: CompactStrategy::Auto,
                effective: CompactStrategy::Auto,
                messages: replacement.clone(),
                tokens_removed: 0,
                boundary_inserted: false,
                boundary_index: None,
            },
            CompactTrigger::TokenThreshold,
            SummaryOutcome::NotRequested,
        )
        .await;
    assert!(
        matches!(outcome, CompactOutcome::Compacted { .. }),
        "{outcome:?}"
    );

    // The engine did not touch the file: the owner's sink still owns it.
    assert_eq!(
        std::fs::read_to_string(&transcript)
            .unwrap()
            .lines()
            .count(),
        4,
        "compaction must not write the transcript directly"
    );
    // The replacement went out as an event instead, and the backup the
    // owner's rewrite can lean on was still taken.
    let mut history_event = None;
    while let Ok(event) = rx.try_recv() {
        if let EngineEvent::HistoryRewritten { messages } = event {
            history_event = Some(messages);
        }
    }
    let announced = history_event.expect("the replacement was announced");
    let announced: Vec<String> = announced
        .iter()
        .map(|message| serde_json::to_string(message).unwrap())
        .collect();
    let replacement: Vec<String> = replacement
        .iter()
        .map(|message| serde_json::to_string(message).unwrap())
        .collect();
    assert_eq!(announced, replacement);
    assert!(
        std::fs::read_dir(tmp.path())
            .unwrap()
            .flatten()
            .any(|entry| entry.file_name().to_string_lossy().contains(".backup.")),
        "the pre-compact backup was still taken"
    );
}

/// `Reactive` compaction is reachable from the engine, not dead code: a
/// response that stopped on `max_tokens` while the context is over the
/// compact line selects it.
#[tokio::test]
async fn a_max_tokens_stop_over_the_line_selects_reactive_compaction() {
    let (tx, _rx) = mpsc::unbounded_channel();
    let checker = PermissionChecker::new(PermissionMode::BypassPermissions);
    let mut engine = QueryEngine::new(
        Box::new(MockApiClient),
        ModelId("unknown-small-window".into()),
        SessionState::new(std::path::PathBuf::from("/tmp/test")),
        PermissionEngine::new(checker),
        tx,
    );
    let (hooks, recorded) = RecordingHooks::new();
    engine.set_hooks(Arc::new(hooks));

    let mut turn = TurnRuntime::new(TokenBudget::with_defaults());
    turn.last_stop_reason = Some("max_tokens".into());
    turn.messages
        .push(Message::user("the original request that must be preserved"));
    for i in 0..10 {
        turn.messages.push(Message {
            role: crate::types::Role::Assistant,
            content: crate::types::MessageContent::Text(format!(
                "assistant turn {i}: {}",
                "x".repeat(10_000)
            )),
        });
    }

    let before = PromptCompiler::estimate_message_tokens(&turn.messages);
    assert!(before > 16_000, "the test context is too small: {before}");

    let reason = engine
        .maybe_compact_on_threshold(&mut turn, &SubmitOptions::default(), 1)
        .await;
    assert!(reason.is_none(), "the turn was blocked: {reason:?}");

    let events = recorded
        .lock()
        .expect("the recording hook lock is not poisoned");
    let strategy = events
        .iter()
        .find(|(name, _)| name == hook_events::PRE_COMPACT)
        .and_then(|(_, context)| context.get("strategy"))
        .cloned();
    assert_eq!(
        strategy.as_deref(),
        Some("Reactive"),
        "max_tokens did not select reactive compaction: {events:?}"
    );
}

#[test]
fn persist_assistant_tool_calls_records_tool_use_messages() {
    let (mut engine, _rx, _session) = make_test_engine();
    let mut turn = TurnRuntime::new(TokenBudget::with_defaults());
    let tool_call = ToolCall {
        id: "tc_1".into(),
        name: "Read".into(),
        input: serde_json::json!({"file_path": "src/lib.rs"}),
    };

    engine.persist_assistant_tool_calls(&mut turn, std::slice::from_ref(&tool_call));

    assert!(matches!(
        turn.messages.first(),
        Some(Message {
            role: crate::types::Role::Assistant,
            content: crate::types::MessageContent::ToolCall(tc),
        }) if tc.id == "tc_1"
    ));
    assert!(matches!(
        engine.session.messages.last(),
        Some(Message {
            role: crate::types::Role::Assistant,
            content: crate::types::MessageContent::ToolCall(tc),
        }) if tc.id == "tc_1"
    ));
}

// ─── Elicitation Integration ───────────────────────────────────────────

#[tokio::test]
async fn handle_elicitation_stores_response() {
    let (mut engine, _rx, _session) = make_test_engine();
    engine.set_elicitation_handler(Box::new(
        crate::elicitation::SdkElicitationHandler::default(),
    ));
    let budget = TokenBudget::with_defaults();
    let mut turn = TurnRuntime::new(budget);

    let result = engine
        .handle_elicitation(&mut turn, "elic_1".into(), "Which approach?".into())
        .await;
    // Default handler returns Cancelled
    assert!(matches!(result, ElicitationResult::Cancelled));
    // Turn state should be AwaitElicitation
    assert_eq!(turn.state, TurnState::AwaitElicitation);
}

/// An elicitation is bracketed by its two hooks: the ask, then the outcome
/// that came back.
#[tokio::test]
async fn elicitation_hooks_bracket_the_request() {
    let (mut engine, _rx, _session) = make_test_engine();
    // The default handler reads stdin, which never reaches EOF under a CI
    // runner. Use the SDK handler, which answers without a console.
    engine.set_elicitation_handler(Box::new(
        crate::elicitation::SdkElicitationHandler::default(),
    ));
    let (hooks, recorded) = RecordingHooks::new();
    engine.set_hooks(Arc::new(hooks));
    let mut turn = TurnRuntime::new(TokenBudget::with_defaults());

    engine
        .handle_elicitation(&mut turn, "elic_1".into(), "Which approach?".into())
        .await;

    let events = recorded
        .lock()
        .expect("the recording hook lock is not poisoned");
    let ask = events
        .iter()
        .find(|(name, _)| name == hook_events::ELICITATION)
        .unwrap_or_else(|| panic!("the Elicitation hook did not fire: {events:?}"));
    assert_eq!(
        ask.1.get("elicitation_id").map(String::as_str),
        Some("elic_1")
    );
    assert_eq!(
        ask.1.get("message").map(String::as_str),
        Some("Which approach?")
    );

    let outcome = events
        .iter()
        .find(|(name, _)| name == hook_events::ELICITATION_RESULT)
        .unwrap_or_else(|| panic!("the ElicitationResult hook did not fire: {events:?}"));
    assert_eq!(
        outcome.1.get("elicitation_id").map(String::as_str),
        Some("elic_1")
    );
    assert_eq!(
        outcome.1.get("outcome").map(String::as_str),
        Some("cancelled")
    );
}

/// A session runs its `SessionStart` hook once, on its first turn, with the
/// session it is starting.
#[tokio::test]
async fn session_start_fires_once_with_the_session_it_starts() {
    let (mut engine, recorded) = engine_with_recording_hooks(Box::new(MockApiClient));
    let session_id = engine.session.session_id.to_string();

    engine.fire_session_start_hook().await;
    engine.fire_session_start_hook().await;

    let events = recorded
        .lock()
        .expect("the recording hook lock is not poisoned");
    let starts: Vec<_> = events
        .iter()
        .filter(|(name, _)| name == hook_events::SESSION_START)
        .collect();
    assert_eq!(starts.len(), 1, "SessionStart must fire once: {events:?}");
    assert_eq!(
        starts[0].1.get("session_id").map(String::as_str),
        Some(session_id.as_str())
    );
    assert!(
        starts[0].1.contains_key("cwd"),
        "SessionStart should see the working directory: {starts:?}"
    );
}

/// A session fires `SessionEnd` once, however many close paths reach it.
///
/// The interactive exit, a headless run's last turn, an interrupt and the
/// REPL's shutdown path each call this. A hook that appends a record must
/// see one call, not one per path, so the engine latches on the first.
#[tokio::test]
async fn session_end_fires_once_however_many_close_paths_reach_it() {
    let (engine, recorded) = engine_with_recording_hooks(Box::new(MockApiClient));
    let session_id = engine.session.session_id.to_string();

    engine.fire_session_end_hook("completed").await;
    engine.fire_session_end_hook("interrupted").await;
    engine.fire_session_end_hook("error").await;

    let events = recorded
        .lock()
        .expect("the recording hook lock is not poisoned");
    let ends: Vec<_> = events
        .iter()
        .filter(|(name, _)| name == hook_events::SESSION_END)
        .collect();
    assert_eq!(ends.len(), 1, "SessionEnd must fire once: {events:?}");
    assert_eq!(
        ends[0].1.get("session_id").map(String::as_str),
        Some(session_id.as_str())
    );
    assert_eq!(
        ends[0].1.get("reason").map(String::as_str),
        Some("completed"),
        "the first close path names how the session ended"
    );
    assert!(
        ends[0].1.contains_key("cwd"),
        "SessionEnd should see the working directory: {ends:?}"
    );
    assert!(
        ends[0].1.contains_key("turns"),
        "SessionEnd should see the turn count: {ends:?}"
    );
}

/// A `SessionStart` hook's `watchPaths` join the static `watch`
/// configuration, in that order, with duplicates removed. The merged list
/// is what the session hands to a file watcher.
#[tokio::test]
async fn session_start_watch_paths_merge_with_static_configuration() {
    struct WatchHooks {
        session: Vec<String>,
        statically_configured: Vec<String>,
    }

    #[async_trait::async_trait]
    impl HookExecutor for WatchHooks {
        async fn fire_hook(
            &self,
            event_name: &str,
            _input: &str,
            _context: &HashMap<String, String>,
        ) -> HookFireResult {
            if event_name == hook_events::SESSION_START {
                HookFireResult {
                    watch_paths: self.session.clone(),
                    ..HookFireResult::default()
                }
            } else {
                HookFireResult::default()
            }
        }

        fn watch_paths(&self) -> Vec<String> {
            self.statically_configured.clone()
        }
    }

    let temp = std::env::temp_dir();
    let static_path = temp
        .join("codape-static-watch")
        .to_string_lossy()
        .into_owned();
    let session_path = temp
        .join("codape-session-watch")
        .to_string_lossy()
        .into_owned();
    let duplicate = static_path.clone();

    let (mut engine, _recorded) = engine_with_recording_hooks(Box::new(MockApiClient));
    engine.set_hooks(Arc::new(WatchHooks {
        session: vec![session_path.clone(), duplicate],
        statically_configured: vec![static_path.clone()],
    }));

    // Static configuration is visible before the session starts; the
    // session's own paths appear once `SessionStart` has run.
    assert_eq!(engine.watch_paths(), vec![static_path.clone()]);
    engine.ensure_session_started().await;
    assert_eq!(
        engine.watch_paths(),
        vec![static_path, session_path],
        "the watched paths must merge the static and session lists without duplicates"
    );

    // The accessor hands out a clone of the same executor.
    let executor = engine.hook_executor();
    let fired = executor
        .fire_hook("FileChanged", "{}", &HashMap::new())
        .await;
    assert!(!fired.failed);
}

#[test]
fn query_engine_has_default_elicitation_handler() {
    let (mut engine, _rx, _session) = make_test_engine();
    // Can set a custom handler
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    engine.set_elicitation_handler(Box::new(crate::elicitation::SdkElicitationHandler::new(tx)));
    // Handler was set without error
}

#[tokio::test]
async fn elicitation_heuristic_triggers_in_execute_turn() {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    struct StatefulMock {
        call_count: Arc<AtomicUsize>,
    }

    #[async_trait::async_trait]
    impl ApiClient for StatefulMock {
        fn clone_box(&self) -> Box<dyn ApiClient> {
            Box::new(Self {
                call_count: Arc::clone(&self.call_count),
            })
        }

        async fn create_message(
            &self,
            _system: &str,
            _messages: &[serde_json::Value],
            _model: &ModelId,
            _max_tokens: u32,
            _tools: &[crate::tool_executor::ToolInfo],
        ) -> Result<ApiResponse, crate::api_client::ApiError> {
            let count = self.call_count.fetch_add(1, Ordering::SeqCst);
            if count == 0 {
                Ok(ApiResponse {
                    content: "Which approach would you prefer?".into(),
                    tool_calls: Vec::new(),
                    usage: UsageSummary {
                        input_tokens: 100,
                        output_tokens: 50,
                        cache_read_tokens: 0,
                        cache_creation_tokens: 0,
                    },
                    stop_reason: "end_turn".into(),
                    thinking: None,
                    server_blocks: Vec::new(),
                })
            } else {
                Ok(ApiResponse {
                    content: "Using approach A.".into(),
                    tool_calls: Vec::new(),
                    usage: UsageSummary {
                        input_tokens: 100,
                        output_tokens: 50,
                        cache_read_tokens: 0,
                        cache_creation_tokens: 0,
                    },
                    stop_reason: "end_turn".into(),
                    thinking: None,
                    server_blocks: Vec::new(),
                })
            }
        }

        async fn create_message_streaming(
            &self,
            _system: &str,
            _messages: &[serde_json::Value],
            _model: &ModelId,
            _max_tokens: u32,
            _tools: &[crate::tool_executor::ToolInfo],
        ) -> std::pin::Pin<Box<dyn futures::Stream<Item = StreamEvent> + Send + 'static>> {
            let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
            let _ = tx.send(StreamEvent::StreamEnd);
            Box::pin(futures::stream::unfold(rx, |mut rx| async move {
                rx.recv().await.map(|item| (item, rx))
            }))
        }
    }

    struct TestElicitationHandler;

    #[async_trait::async_trait]
    impl ElicitationHandler for TestElicitationHandler {
        async fn request(
            &self,
            _questions: Vec<crate::elicitation::ElicitationQuestion>,
        ) -> ElicitationResult {
            ElicitationResult::Responded(crate::elicitation::ElicitationResponse {
                request_id: "elic_1".into(),
                selected: vec!["Approach A".into()],
                other_text: None,
            })
        }
    }

    let (tx, _rx) = mpsc::unbounded_channel();
    let checker = PermissionChecker::new(PermissionMode::BypassPermissions);
    let perm_engine = PermissionEngine::new(checker);
    let session = SessionState::new(std::path::PathBuf::from("/tmp/test"));
    let api = StatefulMock {
        call_count: Arc::new(AtomicUsize::new(0)),
    };
    let mut engine = QueryEngine::new(Box::new(api), ModelId::sonnet(), session, perm_engine, tx);
    engine.set_tool_executor(Box::new(StubOkToolExecutor));
    engine.set_elicitation_handler(Box::new(TestElicitationHandler));

    let budget = TokenBudget::with_defaults();
    let mut turn = TurnRuntime::new(budget);
    let options = SubmitOptions {
        handle_elicitation: true,
        ..Default::default()
    };

    let reason = engine.execute_turn(&mut turn, &options, 1).await.unwrap();

    assert_eq!(reason, TerminalReason::Completed);

    // turn.messages should contain the user clarification and second assistant response
    let user_texts: Vec<String> = turn
        .messages
        .iter()
        .filter_map(|m| match (&m.role, &m.content) {
            (crate::types::Role::User, crate::types::MessageContent::Text(t)) => Some(t.clone()),
            _ => None,
        })
        .collect();
    assert!(
        user_texts.iter().any(|t| t == "Approach A"),
        "expected user clarification in turn messages"
    );

    let assistant_texts: Vec<String> = turn
        .messages
        .iter()
        .filter_map(|m| match (&m.role, &m.content) {
            (crate::types::Role::Assistant, crate::types::MessageContent::Text(t)) => {
                Some(t.clone())
            }
            _ => None,
        })
        .collect();
    assert_eq!(
        assistant_texts.len(),
        2,
        "expected two assistant messages: question and answer"
    );
    assert_eq!(assistant_texts[1], "Using approach A.");

    // session.messages should contain the user clarification
    assert!(
        engine.session.messages.iter().any(|m| {
            matches!(&m.content, crate::types::MessageContent::Text(t) if t == "Approach A")
        }),
        "expected user clarification in session messages"
    );
}

// ─── Transcript Persistence ────────────────────────────────────────────

#[test]
fn set_transcript_path_stores_path() {
    let (mut engine, _rx, _session) = make_test_engine();
    engine.set_transcript_path(PathBuf::from("/tmp/transcripts"));
    // Path was set without error
    assert!(engine.transcript_path.is_some());
}

#[test]
fn transcript_path_defaults_to_none() {
    let (engine, _rx, _session) = make_test_engine();
    assert!(engine.transcript_path.is_none());
}

// ─── Provider stop reasons ─────────────────────────────────────────────

/// A stop reason is read for what it asks the loop to do.
#[test]
fn a_stop_reason_says_what_the_loop_does_next() {
    assert_eq!(classify_stop_reason("tool_use"), StopDisposition::RunTools);
    assert_eq!(
        classify_stop_reason("tool_calls"),
        StopDisposition::RunTools
    );
    assert_eq!(classify_stop_reason("pause_turn"), StopDisposition::Resume);
    assert_eq!(classify_stop_reason("compaction"), StopDisposition::Resume);

    // Anything not named is the end of the turn — including a reason a
    // provider invents next, which must not make the loop re-request.
    for ending in ["end_turn", "max_tokens", "length", "refusal", "stop", ""] {
        assert_eq!(
            classify_stop_reason(ending),
            StopDisposition::Stop,
            "{ending:?}"
        );
    }
}

/// A paused turn is reported as one to resume, not as a finished answer.
/// `reason_for` used to special-case only `max_tokens`; every other reason
/// became `Completed`, so a `pause_turn` ended the run mid-answer.
#[test]
fn a_paused_turn_is_not_reported_as_finished() {
    for paused in ["pause_turn", "compaction"] {
        assert!(
            matches!(
                QueryEngine::reason_for(paused, true),
                TerminalReason::Resume
            ),
            "{paused} should resume"
        );
    }
    for finished in ["end_turn", "refusal", "stop", ""] {
        assert!(
            matches!(
                QueryEngine::reason_for(finished, true),
                TerminalReason::Completed
            ),
            "{finished} should finish"
        );
    }
    assert!(matches!(
        QueryEngine::reason_for("max_tokens", true),
        TerminalReason::TokenLimitStop { .. }
    ));
}

/// A resumed turn runs again, but a provider that only ever pauses cannot
/// spin the loop forever.
#[test]
fn a_paused_turn_runs_again_until_the_bound() {
    assert!(matches!(
        next_loop_step(&TerminalReason::Resume, false, 0),
        LoopStep::Continue
    ));
    assert!(matches!(
        next_loop_step(&TerminalReason::Resume, false, MAX_PROVIDER_RESUMES - 1),
        LoopStep::Continue
    ));
    assert!(matches!(
        next_loop_step(&TerminalReason::Resume, false, MAX_PROVIDER_RESUMES),
        LoopStep::Break(TerminalReason::Completed)
    ));

    // The older rule still holds: a turn that ended on a tool result is
    // not finished, the model has not seen the result yet.
    assert!(matches!(
        next_loop_step(&TerminalReason::Completed, true, 0),
        LoopStep::Continue
    ));
    assert!(matches!(
        next_loop_step(&TerminalReason::Completed, false, 0),
        LoopStep::Break(TerminalReason::Completed)
    ));
}

/// The provider-resume cap bounds consecutive pauses, not every pause in
/// the run: a normal turn between two pauses resets the count.
#[test]
fn provider_resumes_are_consecutive() {
    let mut resumes = 0;
    for _ in 0..3 {
        track_provider_resumes(&TerminalReason::Resume, &mut resumes);
    }
    assert_eq!(resumes, 3);

    track_provider_resumes(&TerminalReason::Completed, &mut resumes);
    assert_eq!(resumes, 0, "a completed turn resets the pause count");

    track_provider_resumes(&TerminalReason::Resume, &mut resumes);
    assert_eq!(resumes, 1);
}

/// An error reason ends the run.
///
/// The loop used to have no `Error` arm, so it fell through to
/// `LoopStep::Continue`: a turn blocked on context re-ran forever because
/// `turn.reset()` cleared the state and `max_turns` defaults to 0.
#[test]
fn an_error_reason_breaks_the_turn_loop() {
    assert!(matches!(
        next_loop_step(
            &TerminalReason::Error("context window is full".into()),
            false,
            0
        ),
        LoopStep::Break(TerminalReason::Error(_))
    ));
    // The `Completed`-on-a-tool-result rule must not rescue an error: the
    // model has not seen the result only when there is a next request.
    assert!(matches!(
        next_loop_step(&TerminalReason::Error("bad request".into()), true, 0),
        LoopStep::Break(TerminalReason::Error(_))
    ));
}

/// Answers with the next stop reason from a fixed list, one per request,
/// and counts the requests.
struct StopReasonSequenceMock {
    reasons: Vec<String>,
    calls: Arc<std::sync::atomic::AtomicUsize>,
}

impl StopReasonSequenceMock {
    fn next_reason(&self) -> String {
        let n = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.reasons
            .get(n)
            .or_else(|| self.reasons.last())
            .cloned()
            .unwrap_or_else(|| "end_turn".to_string())
    }
}

#[async_trait::async_trait]
impl ApiClient for StopReasonSequenceMock {
    fn clone_box(&self) -> Box<dyn ApiClient> {
        Box::new(Self {
            reasons: self.reasons.clone(),
            calls: Arc::clone(&self.calls),
        })
    }

    async fn create_message(
        &self,
        _system: &str,
        _messages: &[serde_json::Value],
        _model: &ModelId,
        _max_tokens: u32,
        _tools: &[crate::tool_executor::ToolInfo],
    ) -> Result<ApiResponse, crate::api_client::ApiError> {
        let n = self.calls.load(std::sync::atomic::Ordering::SeqCst);
        Ok(ApiResponse {
            content: format!("answer {n}"),
            tool_calls: Vec::new(),
            usage: UsageSummary {
                input_tokens: 10,
                output_tokens: 5,
                cache_read_tokens: 0,
                cache_creation_tokens: 0,
            },
            stop_reason: self.next_reason(),
            thinking: None,
            server_blocks: Vec::new(),
        })
    }

    async fn create_message_streaming(
        &self,
        system: &str,
        messages: &[serde_json::Value],
        model: &ModelId,
        max_tokens: u32,
        tools: &[crate::tool_executor::ToolInfo],
    ) -> std::pin::Pin<
        Box<dyn futures::Stream<Item = crate::api_client::StreamEvent> + Send + 'static>,
    > {
        let response = self
            .create_message(system, messages, model, max_tokens, tools)
            .await
            .expect("the sequence mock answers");
        Box::pin(futures::stream::iter(vec![
            crate::api_client::StreamEvent::TextDelta(response.content),
            crate::api_client::StreamEvent::StopReason(response.stop_reason),
            crate::api_client::StreamEvent::StreamEnd,
        ]))
    }
}

fn sequence_engine(reasons: &[&str]) -> (QueryEngine, Arc<std::sync::atomic::AtomicUsize>) {
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let (tx, _rx) = mpsc::unbounded_channel();
    let session = SessionState::new(std::path::PathBuf::from("/tmp/test"));
    let checker = PermissionChecker::new(PermissionMode::BypassPermissions);
    let engine = QueryEngine::new(
        Box::new(StopReasonSequenceMock {
            reasons: reasons.iter().map(|r| (*r).to_string()).collect(),
            calls: Arc::clone(&calls),
        }),
        ModelId::sonnet(),
        session,
        PermissionEngine::new(checker),
        tx,
    );
    (engine, calls)
}

/// A `pause_turn` is a pause, not an ending: the request is sent again and
/// the run reports the reason that really ended it.
#[tokio::test]
async fn a_paused_turn_is_resumed_rather_than_reported_as_an_answer() {
    let (mut engine, calls) = sequence_engine(&["pause_turn", "end_turn"]);
    let reason = engine
        .submit("go".into(), SubmitOptions::default())
        .await
        .unwrap();
    assert!(matches!(reason, TerminalReason::Completed), "{reason:?}");
    assert_eq!(
        calls.load(std::sync::atomic::Ordering::SeqCst),
        2,
        "the paused turn should have been requested again"
    );
}

/// The streaming path resumes a paused turn too.
#[tokio::test]
async fn a_paused_turn_is_resumed_on_the_streaming_path() {
    let (mut engine, calls) = sequence_engine(&["compaction", "end_turn"]);
    let reason = engine
        .submit_streaming("go".into(), SubmitOptions::default())
        .await
        .unwrap();
    assert!(matches!(reason, TerminalReason::Completed), "{reason:?}");
    assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 2);
}

/// A provider that only ever pauses stops at the bound rather than
/// spinning.
#[tokio::test]
async fn a_provider_that_only_pauses_does_not_loop_forever() {
    let (mut engine, calls) = sequence_engine(&["pause_turn"]);
    let reason = engine
        .submit("go".into(), SubmitOptions::default())
        .await
        .unwrap();
    assert!(matches!(reason, TerminalReason::Completed), "{reason:?}");
    assert_eq!(
        calls.load(std::sync::atomic::Ordering::SeqCst),
        MAX_PROVIDER_RESUMES as usize + 1
    );
}

/// Hook events recorded by [`RecordingHooks`].
type RecordedEvents = Arc<std::sync::Mutex<Vec<(String, HashMap<String, String>)>>>;

/// An engine on the conservative 32K unknown-model window whose compaction
/// retry budget is spent, so the blocked line is reported immediately
/// without attempting a compaction.
fn blocked_context_engine() -> (
    QueryEngine,
    Arc<std::sync::atomic::AtomicUsize>,
    RecordedEvents,
) {
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let (tx, _rx) = mpsc::unbounded_channel();
    let checker = PermissionChecker::new(PermissionMode::BypassPermissions);
    let mut engine = QueryEngine::new(
        Box::new(StopReasonSequenceMock {
            reasons: vec!["end_turn".into()],
            calls: Arc::clone(&calls),
        }),
        ModelId("unknown-small-window".into()),
        SessionState::new(std::path::PathBuf::from("/tmp/test")),
        PermissionEngine::new(checker),
        tx,
    );
    // Ignore ambient context-window overrides, then state the window as a
    // provider would. A guessed window never enforces the blocked line, so
    // the test has to hand the engine a real one to exercise that path.
    engine.set_context_window_resolver(ContextWindowResolver::new(
        crate::types::ContextWindowOverrides::default(),
        crate::types::ContextWindowOverrides::default(),
        crate::types::ContextWindowOverrides::default(),
        crate::types::ContextWindowOverrides::default(),
    ));
    engine.learn_context_window(32_000);
    engine.compact_config.max_recovery_retries = 0;

    let (hooks, recorded) = RecordingHooks::new();
    engine.set_hooks(Arc::new(hooks));
    (engine, calls, recorded)
}

/// A turn blocked on context ends after one turn: before `Error` was a
/// breaking reason, the loop reset the turn and re-ran the same
/// un-sendable request forever.
#[tokio::test]
async fn a_context_blocked_turn_does_not_send_a_request_or_run_again() {
    let (mut engine, calls, recorded) = blocked_context_engine();
    // ~50K estimated tokens, past the 29K blocked line of a 32K window.
    engine
        .session
        .messages
        .push(Message::user("x".repeat(200_000)));

    // Bounds the pre-fix fall-through at turn 2 instead of hanging: the
    // old behaviour reported `MaxTurnsReached`, not the context error.
    let options = SubmitOptions {
        max_turns: 1,
        ..SubmitOptions::default()
    };

    let reason = engine.submit("go".into(), options).await.unwrap();

    assert!(
        matches!(reason, TerminalReason::Error(_)),
        "the blocked turn did not terminate with the context error: {reason:?}"
    );
    assert_eq!(
        calls.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "a blocked context was sent to the provider"
    );

    let stop_ran = {
        let events = recorded
            .lock()
            .expect("the recording hook lock is not poisoned");
        events.iter().any(|(name, _)| name == hook_events::STOP)
    };
    let turn_end_ran = {
        let events = recorded
            .lock()
            .expect("the recording hook lock is not poisoned");
        events.iter().any(|(name, _)| name == hook_events::TURN_END)
    };
    assert!(stop_ran, "Stop hooks did not run for the blocked turn");
    assert!(
        turn_end_ran,
        "TurnEnd hooks did not run for the blocked turn"
    );
}

/// The blocked turn leaves the runtime terminal rather than in a state the
/// loop can reset and run again.
#[tokio::test]
async fn a_context_blocked_turn_is_left_terminal() {
    let (mut engine, calls, _recorded) = blocked_context_engine();
    let mut turn = TurnRuntime::new(TokenBudget::with_defaults());
    turn.messages.push(Message::user("x".repeat(200_000)));

    let reason = engine
        .execute_turn(&mut turn, &SubmitOptions::default(), 1)
        .await
        .expect("a blocked context returns a reason, not a fatal error");

    assert!(matches!(reason, TerminalReason::Error(_)), "{reason:?}");
    assert!(
        turn.state.is_terminal(),
        "the blocked turn was left in {:?}",
        turn.state
    );
    assert!(
        matches!(turn.terminal_reason, Some(TerminalReason::Error(_))),
        "the blocked turn has no terminal reason: {:?}",
        turn.terminal_reason
    );
    assert_eq!(
        calls.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "a blocked context was sent to the provider"
    );
}

/// A blocked context closes through `finish_turn`, and the move into the
/// closing state is one the graph allows. Before the fix this recorded
/// `RunPreSubmitHooks -> StopHooks`, which `can_transition_to` refuses.
#[tokio::test]
async fn a_context_blocked_turn_only_makes_legal_moves() {
    let (mut engine, _calls, _recorded) = blocked_context_engine();
    let mut turn = TurnRuntime::new(TokenBudget::with_defaults());
    turn.messages.push(Message::user("x".repeat(200_000)));

    let _ = take_recorded_transitions();
    let reason = engine
        .execute_turn(&mut turn, &SubmitOptions::default(), 1)
        .await
        .expect("a blocked context returns a reason, not a fatal error");

    assert!(matches!(reason, TerminalReason::Error(_)), "{reason:?}");
    let recorded = take_recorded_transitions();
    assert!(
        recorded
            .iter()
            .any(|(from, to)| matches!(from, TurnState::RunPreSubmitHooks)
                && matches!(to, TurnState::CompactRecovery)),
        "the blocked turn did not route through CompactRecovery: {recorded:?}"
    );
    assert!(
        recorded
            .iter()
            .any(|(_, to)| matches!(to, TurnState::StopHooks)),
        "the blocked turn never entered StopHooks: {recorded:?}"
    );
    for (from, to) in &recorded {
        assert!(
            from.can_transition_to(*to),
            "a blocked turn went {} -> {}, which the graph refuses",
            from.as_str(),
            to.as_str()
        );
    }
}

// ─── Mid-stream interruption recovery ──────────────────────────────────

/// Merge keeps a prefix from being delivered twice and never loses text.
#[test]
fn a_retry_that_repeats_the_opening_does_not_repeat_it_to_the_reader() {
    assert_eq!(
        merge_stream_text("The answer is ", "The answer is 42."),
        "The answer is 42."
    );
    assert_eq!(merge_stream_text("abc", "ab"), "abc");
    assert_eq!(merge_stream_text("", "abc"), "abc");
    // A retry that picks up past the cut, or diverges, keeps both — text
    // already delivered is never dropped.
    assert_eq!(merge_stream_text("abc", "def"), "abcdef");
}

/// The incremental merger skips an opening the retry repeats, then emits
/// the rest once — it does not re-append the attempt's prefix per delta.
#[test]
fn an_identical_retry_opening_is_merged_incrementally() {
    let mut merger = StreamTextMerger::new();
    assert_eq!(
        merger.push_delta("The answer is ").as_deref(),
        Some("The answer is ")
    );

    merger.begin_attempt();
    assert_eq!(
        merger.push_delta("The answer is 42.").as_deref(),
        Some("42.")
    );
    assert_eq!(merger.delivered(), "The answer is 42.");
}

/// A retry that diverges immediately hands back only each newly arrived
/// fragment: `x`, then `y`, then `z`, never `x`, `xy`, `xyz`.
#[test]
fn a_divergent_retry_is_merged_incrementally() {
    let mut merger = StreamTextMerger::new();
    assert_eq!(merger.push_delta("abc").as_deref(), Some("abc"));

    merger.begin_attempt();
    assert_eq!(merger.push_delta("x").as_deref(), Some("x"));
    assert_eq!(merger.push_delta("y").as_deref(), Some("y"));
    assert_eq!(merger.push_delta("z").as_deref(), Some("z"));

    assert_eq!(merger.delivered(), "abcxyz");
}

/// A stream that dies mid-answer is re-requested, and what it already
/// delivered reaches the reader once. The old recovery re-requested from
/// scratch and threw the partial text away.
#[tokio::test]
async fn a_stream_that_dies_mid_answer_keeps_what_it_delivered() {
    struct InterruptedStreamMock {
        attempts: Arc<std::sync::atomic::AtomicUsize>,
    }

    #[async_trait::async_trait]
    impl ApiClient for InterruptedStreamMock {
        fn clone_box(&self) -> Box<dyn ApiClient> {
            Box::new(Self {
                attempts: Arc::clone(&self.attempts),
            })
        }

        async fn create_message(
            &self,
            _system: &str,
            _messages: &[serde_json::Value],
            _model: &ModelId,
            _max_tokens: u32,
            _tools: &[crate::tool_executor::ToolInfo],
        ) -> Result<ApiResponse, crate::api_client::ApiError> {
            Ok(ApiResponse {
                content: "fallback".into(),
                tool_calls: Vec::new(),
                usage: UsageSummary {
                    input_tokens: 1,
                    output_tokens: 1,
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
            _tools: &[crate::tool_executor::ToolInfo],
        ) -> std::pin::Pin<
            Box<dyn futures::Stream<Item = crate::api_client::StreamEvent> + Send + 'static>,
        > {
            let n = self
                .attempts
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if n == 0 {
                // The connection dies with the answer half-delivered.
                Box::pin(futures::stream::iter(vec![
                    StreamEvent::TextDelta("The answer is ".into()),
                    StreamEvent::Error(crate::api_client::ApiError::Transport {
                        kind: crate::api_client::TransportError::Other,
                        class: crate::api_client::ErrorClass::Stream,
                        message: "connection reset mid-body".into(),
                    }),
                ]))
            } else {
                Box::pin(futures::stream::iter(vec![
                    StreamEvent::TextDelta("The answer is 42.".into()),
                    StreamEvent::StopReason("end_turn".into()),
                    StreamEvent::StreamEnd,
                ]))
            }
        }
    }

    let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let (tx, mut rx) = mpsc::unbounded_channel();
    let session = SessionState::new(std::path::PathBuf::from("/tmp/test"));
    let checker = PermissionChecker::new(PermissionMode::BypassPermissions);
    let mut engine = QueryEngine::new(
        Box::new(InterruptedStreamMock {
            attempts: Arc::clone(&attempts),
        }),
        ModelId::sonnet(),
        session,
        PermissionEngine::new(checker),
        tx,
    );

    let reason = engine
        .submit_streaming("go".into(), SubmitOptions::default())
        .await
        .unwrap();
    assert!(matches!(reason, TerminalReason::Completed), "{reason:?}");
    assert_eq!(
        attempts.load(std::sync::atomic::Ordering::SeqCst),
        2,
        "the cut stream should have been re-requested"
    );

    let mut delivered = String::new();
    let mut interrupts: Vec<(bool, usize)> = Vec::new();
    while let Ok(event) = rx.try_recv() {
        match event {
            EngineEvent::TextDelta(text) => delivered.push_str(&text),
            EngineEvent::StreamInterrupted {
                will_retry,
                partial_len,
                ..
            } => interrupts.push((will_retry, partial_len)),
            _ => {}
        }
    }

    assert_eq!(
        delivered, "The answer is 42.",
        "the reader should see the answer once, not twice"
    );
    assert_eq!(
        interrupts,
        vec![(true, "The answer is ".len())],
        "the interruption should be reported as one that will retry"
    );
}

/// A retry that diverges after a partial answer emits each new fragment
/// once. The old per-delta merge re-applied the accumulated attempt, so
/// the reader saw `x`, then `xy`, then `xyz` — and the output grew
/// quadratically with the retry's length.
#[tokio::test]
async fn a_divergent_retry_emits_each_fragment_once() {
    struct DivergingRetryMock {
        attempts: Arc<std::sync::atomic::AtomicUsize>,
    }

    #[async_trait::async_trait]
    impl ApiClient for DivergingRetryMock {
        fn clone_box(&self) -> Box<dyn ApiClient> {
            Box::new(Self {
                attempts: Arc::clone(&self.attempts),
            })
        }

        async fn create_message(
            &self,
            _system: &str,
            _messages: &[serde_json::Value],
            _model: &ModelId,
            _max_tokens: u32,
            _tools: &[crate::tool_executor::ToolInfo],
        ) -> Result<ApiResponse, crate::api_client::ApiError> {
            Ok(ApiResponse {
                content: "fallback".into(),
                tool_calls: Vec::new(),
                usage: UsageSummary {
                    input_tokens: 1,
                    output_tokens: 1,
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
            _tools: &[crate::tool_executor::ToolInfo],
        ) -> std::pin::Pin<
            Box<dyn futures::Stream<Item = crate::api_client::StreamEvent> + Send + 'static>,
        > {
            let n = self
                .attempts
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if n == 0 {
                Box::pin(futures::stream::iter(vec![
                    StreamEvent::TextDelta("abc".into()),
                    StreamEvent::Error(crate::api_client::ApiError::Transport {
                        kind: crate::api_client::TransportError::Other,
                        class: crate::api_client::ErrorClass::Stream,
                        message: "connection reset mid-body".into(),
                    }),
                ]))
            } else {
                Box::pin(futures::stream::iter(vec![
                    StreamEvent::TextDelta("x".into()),
                    StreamEvent::TextDelta("y".into()),
                    StreamEvent::TextDelta("z".into()),
                    StreamEvent::StopReason("end_turn".into()),
                    StreamEvent::StreamEnd,
                ]))
            }
        }
    }

    let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let (tx, mut rx) = mpsc::unbounded_channel();
    let session = SessionState::new(std::path::PathBuf::from("/tmp/test"));
    let checker = PermissionChecker::new(PermissionMode::BypassPermissions);
    let mut engine = QueryEngine::new(
        Box::new(DivergingRetryMock {
            attempts: Arc::clone(&attempts),
        }),
        ModelId::sonnet(),
        session,
        PermissionEngine::new(checker),
        tx,
    );

    let reason = engine
        .submit_streaming("go".into(), SubmitOptions::default())
        .await
        .unwrap();
    assert!(matches!(reason, TerminalReason::Completed), "{reason:?}");
    assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 2);

    let mut deltas: Vec<String> = Vec::new();
    while let Ok(event) = rx.try_recv() {
        if let EngineEvent::TextDelta(text) = event {
            deltas.push(text);
        }
    }

    assert_eq!(
        deltas,
        vec!["abc".to_string(), "x".into(), "y".into(), "z".into()],
        "the retry's fragments were replayed: {deltas:?}"
    );
    assert_eq!(
        deltas.concat(),
        "abcxyz",
        "the answer grew by more than the retry's text"
    );
}

// ─── Compaction outcomes ───────────────────────────────────────────────

/// Compaction replaces the messages with a summary, so the turns the loop
/// detector judged are no longer in the context. A repeat the model can no
/// longer see must not count towards ending the run as a loop.
#[tokio::test]
async fn compaction_clears_the_loop_history() {
    let (mut engine, _rx, _session) = make_test_engine();
    engine.record_and_check_loop(
        &[PendingToolCall {
            id: "call-1".into(),
            name: "Read".into(),
            input: serde_json::json!({"file_path": "src/lib.rs"}),
        }],
        &[],
    );
    assert_eq!(
        engine.loop_history_len(),
        Some(1),
        "the call was not recorded"
    );

    let mut turn = TurnRuntime::new(TokenBudget::with_defaults());
    // Something micro compaction actually shrinks: seven whitelisted tool
    // results, two more than `keep_recent`, so the pass changes the list.
    // A no-op is deliberately not a compaction and must not clear the
    // detector's history.
    turn.messages = read_result_history(7);

    let outcome = engine
        .run_compact_recovery(
            &mut turn,
            &SubmitOptions::default(),
            1,
            CompactTrigger::TokenThreshold,
        )
        .await;

    assert!(
        !matches!(outcome, CompactOutcome::CircuitBreakerOpen { .. }),
        "{outcome:?}"
    );
    assert!(
        matches!(outcome, CompactOutcome::Compacted { .. }),
        "the fixture must actually compact: {outcome:?}"
    );
    assert_eq!(
        engine.loop_history_len(),
        Some(0),
        "compaction kept the pre-compaction loop history"
    );
}

/// Why compaction did not happen is returned, not only logged.
#[tokio::test]
async fn compaction_says_why_it_did_not_happen() {
    let (mut engine, _rx, _session) = make_test_engine();
    let mut turn = TurnRuntime::new(TokenBudget::with_defaults());
    turn.messages = vec![Message::user("hello")];
    turn.compact_failures = engine.compact_config.max_consecutive_failures;

    // The cache-TTL pass is the one the breaker still refuses: it is a
    // named strategy and a maintenance call, and a run of failures says
    // the summarizer is not working. The token-threshold path no longer
    // refuses — see the last-resort test below.
    let outcome = engine
        .run_compact_recovery(
            &mut turn,
            &SubmitOptions::default(),
            1,
            CompactTrigger::CacheTtl,
        )
        .await;

    assert!(
        matches!(outcome, CompactOutcome::CircuitBreakerOpen { .. }),
        "{outcome:?}"
    );
    assert!(outcome.failure_message().is_some());
}

/// An open breaker does not stop compaction at the token line: it stops
/// the named strategies and selects the local last resort, which spends no
/// model call and may still clear the line.
#[tokio::test]
async fn an_open_breaker_still_attempts_the_last_resort() {
    let (mut engine, _rx, _session) = make_test_engine();
    let mut turn = TurnRuntime::new(TokenBudget::with_defaults());
    turn.messages = vec![Message::user("hello")];
    turn.compact_failures = engine.compact_config.max_consecutive_failures;

    let outcome = engine
        .run_compact_recovery(
            &mut turn,
            &SubmitOptions::default(),
            1,
            CompactTrigger::TokenThreshold,
        )
        .await;

    match outcome {
        CompactOutcome::NoProgress {
            strategy,
            effective,
            trigger,
            ..
        } => {
            assert_eq!(strategy, CompactStrategy::LastResort);
            assert_eq!(effective, CompactStrategy::LastResort);
            assert_eq!(trigger, CompactTrigger::TokenThreshold);
        }
        other => panic!("the breaker should have selected the last resort: {other:?}"),
    }
    assert_eq!(
        turn.compact_failures, engine.compact_config.max_consecutive_failures,
        "the last resort must not add to the count it is trying to clear"
    );
}

/// A spent recovery budget is the other stop signal for the named
/// strategies, and it selects the same last resort.
#[tokio::test]
async fn a_spent_recovery_budget_still_attempts_the_last_resort() {
    let (mut engine, _rx, _session) = make_test_engine();
    let mut turn = TurnRuntime::new(TokenBudget::with_defaults());
    turn.messages = vec![Message::user("hello")];
    turn.recovery_count = engine.compact_config.max_recovery_retries;

    let outcome = engine
        .run_compact_recovery(
            &mut turn,
            &SubmitOptions::default(),
            1,
            CompactTrigger::TokenThreshold,
        )
        .await;

    assert!(
        matches!(
            outcome,
            CompactOutcome::NoProgress {
                effective: CompactStrategy::LastResort,
                trigger: CompactTrigger::TokenThreshold,
                ..
            }
        ),
        "a spent budget must not end the attempt: {outcome:?}"
    );
}

/// A blocked context with an open breaker still gets the pass before the
/// turn fails. The figlet run died 357 tokens over the blocked line
/// without trying, after two hours of productive work.
#[tokio::test]
async fn a_blocked_context_is_not_fatal_before_a_last_resort_pass() {
    let (mut engine, mut rx, _session) = make_test_engine();
    engine.learn_context_window(32_000);
    let thresholds = engine.compact_thresholds();

    let mut turn = TurnRuntime::new(TokenBudget::with_defaults());
    // Far past the blocked line and unshrinkable: one user message, no
    // tool result for the last resort to trim. The pass must still run.
    turn.messages = vec![Message::user("x".repeat(400_000))];
    turn.compact_failures = engine.compact_config.max_consecutive_failures;
    assert!(
        thresholds.level(engine.turn_context_tokens(&turn)) == compact::ContextLevel::Blocked,
        "the fixture must be past the blocked line"
    );

    let reason = engine
        .maybe_compact_on_threshold(&mut turn, &SubmitOptions::default(), 1)
        .await;

    let mut attempts = Vec::new();
    while let Ok(event) = rx.try_recv() {
        if let EngineEvent::Compaction(CompactionEvent::NoProgress {
            effective, trigger, ..
        }) = event
        {
            attempts.push((effective, trigger));
        }
    }
    assert_eq!(
        attempts,
        vec![("LastResort".to_string(), "token_threshold".to_string())],
        "the blocked context must be attempted before it is fatal"
    );
    // The pass cannot shrink a single user message, so the line is still
    // full and the turn ends — but only after trying.
    assert!(
        matches!(reason, Some(TerminalReason::Error(_))),
        "{reason:?}"
    );
}

/// The ladder from `Auto` reaches `Snip` even when this pass's own
/// selection would have chosen `Micro` again.
#[tokio::test]
async fn the_ladder_reaches_snip_from_auto() {
    let (mut engine, _rx, _session) = make_test_engine();
    let mut turn = TurnRuntime::new(TokenBudget::with_defaults());
    // One message: the summary path has no interval, so the rule ladder
    // is what runs. The configured selection would be `Micro`.
    turn.messages = vec![Message::user("x".repeat(200_000))];
    turn.last_compact_strategy = Some(CompactStrategy::Auto);

    let outcome = engine
        .run_compact_recovery(
            &mut turn,
            &SubmitOptions::default(),
            1,
            CompactTrigger::TokenThreshold,
        )
        .await;

    assert!(
        matches!(
            outcome,
            CompactOutcome::Compacted {
                strategy: CompactStrategy::Snip,
                ..
            } | CompactOutcome::NoProgress {
                strategy: CompactStrategy::Snip,
                ..
            }
        ),
        "the ladder stayed on Auto: {outcome:?}"
    );
}

/// A failed maintenance pass is not a compaction failure: it spends no
/// model call, removed nothing, and must not arm the breaker that exists
/// to stop retrying a failing summarizer.
#[tokio::test]
async fn a_cache_ttl_no_op_does_not_open_the_breaker() {
    let (mut engine, _rx, _session) = make_test_engine();
    let mut turn = TurnRuntime::new(TokenBudget::with_defaults());
    turn.messages = vec![Message::user("hello")];

    let outcome = engine
        .run_compact_recovery(
            &mut turn,
            &SubmitOptions::default(),
            1,
            CompactTrigger::CacheTtl,
        )
        .await;

    assert!(
        matches!(outcome, CompactOutcome::NoProgress { .. }),
        "{outcome:?}"
    );
    assert_eq!(turn.compact_failures, 0, "a no-op charged the breaker");
    assert_eq!(
        turn.last_compact_strategy, None,
        "a maintenance no-op entered the escalation ladder"
    );
}

/// The progress line is the landing line, not the trigger: a pass that
/// lands exactly on `auto` has bought no headroom.
#[test]
fn a_pass_that_lands_on_the_trigger_line_is_not_progress() {
    let (mut engine, _rx, _session) = make_test_engine();
    engine.learn_context_window(131_072);
    let thresholds = engine.compact_thresholds();

    let landing = engine.heuristic_landing_line(thresholds.auto, thresholds.auto);
    assert_eq!(landing, thresholds.landing());

    // Over the trigger, shrunk to exactly the trigger: still a failure.
    assert!(!QueryEngine::context_back_below_line(
        thresholds.auto + 1_000,
        thresholds.auto,
        landing
    ));
    // Shrunk to the landing line: a recovery.
    assert!(QueryEngine::context_back_below_line(
        thresholds.auto + 1_000,
        thresholds.landing(),
        landing
    ));
}

/// The event carries the rung, the effective pass, the trigger, both
/// sizes, the landing target and the non-compactable prefix — the fields
/// a replay needs to explain a run without the engine's logs.
#[test]
fn compact_event_records_the_rung_and_targets() {
    let compacted = CompactOutcome::Compacted {
        strategy: CompactStrategy::Auto,
        effective: CompactStrategy::Micro,
        trigger: CompactTrigger::TokenThreshold,
        tokens_removed: 1_000,
        messages_remaining: 4,
        summary: SummaryOutcome::NotRequested,
        tokens_before: 100_000,
        tokens_after: 99_000,
        target_tokens: 78_072,
        prefix_tokens: 800,
        measured_tokens: Some(97_500),
        fixed_tokens: 8_100,
    };
    match compaction_event_from_outcome(&compacted) {
        CompactionEvent::Compacted {
            strategy,
            effective,
            trigger,
            tokens_removed,
            messages_remaining,
            tokens_before,
            tokens_after,
            target_tokens,
            prefix_tokens,
            summary,
            measured_tokens,
            fixed_tokens,
        } => {
            assert_eq!(summary, "not_requested");
            assert_eq!(measured_tokens, Some(97_500));
            assert_eq!(fixed_tokens, 8_100);
            assert_eq!(strategy, "Auto");
            assert_eq!(effective, "Micro");
            assert_eq!(trigger, "token_threshold");
            assert_eq!(tokens_removed, 1_000);
            assert_eq!(messages_remaining, 4);
            assert_eq!(tokens_before, 100_000);
            assert_eq!(tokens_after, 99_000);
            assert_eq!(target_tokens, 78_072);
            assert_eq!(prefix_tokens, 800);
        }
        other => panic!("wrong event: {other:?}"),
    }

    let no_progress = CompactOutcome::NoProgress {
        strategy: CompactStrategy::LastResort,
        effective: CompactStrategy::LastResort,
        trigger: CompactTrigger::TokenThreshold,
        tokens_before: 130_000,
        tokens_after: 130_000,
        summary: SummaryOutcome::NotRequested,
    };
    assert!(matches!(
        compaction_event_from_outcome(&no_progress),
        CompactionEvent::NoProgress {
            ref strategy,
            ref effective,
            ref trigger,
            ..
        } if strategy == "LastResort"
            && effective == "LastResort"
            && trigger == "token_threshold"
    ));
}

/// Only the outcomes that end the turn carry a message.
#[test]
fn only_a_fatal_compaction_outcome_ends_the_turn() {
    let compacted = CompactOutcome::Compacted {
        strategy: CompactStrategy::Micro,
        effective: CompactStrategy::Micro,
        trigger: CompactTrigger::TokenThreshold,
        tokens_removed: 10,
        messages_remaining: 2,
        summary: SummaryOutcome::Summarized,
        tokens_before: 100,
        tokens_after: 90,
        target_tokens: 80,
        prefix_tokens: 10,
        measured_tokens: None,
        fixed_tokens: 10,
    };
    assert!(compacted.failure_message().is_none());

    let deferred = CompactOutcome::DeferredToThresholdPath {
        estimated_tokens: 200_000,
    };
    assert!(deferred.failure_message().is_none());

    let stopped = CompactOutcome::StopHookTerminated {
        reason: "stop".into(),
    };
    assert_eq!(stopped.failure_message().as_deref(), Some("stop"));
}

// ─── Pre-compaction backup ─────────────────────────────────────────────

/// Seed a transcript file with messages, the way a session's writer
/// would have.
fn seed_transcript(path: &PathBuf, messages: &[Message]) {
    use std::io::Write;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    let mut file = std::fs::File::create(path).unwrap();
    for message in messages {
        let line = serde_json::to_string(message).unwrap();
        writeln!(file, "{line}").unwrap();
    }
}

/// The transcript is copied aside before compaction overwrites it, and a
/// second compaction does not overwrite the first backup.
#[test]
fn a_backup_keeps_what_compaction_is_about_to_discard() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("session.jsonl");
    seed_transcript(&path, &[Message::user("the history")]);

    let first = QueryEngine::write_transcript_backup(&path)
        .unwrap()
        .expect("a backup");
    assert!(first.exists());
    assert_eq!(
        std::fs::read_to_string(&first).unwrap(),
        std::fs::read_to_string(&path).unwrap()
    );

    std::thread::sleep(std::time::Duration::from_millis(2));
    seed_transcript(&path, &[Message::user("compacted")]);
    let second = QueryEngine::write_transcript_backup(&path)
        .unwrap()
        .expect("a second backup");

    assert_ne!(first, second, "the first backup must survive a second");
    assert!(
        std::fs::read_to_string(&first)
            .unwrap()
            .contains("the history")
    );
}

/// There is nothing to back up before the first write.
#[test]
fn there_is_nothing_to_back_up_before_the_first_write() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("session.jsonl");
    assert!(
        QueryEngine::write_transcript_backup(&path)
            .unwrap()
            .is_none()
    );
}

/// Compacting a session with a transcript on disk leaves a backup holding
/// the pre-compaction history, announces the replacement to the session
/// owner, and leaves the file itself to the owner's writer.
#[tokio::test]
async fn compaction_backs_up_the_transcript_before_overwriting_it() {
    let tmp = tempfile::tempdir().unwrap();
    let (mut engine, mut rx, session) = make_test_engine();
    engine.set_transcript_path(tmp.path().to_path_buf());

    let transcript = tmp.path().join(format!("{}.jsonl", session.session_id));
    seed_transcript(&transcript, &[Message::user("the history")]);

    let mut turn = TurnRuntime::new(TokenBudget::with_defaults());
    turn.messages = vec![Message::user("a much longer history than this")];

    let outcome = engine
        .finish_compaction(
            &mut turn,
            CompactResult {
                strategy: CompactStrategy::Micro,
                effective: CompactStrategy::Micro,
                messages: vec![Message::user("short")],
                tokens_removed: 0,
                boundary_inserted: false,
                boundary_index: None,
            },
            CompactTrigger::TokenThreshold,
            SummaryOutcome::Summarized,
        )
        .await;

    assert!(
        matches!(outcome, CompactOutcome::Compacted { .. }),
        "{outcome:?}"
    );
    // The engine is not a transcript writer any more: the file still
    // holds what the sink wrote, and the replacement travels as an event.
    assert!(
        std::fs::read_to_string(&transcript)
            .unwrap()
            .contains("the history"),
        "compaction must not write the transcript directly"
    );
    let mut announced = None;
    while let Ok(event) = rx.try_recv() {
        if let EngineEvent::HistoryRewritten { messages } = event {
            announced = Some(messages.len());
        }
    }
    assert_eq!(announced, Some(1), "the replacement was announced");

    let backups: Vec<PathBuf> = std::fs::read_dir(tmp.path())
        .unwrap()
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| p.to_string_lossy().contains(".backup."))
        .collect();
    assert_eq!(backups.len(), 1, "one backup, got {backups:?}");
    assert!(
        std::fs::read_to_string(&backups[0])
            .unwrap()
            .contains("the history"),
        "the backup should hold the pre-compaction transcript"
    );
}

// ─── Compaction writes back ────────────────────────────────────────────

/// Compaction replaces the history, not the request. The system prompt
/// sits outside the history range — it is rebuilt every turn — and a
/// compaction that dropped it would send the next turn with no
/// instructions at all.
#[tokio::test]
async fn compaction_keeps_the_system_prompt() {
    let (mut engine, _rx, _session) = make_test_engine();
    let mut turn = TurnRuntime::new(TokenBudget::with_defaults());
    turn.messages = vec![
        Message::system("You are Codape. Follow the repository conventions."),
        Message::user("the request"),
    ];
    turn.set_history_range(1, 2);
    for i in 0..10 {
        turn.messages.push(Message::assistant(format!(
            "step {i}: {}",
            "x".repeat(2_000)
        )));
    }
    turn.set_history_range(1, turn.messages.len());

    engine
        .run_compact_recovery(
            &mut turn,
            &SubmitOptions::default(),
            1,
            CompactTrigger::TokenThreshold,
        )
        .await;

    assert_eq!(
        turn.messages[0].role,
        crate::types::Role::System,
        "the system prompt was compacted away: {:?}",
        turn.messages.first()
    );
    assert!(
        matches!(
            &turn.messages[0].content,
            crate::types::MessageContent::Text(text) if text.starts_with("You are Codape")
        ),
        "the first message is no longer the system prompt"
    );
}

/// Compaction is only durable if the session — what the next turn builds
/// from — is updated too. Writing only to the turn made an automatic
/// compaction last exactly one request.
#[tokio::test]
async fn compaction_writes_back_to_the_session() {
    let (mut engine, _rx, _session) = make_test_engine();
    engine.session.messages = vec![Message::user("the request")];
    for i in 0..20 {
        engine.session.messages.push(Message::assistant(format!(
            "step {i}: {}",
            "x".repeat(2_000)
        )));
    }
    let mut turn = TurnRuntime::new(TokenBudget::with_defaults());
    turn.messages = engine.session.messages.clone();
    turn.set_history_range(0, turn.messages.len());
    let before = engine.session.messages.len();

    engine
        .run_compact_recovery(
            &mut turn,
            &SubmitOptions::default(),
            1,
            CompactTrigger::TokenThreshold,
        )
        .await;

    assert!(
        engine.session.messages.len() < before,
        "the session still holds the pre-compaction history: {} vs {}",
        engine.session.messages.len(),
        before
    );
    assert_eq!(
        engine.session.messages.len(),
        turn.messages.len(),
        "the session and the compacted turn disagree"
    );
}

/// The preserved anchor is the first user message — the task prompt — not
/// whatever the compiler put before it. CLAUDE.md arrives as a user
/// message too, and preserving that instead loses the request.
#[tokio::test]
async fn compaction_preserves_the_task_prompt_as_anchor() {
    let (mut engine, _rx, _session) = make_test_engine();
    let mut turn = TurnRuntime::new(TokenBudget::with_defaults());
    // Preamble injected by `build_context`, then the system prompt.
    turn.messages = vec![
        Message::user("<system-reminder>CLAUDE.md contents</system-reminder>"),
        Message::system("You are Codape."),
        Message::user("Fix the failing parser test"),
    ];
    turn.set_history_range(2, 3);
    for i in 0..10 {
        turn.messages.push(Message::assistant(format!(
            "step {i}: {}",
            "x".repeat(2_000)
        )));
    }
    turn.set_history_range(2, turn.messages.len());

    engine
        .run_compact_recovery(
            &mut turn,
            &SubmitOptions::default(),
            1,
            CompactTrigger::TokenThreshold,
        )
        .await;

    let history = turn.history();
    assert!(
        matches!(
            &history[0].content,
            crate::types::MessageContent::Text(text)
                if text == "Fix the failing parser test"
        ),
        "the task prompt was not preserved: {:?}",
        history.first()
    );
}

// ─── Progress judgement ────────────────────────────────────────────────

/// A pass that removes 35 tokens of 20 000 has not recovered anything: it
/// must not be reported as progress, must not reset the circuit breaker,
/// and must not spend a recovery retry.
#[tokio::test]
async fn a_35_token_pass_is_not_reported_as_progress() {
    let (mut engine, _rx, _session) = make_test_engine();
    let mut turn = TurnRuntime::new(TokenBudget::with_defaults());
    turn.messages = vec![Message::user("the request")];
    for i in 0..4 {
        turn.messages.push(Message::assistant(format!(
            "step {i}: {}",
            "x".repeat(10_000)
        )));
    }
    turn.set_history_range(0, turn.messages.len());
    turn.compact_failures = 2;

    // What the rules would do on their own: a small, ineffective trim.
    let mut trimmed = turn.messages.clone();
    trimmed.push(Message::assistant("x".repeat(140)));

    let outcome = engine
        .finish_compaction(
            &mut turn,
            CompactResult {
                strategy: CompactStrategy::Micro,
                effective: CompactStrategy::Micro,
                messages: trimmed,
                tokens_removed: 0,
                boundary_inserted: false,
                boundary_index: None,
            },
            CompactTrigger::TokenThreshold,
            SummaryOutcome::NotRequested,
        )
        .await;

    assert!(
        matches!(outcome, CompactOutcome::NoProgress { .. }),
        "{outcome:?}"
    );
    assert_eq!(
        turn.compact_failures, 3,
        "an ineffective pass must count toward the breaker"
    );
    assert_eq!(
        turn.recovery_count, 0,
        "an ineffective pass must not spend a recovery retry"
    );
}

/// The strategy that failed is kept for the next attempt, and it survives
/// the turn boundary: three turns used to retry the same `Auto` pass until
/// the breaker ended a run that was still productive.
#[tokio::test]
async fn an_ineffective_pass_leaves_its_strategy_for_escalation() {
    let (mut engine, _rx, _session) = make_test_engine();
    let mut turn = TurnRuntime::new(TokenBudget::with_defaults());
    turn.messages = vec![
        Message::user("the request"),
        Message::assistant("x".repeat(10_000)),
    ];

    let unchanged = turn.messages.clone();
    let outcome = engine
        .finish_compaction(
            &mut turn,
            CompactResult {
                strategy: CompactStrategy::Auto,
                effective: CompactStrategy::Auto,
                messages: unchanged,
                tokens_removed: 0,
                boundary_inserted: false,
                boundary_index: None,
            },
            CompactTrigger::TokenThreshold,
            SummaryOutcome::NotRequested,
        )
        .await;

    assert!(
        matches!(outcome, CompactOutcome::NoProgress { .. }),
        "{outcome:?}"
    );
    assert_eq!(turn.last_compact_strategy, Some(CompactStrategy::Auto));

    turn.reset();
    assert_eq!(
        turn.last_compact_strategy,
        Some(CompactStrategy::Auto),
        "the turn reset dropped the escalation ladder"
    );
}

/// A pass that recovered the context starts the next crossing from the
/// lightest strategy the line allows, not from the heavy one that worked
/// once.
#[tokio::test]
async fn a_progressing_pass_clears_the_escalation_ladder() {
    let (mut engine, _rx, _session) = make_test_engine();
    let mut turn = TurnRuntime::new(TokenBudget::with_defaults());
    turn.messages = vec![
        Message::user("the request"),
        Message::assistant("x".repeat(10_000)),
    ];
    turn.last_compact_strategy = Some(CompactStrategy::Snip);

    let outcome = engine
        .finish_compaction(
            &mut turn,
            CompactResult {
                strategy: CompactStrategy::Snip,
                effective: CompactStrategy::Snip,
                messages: vec![Message::user("the request")],
                tokens_removed: 0,
                boundary_inserted: false,
                boundary_index: None,
            },
            CompactTrigger::TokenThreshold,
            SummaryOutcome::NotRequested,
        )
        .await;

    assert!(
        matches!(outcome, CompactOutcome::Compacted { .. }),
        "{outcome:?}"
    );
    assert_eq!(turn.last_compact_strategy, None);
    assert_eq!(turn.compact_failures, 0);
}

/// The provider's count is the ruler the line is stated in; the strategies
/// count `chars / 4`. On tool-heavy traffic those differ by a third, and a
/// budget copied unchanged is one the history already meets on the
/// strategy's own ruler — so the pass removes nothing.
#[test]
fn a_provider_measurement_scales_the_rule_targets() {
    let (mut engine, _rx, _session) = make_test_engine();
    engine.learn_context_window(131_072);
    let thresholds = engine.compact_thresholds();
    assert!(
        engine.compact_config.snip_target_tokens > thresholds.landing(),
        "the fixture expects the landing line to cap Snip's configured target"
    );

    // 90 000 heuristic tokens that the provider measured at 123 000. Both
    // rule targets aim at the landing line, one buffer below the trigger.
    let (auto_target, snip_target) = engine.rule_based_targets(123_000, 90_000, 0);
    assert_eq!(auto_target, thresholds.landing() * 90_000 / 123_000);
    assert_eq!(snip_target, thresholds.landing() * 90_000 / 123_000);
    assert!(auto_target < thresholds.landing());

    // The non-compactable prefix is subtracted after the translation: the
    // strategies trim history, and the target is a whole-request budget.
    let (with_prefix, _) = engine.rule_based_targets(123_000, 90_000, 20_000);
    assert_eq!(with_prefix, auto_target - 20_000);

    // Equal counts mean there is no measurement: the heuristic answered
    // for both sides, so the budget stays as stated.
    assert_eq!(
        engine.rule_based_targets(90_000, 90_000, 0).0,
        thresholds.landing()
    );

    // A provider that counts *less* than the heuristic has more real
    // room, so the target grows; compacting to the untranslated line
    // there would throw away history the provider still accepts.
    assert_eq!(
        engine.rule_based_targets(60_000, 90_000, 0).0,
        thresholds.landing() * 90_000 / 60_000
    );
}

/// The preserved tail follows the landing target, not just the window:
/// at 128K, two thirds of the history budget is far more than an eighth
/// of the window, and keeping only the eighth is what landed summarised
/// passes 25–55K below the line.
#[test]
fn the_summary_tail_follows_the_landing_target() {
    let window_tail = 131_072 / 8; // 16 384
    assert_eq!(
        QueryEngine::summary_tail_tokens(69_931, window_tail, 200_000),
        40_000,
        "two thirds of a wide context's history budget is capped, not the window eighth"
    );
    assert_eq!(
        QueryEngine::summary_tail_tokens(30_000, window_tail, 200_000),
        20_000,
        "a smaller target keeps two thirds of it"
    );
    assert_eq!(
        QueryEngine::summary_tail_tokens(12_000, window_tail, 200_000),
        12_000,
        "the window eighth cannot exceed the budget it is aiming at"
    );
    assert_eq!(
        QueryEngine::summary_tail_tokens(30_000, 8_000, 200_000),
        20_000,
        "when the window floor is smaller, two thirds of the target wins"
    );
    assert_eq!(
        QueryEngine::summary_tail_tokens(147_000, 8_000, 10_042),
        7_531,
        "a fallback target larger than the history still leaves a quarter to summarize"
    );
    assert_eq!(
        QueryEngine::summary_tail_tokens(0, 0, 0),
        0,
        "an unknown window and no target keep no tail"
    );
}

/// Under the scaled target Snip actually trims a history that the
/// configured target would have found already small enough.
#[test]
fn a_scaled_snip_target_trims_a_history_the_unscaled_one_would_not() {
    let (mut engine, _rx, _session) = make_test_engine();
    engine.learn_context_window(131_072);

    // 7 500 tokens per message × 10 ≈ 75 000 heuristic tokens, measured at
    // 103 000 by the provider.
    let mut messages = vec![Message::user("the request")];
    for i in 0..10 {
        messages.push(Message::assistant(format!("{i}: {}", "x".repeat(30_000))));
    }
    let heuristic = PromptCompiler::estimate_message_tokens(&messages);
    assert!(
        heuristic > 74_000 && heuristic < 76_000,
        "the fixture is off: {heuristic}"
    );

    let configured_snip = engine.compact_config.snip_target_tokens;
    let unscaled = compact::snip_compact(&messages, configured_snip);
    assert!(
        unscaled.tokens_removed == 0,
        "the configured target should already be met on the heuristic ruler"
    );

    let (_, snip_target) = engine.rule_based_targets(103_000, heuristic, 0);
    let scaled = compact::snip_compact(&messages, snip_target);
    let after = PromptCompiler::estimate_message_tokens(&scaled.messages);
    assert!(
        after < heuristic,
        "the scaled target removed nothing: {heuristic} -> {after}"
    );
    assert!(
        after <= snip_target,
        "Snip trimmed to {after}, above its own target {snip_target}"
    );
}

/// The tool schemas are sent with every request and are not messages; the
/// request estimate has to carry them, or it describes a request several
/// thousand tokens smaller than the one the provider measures.
#[test]
fn tool_schemas_count_toward_the_request_estimate() {
    let tools = vec![ToolInfo {
        name: "bash".into(),
        description: "Run a shell command".into(),
        input_schema: serde_json::json!({
            "type": "object",
            "properties": {"command": {"type": "string"}},
        }),
        kind: crate::tool_executor::ToolKind::Client,
    }];
    let tokens = QueryEngine::tool_schema_tokens(&tools);
    assert!(tokens > 0, "a serialized schema costs tokens");
    assert_eq!(
        QueryEngine::tool_schema_tokens(&[]),
        0,
        "no tools, no overhead"
    );

    let mut turn = TurnRuntime::new(TokenBudget::with_defaults());
    turn.messages = vec![Message::system("system prompt"), Message::user("hi")];
    turn.set_history_range(1, 2);
    let without = turn.context_tokens(None);
    turn.tool_schema_tokens = tokens;
    assert_eq!(turn.context_tokens(None), without + tokens);
    assert_eq!(
        turn.context_prefix_tokens(),
        PromptCompiler::estimate_message_tokens(&turn.messages[..1]) + tokens
    );

    // An anchor's measurement already covers the schemas; counting them
    // again would shrink every target by their size.
    let anchor = UsageAnchor {
        history_messages: 1,
        prefix_tokens: turn.context_prefix_tokens(),
        prompt_tokens: 500,
        fixed_tokens: 480,
    };
    assert_eq!(turn.context_tokens(Some(anchor)), 500);
}

/// The provider measures everything the request contains, including the
/// tool schemas and the scaffolding the message estimator cannot see.
/// What it charged beyond the history is a measurement of the part
/// compaction cannot touch, and targets translated against it leave that
/// part alone.
#[test]
fn a_measurement_learns_the_fixed_overhead_targets_subtract() {
    let (mut engine, _rx, _session) = make_test_engine();
    engine.learn_context_window(131_072);
    let mut turn = TurnRuntime::new(TokenBudget::with_defaults());
    turn.messages = vec![Message::system("s"), Message::user("x".repeat(40_000))];
    turn.set_history_range(1, 2);
    turn.tool_schema_tokens = 2_000;

    let heuristic =
        PromptCompiler::estimate_message_tokens(&turn.messages) + turn.tool_schema_tokens;
    let history = PromptCompiler::estimate_message_tokens(turn.history());
    let prefix = turn.context_prefix_tokens();

    engine.record_request_shape(&turn);
    engine.record_prompt_tokens(
        &turn,
        &UsageSummary {
            input_tokens: history + 12_000,
            output_tokens: 30,
            cache_read_tokens: 0,
            cache_creation_tokens: 0,
        },
    );
    let anchor = engine.usage_anchor.expect("the measurement is anchored");
    assert_eq!(
        anchor.fixed_tokens, 12_000,
        "the measured overhead is prompt minus the measured request's history"
    );

    let measured_target = engine
        .rule_based_targets(history + 12_000, heuristic, prefix)
        .0;
    let (mut unmeasured, _rx2, _session2) = make_test_engine();
    unmeasured.learn_context_window(131_072);
    let prefix_target = unmeasured
        .rule_based_targets(history + 12_000, heuristic, prefix)
        .0;
    assert!(
        measured_target < prefix_target,
        "the measured overhead ({}) must be subtracted, not the message prefix ({prefix}): \
         {measured_target} vs {prefix_target}",
        anchor.fixed_tokens
    );
}

/// A ratio learned in an earlier session is the only translation a cold
/// session has until its first usage report. It must size the landing line
/// (and therefore every rule-based target) in both directions.
#[test]
fn a_learned_ratio_sizes_targets_before_the_first_measurement() {
    let (mut engine, _rx, _session) = make_test_engine();
    engine.learn_context_window(131_072);
    let landing = engine.compact_thresholds().landing();
    let heuristic = 60_000;

    engine.learned_token_ratio = Some(LearnedTokenRatio::from_sample(130_000, 100_000).unwrap());
    let denser = engine.heuristic_landing_line(heuristic, heuristic);
    assert_eq!(denser, landing * 100_000 / 130_000);
    assert!(
        denser < landing,
        "a provider that counts denser must trim earlier: {denser} vs {landing}"
    );

    engine.learned_token_ratio = Some(LearnedTokenRatio::from_sample(80_000, 100_000).unwrap());
    let sparser = engine.heuristic_landing_line(heuristic, heuristic);
    assert_eq!(sparser, landing * 100_000 / 80_000);
    assert!(
        sparser > landing,
        "a provider that counts less must not be compacted early: {sparser} vs {landing}"
    );
}

/// The remembered ratio is a stand-in, not a veto: once the provider has
/// measured this request, its own ratio decides.
#[test]
fn a_live_measurement_beats_the_learned_ratio() {
    let (mut engine, _rx, _session) = make_test_engine();
    engine.learned_token_ratio = Some(LearnedTokenRatio::from_sample(200_000, 100_000).unwrap());
    engine.usage_anchor = Some(UsageAnchor {
        history_messages: 0,
        prefix_tokens: 0,
        prompt_tokens: 1_500,
        fixed_tokens: 0,
    });

    assert_eq!(
        engine.heuristic_budget(10_000, 15_000, 10_000),
        6_666,
        "the live 1.5 ratio must win over the remembered 2.0"
    );
}

/// The observation is what the file is built from: one usage report pairs
/// the provider's count with the heuristic's estimate of the same request.
#[test]
fn a_usage_report_learns_the_ratio() {
    let (mut engine, _rx, _session) = make_test_engine();
    let mut turn = TurnRuntime::new(TokenBudget::with_defaults());
    turn.messages = vec![Message::system("s"), Message::user("x".repeat(40_000))];
    turn.set_history_range(1, 2);
    let history = PromptCompiler::estimate_message_tokens(turn.history());
    assert!(
        history >= 2_000,
        "the sample must clear the guard: {history}"
    );

    engine.record_request_shape(&turn);
    engine.record_prompt_tokens(
        &turn,
        &UsageSummary {
            input_tokens: history * 2,
            output_tokens: 10,
            cache_read_tokens: 0,
            cache_creation_tokens: 0,
        },
    );

    let ratio = engine
        .learned_token_ratio
        .expect("the report taught the ratio");
    assert!(
        (ratio.ratio() - 2.0).abs() < 0.01,
        "provider counted double the heuristic: {ratio:?}"
    );
}

/// Nothing the engine does to the history can put the request under the
/// landing line when the fixed part alone fills it. Running a pass anyway
/// destroys working context and then repeats next turn; the outcome says
/// so instead.
#[tokio::test]
async fn a_request_whose_fixed_part_fills_the_landing_line_is_uncompactable() {
    let (mut engine, _rx, _session) = make_test_engine();
    // An unknown model: the window is a 32k guess, exactly the setup in
    // which a 128k provider thrashed through 241 compaction passes.
    engine.model = ModelId("mystery-model".into());
    engine.set_context_window_resolver(ContextWindowResolver::new(
        crate::types::ContextWindowOverrides::default(),
        crate::types::ContextWindowOverrides::default(),
        crate::types::ContextWindowOverrides::default(),
        crate::types::ContextWindowOverrides::default(),
    ));

    let mut turn = TurnRuntime::new(TokenBudget::with_defaults());
    turn.messages = vec![Message::system("s"), Message::user("x".repeat(4_000))];
    turn.set_history_range(1, 2);
    let prefix = turn.context_prefix_tokens();
    // The provider measured the small request at 16 600 tokens, of which
    // 8 600 are not history: system prompt, tool schemas, scaffolding.
    engine.usage_anchor = Some(UsageAnchor {
        history_messages: 1,
        prefix_tokens: prefix,
        prompt_tokens: 16_600,
        fixed_tokens: 8_600,
    });

    let outcome = engine
        .run_compact_recovery(
            &mut turn,
            &SubmitOptions::default(),
            1,
            CompactTrigger::TokenThreshold,
        )
        .await;

    assert!(
        matches!(outcome, CompactOutcome::Uncompactable { .. }),
        "{outcome:?}"
    );
    if let CompactOutcome::Uncompactable {
        fixed_tokens,
        landing_tokens,
        minimum_tokens,
    } = outcome
    {
        assert!(
            landing_tokens <= minimum_tokens,
            "the report must show why no pass can reach the line: {fixed_tokens}, \
             {landing_tokens}, {minimum_tokens}"
        );
    }
}

/// A window smaller than the request's irreducible overhead cannot be fixed
/// by any compaction pass: the blocked path must report that once instead of
/// escalating the ladder or compacting again on every turn.
#[tokio::test]
async fn a_window_smaller_than_the_irreducible_overhead_fails_early_instead_of_compacting() {
    let (mut engine, mut rx, _session) = make_test_engine();
    engine.learn_context_window(32_000);
    let mut turn = TurnRuntime::new(TokenBudget::with_defaults());
    turn.messages = vec![Message::system("s"), Message::user("x".repeat(4_000))];
    turn.set_history_range(1, 2);
    let prefix = turn.context_prefix_tokens();
    // The provider measured the request at 40 000 tokens, 36 000 of them
    // fixed overhead — past the 29 000 blocked line of a 32K window, and the
    // fixed part alone exceeds the window.
    engine.usage_anchor = Some(UsageAnchor {
        history_messages: 1,
        prefix_tokens: prefix,
        prompt_tokens: 40_000,
        fixed_tokens: 36_000,
    });
    assert!(
        engine
            .compact_thresholds()
            .level(engine.turn_context_tokens(&turn))
            == compact::ContextLevel::Blocked,
        "the fixture must be past the blocked line"
    );

    let reason = engine
        .maybe_compact_on_threshold(&mut turn, &SubmitOptions::default(), 1)
        .await;
    let Some(TerminalReason::Error(message)) = reason else {
        panic!("expected a context error, got {reason:?}");
    };
    assert!(
        message.contains("irreducible fixed overhead"),
        "the error must say why compaction cannot help: {message}"
    );

    let mut compacted = false;
    let mut uncompactable = false;
    while let Ok(event) = rx.try_recv() {
        match event {
            EngineEvent::Compaction(CompactionEvent::Uncompactable { .. }) => {
                uncompactable = true;
            }
            EngineEvent::Compaction(CompactionEvent::Compacted { .. }) => compacted = true,
            _ => {}
        }
    }
    assert!(
        !compacted,
        "no compaction pass may run for an irreducible request"
    );
    assert!(uncompactable, "the stand-down must be observable");
    assert_eq!(turn.history().len(), 1, "history must be untouched");
}

/// The r2 pathology end to end: an unknown model, the 32k guess, and a
/// request the provider measured almost entirely as fixed overhead. The
/// pass stands down without touching the history, the request goes out as
/// it is, and the acceptance teaches the window a lower bound — so the
/// next check is not the same arithmetic with the same outcome. Before
/// these guards, this shape ran 241 passes and submitted nothing.
#[tokio::test]
async fn an_unknown_window_that_cannot_compact_learns_from_the_request_it_sends() {
    let (mut engine, mut rx, _session) = make_test_engine();
    engine.model = ModelId("mystery-model".into());
    engine.set_context_window_resolver(ContextWindowResolver::new(
        crate::types::ContextWindowOverrides::default(),
        crate::types::ContextWindowOverrides::default(),
        crate::types::ContextWindowOverrides::default(),
        crate::types::ContextWindowOverrides::default(),
    ));
    assert_eq!(
        engine.context_window().tokens,
        crate::types::UNKNOWN_CONTEXT_WINDOW
    );

    let mut turn = TurnRuntime::new(TokenBudget::with_defaults());
    turn.messages = vec![Message::system("s"), Message::user("x".repeat(40_000))];
    turn.set_history_range(1, 2);
    let history_before = turn.history().to_vec();
    let prefix = turn.context_prefix_tokens();
    // The provider measured the request at 19 000 tokens, 8 600 of them
    // not history. Against the 32k guess the landing line is a few
    // thousand tokens: the fixed part alone fills it.
    engine.usage_anchor = Some(UsageAnchor {
        history_messages: 1,
        prefix_tokens: prefix,
        prompt_tokens: 19_000,
        fixed_tokens: 8_600,
    });

    let outcome = engine
        .run_compact_recovery(
            &mut turn,
            &SubmitOptions::default(),
            1,
            CompactTrigger::TokenThreshold,
        )
        .await;
    assert!(
        matches!(outcome, CompactOutcome::Uncompactable { .. }),
        "{outcome:?}"
    );
    assert_eq!(
        turn.history().len(),
        history_before.len(),
        "no pass may delete history"
    );
    assert_eq!(
        PromptCompiler::estimate_message_tokens(turn.history()),
        PromptCompiler::estimate_message_tokens(&history_before),
        "no message may be rewritten"
    );
    assert_eq!(turn.compact_no_progress, 0, "no pass may have run");
    assert_eq!(turn.recovery_count, 0, "no retry may have been spent");

    let mut saw_uncompactable = false;
    while let Ok(event) = rx.try_recv() {
        match event {
            EngineEvent::Compaction(CompactionEvent::Uncompactable { .. }) => {
                saw_uncompactable = true;
            }
            EngineEvent::Compaction(CompactionEvent::Compacted { .. }) => {
                panic!("a pass ran: {event:?}");
            }
            _ => {}
        }
    }
    assert!(saw_uncompactable, "the stand-down must be observable");

    // The request is sent as it is and the provider accepts it. Its input
    // plus the requested output is a proven lower bound on the window.
    engine.record_request_shape(&turn);
    engine.record_prompt_tokens(
        &turn,
        &UsageSummary {
            input_tokens: 19_000,
            output_tokens: 20,
            cache_read_tokens: 0,
            cache_creation_tokens: 0,
        },
    );
    let expected = 19_000 + QueryEngine::DEFAULT_MAX_TOKENS as usize;
    assert_eq!(
        engine.context_window().tokens,
        expected,
        "the accepted request must raise the guess"
    );
    assert!(engine.context_window().tokens > crate::types::UNKNOWN_CONTEXT_WINDOW);
}

/// An accepted request proves the window was at least its input plus the
/// requested output. That is the only evidence about an unknown model's
/// window before an overflow, and it moves the guess in the safe direction.
#[test]
fn an_accepted_request_raises_the_window_lower_bound() {
    let (mut engine, _rx, _session) = make_test_engine();
    engine.model = ModelId("mystery-model".into());
    engine.set_context_window_resolver(ContextWindowResolver::new(
        crate::types::ContextWindowOverrides::default(),
        crate::types::ContextWindowOverrides::default(),
        crate::types::ContextWindowOverrides::default(),
        crate::types::ContextWindowOverrides::default(),
    ));
    assert_eq!(
        engine.context_window().tokens,
        crate::types::UNKNOWN_CONTEXT_WINDOW
    );

    let mut turn = TurnRuntime::new(TokenBudget::with_defaults());
    turn.messages = vec![Message::user("x".repeat(240_000))];
    engine.record_request_shape(&turn);
    engine.record_prompt_tokens(
        &turn,
        &UsageSummary {
            input_tokens: 60_000,
            output_tokens: 10,
            cache_read_tokens: 0,
            cache_creation_tokens: 0,
        },
    );
    let expected = 60_000 + QueryEngine::DEFAULT_MAX_TOKENS as usize;
    assert_eq!(engine.context_window().tokens, expected);

    // A smaller accepted request teaches nothing new, and nothing lowers
    // a bound that a larger request already proved.
    let mut smaller = TurnRuntime::new(TokenBudget::with_defaults());
    smaller.messages = vec![Message::user("x".repeat(40_000))];
    engine.record_request_shape(&smaller);
    engine.record_prompt_tokens(
        &smaller,
        &UsageSummary {
            input_tokens: 10_000,
            output_tokens: 10,
            cache_read_tokens: 0,
            cache_creation_tokens: 0,
        },
    );
    assert_eq!(engine.context_window().tokens, expected);
}

/// A pass that removed nothing will remove nothing again at the same size.
/// The retry waits for measured growth worth a twentieth of the line.
#[test]
fn a_no_progress_pass_sets_the_size_at_which_a_retry_is_worth_it() {
    let (mut engine, _rx, _session) = make_test_engine();
    engine.learn_context_window(131_072);
    let thresholds = engine.compact_thresholds();
    let mut turn = TurnRuntime::new(TokenBudget::with_defaults());
    assert_eq!(
        QueryEngine::no_progress_retry_at(&turn, &thresholds),
        None,
        "nothing has failed yet"
    );

    turn.compact_no_progress = 2;
    turn.compact_no_progress_tokens = 90_000;
    let margin = (thresholds.auto / 20).max(2_000);
    assert_eq!(
        QueryEngine::no_progress_retry_at(&turn, &thresholds),
        Some(90_000 + margin)
    );
}

/// The caller-side effect: above the compact line, with a recent pass that
/// removed nothing at this size, the turn sends the request instead of
/// compacting again — and says on the event stream why.
#[tokio::test]
async fn a_context_that_stopped_yielding_to_compaction_is_not_retried() {
    let (mut engine, mut rx, _session) = make_test_engine();
    engine.learn_context_window(131_072);
    let mut turn = TurnRuntime::new(TokenBudget::with_defaults());
    // ~110 000 heuristic tokens: over the auto line, below blocked.
    turn.messages = vec![Message::user("x".repeat(440_000))];
    let measured = engine.turn_context_tokens(&turn);
    turn.compact_no_progress = 1;
    turn.compact_no_progress_tokens = measured;

    let reason = engine
        .maybe_compact_on_threshold(&mut turn, &SubmitOptions::default(), 1)
        .await;
    assert!(reason.is_none(), "{reason:?}");
    assert_eq!(turn.compact_failures, 0, "no pass may have run");
    assert_eq!(turn.recovery_count, 0, "no pass may have run");

    let mut backed_off = None;
    while let Ok(event) = rx.try_recv() {
        if let EngineEvent::Compaction(CompactionEvent::BackedOff {
            estimated_tokens,
            retry_at,
            ..
        }) = event
        {
            backed_off = Some((estimated_tokens, retry_at));
        }
    }
    let (estimated_tokens, retry_at) =
        backed_off.expect("the backoff must be observable on the event stream");
    assert_eq!(estimated_tokens, measured);
    assert!(retry_at > measured);
}

/// The line a pass is judged against is the provider's, translated. A
/// result that looks under `auto` to the heuristic but is still over it to
/// the provider — and removed less than a tenth — is not a recovery.
#[tokio::test]
async fn a_pass_between_the_measured_and_heuristic_lines_is_not_progress() {
    let (mut engine, _rx, _session) = make_test_engine();
    engine.learn_context_window(131_072);
    let auto = engine.compact_thresholds().auto;

    // 25 × 10 000 chars ≈ 62 500 heuristic tokens, measured at 90 000.
    // The measurement is under the window minus the requested output, so
    // accepting it is consistent with the window this test states.
    let mut turn = TurnRuntime::new(TokenBudget::with_defaults());
    turn.messages = vec![Message::user("the request")];
    for _ in 0..25 {
        turn.messages.push(Message::assistant("x".repeat(10_000)));
    }
    let before = PromptCompiler::estimate_message_tokens(&turn.messages);
    engine.record_request_shape(&turn);
    engine.record_prompt_tokens(
        &turn,
        &UsageSummary {
            input_tokens: 90_000,
            output_tokens: 30,
            cache_read_tokens: 0,
            cache_creation_tokens: 0,
        },
    );
    assert_eq!(
        engine.context_window().tokens,
        131_072,
        "a measurement that fits must not move the window"
    );

    // Drop two messages: the heuristic result lands under the raw line,
    // and the pass removed under a tenth of the context.
    let mut trimmed = turn.messages.clone();
    trimmed.remove(1);
    trimmed.remove(1);
    let after = PromptCompiler::estimate_message_tokens(&trimmed);
    assert!(after <= auto, "fixture: {after} vs the raw line {auto}");
    assert!(
        (before - after) * 10 < before,
        "fixture: the pass has to remove under a tenth"
    );

    let outcome = engine
        .finish_compaction(
            &mut turn,
            CompactResult {
                strategy: CompactStrategy::Auto,
                effective: CompactStrategy::Auto,
                messages: trimmed,
                tokens_removed: 0,
                boundary_inserted: false,
                boundary_index: None,
            },
            CompactTrigger::TokenThreshold,
            SummaryOutcome::NotRequested,
        )
        .await;

    assert!(
        matches!(outcome, CompactOutcome::NoProgress { .. }),
        "{outcome:?}"
    );
    assert_eq!(
        turn.compact_failures, 1,
        "a pass judged over the line by the provider must count as a failure"
    );
}

/// An open breaker stops compaction, not the turn. Below the blocked line
/// the provider still accepts the request, so the turn continues; only a
/// full window is terminal.
#[tokio::test]
async fn an_open_breaker_does_not_end_a_turn_below_the_blocked_line() {
    let (mut engine, _rx, _session) = make_test_engine();
    engine.learn_context_window(131_072);

    let mut turn = TurnRuntime::new(TokenBudget::with_defaults());
    turn.messages = vec![Message::user("x".repeat(400_000))];
    turn.compact_failures = engine.compact_config.max_consecutive_failures;

    let reason = engine
        .maybe_compact_on_threshold(&mut turn, &SubmitOptions::default(), 1)
        .await;
    assert!(reason.is_none(), "{reason:?}");

    // The same breaker with a context past the blocked line is terminal.
    turn.messages = vec![Message::user("x".repeat(600_000))];
    let reason = engine
        .maybe_compact_on_threshold(&mut turn, &SubmitOptions::default(), 1)
        .await;
    assert!(
        matches!(reason, Some(TerminalReason::Error(_))),
        "{reason:?}"
    );
}

/// A `Compact`-level pass that did not reach the line is checked again:
/// the turn must not proceed while still past it.
#[tokio::test]
async fn a_compact_level_pass_is_rechecked() {
    let (mut engine, _rx, _session) = make_test_engine();
    // A stated window, so the blocked line is enforced.
    engine.learn_context_window(32_000);
    let mut turn = TurnRuntime::new(TokenBudget::with_defaults());
    // Absurd for a 32K window, and unshrinkable: one message.
    turn.messages = vec![Message::user("x".repeat(400_000))];

    let reason = engine
        .maybe_compact_on_threshold(&mut turn, &SubmitOptions::default(), 1)
        .await;

    let reason = reason.expect("a context still past the line after compaction must stop");
    assert!(
        matches!(reason, TerminalReason::Error(ref message) if message.contains("context")),
        "the reason does not name the context: {reason:?}"
    );
}

// ─── Provider-reported overflow ────────────────────────────────────────

/// An overflowing mock: the first request is refused with the provider's
/// real window, later ones succeed.
struct OverflowThenOk {
    remaining_overflow: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}

impl OverflowThenOk {
    fn new(overflows: usize) -> Self {
        Self {
            remaining_overflow: std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(overflows)),
        }
    }
}

#[async_trait::async_trait]
impl ApiClient for OverflowThenOk {
    fn clone_box(&self) -> Box<dyn ApiClient> {
        Box::new(Self {
            remaining_overflow: std::sync::Arc::clone(&self.remaining_overflow),
        })
    }

    async fn create_message(
        &self,
        _system: &str,
        _messages: &[serde_json::Value],
        _model: &ModelId,
        _max_tokens: u32,
        _tools: &[crate::tool_executor::ToolInfo],
    ) -> Result<ApiResponse, crate::api_client::ApiError> {
        let left = self
            .remaining_overflow
            .try_update(
                std::sync::atomic::Ordering::SeqCst,
                std::sync::atomic::Ordering::SeqCst,
                |n| n.checked_sub(1),
            )
            .is_ok();
        if left {
            return Err(crate::api_client::ApiError::Response {
                status: 400,
                message: "prompt is too long: 213462 tokens > 200000 maximum".into(),
            });
        }
        Ok(ApiResponse {
            content: "done".into(),
            tool_calls: Vec::new(),
            usage: UsageSummary {
                input_tokens: 100,
                output_tokens: 10,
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
        _tools: &[crate::tool_executor::ToolInfo],
    ) -> std::pin::Pin<
        Box<dyn futures::Stream<Item = crate::api_client::StreamEvent> + Send + 'static>,
    > {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let _ = tx.send(crate::api_client::StreamEvent::StreamEnd);
        Box::pin(futures::stream::unfold(rx, |mut rx| async move {
            rx.recv().await.map(|item| (item, rx))
        }))
    }
}

#[tokio::test]
async fn a_prompt_too_long_error_teaches_the_real_window() {
    let (tx, _rx) = mpsc::unbounded_channel();
    let checker = PermissionChecker::new(PermissionMode::BypassPermissions);
    let mut engine = QueryEngine::new(
        Box::new(OverflowThenOk::new(1)),
        ModelId::sonnet(),
        SessionState::new(std::path::PathBuf::from("/tmp/test")),
        PermissionEngine::new(checker),
        tx,
    );
    engine.set_tool_executor(Box::new(StubOkToolExecutor));
    engine.compact_config.max_recovery_retries = 3;
    assert_eq!(
        engine.context_window().tokens,
        crate::types::CLAUDE_LONG_CONTEXT_WINDOW
    );

    let mut turn = TurnRuntime::new(TokenBudget::with_defaults());
    turn.messages = vec![Message::user("the request")];
    for i in 0..10 {
        turn.messages.push(Message::assistant(format!(
            "step {i}: {}",
            "x".repeat(1_000)
        )));
    }
    turn.set_history_range(0, turn.messages.len());

    let turn_error = engine
        .send_request(&turn, &SubmitOptions::default())
        .await
        .expect_err("the mock refuses the first request");
    assert!(
        matches!(turn_error, TurnError::ContextOverflow { limit, .. } if limit == 200_000),
        "{turn_error:?}"
    );

    engine
        .recover_from_context_overflow(&mut turn, turn_error, &SubmitOptions::default(), 1)
        .await
        .expect("compacting makes room for the retry");

    // The limit is the lesson, not the measured input: 213 462 is the
    // size the provider just rejected, and learning it as the window
    // raised the ceiling above reality and made the next request more
    // likely to overflow again. The stated 200 000 is what the session
    // uses from now on.
    assert_eq!(engine.context_window().tokens, 200_000);
    assert!(!engine.context_window().source.is_guess());
}

#[tokio::test]
async fn a_learned_window_survives_the_next_turn() {
    let (mut engine, _rx, _session) = make_test_engine();
    let before = engine.compact_thresholds();
    engine.learn_context_window(64_000);
    assert_eq!(
        engine.context_window().tokens,
        64_000,
        "the learned window was not adopted"
    );
    let after = engine.compact_thresholds();
    assert_ne!(
        before, after,
        "the learned window did not move the compaction lines"
    );
    assert_eq!(
        after.blocked,
        CompactConfig::default().resolve_blocked_threshold(64_000)
    );
}

// ─── Provider-usage estimation ─────────────────────────────────────────

/// The provider's own count of the last request beats the character
/// heuristic: CJK is about one token per character where the heuristic
/// assumes four, so a Chinese prompt is underestimated three-fold and the
/// compaction line is crossed far too late.
#[tokio::test]
async fn estimation_prefers_provider_usage() {
    let (mut engine, _rx, _session) = make_test_engine();
    let mut turn = TurnRuntime::new(TokenBudget::with_defaults());

    // 400 Chinese characters: the heuristic calls this 300 tokens, the
    // provider would report about 400.
    let cjk = "压缩上下文窗口的正确做法是先把真实大小量出来，而不是靠字符数估算。".repeat(10);
    turn.messages = vec![Message::user(cjk)];
    let heuristic = PromptCompiler::estimate_message_tokens(&turn.messages);
    assert!(
        heuristic < 400,
        "the fixture must be underestimated by the heuristic: {heuristic}"
    );

    assert_eq!(
        engine.turn_context_tokens(&turn),
        heuristic,
        "with no measurement the estimate is the heuristic"
    );

    engine.record_request_shape(&turn);
    engine.record_prompt_tokens(
        &turn,
        &UsageSummary {
            input_tokens: 400,
            output_tokens: 12,
            cache_read_tokens: 0,
            cache_creation_tokens: 0,
        },
    );
    assert_eq!(
        engine.turn_context_tokens(&turn),
        400,
        "the provider's measurement must replace the heuristic"
    );

    // What arrives after the measured request is estimated on top of it.
    turn.messages.push(Message::assistant("x".repeat(400)));
    assert_eq!(
        engine.turn_context_tokens(&turn),
        500,
        "the appended message must be added to the measured prefix"
    );
}

/// The measurement describes the request that produced it. The next turn
/// rebuilds its history from the same session messages and appends to it,
/// so the anchor still applies — this is the case that matters, because
/// the request that overflows is the one after the measurement.
#[tokio::test]
async fn a_measurement_carries_into_the_next_turn() {
    let (mut engine, _rx, mut session) = make_test_engine();
    session.messages = vec![Message::user("the task"), Message::assistant("step one")];
    engine.set_session(session);

    let mut turn = TurnRuntime::new(TokenBudget::with_defaults());
    turn.messages = vec![Message::user("the task"), Message::assistant("step one")];
    turn.set_history_range(0, 2);
    engine.record_request_shape(&turn);
    engine.record_prompt_tokens(
        &turn,
        &UsageSummary {
            input_tokens: 2_000,
            output_tokens: 20,
            cache_read_tokens: 0,
            cache_creation_tokens: 0,
        },
    );

    // The next turn: a fresh runtime, the same history plus new messages.
    let mut next = TurnRuntime::new(TokenBudget::with_defaults());
    next.messages = vec![
        Message::user("the task"),
        Message::assistant("step one"),
        Message::assistant("step two: a new message the provider has not seen"),
    ];
    next.set_history_range(0, 3);

    let appended = PromptCompiler::estimate_message_tokens(&next.messages[2..]);
    assert_eq!(
        engine.turn_context_tokens(&next),
        2_000 + appended,
        "the previous turn's measurement must still anchor this turn"
    );
}

/// Cached input is part of the request. Anthropic reports the uncached
/// remainder in `input_tokens`; measuring only that would make a
/// cache-heavy session look almost empty.
#[tokio::test]
async fn cached_input_counts_toward_the_measurement() {
    let (mut engine, _rx, _session) = make_test_engine();
    let mut turn = TurnRuntime::new(TokenBudget::with_defaults());
    turn.messages = vec![Message::user("x".repeat(4_000))];
    engine.record_request_shape(&turn);
    engine.record_prompt_tokens(
        &turn,
        &UsageSummary {
            input_tokens: 200,
            output_tokens: 40,
            cache_read_tokens: 900,
            cache_creation_tokens: 100,
        },
    );
    assert_eq!(engine.turn_context_tokens(&turn), 1_200);
}

/// A measurement the request could not have produced — fewer tokens than
/// the system prompt alone — is not about this request; anchoring on it
/// would make the context look permanently tiny.
#[tokio::test]
async fn a_usage_report_below_the_system_prompt_is_ignored() {
    let (mut engine, _rx, _session) = make_test_engine();
    let mut turn = TurnRuntime::new(TokenBudget::with_defaults());
    turn.messages = vec![Message::system("s".repeat(8_000)), Message::user("hi")];
    engine.record_request_shape(&turn);
    let before = engine.turn_context_tokens(&turn);

    engine.record_prompt_tokens(
        &turn,
        &UsageSummary {
            input_tokens: 100,
            output_tokens: 5,
            cache_read_tokens: 0,
            cache_creation_tokens: 0,
        },
    );

    assert_eq!(
        engine.turn_context_tokens(&turn),
        before,
        "a 100-token report cannot describe a request with a 2 000-token prompt"
    );
}

/// Compaction replaces the messages the measurement described, so the
/// anchor must stop applying rather than undercount the new history.
#[tokio::test]
async fn compaction_invalidates_the_usage_anchor() {
    let (mut engine, _rx, _session) = make_test_engine();
    let mut turn = TurnRuntime::new(TokenBudget::with_defaults());
    turn.messages = vec![
        Message::user("start"),
        Message::assistant("y".repeat(8_000)),
        Message::assistant("z".repeat(8_000)),
    ];
    turn.set_history_range(0, 3);
    engine.record_request_shape(&turn);
    engine.record_prompt_tokens(
        &turn,
        &UsageSummary {
            input_tokens: 4_000,
            output_tokens: 10,
            cache_read_tokens: 0,
            cache_creation_tokens: 0,
        },
    );
    assert_eq!(engine.turn_context_tokens(&turn), 4_000);

    // Compaction folds three messages into one short summary.
    turn.replace_history(vec![Message::user("a much shorter summary")]);

    let heuristic = PromptCompiler::estimate_message_tokens(&turn.messages);
    assert_eq!(
        engine.turn_context_tokens(&turn),
        heuristic,
        "the anchor described messages that are gone; the estimate must fall \
         back to the history as it is now"
    );
}

// ─── Background summary pre-generation ─────────────────────────────────

/// Records how many summaries were requested and serves a canned one.
struct CountingSummaryBackend {
    calls: Arc<std::sync::atomic::AtomicUsize>,
}

#[async_trait::async_trait]
impl crate::compaction_backend::CompactionBackend for CountingSummaryBackend {
    fn kind(&self) -> crate::compaction_backend::CompactionKind {
        crate::compaction_backend::CompactionKind::Remote
    }

    fn name(&self) -> &'static str {
        "counting"
    }

    async fn summarize(
        &self,
        _request: crate::compaction_backend::CompactionRequest,
    ) -> Result<String, String> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok("a summary of the middle of the conversation".into())
    }
}

/// A conversation big enough to sit between the warning and compaction
/// lines of a 32K window.
fn warned_turn() -> TurnRuntime {
    let mut turn = TurnRuntime::new(TokenBudget::with_defaults());
    turn.messages.push(Message::user("the task for this run"));
    for i in 0..14 {
        turn.messages.push(Message::assistant(format!(
            "step {i}: {}",
            "x".repeat(3_000)
        )));
    }
    turn.set_history_range(0, turn.messages.len());
    turn
}

/// Crossing the warning line starts the summary in the background, and
/// the compaction that follows uses it instead of paying for a
/// round-trip on the critical path.
#[tokio::test]
async fn the_warning_line_starts_a_background_summary() {
    let (mut engine, _rx, _session) = make_test_engine();
    engine.learn_context_window(32_000);
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    engine.set_compaction_backend(Arc::new(CountingSummaryBackend {
        calls: Arc::clone(&calls),
    }));

    let mut turn = warned_turn();
    let tokens = turn.context_tokens(None);
    let thresholds = engine.compact_thresholds();
    assert_eq!(
        thresholds.level(tokens),
        compact::ContextLevel::Warn,
        "the fixture must sit between the lines: {tokens} tokens, {thresholds:?}"
    );

    engine
        .maybe_compact_on_threshold(&mut turn, &SubmitOptions::default(), 1)
        .await;

    // The pre-generation runs on its own task: wait for it rather than
    // assuming a schedule.
    for _ in 0..200 {
        if calls.load(Ordering::SeqCst) > 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "the warning line did not start a background summary"
    );

    // Now cross the compaction line, and let compaction use the digest.
    for i in 14..24 {
        turn.messages.push(Message::assistant(format!(
            "step {i}: {}",
            "y".repeat(3_000)
        )));
    }
    turn.set_history_range(0, turn.messages.len());
    assert!(matches!(
        engine.compact_thresholds().level(turn.context_tokens(None)),
        compact::ContextLevel::Compact | compact::ContextLevel::Blocked
    ));

    let reason = engine
        .maybe_compact_on_threshold(&mut turn, &SubmitOptions::default(), 1)
        .await;
    assert!(reason.is_none(), "compaction failed: {reason:?}");
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "compaction re-requested a summary it already had"
    );
}

/// A summarising pass on a wide window keeps the tail the landing line
/// has room for. Only an eighth of the window — or the last eight
/// messages — landed the context far below the line: the r4 benchmark's
/// passes left 25–55 K of headroom unused and summarized history the
/// model was still working from.
#[tokio::test]
async fn a_summary_on_a_wide_window_lands_near_its_landing_target() {
    let (mut engine, _rx, _session) = make_test_engine();
    engine.learn_context_window(131_072);
    engine.set_compaction_backend(Arc::new(CountingSummaryBackend {
        calls: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
    }));

    // ~90 000 heuristic tokens of agentic history: one request, then a
    // long run of steps.
    let mut turn = TurnRuntime::new(TokenBudget::with_defaults());
    turn.messages.push(Message::user("the task for this run"));
    for i in 0..100 {
        turn.messages.push(Message::assistant(format!(
            "step {i}: {}",
            "x".repeat(3_600)
        )));
    }
    turn.set_history_range(0, turn.messages.len());

    let outcome = engine
        .run_compact_recovery(
            &mut turn,
            &SubmitOptions::default(),
            1,
            CompactTrigger::TokenThreshold,
        )
        .await;

    let CompactOutcome::Compacted {
        summary,
        tokens_after,
        target_tokens,
        ..
    } = outcome
    else {
        panic!("expected a summary compaction, got {outcome:?}");
    };
    assert_eq!(summary.label(), "summarized");
    assert!(
        tokens_after * 2 > target_tokens,
        "the summary landed at {tokens_after} against a {target_tokens} \
         target: it kept far less history than the landing line has room for"
    );
    assert!(
        tokens_after < target_tokens,
        "the pass must still land under its target: {tokens_after} vs {target_tokens}"
    );
}

/// With pre-generation off, the summary is made when compaction needs it
/// — the behaviour before this existed, kept intact behind the switch.
#[tokio::test]
async fn a_disabled_prefetch_summarizes_only_at_compaction() {
    let (mut engine, _rx, _session) = make_test_engine();
    engine.learn_context_window(32_000);
    engine.set_compact_config(CompactConfig {
        background_summary: false,
        ..CompactConfig::default()
    });
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    engine.set_compaction_backend(Arc::new(CountingSummaryBackend {
        calls: Arc::clone(&calls),
    }));

    let mut turn = warned_turn();
    engine
        .maybe_compact_on_threshold(&mut turn, &SubmitOptions::default(), 1)
        .await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(
        calls.load(Ordering::SeqCst),
        0,
        "a disabled prefetch must not call the summarizer"
    );

    for i in 14..24 {
        turn.messages.push(Message::assistant(format!(
            "step {i}: {}",
            "y".repeat(3_000)
        )));
    }
    turn.set_history_range(0, turn.messages.len());
    let reason = engine
        .maybe_compact_on_threshold(&mut turn, &SubmitOptions::default(), 1)
        .await;
    assert!(reason.is_none(), "compaction failed: {reason:?}");
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "the synchronous path must still summarize"
    );
}

// ─── Cache-TTL compaction ──────────────────────────────────────────────

/// A cold cache is not by itself a reason to compact a small context:
/// nothing has gone wrong, and the pass is skipped without a model call.
#[tokio::test]
async fn a_warm_cache_is_not_a_reason_to_compact() {
    let (mut engine, _rx, _session) = make_test_engine();
    let mut turn = TurnRuntime::new(TokenBudget::with_defaults());
    turn.messages = vec![Message::user("hello")];

    // Never sent a request — no TTL to have elapsed.
    assert!(
        engine
            .maybe_compact_on_cache_ttl(&mut turn, &SubmitOptions::default(), 1)
            .await
            .is_none()
    );

    // A request a moment ago leaves the cache warm.
    engine.set_last_request_at(Instant::now());
    assert!(
        engine
            .maybe_compact_on_cache_ttl(&mut turn, &SubmitOptions::default(), 1)
            .await
            .is_none()
    );
}

/// A tidy-up that removed nothing must not run again at the same size.
///
/// The cache goes cold again after every long tool call, so the trigger
/// fires on nearly every turn of a run that shells out. A pass that found
/// nothing to remove finds nothing again when the history has not moved,
/// and the session used to pay for it every turn: both compaction hooks,
/// a clone of the whole history, a token estimate over it, and a
/// `compaction` frame in the stream. A benchmark run reported two of them
/// for exactly this reason.
#[tokio::test]
async fn a_cache_ttl_pass_that_removed_nothing_is_not_repeated_at_the_same_size() {
    let (mut engine, _rx, _session) = make_test_engine();
    let mut turn = TurnRuntime::new(TokenBudget::with_defaults());
    // Every tool result is within `keep_recent`, so the lightest pass has
    // nothing eligible to shrink: the no-op shape, not the shrink shape.
    turn.messages = vec![Message::user("hello")];
    turn.set_history_range(0, turn.messages.len());

    let cold_secs = engine.compact_config.cache_ttl_secs + 1;
    let cold = || Instant::now() - std::time::Duration::from_secs(cold_secs);

    engine.set_last_request_at(cold());
    let first = engine
        .maybe_compact_on_cache_ttl(&mut turn, &SubmitOptions::default(), 1)
        .await;
    assert!(
        matches!(first, Some(CompactOutcome::NoProgress { .. })),
        "the fixture must produce the empty pass: {first:?}"
    );
    assert_eq!(
        turn.compact_ttl_no_progress, 1,
        "the no-op was not recorded"
    );

    // The cache goes cold again with the history exactly where it was.
    engine.set_last_request_at(cold());
    let second = engine
        .maybe_compact_on_cache_ttl(&mut turn, &SubmitOptions::default(), 2)
        .await;
    assert!(
        matches!(second, Some(CompactOutcome::BackedOff { .. })),
        "the empty pass ran again at the same size: {second:?}"
    );
    // Standing down must not be free either: a backed-off turn spends no
    // recovery retry and does not touch the maintenance counters again.
    assert_eq!(turn.compact_ttl_no_progress, 1, "{second:?}");
    assert_eq!(turn.recovery_count, 0, "standing down spent a retry");
}

/// The backoff is a statement about a history, so a changed history lifts
/// it. A threshold pass that compacts leaves the history smaller than the
/// size the tidy-up backed off at — and the backoff survives the turn
/// boundary, so without lifting it the tidy-up would stay stood down for
/// the rest of the session.
#[tokio::test]
async fn a_compacted_history_lifts_the_cache_ttl_backoff() {
    let (mut engine, _rx, _session) = make_test_engine();
    let mut turn = TurnRuntime::new(TokenBudget::with_defaults());
    // Plain text, never a tool result: the lightest pass only truncates
    // tool output, so this history is one it can only come away from empty.
    turn.messages = vec![Message::user("start")];
    for i in 0..8 {
        turn.messages.push(Message::assistant(format!(
            "step {i}: {}",
            "y".repeat(4_000)
        )));
    }
    turn.set_history_range(0, turn.messages.len());

    let cold_secs = engine.compact_config.cache_ttl_secs + 1;
    engine.set_last_request_at(Instant::now() - std::time::Duration::from_secs(cold_secs));
    let outcome = engine
        .maybe_compact_on_cache_ttl(&mut turn, &SubmitOptions::default(), 1)
        .await;
    assert!(
        matches!(outcome, Some(CompactOutcome::NoProgress { .. })),
        "the fixture must produce the empty pass: {outcome:?}"
    );
    assert_eq!(
        turn.compact_ttl_no_progress, 1,
        "the no-op was not recorded"
    );
    let backed_off_at = turn.compact_ttl_no_progress_tokens;

    // The real accounting tail, on the real trigger, with a history that
    // really changed. Nothing here is set by hand: the point is that
    // `finish_compaction` is what lifts the backoff.
    engine
        .finish_compaction(
            &mut turn,
            CompactResult {
                strategy: CompactStrategy::Auto,
                effective: CompactStrategy::Auto,
                messages: vec![Message::user("summarized")],
                tokens_removed: 1_000,
                boundary_inserted: false,
                boundary_index: None,
            },
            CompactTrigger::TokenThreshold,
            SummaryOutcome::NotRequested,
        )
        .await;

    assert!(
        backed_off_at > 0,
        "the fixture never recorded a size to back off at"
    );
    assert_eq!(
        turn.compact_ttl_no_progress, 0,
        "a changed history left the maintenance tidy-up stood down"
    );
    assert_eq!(turn.compact_ttl_no_progress_tokens, 0);
}

/// The mirror of the test above: a threshold pass that changed nothing is
/// not a reason to lift the backoff, because the history it describes is
/// the same one.
#[tokio::test]
async fn a_threshold_pass_that_changed_nothing_keeps_the_cache_ttl_backoff() {
    let (mut engine, _rx, _session) = make_test_engine();
    let mut turn = TurnRuntime::new(TokenBudget::with_defaults());
    turn.messages = vec![Message::user("hello")];
    turn.set_history_range(0, turn.messages.len());
    turn.compact_ttl_no_progress = 2;
    turn.compact_ttl_no_progress_tokens = 1_000;

    let unchanged = turn.messages.clone();
    engine
        .finish_compaction(
            &mut turn,
            CompactResult {
                strategy: CompactStrategy::Micro,
                effective: CompactStrategy::Micro,
                messages: unchanged,
                tokens_removed: 0,
                boundary_inserted: false,
                boundary_index: None,
            },
            CompactTrigger::TokenThreshold,
            SummaryOutcome::NotRequested,
        )
        .await;

    assert_eq!(
        turn.compact_ttl_no_progress, 2,
        "a pass that changed nothing lifted the backoff anyway"
    );
    assert_eq!(turn.compact_ttl_no_progress_tokens, 1_000);
}

/// Once the token line is crossed the threshold path owns compaction, and
/// the TTL pass stands down rather than compacting twice for one reason.
#[tokio::test]
async fn the_cache_ttl_pass_stands_down_at_the_token_line() {
    let (mut engine, _rx, _session) = make_test_engine();
    let mut turn = TurnRuntime::new(TokenBudget::with_defaults());

    // A context past the compaction line for this model.
    let auto = compact::CompactThresholds::resolve(&engine.model, &engine.compact_config).auto;
    turn.messages = vec![Message::user("x".repeat(auto * 4 + 4_000))];
    assert!(
        PromptCompiler::estimate_message_tokens(&turn.messages) >= auto,
        "the fixture must cross the compaction line"
    );

    // The cache went cold while the session sat idle.
    engine.set_last_request_at(
        Instant::now() - std::time::Duration::from_secs(engine.compact_config.cache_ttl_secs + 1),
    );

    let outcome = engine
        .maybe_compact_on_cache_ttl(&mut turn, &SubmitOptions::default(), 1)
        .await;
    assert!(
        matches!(
            outcome,
            Some(CompactOutcome::DeferredToThresholdPath { .. })
        ),
        "{outcome:?}"
    );
}

/// A cold cache below the token line compacts, and the pass is charged to
/// nobody's recovery budget — tidying up must not starve a real recovery.
#[tokio::test]
async fn a_cold_cache_below_the_token_line_compacts_without_spending_a_retry() {
    let (mut engine, _rx, _session) = make_test_engine();
    let mut turn = TurnRuntime::new(TokenBudget::with_defaults());
    turn.messages = vec![Message::user("hello")];
    turn.recovery_count = 0;

    engine.set_last_request_at(
        Instant::now() - std::time::Duration::from_secs(engine.compact_config.cache_ttl_secs + 1),
    );

    let outcome = engine
        .maybe_compact_on_cache_ttl(&mut turn, &SubmitOptions::default(), 1)
        .await;

    assert!(outcome.is_some(), "a cold cache should be acted on");
    assert_eq!(
        turn.recovery_count, 0,
        "a maintenance pass must not spend a recovery retry"
    );
}

/// The turn loop reaches the TTL pass: a cold cache is compacted before
/// the request goes out, and the turn still completes.
#[tokio::test]
async fn the_turn_loop_compacts_a_cold_cache_before_the_request() {
    let tmp = tempfile::tempdir().unwrap();
    let (mut engine, _rx, session) = make_test_engine();
    engine.set_transcript_path(tmp.path().to_path_buf());
    let transcript = tmp.path().join(format!("{}.jsonl", session.session_id));
    seed_transcript(&transcript, &[Message::user("earlier history")]);

    // A cold cache below the line runs the lightest pass. Give it
    // something to shrink: a no-op would (correctly) leave the transcript
    // alone, and this test is about the transcript being rewritten.
    engine.session.messages = read_result_history(7);

    engine.set_last_request_at(
        Instant::now() - std::time::Duration::from_secs(engine.compact_config.cache_ttl_secs + 1),
    );

    let reason = engine
        .submit("go".into(), SubmitOptions::default())
        .await
        .unwrap();
    assert!(matches!(reason, TerminalReason::Completed), "{reason:?}");

    // The pass ran: the pre-compact backup is on disk, and the
    // replacement history was announced to the session owner rather than
    // written into the transcript by the engine.
    let backups: Vec<PathBuf> = std::fs::read_dir(tmp.path())
        .unwrap()
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| p.to_string_lossy().contains(".backup."))
        .collect();
    assert_eq!(backups.len(), 1, "the cold cache should have compacted");
    assert!(
        std::fs::read_to_string(&transcript)
            .unwrap()
            .contains("earlier history"),
        "the engine must not rewrite the sink's file"
    );
}

/// The idle timer's rule, without a clock: nothing before a request has
/// been sent, nothing while the cache is warm, and nothing twice for the
/// same idle window.
#[test]
fn the_cache_ttl_timer_rule_fires_once_per_idle_window() {
    let wake_after = Duration::from_secs(270);
    let now = Instant::now();
    let cold = now - Duration::from_secs(300);

    assert!(
        !cache_ttl_timer_should_request(None, None, wake_after),
        "no request has been sent, so there is no cache to keep warm"
    );
    assert!(
        !cache_ttl_timer_should_request(Some(now), None, wake_after),
        "a request a moment ago leaves the cache warm"
    );
    assert!(
        cache_ttl_timer_should_request(Some(cold), None, wake_after),
        "a request past the TTL has left a cold cache behind it"
    );
    assert!(
        cache_ttl_timer_should_request(
            Some(cold),
            Some(now - Duration::from_secs(400)),
            wake_after
        ),
        "the request came after the last fire, so this is a new idle window"
    );
    assert!(
        !cache_ttl_timer_should_request(
            Some(cold),
            Some(now - Duration::from_secs(200)),
            wake_after
        ),
        "the timer already asked for this idle window"
    );
}

/// With no cache TTL configured there is no cache to keep warm, so no
/// timer is started; with one, the timer starts.
#[tokio::test]
async fn no_cache_ttl_means_no_timer() {
    let (mut engine, _rx, _session) = make_test_engine();
    engine.compact_config.cache_ttl_secs = 0;
    assert!(engine.spawn_cache_ttl_timer().is_none());

    engine.compact_config.cache_ttl_secs = 1;
    assert!(
        engine.spawn_cache_ttl_timer().is_some(),
        "a configured TTL should arm the timer"
    );
}

/// The session's first turn starts the idle timer, so a session that goes
/// quiet is still watched.
#[tokio::test]
async fn the_first_turn_starts_the_idle_timer() {
    let (mut engine, _rx, _session) = make_test_engine();
    assert!(engine.cache_ttl_timer.is_none());

    engine
        .submit("hello".into(), SubmitOptions::default())
        .await
        .expect("the mock provider answers");

    assert!(
        engine.cache_ttl_timer.is_some(),
        "the session should be watched for idleness after its first turn"
    );
}

/// A session that sits idle past the cache TTL asks for compaction on its
/// own — no next request is needed to reach the turn-boundary check.
#[tokio::test]
async fn an_idle_session_requests_compaction_when_its_cache_goes_cold() {
    let (mut engine, mut rx, _session) = make_test_engine();
    // The shortest honest window: a 1s TTL wakes at 90% of it.
    engine.compact_config.cache_ttl_secs = 1;
    engine.set_last_request_at(Instant::now());

    let _timer = engine.spawn_cache_ttl_timer().expect("a TTL is configured");

    let event = tokio::time::timeout(Duration::from_secs(10), rx.recv())
        .await
        .expect("the idle timer should ask for compaction")
        .expect("the event channel is open");

    assert!(
        matches!(
            event,
            EngineEvent::Compaction(CompactionEvent::Requested { ref trigger })
                if trigger == "cache_ttl"
        ),
        "got {event:?}"
    );
}

/// The outcome of a compaction pass reaches the event stream, so a caller
/// can see that compaction ran and what it did.
#[tokio::test]
async fn a_compaction_outcome_reaches_the_event_stream() {
    let (mut engine, mut rx, _session) = make_test_engine();
    let mut turn = TurnRuntime::new(TokenBudget::with_defaults());
    turn.messages = vec![Message::user("hello")];

    engine.set_last_request_at(
        Instant::now() - Duration::from_secs(engine.compact_config.cache_ttl_secs + 1),
    );
    let outcome = engine
        .maybe_compact_on_cache_ttl(&mut turn, &SubmitOptions::default(), 1)
        .await
        .expect("a cold cache is acted on");

    let expected = compaction_event_from_outcome(&outcome);
    let mut seen = Vec::new();
    while let Ok(event) = rx.try_recv() {
        seen.push(event);
    }
    assert!(
        seen.iter().any(
            |event| matches!(event, EngineEvent::Compaction(reported) if *reported == expected)
        ),
        "the outcome {expected:?} should be on the stream, got {seen:?}"
    );
}

/// The pass standing down is also reported: a caller that sees nothing
/// cannot tell "not needed" from "not reached".
#[tokio::test]
async fn a_compaction_pass_that_stands_down_is_reported() {
    let (mut engine, mut rx, _session) = make_test_engine();
    let mut turn = TurnRuntime::new(TokenBudget::with_defaults());

    let auto = compact::CompactThresholds::resolve(&engine.model, &engine.compact_config).auto;
    turn.messages = vec![Message::user("x".repeat(auto * 4 + 4_000))];
    engine.set_last_request_at(
        Instant::now() - Duration::from_secs(engine.compact_config.cache_ttl_secs + 1),
    );

    let outcome = engine
        .maybe_compact_on_cache_ttl(&mut turn, &SubmitOptions::default(), 1)
        .await;
    assert!(
        matches!(
            outcome,
            Some(CompactOutcome::DeferredToThresholdPath { .. })
        ),
        "{outcome:?}"
    );

    let mut seen = Vec::new();
    while let Ok(event) = rx.try_recv() {
        seen.push(event);
    }
    assert!(
        seen.iter().any(|event| matches!(
            event,
            EngineEvent::Compaction(CompactionEvent::DeferredToThresholdPath { .. })
        )),
        "standing down should be on the stream, got {seen:?}"
    );
}

// ─── Wired feature flags ───────────────────────────────────────────────

fn test_engine_with_api(
    api: Box<dyn ApiClient>,
) -> (QueryEngine, mpsc::UnboundedReceiver<EngineEvent>) {
    let (tx, rx) = mpsc::unbounded_channel();
    let checker = PermissionChecker::new(PermissionMode::BypassPermissions);
    let session = SessionState::new(std::path::PathBuf::from("/tmp/test"));
    let mut engine = QueryEngine::new(
        api,
        ModelId::sonnet(),
        session,
        PermissionEngine::new(checker),
        tx,
    );
    engine.set_tool_executor(Box::new(StubOkToolExecutor));
    (engine, rx)
}

fn drain_events(rx: &mut mpsc::UnboundedReceiver<EngineEvent>) -> Vec<EngineEvent> {
    let mut events = Vec::new();
    while let Ok(event) = rx.try_recv() {
        events.push(event);
    }
    events
}

#[test]
fn team_context_block_reads_the_installed_context() {
    let (mut engine, _rx, _session) = make_test_engine();
    assert!(
        engine.team_context_block().is_none(),
        "no installed context must leave the prompt unchanged"
    );

    let mut context = crate::team_context::TeamContext::new("team_alpha".into());
    context.add_note(
        "Storage".into(),
        "Use Postgres for durable state".into(),
        "alice".into(),
    );
    context.add_work_item(crate::team_context::WorkItem {
        id: "w1".into(),
        description: "Wire the remaining flags".into(),
        worker_id: "bob".into(),
        remaining_steps: 2,
    });
    context.record_activity("carol".into(), "opened a pull request".into());
    engine.set_team_context(std::sync::Arc::new(std::sync::Mutex::new(context)));

    let block = engine.team_context_block().expect("the installed context");
    assert!(block.contains("team_alpha"), "{block}");
    assert!(block.contains("Use Postgres for durable state"), "{block}");
    assert!(block.contains("Wire the remaining flags"), "{block}");
    assert!(block.contains("opened a pull request"), "{block}");
}

struct StreamingToolCallApi;

#[async_trait::async_trait]
impl ApiClient for StreamingToolCallApi {
    fn clone_box(&self) -> Box<dyn ApiClient> {
        Box::new(Self)
    }

    async fn create_message(
        &self,
        _system: &str,
        _messages: &[serde_json::Value],
        _model: &ModelId,
        _max_tokens: u32,
        _tools: &[crate::tool_executor::ToolInfo],
    ) -> Result<ApiResponse, ApiError> {
        Ok(ApiResponse {
            content: String::new(),
            tool_calls: vec![ToolCall {
                id: "tc_stream".into(),
                name: "bash".into(),
                input: serde_json::json!({"command": "true"}),
            }],
            usage: UsageSummary {
                input_tokens: 10,
                output_tokens: 5,
                cache_read_tokens: 0,
                cache_creation_tokens: 0,
            },
            stop_reason: "tool_use".into(),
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
        _tools: &[crate::tool_executor::ToolInfo],
    ) -> std::pin::Pin<Box<dyn futures::Stream<Item = StreamEvent> + Send + 'static>> {
        Box::pin(futures::stream::iter(vec![
            StreamEvent::ToolCallBlockStart {
                id: "tc_stream".into(),
                name: "bash".into(),
            },
            StreamEvent::ToolCallBlockEnd {
                id: "tc_stream".into(),
                input: serde_json::json!({"command": "true"}),
            },
            StreamEvent::StopReason("tool_use".into()),
            StreamEvent::StreamEnd,
        ]))
    }
}

#[tokio::test]
async fn streaming_tool_execution_flag_gates_early_execution() {
    let (mut engine, _rx) = test_engine_with_api(Box::new(StreamingToolCallApi));
    let options = SubmitOptions::default();

    // Default: off, matching the reference. The call is assembled during
    // the stream but returned for execution after it completes.
    assert!(!engine.streaming_tool_execution());
    let mut turn = TurnRuntime::new(TokenBudget::with_defaults());
    let deferred = engine
        .send_request_streaming(&mut turn, &options)
        .await
        .unwrap();
    assert!(deferred.early_calls.is_empty());
    assert_eq!(deferred.tool_calls.len(), 1);
    assert_eq!(deferred.tool_calls[0].id, "tc_stream");

    // On: the call executes while the stream is still open and comes
    // back as an early result rather than a deferred call.
    engine.set_streaming_tool_execution(true);
    let mut turn = TurnRuntime::new(TokenBudget::with_defaults());
    let early = engine
        .send_request_streaming(&mut turn, &options)
        .await
        .unwrap();
    assert_eq!(early.early_calls.len(), 1);
    assert_eq!(early.early_calls[0].id, "tc_stream");
    assert_eq!(early.early_results.len(), 1);
    assert_eq!(early.early_results[0].tool_call_id, "tc_stream");
    assert!(early.tool_calls.is_empty());
}

/// Tool time spent inside the stream is not counted as provider time.
///
/// With early execution on, a tool runs while the provider is still
/// delivering the rest of the answer. The stream's wall clock contains
/// that work, and so does `tool_ms`; without netting it out the two
/// figures would double-count the same seconds and could exceed the turn.
#[tokio::test]
async fn early_tool_time_is_not_counted_against_the_provider() {
    /// A tool that takes long enough to survive the millisecond
    /// truncation every timing figure goes through.
    struct SlowToolExecutor;

    #[async_trait::async_trait]
    impl crate::tool_executor::ToolExecutor for SlowToolExecutor {
        async fn execute(
            &self,
            tool_call_id: &str,
            tool_name: &str,
            _input: &serde_json::Value,
        ) -> crate::tool_executor::ToolDispatchOutcome {
            tokio::time::sleep(std::time::Duration::from_millis(30)).await;
            crate::tool_executor::ToolDispatchOutcome {
                result: ToolResult {
                    tool_call_id: tool_call_id.to_string(),
                    output: format!("slow ok: {tool_name}"),
                    is_error: false,
                    images: Vec::new(),
                },
            }
        }
    }

    let (mut engine, _rx) = test_engine_with_api(Box::new(StreamingToolCallApi));
    engine.set_tool_executor(Box::new(SlowToolExecutor));
    engine.set_streaming_tool_execution(true);
    let options = SubmitOptions::default();
    let mut turn = TurnRuntime::new(TokenBudget::with_defaults());

    engine
        .send_request_streaming(&mut turn, &options)
        .await
        .unwrap();

    let (model_ms, tool_ms) = engine.cost_tracker().current_turn_timing();
    let overlapped = u64::try_from(engine.early_tool_time.as_millis()).unwrap_or(u64::MAX);
    assert!(
        overlapped >= 30,
        "the early tool was not timed, so nothing was netted out: {overlapped}ms"
    );
    assert_eq!(
        tool_ms, overlapped,
        "the early call's time is the turn's tool time"
    );
    // The mock answers with no latency, so the stream's whole wall clock
    // was the tool call. Netting it out must leave the provider with
    // (near) nothing rather than double-counting the same seconds.
    assert!(
        model_ms < overlapped,
        "provider time {model_ms}ms was not netted against the \
         {overlapped}ms the tool spent inside the stream"
    );
}

/// A provider that rejects the request with a non-retryable 400 in both
/// the streaming and non-streaming paths.
struct NonRetryableApi;

#[async_trait::async_trait]
impl ApiClient for NonRetryableApi {
    fn clone_box(&self) -> Box<dyn ApiClient> {
        Box::new(Self)
    }

    async fn create_message(
        &self,
        _system: &str,
        _messages: &[serde_json::Value],
        _model: &ModelId,
        _max_tokens: u32,
        _tools: &[crate::tool_executor::ToolInfo],
    ) -> Result<ApiResponse, crate::api_client::ApiError> {
        Err(crate::api_client::ApiError::Response {
            status: 400,
            message: "bad request".into(),
        })
    }

    async fn create_message_streaming(
        &self,
        _system: &str,
        _messages: &[serde_json::Value],
        _model: &ModelId,
        _max_tokens: u32,
        _tools: &[crate::tool_executor::ToolInfo],
    ) -> std::pin::Pin<Box<dyn futures::Stream<Item = StreamEvent> + Send + 'static>> {
        Box::pin(futures::stream::iter(vec![
            StreamEvent::Error(crate::api_client::ApiError::Response {
                status: 400,
                message: "bad request".into(),
            }),
            StreamEvent::StreamEnd,
        ]))
    }
}

/// A non-retryable failure that produced nothing usable fails the turn.
///
/// It used to fall through as `end_turn` with empty content, so the caller
/// started another request — which is why a 400 looked like a hang.
#[tokio::test]
async fn a_non_retryable_stream_failure_fails_the_turn() {
    let (mut engine, _rx) = test_engine_with_api(Box::new(NonRetryableApi));
    let options = SubmitOptions::default();
    let mut turn = TurnRuntime::new(TokenBudget::with_defaults());
    let error = engine
        .send_request_streaming(&mut turn, &options)
        .await
        .expect_err("a 400 with no content must fail the turn");
    assert!(matches!(error, TurnError::Fatal { .. }), "{error:?}");
    assert!(
        error.message().contains("bad request"),
        "the provider message should reach the caller: {}",
        error.message()
    );
}

/// A provider whose stream ends cleanly with nothing in it, plus the
/// non-streaming answer the retry should pick up.
struct EmptyStreamApi {
    fallback: Option<&'static str>,
    fallback_calls: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}

#[async_trait::async_trait]
impl ApiClient for EmptyStreamApi {
    fn clone_box(&self) -> Box<dyn ApiClient> {
        Box::new(Self {
            fallback: self.fallback,
            fallback_calls: std::sync::Arc::clone(&self.fallback_calls),
        })
    }

    async fn create_message(
        &self,
        _system: &str,
        _messages: &[serde_json::Value],
        _model: &ModelId,
        _max_tokens: u32,
        _tools: &[crate::tool_executor::ToolInfo],
    ) -> Result<ApiResponse, ApiError> {
        self.fallback_calls
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(ApiResponse {
            content: self.fallback.unwrap_or_default().into(),
            tool_calls: Vec::new(),
            usage: UsageSummary::default(),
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
        _tools: &[crate::tool_executor::ToolInfo],
    ) -> std::pin::Pin<Box<dyn futures::Stream<Item = StreamEvent> + Send + 'static>> {
        Box::pin(futures::stream::iter(vec![
            StreamEvent::StopReason("end_turn".into()),
            StreamEvent::StreamEnd,
        ]))
    }
}

fn empty_stream_api(
    fallback: Option<&'static str>,
) -> (
    Box<dyn ApiClient>,
    std::sync::Arc<std::sync::atomic::AtomicUsize>,
) {
    let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    (
        Box::new(EmptyStreamApi {
            fallback,
            fallback_calls: std::sync::Arc::clone(&calls),
        }),
        calls,
    )
}

/// A clean end with no text and no tool call is not a finished answer.
///
/// It used to become `end_turn` with empty content, which the loop
/// reported as success — a headless run could stop early with nothing.
#[tokio::test]
async fn an_empty_stream_retries_the_turn_non_streaming() {
    let (api, calls) = empty_stream_api(Some("the answer"));
    let (mut engine, _rx) = test_engine_with_api(api);
    let options = SubmitOptions::default();
    let mut turn = TurnRuntime::new(TokenBudget::with_defaults());

    let response = engine
        .send_request_streaming(&mut turn, &options)
        .await
        .expect("the retry produced an answer");
    assert_eq!(response.content, "the answer");
    assert_eq!(
        calls.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "the empty stream must be retried exactly once"
    );
}

/// If the retry is empty too, the turn fails instead of reporting a
/// success with nothing in it.
#[tokio::test]
async fn an_empty_stream_with_an_empty_retry_fails_the_turn() {
    let (api, calls) = empty_stream_api(None);
    let (mut engine, _rx) = test_engine_with_api(api);
    let options = SubmitOptions::default();
    let mut turn = TurnRuntime::new(TokenBudget::with_defaults());

    let error = engine
        .send_request_streaming(&mut turn, &options)
        .await
        .expect_err("an empty answer must not complete the turn");
    assert!(matches!(error, TurnError::Fatal { .. }), "{error:?}");
    assert!(
        error.message().contains("empty response"),
        "{}",
        error.message()
    );
    assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
}

/// Returns a fixed summary on `create_message`, or an error when
/// `summary` is `None`, to exercise the fallback path.
struct SummaryApi {
    summary: Option<&'static str>,
}

#[async_trait::async_trait]
impl ApiClient for SummaryApi {
    fn clone_box(&self) -> Box<dyn ApiClient> {
        Box::new(Self {
            summary: self.summary,
        })
    }

    async fn create_message(
        &self,
        _system: &str,
        _messages: &[serde_json::Value],
        _model: &ModelId,
        _max_tokens: u32,
        _tools: &[crate::tool_executor::ToolInfo],
    ) -> Result<ApiResponse, ApiError> {
        match self.summary {
            Some(summary) => Ok(ApiResponse {
                content: summary.into(),
                tool_calls: Vec::new(),
                usage: UsageSummary::default(),
                stop_reason: "end_turn".into(),
                thinking: None,
                server_blocks: Vec::new(),
            }),
            None => Err(ApiError::Http("no lightweight client available".into())),
        }
    }

    async fn create_message_streaming(
        &self,
        _system: &str,
        _messages: &[serde_json::Value],
        _model: &ModelId,
        _max_tokens: u32,
        _tools: &[crate::tool_executor::ToolInfo],
    ) -> std::pin::Pin<Box<dyn futures::Stream<Item = StreamEvent> + Send + 'static>> {
        Box::pin(futures::stream::empty())
    }
}

#[tokio::test]
async fn tool_use_summaries_flag_emits_a_model_written_label() {
    let (mut engine, mut rx) = test_engine_with_api(Box::new(SummaryApi {
        summary: Some("Running a shell command"),
    }));
    engine.set_tool_use_summaries(true);
    let mut turn = TurnRuntime::new(TokenBudget::with_defaults());
    let call = ToolCall {
        id: "tc_summary".into(),
        name: "bash".into(),
        input: serde_json::json!({"command": "true"}),
    };
    let result = engine
        .execute_early_tool_call(&mut turn, call, &SubmitOptions::default())
        .await
        .unwrap();
    assert!(result.is_some(), "the tool call still executed");

    let events = drain_events(&mut rx);
    let summary = events
        .iter()
        .find_map(|event| match event {
            EngineEvent::ToolUseSummary { summary, .. } => Some(summary.clone()),
            _ => None,
        })
        .expect("a ToolUseSummary event");
    assert_eq!(summary, "Running a shell command");
    let start = events
        .iter()
        .find_map(|event| match event {
            EngineEvent::ToolCallStart { summary, .. } => Some(summary.clone()),
            _ => None,
        })
        .expect("a ToolCallStart event");
    assert_eq!(
        start, summary,
        "the start label must be the model-written summary"
    );
}

#[tokio::test]
async fn tool_use_summaries_flag_off_keeps_the_deterministic_label() {
    let (mut engine, mut rx) = test_engine_with_api(Box::new(SummaryApi {
        summary: Some("this text must never be requested"),
    }));
    assert!(!engine.tool_use_summaries());
    let mut turn = TurnRuntime::new(TokenBudget::with_defaults());
    let call = ToolCall {
        id: "tc_summary".into(),
        name: "bash".into(),
        input: serde_json::json!({"command": "true"}),
    };
    engine
        .execute_early_tool_call(&mut turn, call, &SubmitOptions::default())
        .await
        .unwrap();

    let events = drain_events(&mut rx);
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, EngineEvent::ToolUseSummary { .. })),
        "the summary event is gated by the flag: {events:?}"
    );
    let start = events
        .iter()
        .find_map(|event| match event {
            EngineEvent::ToolCallStart { summary, .. } => Some(summary.clone()),
            _ => None,
        })
        .expect("a ToolCallStart event");
    assert_eq!(
        start,
        ToolCall::summarize_activity("bash", &serde_json::json!({"command": "true"}))
    );
}

#[tokio::test]
async fn tool_use_summary_failure_falls_back_without_failing_the_turn() {
    let (mut engine, mut rx) = test_engine_with_api(Box::new(SummaryApi { summary: None }));
    engine.set_tool_use_summaries(true);
    let mut turn = TurnRuntime::new(TokenBudget::with_defaults());
    let call = ToolCall {
        id: "tc_summary".into(),
        name: "bash".into(),
        input: serde_json::json!({"command": "true"}),
    };
    let result = engine
        .execute_early_tool_call(&mut turn, call, &SubmitOptions::default())
        .await;
    assert!(
        result.unwrap().is_some(),
        "a failed summary must not fail the tool call"
    );

    let events = drain_events(&mut rx);
    let summary = events
        .iter()
        .find_map(|event| match event {
            EngineEvent::ToolUseSummary { summary, .. } => Some(summary.clone()),
            _ => None,
        })
        .expect("a ToolUseSummary event with the fallback label");
    assert_eq!(
        summary,
        ToolCall::summarize_activity("bash", &serde_json::json!({"command": "true"}))
    );
}

/// The engine installs a verifier that re-checks a path after a tool has
/// opened it; an unexpected path must not inherit the pre-check verdict.
#[tokio::test]
async fn the_engine_verifier_rechecks_an_opened_path() {
    use crate::permissions::{PermissionRuleSpec, RuleCompileContext};
    use std::sync::Mutex;

    #[derive(Clone, Default)]
    struct Capture(std::sync::Arc<Mutex<Option<crate::tool_executor::PathVerifier>>>);

    #[async_trait::async_trait]
    impl ToolExecutor for Capture {
        async fn execute(
            &self,
            _tool_call_id: &str,
            _tool_name: &str,
            _input: &serde_json::Value,
        ) -> crate::tool_executor::ToolDispatchOutcome {
            crate::tool_executor::ToolDispatchOutcome {
                result: ToolResult {
                    tool_call_id: "x".into(),
                    output: String::new(),
                    is_error: false,
                    images: Vec::new(),
                },
            }
        }

        fn set_path_verifier(&self, verifier: Option<crate::tool_executor::PathVerifier>) {
            *self.0.lock().unwrap() = verifier;
        }
    }

    let (mut engine, _rx, _session) = make_test_engine();
    let checker = engine.permission_checker();
    {
        let mut checker = checker.lock().unwrap();
        checker.set_mode(PermissionMode::Default);
        checker
            .add_specs(
                &[PermissionRuleSpec::parse(
                    "Read(./secret/**)",
                    crate::permissions::PermissionAction::Deny,
                )
                .unwrap()],
                &RuleCompileContext {
                    cwd: std::path::Path::new("/tmp"),
                    home: None,
                },
            )
            .unwrap();
    }
    let capture = Capture::default();
    engine.set_tool_executor(Box::new(capture.clone()));
    let verifier = capture
        .0
        .lock()
        .unwrap()
        .clone()
        .expect("verifier installed");

    assert!(verifier("Read", &[std::path::PathBuf::from("/tmp/secret/x")]).is_err());
    assert!(verifier("Read", &[std::path::PathBuf::from("/tmp/public/x")]).is_ok());
}
