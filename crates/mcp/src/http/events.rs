//! Reading an MCP HTTP event stream, in both the current and legacy
//! transports, and routing what arrives.

use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::Value;
use std::sync::{Mutex, RwLock};

use super::{
    ACCEPT, CONTENT_TYPE, CancellationToken, EVENT_STREAM_ACCEPT, EventStreamRetryPolicy,
    EventStreamState, HeaderName, HeaderValue, INBOUND_QUEUE_CAPACITY, InboundRequestHandler,
    JsonRpcResponse, JsonRpcServerRequest, LAST_EVENT_ID_HEADER, MAX_SSE_EVENT_BYTES,
    PendingRequests, ProbeOutcome, RequestContext, ServerNotificationHandler, StreamAttempt,
    StreamEnd, degrade_and_rearm, reinitialize, set_stream_state, sse_event_data, sse_event_id,
    sse_event_type, take_events,
};

/// Keep the standalone GET stream open, reconnecting with bounded backoff.
///
/// `Last-Event-ID` resumes from the last event that was processed. A 405 is
/// not an error — it is how a server says the optional stream is unavailable —
/// so it stops the task instead of retrying. A 404 means the session expired:
/// the id is cleared, the handshake runs once more, and the stream reconnects.
/// Exhausting the retry budget enters `Degraded`. With a probe interval
/// configured (see [`MCP_STREAM_PROBE_ENV`]) the task then waits that interval
/// and makes one reconnect, repeating slowly; an interval of `0` leaves the
/// stream `Degraded` until it is restarted.
pub(super) async fn run_event_stream(
    context: RequestContext,
    handler: Arc<RwLock<Option<Arc<dyn InboundRequestHandler>>>>,
    notifications: Arc<RwLock<Option<Arc<dyn ServerNotificationHandler>>>>,
    policy: EventStreamRetryPolicy,
    probe_interval: Option<Duration>,
    cancel: CancellationToken,
    state: Arc<RwLock<EventStreamState>>,
) -> EventStreamState {
    let last_event_id = Arc::new(Mutex::new(None::<String>));
    let mut failures = 0_usize;
    let mut last_progress = Instant::now();
    let mut reinitialized = false;

    loop {
        if cancel.is_cancelled() {
            return EventStreamState::Stopped;
        }
        set_stream_state(&state, EventStreamState::Starting);

        let attempt = read_event_stream_once(
            &context,
            &handler,
            &notifications,
            &last_event_id,
            &cancel,
            &state,
        )
        .await;

        match attempt {
            Err(error) => {
                tracing::warn!(url = %context.url, "MCP GET stream failed: {error}");
            }
            Ok(attempt) => match attempt.end {
                StreamEnd::Cancelled => return EventStreamState::Stopped,
                StreamEnd::Unsupported => {
                    tracing::debug!(
                        url = %context.url,
                        "MCP server does not support a standalone GET stream (405); continuing without it"
                    );
                    return EventStreamState::Unsupported;
                }
                StreamEnd::Overflow => {
                    tracing::warn!(
                        url = %context.url,
                        "the MCP GET stream's inbound queue overflowed; closing it rather than buffering without bound"
                    );
                    match degrade_and_rearm(&state, probe_interval, &cancel).await {
                        ProbeOutcome::Cancelled => return EventStreamState::Stopped,
                        ProbeOutcome::Stop => return EventStreamState::Degraded,
                        ProbeOutcome::Rearm => {
                            failures = policy.max_attempts.saturating_sub(1);
                            last_progress = Instant::now();
                            reinitialized = false;
                            continue;
                        }
                    }
                }
                StreamEnd::SessionExpired => {
                    if reinitialized {
                        tracing::warn!(
                            url = %context.url,
                            "the MCP session expired again after re-initializing; giving up on the GET stream"
                        );
                        match degrade_and_rearm(&state, probe_interval, &cancel).await {
                            ProbeOutcome::Cancelled => return EventStreamState::Stopped,
                            ProbeOutcome::Stop => return EventStreamState::Degraded,
                            ProbeOutcome::Rearm => {
                                failures = policy.max_attempts.saturating_sub(1);
                                last_progress = Instant::now();
                                reinitialized = false;
                                continue;
                            }
                        }
                    }
                    tracing::debug!(
                        url = %context.url,
                        "the MCP session expired; clearing it and re-initializing once"
                    );
                    context.clear_session();
                    let inbound = handler
                        .read()
                        .ok()
                        .and_then(|slot| slot.as_ref().map(Arc::clone));
                    match reinitialize(&context, inbound.as_deref()).await {
                        Ok(()) => {
                            reinitialized = true;
                            failures = 0;
                            last_progress = Instant::now();
                            continue;
                        }
                        Err(error) => {
                            tracing::warn!(
                                url = %context.url,
                                "re-initializing the MCP session failed: {error}"
                            );
                            match degrade_and_rearm(&state, probe_interval, &cancel).await {
                                ProbeOutcome::Cancelled => return EventStreamState::Stopped,
                                ProbeOutcome::Stop => return EventStreamState::Degraded,
                                ProbeOutcome::Rearm => {
                                    failures = policy.max_attempts.saturating_sub(1);
                                    last_progress = Instant::now();
                                    reinitialized = false;
                                    continue;
                                }
                            }
                        }
                    }
                }
                StreamEnd::Closed => {
                    tracing::debug!(
                        url = %context.url,
                        last_event_id = ?last_event_id.lock().ok().and_then(|id| id.clone()),
                        "MCP server's GET stream closed; reconnecting"
                    );
                    if attempt.events > 0 {
                        failures = 0;
                        last_progress = Instant::now();
                        // Progress resets the one-shot session recovery: a
                        // later expiry is a new event, not a loop.
                        reinitialized = false;
                    }
                }
            },
        }

        failures += 1;
        if failures >= policy.max_attempts || last_progress.elapsed() >= policy.max_duration {
            tracing::warn!(
                url = %context.url,
                failures,
                probe_interval = ?probe_interval,
                "the MCP GET stream is degraded"
            );
            match degrade_and_rearm(&state, probe_interval, &cancel).await {
                ProbeOutcome::Cancelled => return EventStreamState::Stopped,
                ProbeOutcome::Stop => return EventStreamState::Degraded,
                ProbeOutcome::Rearm => {
                    // One reconnect per probe: a failure lands on the cap
                    // again instead of spending a full retry budget.
                    failures = policy.max_attempts.saturating_sub(1);
                    last_progress = Instant::now();
                    reinitialized = false;
                    continue;
                }
            }
        }

        let delay = jittered_delay(backoff_delay(&policy, failures));
        tokio::select! {
            () = cancel.cancelled() => return EventStreamState::Stopped,
            () = tokio::time::sleep(delay) => {}
        }
    }
}

