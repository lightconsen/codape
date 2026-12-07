//! Subcommand handlers: auth, doctor, update, mcp, plugin, telemetry, serve, gateway.

use crate::daemon;
use anyhow::{Context, Result, bail};
#[cfg(feature = "enterprise")]
use codape_config::config_home;
#[cfg(feature = "enterprise")]
use codape_config::{
    LoadingBarrier, RemoteManagedSettings, RemoteManagedSettingsClient, RemoteSettingsManager,
};

use super::StartupOrchestrator;
use super::settings_merge::plugin_manager_with_signing_key;

/// Strip ANSI escape sequences and control characters from text an
/// out-of-process surface printed to the raw terminal.
///
/// The TUI is covered by ratatui's per-glyph filtering; headless paths
/// (`println!`) are not, and server-provided text that reached them could
/// inject ESC/OSC sequences — clipboard writes, window retitles, forged
/// prompts.
#[must_use]
pub fn sanitize_for_terminal(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' {
            if chars.peek() == Some(&'[') {
                chars.next();
                for c in chars.by_ref() {
                    if c.is_ascii_alphabetic() {
                        break;
                    }
                }
            } else if chars.peek() == Some(&']') {
                chars.next();
                // OSC: terminated by BEL, or by ESC followed by backslash.
                // A flag instead of a peek — `chars` is already borrowed by
                // the drain loop.
                let mut escape = false;
                for c in chars.by_ref() {
                    if escape {
                        escape = c != '\\';
                        if c == '\\' {
                            break;
                        }
                        continue;
                    }
                    if c == '\u{7}' {
                        break;
                    }
                    escape = c == '\u{1b}';
                }
            }
            continue;
        }
        if c.is_control() && c != '\n' && c != '\t' {
            continue;
        }
        out.push(c);
    }
    out
}

/// One-line preview of a user message for the `--resume` summary.
///
/// The 77-byte budget can land inside a multi-byte character; a raw byte
/// slice panics, and the release profile aborts on panic — so any CJK
/// message over 80 bytes made sessions unrecoverable.
pub(super) fn resume_message_preview(text: &str) -> String {
    if text.len() > 80 {
        format!(
            "{}...",
            codape_core::text_utils::truncate_on_char_boundary(text, 77)
        )
    } else {
        text.to_string()
    }
}

/// Run the teleport rendezvous service until the process is stopped.
///
/// A session shared with `/teleport --share` is uploaded here, and any machine
/// pointed at this service with `CODAPE_TELEPORT_URL` can join it. The
/// service keeps no history: a share lives until it is revoked or its time to
/// live runs out.
pub(super) async fn run_teleport_service(port: u16, ttl_secs: u64) -> Result<()> {
    let ttl = std::time::Duration::from_secs(ttl_secs);
    let auth = codape_server::ServiceAuth::from_env();
    let service = codape_server::teleport::TeleportService::with_ttl(port, ttl).with_auth(auth);
    println!(
        "Serving teleport shares on port {port}/teleport/shares (ttl {ttl_secs}s). \
         Point clients at it with CODAPE_TELEPORT_URL."
    );
    service.run().await.map_err(|error| anyhow::anyhow!(error))
}

/// Type-check the exported plugin declarations and report what the compiler said.
///
/// This is the on-demand half of the startup check: the same compiler, the
/// same outcome, but printed for a person and with an exit status.
pub(super) fn run_plugin_typecheck(dir: Option<std::path::PathBuf>) {
    let root = dir.unwrap_or_else(|| codape_config::config_home().join("plugin-types"));
    let outcome =
        codape_plugins::typecheck::typecheck(&root, codape_plugins::typecheck::DEFAULT_TIMEOUT);
    match &outcome {
        codape_plugins::typecheck::TypeCheckOutcome::Passed => {
            println!("{}: {}", root.display(), outcome.summary());
        }
        codape_plugins::typecheck::TypeCheckOutcome::Failed(diagnostics) => {
            println!("{} type error(s) in {}", diagnostics.len(), root.display());
            for diagnostic in diagnostics {
                println!("  {}", diagnostic.render());
            }
            std::process::exit(1);
        }
        // "Unavailable" is not a failure: there was nothing to check with, and
        // saying "failed" would blame the plugin for the host's toolchain.
        codape_plugins::typecheck::TypeCheckOutcome::Unavailable(reason) => {
            println!("nothing checked: {reason}");
        }
        codape_plugins::typecheck::TypeCheckOutcome::TimedOut(limit) => {
            eprintln!("the compiler did not finish within {}s", limit.as_secs());
            std::process::exit(2);
        }
    }
}

