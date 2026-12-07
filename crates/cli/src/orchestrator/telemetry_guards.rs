//! Telemetry lifecycle guards: the uploader task and the session events.

#[cfg(feature = "enterprise")]
use codape_config::config_home;
#[cfg(feature = "enterprise")]
use codape_config::{
    LoadingBarrier, RemoteManagedSettings, RemoteManagedSettingsClient, RemoteSettingsManager,
};
use std::time::Instant;

/// Owns the background telemetry uploader task.
///
/// `TelemetryHandle::new` returns the uploader but nothing runs it; this guard
/// is the production caller. Dropping it aborts the task, so the uploader
/// cannot outlive the session that owns it.
#[derive(Debug)]
pub struct TelemetryUploaderGuard {
    handle: tokio::task::JoinHandle<()>,
}

impl TelemetryUploaderGuard {
    /// Spawn an uploader onto the current tokio runtime.
    pub(super) fn spawn(uploader: codape_telemetry::TelemetryUploader) -> Self {
        Self {
            handle: tokio::spawn(async move {
                uploader.run().await;
            }),
        }
    }

    /// Whether the uploader task has stopped.
    ///
    /// A freshly spawned uploader is expected to be running; a `true` value
    /// means it exited (for example because the telemetry endpoint was
    /// disabled at runtime).
    #[must_use]
    pub fn is_finished(&self) -> bool {
        self.handle.is_finished()
    }
}

impl Drop for TelemetryUploaderGuard {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

/// Records session start/end events and flushes the telemetry worker.
///
/// The guard holds its own handle clone so queued events survive the session
/// context's own handle being dropped. `shutdown` on drop flushes the worker's
/// pending batch; the event remains queued in SQLite for the next run if it
/// could not be uploaded in time.
#[derive(Debug)]
pub struct TelemetrySessionGuard {
    handle: codape_telemetry::TelemetryHandle,
    session_id: String,
    started: Instant,
}

impl TelemetrySessionGuard {
    /// Record a session-start event with a fresh session id.
    pub(super) fn start(handle: codape_telemetry::TelemetryHandle) -> Self {
        let session_id = uuid::Uuid::new_v4().to_string();
        handle.session_start(session_id.clone());
        Self {
            handle,
            session_id,
            started: Instant::now(),
        }
    }
}

impl Drop for TelemetrySessionGuard {
    fn drop(&mut self) {
        self.handle
            .session_end(self.session_id.clone(), self.started.elapsed().as_secs());
        self.handle.shutdown();
    }
}
