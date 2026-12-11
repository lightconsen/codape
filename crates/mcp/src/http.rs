//! HTTP and SSE JSON-RPC transport for remote MCP servers.

use crate::channel::{
    InboundRequestHandler, JsonRpcError, JsonRpcNotification, JsonRpcRequest, JsonRpcResponse,
    JsonRpcServerRequest, METHOD_NOT_FOUND, ServerNotificationHandler,
};
use crate::elicitation::{SAMPLING_CREATE, sampling_disabled_error};
use reqwest::Url;
use reqwest::header::{
    ACCEPT, AUTHORIZATION, CONTENT_TYPE, HeaderMap, HeaderName, HeaderValue, WWW_AUTHENTICATE,
};
use serde::Serialize;
use serde_json::Value;
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};
use tokio::sync::{oneshot, watch};
use tokio_util::sync::CancellationToken;
mod channel;
mod events;
use events::{dispatch_notification, finish_response, run_event_stream, run_legacy_event_stream};

/// The header the MCP streamable-HTTP transport uses to name a session.
const SESSION_ID_HEADER: &str = "mcp-session-id";
/// The header that says which protocol revision a post-initialize request uses.
const PROTOCOL_VERSION_HEADER: &str = "mcp-protocol-version";
/// The revision this client asks for and assumes when a server echoes none.
const DEFAULT_PROTOCOL_VERSION: &str = "2024-11-05";
/// The header that resumes an SSE stream where it left off.
const LAST_EVENT_ID_HEADER: &str = "last-event-id";
/// The `Accept` value a standalone server-to-client stream requires.
const EVENT_STREAM_ACCEPT: &str = "text/event-stream";
/// How long a server request id is remembered after it was answered.
const DEDUP_TTL: Duration = Duration::from_secs(300);
/// The most answered request ids kept for retry detection.
const DEDUP_CAPACITY: usize = 256;
/// A single SSE event larger than this is not a JSON-RPC message; refusing it
/// keeps a broken or hostile stream from growing the read buffer without end.
const MAX_SSE_EVENT_BYTES: usize = 4 * 1024 * 1024;
/// Messages the stream may hold while the handler is busy before it closes.
const INBOUND_QUEUE_CAPACITY: usize = 64;
/// How long a legacy-SSE request waits for its response on the event stream.
///
/// A streamable-HTTP response is bound to the POST that carried the request,
/// but a classic SSE server answers asynchronously on the long-lived GET
/// stream. Without a bound, a server that drops the message would leave the
/// caller waiting forever.
const LEGACY_SSE_REQUEST_TIMEOUT: Duration = Duration::from_secs(60);
/// How often a degraded standalone stream probes for recovery.
///
/// The value is seconds. The default is
/// [`DEFAULT_STREAM_PROBE_INTERVAL`]; `0` disables recovery (the task stays
/// `Degraded`, as it did before the probe existed).
pub const MCP_STREAM_PROBE_ENV: &str = "CODAPE_MCP_STREAM_PROBE_SECS";
/// The probe interval used when [`MCP_STREAM_PROBE_ENV`] is unset.
pub const DEFAULT_STREAM_PROBE_INTERVAL: Duration = Duration::from_secs(60);

/// Senders waiting for the response to a legacy-SSE POST, keyed by JSON-RPC id.
type PendingRequests = Arc<Mutex<HashMap<u64, oneshot::Sender<Result<Value, String>>>>>;

/// Read the degraded-stream probe interval from the environment.
///
/// `None` means recovery is disabled. A malformed value is logged and treated
/// as the default rather than as "disabled", so a typo cannot permanently
/// silence recovery.
fn stream_probe_interval_from_env() -> Option<Duration> {
    let value = match std::env::var(MCP_STREAM_PROBE_ENV) {
        Ok(value) => value,
        Err(std::env::VarError::NotPresent) => return Some(DEFAULT_STREAM_PROBE_INTERVAL),
        Err(error) => {
            tracing::warn!(
                variable = MCP_STREAM_PROBE_ENV,
                "could not read the MCP stream probe interval: {error}; using the default"
            );
            return Some(DEFAULT_STREAM_PROBE_INTERVAL);
        }
    };

    match value.trim().parse::<u64>() {
        Ok(0) => None,
        Ok(seconds) => Some(Duration::from_secs(seconds)),
        Err(error) => {
            tracing::warn!(
                variable = MCP_STREAM_PROBE_ENV,
                value = %value,
                "invalid MCP stream probe interval: {error}; using the default"
            );
            Some(DEFAULT_STREAM_PROBE_INTERVAL)
        }
    }
}