/// Run the bridge gateway until the process is stopped.
///
/// One process serves the control plane a worker registers with and pulls
/// assignments from, the endpoint an operator submits work to, and the
/// per-environment frame mailbox that carries session output and permission
/// requests to that operator (and the answers back).
pub(super) async fn run_gateway(port: u16) -> Result<()> {
    println!(
        "Serving the bridge gateway on port {port} \
         (/api/environments/register, /api/environments/<env>/assignments, \
         /api/environments/<env>/frames)."
    );
    let auth = codape_server::ServiceAuth::from_env();
    codape_server::gateway::GatewayServer::new(port)
        .with_auth(auth)
        .run()
        .await
        .map_err(|error| anyhow::anyhow!(error))
}
impl StartupOrchestrator {
    // Retained `async`: the startup/dispatch pipeline awaits these on the current
    // task, and removing it cascades into unnecessary_wraps/unused_self.
    #[allow(clippy::unused_async, clippy::unused_async_trait_impl)]
    pub(super) async fn run_serve_stop(&self) -> Result<()> {
        match daemon::stop_daemon() {
            Ok(msg) => {
                println!("{msg}");
                Ok(())
            }
            Err(e) => bail!("{e}"),
        }
    }

    // Retained `async`: the startup/dispatch pipeline awaits these on the current
    // task, and removing it cascades into unnecessary_wraps/unused_self.
    #[allow(clippy::unused_async, clippy::unused_async_trait_impl)]
    pub(super) async fn run_serve_status(&self) -> Result<()> {
        println!("{}", daemon::serve_status());
        Ok(())
    }

    // Retained `async`: the startup/dispatch pipeline awaits these on the current
    // task, and removing it cascades into unnecessary_wraps/unused_self.
    #[allow(clippy::unused_async, clippy::unused_async_trait_impl)]
    pub(super) async fn run_agents(&self, detailed: bool) -> Result<()> {
        println!("Built-in agents:");
        if detailed {
            println!("  general_purpose   - General multi-step tasks");
            println!("  explore           - Codebase exploration (quick/medium/very_thorough)");
            println!("  plan              - Implementation planning");
            println!("  verification      - Review and verification");
            println!("  claude_code_guide - Questions about Claude Code");
            println!("  statusline_setup  - Status line configuration");
        } else {
            println!(
                "  general_purpose  explore  plan  verification  claude_code_guide  statusline_setup"
            );
        }

        // Custom agents are user files; listing them is the discoverability
        // half of resolving `--agent <name>` and the Agent tool's `agent`.
        let custom = codape_agents::custom_agents::load_custom_agents_for_project(
            std::path::Path::new(&self.ctx.input.cwd),
        );
        let mut names: Vec<&str> = custom.keys().map(String::as_str).collect();
        names.sort_unstable();
        println!();
        println!(
            "Custom agents (~/.codape/agents/, {}/.codape/agents/):",
            self.ctx.input.cwd
        );
        if names.is_empty() {
            println!("  none configured");
        } else if detailed {
            for name in names {
                if let Some(def) = custom.get(name) {
                    let tools = if def.allowed_tools.is_empty() {
                        "all tools".to_string()
                    } else {
                        def.allowed_tools.join(", ")
                    };
                    let summary = def
                        .description
                        .as_deref()
                        .or_else(|| def.system_prompt.lines().next())
                        .unwrap_or("");
                    println!("  {name:<17} - {summary} (tools: {tools})");
                }
            }
        } else {
            println!("  {}", names.join("  "));
        }
        Ok(())
    }

