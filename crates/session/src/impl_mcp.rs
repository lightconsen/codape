//! MCP server administration and plugin installation, as slash commands
//! drive them.
//!
//! Seventh slice of the `impl ReplLoop` split.

use crate::host_structs::SessionHost;
use crate::plugin_prefs;
use std::sync::Arc;

impl SessionHost {
    /// Register an MCP server in the project's `.mcp.json`.
    ///
    /// The same file `codape mcp add` writes, so a server added from inside a
    /// session is the one the next startup reads. It does not join *this*
    /// session's tool registry: those were built at startup, and pretending
    /// otherwise would leave `/mcp` listing a server the model cannot call.
    pub fn mcp_add(cwd: &str, name: &str, target: &str, remote: bool) -> String {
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
    pub fn mcp_remove(cwd: &str, name: &str) -> String {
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
    pub async fn mcp_test(cwd: &str, name: &str) -> String {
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

    /// What a plugin contributes, as the inspect row prints it.
    pub fn plugin_detail(&self, name: &str) -> String {
        let Some(manager) = self.plugins.manager.as_ref() else {
            return format!("No plugin manager in this session, so {name} has no details.");
        };
        let Some(handle) = manager.get_plugin(name) else {
            return format!("Plugin {name} is not loaded in this session.");
        };
        let prefs = plugin_prefs::PluginPrefs::load(&crate::plugins::user_settings_path());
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
    pub async fn install_plugin_from(cwd: &str, source: &str) -> String {
        use codape_plugins::plugins::{MarketplacePlugin, PluginSource};

        let install_dir = std::path::Path::new(cwd).join(".codape/plugins");
        let manager = Arc::new(crate::plugins::plugin_manager_with_signing_key());

        // Marketplaces are registered on this manager so a bare name resolves.
        // The settings files are read rather than the startup context: this
        // path must work in a session started before any marketplace phase.
        let service = codape_config::settings::ConfigService::new(
            codape_config::config_home().join("settings.json"),
            crate::plugins::find_project_config(cwd),
        )
        .with_local_config_path(std::path::Path::new(cwd).join(".codape/settings.local.json"));
        let host = service.load_plugin_host_config();
        if let Some(plugins) = host.plugins.as_ref()
            && let Err(error) = manager.apply_options_from_settings(plugins)
        {
            tracing::warn!(%error, "plugin userConfig was not applied before install");
        }
        let marketplaces = crate::plugins::configured_marketplaces(&host.marketplaces);
        crate::plugins::register_marketplaces(&manager, &marketplaces);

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
