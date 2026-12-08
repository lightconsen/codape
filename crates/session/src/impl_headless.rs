//! Draining the engine's event stream, and persisting a headless session.
//!
//! `impl SessionHost`. Mod-UI elements are collected, not rendered: the
//! caller holds the surface, so rendering is the caller's job.

use crate::host_structs::SessionHost;
use crate::wire::protocol_frame;
use codape_core::types::EngineEvent;

impl SessionHost {
    pub fn drain_events_inner(
        &mut self,
        output: &mut String,
        mut protocol: Option<
            &mut codape_events::MessageSink<Box<dyn std::io::Write + Send + Sync>>,
        >,
        session_id: &str,
        mod_ui: &mut Vec<codape_core::ui_protocol::UiElement>,
    ) {
        // Collect first: recording needs `&mut self`, while the receiver
        // borrows `self.session.event_rx`.
        let events: Vec<EngineEvent> = self
            .session
            .event_rx
            .as_mut()
            .map(|rx| std::iter::from_fn(|| rx.try_recv().ok()).collect())
            .unwrap_or_default();
        for event in events {
            self.record_engine_event_telemetry(&event);
            if let Some(sink) = protocol.as_mut()
                && let Some(frame) =
                    protocol_frame(&event, session_id, self.options.verbose_tool_input)
                && let Err(error) = sink.emit(&frame)
            {
                tracing::warn!("could not write a protocol frame: {error}");
            }
            match event {
                EngineEvent::TextDelta(delta) => output.push_str(&delta),
                EngineEvent::ModUi(elements) => mod_ui.extend(elements),
                // Everything else, panels included, is a surface's business.
                // A panel in particular is a slot the host keeps on screen;
                // this run has no surface, so there is nothing to update.
                // Saying so would put a frame of noise in the middle of the
                // answer for a mod that works perfectly well in the TUI.
                _ => {}
            }
        }
        self.drain_agent_observable_events();
    }

    /// Write the transcript and index entry for a headless session.
    pub fn persist_headless_session(&self) {
        if self.options.no_persistence {
            return;
        }
        let Some(engine) = self.session.engine.as_ref() else {
            return;
        };
        let session = engine.session();
        if session.messages.is_empty() {
            return;
        }
        let session_id = session.session_id.to_string();
        let store = codape_memory::transcript::TranscriptStore::new(
            crate::session_resume::transcript_dir(&self.cwd),
        );
        if let Err(error) = store.rewrite(&session_id, &session.messages) {
            tracing::warn!(%error, "headless transcript was not written");
            return;
        }
        crate::session_resume::index_saved_session(
            &self.cwd,
            &session_id,
            session.title.as_deref(),
            &session.messages,
        );
        crate::session_resume::index_session_usage(
            &self.cwd,
            &session_id,
            session.cost_usd,
            i64::try_from(
                session.usage.input_tokens
                    + session.usage.output_tokens
                    + session.usage.cache_read_tokens
                    + session.usage.cache_creation_tokens,
            )
            .unwrap_or(i64::MAX),
        );
    }
}
