//! The transport side of the bridge: sequence tracking, the resume
//! handshake, inbound frame dispatch, the serve loop, and reconnect-with-
//! resume. Split out of orchestrator.rs; the session and permission APIs
//! stay there.

use std::sync::Arc;
use std::sync::atomic::Ordering;

use serde::Deserialize;

use crate::relay::RelayCallBody;
use crate::transport::TransportMessage;

use super::frames::{PermissionResponseFrame, transport_error, transport_reply};
use super::{
    Bridge, BridgeEvent, LAST_EVENT_ID_KEY, PERMISSION_RESPONSE_TYPE, PERMISSION_RESULT_TYPE,
    RELAY_CALL_TYPE, RELAY_RESULT_TYPE, RESUME_TYPE, SEQUENCE_NUM_KEY, SESSION_WRITE_RESULT_TYPE,
    SESSION_WRITE_TYPE, STREAM_END_TYPE, WORKER_EPOCH_KEY,
};

impl Bridge {
    /// Note a frame's sequence number, so a reconnect can resume past it.
    fn note_sequence(&mut self, message: &TransportMessage) {
        if let Some(seq) = message
            .metadata
            .get(SEQUENCE_NUM_KEY)
            .and_then(|s| s.parse::<u64>().ok())
        {
            self.cursor.deliver(seq);
        }
    }

    /// The frame a reconnect sends to ask for the gap rather than the whole
    /// stream.
    ///
    /// Both spellings of the same point: `from_sequence_num` for the bridge's
    /// own protocol, and `Last-Event-ID` for an event stream that only knows
    /// that one.
    #[must_use]
    pub fn resume_request(&self) -> TransportMessage {
        let mut metadata = std::collections::HashMap::new();
        if let Some(last_event_id) = self.cursor.last_event_id() {
            metadata.insert(LAST_EVENT_ID_KEY.to_string(), last_event_id);
        }
        TransportMessage {
            r#type: RESUME_TYPE.to_string(),
            correlation_id: None,
            payload: serde_json::json!({ "from_sequence_num": self.cursor.resume_from() })
                .to_string(),
            metadata,
        }
    }