/// The two remote transports this module speaks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RemoteMode {
    /// MCP streamable HTTP: POST requests, optional standalone GET stream.
    StreamableHttp,
    /// Legacy MCP SSE: a long-lived GET event stream that announces the POST
    /// message endpoint, and responses correlated by JSON-RPC id.
    LegacySse,
}

/// Why one legacy-SSE request attempt failed.
#[derive(Debug)]
enum LegacyRequestFailure {
    /// The POST was rejected with an HTTP status.
    Status {
        /// The status the server returned.
        status: reqwest::StatusCode,
        /// The response body, for the error text.
        body: String,
    },
    /// The request never reached the server, or the endpoint was never
    /// announced.
    Transport(String),
    /// The server answered the request with a JSON-RPC error.
    Response(String),
}

impl LegacyRequestFailure {
    /// Render the failure for the caller.
    fn into_message(self) -> String {
        match self {
            Self::Status { status, body } => {
                format!("MCP SSE server returned {status}: {body}")
            }
            Self::Transport(message) | Self::Response(message) => message,
        }
    }
}

/// The state of a remote server's standalone server-to-client stream.
///
/// This is surfaced to the session so "the server cannot push messages to us"
/// is a visible fact rather than a task that retries forever in the
/// background.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EventStreamState {
    /// No stream is running (never started, or shut down).
    Stopped,
    /// The first connection is being made.
    Starting,
    /// The stream is connected and delivering messages.
    Active,
    /// The retry budget was exhausted. When a probe interval is configured
    /// (see [`MCP_STREAM_PROBE_ENV`]) the task waits that interval and then
    /// makes one reconnect, returning to [`Self::Active`] if it succeeds.
    /// With the probe disabled the stream stays here until it is restarted.
    Degraded,
    /// The server answered 405: it does not offer a standalone stream. This is
    /// expected for many servers and is not an error.
    Unsupported,
}

/// How hard the standalone stream tries before it gives up.
#[derive(Debug, Clone, Copy)]
pub struct EventStreamRetryPolicy {
    /// Consecutive failed connections (without a delivered message) allowed.
    pub max_attempts: usize,
    /// The first delay between attempts; doubled on each failure.
    pub base_delay: Duration,
    /// The delay cap.
    pub max_delay: Duration,
    /// The longest the stream may keep retrying without progress.
    pub max_duration: Duration,
}

impl Default for EventStreamRetryPolicy {
    fn default() -> Self {
        Self {
            max_attempts: 5,
            base_delay: Duration::from_millis(250),
            max_delay: Duration::from_secs(5),
            max_duration: Duration::from_secs(30),
        }
    }
}

/// One identity of a server-to-client message, for duplicate suppression.
///
/// A replayed message can arrive with the same SSE event id (the server tells
/// us it is the same event) or with the same shape. A request's shape is
/// `(session_id, request_id)`; a notification's is `(method, params)`. Both
/// identities are claimed together — see [`dedup_keys_for_request`].
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum DedupKey {
    /// An SSE event id, which names one delivered event across both streams
    /// and across reconnects.
    Event(String),
    /// A server request with no event id: a request id is only unique within
    /// one session, and a session can be re-initialized.
    Request(String, u64),
    /// A notification with no event id: its method and params.
    Notification(String, String),
}

/// Every key a server request is recognised by.
///
/// The shape key is always present: the same request can be delivered once on
/// the POST response stream and once on the standalone stream, and the server
/// may label only one of the two copies with an SSE event id. The event id is
/// added when the server supplies one, so a replay after a reconnect — which
/// may re-initialize the session and change the shape key — is still caught.
fn dedup_keys_for_request(
    session_id: String,
    request_id: u64,
    event_id: Option<&str>,
) -> Vec<DedupKey> {
    let mut keys = Vec::with_capacity(2);
    keys.push(DedupKey::Request(session_id, request_id));
    if let Some(id) = event_id {
        keys.push(DedupKey::Event(id.to_string()));
    }
    keys
}

/// Every key a server notification is recognised by.
///
/// A notification has no request id, so its shape is the method plus its
/// params compared as JSON text — the only identity a redelivered copy
/// carries. An SSE event id, when present, is claimed as well.
fn dedup_keys_for_notification(
    method: &str,
    params: Option<&Value>,
    event_id: Option<&str>,
) -> Vec<DedupKey> {
    let mut keys = Vec::with_capacity(2);
    keys.push(DedupKey::Notification(
        method.to_string(),
        params.map_or_else(String::new, Value::to_string),
    ));
    if let Some(id) = event_id {
        keys.push(DedupKey::Event(id.to_string()));
    }
    keys
}

/// Whether a server-to-client message is being handled or was handled
/// recently.
#[derive(Debug, Clone, Copy)]
enum DedupEntry {
    /// A handler is running right now.
    Pending,
    /// The message was handled; a redelivery must not act on it again.
    Answered,
}

