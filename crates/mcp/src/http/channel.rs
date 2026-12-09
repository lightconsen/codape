//! `impl HttpChannel`: opening, driving and closing one HTTP transport.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use serde_json::Value;
use tokio::sync::{oneshot, watch};
use url::Url;

use super::{
    CancellationToken, DEFAULT_PROTOCOL_VERSION, EventStreamHandle, EventStreamRetryPolicy,
    EventStreamState, HttpChannel, InboundRequestHandler, JsonRpcNotification, JsonRpcRequest,
    LEGACY_SSE_REQUEST_TIMEOUT, LegacyRequestFailure, MessageDedup, RemoteMode, RequestContext,
    ServerNotificationHandler, TokenProvider, finish_response, reinitialize, run_event_stream,
    run_legacy_event_stream, set_stream_state, stream_probe_interval_from_env,
};

impl HttpChannel {
    /// A streamable-HTTP channel.
    pub fn new(url: &str, headers: HashMap<String, String>) -> Result<Self, String> {
        Self::new_with_mode(url, headers, RemoteMode::StreamableHttp)
    }

    /// A legacy (HTTP+SSE) channel: a long-lived GET event stream plus a
    /// separate POST message endpoint announced by that stream.
    pub fn new_sse(url: &str, headers: HashMap<String, String>) -> Result<Self, String> {
        Self::new_with_mode(url, headers, RemoteMode::LegacySse)
    }

    pub(super) fn new_with_mode(
        url: &str,
        headers: HashMap<String, String>,
        mode: RemoteMode,
    ) -> Result<Self, String> {
        let url = Url::parse(url).map_err(|error| format!("invalid MCP server URL: {error}"))?;
        if !matches!(url.scheme(), "http" | "https") {
            return Err(format!(
                "unsupported MCP server URL scheme '{}'; expected http or https",
                url.scheme()
            ));
        }

        let mut header_map = HeaderMap::new();
        for (name, value) in headers {
            let name = HeaderName::from_bytes(name.as_bytes())
                .map_err(|error| format!("invalid HTTP header name: {error}"))?;
            let value = HeaderValue::from_str(&value)
                .map_err(|error| format!("invalid value for HTTP header {name}: {error}"))?;
            header_map.insert(name, value);
        }

        let (message_url, message_url_receiver) = watch::channel(None);
        Ok(Self {
            context: RequestContext {
                client: reqwest::Client::new(),
                url,
                headers: header_map,
                token_provider: None,
                session_id: Arc::new(RwLock::new(None)),
                protocol_version: Arc::new(RwLock::new(None)),
                dedup: Arc::new(MessageDedup::default()),
                message_url: Arc::new(message_url),
            },
            mode,
            event_handler: Arc::new(RwLock::new(None)),
            notification_handler: Arc::new(RwLock::new(None)),
            event_stream: Mutex::new(None),
            event_state: Arc::new(RwLock::new(EventStreamState::Stopped)),
            retry_policy: EventStreamRetryPolicy::default(),
            stream_probe_interval: stream_probe_interval_from_env(),
            pending: Arc::new(Mutex::new(HashMap::new())),
            _message_url_receiver: message_url_receiver,
        })
    }

    /// Whether this channel speaks legacy HTTP+SSE rather than streamable HTTP.
    #[must_use]
    pub fn is_legacy_sse(&self) -> bool {
        self.mode == RemoteMode::LegacySse
    }

    /// Change how hard the standalone stream retries before it degrades.
    ///
    /// Exposed mainly so tests can exercise the cap without waiting out the
    /// production policy.
    pub const fn set_event_stream_retry_policy(&mut self, policy: EventStreamRetryPolicy) {
        self.retry_policy = policy;
    }

    /// Change how often a degraded standalone stream probes for recovery.
    ///
    /// `None` disables the probe; the stream stays `Degraded` until it is
    /// restarted. The value is read by the task when it enters the degraded
    /// state, so setting it before [`Self::start_event_stream`] is what
    /// matters. The default comes from [`MCP_STREAM_PROBE_ENV`].
    pub const fn set_event_stream_probe_interval(&mut self, interval: Option<Duration>) {
        self.stream_probe_interval = interval;
    }

    /// Install the sink for server notifications.
    pub fn set_notification_handler(&self, handler: Arc<dyn ServerNotificationHandler>) {
        if let Ok(mut slot) = self.notification_handler.write() {
            *slot = Some(handler);
        }
    }

