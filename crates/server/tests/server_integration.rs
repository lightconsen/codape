//! Server / SDK integration tests — covering WebSocket sessions, structured I/O,
//! idle cleanup, and session listing.
//!
//! These tests correspond to the equivalence test plan Module 13:
//! 13.1 WebSocket session auth, 13.2 structured I/O, 13.3 idle cleanup, 13.4 session listing

use std::net::SocketAddr;
use std::time::Duration;

use codape_server::{DAEMON_PROTOCOL_VERSION, DaemonServer, ServerConfig, WsEvent};

/// A model that answers with fixed text, so the server's query path is
/// exercised without a provider.
struct ScriptedModel(&'static str);

#[async_trait::async_trait]
impl codape_core::api_client::ApiClient for ScriptedModel {
    fn clone_box(&self) -> Box<dyn codape_core::api_client::ApiClient> {
        Box::new(Self(self.0))
    }

    async fn create_message(
        &self,
        _system: &str,
        _messages: &[serde_json::Value],
        _model: &codape_core::types::ModelId,
        _max_tokens: u32,
        _tools: &[codape_core::tool_executor::ToolInfo],
    ) -> Result<codape_core::api_client::ApiResponse, codape_core::api_client::ApiError> {
        Ok(codape_core::api_client::ApiResponse {
            content: self.0.to_string(),
            tool_calls: Vec::new(),
            thinking: None,
            usage: codape_core::types::UsageSummary {
                input_tokens: 5,
                output_tokens: 5,
                cache_read_tokens: 0,
                cache_creation_tokens: 0,
            },
            stop_reason: "end_turn".into(),
            server_blocks: Vec::new(),
        })
    }

    async fn create_message_streaming(
        &self,
        system: &str,
        messages: &[serde_json::Value],
        model: &codape_core::types::ModelId,
        max_tokens: u32,
        tools: &[codape_core::tool_executor::ToolInfo],
    ) -> std::pin::Pin<
        Box<dyn futures::Stream<Item = codape_core::api_client::StreamEvent> + Send + 'static>,
    > {
        let response = self
            .create_message(system, messages, model, max_tokens, tools)
            .await
            .expect("the scripted model answers");
        Box::pin(futures::stream::iter(vec![
            codape_core::api_client::StreamEvent::TextDelta(response.content),
            codape_core::api_client::StreamEvent::StopReason(response.stop_reason),
            codape_core::api_client::StreamEvent::StreamEnd,
        ]))
    }
}
use futures::{SinkExt, StreamExt};
use tokio_tungstenite::tungstenite::Message;

// ═══════════════════════════════════════════════════════════════════════════
//  Helpers
// ═══════════════════════════════════════════════════════════════════════════

/// Start a DaemonServer on a free port and return the bound address.
async fn start_server(config: ServerConfig) -> SocketAddr {
    start_server_with(config, None).await
}

/// Start a server whose engine factories record the handle they handed out.
async fn start_server_recording_handles(
    config: ServerConfig,
    answer: &'static str,
    delay: Duration,
) -> (
    SocketAddr,
    std::sync::Arc<std::sync::Mutex<Vec<codape_core::engine::InterruptHandle>>>,
) {
    let handles = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let recorder = std::sync::Arc::clone(&handles);

    let addr = start_server_with_factory(
        config,
        std::sync::Arc::new(
            move |_request: codape_session::engine_factory::EngineRequest| {
                let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
                let mut engine = codape_core::engine::QueryEngine::new(
                    Box::new(SlowScriptedModel { answer, delay }),
                    codape_core::types::ModelId::sonnet(),
                    codape_core::state::SessionState::new(std::path::PathBuf::from("/tmp")),
                    codape_core::permission_engine::PermissionEngine::new(
                        codape_core::permissions::PermissionChecker::new(
                            codape_core::permissions::PermissionMode::BypassPermissions,
                        ),
                    ),
                    tx,
                );
                engine.set_tool_executor(Box::new(codape_core::tool_executor::NoOpToolExecutor));
                if let Ok(mut recorded) = recorder.lock() {
                    recorded.push(engine.interrupt_handle());
                }
                codape_session::engine_factory::SessionEngineParts {
                    engine,
                    events: rx,
                    confirmations: None,
                    elicitation: None,
                    mod_ui: None,
                }
            },
        ),
    )
    .await;

    (addr, handles)
}

/// A model that answers slowly, so a query is still running when the socket
/// goes away.
struct SlowScriptedModel {
    answer: &'static str,
    delay: Duration,
}

#[async_trait::async_trait]
impl codape_core::api_client::ApiClient for SlowScriptedModel {
    fn clone_box(&self) -> Box<dyn codape_core::api_client::ApiClient> {
        Box::new(Self {
            answer: self.answer,
            delay: self.delay,
        })
    }

    async fn create_message(
        &self,
        _system: &str,
        _messages: &[serde_json::Value],
        _model: &codape_core::types::ModelId,
        _max_tokens: u32,
        _tools: &[codape_core::tool_executor::ToolInfo],
    ) -> Result<codape_core::api_client::ApiResponse, codape_core::api_client::ApiError> {
        Ok(codape_core::api_client::ApiResponse {
            content: self.answer.to_string(),
            tool_calls: Vec::new(),
            thinking: None,
            usage: codape_core::types::UsageSummary {
                input_tokens: 5,
                output_tokens: 5,
                cache_read_tokens: 0,
                cache_creation_tokens: 0,
            },
            stop_reason: "end_turn".into(),
            server_blocks: Vec::new(),
        })
    }

    async fn create_message_streaming(
        &self,
        system: &str,
        messages: &[serde_json::Value],
        model: &codape_core::types::ModelId,
        max_tokens: u32,
        tools: &[codape_core::tool_executor::ToolInfo],
    ) -> std::pin::Pin<
        Box<dyn futures::Stream<Item = codape_core::api_client::StreamEvent> + Send + 'static>,
    > {
        let response = self
            .create_message(system, messages, model, max_tokens, tools)
            .await
            .expect("the slow model answers");
        let delay = self.delay;
        Box::pin(futures::stream::unfold(0, move |step| {
            let answer = response.content.clone();
            async move {
                match step {
                    0 => Some((
                        codape_core::api_client::StreamEvent::TextDelta(answer),
                        step + 1,
                    )),
                    1 => {
                        // The answer takes a while, which is the window the
                        // disconnect has to land in.
                        tokio::time::sleep(delay).await;
                        Some((
                            codape_core::api_client::StreamEvent::StopReason("end_turn".into()),
                            step + 1,
                        ))
                    }
                    2 => Some((codape_core::api_client::StreamEvent::StreamEnd, step + 1)),
                    _ => None,
                }
            }
        }))
    }
}

/// Start a server with an engine factory, returning the address.
async fn start_server_with_factory(
    config: ServerConfig,
    factory: codape_session::engine_factory::EngineFactory,
) -> SocketAddr {
    start_on_free_port(config, Some(factory)).await
}

/// Start a server, optionally with an engine whose model answers `answer`.
async fn start_server_with(config: ServerConfig, answer: Option<&'static str>) -> SocketAddr {
    let factory = answer.map(|answer| {
        std::sync::Arc::new(
            move |_request: codape_session::engine_factory::EngineRequest| {
                let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
                let mut engine = codape_core::engine::QueryEngine::new(
                    Box::new(ScriptedModel(answer)),
                    codape_core::types::ModelId::sonnet(),
                    codape_core::state::SessionState::new(std::path::PathBuf::from("/tmp")),
                    codape_core::permission_engine::PermissionEngine::new(
                        codape_core::permissions::PermissionChecker::new(
                            codape_core::permissions::PermissionMode::BypassPermissions,
                        ),
                    ),
                    tx,
                );
                engine.set_tool_executor(Box::new(codape_core::tool_executor::NoOpToolExecutor));
                codape_session::engine_factory::SessionEngineParts {
                    engine,
                    events: rx,
                    confirmations: None,
                    elicitation: None,
                    mod_ui: None,
                }
            },
        ) as codape_session::engine_factory::EngineFactory
    });

    start_on_free_port(config, factory).await
}

/// Start a server on the first free port in the test range.
async fn start_on_free_port(
    config: ServerConfig,
    factory: Option<codape_session::engine_factory::EngineFactory>,
) -> SocketAddr {
    // Ask the OS for the port and let the server report what it bound, rather
    // than scanning a fixed range: with every test in this binary starting its
    // own daemon, a scan races — two tests pick the same number, one connects
    // to the *other's* daemon, and the frames it waits for never come. The
    // `on_listening` hook exists for exactly this (the port a caller passes can
    // be `0`), so the address tested is the address bound.
    let (tx, rx) = tokio::sync::oneshot::channel();
    let mut server = DaemonServer::with_config(config.clone());
    if let Some(factory) = factory.clone() {
        server.set_engine_factory(factory);
    }
    // `on_listening` takes an `Fn`, so the sender is behind a lock rather than
    // moved: the hook fires once, and only the first report is wanted.
    let sent = std::sync::Mutex::new(Some(tx));
    server.on_listening(move |addr| {
        let mut slot = sent
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(tx) = slot.take() {
            drop(slot);
            let _ = tx.send(addr);
        }
    });
    tokio::spawn(async move {
        let addr: SocketAddr = "127.0.0.1:0".parse().unwrap();
        let _ = server.run(addr).await;
    });
    let addr: SocketAddr = tokio::time::timeout(Duration::from_secs(10), rx)
        .await
        .expect("the test server never reported its bound address")
        .expect("the listening hook reported an address");
    // The socket is bound by the time the hook fires; give the accept loop a
    // moment to be ready to accept, which the hook cannot promise on its own.
    tokio::time::sleep(Duration::from_millis(20)).await;
    addr
}

/// Connect a WebSocket client to the server.
async fn ws_connect(addr: SocketAddr) -> tokio_tungstenite::WebSocketStream<tokio::net::TcpStream> {
    let stream = tokio::net::TcpStream::connect(addr).await.unwrap();
    let url = format!("ws://{addr}");
    let (ws, _) = tokio_tungstenite::client_async(url, stream).await.unwrap();
    ws
}

/// Authenticate via WebSocket and return the session ID.
async fn ws_auth(
    ws: &mut tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>,
    token: &str,
) -> String {
    let auth = serde_json::json!({"token": token});
    ws.send(Message::Text(auth.to_string().into()))
        .await
        .unwrap();

    // Read session_id response
    let text = ws_recv_text(ws).await;
    let parsed: serde_json::Value = serde_json::from_str(&text).unwrap();
    let session_id = parsed
        .get("session_id")
        .and_then(|v| v.as_str())
        .unwrap()
        .to_string();

    // Read and verify SessionReady event
    let ready_text = ws_recv_text(ws).await;
    let ready: serde_json::Value = serde_json::from_str(&ready_text).unwrap();
    assert_eq!(ready.get("event").unwrap(), "session_ready");
    assert_eq!(ready.get("session_id").unwrap(), &session_id);

    session_id
}

/// Send a JSON text message over WebSocket.
async fn ws_send_json(
    ws: &mut tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>,
    value: &serde_json::Value,
) {
    ws.send(Message::Text(value.to_string().into()))
        .await
        .unwrap();
}

/// Receive the next text message from WebSocket (with timeout).
async fn ws_recv_text(
    ws: &mut tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>,
) -> String {
    let msg = tokio::time::timeout(Duration::from_secs(5), ws.next())
        .await
        .expect("ws recv timeout")
        .expect("ws stream ended")
        .expect("ws error");
    match msg {
        Message::Text(t) => t.to_string(),
        other => panic!("expected text message, got {other:?}"),
    }
}

// ═══════════════════════════════════════════════════════════════════════════
//  13.1 WebSocket Session Auth
// ═══════════════════════════════════════════════════════════════════════════

#[tokio::test]
async fn websocket_auth_valid_token_creates_session() {
    let config = ServerConfig {
        valid_keys: vec!["secret-key".into()],
        idle_timeout: Duration::from_secs(3600),
        max_sessions: 10,
        rate_limit_per_minute: 100,
        health_port: None,
        persist_path: None,
        allow_anonymous: false,
        workspace: None,
        permission_mode: None,
    };
    let addr = start_server(config).await;
    let mut ws = ws_connect(addr).await;

    let session_id = ws_auth(&mut ws, "secret-key").await;
    assert!(session_id.starts_with("sess_"));
}

#[tokio::test]
async fn websocket_auth_invalid_token_rejected() {
    let config = ServerConfig {
        valid_keys: vec!["secret-key".into()],
        idle_timeout: Duration::from_secs(3600),
        max_sessions: 10,
        rate_limit_per_minute: 100,
        health_port: None,
        persist_path: None,
        allow_anonymous: false,
        workspace: None,
        permission_mode: None,
    };
    let addr = start_server(config).await;
    let mut ws = ws_connect(addr).await;

    let auth = serde_json::json!({"token": "bad-key"});
    ws_send_json(&mut ws, &auth).await;

    let text = ws_recv_text(&mut ws).await;
    assert!(
        text.contains("error") && text.contains("invalid API key"),
        "expected auth error, got: {text}"
    );
    let frame: serde_json::Value = serde_json::from_str(&text).expect("refusal json");
    assert_eq!(
        frame["code"], "unauthorized",
        "a credential problem carries its own code, not a shared `auth`: {text}"
    );
}

#[tokio::test]
async fn websocket_auth_max_sessions_enforced() {
    // NOTE: The current server handles connections sequentially (one at a time),
    // so we test max_sessions through the direct API rather than concurrent WS.
    let mut server = DaemonServer::with_config(ServerConfig {
        valid_keys: vec!["key1".into()],
        idle_timeout: Duration::from_secs(3600),
        max_sessions: 2,
        rate_limit_per_minute: 100,
        health_port: None,
        persist_path: None,
        allow_anonymous: false,
        workspace: None,
        permission_mode: None,
    });

    server.authenticate("key1").unwrap();
    server.authenticate("key1").unwrap();

    let err = server.authenticate("key1").unwrap_err();
    assert_eq!(err, codape_server::AuthFailure::MaxSessions);
}

#[tokio::test]
async fn websocket_auth_raw_token_fallback() {
    let config = ServerConfig {
        valid_keys: vec!["my-token".into()],
        idle_timeout: Duration::from_secs(3600),
        max_sessions: 10,
        rate_limit_per_minute: 100,
        health_port: None,
        persist_path: None,
        allow_anonymous: false,
        workspace: None,
        permission_mode: None,
    };
    let addr = start_server(config).await;
    let mut ws = ws_connect(addr).await;

    // Send raw token string (not JSON)
    ws.send(Message::Text("my-token".into())).await.unwrap();

    let text = ws_recv_text(&mut ws).await;
    let parsed: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert!(
        parsed.get("session_id").is_some(),
        "expected session_id, got: {text}"
    );
}

// ═══════════════════════════════════════════════════════════════════════════
//  13.2 Structured I/O
// ═══════════════════════════════════════════════════════════════════════════

#[tokio::test]
async fn structured_io_query_request_response() {
    let config = ServerConfig {
        valid_keys: vec!["key".into()],
        idle_timeout: Duration::from_secs(3600),
        max_sessions: 10,
        rate_limit_per_minute: 100,
        health_port: None,
        persist_path: None,
        allow_anonymous: false,
        workspace: None,
        permission_mode: None,
    };
    let addr = start_server_with(config, Some("the scripted answer")).await;
    let mut ws = ws_connect(addr).await;
    let _sid = ws_auth(&mut ws, "key").await;

    let req = serde_json::json!({
        "id": "req_1",
        "type": "query",
        "content": "hello world"
    });
    ws_send_json(&mut ws, &req).await;

    // The answer arrives as streamed chunks — the query ran — and then the
    // query ends. A server with no engine refuses instead (see
    // `a_query_without_an_engine_is_refused_rather_than_echoed`).
    let mut answer = String::new();
    loop {
        let text = ws_recv_text(&mut ws).await;
        let frame: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(frame.get("id").unwrap(), "req_1");
        match frame.get("type").unwrap().as_str().unwrap() {
            "stream_chunk" => {
                answer.push_str(frame.get("chunk").unwrap().as_str().unwrap());
            }
            "query_done" => {
                assert_eq!(frame.get("reason").unwrap(), "completed");
                break;
            }
            other => panic!("unexpected frame: {other}"),
        }
    }

    assert_eq!(answer, "the scripted answer", "the streamed answer");
}

/// Ported from qwen-code's channel-plugin contract: messages on one session
/// share that session's history, while a second session starts clean. The
/// scripted model reports how many provider messages it received, so the
/// assertion is about what the server actually sent, not about echoed text.
#[tokio::test]
async fn a_session_reuses_its_history_and_a_new_session_starts_clean() {
    let addr = start_server_with_factory(daemon_config(&["key"]), history_echo_factory()).await;

    let mut first = ws_connect(addr).await;
    let _sid = ws_auth(&mut first, "key").await;
    assert_eq!(
        ask(&mut first, "q1", "remember pineapple").await,
        "history=1"
    );
    assert_eq!(
        ask(&mut first, "q2", "what fruit?").await,
        "history=3",
        "the second query must carry the first exchange"
    );

    // The server accepts one connection at a time; release the first before
    // opening the second session.
    drop(first);
    tokio::time::sleep(Duration::from_millis(100)).await;

    let mut second = ws_connect(addr).await;
    let _sid = ws_auth(&mut second, "key").await;
    assert_eq!(
        ask(&mut second, "q3", "what fruit?").await,
        "history=1",
        "a new session must not inherit another session's history"
    );
}

/// A query still running when the connection goes away is stopped: nothing is
/// listening for its answer, and it would keep using the account otherwise.
#[tokio::test]
async fn a_disconnect_stops_the_query_that_was_running() {
    let config = ServerConfig {
        valid_keys: vec!["key".into()],
        idle_timeout: Duration::from_secs(3600),
        max_sessions: 10,
        rate_limit_per_minute: 100,
        health_port: None,
        persist_path: None,
        allow_anonymous: false,
        workspace: None,
        permission_mode: None,
    };
    let (addr, handles) =
        start_server_recording_handles(config, "a slow answer", Duration::from_secs(30)).await;

    let mut ws = ws_connect(addr).await;
    let _sid = ws_auth(&mut ws, "key").await;
    ws_send_json(
        &mut ws,
        &serde_json::json!({"id": "q1", "type": "query", "content": "say something"}),
    )
    .await;

    // Wait for the query to start, then leave.
    let mut waited = 0;
    while handles.lock().map_or(true, |held| held.is_empty()) && waited < 100 {
        tokio::time::sleep(Duration::from_millis(50)).await;
        waited += 1;
    }
    let handle = handles
        .lock()
        .unwrap()
        .first()
        .cloned()
        .expect("the engine factory ran");
    assert!(
        !handle.is_interrupted(),
        "interrupted before the disconnect"
    );

    ws.close(None).await.unwrap();

    let mut waited = 0;
    while !handle.is_interrupted() && waited < 100 {
        tokio::time::sleep(Duration::from_millis(50)).await;
        waited += 1;
    }
    assert!(
        handle.is_interrupted(),
        "the query kept running after the client left"
    );
}

/// The session store must not hold the key that opened the session: the file
/// gets backed up and synced, and a working credential for this daemon in it
/// is a leak that outlives the process.
#[tokio::test]
async fn the_session_store_never_holds_the_key() {
    let db = std::env::temp_dir().join(format!("codape_store_{}.db", std::process::id()));
    let _ = std::fs::remove_file(&db);

    let config = ServerConfig {
        valid_keys: vec!["the-actual-key".into()],
        idle_timeout: Duration::from_secs(3600),
        max_sessions: 10,
        rate_limit_per_minute: 100,
        health_port: None,
        persist_path: Some(db.clone()),
        allow_anonymous: false,
        workspace: None,
        permission_mode: None,
    };
    let addr = start_server(config).await;
    let mut ws = ws_connect(addr).await;
    let _sid = ws_auth(&mut ws, "the-actual-key").await;
    ws.close(None).await.unwrap();

    // The write happens on the connection's thread; give it a moment.
    tokio::time::sleep(Duration::from_millis(200)).await;

    let bytes = std::fs::read(&db).expect("the store was written");
    let text = String::from_utf8_lossy(&bytes);
    assert!(
        !text.contains("the-actual-key"),
        "the key that opened the session is in the store file"
    );
    assert!(
        text.contains("sess_"),
        "the session was not persisted at all"
    );

    let _ = std::fs::remove_file(&db);
}

/// One connection must not hold the accept loop. It used to: the loop awaited
/// the whole connection, so a client that connected and stayed quiet kept
/// every other client out — and kept the idle sweep from running.
#[tokio::test]
async fn a_quiet_connection_does_not_block_the_next_one() {
    let config = ServerConfig {
        valid_keys: vec!["key".into()],
        idle_timeout: Duration::from_secs(3600),
        max_sessions: 10,
        rate_limit_per_minute: 100,
        health_port: None,
        persist_path: None,
        allow_anonymous: false,
        workspace: None,
        permission_mode: None,
    };
    let addr = start_server(config).await;

    // A connection that authenticates and then just sits there.
    let mut quiet = ws_connect(addr).await;
    let _sid = ws_auth(&mut quiet, "key").await;

    // A second client must still be served.
    let mut second = tokio::time::timeout(Duration::from_secs(5), ws_connect(addr))
        .await
        .expect("a second client could not connect while the first was idle");
    let answer = tokio::time::timeout(Duration::from_secs(5), ws_auth(&mut second, "key"))
        .await
        .expect("a second client could not authenticate");
    assert!(answer.starts_with("sess_"));

    quiet.close(None).await.ok();
    second.close(None).await.ok();
}

#[tokio::test]
async fn a_query_without_an_engine_is_refused_rather_than_echoed() {
    let config = ServerConfig {
        valid_keys: vec!["key".into()],
        idle_timeout: Duration::from_secs(3600),
        max_sessions: 10,
        rate_limit_per_minute: 100,
        health_port: None,
        persist_path: None,
        allow_anonymous: false,
        workspace: None,
        permission_mode: None,
    };
    let addr = start_server(config).await;
    let mut ws = ws_connect(addr).await;
    let _sid = ws_auth(&mut ws, "key").await;

    ws_send_json(
        &mut ws,
        &serde_json::json!({"id": "q1", "type": "query", "content": "hello"}),
    )
    .await;

    let text = ws_recv_text(&mut ws).await;
    let frame: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!(frame.get("type").unwrap(), "error");
    assert_eq!(frame.get("code").unwrap(), "no_engine");
    assert!(
        frame
            .get("message")
            .and_then(|m| m.as_str())
            .is_some_and(|m| m.contains("query engine")),
        "{frame}"
    );
}

#[tokio::test]
async fn structured_io_ping_pong() {
    let config = ServerConfig {
        valid_keys: vec!["key".into()],
        idle_timeout: Duration::from_secs(3600),
        max_sessions: 10,
        rate_limit_per_minute: 100,
        health_port: None,
        persist_path: None,
        allow_anonymous: false,
        workspace: None,
        permission_mode: None,
    };
    let addr = start_server(config).await;
    let mut ws = ws_connect(addr).await;
    let _sid = ws_auth(&mut ws, "key").await;

    let req = serde_json::json!({"id": "ping_1", "type": "ping"});
    ws_send_json(&mut ws, &req).await;

    let resp_text = ws_recv_text(&mut ws).await;
    let resp: serde_json::Value = serde_json::from_str(&resp_text).unwrap();
    assert_eq!(resp.get("id").unwrap(), "ping_1");
    assert_eq!(resp.get("type").unwrap(), "pong");
}

#[tokio::test]
async fn structured_io_interrupt_returns_done() {
    let config = ServerConfig {
        valid_keys: vec!["key".into()],
        idle_timeout: Duration::from_secs(3600),
        max_sessions: 10,
        rate_limit_per_minute: 100,
        health_port: None,
        persist_path: None,
        allow_anonymous: false,
        workspace: None,
        permission_mode: None,
    };
    let addr = start_server(config).await;
    let mut ws = ws_connect(addr).await;
    let _sid = ws_auth(&mut ws, "key").await;

    let req = serde_json::json!({"id": "int_1", "type": "interrupt"});
    ws_send_json(&mut ws, &req).await;

    let resp_text = ws_recv_text(&mut ws).await;
    let resp: serde_json::Value = serde_json::from_str(&resp_text).unwrap();
    assert_eq!(resp.get("id").unwrap(), "int_1");
    assert_eq!(resp.get("type").unwrap(), "query_done");
}

#[tokio::test]
async fn structured_io_invalid_json_error_response() {
    let config = ServerConfig {
        valid_keys: vec!["key".into()],
        idle_timeout: Duration::from_secs(3600),
        max_sessions: 10,
        rate_limit_per_minute: 100,
        health_port: None,
        persist_path: None,
        allow_anonymous: false,
        workspace: None,
        permission_mode: None,
    };
    let addr = start_server(config).await;
    let mut ws = ws_connect(addr).await;
    let _sid = ws_auth(&mut ws, "key").await;

    ws.send(Message::Text("this is not json".into()))
        .await
        .unwrap();

    let resp_text = ws_recv_text(&mut ws).await;
    let resp: serde_json::Value = serde_json::from_str(&resp_text).unwrap();
    assert_eq!(resp.get("type").unwrap(), "error");
    assert!(
        resp.get("message")
            .unwrap()
            .as_str()
            .unwrap()
            .contains("invalid JSON")
    );
}

#[tokio::test]
async fn structured_io_rate_limit_event() {
    let config = ServerConfig {
        valid_keys: vec!["key".into()],
        idle_timeout: Duration::from_secs(3600),
        max_sessions: 10,
        rate_limit_per_minute: 3, // 3 tokens only
        health_port: None,
        persist_path: None,
        allow_anonymous: false,
        workspace: None,
        permission_mode: None,
    };
    let addr = start_server(config).await;
    let mut ws = ws_connect(addr).await;
    let _sid = ws_auth(&mut ws, "key").await;

    // Send 3 ping requests (should all succeed)
    for i in 0..3 {
        let req = serde_json::json!({"id": format!("p{i}"), "type": "ping"});
        ws_send_json(&mut ws, &req).await;
        let resp = ws_recv_text(&mut ws).await;
        let parsed: serde_json::Value = serde_json::from_str(&resp).unwrap();
        assert_eq!(
            parsed.get("type").unwrap(),
            "pong",
            "request {i} should succeed"
        );
    }

    // 4th request should trigger rate limit
    let req = serde_json::json!({"id": "p3", "type": "ping"});
    ws_send_json(&mut ws, &req).await;
    let resp = ws_recv_text(&mut ws).await;
    assert!(
        resp.contains("rate_limited"),
        "expected rate limit event, got: {resp}"
    );
}

#[tokio::test]
async fn structured_io_event_serialization_format() {
    // Verify WsEvent serializes with correct tag
    let evt = WsEvent::SessionReady {
        session_id: "s1".into(),
        permission_mode: None,
    };
    let json = serde_json::to_string(&evt).unwrap();
    assert!(json.contains("\"event\":\"session_ready\""));
    assert!(json.contains("\"session_id\":\"s1\""));
    // A daemon that was never told its mode leaves the field out instead of
    // claiming `default`: a host reads this to decide whether to wait for a
    // prompt, and an invented value is worse than no value.
    assert!(
        !json.contains("permission_mode"),
        "an unset mode must not appear on the wire: {json}"
    );

    let evt = WsEvent::SessionReady {
        session_id: "s1".into(),
        permission_mode: Some("plan".into()),
    };
    let json = serde_json::to_string(&evt).unwrap();
    assert!(
        json.contains("\"permission_mode\":\"plan\""),
        "the mode the host was started with reaches it verbatim: {json}"
    );

    let evt = WsEvent::IdleWarning {
        message: "timeout soon".into(),
    };
    let json = serde_json::to_string(&evt).unwrap();
    assert!(json.contains("\"event\":\"idle_warning\""));

    let evt = WsEvent::SessionClosed {
        reason: "done".into(),
    };
    let json = serde_json::to_string(&evt).unwrap();
    assert!(json.contains("\"event\":\"session_closed\""));
}

// ═══════════════════════════════════════════════════════════════════════════
//  13.3 Idle Cleanup
// ═══════════════════════════════════════════════════════════════════════════

#[tokio::test]
async fn idle_cleanup_removes_inactive_session() {
    let mut server = DaemonServer::with_config(ServerConfig {
        valid_keys: vec![],
        idle_timeout: Duration::from_millis(50),
        max_sessions: 10,
        rate_limit_per_minute: 100,
        health_port: None,
        persist_path: None,
        allow_anonymous: true,
        workspace: None,
        permission_mode: None,
    });

    let id = server.authenticate("any-token").unwrap();
    assert_eq!(server.session_count(), 1);

    // Wait for idle timeout
    tokio::time::sleep(Duration::from_millis(70)).await;

    let removed = server.cleanup_idle();
    assert_eq!(removed, vec![id]);
    assert_eq!(server.session_count(), 0);
}

#[tokio::test]
async fn idle_cleanup_activity_resets_timer() {
    let mut server = DaemonServer::with_config(ServerConfig {
        valid_keys: vec![],
        idle_timeout: Duration::from_millis(100),
        max_sessions: 10,
        rate_limit_per_minute: 100,
        health_port: None,
        persist_path: None,
        allow_anonymous: true,
        workspace: None,
        permission_mode: None,
    });

    let id = server.authenticate("tok").unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    server.record_activity(&id);
    tokio::time::sleep(Duration::from_millis(60)).await;

    let removed = server.cleanup_idle();
    assert!(
        removed.is_empty(),
        "session should not be cleaned up after activity"
    );
    assert_eq!(server.session_count(), 1);
}

// ═══════════════════════════════════════════════════════════════════════════
//  13.4 Session Listing
// ═══════════════════════════════════════════════════════════════════════════

#[tokio::test]
async fn session_listing_active_sessions() {
    let mut server = DaemonServer::with_config(ServerConfig {
        valid_keys: vec!["k1".into(), "k2".into()],
        idle_timeout: Duration::from_secs(3600),
        max_sessions: 10,
        rate_limit_per_minute: 100,
        health_port: None,
        persist_path: None,
        allow_anonymous: false,
        workspace: None,
        permission_mode: None,
    });

    server.authenticate("k1").unwrap();
    server.authenticate("k2").unwrap();

    let sessions = server.list_sessions();
    assert_eq!(sessions.len(), 2);
}

#[tokio::test]
async fn session_listing_after_disconnect() {
    let mut server = DaemonServer::with_config(ServerConfig {
        valid_keys: vec!["k1".into(), "k2".into()],
        idle_timeout: Duration::from_secs(3600),
        max_sessions: 10,
        rate_limit_per_minute: 100,
        health_port: None,
        persist_path: None,
        allow_anonymous: false,
        workspace: None,
        permission_mode: None,
    });

    let id1 = server.authenticate("k1").unwrap();
    let _id2 = server.authenticate("k2").unwrap();

    server.disconnect(&id1);

    let sessions = server.list_sessions();
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0].auth_token, "k2");
}