/// Recent server-message keys, used to act on each message exactly once even
/// when it is redelivered after a reconnect or arrives on both the POST and
/// the standalone stream.
#[derive(Debug, Default)]
struct MessageDedup {
    inner: Mutex<DedupInner>,
}

#[derive(Debug, Default)]
struct DedupInner {
    entries: HashMap<DedupKey, (DedupEntry, Instant)>,
    order: VecDeque<DedupKey>,
}

impl MessageDedup {
    /// Claim every key for this message. Returns false for a pending or recent
    /// duplicate, in which case nothing is claimed.
    fn begin(&self, keys: &[DedupKey]) -> bool {
        let now = Instant::now();
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        while let Some(oldest) = inner.order.front() {
            let expired = inner
                .entries
                .get(oldest)
                .is_some_and(|(_, at)| now.duration_since(*at) > DEDUP_TTL);
            if !expired {
                break;
            }
            if let Some(key) = inner.order.pop_front() {
                inner.entries.remove(&key);
            }
        }

        if keys.iter().any(|key| inner.entries.contains_key(key)) {
            return false;
        }
        for key in keys {
            while inner.entries.len() >= DEDUP_CAPACITY {
                let Some(oldest) = inner.order.pop_front() else {
                    break;
                };
                inner.entries.remove(&oldest);
            }
            inner
                .entries
                .insert(key.clone(), (DedupEntry::Pending, now));
            inner.order.push_back(key.clone());
        }
        true
    }

    /// Mark a claimed message as handled.
    fn complete(&self, keys: &[DedupKey]) {
        let now = Instant::now();
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for key in keys {
            inner
                .entries
                .insert(key.clone(), (DedupEntry::Answered, now));
        }
    }

    /// Release a claim whose answer could not be delivered, so a retry can
    /// answer it.
    fn fail(&self, keys: &[DedupKey]) {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for key in keys {
            inner.entries.remove(key);
            inner.order.retain(|entry| entry != key);
        }
    }
}

/// Supplies the credential for a remote request.
///
/// It is consulted before *every* HTTP request, not once at startup: a session
/// can outlive its access token, and the provider is where a near-expiry token
/// is refreshed. Returning `None` means "send no credential"; the channel then
/// falls back to whatever static headers it was configured with, which is the
/// same behaviour as a server that has never signed in.
///
/// The method is async because a refresh is a network round trip. An
/// implementation must not hold a lock that another request needs while doing
/// unrelated work.
#[async_trait::async_trait]
pub trait TokenProvider: Send + Sync + std::fmt::Debug {
    /// The bearer token to attach, if one is available.
    async fn access_token(&self) -> Option<String>;

    /// Recover from a `401` whose bearer challenge says `invalid_token`.
    ///
    /// `rejected_token` is the token the failed request actually carried, so a
    /// provider can tell a stale 401 from one that raced with a refresh. The
    /// returned token is used for exactly one retry; `Ok(None)` means "no
    /// recovery available" and the original 401 is surfaced unchanged.
    ///
    /// The default keeps the historical behaviour for plain bearer providers:
    /// a 401 is an ordinary error.
    async fn handle_unauthorized(
        &self,
        _www_authenticate: Option<&str>,
        _rejected_token: Option<&str>,
    ) -> Result<Option<String>, String> {
        Ok(None)
    }
}

/// The configuration a remote request needs.
///
/// Cloneable and owned so the standalone GET stream can run in its own task
/// while every POST uses the same session id and token provider. Cloning does
/// not copy the credential or the session: those are resolved at request time
/// from the shared state.
#[derive(Debug, Clone)]
struct RequestContext {
    client: reqwest::Client,
    url: Url,
    headers: HeaderMap,
    /// Resolves the bearer token before each request, when installed.
    token_provider: Option<Arc<dyn TokenProvider>>,
    /// The server's session id, learned from an initialize response header.
    session_id: Arc<RwLock<Option<String>>>,
    /// The protocol revision the server negotiated in its initialize result.
    protocol_version: Arc<RwLock<Option<String>>>,
    /// Server messages already handled (or being handled) over either stream.
    dedup: Arc<MessageDedup>,
    /// The POST message endpoint announced by a legacy-SSE `endpoint` event.
    ///
    /// Always `None` for streamable HTTP, whose requests go to `url`. A
    /// `watch` channel rather than a plain lock: requests must wait for the
    /// first `endpoint` event without a poll loop, and a reconnect may replace
    /// it.
    message_url: Arc<watch::Sender<Option<Url>>>,
}

impl RequestContext {
    fn session_id(&self) -> Option<String> {
        self.session_id.read().ok().and_then(|slot| slot.clone())
    }