    // Retained `async`: the startup/dispatch pipeline awaits these on the current
    // task, and removing it cascades into unnecessary_wraps/unused_self.
    #[allow(clippy::unused_async, clippy::unused_async_trait_impl)]
    pub(super) async fn run_auth(&self) -> Result<()> {
        let mut config = codape_core::provider_config::ProviderConfig::from_env();
        // Apply CLI --api-key override if present
        if let Some(key) = self.api_key_from_settings() {
            config.set_anthropic_api_key(key.into());
        }
        let mut providers = Vec::new();
        if config.anthropic.is_some() {
            providers.push("Anthropic");
        }
        if config.openai.is_some() {
            providers.push("OpenAI");
        }
        if config.groq.is_some() {
            providers.push("Groq");
        }
        if !config.custom.is_empty() {
            providers.push("Custom");
        }
        if providers.is_empty() {
            println!("No API providers configured.");
            println!("Set ANTHROPIC_API_KEY, OPENAI_API_KEY, or GROQ_API_KEY.");
        } else {
            println!("Authenticated providers: {}", providers.join(", "));
        }
        Ok(())
    }

    // Retained `async`: the startup/dispatch pipeline awaits these on the current
    // task, and removing it cascades into unnecessary_wraps/unused_self.
    #[allow(clippy::unused_async, clippy::unused_async_trait_impl)]
    pub(super) async fn run_doctor(&self) -> Result<()> {
        println!("Codape Doctor");
        println!("==============");
        let checks = [
            (
                "API key configured",
                Self::try_create_api_client(
                    self.api_key_from_settings(),
                    self.prompt_caching_from_settings(),
                    self.provider_settings(),
                )
                .is_some(),
            ),
            (
                "Settings file exists",
                codape_config::config_home().join("settings.json").exists(),
            ),
            (
                "Working directory accessible",
                std::env::current_dir().is_ok(),
            ),
        ];
        let mut issues = 0;
        for (name, ok) in &checks {
            let status = if *ok { "OK" } else { "FAIL" };
            println!("  [{status}] {name}");
            if !ok {
                issues += 1;
            }
        }
        if issues == 0 {
            println!("\nAll checks passed.");
        } else {
            println!("\n{issues} check(s) failed.");
        }
        Ok(())
    }

    pub(super) async fn run_update(&self, check: bool) -> Result<()> {
        use crate::{self_update, version};
        let report =
            match self_update::update(self_update::UpdateOptions { check_only: check }).await {
                Ok(report) => report,
                Err(error) => {
                    eprintln!("Update failed: {error}");
                    std::process::exit(1);
                }
            };
        match &report.installed {
            Some(path) => println!(
                "Updated {} -> {} at {}",
                report.current,
                report.latest.as_deref().unwrap_or("the latest release"),
                path.display()
            ),
            None => match (report.update_available, &report.latest) {
                (true, Some(latest)) => println!(
                    "New version available: {latest} (current: {}). Run `codape update` to install it.",
                    report.current
                ),
                (true, None) => println!(
                    "A newer version may be available; the release lookup did not return one."
                ),
                (false, Some(latest)) => println!("Codape is up to date ({latest})."),
                (false, None) => println!("Codape is up to date."),
            },
        }
        version::record_check_time();
        Ok(())
    }