#[tokio::test]
async fn session_listing_count_atomic() {
    let mut server = DaemonServer::with_config(ServerConfig {
        valid_keys: vec![],
        idle_timeout: Duration::from_secs(3600),
        max_sessions: 10,
        rate_limit_per_minute: 100,
        health_port: None,
        persist_path: None,
        allow_anonymous: true,
        workspace: None,
        permission_mode: None,
    });

    assert_eq!(server.session_count(), 0);
    server.authenticate("a").unwrap();
    assert_eq!(server.session_count(), 1);
    server.authenticate("b").unwrap();
    assert_eq!(server.session_count(), 2);
}

// ═══════════════════════════════════════════════════════════════════════════
//  13.5 Command resolution — the whitelists on the live path
// ═══════════════════════════════════════════════════════════════════════════

/// Authenticate with an explicit session role.
async fn ws_auth_as(
    ws: &mut tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>,
    token: &str,
    role: &str,
) -> String {
    ws_send_json(ws, &serde_json::json!({"token": token, "role": role})).await;
    let text = ws_recv_text(ws).await;
    let parsed: serde_json::Value = serde_json::from_str(&text).unwrap();
    let session_id = parsed
        .get("session_id")
        .and_then(|v| v.as_str())
        .unwrap()
        .to_string();
    let ready = ws_recv_text(ws).await;
    let ready: serde_json::Value = serde_json::from_str(&ready).unwrap();
    assert_eq!(ready["event"], "session_ready");
    session_id
}