    /// Forget everything tied to the old session. A re-initialize negotiates
    /// both values again.
    fn clear_session(&self) {
        if let Ok(mut slot) = self.session_id.write() {
            *slot = None;
        }
        if let Ok(mut slot) = self.protocol_version.write() {
            *slot = None;
        }
    }

    /// The URL a JSON-RPC message is POSTed to.
    ///
    /// Streamable HTTP always uses the configured endpoint. Legacy SSE uses
    /// the message endpoint announced by the event stream once it is known.
    fn post_target(&self) -> Url {
        self.message_url
            .borrow()
            .clone()
            .unwrap_or_else(|| self.url.clone())
    }

    /// Remember the message endpoint announced by a legacy-SSE `endpoint`
    /// event.
    fn set_message_url(&self, url: Url) {
        self.message_url.send_replace(Some(url));
    }

    /// Forget the announced message endpoint, e.g. before reconnecting.
    fn clear_message_url(&self) {
        self.message_url.send_replace(None);
    }

    /// Wait until the legacy-SSE stream has announced its POST endpoint.
    async fn wait_for_message_url(&self) -> Result<Url, String> {
        let current = self.message_url.borrow().clone();
        if let Some(url) = current {
            return Ok(url);
        }

        let mut receiver = self.message_url.subscribe();
        let wait = async {
            loop {
                let current = receiver.borrow().clone();
                if let Some(url) = current {
                    return Ok(url);
                }
                receiver.changed().await.map_err(|_| {
                    "the MCP SSE stream ended before it announced a message endpoint".to_string()
                })?;
            }
        };

        tokio::time::timeout(LEGACY_SSE_REQUEST_TIMEOUT, wait)
            .await
            .map_err(|_| {
                format!(
                    "timed out after {}s waiting for the MCP SSE endpoint event",
                    LEGACY_SSE_REQUEST_TIMEOUT.as_secs()
                )
            })?
    }

    /// Remember a session id the server set on a response.
    fn capture_session_id(&self, headers: &HeaderMap) {
        let Some(value) = headers.get(SESSION_ID_HEADER) else {
            return;
        };
        let Ok(value) = value.to_str() else {
            tracing::warn!("MCP server sent a non-UTF-8 Mcp-Session-Id header");
            return;
        };
        let value = value.trim();
        if !value.is_empty()
            && let Ok(mut slot) = self.session_id.write()
        {
            *slot = Some(value.to_string());
        }
    }

    /// Remember the protocol revision the initialize result negotiated.
    fn capture_protocol_version(&self, result: &Value) {
        let version = result
            .get("protocolVersion")
            .and_then(Value::as_str)
            .unwrap_or(DEFAULT_PROTOCOL_VERSION)
            .trim();
        if !version.is_empty()
            && let Ok(mut slot) = self.protocol_version.write()
        {
            *slot = Some(version.to_string());
        }
    }

    fn protocol_version(&self) -> Option<String> {
        self.protocol_version
            .read()
            .ok()
            .and_then(|slot| slot.clone())
    }

    /// The headers for one request plus the bearer token that went into them.
    ///
    /// The token is returned so a 401 can name the credential the request
    /// carried. It is `None` when the provider had nothing (or there is no
    /// provider), which is also the case where a configured static
    /// `Authorization` header is left in place.
    async fn resolved_headers(&self) -> (HeaderMap, Option<String>) {
        let token = match &self.token_provider {
            Some(provider) => provider.access_token().await,
            None => None,
        };
        (self.request_headers_with_token(token.clone()), token)
    }

    /// Headers for one request with an explicit token.
    ///
    /// Used for the single retry after a refresh: it must carry the token the
    /// provider just returned, not ask the provider again (which could refresh
    /// a second time).
    fn request_headers_with_token(&self, token: Option<String>) -> HeaderMap {
        let mut headers = self.headers.clone();
        if let Some(token) = token {
            match HeaderValue::from_str(&format!("Bearer {token}")) {
                Ok(value) => {
                    headers.insert(AUTHORIZATION, value);
                }
                Err(error) => {
                    tracing::warn!("MCP OAuth token cannot be sent as an HTTP header: {error}");
                }
            }
        }
        if let Some(session_id) = self.session_id() {
            match HeaderValue::from_str(&session_id) {
                Ok(value) => {
                    headers.insert(HeaderName::from_static(SESSION_ID_HEADER), value);
                }
                Err(error) => {
                    tracing::warn!("MCP session id cannot be sent as an HTTP header: {error}");
                }
            }
        }
        if let Some(version) = self.protocol_version() {
            match HeaderValue::from_str(&version) {
                Ok(value) => {
                    headers.insert(HeaderName::from_static(PROTOCOL_VERSION_HEADER), value);
                }
                Err(error) => {
                    tracing::warn!(
                        "MCP protocol version cannot be sent as an HTTP header: {error}"
                    );
                }
            }
        }
        headers
    }