    /// Install the credential resolver used for every subsequent request.
    pub fn set_token_provider(&mut self, provider: Arc<dyn TokenProvider>) {
        self.context.token_provider = Some(provider);
    }

    /// Install the handler the GET stream uses for server requests.
    ///
    /// The stream reads this slot per message, so a handler installed after
    /// the stream started still answers later requests.
    pub fn set_event_stream_handler(&self, handler: Arc<dyn InboundRequestHandler>) {
        if let Ok(mut slot) = self.event_handler.write() {
            *slot = Some(handler);
        }
    }

    /// The session id the server assigned, once it has answered an initialize.
    #[must_use]
    pub fn session_id(&self) -> Option<String> {
        self.context.session_id()
    }

    /// Send a request and wait for its response.
    ///
    /// The protocol runs both ways over streamable HTTP too: an SSE response
    /// stream may carry a request from the server (elicitation is the common
    /// one) before the response to our request. Those are answered as they
    /// arrive — with a separate POST, since the stream is still open and the
    /// server may be waiting — so a server that asks a question is never left
    /// waiting for an answer that is not coming.
    ///
    /// A session the server no longer recognises answers 404 or 405. When that
    /// happens with a session id set, the id is dropped and the handshake is
    /// run once more before the request is retried.
    pub async fn send_request(
        &self,
        request: &JsonRpcRequest,
        handler: Option<&dyn InboundRequestHandler>,
    ) -> Result<Value, String> {
        if self.is_legacy_sse() {
            return self.send_request_legacy(request, handler).await;
        }

        let mut reinitialized = false;
        loop {
            let response = self
                .context
                .post(request, "application/json, text/event-stream")
                .await?;
            let status = response.status();

            // 404 is the streamable-HTTP signal that the session expired; 405
            // is not: it belongs to the standalone GET stream and means the
            // server offers no such stream.
            let session_expired = status.as_u16() == 404
                && request.method != "initialize"
                && self.context.session_id().is_some();
            if session_expired {
                let body = response.text().await.unwrap_or_default();
                if reinitialized {
                    return Err(format!(
                        "MCP HTTP server returned {status} after re-initializing: {body}"
                    ));
                }
                tracing::debug!(
                    method = %request.method,
                    status = %status,
                    "the MCP session is no longer valid; clearing it and re-initializing"
                );
                self.context.clear_session();
                reinitialize(&self.context, handler).await?;
                reinitialized = true;
                continue;
            }

            if !status.is_success() {
                let body = response.text().await.unwrap_or_default();
                return Err(format!("MCP HTTP server returned {status}: {body}"));
            }

            let result = finish_response(
                &self.context,
                &self.notification_handler,
                response,
                request.id,
                handler,
            )
            .await?;
            if request.method == "initialize" {
                self.context.capture_protocol_version(&result);
            }
            return Ok(result);
        }
    }

    /// Send one request over legacy HTTP+SSE and wait for its response on the
    /// event stream.
    ///
    /// A 404 to the POST means the session (and with it the announced message
    /// endpoint) is gone: the session id is cleared, a fresh event stream is
    /// opened, the handshake runs once more, and the request is retried. A 405
    /// is *not* a session expiry — it is an ordinary HTTP failure and is
    /// surfaced as such.
    pub(super) async fn send_request_legacy(
        &self,
        request: &JsonRpcRequest,
        handshake_handler: Option<&dyn InboundRequestHandler>,
    ) -> Result<Value, String> {
        let mut reinitialized = false;
        loop {
            match self.send_legacy_once(request).await {
                Ok(value) => {
                    if request.method == "initialize" {
                        self.context.capture_protocol_version(&value);
                    }
                    return Ok(value);
                }
                Err(LegacyRequestFailure::Status { status, body })
                    if status == reqwest::StatusCode::NOT_FOUND
                        && request.method != "initialize" =>
                {
                    if reinitialized {
                        return Err(format!(
                            "MCP SSE server returned {status} after re-initializing: {body}"
                        ));
                    }
                    tracing::debug!(
                        method = %request.method,
                        "the MCP SSE session is no longer valid; opening a new stream and re-initializing"
                    );
                    self.context.clear_session();
                    self.context.clear_message_url();
                    // A classic SSE session lives on its event stream, so the
                    // new handshake needs a new stream and endpoint event.
                    self.stop_event_stream().await;
                    self.start_event_stream();
                    self.reinitialize_legacy(handshake_handler).await?;
                    reinitialized = true;
                }
                Err(error) => return Err(error.into_message()),
            }
        }
    }

