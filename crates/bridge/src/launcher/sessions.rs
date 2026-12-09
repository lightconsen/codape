//! The bookkeeping types the worker keeps per live session: what a finished
//! session reports back, the rows for a session being spawned and one
//! running, and the tracker that pairs a child permission request with the
//! decision that answers it.

use std::collections::HashMap;
use std::path::PathBuf;
use std::time::Duration;

use crate::launcher::{
    ChildPermissionDecision, ChildPermissionRequest, SessionOutput, SessionStop,
};
use crate::orchestrator::Bridge;
use crate::permission::PermissionResponse;
/// A session that finished running, sent from its task back to the worker.
#[derive(Debug)]
pub(super) struct SessionCompletion {
    pub(super) session_id: String,
    pub(super) outcome: Result<SessionOutput, String>,
}

/// A session that was spawned and is ready to be run.
#[derive(Debug)]
pub(super) struct SpawnedSession {
    pub(super) session_id: String,
    pub(super) work_dir: PathBuf,
    pub(super) session_dir: PathBuf,
    pub(super) prompt: String,
}

/// A running session task and the signal that asks it to stop.
#[derive(Debug)]
pub(super) struct RunningSession {
    pub(super) handle: tokio::task::JoinHandle<()>,
    pub(super) stop: SessionStop,
    /// Keeps the session's decision channel open while it runs.
    ///
    /// Per-request clones live in the pending map; this one exists so a
    /// session with no outstanding request still has a live sender and its
    /// runner never sees the channel close.
    pub(super) permission_tx: tokio::sync::mpsc::UnboundedSender<ChildPermissionDecision>,
}

/// A child permission request waiting for the person's answer.
#[derive(Debug)]
pub(super) struct PendingChildPermission {
    /// Session whose child is blocked.
    pub(super) session_id: String,
    /// Where the child's answer goes.
    pub(super) decisions: tokio::sync::mpsc::UnboundedSender<ChildPermissionDecision>,
    /// Dropped when the request resolves. The bounded wait owns the receiver,
    /// so dropping this ends the wait without a timeout firing.
    pub(super) _answered: tokio::sync::oneshot::Sender<()>,
}

/// Tracks the child permission requests the launcher has not answered yet.
///
/// It owns the bridge-side registration (`request_permission_with_id`) and the
/// session-state edges in and out of `AwaitingPermission`, so the run loop and
/// the timeout tests drive exactly the same code.
#[derive(Debug)]
pub(super) struct PermissionTracker {
    /// Requests registered with the bridge and still waiting.
    pub(super) pending: HashMap<String, PendingChildPermission>,
    /// How many requests each session has outstanding. The session stays in
    /// `AwaitingPermission` until the last one resolves.
    pub(super) session_counts: HashMap<String, usize>,
    /// Bound on each wait; `None` preserves the unbounded historical behaviour.
    pub(super) timeout: Option<Duration>,
    /// Deadline notifications: a request id whose bounded wait expired.
    pub(super) timeout_tx: tokio::sync::mpsc::UnboundedSender<String>,
}

impl PermissionTracker {
    pub(super) fn new(
        timeout: Option<Duration>,
        timeout_tx: tokio::sync::mpsc::UnboundedSender<String>,
    ) -> Self {
        Self {
            pending: HashMap::new(),
            session_counts: HashMap::new(),
            timeout,
            timeout_tx,
        }
    }