    /// Send one request, recovering once from a stale-token `401`.
    ///
    /// Recovery is attempted only for a `401` carrying
    /// `WWW-Authenticate: Bearer ... error="invalid_token"`, which is the one
    /// challenge that says the access token is stale. `insufficient_scope` and
    /// every other 401 are returned unchanged so the caller surfaces the
    /// ordinary error without spending the refresh token. A second 401 after
    /// the retry is an error; there is no loop.
    async fn send_with_recovery<F>(
        &self,
        context: &str,
        build: F,
    ) -> Result<reqwest::Response, String>
    where
        F: Fn(HeaderMap) -> reqwest::RequestBuilder,
    {
        let (headers, token) = self.resolved_headers().await;
        let response = build(headers)
            .send()
            .await
            .map_err(|error| format!("{context}: {error}"))?;

        let Some(challenge) = invalid_token_challenge(&response) else {
            return Ok(response);
        };
        let Some(provider) = &self.token_provider else {
            return Ok(response);
        };

        let token = provider
            .handle_unauthorized(Some(&challenge), token.as_deref())
            .await
            .map_err(|error| format!("{context}: {error}"))?;
        let Some(token) = token else {
            // No recovery is available; the caller reports the 401 honestly.
            return Ok(response);
        };

        let retried = build(self.request_headers_with_token(Some(token)))
            .send()
            .await
            .map_err(|error| format!("{context}: {error}"))?;
        if retried.status() == reqwest::StatusCode::UNAUTHORIZED {
            let status = retried.status();
            let body = retried.text().await.unwrap_or_default();
            return Err(format!(
                "{context}: still {status} after refreshing the access token: {body}"
            ));
        }
        Ok(retried)
    }

    /// POST one JSON-RPC message, remembering any session id the answer sets.
    async fn post<T: Serialize + Sync>(
        &self,
        body: &T,
        accept: &'static str,
    ) -> Result<reqwest::Response, String> {
        let url = self.post_target();
        let response = self
            .send_with_recovery("MCP HTTP request failed", |headers| {
                self.client
                    .post(url.clone())
                    .headers(headers)
                    .header(ACCEPT, accept)
                    .header(CONTENT_TYPE, "application/json")
                    .json(body)
            })
            .await?;
        self.capture_session_id(response.headers());
        Ok(response)
    }

    /// Answer a request the server made, over a new POST.
    async fn answer_server_request(
        &self,
        request: &JsonRpcServerRequest,
        handler: Option<&dyn InboundRequestHandler>,
    ) -> Result<(), String> {
        let answer = match handler {
            Some(handler) => {
                handler
                    .handle(&request.method, request.params.as_ref())
                    .await
            }
            None if request.method == SAMPLING_CREATE => {
                Err(sampling_disabled_error(&request.method))
            }
            None => Err(JsonRpcError {
                code: METHOD_NOT_FOUND,
                message: format!(
                    "this client has no handler for '{}'; nothing here can answer it",
                    request.method
                ),
                data: None,
            }),
        };

        let response = match answer {
            Ok(result) => JsonRpcResponse {
                jsonrpc: "2.0".to_string(),
                id: request.id,
                result: Some(result),
                error: None,
            },
            Err(error) => JsonRpcResponse {
                jsonrpc: "2.0".to_string(),
                id: request.id,
                result: None,
                error: Some(error),
            },
        };

        let context = format!("failed to answer the server's '{}' request", request.method);
        let url = self.post_target();
        let delivered = self
            .send_with_recovery(&context, |headers| {
                self.client
                    .post(url.clone())
                    .headers(headers)
                    .header(CONTENT_TYPE, "application/json")
                    .json(&response)
            })
            .await?;

        let status = delivered.status();
        if !status.is_success() {
            let body = delivered.text().await.unwrap_or_default();
            return Err(format!(
                "the server rejected the answer to '{}' with {status}: {body}",
                request.method
            ));
        }
        Ok(())
    }

