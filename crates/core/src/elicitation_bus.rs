//! Elicitation bus — decouples interactive questions from the engine.
//!
//! The [`ElicitationBus`] is the elicitation counterpart of
//! [`crate::confirmation_bus::ConfirmationBus`]: the engine's elicitation handler
//! sends an [`ElicitationRequest`] through the bus and awaits an
//! [`ElicitationResult`] from whatever surface is presenting the session. A
//! headless stream-json host, a served WebSocket session, or an IDE panel each
//! answer in their own way; the engine does not know which.
//!
//! Unlike the permission bus, an unanswered elicitation is *cancelled*, not
//! denied: a question nobody answered is not a refusal, and the turn proceeds
//! gracefully rather than recording an answer nobody gave.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::{Mutex, mpsc, oneshot};

use crate::elicitation::{ElicitationQuestion, ElicitationResult};

/// A request to put one or more questions to the host.
#[derive(Debug, Clone)]
pub struct ElicitationRequest {
    /// Unique request ID, echoed on the response.
    pub id: String,
    /// The questions to ask.
    pub questions: Vec<ElicitationQuestion>,
}

/// Internal message sent through the bus channel.
#[derive(Debug)]
struct BusMessage {
    request: ElicitationRequest,
    /// One-shot channel to send the result back.
    responder: oneshot::Sender<ElicitationResult>,
}

/// A bus that decouples elicitation requests from responses.
///
/// Two sides, exactly like the confirmation bus:
/// - **Requester**: the elicitation handler calls [`request`](Self::request) and
///   awaits the result.
/// - **Responder**: the surface calls [`next_request`](Self::next_request) to
///   receive pending questions and [`respond`](Self::respond) to answer them.
#[derive(Debug, Clone)]
pub struct ElicitationBus {
    tx: mpsc::Sender<BusMessage>,
    rx: Arc<Mutex<mpsc::Receiver<BusMessage>>>,
    pending: Arc<Mutex<HashMap<String, oneshot::Sender<ElicitationResult>>>>,
    /// Set by [`close`](Self::close) when the responder side has gone away for
    /// good (for example, a headless host whose stdin reached EOF). Pending
    /// and subsequent requests resolve to [`ElicitationResult::Cancelled`]
    /// instead of waiting for an answer that can no longer arrive.
    closed: Arc<AtomicBool>,
}

impl ElicitationBus {
    /// Create a new elicitation bus with the given channel capacity.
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

    /// Send an elicitation request and await the result.
    ///
    /// Returns [`ElicitationResult::Cancelled`] if the bus is closed (no surface
    /// listening) — a question with no answerer is cancelled, not refused.
    pub async fn request(&self, req: ElicitationRequest) -> ElicitationResult {
        if self.closed.load(Ordering::SeqCst) {
            return ElicitationResult::Cancelled;
        }
        let (responder_tx, responder_rx) = oneshot::channel();
        let msg = BusMessage {
            request: req,
            responder: responder_tx,
        };
        if self.tx.send(msg).await.is_err() {
            return ElicitationResult::Cancelled;
        }
        // The bus may have been closed while this message was being enqueued.
        // Nothing would ever take it out of the channel to answer it.
        if self.closed.load(Ordering::SeqCst) {
            return ElicitationResult::Cancelled;
        }
        responder_rx.await.unwrap_or(ElicitationResult::Cancelled)
    }

    /// Receive the next pending elicitation request.
    ///
    /// Returns `None` if the bus is closed. Each lock is scoped so a responder
    /// never waits behind a receiver that is itself waiting for a message.
    pub async fn next_request(&self) -> Option<ElicitationRequest> {
        if self.closed.load(Ordering::SeqCst) {
            return None;
        }
        let msg = {
            let mut rx = self.rx.lock().await;
            rx.recv().await?
        };
        {
            let mut pending = self.pending.lock().await;
            if self.closed.load(Ordering::SeqCst) {
                // The responder side is gone. Dropping the message resolves
                // the requester as Cancelled and stops the forwarder instead
                // of parking it in a map nobody will read again.
                drop(msg);
                return None;
            }
            pending.insert(msg.request.id.clone(), msg.responder);
        }
        Some(msg.request)
    }

    /// Respond to a pending elicitation request. Returns `true` if delivered.
    pub async fn respond(&self, request_id: &str, result: ElicitationResult) -> bool {
        let mut pending = self.pending.lock().await;
        pending
            .remove(request_id)
            .is_some_and(|responder| responder.send(result).is_ok())
    }

    /// Abandon every request still waiting, for a responder that is going away.
    ///
    /// Each pending request is abandoned (its responder dropped), so
    /// [`request`](Self::request) returns `Cancelled`. Both halves are drained:
    /// a request sent but not yet received still holds its responder in the
    /// channel. Returns how many requests were abandoned.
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

    /// Close the bus for good because the responder side has gone away.
    ///
    /// [`abandon_all`](Self::abandon_all) only resolves requests already in
    /// flight; a request made afterwards would still be queued and awaited
    /// forever. A headless host whose stdin has reached EOF can never answer
    /// again, so the reader calls this once and every pending and later
    /// request resolves to [`ElicitationResult::Cancelled`]. Returns how many
    /// requests were abandoned by the close.
    pub async fn close(&self) -> usize {
        self.closed.store(true, Ordering::SeqCst);
        self.abandon_all().await
    }