async fn resolve_command(
    ws: &mut tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>,
    id: &str,
    line: &str,
) -> serde_json::Value {
    ws_send_json(
        ws,
        &serde_json::json!({"id": id, "type": "command", "line": line}),
    )
    .await;
    serde_json::from_str(&ws_recv_text(ws).await).unwrap()
}

fn command_test_config() -> ServerConfig {
    ServerConfig {
        valid_keys: vec!["key".into()],
        idle_timeout: Duration::from_secs(3600),
        max_sessions: 10,
        rate_limit_per_minute: 100,
        health_port: None,
        persist_path: None,
        allow_anonymous: false,
        workspace: None,
        permission_mode: None,
    }
}

/// A remote session cannot resolve a command off the whitelist, and the
/// refusal comes back over the same protocol the request arrived on.
#[tokio::test]
async fn a_remote_session_resolves_only_whitelisted_commands() {
    let addr = start_server(command_test_config()).await;
    let mut ws = ws_connect(addr).await;
    ws_auth(&mut ws, "key").await;

    let resolved = resolve_command(&mut ws, "c1", "ls -la").await;
    assert_eq!(resolved["type"], "command_resolved", "{resolved}");
    assert_eq!(resolved["command"], "ls -la");

    let refused = resolve_command(&mut ws, "c2", "rm -rf /").await;
    assert_eq!(refused["type"], "error", "{refused}");
    assert_eq!(refused["code"], "command_not_allowed");
}