/// Keep a classic MCP SSE event stream open, reconnecting with bounded
/// backoff.
///
/// Unlike the streamable transport's optional standalone stream, this GET
/// stream *is* the transport: it announces the POST message endpoint and
/// carries every response. A 405 means the configured endpoint does not speak
/// SSE, so the stream stops permanently and requests fail loudly instead of
/// silently behaving like streamable HTTP.
pub(super) async fn run_legacy_event_stream(
    context: RequestContext,
    handler: Arc<RwLock<Option<Arc<dyn InboundRequestHandler>>>>,
    notifications: Arc<RwLock<Option<Arc<dyn ServerNotificationHandler>>>>,
    pending: PendingRequests,
    policy: EventStreamRetryPolicy,
    probe_interval: Option<Duration>,
    cancel: CancellationToken,
    state: Arc<RwLock<EventStreamState>>,
) -> EventStreamState {
    let mut failures = 0_usize;
    let mut last_progress = Instant::now();

    loop {
        if cancel.is_cancelled() {
            return EventStreamState::Stopped;
        }
        set_stream_state(&state, EventStreamState::Starting);

        let attempt = read_legacy_event_stream_once(
            &context,
            &handler,
            &notifications,
            &pending,
            &cancel,
            &state,
        )
        .await;

        match attempt {
            Err(error) => {
                tracing::warn!(url = %context.url, "MCP SSE stream failed: {error}");
            }
            Ok(attempt) => match attempt.end {
                StreamEnd::Cancelled => return EventStreamState::Stopped,
                StreamEnd::Unsupported => {
                    tracing::warn!(
                        url = %context.url,
                        "the configured MCP endpoint answered 405 to the SSE GET; the legacy SSE transport cannot be used"
                    );
                    return EventStreamState::Unsupported;
                }
                StreamEnd::Overflow => {
                    tracing::warn!(
                        url = %context.url,
                        "the MCP SSE inbound queue overflowed; closing it rather than buffering without bound"
                    );
                    match degrade_and_rearm(&state, probe_interval, &cancel).await {
                        ProbeOutcome::Cancelled => return EventStreamState::Stopped,
                        ProbeOutcome::Stop => return EventStreamState::Degraded,
                        ProbeOutcome::Rearm => {
                            failures = policy.max_attempts.saturating_sub(1);
                            last_progress = Instant::now();
                            continue;
                        }
                    }
                }
                StreamEnd::SessionExpired => {
                    // The legacy reader does not use this: a 404 to the GET is
                    // an ordinary failed attempt, bounded by the retry policy.
                }
                StreamEnd::Closed => {
                    tracing::debug!(
                        url = %context.url,
                        "MCP SSE stream closed; reconnecting"
                    );
                    if attempt.events > 0 {
                        failures = 0;
                        last_progress = Instant::now();
                    }
                }
            },
        }

        failures += 1;
        if failures >= policy.max_attempts || last_progress.elapsed() >= policy.max_duration {
            tracing::warn!(
                url = %context.url,
                failures,
                probe_interval = ?probe_interval,
                "the MCP SSE stream is degraded"
            );
            match degrade_and_rearm(&state, probe_interval, &cancel).await {
                ProbeOutcome::Cancelled => return EventStreamState::Stopped,
                ProbeOutcome::Stop => return EventStreamState::Degraded,
                ProbeOutcome::Rearm => {
                    // One reconnect per probe: a failure lands on the cap
                    // again instead of spending a full retry budget.
                    failures = policy.max_attempts.saturating_sub(1);
                    last_progress = Instant::now();
                    continue;
                }
            }
        }

        let delay = jittered_delay(backoff_delay(&policy, failures));
        tokio::select! {
            () = cancel.cancelled() => return EventStreamState::Stopped,
            () = tokio::time::sleep(delay) => {}
        }
    }
}