    #[allow(clippy::unused_async)]
    pub(super) async fn run_mcp(&self, action: Option<crate::cli::McpAction>) -> Result<()> {
        let mcp_path = self
            .ctx
            .mcp
            .config_path
            .clone()
            .unwrap_or_else(|| std::path::Path::new(&self.ctx.input.cwd).join(".mcp.json"));
        match action {
            Some(crate::cli::McpAction::List) => {
                println!("Configured MCP servers:");
                if mcp_path.exists() {
                    match codape_mcp::config::McpConfig::load(&mcp_path) {
                        Ok(config) => {
                            if config.mcp_servers.is_empty() {
                                println!("  (none)");
                            } else {
                                for (name, srv) in &config.mcp_servers {
                                    if let Some(url) = &srv.url {
                                        println!("  {name}: {:?} {url}", srv.transport);
                                    } else {
                                        println!(
                                            "  {name}: {} {}",
                                            srv.command,
                                            srv.args.join(" ")
                                        );
                                    }
                                }
                            }
                        }
                        Err(e) => println!("  Error loading config: {e}"),
                    }
                } else {
                    println!("  No MCP config found at {}", mcp_path.display());
                }
            }
            Some(crate::cli::McpAction::Add {
                name,
                command,
                url,
                transport,
                header,
            }) => {
                let mut config = if mcp_path.exists() {
                    codape_mcp::config::McpConfig::load(&mcp_path)
                        .unwrap_or_else(|_| codape_mcp::config::McpConfig::new())
                } else {
                    codape_mcp::config::McpConfig::new()
                };
                let added = if let Some(url) = url {
                    let transport = match transport.as_deref().unwrap_or("http") {
                        "http" | "streamable-http" => codape_mcp::config::McpTransport::Http,
                        "sse" => codape_mcp::config::McpTransport::Sse,
                        other => {
                            println!("Error: unsupported transport '{other}' (use http or sse)");
                            return Ok(());
                        }
                    };
                    let mut headers = std::collections::HashMap::new();
                    for entry in &header {
                        let Some((key, value)) = entry.split_once('=') else {
                            println!("Error: --header expects KEY=VALUE, got '{entry}'");
                            return Ok(());
                        };
                        headers.insert(key.trim().to_string(), value.trim().to_string());
                    }
                    config.add_remote_server(name.clone(), url, transport, headers)
                } else if let Some(command) = command {
                    config.add_stdio_server(name.clone(), &command)
                } else {
                    Err("give a command or --url".to_string())
                };
                match added {
                    Ok(()) => match config.save(&mcp_path) {
                        Ok(()) => println!("Added MCP server '{name}' to {}", mcp_path.display()),
                        Err(e) => println!("Error saving config: {e}"),
                    },
                    Err(e) => println!("Error: {e}"),
                }
            }
            Some(crate::cli::McpAction::Remove { name }) => {
                let mut config = if mcp_path.exists() {
                    codape_mcp::config::McpConfig::load(&mcp_path)
                        .unwrap_or_else(|_| codape_mcp::config::McpConfig::new())
                } else {
                    codape_mcp::config::McpConfig::new()
                };
                if config.remove_server(&name).is_some() {
                    match config.save(&mcp_path) {
                        Ok(()) => {
                            println!("Removed MCP server '{name}' from {}", mcp_path.display());
                        }
                        Err(e) => println!("Error saving config: {e}"),
                    }
                } else {
                    println!("MCP server '{name}' not found in config.");
                }
            }
            Some(crate::cli::McpAction::Test { name }) => {
                if !mcp_path.exists() {
                    println!("No MCP config found at {}", mcp_path.display());
                    return Ok(());
                }
                let config = match codape_mcp::config::McpConfig::load(&mcp_path) {
                    Ok(config) => config,
                    Err(e) => {
                        println!("Error loading config: {e}");
                        return Ok(());
                    }
                };
                let Some(server_config) = config.mcp_servers.get(&name).cloned() else {
                    println!("MCP server '{name}' not found in config.");
                    return Ok(());
                };

                // Start exactly the named server. `load_config` inserts it
                // into a fresh manager, so unrelated or broken servers in the
                // same config file cannot affect this test.
                let mut selected = codape_mcp::config::McpConfig::new();
                selected.mcp_servers.insert(name.clone(), server_config);
                let manager = codape_mcp::manager::McpManager::new();
                manager.load_config(&selected);
                manager.start_all().await;

                let running = manager.is_running(&name);
                let tools: Vec<codape_mcp::proxy::McpToolInfo> = manager
                    .list_tool_info()
                    .into_iter()
                    .filter(|tool| tool.server == name)
                    .collect();
                let status = manager.get_server(&name).map_or_else(
                    || "not registered".to_string(),
                    |server| format!("{:?}", server.status),
                );

                // Always tear the connection down, including on failure.
                manager.stop_all().await;

                if !running {
                    bail!(
                        "MCP server '{name}' did not start (status: {status}). \
                         Check the command/URL and the server's stderr."
                    );
                }

                // "Started", not "connected": a stdio process can be alive
                // while its initialize handshake failed. The tool count below
                // is the evidence of whether it is actually usable.
                println!("MCP server '{name}' started (status: {status}).");
                println!("Tools discovered: {}", tools.len());
                for tool in &tools {
                    if tool.description.trim().is_empty() {
                        println!(
                            "  {} (server: {}, tool: {})",
                            tool.qualified_name(),
                            tool.server,
                            tool.name
                        );
                    } else {
                        println!("  {} — {}", tool.qualified_name(), tool.description.trim());
                    }
                }
            }
            Some(crate::cli::McpAction::ExportToken { server, output }) => {
                // The output is a credential; say so on stderr so a pipe into
                // a log or a terminal scrollback is a conscious choice.
                eprintln!("Exporting a credential for {server}. Treat the output as a secret.");
                if let Err(error) = crate::mcp_tokens::export(&server, output.as_deref()) {
                    println!("Error: {error}");
                }
            }
            Some(crate::cli::McpAction::ImportToken { server, file }) => {
                match crate::mcp_tokens::import(&server, file.as_deref()) {
                    Ok(()) => println!("Imported the token for {server}."),
                    Err(error) => println!("Error: {error}"),
                }
            }
            Some(crate::cli::McpAction::Serve(_)) => {
                // `codape mcp serve` is opened in `main`, before startup, so
                // that nothing has printed to stdout ahead of the JSON-RPC
                // stream. Reaching this arm means something was placed before
                // the subcommand (`codape --directory DIR mcp serve`), so the
                // hand-written check did not recognise it and the stream would
                // carry this process's startup output. Refuse rather than open
                // a server whose first frame is not a frame.
                bail!(
                    "`codape mcp serve` must be the first arguments: an MCP client reads \
                     stdout as protocol, so no other option or startup output may precede \
                     it. Run `codape mcp serve --directory <DIR> --permissions <MODE>` instead."
                );
            }
            None => {
                println!(
                    "Usage: codape mcp <list|add|remove|test|export-token|import-token|serve>"
                );
            }
        }
        Ok(())
    }

