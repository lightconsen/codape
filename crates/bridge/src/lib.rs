//! Codape Bridge system — remote session orchestration.

#![warn(missing_docs)]

pub mod archive;
pub mod delta_sync;
pub mod epoch;
pub mod gateway;
pub mod heartbeat;
pub mod http_transport;
pub mod launcher;
pub mod orchestrator;
pub mod permission;
pub mod poller;
pub mod relay;
pub mod spawner;
pub mod state;
pub mod teleport;
pub mod transport;
pub mod ws_transport;

/// Serialises tests that mutate process-wide environment variables.
///
/// `std::env::set_var` is unsafe in edition 2024 for exactly this reason, so
/// every such test in this crate takes this lock. The bridge worker reads its
/// configuration from the environment, so its tests are the ones that need it.
#[cfg(test)]
pub(crate) static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