    /// Answer a server request unless this exact request has already been
    /// answered (or is being answered).
    ///
    /// The same request can arrive twice — once carried by the POST response
    /// stream and once by the standalone GET stream, or again after a
    /// reconnect. It is recognised by both its `(session_id, request_id)`
    /// shape and, when the carrying SSE event has an id, that id, so a replay
    /// after a reconnect (which may re-initialize the session) is still caught.
    /// The handler is run once and the duplicate is dropped.
    async fn answer_once(
        &self,
        request: &JsonRpcServerRequest,
        handler: Option<&dyn InboundRequestHandler>,
        event_id: Option<&str>,
    ) -> Result<(), String> {
        let keys =
            dedup_keys_for_request(self.session_id().unwrap_or_default(), request.id, event_id);
        if !self.dedup.begin(&keys) {
            tracing::debug!(
                id = request.id,
                method = %request.method,
                "skipping a duplicate server request"
            );
            return Ok(());
        }

        match self.answer_server_request(request, handler).await {
            Ok(()) => {
                self.dedup.complete(&keys);
                Ok(())
            }
            Err(error) => {
                // The answer was not delivered, so a retry must be allowed to
                // try again rather than being mistaken for a duplicate.
                self.dedup.fail(&keys);
                Err(error)
            }
        }
    }

    /// Hand a notification to the session's sink unless this exact
    /// notification was already delivered.
    ///
    /// A notification has no answer, so the only harm a redelivery does is a
    /// repeated side effect (a re-discovery, a cache invalidation). It is
    /// recognised by its method and params, and by the carrying SSE event id
    /// when there is one; a redelivered notification is dropped.
    async fn dispatch_notification_once(
        &self,
        notifications: &Arc<RwLock<Option<Arc<dyn ServerNotificationHandler>>>>,
        method: &str,
        params: Option<&Value>,
        event_id: Option<&str>,
    ) {
        let keys = dedup_keys_for_notification(method, params, event_id);
        if !self.dedup.begin(&keys) {
            tracing::debug!(method, "skipping a duplicate server notification");
            return;
        }
        dispatch_notification(notifications, method, params).await;
        self.dedup.complete(&keys);
    }

    async fn send_notification(&self, notification: &JsonRpcNotification) -> Result<(), String> {
        let response = self
            .post(notification, "application/json, text/event-stream")
            .await?;
        let status = response.status();
        if status.is_success() {
            Ok(())
        } else {
            let body = response.text().await.unwrap_or_default();
            Err(format!(
                "MCP HTTP server returned {status} for a notification: {body}"
            ))
        }
    }
}

/// A remote JSON-RPC channel. Requests always use POST; responses may be a
/// single JSON document or an SSE stream containing JSON-RPC messages.
///
/// After initialization the channel also opens the transport's standalone GET
/// stream, so a server can push requests and notifications at any time rather
/// than only while it is answering a POST.
#[derive(Debug)]
pub struct HttpChannel {
    context: RequestContext,
    /// Streamable HTTP or classic SSE.
    mode: RemoteMode,
    /// The handler shared with the GET-stream task, per event.
    ///
    /// Shared rather than copied so a handler installed after the stream
    /// started (the session's UI slot is one) is seen by later messages.
    event_handler: Arc<RwLock<Option<Arc<dyn InboundRequestHandler>>>>,
    /// Notifications (`tools/list_changed`, `resources/updated`, …) from
    /// either stream, delivered to the manager so it can act on them.
    notification_handler: Arc<RwLock<Option<Arc<dyn ServerNotificationHandler>>>>,
    /// The one background GET-stream task for this server, if it is running.
    event_stream: Mutex<Option<EventStreamHandle>>,
    /// The stream's current state, readable while the task runs.
    event_state: Arc<RwLock<EventStreamState>>,
    /// Retry settings for the standalone stream.
    retry_policy: EventStreamRetryPolicy,
    /// How often a degraded stream tries one reconnect before waiting again.
    /// `None` leaves it `Degraded` until the process restarts.
    stream_probe_interval: Option<Duration>,
    /// Legacy SSE responses waiting for their JSON-RPC id on the event stream.
    pending: PendingRequests,
    /// Keeps the legacy message-endpoint watch channel open while no request
    /// is waiting on it.
    _message_url_receiver: watch::Receiver<Option<Url>>,
}

/// A running standalone-stream task together with its cancellation token.
#[derive(Debug)]
struct EventStreamHandle {
    cancel: CancellationToken,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for HttpChannel {
    fn drop(&mut self) {
        // A task cannot be awaited here, but it can be told to stop. Its
        // chunk read selects on the token, so the task exits at the next
        // boundary and drops the response body.
        self.stop_event_stream_now();
    }
}

/// The `Bearer ... error="invalid_token"` challenge on a 401, if this is one.
///
/// Only this challenge means "the access token is stale". Any other 401 —
/// `insufficient_scope`, a basic-auth challenge, or no challenge at all — is
/// left to the ordinary error path.
fn invalid_token_challenge(response: &reqwest::Response) -> Option<String> {
    if response.status() != reqwest::StatusCode::UNAUTHORIZED {
        return None;
    }
    let header = response.headers().get(WWW_AUTHENTICATE)?.to_str().ok()?;
    let challenge = crate::oauth::parse_www_authenticate(header);
    (challenge.error.as_deref() == Some("invalid_token")).then(|| header.to_string())
}

/// How one attempt at the standalone stream ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StreamEnd {
    /// The server answered 405: it has no standalone stream. Stop quietly.
    Unsupported,
    /// The server answered 404: the session expired; re-initialize once.
    SessionExpired,
    /// The inbound queue overflowed. Stop rather than buffer without bound.
    Overflow,
    /// The task was cancelled by shutdown.
    Cancelled,
    /// The stream closed normally; reconnect.
    Closed,
}

