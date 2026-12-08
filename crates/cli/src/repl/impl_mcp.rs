//! MCP server administration and plugin installation, as slash commands
//! drive them.
//!
//! Seventh slice of the `impl ReplLoop` split.

use super::ReplLoop;
use codape_session::plugin_prefs;
use std::sync::Arc;

impl ReplLoop {
    /// Register an MCP server in the project's `.mcp.json`.
    ///
    /// The same file `codape mcp add` writes, so a server added from inside a
    /// session is the one the next startup reads. It does not join *this*
    /// session's tool registry: those were built at startup, and pretending
    /// otherwise would leave `/mcp` listing a server the model cannot call.
    pub(super) fn mcp_add(cwd: &str, name: &str, target: &str, remote: bool) -> String {
        let path = std::path::Path::new(cwd).join(".mcp.json");
        let mut config = if path.exists() {
            match codape_mcp::config::McpConfig::load(&path) {
                Ok(config) => config,
                Err(error) => return format!("Could not read {}: {error}", path.display()),
            }
        } else {
            codape_mcp::config::McpConfig::new()
        };

        let added = if remote {
            config.add_remote_server(
                name.to_string(),
                target.to_string(),
                codape_mcp::config::McpTransport::Http,
                std::collections::HashMap::new(),
            )
        } else {
            config.add_stdio_server(name.to_string(), target)
        };

        match added.and_then(|()| config.save(&path).map_err(|error| error.to_string())) {
            Ok(()) => format!(
                "Added MCP server '{name}' to {}. It joins the session's tools on the next \
                 start.",
                path.display()
            ),
            Err(error) => format!("Could not add '{name}': {error}"),
        }
    }

    /// Drop a server from `.mcp.json`.
    pub(super) fn mcp_remove(cwd: &str, name: &str) -> String {
        let path = std::path::Path::new(cwd).join(".mcp.json");
        if !path.exists() {
            return format!("No MCP config found at {}", path.display());
        }
        let mut config = match codape_mcp::config::McpConfig::load(&path) {
            Ok(config) => config,
            Err(error) => return format!("Could not read {}: {error}", path.display()),
        };
        if config.remove_server(name).is_none() {
            return format!("MCP server '{name}' not found in {}", path.display());
        }
        match config.save(&path) {
            Ok(()) => format!(
                "Removed MCP server '{name}' from {}. This session's tools are unchanged until \
                 the next start.",
                path.display()
            ),
            Err(error) => format!("Could not save {}: {error}", path.display()),
        }
    }

    /// Connect to one configured server and report what it offers.
    ///
    /// Starts exactly the named server, so a broken sibling in the same file
    /// cannot make this one look down. The manager is dropped at the end,
    /// which stops the child.
    pub(super) async fn mcp_test(cwd: &str, name: &str) -> String {
        let path = std::path::Path::new(cwd).join(".mcp.json");
        if !path.exists() {
            return format!("No MCP config found at {}", path.display());
        }
        let config = match codape_mcp::config::McpConfig::load(&path) {
            Ok(config) => config,
            Err(error) => return format!("Could not read {}: {error}", path.display()),
        };
        let Some(server) = config.mcp_servers.get(name).cloned() else {
            return format!("MCP server '{name}' not found in {}", path.display());
        };

        let mut selected = codape_mcp::config::McpConfig::new();
        selected.mcp_servers.insert(name.to_string(), server);
        let manager = codape_mcp::manager::McpManager::new();
        manager.load_config(&selected);
        manager.start_all().await;

        if !manager.is_running(name) {
            manager.stop_all().await;
            return format!("MCP server '{name}' did not start.");
        }

        let tools: Vec<String> = manager
            .list_tool_info()
            .into_iter()
            .filter(|tool| tool.server == name)
            .map(|tool| tool.name)
            .collect();
        manager.stop_all().await;

        if tools.is_empty() {
            format!("MCP server '{name}' started but offers no tools.")
        } else {
            format!(
                "MCP server '{name}' is running with {} tool(s):\n  {}",
                tools.len(),
                tools.join("\n  ")
            )
        }
    }