    /// Number of requests still waiting for an answer.
    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        self.pending.len()
    }

    /// Register a child request with the bridge and start its bounded wait.
    pub(super) async fn register(
        &mut self,
        bridge: &mut Bridge,
        running: &HashMap<String, RunningSession>,
        request: ChildPermissionRequest,
    ) {
        if self.pending.contains_key(&request.request_id) {
            tracing::warn!(
                session_id = %request.session_id,
                request_id = %request.request_id,
                "ignoring a child permission request id that is already pending"
            );
            return;
        }

        let Some(decisions) = running
            .get(&request.session_id)
            .map(|session| session.permission_tx.clone())
        else {
            // The session finished while its last frame was in the pipe;
            // nobody can act on the answer, and there is no child left to
            // receive it.
            tracing::warn!(
                session_id = %request.session_id,
                request_id = %request.request_id,
                "ignoring a permission request from a session that is no longer running"
            );
            return;
        };

        let args = request.input.to_string();
        match bridge.request_permission_with_id(
            &request.request_id,
            &request.session_id,
            &request.tool_name,
            &args,
        ) {
            Ok(request_id) => {
                let (answered, answered_rx) = tokio::sync::oneshot::channel();
                self.pending.insert(
                    request_id.clone(),
                    PendingChildPermission {
                        session_id: request.session_id.clone(),
                        decisions,
                        _answered: answered,
                    },
                );

                if let Some(timeout) = self.timeout {
                    let timeout_tx = self.timeout_tx.clone();
                    let timed_out_id = request_id.clone();
                    tokio::spawn(async move {
                        // An answer drops the sender and completes this wait
                        // early; only an elapsed deadline means the request
                        // went unanswered.
                        if tokio::time::timeout(timeout, answered_rx).await.is_err() {
                            let _ = timeout_tx.send(timed_out_id);
                        }
                    });
                }

                let first = {
                    let count = self
                        .session_counts
                        .entry(request.session_id.clone())
                        .or_insert(0);
                    *count += 1;
                    *count == 1
                };
                if first && let Err(error) = bridge.begin_awaiting_permission(&request.session_id) {
                    tracing::warn!(
                        session_id = %request.session_id,
                        error = %error,
                        "could not record the session as awaiting permission"
                    );
                }

                // Route the answer before the frame is flushed: the person
                // can answer as soon as it appears in the gateway.
                if let Err(error) = bridge.send_pending_permission_requests().await {
                    tracing::warn!(error = %error, "could not send a permission request");
                }
            }
            Err(error) => tracing::warn!(
                session_id = %request.session_id,
                error = %error,
                "ignoring a child permission request with a known id"
            ),
        }
    }

    /// Deliver the router's answer to the child and leave `AwaitingPermission`
    /// when this was the session's last outstanding request.
    pub(super) fn deliver(&mut self, bridge: &mut Bridge, request_id: &str) {
        let Some(entry) = self.pending.remove(request_id) else {
            // The timeout path already answered this request.
            return;
        };
        self.release_session(bridge, &entry.session_id);

        let (allow, allow_session, message) = match bridge.get_permission_response(request_id) {
            Some(PermissionResponse::Allow { always }) => (
                true,
                *always,
                if *always {
                    "approved for the session"
                } else {
                    "approved"
                },
            ),
            // A response the router no longer has (for example after a
            // restart) is treated as a denial: silence must not become
            // consent.
            Some(PermissionResponse::Deny) | None => (false, false, "denied"),
        };

        if entry
            .decisions
            .send(ChildPermissionDecision {
                request_id: request_id.to_string(),
                allow,
                allow_session: allow_session && allow,
                message: message.to_string(),
            })
            .is_err()
        {
            tracing::warn!("session ended before its permission decision could be delivered");
        }
    }

    /// Apply an elapsed bounded wait.
    pub(super) fn expire(&mut self, bridge: &mut Bridge, request_id: &str) {
        if !self.pending.contains_key(request_id) {
            // Already answered; the timer raced the answer.
            return;
        }

        // The gateway may have resolved the router in a serve-loop turn that
        // has not reached the event branch yet. That answer wins.
        if bridge.is_permission_resolved(request_id) {
            self.deliver(bridge, request_id);
            return;
        }

        let Some(entry) = self.pending.remove(request_id) else {
            return;
        };
        self.release_session(bridge, &entry.session_id);

        let message = self.timeout.map_or_else(
            || "approval timed out; no decision was received".to_string(),
            |timeout| {
                format!(
                    "approval timed out after {timeout:?}; no decision was received, so the \
                     tool was not run"
                )
            },
        );
        tracing::warn!(
            session_id = %entry.session_id,
            request_id = %request_id,
            "permission approval timed out; denying the request"
        );

        // Resolve the bridge-side router as Deny. The first answer wins, so a
        // gateway response that arrives after this cannot revive the request.
        let _ = bridge.expire_permission(request_id);

        if entry
            .decisions
            .send(ChildPermissionDecision {
                request_id: request_id.to_string(),
                allow: false,
                allow_session: false,
                message,
            })
            .is_err()
        {
            tracing::warn!("session ended before its timeout denial could be delivered");
        }
    }

    /// Drop everything tracked for a finished session.
    pub(super) fn forget_session(&mut self, session_id: &str) {
        self.pending.retain(|_, p| p.session_id != session_id);
        self.session_counts.remove(session_id);
    }

    /// Decrement the session's outstanding count and return it to `Running`
    /// when nothing is left pending.
    pub(super) fn release_session(&mut self, bridge: &mut Bridge, session_id: &str) {
        let Some(count) = self.session_counts.get_mut(session_id) else {
            return;
        };
        if *count > 1 {
            *count -= 1;
            return;
        }
        self.session_counts.remove(session_id);
        if let Err(error) = bridge.end_awaiting_permission(session_id) {
            tracing::warn!(
                session_id = %session_id,
                error = %error,
                "could not return the session to running after its permission"
            );
        }
    }
}
