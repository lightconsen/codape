//! Confirmation bus — decouples permission UI from tool execution.
//!
//! The [`ConfirmationBus`] provides an async channel for permission requests
//! and responses. When a tool requires user approval, the execution pipeline
//! sends a [`ConfirmationRequest`] through the bus and asynchronously awaits
//! a [`ConfirmationResponse`] from the UI layer.
//!
//! This decouples the engine's tool execution from any specific UI implementation,
//! enabling headless mode, server APIs, and IDE integrations to handle
//! confirmations in their own way.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::{Mutex, mpsc, oneshot};

/// A request for user confirmation to execute a tool.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConfirmationRequest {
    /// Unique request ID.
    pub id: String,
    /// Tool name being requested.
    pub tool_name: String,
    /// JSON-serialized tool arguments.
    pub arguments: String,
    /// Optional path the tool will operate on.
    pub path: Option<std::path::PathBuf>,
    /// Human-readable reason for the confirmation.
    pub reason: String,
    /// Whether this is an "ask for session" request.
    pub allow_session: bool,
    /// Context metadata (session ID, turn number, etc.).
    pub context: HashMap<String, String>,
}

/// Response to a confirmation request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ConfirmationResponse {
    /// The user approved this single operation.
    Approved,
    /// The user approved for the rest of the session.
    ApproveSession,
    /// The user denied the operation.
    Denied,
}

/// Internal message sent through the bus channel.
#[derive(Debug)]
struct BusMessage {
    request: ConfirmationRequest,
    /// One-shot channel to send the response back.
    responder: oneshot::Sender<ConfirmationResponse>,
}

/// A confirmation bus that decouples permission requests from responses.
///
/// The bus has two sides:
/// - **Requester side**: Tools/scheduler call `request()` to send a confirmation
///   request and await a response.
/// - **Responder side**: UI/repl calls `next_request()` to receive pending
///   requests and `respond()` to send back answers.
///
/// # Example
///
/// ```rust,ignore
/// use codape_core::confirmation_bus::ConfirmationBus;
///
/// let bus = ConfirmationBus::new(10);
///
/// // In the tool scheduler (requester side)
/// tokio::spawn(async move {
///     let response = bus.request(confirmation_request).await;
///     // Proceed based on response
/// });
///
/// // In the UI (responder side)
/// tokio::spawn(async move {
///     if let Some(req) = bus.next_request().await {
///         // Show confirmation prompt to user
///         bus.respond(&req.id, ConfirmationResponse::Approved).await;
///     }
/// });
/// ```
#[derive(Debug, Clone)]
pub struct ConfirmationBus {
    /// Channel for sending requests from scheduler to UI.
    tx: mpsc::Sender<BusMessage>,
    /// Channel for receiving requests in the UI.
    rx: Arc<Mutex<mpsc::Receiver<BusMessage>>>,
    /// Store pending responders by request ID.
    pending: Arc<Mutex<HashMap<String, oneshot::Sender<ConfirmationResponse>>>>,
    /// Set by [`close`](Self::close) when the UI side has gone away for good
    /// (for example, a headless host whose stdin reached EOF). Pending and
    /// subsequent requests resolve to `None` (unapproved) rather than waiting
    /// for an answer that can no longer arrive.
    closed: Arc<AtomicBool>,
}