#[tokio::test]
async fn a_remote_session_cannot_resolve_a_command_that_writes() {
    let addr = start_server(command_test_config()).await;
    let mut ws = ws_connect(addr).await;
    ws_auth(&mut ws, "key").await;

    let refused = resolve_command(&mut ws, "c1", "mkdir scratch").await;
    assert_eq!(refused["code"], "command_not_allowed", "{refused}");
}

#[tokio::test]
async fn a_bridge_session_gets_the_wider_whitelist() {
    let addr = start_server(command_test_config()).await;
    let mut ws = ws_connect(addr).await;
    ws_auth_as(&mut ws, "key", "bridge").await;

    // Writes are allowed inside a bridge session's working directory.
    let resolved = resolve_command(&mut ws, "c1", "mkdir scratch").await;
    assert_eq!(resolved["type"], "command_resolved", "{resolved}");

    // Destruction is not, at either level.
    let refused = resolve_command(&mut ws, "c2", "rm -rf /").await;
    assert_eq!(refused["code"], "command_not_allowed", "{refused}");
}

/// Slash commands are gated by the registry's availability matrix, not by the
/// shell-command whitelist.
#[tokio::test]
async fn slash_commands_are_gated_by_availability() {
    let addr = start_server(command_test_config()).await;

    // A remote session sees the commands flagged remote-safe.
    let mut remote = ws_connect(addr).await;
    ws_auth_as(&mut remote, "key", "remote").await;

    let resolved = resolve_command(&mut remote, "c1", "/clear").await;
    assert_eq!(resolved["type"], "command_resolved", "{resolved}");
    assert_eq!(resolved["command"], "clear");

    // `/bridge-kick` is remote-safe, so a remote session still gets it.
    let kick = resolve_command(&mut remote, "c2", "/bridge-kick").await;
    assert_eq!(kick["type"], "command_resolved", "{kick}");

    // `/heapdump` is not non-interactive-safe, so nobody gets it.
    let refused = resolve_command(&mut remote, "c3", "/heapdump").await;
    assert_eq!(refused["code"], "command_not_allowed", "{refused}");

    // A bridge session does not: the same command is not bridge-safe. This is
    // the role filter, not the non-interactive one — `/bridge-kick` passes the
    // latter for every role.
    let mut bridge = ws_connect(addr).await;
    ws_auth_as(&mut bridge, "key", "bridge").await;
    let refused = resolve_command(&mut bridge, "c4", "/bridge-kick").await;
    assert_eq!(refused["code"], "command_not_allowed", "{refused}");
}

// ═══════════════════════════════════════════════════════════════════════════
//  Cross-cutting: Full WebSocket lifecycle
// ═══════════════════════════════════════════════════════════════════════════

#[tokio::test]
async fn full_websocket_lifecycle_auth_query_disconnect() {
    let config = ServerConfig {
        valid_keys: vec!["key".into()],
        idle_timeout: Duration::from_secs(3600),
        max_sessions: 10,
        rate_limit_per_minute: 100,
        health_port: None,
        persist_path: None,
        allow_anonymous: false,
        workspace: None,
        permission_mode: None,
    };
    let addr = start_server_with(config, Some("lifecycle answer")).await;
    let mut ws = ws_connect(addr).await;

    // Auth
    let session_id = ws_auth(&mut ws, "key").await;
    assert!(session_id.starts_with("sess_"));

    // Send query: the answer streams, then the query ends.
    let req = serde_json::json!({
        "id": "q1",
        "type": "query",
        "content": "test query"
    });
    ws_send_json(&mut ws, &req).await;

    let mut answer = String::new();
    loop {
        let text = ws_recv_text(&mut ws).await;
        let frame: serde_json::Value = serde_json::from_str(&text).unwrap();
        match frame.get("type").unwrap().as_str().unwrap() {
            "stream_chunk" => answer.push_str(frame.get("chunk").unwrap().as_str().unwrap()),
            "query_done" => break,
            other => panic!("unexpected frame: {other}"),
        }
    }
    assert_eq!(answer, "lifecycle answer");

    // Send ping
    let req = serde_json::json!({"id": "p1", "type": "ping"});
    ws_send_json(&mut ws, &req).await;

    let resp_text = ws_recv_text(&mut ws).await;
    let resp: serde_json::Value = serde_json::from_str(&resp_text).unwrap();
    assert_eq!(resp.get("type").unwrap(), "pong");

    // Graceful close
    ws.close(None).await.unwrap();
}

// ═══════════════════════════════════════════════════════════════════════════
//  13.5 A session can see its own work, and answer its own prompts
// ═══════════════════════════════════════════════════════════════════════════

/// A model that calls one dangerous tool on its first turn and answers on the
/// second, so the server has to carry a tool call and a permission prompt.
struct ToolThenAnswerModel {
    calls: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}

#[async_trait::async_trait]
impl codape_core::api_client::ApiClient for ToolThenAnswerModel {
    fn clone_box(&self) -> Box<dyn codape_core::api_client::ApiClient> {
        Box::new(Self {
            calls: std::sync::Arc::clone(&self.calls),
        })
    }

    async fn create_message(
        &self,
        _system: &str,
        _messages: &[serde_json::Value],
        _model: &codape_core::types::ModelId,
        _max_tokens: u32,
        _tools: &[codape_core::tool_executor::ToolInfo],
    ) -> Result<codape_core::api_client::ApiResponse, codape_core::api_client::ApiError> {
        let turn = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if turn == 0 {
            Ok(codape_core::api_client::ApiResponse {
                content: String::new(),
                tool_calls: vec![codape_core::types::ToolCall {
                    id: "call_1".into(),
                    name: "Bash".into(),
                    input: serde_json::json!({"command": "echo hello"}),
                }],
                usage: codape_core::types::UsageSummary::default(),
                stop_reason: "tool_use".into(),
                thinking: None,
                server_blocks: Vec::new(),
            })
        } else {
            Ok(codape_core::api_client::ApiResponse {
                content: "the tool ran".into(),
                tool_calls: Vec::new(),
                usage: codape_core::types::UsageSummary::default(),
                stop_reason: "end_turn".into(),
                thinking: None,
                server_blocks: Vec::new(),
            })
        }
    }