/// The outcome of one connection attempt.
#[derive(Debug)]
struct StreamAttempt {
    end: StreamEnd,
    /// Messages processed, used to reset the retry budget after progress.
    events: usize,
}

/// Make the negotiated protocol revision visible to the stream task, and
/// re-run the initialize handshake after a 404.
async fn reinitialize(
    context: &RequestContext,
    handler: Option<&dyn InboundRequestHandler>,
) -> Result<(), String> {
    let request = JsonRpcRequest {
        jsonrpc: "2.0".to_string(),
        // The request id space belongs to the channel; id 0 is never used for
        // an application request, so it cannot collide with one.
        id: 0,
        method: "initialize".to_string(),
        params: Some(serde_json::json!({
            "protocolVersion": DEFAULT_PROTOCOL_VERSION,
            "capabilities": {},
            "clientInfo": {"name": "codape", "version": "0.1.0"}
        })),
    };
    let response = context
        .post(&request, "application/json, text/event-stream")
        .await?;
    let status = response.status();
    if !status.is_success() {
        let body = response.text().await.unwrap_or_default();
        return Err(format!(
            "MCP HTTP re-initialize failed with {status}: {body}"
        ));
    }

    // The old session's dedup keys are meaningless now. The new session id is
    // captured by `post`; the protocol revision from the result.
    let notifications: Arc<RwLock<Option<Arc<dyn ServerNotificationHandler>>>> =
        Arc::new(RwLock::new(None));
    let result = finish_response(context, &notifications, response, request.id, handler).await?;
    context.capture_protocol_version(&result);

    context
        .send_notification(&JsonRpcNotification {
            jsonrpc: "2.0".to_string(),
            method: "initialized".to_string(),
            params: None,
        })
        .await
}

fn set_stream_state(state: &Arc<RwLock<EventStreamState>>, value: EventStreamState) {
    if let Ok(mut slot) = state.write() {
        *slot = value;
    }
}

/// What a standalone stream does after it enters `Degraded`.
enum ProbeOutcome {
    /// The probe wait elapsed: try one reconnect, then degrade again on a
    /// failure.
    Rearm,
    /// No probe is configured: leave the stream `Degraded`.
    Stop,
    /// Shutdown cancelled the probe wait.
    Cancelled,
}

/// Enter `Degraded` and wait one probe interval before a single reconnect.
///
/// The interval is the rate limit. A server that stays down is probed once per
/// interval rather than in a loop, so this never busy-spins. With the probe
/// disabled the state is entered only by the caller's `Stop` result.
async fn degrade_and_rearm(
    state: &Arc<RwLock<EventStreamState>>,
    probe_interval: Option<Duration>,
    cancel: &CancellationToken,
) -> ProbeOutcome {
    let Some(interval) = probe_interval else {
        return ProbeOutcome::Stop;
    };

    // Make the degradation observable for the whole wait, not just an instant:
    // a reader (the session, `/mcp`, a test) can see that the stream is down.
    set_stream_state(state, EventStreamState::Degraded);
    tokio::select! {
        () = cancel.cancelled() => ProbeOutcome::Cancelled,
        () = tokio::time::sleep(interval) => ProbeOutcome::Rearm,
    }
}

/// Drain every complete SSE event from `buffer`, leaving any partial one.
///
/// An event ends at a blank line; the three line-ending spellings the SSE
/// grammar allows are all accepted. Separators are found on the raw bytes, so
/// one split across two chunks is still recognised once the rest arrives.
fn take_events(buffer: &mut Vec<u8>) -> Vec<String> {
    let mut events = Vec::new();
    while let Some((index, separator_len)) = find_event_boundary(buffer.as_slice()) {
        events.push(String::from_utf8_lossy(&buffer[..index]).into_owned());
        buffer.drain(..index + separator_len);
    }
    events
}