    /// Route one inbound frame to the handler for its type.
    ///
    /// Returns the frame to send back, if the message expects one.
    pub fn handle_transport_message(
        &mut self,
        message: &TransportMessage,
    ) -> Option<TransportMessage> {
        match message.r#type.as_str() {
            RELAY_CALL_TYPE => {
                let body: RelayCallBody = match serde_json::from_str(&message.payload) {
                    Ok(body) => body,
                    Err(e) => {
                        return Some(transport_error(message, &format!("relay_call body: {e}")));
                    }
                };
                let decision = self.handle_relay_call(body, message.metadata.clone());
                Some(transport_reply(
                    message,
                    RELAY_RESULT_TYPE,
                    serde_json::to_string(&decision).unwrap_or_default(),
                ))
            }
            SESSION_WRITE_TYPE => {
                #[derive(Deserialize)]
                struct Write {
                    session_id: String,
                    state: String,
                }
                let Some(epoch) = message
                    .metadata
                    .get(WORKER_EPOCH_KEY)
                    .and_then(|e| e.parse::<u64>().ok())
                else {
                    return Some(transport_error(
                        message,
                        "session_write is missing its worker_epoch",
                    ));
                };
                let write: Write = match serde_json::from_str(&message.payload) {
                    Ok(write) => write,
                    Err(e) => {
                        return Some(transport_error(
                            message,
                            &format!("session_write body: {e}"),
                        ));
                    }
                };
                let payload = match self.apply_session_write(&write.session_id, epoch, &write.state)
                {
                    Ok(()) => serde_json::json!({
                        "accepted": true,
                        "session_id": write.session_id,
                        "worker_epoch": epoch,
                    }),
                    Err(stale) => serde_json::json!({
                        "accepted": false,
                        "reason": stale.to_string(),
                        "current_epoch": stale.current,
                    }),
                };
                Some(transport_reply(
                    message,
                    SESSION_WRITE_RESULT_TYPE,
                    payload.to_string(),
                ))
            }
            // `approval` is accepted as an alias so a gateway that spells the
            // answer that way still reaches the same router and gate.
            PERMISSION_RESPONSE_TYPE | "approval" => {
                let response: PermissionResponseFrame = match serde_json::from_str(&message.payload)
                {
                    Ok(response) => response,
                    Err(e) => {
                        return Some(transport_error(
                            message,
                            &format!("permission_response body: {e}"),
                        ));
                    }
                };
                let (request_id, response) = response.into_response();
                // Route the answer through the relay before it resolves
                // anything: only a response for an outstanding request is
                // forwarded. An answer for an id the worker never asked about,
                // or a replay of one already answered, is refused here so the
                // child is never handed a second decision.
                if self
                    .permission_relay
                    .relay_host_frame(message.clone())
                    .is_none()
                {
                    return Some(transport_reply(
                        message,
                        PERMISSION_RESULT_TYPE,
                        serde_json::json!({
                            "request_id": request_id,
                            "resolved": false,
                        })
                        .to_string(),
                    ));
                }
                let resolved = self.respond_to_permission(&request_id, response);
                Some(transport_reply(
                    message,
                    PERMISSION_RESULT_TYPE,
                    serde_json::json!({
                        "request_id": request_id,
                        "resolved": resolved,
                    })
                    .to_string(),
                ))
            }
            "heartbeat" => {
                if let Some(heartbeat) = self
                    .heartbeat_loop
                    .as_ref()
                    .map(crate::heartbeat::HeartbeatLoop::heartbeat)
                    && let Ok(mut beat) = heartbeat.lock()
                {
                    beat.record_success();
                }
                Some(transport_reply(message, "heartbeat_ack", "{}".into()))
            }
            other => Some(transport_error(
                message,
                &format!("unknown message type: {other}"),
            )),
        }
    }

    /// Serve inbound frames until the transport ends.
    ///
    /// This is the loop the relay endpoint lives on: every frame is sequenced,
    /// a `stream_end` makes the worker come back asking to resume rather than
    /// reconnecting blind, and everything else is routed by type. A dropped
    /// socket is retried with bounded backoff and the same resume cursor; once
    /// the attempts are exhausted the loop returns an error, which the launcher
    /// treats as terminal.
    pub async fn serve_transport(&mut self) -> Result<(), String> {
        self.running = true;
        let stop_requested = Arc::clone(&self.stop_requested);
        let stop_notify = Arc::clone(&self.stop_notify);
        while self.running && !stop_requested.load(Ordering::SeqCst) {
            // This future is recreated whenever the launcher's select picks
            // another branch, so a reconnect that was interrupted mid-backoff
            // is resumed here instead of being lost.
            if self.reconnect_pending {
                self.reconnect_with_resume().await?;
                continue;
            }

            let shutdown = stop_notify.notified();
            let received = {
                let transport = self.transport.as_mut().ok_or("no transport configured")?;
                tokio::select! {
                    received = transport.receive() => Some(received),
                    () = shutdown => None,
                }
            };
            let Some(received) = received else {
                break;
            };
            let message = match received {
                Ok(message) => message,
                // A dropped socket is not the end of the worker: reconnect
                // with the resume cursor, exactly as a `stream_end` does.
                // When the bounded attempts run out, surface it as terminal.
                Err(err) => {
                    if stop_requested.load(Ordering::SeqCst) {
                        break;
                    }
                    tracing::warn!(error = %err, "bridge transport dropped; reconnecting");
                    self.reconnect_pending = true;
                    continue;
                }
            };
            self.note_sequence(&message);

            if message.r#type == STREAM_END_TYPE {
                self.reconnect_pending = true;
                continue;
            }

            if let Some(reply) = self.handle_transport_message(&message) {
                let transport = self.transport.as_mut().ok_or("no transport configured")?;
                if transport.send(reply).await.is_err() {
                    break;
                }
            }
        }
        self.running = false;
        Ok(())
    }

    /// Reconnect after the downstream ended, and ask to resume the stream from
    /// the last sequence number that reached this worker.
    ///
    /// Retries with the reconnector's bounded exponential backoff. `Err` means
    /// the attempts are exhausted (or no transport is configured), which the
    /// serve loop treats as terminal. A shutdown requested while waiting for a
    /// delay stops the retry loop without error so the serve loop can exit
    /// promptly.
    pub async fn reconnect_with_resume(&mut self) -> Result<(), String> {
        self.reconnect_pending = true;

        loop {
            // Pick the deadline once and keep it in the bridge: this future is
            // cancelled whenever the launcher's select takes another branch,
            // and restarting the backoff from zero would let a steady tick or
            // output stream postpone reconnection indefinitely.
            let deadline = if let Some(deadline) = self.reconnect_deadline {
                deadline
            } else {
                let Some(delay) = self.reconnector.next_delay() else {
                    self.reconnect_pending = false;
                    return Err(format!(
                        "transport reconnect exhausted after {} attempts: {}",
                        self.reconnector.attempt_count(),
                        self.reconnect_last_error,
                    ));
                };

                self.emit(BridgeEvent::TransportReconnecting {
                    attempt: self.reconnector.attempt_count(),
                });

                let deadline = tokio::time::Instant::now() + delay;
                self.reconnect_deadline = Some(deadline);
                deadline
            };

            let stop_notify = Arc::clone(&self.stop_notify);
            tokio::select! {
                () = tokio::time::sleep_until(deadline) => {}
                () = stop_notify.notified() => {
                    if self.stop_requested.load(Ordering::SeqCst) {
                        self.reconnect_pending = false;
                        self.reconnect_deadline = None;
                        return Ok(());
                    }
                }
            }

            // The wait is over; this attempt is spent even if it fails.
            self.reconnect_deadline = None;

            let resume = self.resume_request();
            let transport = self.transport.as_mut().ok_or("no transport configured")?;
            match transport.connect().await {
                Ok(()) => match transport.send(resume).await {
                    Ok(()) => {
                        self.reconnector.reset();
                        self.reconnect_pending = false;
                        self.emit(BridgeEvent::TransportReconnected);
                        return Ok(());
                    }
                    Err(err) => self.reconnect_last_error = format!("resume send failed: {err}"),
                },
                Err(err) => self.reconnect_last_error = format!("reconnect failed: {err}"),
            }
        }
    }
}
