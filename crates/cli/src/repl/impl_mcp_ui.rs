//! The plugin UI affordances: choosing a listing, naming a source, and
//! starting an install — the three that take a `UiState`.

use super::ReplLoop;

impl ReplLoop {
    /// Do what an accepted plugin-browser row means.
    ///
    /// Two of the three verbs are preferences written to the user's settings
    /// file and reported as such. They deliberately do not unload the plugin:
    /// its commands, skills and hooks were registered on the manager at
    /// startup, and taking those back mid-session would leave the registry
    /// pointing at a plugin that no longer answers. The message says "next
    /// session" for the same reason.
    pub fn act_on_plugin_choice(
        &self,
        choice: codape_session::session_lists::PluginChoice,
        ui_state: &mut codape_ui::state::UiState,
    ) {
        use codape_session::session_lists::PluginChoice;

        let path = codape_session::plugins::user_settings_path();
        match choice {
            PluginChoice::Inspect(name) => {
                let body = self.host.plugin_detail(&name);
                ui_state.messages.push(codape_ui::message_list::Message {
                    role: codape_ui::message_list::MessageRole::Assistant,
                    content: body.into(),
                    tool_name: None,
                    streaming: false,
                    folded: false,
                    image: None,
                });
            }
            PluginChoice::Toggle(name) => {
                let enabled =
                    !codape_session::plugin_prefs::PluginPrefs::load(&path).is_enabled(&name);
                match codape_session::plugin_prefs::write_flag(&path, &name, "enabled", enabled) {
                    Ok(()) if enabled => ui_state
                        .notifications
                        .success(format!("Plugin {name} loads in new sessions.")),
                    Ok(()) => ui_state
                        .notifications
                        .info(format!("Plugin {name} is off for new sessions.")),
                    Err(error) => ui_state
                        .notifications
                        .err(format!("Could not save the plugin preference: {error}")),
                }
            }
            PluginChoice::Favorite(name) => {
                let favorite =
                    !codape_session::plugin_prefs::PluginPrefs::load(&path).is_favorite(&name);
                match codape_session::plugin_prefs::write_flag(&path, &name, "favorite", favorite) {
                    Ok(()) if favorite => {
                        ui_state.notifications.success(format!("Pinned {name}."));
                    }
                    Ok(()) => ui_state.notifications.info(format!("Unpinned {name}.")),
                    Err(error) => ui_state
                        .notifications
                        .err(format!("Could not save the plugin preference: {error}")),
                }
            }
            PluginChoice::InstallFrom => {
                Self::open_plugin_source_field(ui_state);
            }
        }
    }

    /// Open the field a plugin install reads its source from.
    ///
    /// The browser's first row. It is a field rather than a keypress because a
    /// source is typed — `./my-plugin`, `https://github.com/acme/plugin.git`,
    /// `github:acme/plugin`, an archive URL, or a marketplace name — and the
    /// row that carries it has nothing to put in it.
    pub fn open_plugin_source_field(ui_state: &mut codape_ui::state::UiState) {
        use codape_ui::overlay::{Overlay, TextInput};
        ui_state.overlays.push(Overlay::TextInput(TextInput::new(
            "Install a plugin from (directory, git remote, archive URL, or marketplace name)",
            "",
            codape_session::session_lists::PLUGIN_INSTALL_KEY,
        )));
    }

    /// Queue the install of the source just typed, and start it.
    ///
    /// The same deferred path `/plugin install <source>` takes, so the browser
    /// and the command cannot drift: `CommandDeferred::PluginInstall` is what
    /// both produce, and `spawn_deferred_work` is what runs it off the frame
    /// that is drawing the spinner.
    pub fn start_plugin_install(&mut self, source: &str, ui_state: &mut codape_ui::state::UiState) {
        let source = source.trim();
        if source.is_empty() {
            // An empty field is a cancelled question, not an install of "".
            ui_state
                .notifications
                .info("No plugin source given; nothing was installed.");
            return;
        }
        self.host.pending_deferred = Some(codape_commands::CommandDeferred::PluginInstall {
            source: source.to_string(),
        });
        ui_state
            .notifications
            .info(format!("Installing plugin from '{source}'..."));
        self.spawn_deferred_work();
    }
}
