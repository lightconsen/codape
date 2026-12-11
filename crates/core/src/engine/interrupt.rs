//! Interrupting a running turn, and counting its turns: the handle a
//! key handler or parent task holds to stop the work, and the counter the
//! session reads to report progress.
//!
//! Split out of the engine monolith (§6.5).

use super::Arc;

// ─── Interrupts ─────────────────────────────────────────────────────────────

/// A way to stop the turn an engine is running, from outside it.
///
/// `QueryEngine::interrupt` used to send an event and nothing else: the event
/// was emitted, nothing listened for it, and the turn ran to completion — so
/// Ctrl+C abandoned the *result* while the work carried on. This handle is
/// what a caller outside the engine (a key handler, a parent task) can hold,
/// and what the turn loop actually looks at.
#[derive(Debug, Clone, Default)]
pub struct InterruptHandle(Arc<std::sync::atomic::AtomicBool>);

impl InterruptHandle {
    /// Ask the running turn to stop at its next safe point.
    pub fn interrupt(&self) {
        self.0.store(true, std::sync::atomic::Ordering::SeqCst);
    }

    /// Whether a stop has been asked for.
    #[must_use]
    pub fn is_interrupted(&self) -> bool {
        self.0.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Clear the request, so the next turn runs.
    pub fn clear(&self) {
        self.0.store(false, std::sync::atomic::Ordering::SeqCst);
    }
}

// ─── Turn counting ──────────────────────────────────────────────────────────

/// A live view of an engine's turn counter, readable after the engine moves.
///
/// The engine is handed to a task for the duration of a turn, so the caller
/// that writes the closing `result` frame no longer holds it. Cloning this
/// handle before the handoff keeps the count visible; it reads the same atomic
/// the engine writes, so it cannot drift.
#[derive(Debug, Clone)]
pub struct TurnCounter(pub(super) Arc<std::sync::atomic::AtomicU32>);

impl TurnCounter {
    /// A standalone counter starting at `value`.
    ///
    /// Only a test needs this: the production handle always comes from
    /// [`QueryEngine::turn_counter`] and reads the engine's own atomic. A test
    /// that builds a frame for a turn that never finished has no engine — that
    /// is the whole condition being tested — so it would otherwise have to
    /// drive a live turn just to obtain a number.
    #[doc(hidden)]
    #[must_use]
    pub fn testing_at(value: u32) -> Self {
        Self(Arc::new(std::sync::atomic::AtomicU32::new(value)))
    }

    /// The turn number the engine has reached for this session.
    #[must_use]
    pub fn value(&self) -> u32 {
        self.0.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// How many turns were consumed since `self` was captured at `before`.
    #[must_use]
    pub fn consumed_since(&self, before: u32) -> u32 {
        self.value().saturating_sub(before)
    }
}