    /// Whether any request is waiting for a response.
    #[must_use]
    pub async fn has_pending(&self) -> bool {
        !self.pending.lock().await.is_empty()
    }

    /// Count of pending requests.
    #[must_use]
    pub async fn pending_count(&self) -> usize {
        self.pending.lock().await.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::elicitation::{ElicitationOption, ElicitationResponse};

    fn question() -> ElicitationQuestion {
        ElicitationQuestion {
            question: "Which database?".into(),
            header: "db".into(),
            options: vec![ElicitationOption {
                label: "Postgres".into(),
                description: "relational".into(),
            }],
            multi_select: false,
        }
    }

    #[tokio::test]
    async fn request_and_respond_roundtrip() {
        let bus = ElicitationBus::new(4);
        let req = ElicitationRequest {
            id: "elic_1".into(),
            questions: vec![question()],
        };
        let bus_clone = bus.clone();
        let handle = tokio::spawn(async move { bus_clone.request(req).await });

        let received = bus.next_request().await.unwrap();
        assert_eq!(received.id, "elic_1");
        assert_eq!(received.questions[0].header, "db");

        let answer = ElicitationResult::Responded(ElicitationResponse {
            request_id: "elic_1".into(),
            selected: vec!["Postgres".into()],
            other_text: None,
        });
        assert!(bus.respond("elic_1", answer).await);

        let result = handle.await.unwrap();
        assert!(matches!(result, ElicitationResult::Responded(r) if r.selected == ["Postgres"]));
    }

    #[tokio::test]
    async fn cancel_response() {
        let bus = ElicitationBus::new(4);
        let req = ElicitationRequest {
            id: "elic_2".into(),
            questions: vec![question()],
        };
        let bus_clone = bus.clone();
        let handle = tokio::spawn(async move { bus_clone.request(req).await });
        let _ = bus.next_request().await.unwrap();
        bus.respond("elic_2", ElicitationResult::Cancelled).await;
        assert!(matches!(
            handle.await.unwrap(),
            ElicitationResult::Cancelled
        ));
    }

    #[tokio::test]
    async fn closed_bus_cancels() {
        let bus = ElicitationBus::new(4);
        // Drop the receiving side by abandoning; a request with no responder
        // listening resolves to Cancelled rather than hanging.
        let req = ElicitationRequest {
            id: "elic_3".into(),
            questions: vec![question()],
        };
        let bus_clone = bus.clone();
        let handle = tokio::spawn(async move { bus_clone.request(req).await });
        // Receive then abandon: the responder is dropped without an answer.
        let _ = bus.next_request().await.unwrap();
        bus.abandon_all().await;
        assert!(matches!(
            handle.await.unwrap(),
            ElicitationResult::Cancelled
        ));
    }

    #[tokio::test]
    async fn abandon_resolves_pending_to_cancelled() {
        let bus = ElicitationBus::new(4);
        let req = ElicitationRequest {
            id: "elic_4".into(),
            questions: vec![question()],
        };
        let bus_clone = bus.clone();
        let handle = tokio::spawn(async move { bus_clone.request(req).await });
        let _ = bus.next_request().await.unwrap();
        assert!(bus.has_pending().await);
        assert_eq!(bus.abandon_all().await, 1);
        assert!(!bus.has_pending().await);
        assert!(matches!(
            handle.await.unwrap(),
            ElicitationResult::Cancelled
        ));
    }

    #[tokio::test]
    async fn close_cancels_pending_and_later_requests() {
        let bus = ElicitationBus::new(4);
        let req = ElicitationRequest {
            id: "elic_5".into(),
            questions: vec![question()],
        };
        let bus_clone = bus.clone();
        let pending = tokio::spawn(async move { bus_clone.request(req).await });
        let _ = bus.next_request().await.unwrap();
        assert!(bus.has_pending().await);

        assert_eq!(bus.close().await, 1);
        assert!(matches!(
            pending.await.unwrap(),
            ElicitationResult::Cancelled
        ));

        // A request made after the close must not wait for an answer that can
        // never arrive: it resolves immediately to Cancelled.
        let later = ElicitationRequest {
            id: "elic_6".into(),
            questions: vec![question()],
        };
        let result = tokio::time::timeout(std::time::Duration::from_secs(2), bus.request(later))
            .await
            .expect("a closed bus must not wait for a responder");
        assert!(matches!(result, ElicitationResult::Cancelled));
    }

    #[tokio::test]
    async fn a_forwarder_that_receives_after_close_stops() {
        let bus = ElicitationBus::new(4);
        let req = ElicitationRequest {
            id: "elic_7".into(),
            questions: vec![question()],
        };
        // Enqueue before the close, then close before anyone receives it.
        let bus_clone = bus.clone();
        let pending = tokio::spawn(async move { bus_clone.request(req).await });
        tokio::task::yield_now().await;
        let _ = bus.close().await;
        let received = tokio::time::timeout(std::time::Duration::from_secs(2), bus.next_request())
            .await
            .expect("next_request must not block on a closed bus");
        assert!(received.is_none());
        assert!(matches!(
            pending.await.unwrap(),
            ElicitationResult::Cancelled
        ));
    }
}