    #[allow(clippy::unused_async)]
    pub(super) async fn run_plugin(&self, action: Option<crate::cli::PluginAction>) -> Result<()> {
        let install_dir = std::path::Path::new(&self.ctx.input.cwd).join(".codape/plugins");
        // Installing is an explicit act of trust in the workspace: the person
        // named the source themselves. Record it, or the session that follows
        // the install — headless runs cannot answer the trust prompt — skips
        // the plugin the install just wrote, and "installed but never runs"
        // is the worse half of the consent gate.
        if matches!(action, Some(crate::cli::PluginAction::Install { .. })) {
            let record_path = codape_config::trust_record_path(&codape_config::config_home());
            let mut record = codape_config::TrustRecord::load(&record_path);
            let key = self.ctx.input.cwd.clone();
            if record.decision(&key) != Some(true) {
                record.set(&key, true);
                if let Err(error) = record.save(&record_path) {
                    tracing::warn!(
                        %error,
                        "could not record the workspace trust the install implies"
                    );
                }
            }
        }
        match action {
            Some(crate::cli::PluginAction::List) => {
                if let Some(ref pm) = self.ctx.plugins.manager {
                    let plugins = pm.list_plugins();
                    if plugins.is_empty() {
                        println!("No plugins installed.");
                    } else {
                        println!("Installed plugins:");
                        for name in plugins {
                            println!("  {name}");
                        }
                    }
                } else {
                    println!("No plugins installed.");
                }
            }
            Some(crate::cli::PluginAction::Install { source }) => {
                println!("Installing plugin from '{source}'...");
                let manager = plugin_manager_with_signing_key();
                // Read plugin host configuration from the settings files
                // directly. `ctx.plugins.settings`/`ctx.config.marketplaces` are
                // populated by the startup phases, but this subcommand must
                // also work when it is reached without them.
                let plugin_host = self.plugin_host_config_service().load_plugin_host_config();
                let plugin_settings = self.ctx.plugins.settings.clone().or(plugin_host.plugins);
                // Resolve host `userConfig` values before installing; the
                // install path consults them when materialising the plugin.
                if let Some(plugins) = plugin_settings.as_ref() {
                    match manager.apply_options_from_settings(plugins) {
                        Ok(count) => tracing::info!(
                            "applied userConfig for {count} plugin option(s) before install"
                        ),
                        Err(error) => tracing::warn!("plugin userConfig ignored: {error}"),
                    }
                }
                // Settings-configured marketplaces first, then the startup
                // view, then the legacy environment pair; duplicates collapse
                // in `configured_marketplaces`. Registration happens on the
                // same manager that performs the install, so a bare name
                // resolves against these marketplaces.
                let mut configured = plugin_host.marketplaces;
                configured.extend(self.ctx.config.marketplaces.iter().cloned());
                let marketplaces = Self::configured_marketplaces(&configured);
                Self::register_marketplaces(&manager, &marketplaces);

                // A bare name is a marketplace listing; a URL, git remote, or
                // existing directory is a source. `PluginSource` is the same
                // classifier `install_plugin` uses internally.
                let detected = codape_plugins::plugins::PluginSource::detect(&source);
                let result = if detected.is_marketplace() {
                    manager.install_plugin_by_name(&source, &install_dir).await
                } else {
                    let plugin = codape_plugins::plugins::MarketplacePlugin {
                        name: source.clone(),
                        version: "latest".into(),
                        url: source.clone(),
                        description: String::new(),
                    };
                    manager.install_plugin(&plugin, &install_dir).await
                };
                match result {
                    Ok(path) => println!("Plugin installed to: {}", path.display()),
                    // A failed install must not exit 0: scripts and CI read
                    // the status, and a refusal that reports success is a
                    // refusal nobody acts on.
                    Err(e) => {
                        println!("Installation failed: {e}");
                        return Err(anyhow::anyhow!("plugin install failed: {e}"));
                    }
                }
            }
            Some(crate::cli::PluginAction::Uninstall { name }) => {
                println!("Uninstalling plugin '{name}'...");
                if let Some(ref pm) = self.ctx.plugins.manager {
                    if pm.unload_plugin(&name) {
                        // Remove plugin directory
                        let plugin_dir = install_dir.join(&name);
                        if plugin_dir.exists() {
                            match std::fs::remove_dir_all(&plugin_dir) {
                                Ok(()) => println!("Plugin '{name}' uninstalled."),
                                Err(e) => println!("Failed to remove plugin directory: {e}"),
                            }
                        } else {
                            println!("Plugin '{name}' removed from registry.");
                        }
                    } else {
                        println!("Plugin '{name}' not found.");
                    }
                } else {
                    println!("No plugin manager available.");
                }
            }
            Some(crate::cli::PluginAction::Update) => {
                println!("Updating plugins...");
                let manager = plugin_manager_with_signing_key();
                let reconciler =
                    codape_plugins::plugins::MarketplaceReconciler::with_auto_install_enabled(
                        300,
                        Self::plugin_auto_install_enabled(),
                    );
                match reconciler.reconcile(&manager, Some(&install_dir)).await {
                    Ok(report) => {
                        println!(
                            "Update complete: {} new, {} updated, {} removed",
                            report.new_count, report.updated_count, report.removed_count
                        );
                    }
                    Err(e) => println!("Update failed: {e}"),
                }
            }
            Some(crate::cli::PluginAction::Marketplace(action)) => {
                return Self::run_plugin_marketplace(action);
            }
            None => {
                println!("Usage: codape plugin <list|install|uninstall|update|marketplace>");
            }
        }
        Ok(())
    }

