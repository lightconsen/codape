//! Terminal UI — ratatui rendering, input handling, overlays, themes, Vim mode.

#![warn(missing_docs)]

pub mod diff;
pub mod export;
pub mod help;
pub mod history_search;
pub mod input;
pub mod keybindings;
pub mod message_list;
pub mod mod_elements;
pub mod notification_center;
pub mod overlay;
pub mod panel;
pub mod permission_bar;
pub mod search;
pub mod selector;
pub mod state;
pub mod statusline;
pub mod statusline_setup;
pub mod surface;
pub mod terminal;
pub mod terminal_notification;
pub mod terminal_profile;
pub mod themes;
pub mod transcript_image;
pub mod vim;

pub mod voice;

#[cfg(feature = "buddy")]
pub mod buddy;

/// The picker is pure data and lives in `codape-core`; re-exported here so
/// the UI's own paths keep working.
pub use codape_core::picker;