/// Read one connection to the classic SSE stream until it ends.
async fn read_legacy_event_stream_once(
    context: &RequestContext,
    handler: &Arc<RwLock<Option<Arc<dyn InboundRequestHandler>>>>,
    notifications: &Arc<RwLock<Option<Arc<dyn ServerNotificationHandler>>>>,
    pending: &PendingRequests,
    cancel: &CancellationToken,
    state: &Arc<RwLock<EventStreamState>>,
) -> Result<StreamAttempt, String> {
    // The endpoint event names the current session's message URL. Forget the
    // previous one so a request cannot POST to a session that is gone.
    context.clear_message_url();

    let accept = HeaderValue::from_static(EVENT_STREAM_ACCEPT);
    let response = tokio::select! {
        () = cancel.cancelled() => {
            return Ok(StreamAttempt { end: StreamEnd::Cancelled, events: 0 });
        }
        response = context.send_with_recovery(
            "connecting to the MCP SSE stream failed",
            |mut headers| {
                headers.insert(ACCEPT, accept.clone());
                context.client.get(context.url.clone()).headers(headers)
            },
        ) => response?,
    };

    let status = response.status();
    if status == reqwest::StatusCode::METHOD_NOT_ALLOWED {
        return Ok(StreamAttempt {
            end: StreamEnd::Unsupported,
            events: 0,
        });
    }
    if !status.is_success() {
        return Err(format!("the MCP SSE GET stream returned {status}"));
    }
    set_stream_state(state, EventStreamState::Active);

    // `(event type, data)` pairs; the worker learns the endpoint URL and
    // routes messages without blocking the socket read while a person answers
    // an elicitation.
    let (tx, mut rx) = tokio::sync::mpsc::channel::<(String, String)>(INBOUND_QUEUE_CAPACITY);
    let worker_context = context.clone();
    let worker_handler = Arc::clone(handler);
    let worker_notifications = Arc::clone(notifications);
    let worker_pending = Arc::clone(pending);
    let worker = tokio::spawn(async move {
        let mut processed = 0_usize;
        while let Some((event_type, data)) = rx.recv().await {
            if process_legacy_event(
                &worker_context,
                &worker_handler,
                &worker_notifications,
                &worker_pending,
                &event_type,
                &data,
            )
            .await
            {
                processed += 1;
            }
        }
        processed
    });

    let mut response = response;
    let mut buffer = Vec::new();
    let mut overflow = false;

    'read: loop {
        let events = take_events(&mut buffer);
        for event in events {
            let Some(data) = sse_event_data(&event) else {
                continue;
            };
            let event_type = sse_event_type(&event).unwrap_or_default();
            if tx.try_send((event_type, data)).is_err() {
                overflow = true;
                break 'read;
            }
        }

        match tokio::select! {
            () = cancel.cancelled() => {
                drop(tx);
                worker.abort();
                return Ok(StreamAttempt { end: StreamEnd::Cancelled, events: 0 });
            }
            chunk = response.chunk() => chunk,
        } {
            Ok(Some(chunk)) => {
                buffer.extend_from_slice(&chunk);
                if buffer.len() > MAX_SSE_EVENT_BYTES {
                    tracing::warn!(
                        url = %context.url,
                        "an MCP SSE event exceeded the size limit; closing the stream"
                    );
                    overflow = true;
                    break;
                }
            }
            Ok(None) => break,
            Err(error) => {
                drop(tx);
                worker.abort();
                return Err(format!("reading the MCP SSE stream failed: {error}"));
            }
        }
    }

    // The final event may not have its terminating blank line before the
    // connection closed.
    if !overflow && !buffer.is_empty() {
        let event = String::from_utf8_lossy(&buffer).into_owned();
        if let Some(data) = sse_event_data(&event) {
            let event_type = sse_event_type(&event).unwrap_or_default();
            if tx.try_send((event_type, data)).is_err() {
                overflow = true;
            }
        }
    }
    drop(tx);

    if overflow {
        worker.abort();
        return Ok(StreamAttempt {
            end: StreamEnd::Overflow,
            events: 0,
        });
    }

    let events = worker.await.unwrap_or(0);
    Ok(StreamAttempt {
        end: StreamEnd::Closed,
        events,
    })
}