    /// `codape plugin marketplace` — the command-line half of the
    /// in-session `/plugin marketplace`.
    ///
    /// Both go through [`MarketplaceSetting::validated`], so the rules for
    /// what may be written to `settings.json` are decided once. The file is
    /// edited as raw JSON rather than through [`Settings`]: `marketplaces` is
    /// not a field of that struct (it configures the plugin host), and
    /// round-tripping the whole file through it would drop every key the
    /// struct does not carry.
    pub(super) fn run_plugin_marketplace(action: crate::cli::MarketplaceAction) -> Result<()> {
        let dir = codape_config::config_home();
        match action {
            crate::cli::MarketplaceAction::List => {
                let entries = Self::read_marketplace_entries(&dir)?;
                if entries.is_empty() {
                    println!(
                        "No marketplaces configured.\nAdd one with: codape plugin marketplace add <name> <https-url>"
                    );
                } else {
                    println!("Configured marketplaces:");
                    for (name, url) in entries {
                        println!("  {name}  {url}");
                    }
                }
            }
            crate::cli::MarketplaceAction::Add { name, url } => {
                let setting = codape_config::MarketplaceSetting::validated(&name, &url)
                    .map_err(|error| anyhow::anyhow!("{error}"))?;
                let mut entries = Self::read_marketplace_entries(&dir)?;
                entries.retain(|(existing, _)| *existing != setting.name);
                entries.push((setting.name.clone(), setting.url.clone()));
                Self::write_marketplace_entries(&dir, &entries)?;
                println!(
                    "Marketplace '{}' saved to {}.",
                    setting.name,
                    dir.join("settings.json").display()
                );
            }
            crate::cli::MarketplaceAction::Remove { name } => {
                let mut entries = Self::read_marketplace_entries(&dir)?;
                let before = entries.len();
                entries.retain(|(existing, _)| *existing != name);
                if entries.len() == before {
                    return Err(anyhow::anyhow!("no marketplace named '{name}'"));
                }
                Self::write_marketplace_entries(&dir, &entries)?;
                println!("Marketplace '{name}' removed.");
            }
        }
        Ok(())
    }