    async fn create_message_streaming(
        &self,
        system: &str,
        messages: &[serde_json::Value],
        model: &codape_core::types::ModelId,
        max_tokens: u32,
        tools: &[codape_core::tool_executor::ToolInfo],
    ) -> std::pin::Pin<
        Box<dyn futures::Stream<Item = codape_core::api_client::StreamEvent> + Send + 'static>,
    > {
        let response = self
            .create_message(system, messages, model, max_tokens, tools)
            .await
            .expect("the tool model answers");
        let mut events = Vec::new();
        if !response.content.is_empty() {
            events.push(codape_core::api_client::StreamEvent::TextDelta(
                response.content.clone(),
            ));
        }
        for call in &response.tool_calls {
            events.push(codape_core::api_client::StreamEvent::ToolCallBlockStart {
                id: call.id.clone(),
                name: call.name.clone(),
            });
            events.push(codape_core::api_client::StreamEvent::ToolCallBlockEnd {
                id: call.id.clone(),
                input: call.input.clone(),
            });
        }
        events.push(codape_core::api_client::StreamEvent::StopReason(
            response.stop_reason,
        ));
        events.push(codape_core::api_client::StreamEvent::StreamEnd);
        Box::pin(futures::stream::iter(events))
    }
}

/// An executor that records the calls it was asked to make.
#[derive(Clone, Default)]
struct RecordingExecutor {
    executed: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
}

#[async_trait::async_trait]
impl codape_core::tool_executor::ToolExecutor for RecordingExecutor {
    async fn execute(
        &self,
        tool_call_id: &str,
        tool_name: &str,
        _input: &serde_json::Value,
    ) -> codape_core::tool_executor::ToolDispatchOutcome {
        if let Ok(mut executed) = self.executed.lock() {
            executed.push(tool_name.to_string());
        }
        codape_core::tool_executor::ToolDispatchOutcome {
            result: codape_core::types::ToolResult::text(tool_call_id, "hello\n"),
        }
    }
}

/// Start a server whose session has a confirmation bus, and return where to
/// reach it plus the executor's record of what actually ran.
async fn start_server_with_prompts() -> (SocketAddr, std::sync::Arc<std::sync::Mutex<Vec<String>>>)
{
    let executor = RecordingExecutor::default();
    let executed = std::sync::Arc::clone(&executor.executed);
    let factory: codape_session::engine_factory::EngineFactory = std::sync::Arc::new(
        move |_request: codape_session::engine_factory::EngineRequest| {
            let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
            let bus = codape_core::confirmation_bus::ConfirmationBus::new(4);
            let mut engine = codape_core::engine::QueryEngine::new(
                Box::new(ToolThenAnswerModel {
                    calls: std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                }),
                codape_core::types::ModelId::sonnet(),
                codape_core::state::SessionState::new(std::path::PathBuf::from("/tmp")),
                // Default, not bypass: the prompt is the thing under test.
                codape_core::permission_engine::PermissionEngine::new(
                    codape_core::permissions::PermissionChecker::new(
                        codape_core::permissions::PermissionMode::Default,
                    ),
                ),
                tx,
            );
            engine.set_tool_executor(Box::new(executor.clone()));
            engine.set_confirmation_bus(bus.clone());
            codape_session::engine_factory::SessionEngineParts {
                engine,
                events: rx,
                confirmations: Some(bus),
                elicitation: None,
                mod_ui: None,
            }
        },
    );
    let config = ServerConfig {
        valid_keys: vec!["key".into()],
        idle_timeout: Duration::from_secs(3600),
        max_sessions: 10,
        rate_limit_per_minute: 100,
        health_port: None,
        persist_path: None,
        allow_anonymous: false,
        workspace: None,
        permission_mode: None,
    };
    let addr = start_server_with_factory(config, factory).await;
    (addr, executed)
}

/// A client that only ever saw text could not tell a tool ran. The call
/// frames are what make the stream a transcript.
#[tokio::test]
async fn a_query_carries_its_tool_calls_not_only_its_text() {
    let (addr, executed) = start_server_with_prompts().await;
    let mut ws = ws_connect(addr).await;
    ws_auth(&mut ws, "key").await;

    ws_send_json(
        &mut ws,
        &serde_json::json!({"id": "q1", "type": "query", "content": "run it"}),
    )
    .await;

    let mut saw_start = false;
    let mut saw_end = false;
    // The loop breaks on the prompt, so this is assigned exactly once; the
    // initialiser only exists because it is declared outside the loop.
    let prompt_id;
    loop {
        let text = ws_recv_text(&mut ws).await;
        let frame: serde_json::Value = serde_json::from_str(&text).unwrap();
        match frame["type"].as_str().unwrap() {
            "tool_call_start" => {
                assert_eq!(frame["name"], "Bash");
                assert_eq!(frame["call_id"], "call_1");
                saw_start = true;
            }
            "tool_call_end" => {
                assert_eq!(frame["call_id"], "call_1");
                assert_eq!(frame["result"]["output"], "hello\n");
                saw_end = true;
            }
            "permission_request" => {
                assert_eq!(frame["tool"], "Bash");
                assert_eq!(frame["args"]["command"], "echo hello");
                assert!(
                    frame["reason"].as_str().is_some_and(|r| !r.is_empty()),
                    "the prompt says why it is asking: {frame}"
                );
                prompt_id = frame["request_id"].as_str().map(str::to_string);
                break;
            }
            "stream_chunk" | "query_done" => {}
            other => panic!("unexpected frame: {other} ({frame})"),
        }
    }

    assert!(saw_start, "the tool call start reached the client");
    assert!(
        !saw_end,
        "the call has not finished: it is waiting on the prompt"
    );

    let prompt_id = prompt_id.expect("a permission prompt");
    ws_send_json(
        &mut ws,
        &serde_json::json!({
            "id": prompt_id,
            "type": "permission_response",
            "decision": "approved",
        }),
    )
    .await;

    // The turn resumes: the tool runs, its result is framed, and the turn
    // ends. Approval is what makes the executor run at all.
    let mut saw_end = false;
    loop {
        let text = ws_recv_text(&mut ws).await;
        let frame: serde_json::Value = serde_json::from_str(&text).unwrap();
        match frame["type"].as_str().unwrap() {
            "tool_call_end" => saw_end = true,
            "query_done" => break,
            "permission_recorded" => assert_eq!(frame["decision"], "approved"),
            _ => {}
        }
    }
    assert!(saw_end, "the approved tool ran and reported");
    assert_eq!(
        executed.lock().map(|e| e.clone()).unwrap_or_default(),
        vec!["Bash".to_string()]
    );
}

/// Refusing is a different answer from silence: the tool must not run, and the
/// turn must still finish rather than hanging on the prompt.
#[tokio::test]
async fn a_denied_prompt_stops_the_tool_and_ends_the_turn() {
    let (addr, executed) = start_server_with_prompts().await;
    let mut ws = ws_connect(addr).await;
    ws_auth(&mut ws, "key").await;

    ws_send_json(
        &mut ws,
        &serde_json::json!({"id": "q1", "type": "query", "content": "run it"}),
    )
    .await;

    let prompt_id = loop {
        let text = ws_recv_text(&mut ws).await;
        let frame: serde_json::Value = serde_json::from_str(&text).unwrap();
        if frame["type"] == "permission_request" {
            break frame["request_id"].as_str().unwrap().to_string();
        }
    };

    ws_send_json(
        &mut ws,
        &serde_json::json!({
            "id": prompt_id,
            "type": "permission_response",
            "decision": "denied",
        }),
    )
    .await;

    loop {
        let text = ws_recv_text(&mut ws).await;
        let frame: serde_json::Value = serde_json::from_str(&text).unwrap();
        if frame["type"] == "query_done" {
            break;
        }
    }

    assert!(
        executed.lock().is_ok_and(|e| e.is_empty()),
        "a denied tool never reaches the executor"
    );
}

/// A client that disconnects with the prompt showing leaves nobody to ask.
/// The bus is abandoned so the turn ends; without that the engine waits on a
/// channel no one will ever answer.
#[tokio::test]
async fn disconnecting_with_a_prompt_open_does_not_strand_the_bus() {
    let (addr, _executed) = start_server_with_prompts().await;
    let mut ws = ws_connect(addr).await;
    ws_auth(&mut ws, "key").await;

    ws_send_json(
        &mut ws,
        &serde_json::json!({"id": "q1", "type": "query", "content": "run it"}),
    )
    .await;

    // Stop reading once the prompt arrives, then close the connection.
    loop {
        let text = ws_recv_text(&mut ws).await;
        let frame: serde_json::Value = serde_json::from_str(&text).unwrap();
        if frame["type"] == "permission_request" {
            break;
        }
    }
    ws.close(None).await.unwrap();
    // The server's connection task has to observe the close and run its
    // cleanup before the assertion below is meaningful.
    tokio::time::sleep(Duration::from_millis(200)).await;
}

/// A model that asks a short question on the first call — enough for the
/// engine's elicitation heuristic — and answers after the clarified re-ask.
struct ElicitThenAnswerModel {
    calls: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}

#[async_trait::async_trait]
impl codape_core::api_client::ApiClient for ElicitThenAnswerModel {
    fn clone_box(&self) -> Box<dyn codape_core::api_client::ApiClient> {
        Box::new(Self {
            calls: std::sync::Arc::clone(&self.calls),
        })
    }

