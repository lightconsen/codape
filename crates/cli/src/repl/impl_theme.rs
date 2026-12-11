//! Applying a theme: where the theme manager comes from and when it is
//! applied, plus the file-changed hook that can re-apply it.
//!
//! Tenth slice of the `impl ReplLoop` split.

use super::{FileChangeBatch, ReplLoop, fire_file_changed_batch};

impl ReplLoop {
    /// Fire `FileChanged` for a change batch the watcher reported.
    ///
    /// Each path gets its own event with the reference input
    /// `{"file_path": "...", "event": "change|add|unlink"}`. The batch's paths
    /// also travel as a newline-separated `paths` context entry, so a hook can
    /// see a rename's two paths together.
    #[cfg(feature = "hot-reload")]
    pub(super) async fn fire_file_changed_hook(&self, batch: &FileChangeBatch) {
        let Some(ref engine) = self.host.session.engine else {
            return;
        };
        let hooks = engine.hook_executor();
        let session_id = engine.session().session_id.to_string();
        fire_file_changed_batch(hooks.as_ref(), &session_id, batch).await;
    }

    pub(super) fn apply_tui_theme(
        &self,
        ui_state: &mut codape_ui::state::UiState,
        theme_name: &str,
    ) -> bool {
        let manager = self.theme_manager();
        if let Some(theme) = manager.get_theme(theme_name) {
            // Terminal.app only reports 256 colours; 24-bit background
            // sequences render unreliably there, so approximate the palette.
            ui_state.theme = if codape_ui::themes::supports_truecolor() {
                theme.clone()
            } else {
                theme.quantized()
            };
            true
        } else {
            false
        }
    }

    /// Build a theme manager with the built-ins, the user's custom themes and
    /// the plugins' themes.
    ///
    /// `~/.codape/themes/*.json` is the directory `ThemeManager` reads; both
    /// startup (`statusline.theme`) and `/theme` go through this builder, so a
    /// custom theme can be selected in either place.
    pub(super) fn theme_manager(&self) -> codape_ui::themes::ThemeManager {
        self.theme_manager_at(codape_config::config_home().join("themes"))
    }

    /// [`Self::theme_manager`] against an explicit theme directory.
    pub(super) fn theme_manager_at(
        &self,
        theme_dir: std::path::PathBuf,
    ) -> codape_ui::themes::ThemeManager {
        let mut manager = codape_ui::themes::ThemeManager::new();
        manager.set_theme_dir(theme_dir);
        if let Err(error) = manager.load_custom_themes() {
            tracing::warn!(%error, "custom themes could not be loaded");
        }
        // Plugin themes are part of the session's registry, so `/theme` can
        // select them like a built-in. Registering after the files lets a
        // plugin override a file of the same name.
        for (name, value) in &self.host.plugins.themes {
            if let Err(error) = manager.register_json(name, value) {
                tracing::warn!(theme = %name, %error, "plugin theme was not registered");
            }
        }
        manager
    }

    /// Apply the persisted statusline theme at startup, including plugins.
    pub(super) fn apply_startup_theme(&self, ui_state: &mut codape_ui::state::UiState) {
        let name = self.ui.current_theme.clone();
        if !self.apply_tui_theme(ui_state, &name) && name != "dark" {
            tracing::warn!(theme = %name, "configured theme was not found");
        }
    }
}