    /// Re-run the initialize handshake over an already-restarted legacy-SSE
    /// stream.
    pub(super) async fn reinitialize_legacy(
        &self,
        _handshake_handler: Option<&dyn InboundRequestHandler>,
    ) -> Result<(), String> {
        let request = JsonRpcRequest {
            jsonrpc: "2.0".to_string(),
            // The application request id space starts at 1; 0 cannot collide.
            id: 0,
            method: "initialize".to_string(),
            params: Some(serde_json::json!({
                "protocolVersion": DEFAULT_PROTOCOL_VERSION,
                "capabilities": {},
                "clientInfo": {"name": "codape", "version": "0.1.0"}
            })),
        };
        let result = self
            .send_legacy_once(&request)
            .await
            .map_err(|error| format!("MCP SSE re-initialize failed: {}", error.into_message()))?;
        self.context.capture_protocol_version(&result);

        self.context
            .send_notification(&JsonRpcNotification {
                jsonrpc: "2.0".to_string(),
                method: "initialized".to_string(),
                params: None,
            })
            .await
    }

    /// POST one request to the announced message endpoint and wait for the
    /// matching response on the event stream.
    ///
    /// The waiter is registered *before* the POST, so a server that answers
    /// quickly cannot race the registration. The response arrives on the
    /// long-lived GET stream and is matched by JSON-RPC id.
    pub(super) async fn send_legacy_once(
        &self,
        request: &JsonRpcRequest,
    ) -> Result<Value, LegacyRequestFailure> {
        // A stream that is gone cannot announce an endpoint; say so instead of
        // waiting out the request timeout.
        match self.event_stream_state() {
            EventStreamState::Unsupported => {
                return Err(LegacyRequestFailure::Transport(format!(
                    "the MCP server at {} does not offer a classic SSE event stream",
                    self.context.url
                )));
            }
            EventStreamState::Degraded => {
                return Err(LegacyRequestFailure::Transport(format!(
                    "the MCP SSE event stream at {} is degraded",
                    self.context.url
                )));
            }
            EventStreamState::Stopped => {
                return Err(LegacyRequestFailure::Transport(format!(
                    "the MCP SSE event stream at {} is not running",
                    self.context.url
                )));
            }
            EventStreamState::Starting | EventStreamState::Active => {}
        }

        // Waiting here is what makes the first request after startup work: the
        // `endpoint` event names the URL the POST must go to.
        self.context
            .wait_for_message_url()
            .await
            .map_err(LegacyRequestFailure::Transport)?;

        let (sender, receiver) = oneshot::channel();
        self.pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(request.id, sender);

        let response = match self
            .context
            .post(request, "application/json, text/event-stream")
            .await
        {
            Ok(response) => response,
            Err(error) => {
                self.take_pending(request.id);
                return Err(LegacyRequestFailure::Transport(error));
            }
        };

        let status = response.status();
        if !status.is_success() {
            let body = response.text().await.unwrap_or_default();
            self.take_pending(request.id);
            return Err(LegacyRequestFailure::Status { status, body });
        }

        match tokio::time::timeout(LEGACY_SSE_REQUEST_TIMEOUT, receiver).await {
            Ok(Ok(Ok(value))) => Ok(value),
            Ok(Ok(Err(error))) => Err(LegacyRequestFailure::Response(error)),
            Ok(Err(_)) => Err(LegacyRequestFailure::Transport(
                "the MCP SSE stream ended before the response arrived".to_string(),
            )),
            Err(_) => {
                self.take_pending(request.id);
                Err(LegacyRequestFailure::Transport(format!(
                    "timed out after {}s waiting for the response to '{}' on the MCP SSE stream",
                    LEGACY_SSE_REQUEST_TIMEOUT.as_secs(),
                    request.method
                )))
            }
        }
    }