/// Route one legacy-SSE event: learn the message endpoint, or dispatch the
/// JSON-RPC message it carries.
async fn process_legacy_event(
    context: &RequestContext,
    handler: &Arc<RwLock<Option<Arc<dyn InboundRequestHandler>>>>,
    notifications: &Arc<RwLock<Option<Arc<dyn ServerNotificationHandler>>>>,
    pending: &PendingRequests,
    event_type: &str,
    data: &str,
) -> bool {
    if event_type == "endpoint" {
        let endpoint = data.trim();
        if endpoint.is_empty() {
            return false;
        }
        match context.url.join(endpoint) {
            Ok(url) => {
                tracing::debug!(endpoint = %url, "MCP SSE server announced its message endpoint");
                context.set_message_url(url);
                true
            }
            Err(error) => {
                tracing::warn!("the MCP SSE endpoint event named an invalid URL: {error}");
                false
            }
        }
    } else if event_type.is_empty() || event_type == "message" {
        process_legacy_message(context, handler, notifications, pending, data).await
    } else {
        // Unknown event types are allowed by SSE; ignore them rather than
        // failing a stream that may still carry the messages we need.
        tracing::debug!(event_type, "ignoring an unknown MCP SSE event type");
        false
    }
}

/// Route one JSON-RPC message delivered over the classic SSE stream.
async fn process_legacy_message(
    context: &RequestContext,
    handler: &Arc<RwLock<Option<Arc<dyn InboundRequestHandler>>>>,
    notifications: &Arc<RwLock<Option<Arc<dyn ServerNotificationHandler>>>>,
    pending: &PendingRequests,
    data: &str,
) -> bool {
    if data.trim().is_empty() || data.trim() == "[DONE]" {
        return false;
    }

    // Keep-alives and other non-JSON payloads are skipped.
    let Ok(value) = serde_json::from_str::<Value>(data) else {
        return false;
    };

    let has_method = value.get("method").is_some();
    let has_id = value.get("id").is_some();

    match (has_method, has_id) {
        // A request from the server, answered over the message endpoint.
        (true, true) => match serde_json::from_value::<JsonRpcServerRequest>(value.clone()) {
            Ok(request) => {
                let handler = handler
                    .read()
                    .ok()
                    .and_then(|slot| slot.as_ref().map(Arc::clone));
                if let Err(error) = context
                    .answer_once(&request, handler.as_deref(), None)
                    .await
                {
                    tracing::warn!(
                        method = %request.method,
                        "could not answer a request from the MCP SSE stream: {error}"
                    );
                }
            }
            Err(error) => {
                tracing::warn!("failed to parse a server request from the MCP SSE stream: {error}");
            }
        },
        // A notification, which may invalidate discovery or cached resources.
        (true, false) => {
            let method = value.get("method").and_then(Value::as_str).unwrap_or("");
            context
                .dispatch_notification_once(notifications, method, value.get("params"), None)
                .await;
        }
        // A response: hand it to the request waiting on that id.
        (false, true) => {
            let response: JsonRpcResponse = match serde_json::from_value(value.clone()) {
                Ok(response) => response,
                Err(error) => {
                    tracing::warn!("failed to parse a response from the MCP SSE stream: {error}");
                    return false;
                }
            };
            let waiter = pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(&response.id);
            if let Some(sender) = waiter {
                let outcome = match response.error {
                    Some(error) => Err(format!(
                        "JSON-RPC error (code {}): {}",
                        error.code, error.message
                    )),
                    None => Ok(response.result.unwrap_or(Value::Null)),
                };
                let _ = sender.send(outcome);
            } else {
                tracing::debug!(
                    id = response.id,
                    "a response arrived on the MCP SSE stream with no request waiting on it"
                );
            }
        }
        (false, false) => {
            tracing::warn!(
                message = %value,
                "a message on the MCP SSE stream is neither a response nor a request"
            );
        }
    }

    true
}

