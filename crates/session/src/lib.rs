//! The session host.
//!
//! What runs a session: assembling the engine it drives and the state the
//! session keeps, independent of what is presenting it. [`docs/surfaces.md`]
//! describes the other half — the surface, which today is only the terminal.
//!
//! The line between the two is drawn field by field in [`docs/host.md`], and
//! this crate is where the host side of it is moving. It starts with the
//! modules that were already leaves inside the CLI: none of them referenced
//! anything else in that crate, so moving them drew the boundary without
//! having to argue about where it goes.
//!
//! [`docs/surfaces.md`]: https://github.com/lightconsen/codape/blob/main/docs/surfaces.md
//! [`docs/host.md`]: https://github.com/lightconsen/codape/blob/main/docs/host.md

pub mod artifacts;
pub mod engine_factory;
pub mod hook_actions;
pub mod host_structs;
pub mod impl_background;
pub mod impl_headless;
pub mod impl_hooks;
pub mod impl_mcp;
pub mod impl_session_state;
pub mod impl_telemetry;
pub mod mcp_elicitation;
pub mod mcp_reauth;
pub mod mcp_sampling;
pub mod memory_tools;
pub mod output_ceiling;
pub mod plugin_monitors;
pub mod plugin_prefs;
pub mod plugins;
pub mod provider;
pub mod recovery;
pub mod runtime_tools;
pub mod session_lifecycle;
pub mod session_lists;
pub mod session_resume;
pub mod tool_sandbox;
pub mod wire;

/// Serialises tests that mutate process-wide environment variables.
///
/// `std::env::set_var` is unsafe in edition 2024 for exactly this reason, so
/// every such test in this crate takes this lock. The MCP bridges read their
/// settings from the environment, so their tests are the ones that need it.
#[cfg(test)]
pub(crate) static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