    /// The `marketplaces` array from the user settings file, as name/url pairs.
    ///
    /// A malformed file is an error here rather than an empty list: `add` and
    /// `remove` rewrite the file wholesale, and starting from an empty reading
    /// of an unparseable file would delete every other key in it.
    pub(super) fn read_marketplace_entries(dir: &std::path::Path) -> Result<Vec<(String, String)>> {
        let path = dir.join("settings.json");
        let Ok(content) = std::fs::read_to_string(&path) else {
            return Ok(Vec::new());
        };
        let value: serde_json::Value = serde_json::from_str(&content)
            .with_context(|| format!("{} is not valid JSON", path.display()))?;
        let entries = value
            .get("marketplaces")
            .and_then(|value| value.as_array())
            .map(|entries| {
                entries
                    .iter()
                    .filter_map(|entry| {
                        let name = entry.get("name")?.as_str()?.to_string();
                        let url = entry.get("url")?.as_str()?.to_string();
                        Some((name, url))
                    })
                    .collect()
            })
            .unwrap_or_default();
        Ok(entries)
    }

    /// Replace the `marketplaces` array, leaving every other key untouched.
    pub(super) fn write_marketplace_entries(
        dir: &std::path::Path,
        entries: &[(String, String)],
    ) -> Result<()> {
        std::fs::create_dir_all(dir)?;
        let path = dir.join("settings.json");
        let mut value: serde_json::Value = match std::fs::read_to_string(&path) {
            Ok(content) => serde_json::from_str(&content)
                .with_context(|| format!("{} is not valid JSON", path.display()))?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                serde_json::json!({})
            }
            Err(error) => return Err(error.into()),
        };
        let array: Vec<serde_json::Value> = entries
            .iter()
            .map(|(name, url)| serde_json::json!({ "name": name, "url": url }))
            .collect();
        let Some(object) = value.as_object_mut() else {
            return Err(anyhow::anyhow!(
                "{} does not hold a JSON object",
                path.display()
            ));
        };
        object.insert("marketplaces".to_string(), serde_json::Value::Array(array));
        // Written through a temporary file and renamed, so a crash mid-write
        // cannot leave a half-written settings.json that the next startup
        // parses as empty.
        let temporary = path.with_extension("json.tmp");
        std::fs::write(&temporary, serde_json::to_string_pretty(&value)?)?;
        std::fs::rename(&temporary, &path)?;
        Ok(())
    }

    // Retained `async`: the startup/dispatch pipeline awaits these on the current
    // task, and removing it cascades into unnecessary_wraps/unused_self.
    #[allow(clippy::unused_async, clippy::unused_async_trait_impl)]
    pub(super) async fn run_auto_mode(&self) -> Result<()> {
        println!("Auto-mode settings:");
        let memory_dir = std::path::Path::new(&self.ctx.input.cwd).join(".codape/memory");
        let dream_config_path = memory_dir.join("dream_config.json");
        if dream_config_path.exists() {
            match std::fs::read_to_string(&dream_config_path) {
                Ok(content) => {
                    println!("  Config file: {}", dream_config_path.display());
                    println!("  {content}");
                }
                Err(e) => println!("  Config exists but unreadable: {e}"),
            }
        } else {
            println!("  Auto-dream: disabled (no config found)");
            println!("  Use /auto-dream enable inside the REPL to enable.");
        }
        Ok(())
    }

    /// Inspect telemetry state without uploading anything.
    // Retained `async`: the startup/dispatch pipeline awaits these on the current
    // task, and removing it cascades into unnecessary_wraps/unused_self.
    #[allow(clippy::unused_async, clippy::unused_async_trait_impl)]
    pub(super) async fn run_telemetry(
        &self,
        action: Option<crate::cli::TelemetryAction>,
    ) -> Result<()> {
        match action {
            Some(crate::cli::TelemetryAction::PreviewCrash { file }) => {
                let (verbose, strict) = self.telemetry_redaction_modes();
                Self::preview_crash(file, verbose, strict)
            }
            None => {
                println!("Usage: codape telemetry preview-crash [FILE]");
                Ok(())
            }
        }
    }

    /// Print the exact wire payload the uploader would send for one crash.
    ///
    /// The pending file is read but not removed or ingested, and nothing is
    /// uploaded. `verbose` and `strict` come from
    /// [`telemetry_redaction_modes`](Self::telemetry_redaction_modes), which
    /// resolves them the way the uploader does — settings included.
    pub(super) fn preview_crash(
        file: Option<std::path::PathBuf>,
        verbose: bool,
        strict: bool,
    ) -> Result<()> {
        let pending_dir = codape_config::config_home().join("crashes").join("pending");
        let path = match file {
            Some(path) => path,
            None => Self::latest_pending_crash(&pending_dir)?.ok_or_else(|| {
                anyhow::anyhow!("no pending crash reports in {}", pending_dir.display())
            })?,
        };

        let bytes = std::fs::read(&path)
            .with_context(|| format!("cannot read pending crash {}", path.display()))?;
        let report: codape_telemetry::CrashReport = serde_json::from_slice(&bytes)
            .with_context(|| format!("cannot parse pending crash {}", path.display()))?;

        // The reporter supplies the ingestion modes (verbose/strict), so the
        // row shape matches what a real ingestion would have stored.
        let reporter = codape_telemetry::CrashReporter::new(pending_dir);
        let pending = reporter.pending_crash_from_report(&report);
        let payload = codape_telemetry::preview_crash_payload_with(&pending, verbose, strict);
        println!("{}", serde_json::to_string_pretty(&payload)?);
        Ok(())
    }

    /// The newest `*.json` pending crash, by modification time then name.
    pub(super) fn latest_pending_crash(
        dir: &std::path::Path,
    ) -> Result<Option<std::path::PathBuf>> {
        let entries = match std::fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => {
                return Err(anyhow::anyhow!(
                    "cannot read crash pending directory {}: {error}",
                    dir.display()
                ));
            }
        };

        let mut newest: Option<(std::time::SystemTime, std::path::PathBuf)> = None;
        for entry in entries {
            let entry = entry.with_context(|| {
                format!("cannot read crash pending directory {}", dir.display())
            })?;
            let path = entry.path();
            if path.extension().and_then(|extension| extension.to_str()) != Some("json") {
                continue;
            }
            let modified = entry
                .metadata()
                .and_then(|metadata| metadata.modified())
                .unwrap_or(std::time::SystemTime::UNIX_EPOCH);
            let replace = match &newest {
                Some((current, current_path)) => {
                    modified > *current || (modified == *current && path > *current_path)
                }
                None => true,
            };
            if replace {
                newest = Some((modified, path));
            }
        }
        Ok(newest.map(|(_, path)| path))
    }
}