/// The exponential part of the retry delay, capped by the policy.
fn backoff_delay(policy: &EventStreamRetryPolicy, failures: usize) -> Duration {
    // Capped at 16 above, so the conversion cannot truncate anything.
    let shift = u32::try_from(failures.saturating_sub(1).min(16)).unwrap_or(16);
    policy
        .base_delay
        .saturating_mul(1_u32 << shift)
        .min(policy.max_delay)
}

/// Add up to 25% jitter so reconnecting clients do not synchronize.
fn jittered_delay(base: Duration) -> Duration {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| u64::from(elapsed.subsec_nanos()));
    // A duration too long for `u64` milliseconds is unreachable in practice;
    // saturate instead of truncating.
    let jitter = (u64::try_from(base.as_millis()).unwrap_or(u64::MAX) / 4).max(1);
    base + Duration::from_millis(nanos % jitter)
}

/// Read one connection to the standalone stream until it ends.
async fn read_event_stream_once(
    context: &RequestContext,
    handler: &Arc<RwLock<Option<Arc<dyn InboundRequestHandler>>>>,
    notifications: &Arc<RwLock<Option<Arc<dyn ServerNotificationHandler>>>>,
    last_event_id: &Arc<Mutex<Option<String>>>,
    cancel: &CancellationToken,
    state: &Arc<RwLock<EventStreamState>>,
) -> Result<StreamAttempt, String> {
    let accept = HeaderValue::from_static(EVENT_STREAM_ACCEPT);
    let resume_from = last_event_id.lock().ok().and_then(|slot| slot.clone());
    let resume_value = resume_from
        .as_deref()
        .and_then(|id| match HeaderValue::from_str(id) {
            Ok(value) => Some(value),
            Err(error) => {
                tracing::warn!("MCP Last-Event-ID cannot be sent as an HTTP header: {error}");
                None
            }
        });

    let response = tokio::select! {
        () = cancel.cancelled() => {
            return Ok(StreamAttempt { end: StreamEnd::Cancelled, events: 0 });
        }
        response = context.send_with_recovery(
            "connecting to the GET stream failed",
            |mut headers| {
                headers.insert(ACCEPT, accept.clone());
                if let Some(value) = &resume_value {
                    headers.insert(
                        HeaderName::from_static(LAST_EVENT_ID_HEADER),
                        value.clone(),
                    );
                }
                context.client.get(context.url.clone()).headers(headers)
            },
        ) => response?,
    };

    let status = response.status();
    if status == reqwest::StatusCode::METHOD_NOT_ALLOWED {
        return Ok(StreamAttempt {
            end: StreamEnd::Unsupported,
            events: 0,
        });
    }
    if status == reqwest::StatusCode::NOT_FOUND {
        return Ok(StreamAttempt {
            end: StreamEnd::SessionExpired,
            events: 0,
        });
    }
    if !status.is_success() {
        return Err(format!("the GET stream returned {status}"));
    }
    set_stream_state(state, EventStreamState::Active);

    // A bounded inbound queue: a server that pushes messages faster than the
    // handler can process them makes the stream close (and degrade) instead of
    // growing an in-memory buffer without limit.
    let (tx, mut rx) =
        tokio::sync::mpsc::channel::<(String, Option<String>)>(INBOUND_QUEUE_CAPACITY);
    let worker_context = context.clone();
    let worker_handler = Arc::clone(handler);
    let worker_notifications = Arc::clone(notifications);
    let worker_last_id = Arc::clone(last_event_id);
    let worker = tokio::spawn(async move {
        let mut processed = 0_usize;
        while let Some((event, event_id)) = rx.recv().await {
            let handled = process_stream_event(
                &worker_context,
                &worker_handler,
                &worker_notifications,
                &event,
            )
            .await;
            if handled {
                processed += 1;
                // The resume point is the last event actually processed, not
                // merely the last one read: an event the worker could not
                // handle (a keep-alive, an unparseable payload) must not move
                // `Last-Event-ID` past it, or a reconnect could skip it.
                if let Some(id) = event_id
                    && let Ok(mut slot) = worker_last_id.lock()
                {
                    *slot = Some(id);
                }
            }
        }
        processed
    });

    let mut response = response;
    let mut buffer = Vec::new();
    let mut overflow = false;

    'read: loop {
        let events = take_events(&mut buffer);
        for event in events {
            let event_id = sse_event_id(&event);
            if tx.try_send((event, event_id)).is_err() {
                overflow = true;
                break 'read;
            }
        }

        match tokio::select! {
            () = cancel.cancelled() => {
                drop(tx);
                worker.abort();
                return Ok(StreamAttempt { end: StreamEnd::Cancelled, events: 0 });
            }
            chunk = response.chunk() => chunk,
        } {
            Ok(Some(chunk)) => {
                buffer.extend_from_slice(&chunk);
                if buffer.len() > MAX_SSE_EVENT_BYTES {
                    tracing::warn!(
                        url = %context.url,
                        "an MCP SSE event exceeded the size limit; closing the stream"
                    );
                    overflow = true;
                    break;
                }
            }
            Ok(None) => break,
            Err(error) => {
                drop(tx);
                worker.abort();
                return Err(format!("reading the GET stream failed: {error}"));
            }
        }
    }

    // The final event may not have its terminating blank line before the
    // connection closed.
    if !overflow && !buffer.is_empty() {
        let event = String::from_utf8_lossy(&buffer).into_owned();
        let event_id = sse_event_id(&event);
        if tx.try_send((event, event_id)).is_err() {
            overflow = true;
        }
    }
    drop(tx);

    if overflow {
        worker.abort();
        return Ok(StreamAttempt {
            end: StreamEnd::Overflow,
            events: 0,
        });
    }

    let events = worker.await.unwrap_or(0);
    Ok(StreamAttempt {
        end: StreamEnd::Closed,
        events,
    })
}