/// Find the earliest `\n\n`, `\r\n\r\n`, or `\r\r` in `bytes`.
fn find_event_boundary(bytes: &[u8]) -> Option<(usize, usize)> {
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'\r' && bytes[index..].starts_with(b"\r\n\r\n") {
            return Some((index, 4));
        }
        if bytes[index] == b'\n' && bytes[index..].starts_with(b"\n\n") {
            return Some((index, 2));
        }
        if bytes[index] == b'\r' && bytes[index..].starts_with(b"\r\r") {
            return Some((index, 2));
        }
        index += 1;
    }
    None
}

/// The `id:` field of one SSE event, if it has one.
///
/// The id is what a reconnect sends back as `Last-Event-ID` so the server can
/// resume after the last message the client actually processed.
fn sse_event_id(event: &str) -> Option<String> {
    for line in event.split(['\n', '\r']) {
        let Some(rest) = line.strip_prefix("id:") else {
            continue;
        };
        let id = rest.strip_prefix(' ').unwrap_or(rest).trim();
        if !id.is_empty() {
            return Some(id.to_string());
        }
    }
    None
}

/// The `event:` field of one SSE event, if it has one.
fn sse_event_type(event: &str) -> Option<String> {
    for line in event.split(['\n', '\r']) {
        let Some(rest) = line.strip_prefix("event:") else {
            continue;
        };
        let event_type = rest.strip_prefix(' ').unwrap_or(rest).trim();
        if !event_type.is_empty() {
            return Some(event_type.to_string());
        }
    }
    None
}

/// The `data:` payload of one SSE event, with multi-line data joined by `\n`.
fn sse_event_data(event: &str) -> Option<String> {
    let mut data = Vec::new();
    for line in event.split(['\n', '\r']) {
        let Some(rest) = line.strip_prefix("data:") else {
            continue;
        };
        data.push(rest.strip_prefix(' ').unwrap_or(rest));
    }

    if data.is_empty() {
        None
    } else {
        Some(data.join("\n"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn events(body: &str) -> Vec<String> {
        let mut buffer = body.as_bytes().to_vec();
        let events = take_events(&mut buffer);
        assert!(buffer.is_empty(), "left a partial event: {buffer:?}");
        events
    }

    #[test]
    fn splits_sse_events_and_keeps_the_data_payload() {
        let body = concat!(
            "event: message\n",
            "data: {\"jsonrpc\":\"2.0\",\"id\":7,\"result\":{\"tools\":[]}}\n\n",
            "data: [DONE]\n\n"
        );
        let events = events(body);
        assert_eq!(events.len(), 2);
        assert_eq!(
            sse_event_data(&events[0]).as_deref(),
            Some(r#"{"jsonrpc":"2.0","id":7,"result":{"tools":[]}}"#)
        );
        assert_eq!(sse_event_data(&events[1]).as_deref(), Some("[DONE]"));
    }

    #[test]
    fn joins_multiline_data_and_accepts_other_line_endings() {
        let body = concat!(
            "data: {\"jsonrpc\":\"2.0\",\"method\":\"notifications/message\"}\r\n\r\n",
            "data: {\"jsonrpc\":\"2.0\",\"id\":9,\r\n",
            "data: \"result\":{\"ok\":true}}\r\r"
        );
        let events = events(body);
        assert_eq!(events.len(), 2);
        assert_eq!(
            sse_event_data(&events[1]).as_deref(),
            Some("{\"jsonrpc\":\"2.0\",\"id\":9,\n\"result\":{\"ok\":true}}")
        );
    }

    #[test]
    fn a_partial_event_stays_in_the_buffer_for_the_next_chunk() {
        let mut buffer = b"data: {\"jsonrpc\":\"2.0\",\"id\":1,".to_vec();
        assert!(take_events(&mut buffer).is_empty());
        buffer.extend_from_slice(b"\"result\":{}}\n\n");
        let events = take_events(&mut buffer);
        assert_eq!(events.len(), 1);
        assert_eq!(
            sse_event_data(&events[0]).as_deref(),
            Some("{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{}}")
        );
    }

    #[test]
    fn a_multibyte_character_split_across_chunks_is_not_corrupted() {
        // "é" is two bytes; split them the way the network can.
        let mut buffer = b"data: {\"text\":\"caf".to_vec();
        buffer.push(0xC3);
        assert!(take_events(&mut buffer).is_empty());
        buffer.extend_from_slice(b"\xA9\"}\n\n");
        let events = take_events(&mut buffer);
        assert_eq!(events.len(), 1);
        assert_eq!(
            sse_event_data(&events[0]).as_deref(),
            Some("{\"text\":\"café\"}")
        );
    }

    #[test]
    fn rejects_invalid_urls_and_headers() {
        assert!(HttpChannel::new("file:///tmp/mcp", HashMap::new()).is_err());
        let headers = HashMap::from([("bad header".into(), "value".into())]);
        assert!(HttpChannel::new("http://localhost/mcp", headers).is_err());
    }
}