    pub(super) fn take_pending(&self, id: u64) {
        self.pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&id);
    }

    pub async fn send_notification(
        &self,
        notification: &JsonRpcNotification,
    ) -> Result<(), String> {
        self.context.send_notification(notification).await
    }

    /// The standalone stream's current state.
    #[must_use]
    pub fn event_stream_state(&self) -> EventStreamState {
        self.event_state
            .read()
            .map_or(EventStreamState::Stopped, |state| *state)
    }

    /// Start the standalone GET stream, replacing any previous one.
    ///
    /// One task per remote server. It shares the handler, session id, and
    /// token provider with the POST path, so a request the server pushes is
    /// answered exactly as one carried by a response stream is.
    pub fn start_event_stream(&self) {
        self.stop_event_stream_now();
        let cancel = CancellationToken::new();
        set_stream_state(&self.event_state, EventStreamState::Starting);
        let context = self.context.clone();
        let handler = Arc::clone(&self.event_handler);
        let notifications = Arc::clone(&self.notification_handler);
        let state = Arc::clone(&self.event_state);
        let policy = self.retry_policy;
        let probe_interval = self.stream_probe_interval;
        let token = cancel.clone();
        let task_state = Arc::clone(&state);
        let mode = self.mode;
        let pending = Arc::clone(&self.pending);
        let task = tokio::spawn(async move {
            let final_state = match mode {
                RemoteMode::StreamableHttp => {
                    run_event_stream(
                        context,
                        handler,
                        notifications,
                        policy,
                        probe_interval,
                        token,
                        task_state,
                    )
                    .await
                }
                RemoteMode::LegacySse => {
                    run_legacy_event_stream(
                        context,
                        handler,
                        notifications,
                        pending,
                        policy,
                        probe_interval,
                        token,
                        task_state,
                    )
                    .await
                }
            };
            set_stream_state(&state, final_state);
        });
        if let Ok(mut slot) = self.event_stream.lock() {
            *slot = Some(EventStreamHandle { cancel, task });
        }
    }

    /// Cancel the GET stream and await the task.
    ///
    /// Cancellation is observed at connection and chunk boundaries; the
    /// timeout bounds the wait if the task is inside a user prompt, which is
    /// not itself cancellable.
    pub async fn stop_event_stream(&self) {
        let handle = self
            .event_stream
            .lock()
            .ok()
            .and_then(|mut slot| slot.take());
        if let Some(handle) = handle {
            handle.cancel.cancel();
            if tokio::time::timeout(Duration::from_secs(2), handle.task)
                .await
                .is_err()
            {
                tracing::debug!("the MCP GET stream did not stop in time; aborting it");
            }
        }
        set_stream_state(&self.event_state, EventStreamState::Stopped);
    }

    /// Cancel the stream without awaiting it (used by `Drop` and by restart).
    pub(super) fn stop_event_stream_now(&self) {
        if let Ok(mut slot) = self.event_stream.lock()
            && let Some(handle) = slot.take()
        {
            handle.cancel.cancel();
        }
    }

    /// Whether the GET stream is currently connecting or connected.
    #[must_use]
    pub fn event_stream_active(&self) -> bool {
        matches!(
            self.event_stream_state(),
            EventStreamState::Starting | EventStreamState::Active
        )
    }

    /// Wait for a legacy-SSE stream to connect, failing loudly when the
    /// endpoint does not speak SSE.
    ///
    /// Without this the first request would wait for an `endpoint` event that
    /// a streamable or plain HTTP endpoint will never send. A 405 is reported
    /// as a configuration error instead of being silently retried as if it
    /// were the optional standalone stream of the streamable transport.
    pub async fn await_legacy_stream(&self) -> Result<(), String> {
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            match self.event_stream_state() {
                // Connected *and* the endpoint event has been processed: only
                // then can the first POST be sent.
                EventStreamState::Active if self.context.message_url.borrow().is_some() => {
                    return Ok(());
                }
                EventStreamState::Active | EventStreamState::Starting => {}
                EventStreamState::Unsupported => {
                    return Err(format!(
                        "the MCP server at {} answered 405 to the SSE GET; `type: \"sse\"` requires a classic SSE endpoint",
                        self.context.url
                    ));
                }
                EventStreamState::Degraded => {
                    return Err(format!(
                        "the MCP SSE event stream at {} could not be established",
                        self.context.url
                    ));
                }
                EventStreamState::Stopped => {
                    return Err(format!(
                        "the MCP SSE event stream at {} stopped before connecting",
                        self.context.url
                    ));
                }
            }

            if Instant::now() >= deadline {
                return Err(format!(
                    "timed out connecting to the MCP SSE event stream at {}",
                    self.context.url
                ));
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
}