/// Route one event from the standalone stream.
///
/// Server requests are answered over a POST (with the session id attached by
/// [`RequestContext`]); notifications are logged. Responses have no requester
/// on this stream, so they are only noted. The event id, when the server
/// assigned one, is the dedup key, so a replay after a reconnect is recognised
/// as the same message.
async fn process_stream_event(
    context: &RequestContext,
    handler: &Arc<RwLock<Option<Arc<dyn InboundRequestHandler>>>>,
    notifications: &Arc<RwLock<Option<Arc<dyn ServerNotificationHandler>>>>,
    event: &str,
) -> bool {
    let Some(data) = sse_event_data(event) else {
        return false;
    };
    if data.trim().is_empty() || data.trim() == "[DONE]" {
        return false;
    }

    // Keep-alives and other non-JSON payloads are skipped, as on a response
    // stream.
    let Ok(value) = serde_json::from_str::<Value>(&data) else {
        return false;
    };

    let event_id = sse_event_id(event);
    let event_id = event_id.as_deref();
    let has_method = value.get("method").is_some();
    let has_id = value.get("id").is_some();

    match (has_method, has_id) {
        (true, true) => match serde_json::from_value::<JsonRpcServerRequest>(value.clone()) {
            Ok(request) => {
                // Clone the handler out of the lock before awaiting: the
                // handler prompts a person, and holding the lock across that
                // would block a later install.
                let handler = handler
                    .read()
                    .ok()
                    .and_then(|slot| slot.as_ref().map(Arc::clone));
                if let Err(error) = context
                    .answer_once(&request, handler.as_deref(), event_id)
                    .await
                {
                    tracing::warn!(
                        method = %request.method,
                        "could not answer a request from the GET stream: {error}"
                    );
                }
            }
            Err(error) => {
                tracing::warn!("failed to parse a server request from the GET stream: {error}");
            }
        },
        // A notification: no answer is expected, but it can trigger a
        // re-discovery or invalidate a cached resource.
        (true, false) => {
            let method = value.get("method").and_then(Value::as_str).unwrap_or("");
            context
                .dispatch_notification_once(notifications, method, value.get("params"), event_id)
                .await;
        }
        // A response with no request waiting on this stream.
        (false, true) => {
            tracing::debug!(
                message = %value,
                "a response arrived on the GET stream with no request waiting on it"
            );
        }
        (false, false) => {
            tracing::warn!(
                message = %value,
                "a message on the GET stream is neither a response nor a request"
            );
        }
    }

    // The caller records the resume point only after this returns, so a
    // reconnect cannot skip a message that was not handled. A deduplicated
    // redelivery still returns true: it was handled, just not acted on again.
    true
}