    /// Do what an accepted plugin-browser row means.
    ///
    /// Two of the three verbs are preferences written to the user's settings
    /// file and reported as such. They deliberately do not unload the plugin:
    /// its commands, skills and hooks were registered on the manager at
    /// startup, and taking those back mid-session would leave the registry
    /// pointing at a plugin that no longer answers. The message says "next
    /// session" for the same reason.
    pub(super) fn act_on_plugin_choice(
        &self,
        choice: crate::session_lists::PluginChoice,
        ui_state: &mut codape_ui::state::UiState,
    ) {
        use crate::session_lists::PluginChoice;

        let path = Self::user_settings_path();
        match choice {
            PluginChoice::Inspect(name) => {
                let body = self.plugin_detail(&name);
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
                let enabled = !plugin_prefs::PluginPrefs::load(&path).is_enabled(&name);
                match plugin_prefs::write_flag(&path, &name, "enabled", enabled) {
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
                let favorite = !plugin_prefs::PluginPrefs::load(&path).is_favorite(&name);
                match plugin_prefs::write_flag(&path, &name, "favorite", favorite) {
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
    fn open_plugin_source_field(ui_state: &mut codape_ui::state::UiState) {
        use codape_ui::overlay::{Overlay, TextInput};
        ui_state.overlays.push(Overlay::TextInput(TextInput::new(
            "Install a plugin from (directory, git remote, archive URL, or marketplace name)",
            "",
            crate::session_lists::PLUGIN_INSTALL_KEY,
        )));
    }

    /// Queue the install of the source just typed, and start it.
    ///
    /// The same deferred path `/plugin install <source>` takes, so the browser
    /// and the command cannot drift: `CommandDeferred::PluginInstall` is what
    /// both produce, and `spawn_deferred_work` is what runs it off the frame
    /// that is drawing the spinner.
    pub(super) fn start_plugin_install(
        &mut self,
        source: &str,
        ui_state: &mut codape_ui::state::UiState,
    ) {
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

    /// What a plugin contributes, as the inspect row prints it.
    fn plugin_detail(&self, name: &str) -> String {
        let Some(manager) = self.host.plugins.manager.as_ref() else {
            return format!("No plugin manager in this session, so {name} has no details.");
        };
        let Some(handle) = manager.get_plugin(name) else {
            return format!("Plugin {name} is not loaded in this session.");
        };
        let prefs = plugin_prefs::PluginPrefs::load(&Self::user_settings_path());
        let list = |values: &[String]| {
            if values.is_empty() {
                "none".to_string()
            } else {
                values.join(", ")
            }
        };
        format!(
            "{name} {version}\n\
             State:   {state:?}\n\
             Path:    {path}\n\
             Commands: {commands}\n\
             Skills:   {skills}\n\
             Loads in new sessions: {enabled}\n\
             Pinned: {favorite}",
            version = handle.version,
            state = handle.state,
            path = handle.path.display(),
            commands = list(&handle.commands),
            skills = list(&handle.skills),
            enabled = if prefs.is_enabled(name) { "yes" } else { "no" },
            favorite = if prefs.is_favorite(name) { "yes" } else { "no" },
        )
    }

    /// Install a plugin from the same sources `codape plugin install` accepts.
    ///
    /// A bare name is a marketplace listing and is resolved against the
    /// configured marketplaces; anything else — a directory, a git remote, a
    /// `github:` shorthand, an archive URL — is a source, which
    /// `PluginManager::install_from_source` handles. This is the classification
    /// the CLI subcommand performs in `run_plugin`; doing it here is what lets
    /// `/plugin install` work at all instead of refusing.
    pub(super) async fn install_plugin_from(cwd: &str, source: &str) -> String {
        use codape_plugins::plugins::{MarketplacePlugin, PluginSource};

        let install_dir = std::path::Path::new(cwd).join(".codape/plugins");
        let manager = Arc::new(crate::orchestrator::plugin_manager_with_signing_key());

        // Marketplaces are registered on this manager so a bare name resolves.
        // The settings files are read rather than the startup context: this
        // path must work in a session started before any marketplace phase.
        let service = codape_config::settings::ConfigService::new(
            codape_config::config_home().join("settings.json"),
            crate::orchestrator::StartupOrchestrator::find_project_config(cwd),
        )
        .with_local_config_path(std::path::Path::new(cwd).join(".codape/settings.local.json"));
        let host = service.load_plugin_host_config();
        if let Some(plugins) = host.plugins.as_ref()
            && let Err(error) = manager.apply_options_from_settings(plugins)
        {
            tracing::warn!(%error, "plugin userConfig was not applied before install");
        }
        let marketplaces =
            crate::orchestrator::StartupOrchestrator::configured_marketplaces(&host.marketplaces);
        crate::orchestrator::StartupOrchestrator::register_marketplaces(&manager, &marketplaces);

        let detected = PluginSource::detect(source);
        let result = if detected.is_marketplace() {
            if marketplaces.is_empty() {
                return format!(
                    "Could not install '{source}': that is a marketplace plugin name, but no \
                     marketplace is configured. Pass a source instead — a directory, a git URL, \
                     a `github:owner/repo` shorthand, or an archive URL."
                );
            }
            manager.install_plugin_by_name(source, &install_dir).await
        } else {
            // `install_plugin` routes a non-marketplace listing to the same
            // path; going through it keeps the one entry point that records
            // the listing's name and version.
            let listing = MarketplacePlugin {
                name: source.to_string(),
                version: "latest".into(),
                url: source.to_string(),
                description: String::new(),
            };
            manager.install_plugin(&listing, &install_dir).await
        };

        match result {
            Ok(path) => {
                // Commands, skills and hooks from a newly installed plugin
                // reach a live session only after a restart; say so rather
                // than let the person wonder why `/plugin components` is
                // unchanged.
                format!(
                    "Installed to {}. Its commands, skills and hooks load on the next \
                     session.",
                    path.display()
                )
            }
            Err(error) => format!("Installation failed: {error}"),
        }
    }
}