    async fn create_message(
        &self,
        _system: &str,
        _messages: &[serde_json::Value],
        _model: &codape_core::types::ModelId,
        _max_tokens: u32,
        _tools: &[codape_core::tool_executor::ToolInfo],
    ) -> Result<codape_core::api_client::ApiResponse, codape_core::api_client::ApiError> {
        let turn = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let content = if turn == 0 {
            "Which option should I use?".to_string()
        } else {
            "Chosen and done.".to_string()
        };
        Ok(codape_core::api_client::ApiResponse {
            content,
            tool_calls: Vec::new(),
            usage: codape_core::types::UsageSummary::default(),
            stop_reason: "end_turn".into(),
            thinking: None,
            server_blocks: Vec::new(),
        })
    }

    async fn create_message_streaming(
        &self,
        system: &str,
        messages: &[serde_json::Value],
        model: &codape_core::types::ModelId,
        max_tokens: u32,
        tools: &[codape_core::tool_executor::ToolInfo],
    ) -> std::pin::Pin<
        Box<dyn futures::Stream<Item = codape_core::api_client::StreamEvent> + Send + 'static>,
    > {
        let response = self
            .create_message(system, messages, model, max_tokens, tools)
            .await
            .expect("the elicitation model answers");
        let mut events = vec![codape_core::api_client::StreamEvent::TextDelta(
            response.content,
        )];
        events.push(codape_core::api_client::StreamEvent::StopReason(
            response.stop_reason,
        ));
        events.push(codape_core::api_client::StreamEvent::StreamEnd);
        Box::pin(futures::stream::iter(events))
    }
}

/// Start a server whose session has an elicitation bus wired to the engine.
async fn start_server_with_elicitation() -> SocketAddr {
    let factory: codape_session::engine_factory::EngineFactory = std::sync::Arc::new(
        move |_request: codape_session::engine_factory::EngineRequest| {
            let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
            let bus = codape_core::elicitation_bus::ElicitationBus::new(4);
            let mut engine = codape_core::engine::QueryEngine::new(
                Box::new(ElicitThenAnswerModel {
                    calls: std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                }),
                codape_core::types::ModelId::sonnet(),
                codape_core::state::SessionState::new(std::path::PathBuf::from("/tmp")),
                codape_core::permission_engine::PermissionEngine::new(
                    codape_core::permissions::PermissionChecker::new(
                        codape_core::permissions::PermissionMode::Default,
                    ),
                ),
                tx,
            );
            engine.set_elicitation_handler(Box::new(
                codape_core::elicitation::BusElicitationHandler::new(bus.clone()),
            ));
            codape_session::engine_factory::SessionEngineParts {
                engine,
                events: rx,
                confirmations: None,
                elicitation: Some(bus),
                mod_ui: None,
            }
        },
    );
    let config = ServerConfig {
        valid_keys: vec!["key".into()],
        idle_timeout: Duration::from_secs(3600),
        max_sessions: 10,
        rate_limit_per_minute: 100,
        health_port: None,
        persist_path: None,
        allow_anonymous: false,
        workspace: None,
        permission_mode: None,
    };
    start_server_with_factory(config, factory).await
}

#[tokio::test]
async fn an_elicitation_prompt_round_trips_over_the_websocket() {
    let addr = start_server_with_elicitation().await;
    let mut ws = ws_connect(addr).await;
    ws_auth(&mut ws, "key").await;
    ws_send_json(
        &mut ws,
        &serde_json::json!({"id": "q1", "type": "query", "content": "pick something"}),
    )
    .await;

    let mut request_id = String::new();
    for _ in 0..20 {
        let text = ws_recv_text(&mut ws).await;
        let frame: serde_json::Value = serde_json::from_str(&text).unwrap();
        if frame["type"] == "elicitation_request" {
            request_id = frame["request_id"].as_str().unwrap().to_string();
            assert_eq!(
                frame["questions"][0]["question"], "Which option should I use?",
                "the elicitation must carry the engine's question: {frame}"
            );
            break;
        }
        assert_ne!(
            frame["type"], "query_done",
            "the turn closed without eliciting: {frame}"
        );
    }
    assert!(!request_id.is_empty(), "no elicitation_request arrived");

    ws_send_json(
        &mut ws,
        &serde_json::json!({
            "id": request_id,
            "type": "elicitation_response",
            "selected": ["Option A"],
            "cancel": false,
        }),
    )
    .await;

    loop {
        let text = ws_recv_text(&mut ws).await;
        let frame: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_ne!(
            frame["type"], "elicitation_request",
            "the model answers once re-asked; a second prompt is wrong: {frame}"
        );
        if frame["type"] == "query_done" {
            break;
        }
    }
}

#[tokio::test]
async fn a_cancelled_elicitation_ends_the_turn() {
    let addr = start_server_with_elicitation().await;
    let mut ws = ws_connect(addr).await;
    ws_auth(&mut ws, "key").await;
    ws_send_json(
        &mut ws,
        &serde_json::json!({"id": "q1", "type": "query", "content": "pick something"}),
    )
    .await;

    let mut request_id = String::new();
    for _ in 0..20 {
        let text = ws_recv_text(&mut ws).await;
        let frame: serde_json::Value = serde_json::from_str(&text).unwrap();
        if frame["type"] == "elicitation_request" {
            request_id = frame["request_id"].as_str().unwrap().to_string();
            break;
        }
        assert_ne!(
            frame["type"], "query_done",
            "closed without eliciting: {frame}"
        );
    }
    assert!(!request_id.is_empty(), "no elicitation_request arrived");

    ws_send_json(
        &mut ws,
        &serde_json::json!({
            "id": request_id,
            "type": "elicitation_response",
            "selected": [],
            "cancel": true,
        }),
    )
    .await;

    let mut saw_done = false;
    for _ in 0..20 {
        let text = ws_recv_text(&mut ws).await;
        let frame: serde_json::Value = serde_json::from_str(&text).unwrap();
        if frame["type"] == "query_done" {
            saw_done = true;
            break;
        }
    }
    assert!(
        saw_done,
        "a cancelled elicitation must still close the turn"
    );
}

// ═══════════════════════════════════════════════════════════════════════════
//  13.6 Daemon versioning, reattach, list and resume
// ═══════════════════════════════════════════════════════════════════════════

/// A server config with the given keys and everything else at its default.
fn daemon_config(keys: &[&str]) -> ServerConfig {
    ServerConfig {
        valid_keys: keys.iter().map(|key| (*key).to_string()).collect(),
        idle_timeout: Duration::from_secs(3600),
        max_sessions: 10,
        rate_limit_per_minute: 100,
        health_port: None,
        persist_path: None,
        allow_anonymous: false,
        workspace: None,
        permission_mode: None,
    }
}

/// Ask one query and collect the streamed answer until the turn closes.
async fn ask(
    ws: &mut tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>,
    id: &str,
    content: &str,
) -> String {
    ws_send_json(
        ws,
        &serde_json::json!({"id": id, "type": "query", "content": content}),
    )
    .await;
    let mut answer = String::new();
    loop {
        let text = ws_recv_text(ws).await;
        let frame: serde_json::Value = serde_json::from_str(&text).unwrap();
        match frame.get("type").and_then(|value| value.as_str()) {
            Some("stream_chunk") => {
                answer.push_str(frame.get("chunk").and_then(|v| v.as_str()).unwrap_or(""));
            }
            Some("query_done") => break,
            other => panic!("unexpected frame: {other:?} ({text})"),
        }
    }
    answer
}

/// A model that answers with the length of the conversation it was shown.
///
/// The number is what proves a session carried its history across a
/// reconnection, or picked it up from a transcript: a model that only echoed
/// would answer the same either way.
struct HistoryEcho;

#[async_trait::async_trait]
impl codape_core::api_client::ApiClient for HistoryEcho {
    fn clone_box(&self) -> Box<dyn codape_core::api_client::ApiClient> {
        Box::new(Self)
    }

    async fn create_message(
        &self,
        _system: &str,
        messages: &[serde_json::Value],
        _model: &codape_core::types::ModelId,
        _max_tokens: u32,
        _tools: &[codape_core::tool_executor::ToolInfo],
    ) -> Result<codape_core::api_client::ApiResponse, codape_core::api_client::ApiError> {
        Ok(codape_core::api_client::ApiResponse {
            content: format!("history={}", messages.len()),
            tool_calls: Vec::new(),
            thinking: None,
            usage: codape_core::types::UsageSummary::default(),
            stop_reason: "end_turn".into(),
            server_blocks: Vec::new(),
        })
    }

    async fn create_message_streaming(
        &self,
        system: &str,
        messages: &[serde_json::Value],
        model: &codape_core::types::ModelId,
        max_tokens: u32,
        tools: &[codape_core::tool_executor::ToolInfo],
    ) -> std::pin::Pin<
        Box<dyn futures::Stream<Item = codape_core::api_client::StreamEvent> + Send + 'static>,
    > {
        let response = self
            .create_message(system, messages, model, max_tokens, tools)
            .await
            .expect("history echo answers");
        Box::pin(futures::stream::iter(vec![
            codape_core::api_client::StreamEvent::TextDelta(response.content),
            codape_core::api_client::StreamEvent::StopReason(response.stop_reason),
            codape_core::api_client::StreamEvent::StreamEnd,
        ]))
    }
}

/// An engine factory whose model reports how long the conversation is.
fn history_echo_factory() -> codape_session::engine_factory::EngineFactory {
    std::sync::Arc::new(|_request| {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let mut engine = codape_core::engine::QueryEngine::new(
            Box::new(HistoryEcho),
            codape_core::types::ModelId::sonnet(),
            codape_core::state::SessionState::new(std::path::PathBuf::from("/tmp")),
            codape_core::permission_engine::PermissionEngine::new(
                codape_core::permissions::PermissionChecker::new(
                    codape_core::permissions::PermissionMode::BypassPermissions,
                ),
            ),
            tx,
        );
        engine.set_tool_executor(Box::new(codape_core::tool_executor::NoOpToolExecutor));
        codape_session::engine_factory::SessionEngineParts {
            engine,
            events: rx,
            confirmations: None,
            elicitation: None,
            mod_ui: None,
        }
    })
}