/// Hand a notification to the session's sink, or log it when there is none.
pub(super) async fn dispatch_notification(
    notifications: &Arc<RwLock<Option<Arc<dyn ServerNotificationHandler>>>>,
    method: &str,
    params: Option<&Value>,
) {
    let handler = notifications
        .read()
        .ok()
        .and_then(|slot| slot.as_ref().map(Arc::clone));
    if let Some(handler) = handler {
        handler.handle_notification(method, params).await;
    } else {
        tracing::debug!(
            method,
            "notification from the server (no notification handler installed)"
        );
    }
}

/// Read the response to one request, which may be JSON or SSE.
pub(super) async fn finish_response(
    context: &RequestContext,
    notifications: &Arc<RwLock<Option<Arc<dyn ServerNotificationHandler>>>>,
    response: reqwest::Response,
    expected_id: u64,
    handler: Option<&dyn InboundRequestHandler>,
) -> Result<Value, String> {
    let content_type = response
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("application/json")
        .to_string();

    if content_type.contains("text/event-stream") {
        return read_sse_response(context, notifications, response, expected_id, handler).await;
    }

    let body = response
        .text()
        .await
        .map_err(|error| format!("failed to read MCP HTTP response: {error}"))?;
    if body.trim().is_empty() {
        return Err(format!(
            "MCP HTTP server returned an empty response to request {expected_id}"
        ));
    }

    let value: Value = serde_json::from_str(&body)
        .map_err(|error| format!("failed to parse MCP HTTP response: {error}"))?;
    route_message(context, notifications, &value, expected_id, handler)
        .await?
        .ok_or_else(|| {
            format!("MCP HTTP response to request {expected_id} contained no response to it")
        })
}

