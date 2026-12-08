//! What the loop reports about itself: engine and turn telemetry, the
//! agent-event drain, and the closing line a headless run prints.
//!
//! Fourth slice of the `impl ReplLoop` split.

use super::{EngineEvent, ReplLoop, Result, TerminalReason};

impl ReplLoop {
    /// Record a tool event for telemetry, when the session opted in.
    pub(super) fn record_engine_event_telemetry(&mut self, event: &EngineEvent) {
        let Some(handle) = self.host.telemetry.as_ref() else {
            return;
        };
        match event {
            EngineEvent::ToolCallStart { id, name, .. } => {
                self.host
                    .tools
                    .starts
                    .insert(id.clone(), (name.clone(), std::time::Instant::now()));
            }
            EngineEvent::ToolCallEnd { id, result } => {
                if let Some((tool_name, started)) = self.host.tools.starts.remove(id) {
                    handle.record(codape_telemetry::TelemetryEvent::ToolUsed {
                        tool_name,
                        success: !result.is_error,
                        duration_ms: u64::try_from(started.elapsed().as_millis())
                            .unwrap_or(u64::MAX),
                        timestamp: chrono::Utc::now(),
                    });
                }
            }
            _ => {}
        }
    }

    /// Record per-turn API usage and terminal errors.
    pub(super) fn record_turn_telemetry(&mut self, result: &Result<TerminalReason, String>) {
        let Some(ref handle) = self.host.telemetry else {
            return;
        };
        if let Some(engine) = self.host.session.engine.as_ref() {
            let usage = engine.total_usage();
            let tokens_in = usage
                .input_tokens
                .saturating_sub(self.host.tools.last_usage.input_tokens);
            let tokens_out = usage
                .output_tokens
                .saturating_sub(self.host.tools.last_usage.output_tokens);
            if tokens_in > 0 || tokens_out > 0 {
                let provider = if self.host.model.current.0.starts_with("claude") {
                    "anthropic"
                } else {
                    "custom"
                };
                handle.record(codape_telemetry::TelemetryEvent::ApiCall {
                    provider: provider.to_string(),
                    model: self.host.model.current.0.clone(),
                    tokens_in: u32::try_from(tokens_in).unwrap_or(u32::MAX),
                    tokens_out: u32::try_from(tokens_out).unwrap_or(u32::MAX),
                    timestamp: chrono::Utc::now(),
                });
            }
            self.host.tools.last_usage = usage;
        }

        let (error_type, message) = match result {
            Ok(TerminalReason::Error(message)) => ("turn_error", message.clone()),
            Ok(TerminalReason::ApiUnavailable { message }) => ("api_unavailable", message.clone()),
            // A partial answer whose stream died is a transport failure, and
            // the count of them is the only way to notice a provider that is
            // flaky without the user reporting it.
            Ok(TerminalReason::IncompleteAnswer { message }) => {
                ("stream_interrupted", message.clone())
            }
            Err(message) => ("fatal", message.clone()),
            _ => return,
        };
        handle.record(codape_telemetry::TelemetryEvent::Error {
            error_type: error_type.to_string(),
            message,
            timestamp: chrono::Utc::now(),
        });
    }

    /// Drain the agent manager's broadcast of sub-agent events.
    ///
    /// The UI already renders sub-agent lifecycle through
    /// [`EngineEvent::AgentEvent`]; this subscription is the separate surface
    /// for external observers (and what `subscribe_to_agent` is for). Keeping
    /// it drained prevents the broadcast buffer from growing and records
    /// sub-agent activity in debug logs.
    pub(super) fn drain_agent_observable_events(&mut self) {
        let Some(rx) = self.host.agents.observable_rx.as_mut() else {
            return;
        };
        loop {
            match rx.try_recv() {
                Ok(observed) => tracing::debug!(
                    agent_id = %observed.agent_id,
                    event = ?observed.event,
                    "sub-agent observable event"
                ),
                Err(tokio::sync::broadcast::error::TryRecvError::Empty) => break,
                Err(tokio::sync::broadcast::error::TryRecvError::Lagged(skipped)) => {
                    tracing::warn!(skipped, "sub-agent event stream lagged");
                }
                Err(tokio::sync::broadcast::error::TryRecvError::Closed) => {
                    self.host.agents.observable_rx = None;
                    break;
                }
            }
        }
    }

    /// Format a headless turn's final output.
    ///
    /// Headless output is exactly what the model produced. A turn that did not
    /// complete normally gets a status line appended so the reason is not lost,
    /// but nothing here reads a file named in the prompt or rewrites the
    /// model's bytes: a prompt that says "read src/lib.rs" must not turn into
    /// file content the model never emitted.
    pub(super) fn headless_final_output(output: String, reason: &TerminalReason) -> String {
        // A stream that died mid-answer gets a sentence a reader can act on
        // rather than a `Debug` dump: the text above it is theirs, and the
        // question they have is whether it is finished.
        let note = match reason {
            TerminalReason::Completed => return output,
            TerminalReason::IncompleteAnswer { .. } => {
                "Query ended early — the response may be incomplete".to_string()
            }
            other => format!("Query completed ({other:?})"),
        };
        if output.is_empty() {
            format!("Query completed ({reason:?})")
        } else {
            format!("{output}\n{note}")
        }
    }
}
