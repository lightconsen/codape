//! What a session host hands to whatever is presenting it.
//!
//! These types live here rather than in the transport crate because they are
//! the session's vocabulary: an engine, the stream it writes to, and the bus
//! its permission prompts arrive on. A transport consumes them; it does not
//! define them. Keeping them here is also what lets the host build a factory
//! without depending on the transport that will use it.

use std::sync::Arc;

use codape_core::engine::QueryEngine;
use codape_core::types::EngineEvent;

/// Builds the engine a session's queries run on.
///
/// The server cannot build one itself — an engine needs an API client, a
/// permission checker, and a tool dispatcher, and those belong to whatever
/// started the server. The factory is how they are handed over, and it also
/// returns the event stream, because whoever builds the engine is who can read
/// what it emits.
///
/// The confirmation bus travels with them for the same reason: the engine
/// asks *through* it when a call needs a person's decision, and only the
/// owner of the engine can install one. A factory that supplies no bus leaves
/// every `Ask` decision unanswered, and the engine reports those calls as
/// unapproved rather than running them.
pub type EngineFactory = Arc<dyn Fn() -> SessionEngineParts + Send + Sync>;

/// What a factory hands over for one session.
pub struct SessionEngineParts {
    /// The engine, with its tool executor and permission rules installed.
    pub engine: QueryEngine,
    /// The event stream the engine writes to.
    pub events: tokio::sync::mpsc::UnboundedReceiver<EngineEvent>,
    /// Where the engine's permission prompts wait for an answer.
    pub confirmations: Option<codape_core::confirmation_bus::ConfirmationBus>,
}

impl std::fmt::Debug for SessionEngineParts {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SessionEngineParts")
            .field("has_confirmations", &self.confirmations.is_some())
            .finish_non_exhaustive()
    }
}