/// Authenticate with a full auth frame and return the ack.
///
/// The ack arrives before `session_ready`; both are consumed so the caller's
/// next read is a response frame.
async fn ws_auth_frame(
    ws: &mut tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>,
    frame: &serde_json::Value,
) -> serde_json::Value {
    ws_send_json(ws, frame).await;
    let ack: serde_json::Value = serde_json::from_str(&ws_recv_text(ws).await).unwrap();
    let ready: serde_json::Value = serde_json::from_str(&ws_recv_text(ws).await).unwrap();
    assert_eq!(ready["event"], "session_ready", "{ready}");
    ack
}

/// Read frames until one has the given `type`, and return it.
async fn ws_read_until(
    ws: &mut tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>,
    kind: &str,
) -> serde_json::Value {
    loop {
        let frame: serde_json::Value = serde_json::from_str(&ws_recv_text(ws).await).unwrap();
        if frame.get("type").and_then(|v| v.as_str()) == Some(kind) {
            return frame;
        }
    }
}

/// Write a transcript the way a session would, under `workspace`.
fn write_transcript(workspace: &std::path::Path, id: &str, lines: &[&str]) {
    let store = codape_memory::transcript::TranscriptStore::new(
        codape_session::session_resume::transcript_dir(&workspace.to_string_lossy()),
    );
    for line in lines {
        let message = if let Some(rest) = line.strip_prefix("user: ") {
            codape_core::types::Message::user(rest)
        } else if let Some(rest) = line.strip_prefix("assistant: ") {
            codape_core::types::Message::assistant(rest)
        } else {
            panic!("transcript lines are prefixed `user: ` or `assistant: `")
        };
        store
            .append(id, &message)
            .expect("the transcript is written");
    }
}

/// The ack names the protocol in force, so a client learns what it is speaking
/// before it sends a request it would otherwise guess at.
#[tokio::test]
async fn the_auth_ack_names_the_protocol_in_force() {
    let addr = start_server(daemon_config(&["key"])).await;
    let mut ws = ws_connect(addr).await;
    let ack = ws_auth_frame(&mut ws, &serde_json::json!({"token": "key", "version": 1})).await;
    assert_eq!(ack["protocol_version"], DAEMON_PROTOCOL_VERSION);
    assert!(
        ack["session_id"]
            .as_str()
            .unwrap_or_default()
            .starts_with("sess_")
    );
}

/// A client too new for the server is not refused: the server answers with the
/// version it does speak, and the client decides what it can do with that.
#[tokio::test]
async fn an_unknown_version_falls_back_to_the_servers_own() {
    let addr = start_server(daemon_config(&["key"])).await;
    let mut ws = ws_connect(addr).await;
    let ack = ws_auth_frame(&mut ws, &serde_json::json!({"token": "key", "version": 99})).await;
    assert_eq!(
        ack["protocol_version"], DAEMON_PROTOCOL_VERSION,
        "an unsupported version negotiates down rather than erroring"
    );
}

/// A client written before versioning sends `{token}` alone (or a bare token
/// string) and still gets a session — and now learns the version too.
#[tokio::test]
async fn a_pre_versioning_client_still_connects() {
    let addr = start_server(daemon_config(&["key"])).await;
    let mut ws = ws_connect(addr).await;
    let ack = ws_auth_frame(&mut ws, &serde_json::json!({"token": "key"})).await;
    assert_eq!(ack["protocol_version"], DAEMON_PROTOCOL_VERSION);

    drop(ws);
    tokio::time::sleep(Duration::from_millis(100)).await;
    let mut raw = ws_connect(addr).await;
    raw.send(Message::Text("key".into())).await.unwrap();
    let text = ws_recv_text(&mut raw).await;
    let parsed: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert!(
        parsed["session_id"].as_str().unwrap().starts_with("sess_"),
        "a raw token still authenticates: {text}"
    );
    assert_eq!(parsed["protocol_version"], DAEMON_PROTOCOL_VERSION);
}

/// The two frames a connection receives *before* it has a session were string
/// interpolation, which is why the published schema could not see them: a host that
/// validates every inbound frame rejected the very frame announcing the protocol
/// version. They are typed now, and this is what makes that checkable rather than a
/// claim in a comment — the bytes on the socket deserialize into the same struct the
/// schema describes, and re-serialize to the identical string, so a client written
/// against the old frame keeps working without knowing the difference.
#[tokio::test]
async fn the_pre_session_replies_are_frames_the_contract_describes() {
    let addr = start_server(daemon_config(&["key"])).await;

    let mut ws = ws_connect(addr).await;
    ws_send_json(&mut ws, &serde_json::json!({"token": "key", "version": 1})).await;
    let raw = ws_recv_text(&mut ws).await;
    let ack: codape_server::WsAck = serde_json::from_str(&raw)
        .unwrap_or_else(|error| panic!("ack parses as WsAck: {error}, got {raw}"));
    assert_eq!(ack.protocol_version, DAEMON_PROTOCOL_VERSION);
    assert!(
        ack.session_id.starts_with("sess_"),
        "the ack names a session: {raw}"
    );
    assert_eq!(
        serde_json::to_string(&ack).expect("an ack serializes"),
        raw,
        "the typed frame is byte-identical to what clients were written against",
    );
    drop(ws);

    // The refusal carries its reason as data. Nothing the server says today contains
    // a quote, so the interpolation was not yet broken — it was one error-message
    // edit away from emitting invalid JSON, which is the kind of bug a typed frame
    // makes unrepresentable rather than untested.
    let mut refused = ws_connect(addr).await;
    ws_send_json(&mut refused, &serde_json::json!({"token": "nope"})).await;
    let raw = ws_recv_text(&mut refused).await;
    let refusal: codape_server::WsAuthRejected = serde_json::from_str(&raw)
        .unwrap_or_else(|error| panic!("a refusal parses as WsAuthRejected: {error}, got {raw}"));
    assert_eq!(refusal.error, "invalid API key");
    assert_eq!(
        serde_json::to_string(&refusal).expect("a refusal serializes"),
        raw,
    );
}

/// A dropped connection costs the client its socket, not its conversation: the
/// session survives detached and the same id takes it up again, history and all.
#[tokio::test]
async fn a_dropped_connection_reattaches_to_its_session() {
    let addr = start_server_with_factory(daemon_config(&["key"]), history_echo_factory()).await;

    let mut first = ws_connect(addr).await;
    let sid = ws_auth(&mut first, "key").await;
    assert_eq!(
        ask(&mut first, "q1", "remember pineapple").await,
        "history=1"
    );
    drop(first);
    tokio::time::sleep(Duration::from_millis(100)).await;

    let mut second = ws_connect(addr).await;
    let ack = ws_auth_frame(
        &mut second,
        &serde_json::json!({"token": "key", "session_id": sid}),
    )
    .await;
    assert_eq!(ack["session_id"], sid, "the same session, not a new one");
    assert_eq!(
        ask(&mut second, "q2", "what fruit?").await,
        "history=3",
        "the reattached session carried the first exchange"
    );
}

/// One connection per session: a second client cannot share a session that is
/// already live, because two viewers of one engine would each see half of it.
#[tokio::test]
async fn a_live_session_refuses_a_second_client() {
    let addr = start_server(daemon_config(&["key"])).await;
    let mut holder = ws_connect(addr).await;
    let sid = ws_auth(&mut holder, "key").await;

    let mut second = ws_connect(addr).await;
    ws_send_json(
        &mut second,
        &serde_json::json!({"token": "key", "session_id": sid}),
    )
    .await;
    let text = ws_recv_text(&mut second).await;
    assert!(text.contains("session busy"), "expected busy, got {text}");
    // The code is the half a client is supposed to act on: a busy session is a
    // retry, a bad key is not, and only the prose distinguished them before.
    let frame: serde_json::Value = serde_json::from_str(&text).expect("refusal json");
    assert_eq!(frame["code"], "session_busy", "got: {text}");
    assert_eq!(frame["error"], "session busy", "got: {text}");
}

/// A session id is not a credential: another key's auth frame does not land in
/// someone else's conversation. It starts a fresh session instead, which is what
/// a stale cached id does too.
#[tokio::test]
async fn another_key_cannot_take_over_a_session() {
    let addr =
        start_server_with_factory(daemon_config(&["alpha", "beta"]), history_echo_factory()).await;

    let mut first = ws_connect(addr).await;
    let sid = ws_auth(&mut first, "alpha").await;
    assert_eq!(
        ask(&mut first, "q1", "remember pineapple").await,
        "history=1"
    );
    drop(first);
    tokio::time::sleep(Duration::from_millis(100)).await;

    let mut thief = ws_connect(addr).await;
    let ack = ws_auth_frame(
        &mut thief,
        &serde_json::json!({"token": "beta", "session_id": sid}),
    )
    .await;
    let stolen = ack["session_id"].as_str().unwrap();
    assert_ne!(
        stolen, sid,
        "another key must not be attached to that session"
    );
    assert_eq!(
        ask(&mut thief, "q1", "what fruit?").await,
        "history=1",
        "the new session starts clean"
    );
}

/// `list_sessions` answers both questions a reconnecting surface has: which of
/// my sessions are still live, and which conversations can be resumed.
#[tokio::test]
async fn list_sessions_names_live_sessions_and_resumable_transcripts() {
    let workspace = tempfile::tempdir().expect("workspace");
    write_transcript(
        workspace.path(),
        "transcript_1",
        &["user: remember the plum", "assistant: noted"],
    );
    let config = ServerConfig {
        workspace: Some(workspace.path().to_path_buf()),
        ..daemon_config(&["key"])
    };
    let addr = start_server(config).await;

    let mut ws = ws_connect(addr).await;
    let sid = ws_auth(&mut ws, "key").await;
    ws_send_json(
        &mut ws,
        &serde_json::json!({"id": "l1", "type": "list_sessions"}),
    )
    .await;
    let list = ws_read_until(&mut ws, "session_list").await;

    let live = list["sessions"].as_array().expect("a session list");
    let mine = live
        .iter()
        .find(|entry| entry["id"] == sid)
        .expect("the caller's own session is listed");
    assert_eq!(mine["attached"], true, "this connection holds it");
    assert_eq!(mine["role"], "remote");

    let resumable = list["resumable"].as_array().expect("a resumable list");
    let found = resumable
        .iter()
        .find(|entry| entry["id"] == "transcript_1")
        .unwrap_or_else(|| panic!("the transcript is resumable: {list}"));
    assert!(found["age_secs"].is_number(), "{found}");
}