impl ConfirmationBus {
    /// Create a new confirmation bus with the given channel capacity.
    #[must_use]
    pub fn new(capacity: usize) -> Self {
        let (tx, rx) = mpsc::channel(capacity);
        Self {
            tx,
            rx: Arc::new(Mutex::new(rx)),
            pending: Arc::new(Mutex::new(HashMap::new())),
            closed: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Send a confirmation request and await the response.
    ///
    /// This is called from the tool execution side. It blocks until the
    /// UI layer calls `respond()` for this request.
    ///
    /// Returns `None` if the bus is closed (no UI listening).
    pub async fn request(&self, req: ConfirmationRequest) -> Option<ConfirmationResponse> {
        if self.closed.load(Ordering::SeqCst) {
            return None;
        }
        let (responder_tx, responder_rx) = oneshot::channel();

        let msg = BusMessage {
            request: req,
            responder: responder_tx,
        };

        // Send the message through the bus
        if self.tx.send(msg).await.is_err() {
            return None;
        }

        // The bus may have been closed while this message was being enqueued.
        // Nothing would ever take it out of the channel to answer it.
        if self.closed.load(Ordering::SeqCst) {
            return None;
        }

        // Wait for the response
        responder_rx.await.ok()
    }

    /// Receive the next pending confirmation request.
    ///
    /// This is called from the UI side. Returns `None` if the bus is closed.
    pub async fn next_request(&self) -> Option<ConfirmationRequest> {
        if self.closed.load(Ordering::SeqCst) {
            return None;
        }
        // Each guard is scoped so its lock is released before the next one is
        // taken: holding both would make a responder wait behind a receiver
        // that is itself waiting for a message.
        let msg = {
            let mut rx = self.rx.lock().await;
            rx.recv().await?
        };
        {
            // Store the responder so respond() can find it.
            let mut pending = self.pending.lock().await;
            if self.closed.load(Ordering::SeqCst) {
                // The UI side is gone. Dropping the message resolves the
                // requester as unapproved and stops the forwarder instead of
                // parking it in a map nobody will read again.
                drop(msg);
                return None;
            }
            pending.insert(msg.request.id.clone(), msg.responder);
        }
        Some(msg.request)
    }

    /// Respond to a pending confirmation request.
    ///
    /// This is called from the UI side after the user makes a decision.
    /// Returns `true` if the response was successfully delivered.
    pub async fn respond(&self, request_id: &str, response: ConfirmationResponse) -> bool {
        let mut pending = self.pending.lock().await;
        pending
            .remove(request_id)
            .is_some_and(|responder| responder.send(response).is_ok())
    }

    /// Abandon every request still waiting, for a responder that is going away.
    ///
    /// A turn is paused on [`request`](Self::request) until it is answered;
    /// dropping one clone of the bus does not resolve it, because the engine
    /// holds another. A UI that disappears — a closed IDE panel, a dropped
    /// connection — would otherwise leave the engine waiting forever.
    ///
    /// Each pending request is *abandoned*, not denied: the responder channel
    /// is dropped, so [`request`](Self::request) returns `None` and the engine
    /// reports the call as unapproved rather than recording a refusal nobody
    /// made. That is the distinction the elevation path already draws
    /// (`abandon_pending_elevation`). Returns how many requests were
    /// abandoned.
    ///
    /// Both halves are drained: a request that was sent but not yet received
    /// is still holding its responder inside the channel.
    pub async fn abandon_all(&self) -> usize {
        let mut count = 0;
        {
            let mut rx = self.rx.lock().await;
            while rx.try_recv().is_ok() {
                count += 1;
            }
        }
        let pending = {
            let mut pending = self.pending.lock().await;
            std::mem::take(&mut *pending)
        };
        count += pending.len();
        drop(pending);
        count
    }

    /// Close the bus for good because the UI side has gone away.
    ///
    /// [`abandon_all`](Self::abandon_all) only resolves requests already in
    /// flight; a request made afterwards would still be queued and awaited
    /// forever. A headless host whose stdin has reached EOF can never answer
    /// again, so the reader calls this once and every pending and later
    /// request resolves to `None` (unapproved). Returns how many requests were
    /// abandoned by the close.
    pub async fn close(&self) -> usize {
        self.closed.store(true, Ordering::SeqCst);
        self.abandon_all().await
    }

    /// Check if there are pending requests waiting for a response.
    #[must_use]
    pub async fn has_pending(&self) -> bool {
        let pending = self.pending.lock().await;
        !pending.is_empty()
    }

    /// Count of pending requests.
    #[must_use]
    pub async fn pending_count(&self) -> usize {
        let pending = self.pending.lock().await;
        pending.len()
    }
}

/// A confirmation bus that auto-approves all requests (for testing/headless).
#[derive(Debug, Clone, Copy, Default)]
pub struct AutoApproveBus;

impl AutoApproveBus {
    /// Auto-approve all requests with the given response type.
    //
    // Kept `async` so it can stand in for `ConfirmationBus` at every call
    // site; there is no work to await.
    #[allow(clippy::unused_async, clippy::unused_async_trait_impl)]
    pub async fn request(&self, _req: ConfirmationRequest) -> Option<ConfirmationResponse> {
        Some(ConfirmationResponse::Approved)
    }
}

/// A confirmation bus that auto-denies all requests (for testing/headless).
#[derive(Debug, Clone, Copy, Default)]
pub struct AutoDenyBus;

impl AutoDenyBus {
    /// Auto-deny all requests.
    //
    // Kept `async` for the same reason as `AutoApproveBus`.
    #[allow(clippy::unused_async, clippy::unused_async_trait_impl)]
    pub async fn request(&self, _req: ConfirmationRequest) -> Option<ConfirmationResponse> {
        Some(ConfirmationResponse::Denied)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn request_and_respond_roundtrip() {
        let bus = ConfirmationBus::new(10);

        let bus_clone = bus.clone();
        let request = ConfirmationRequest {
            id: "req_1".into(),
            tool_name: "bash".into(),
            arguments: r#"{"command": "echo hi"}"#.into(),
            path: None,
            reason: "bash is dangerous".into(),
            allow_session: true,
            context: HashMap::new(),
        };

        let request_clone = request.clone();
        let handle = tokio::spawn(async move { bus_clone.request(request_clone).await });

        let received = bus.next_request().await.unwrap();
        assert_eq!(received.id, "req_1");
        assert_eq!(received.tool_name, "bash");

        bus.respond("req_1", ConfirmationResponse::Approved).await;

        let response = handle.await.unwrap().unwrap();
        assert_eq!(response, ConfirmationResponse::Approved);
    }

    #[tokio::test]
    async fn session_approval_response() {
        let bus = ConfirmationBus::new(10);

        let request = ConfirmationRequest {
            id: "req_2".into(),
            tool_name: "write".into(),
            arguments: r#"{"file_path": "/tmp/test.txt"}"#.into(),
            path: Some(std::path::PathBuf::from("/tmp/test.txt")),
            reason: "writing to file system".into(),
            allow_session: true,
            context: HashMap::new(),
        };

        let bus_clone = bus.clone();
        let handle = tokio::spawn(async move { bus_clone.request(request).await });

        let received = bus.next_request().await.unwrap();
        assert!(received.allow_session);

        bus.respond("req_2", ConfirmationResponse::ApproveSession)
            .await;

        let response = handle.await.unwrap().unwrap();
        assert_eq!(response, ConfirmationResponse::ApproveSession);
    }

    #[tokio::test]
    async fn deny_response() {
        let bus = ConfirmationBus::new(10);

        let request = ConfirmationRequest {
            id: "req_3".into(),
            tool_name: "rm".into(),
            arguments: r#"{"command": "rm -rf /"}"#.into(),
            path: None,
            reason: "destructive command".into(),
            allow_session: false,
            context: HashMap::new(),
        };

        let bus_clone = bus.clone();
        let handle = tokio::spawn(async move { bus_clone.request(request).await });

        let received = bus.next_request().await.unwrap();
        assert_eq!(received.tool_name, "rm");

        bus.respond("req_3", ConfirmationResponse::Denied).await;

        let response = handle.await.unwrap().unwrap();
        assert_eq!(response, ConfirmationResponse::Denied);
    }

    #[tokio::test]
    async fn multiple_requests_in_order() {
        let bus = ConfirmationBus::new(10);

        let requests = vec![
            ConfirmationRequest {
                id: "req_a".into(),
                tool_name: "read".into(),
                arguments: "{}".into(),
                path: None,
                reason: "reading file".into(),
                allow_session: false,
                context: HashMap::new(),
            },
            ConfirmationRequest {
                id: "req_b".into(),
                tool_name: "write".into(),
                arguments: "{}".into(),
                path: None,
                reason: "writing file".into(),
                allow_session: false,
                context: HashMap::new(),
            },
        ];

        let bus_clone = bus.clone();
        let requests_clone = requests.clone();
        let handle = tokio::spawn(async move {
            let mut responses = Vec::new();
            for req in requests_clone {
                responses.push(bus_clone.request(req).await);
            }
            responses
        });

        let req1 = bus.next_request().await.unwrap();
        assert_eq!(req1.id, "req_a");
        bus.respond("req_a", ConfirmationResponse::Approved).await;

        let req2 = bus.next_request().await.unwrap();
        assert_eq!(req2.id, "req_b");
        bus.respond("req_b", ConfirmationResponse::Denied).await;

        let responses = handle.await.unwrap();
        assert_eq!(responses.len(), 2);
        assert_eq!(responses[0], Some(ConfirmationResponse::Approved));
        assert_eq!(responses[1], Some(ConfirmationResponse::Denied));
    }

    #[tokio::test]
    async fn close_cancels_pending_and_later_requests() {
        let bus = ConfirmationBus::new(10);
        let request = ConfirmationRequest {
            id: "req_close_1".into(),
            tool_name: "bash".into(),
            arguments: "{}".into(),
            path: None,
            reason: "pending".into(),
            allow_session: false,
            context: HashMap::new(),
        };
        let bus_clone = bus.clone();
        let pending = tokio::spawn(async move { bus_clone.request(request).await });
        let _ = bus.next_request().await.unwrap();
        assert!(bus.has_pending().await);

        assert_eq!(bus.close().await, 1);
        assert!(pending.await.unwrap().is_none());
        assert!(bus.next_request().await.is_none());

        let later = ConfirmationRequest {
            id: "req_close_2".into(),
            tool_name: "bash".into(),
            arguments: "{}".into(),
            path: None,
            reason: "later".into(),
            allow_session: false,
            context: HashMap::new(),
        };
        let result = tokio::time::timeout(std::time::Duration::from_secs(2), bus.request(later))
            .await
            .expect("a closed bus must not wait for a UI");
        assert!(result.is_none());
    }
}