/// Read an SSE response stream, answering server requests as they arrive.
///
/// Read incrementally rather than buffering the whole body: a server that
/// asks a question mid-stream may hold its own response until the answer
/// arrives, so waiting for the end of the body would deadlock.
async fn read_sse_response(
    context: &RequestContext,
    notifications: &Arc<RwLock<Option<Arc<dyn ServerNotificationHandler>>>>,
    mut response: reqwest::Response,
    expected_id: u64,
    handler: Option<&dyn InboundRequestHandler>,
) -> Result<Value, String> {
    // Bytes, not `String`: a network chunk may split a multi-byte UTF-8
    // character, and decoding each chunk on its own would replace half of
    // it with U+FFFD. Event boundaries are ASCII, so a complete event is
    // always valid UTF-8 and the partial tail can stay undecoded.
    let mut buffer = Vec::new();

    loop {
        for event in take_events(&mut buffer) {
            if let Some(result) =
                route_sse_event(context, notifications, &event, expected_id, handler).await?
            {
                return Ok(result);
            }
        }

        match response.chunk().await {
            Ok(Some(chunk)) => {
                buffer.extend_from_slice(&chunk);
                if buffer.len() > MAX_SSE_EVENT_BYTES {
                    return Err("an MCP SSE response event exceeded the size limit".to_string());
                }
            }
            Ok(None) => break,
            Err(error) => return Err(format!("failed to read MCP SSE response: {error}")),
        }
    }

    // A stream may end without the blank line that terminates its last
    // event; the data that arrived is still a message.
    if !buffer.is_empty() {
        let event = String::from_utf8_lossy(&buffer).into_owned();
        buffer.clear();
        if let Some(result) =
            route_sse_event(context, notifications, &event, expected_id, handler).await?
        {
            return Ok(result);
        }
    }

    Err(format!(
        "SSE stream ended before a response to request {expected_id}"
    ))
}

/// Parse one SSE event and route the JSON-RPC message it carries.
async fn route_sse_event(
    context: &RequestContext,
    notifications: &Arc<RwLock<Option<Arc<dyn ServerNotificationHandler>>>>,
    event: &str,
    expected_id: u64,
    handler: Option<&dyn InboundRequestHandler>,
) -> Result<Option<Value>, String> {
    let Some(data) = sse_event_data(event) else {
        return Ok(None);
    };
    if data.trim() == "[DONE]" {
        return Ok(None);
    }

    // Not every SSE `data:` field is a JSON-RPC message (servers may send
    // keep-alives); skip what does not parse rather than failing the call.
    let value: Value = match serde_json::from_str(&data) {
        Ok(value) => value,
        Err(_) => return Ok(None),
    };
    route_message(context, notifications, &value, expected_id, handler).await
}

/// Tell a response, a notification, and a server request apart by shape.
///
/// Returns `Some(result)` only when the response to `expected_id` arrives.
async fn route_message(
    context: &RequestContext,
    notifications: &Arc<RwLock<Option<Arc<dyn ServerNotificationHandler>>>>,
    value: &Value,
    expected_id: u64,
    handler: Option<&dyn InboundRequestHandler>,
) -> Result<Option<Value>, String> {
    let has_method = value.get("method").is_some();
    let has_id = value.get("id").is_some();

    match (has_method, has_id) {
        // The server asking us to do something, and waiting for the answer.
        (true, true) => {
            let request: JsonRpcServerRequest = serde_json::from_value(value.clone())
                .map_err(|error| format!("failed to parse a server request: {error}"))?;
            context.answer_once(&request, handler, None).await?;
            Ok(None)
        }
        // A notification: no answer is expected, but it may ask us to refresh
        // discovery or invalidate a cached resource.
        (true, false) => {
            let method = value.get("method").and_then(Value::as_str).unwrap_or("");
            context
                .dispatch_notification_once(notifications, method, value.get("params"), None)
                .await;
            Ok(None)
        }
        (false, true) => {
            let response: JsonRpcResponse = serde_json::from_value(value.clone())
                .map_err(|error| format!("failed to parse JSON-RPC response: {error}"))?;

            if response.id != expected_id {
                // An answer to a request that is no longer being waited on.
                tracing::debug!(
                    id = response.id,
                    expected = expected_id,
                    "a response arrived for a request nothing is waiting on"
                );
                return Ok(None);
            }
            if let Some(error) = response.error {
                return Err(format!(
                    "JSON-RPC error (code {}): {}",
                    error.code, error.message
                ));
            }
            Ok(Some(response.result.unwrap_or(Value::Null)))
        }
        // Neither shape: say so rather than read past it.
        (false, false) => {
            tracing::warn!(
                message = %value,
                "a message from the server is neither a response nor a request"
            );
            Ok(None)
        }
    }
}