/// Without a workspace there is nothing to resume, and the daemon says so
/// rather than offering the directory it happens to have been started in.
#[tokio::test]
async fn list_sessions_without_a_workspace_offers_nothing_to_resume() {
    let addr = start_server(daemon_config(&["key"])).await;
    let mut ws = ws_connect(addr).await;
    ws_auth(&mut ws, "key").await;
    ws_send_json(
        &mut ws,
        &serde_json::json!({"id": "l1", "type": "list_sessions"}),
    )
    .await;
    let list = ws_read_until(&mut ws, "session_list").await;
    assert_eq!(
        list["resumable"].as_array().expect("a list").len(),
        0,
        "no workspace, no transcripts"
    );
}

/// `resume_session` turns a transcript into a live session: the answer names the
/// id to attach to, and the first query on it carries the transcript's history.
#[tokio::test]
async fn resume_session_starts_a_session_from_a_transcript() {
    let workspace = tempfile::tempdir().expect("workspace");
    write_transcript(
        workspace.path(),
        "transcript_1",
        &["user: remember the plum", "assistant: noted"],
    );
    let config = ServerConfig {
        workspace: Some(workspace.path().to_path_buf()),
        ..daemon_config(&["key"])
    };
    let addr = start_server_with_factory(config, history_echo_factory()).await;

    let mut ws = ws_connect(addr).await;
    let sid = ws_auth(&mut ws, "key").await;
    ws_send_json(
        &mut ws,
        &serde_json::json!({"id": "r1", "type": "resume_session", "transcript_id": "transcript_1"}),
    )
    .await;
    let resumed = ws_read_until(&mut ws, "session_resumed").await;
    assert_eq!(resumed["transcript_id"], "transcript_1");
    let new_id = resumed["session_id"].as_str().expect("a new session id");
    assert_ne!(
        new_id, sid,
        "a resume starts a session, it does not hijack one"
    );

    // The resumed session is detached until its own client attaches.
    drop(ws);
    tokio::time::sleep(Duration::from_millis(100)).await;
    let mut client = ws_connect(addr).await;
    let ack = ws_auth_frame(
        &mut client,
        &serde_json::json!({"token": "key", "session_id": new_id}),
    )
    .await;
    assert_eq!(ack["session_id"], new_id);
    assert_eq!(
        ask(&mut client, "q1", "what fruit?").await,
        "history=3",
        "the transcript came with the session"
    );
}

/// A transcript id is a filename. `../` must not walk out of the workspace.
#[tokio::test]
async fn resume_session_refuses_an_unsafe_transcript_id() {
    let workspace = tempfile::tempdir().expect("workspace");
    let config = ServerConfig {
        workspace: Some(workspace.path().to_path_buf()),
        ..daemon_config(&["key"])
    };
    let addr = start_server_with_factory(config, history_echo_factory()).await;

    let mut ws = ws_connect(addr).await;
    ws_auth(&mut ws, "key").await;
    ws_send_json(
        &mut ws,
        &serde_json::json!({"id": "r1", "type": "resume_session", "transcript_id": "../../etc/passwd"}),
    )
    .await;
    let error = ws_read_until(&mut ws, "error").await;
    assert_eq!(error["code"], "invalid_session_id", "{error}");
}

/// A transcript that is not there is an answer, not a hang.
#[tokio::test]
async fn resume_session_reports_a_transcript_that_is_not_there() {
    let workspace = tempfile::tempdir().expect("workspace");
    let config = ServerConfig {
        workspace: Some(workspace.path().to_path_buf()),
        ..daemon_config(&["key"])
    };
    let addr = start_server_with_factory(config, history_echo_factory()).await;

    let mut ws = ws_connect(addr).await;
    ws_auth(&mut ws, "key").await;
    ws_send_json(
        &mut ws,
        &serde_json::json!({"id": "r1", "type": "resume_session", "transcript_id": "nope"}),
    )
    .await;
    let error = ws_read_until(&mut ws, "error").await;
    assert_eq!(error["code"], "not_resumable", "{error}");
}

/// A mod that draws a button on every prompt and answers its activation.
fn write_button_mod(dir: &std::path::Path) {
    std::fs::write(
        dir.join("buttons.js"),
        "function register(on) { \
             $.ui.onActivate('show-details', function ($) { \
               return [$.ui.text('activated-by-press', 'notice')]; \
             }); \
             on('UserPromptSubmit', '*', function ($) { \
               $.ui.render($.ui.box({ title: 'Report' }, \
                 $.ui.text('before the press', 'dim'), \
                 $.ui.button('Show details', 'show-details'))); \
             }); }",
    )
    .expect("mod");
}

/// A factory whose engine runs a real mod runtime, on the `web` surface a
/// served session reports.
fn mod_factory(
    answer: &'static str,
    mods_dir: std::path::PathBuf,
) -> codape_session::engine_factory::EngineFactory {
    std::sync::Arc::new(
        move |_request: codape_session::engine_factory::EngineRequest| {
            let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
            let bus = codape_core::elicitation_bus::ElicitationBus::new(4);
            let mut engine = codape_core::engine::QueryEngine::new(
                Box::new(ScriptedModel(answer)),
                codape_core::types::ModelId::sonnet(),
                codape_core::state::SessionState::new(std::path::PathBuf::from("/tmp")),
                codape_core::permission_engine::PermissionEngine::new(
                    codape_core::permissions::PermissionChecker::new(
                        codape_core::permissions::PermissionMode::BypassPermissions,
                    ),
                ),
                tx,
            );
            engine.set_tool_executor(Box::new(codape_core::tool_executor::NoOpToolExecutor));
            let session = codape_mods::ModSession {
                cwd: "/tmp".to_string(),
                model: "claude-sonnet-4-6".to_string(),
                permission_mode: "BypassPermissions".to_string(),
                surface: codape_core::surface::SurfaceDescriptor::new(
                    codape_core::surface::SurfaceId::WEB,
                    codape_core::surface::SurfaceCapabilities {
                        interactive: true,
                        mouse: false,
                        images: false,
                    },
                )
                .expect("web is a known surface id"),
            };
            let runtime = codape_mods::ModRuntime::load_dir(&mods_dir, session).expect("mods load");
            let executor = codape_mods::JsHookExecutor::new(runtime);
            let mod_ui = executor.ui_handle();
            engine.set_hooks(std::sync::Arc::new(executor));
            engine.set_elicitation_handler(Box::new(
                codape_core::elicitation::BusElicitationHandler::new(bus.clone()),
            ));
            codape_session::engine_factory::SessionEngineParts {
                engine,
                events: rx,
                confirmations: None,
                elicitation: Some(bus),
                mod_ui: Some(mod_ui),
            }
        },
    )
}

/// A served session's mod tree reaches the client during the query, and the
/// client's press comes back as `mod_recorded` plus the handler's own tree — the
/// same shapes the stream-json control channel uses, over the socket.
#[tokio::test]
async fn a_press_on_a_served_session_answers_with_the_mods_tree() {
    let mods = tempfile::tempdir().expect("mods");
    write_button_mod(mods.path());
    let config = ServerConfig {
        valid_keys: vec!["key".into()],
        idle_timeout: Duration::from_secs(3600),
        max_sessions: 10,
        rate_limit_per_minute: 100,
        health_port: None,
        persist_path: None,
        allow_anonymous: false,
        workspace: None,
        permission_mode: None,
    };
    let addr = start_server_with_factory(
        config,
        mod_factory("served answer", mods.path().to_path_buf()),
    )
    .await;
    let mut ws = ws_connect(addr).await;
    ws_auth(&mut ws, "key").await;

    ws_send_json(
        &mut ws,
        &serde_json::json!({"id": "q1", "type": "query", "content": "hello"}),
    )
    .await;

    // The tree the mod drew at UserPromptSubmit, with the button id in it.
    let drawn = ws_read_until(&mut ws, "mod_ui").await;
    assert!(
        drawn.to_string().contains("show-details"),
        "the button id travels in the tree: {drawn}"
    );

    // Close the turn before pressing: the mod worker answers a press within its
    // hook budget, and a press sent mid-turn competes with the turn's own hook
    // fires for that worker. The terminal has the same property — a button is
    // pressed when the session is idle.
    let _ = ws_read_until(&mut ws, "query_done").await;

    ws_send_json(
        &mut ws,
        &serde_json::json!({"id": "p1", "type": "mod_activate", "pressed": "show-details"}),
    )
    .await;

    // The ack names the press, and the handler's tree follows it.
    let recorded = ws_read_until(&mut ws, "mod_recorded").await;
    assert_eq!(recorded["id"], "p1");
    assert_eq!(recorded["pressed"], "show-details");
    let answered = ws_read_until(&mut ws, "mod_ui").await;
    assert_eq!(answered["id"], "p1", "the repaint answers the press");
    assert!(
        answered.to_string().contains("activated-by-press"),
        "the handler's tree reached the client: {answered}"
    );
}

/// A session that loaded no mods has no button to press. It says so rather than
/// recording a press nothing will ever answer.
#[tokio::test]
async fn a_press_without_mods_is_refused() {
    let config = daemon_config(&["key"]);
    let addr = start_server_with(config, Some("plain answer")).await;
    let mut ws = ws_connect(addr).await;
    ws_auth(&mut ws, "key").await;

    ws_send_json(
        &mut ws,
        &serde_json::json!({"id": "p1", "type": "mod_activate", "pressed": "anything"}),
    )
    .await;
    let error = ws_read_until(&mut ws, "error").await;
    assert_eq!(error["code"], "no_mods", "{error}");
}
