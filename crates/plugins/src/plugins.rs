//! Plugin manager — loading, handles, marketplace reconciliation.

use crate::declarations::{
    ToolTypeSchema, builtin_tools_declaration_with_results, engine_declaration, mcp_declaration,
    tsconfig_declaration,
};
use crate::runtime::PluginProcess;
use crate::wasm_runtime::PluginWasmInstance;
use dashmap::DashMap;
use ed25519_dalek::Verifier;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use tokio::sync::Mutex as TokioMutex;

use components::MAX_PLUGIN_BINARY_BYTES;
use components::declared_type_paths;
use components::insert_unique_component;
use components::is_loopback_host;
use components::normalize_binary_component;
use components::normalize_channel_component;
use components::normalize_lsp_component;
use components::normalize_script_component;
use components::normalize_visual_component;
use components::parse_json_or_text;
use components::read_component_text;
use components::validate_types_declaration;
use components::validate_types_path;
use components::write_exported_declaration;
use marketplace::checkout_rev;
use marketplace::github_clone_url;
use marketplace::validate_git_url;
use pins::copy_dir_recursive;
use pins::is_full_commit_sha;
use pins::run_git;

mod components_api;
mod install;
mod reconciler;
mod supervision;

pub use reconciler::*;

mod manifest;
pub use manifest::*;

mod options;
pub use options::*;

mod marketplace;
pub use marketplace::*;

mod pins;
pub use pins::*;

mod components;

mod channels;
pub use channels::*;

mod typeregistry;
pub use typeregistry::*;

/// Manages all loaded plugins and marketplace state.
#[derive(Debug)]
pub struct PluginManager {
    /// Loaded plugins.
    plugins: DashMap<String, PluginHandle>,
    /// Active plugin processes (for process-runtime plugins).
    pub(crate) active_processes: DashMap<String, PluginProcess>,
    /// Active WASM plugin instances (for wasm-runtime plugins).
    pub(crate) active_wasm_instances: DashMap<String, PluginWasmInstance>,
    /// Marketplace connections.
    marketplaces: DashMap<String, MarketplaceConnection>,
    /// Whether a refresh is needed (new plugins installed).
    needs_refresh: AtomicBool,
    /// Plugin base directories.
    plugin_dirs: Vec<PathBuf>,
    /// Optional allowlist of trusted marketplace domains.
    marketplace_allowlist: Vec<String>,
    /// Current application version for compatibility checks.
    app_version: String,
    /// Install locks — prevents concurrent installs of the same plugin.
    install_locks: DashMap<String, Arc<TokioMutex<()>>>,
    /// Optional Ed25519 public key for signature verification (hex-encoded 32 bytes).
    public_key: Option<String>,
    /// `userConfig` values the host has resolved, per plugin.
    plugin_options: DashMap<String, HashMap<String, String>>,
    /// Live sinks subscribed to plugin channels, keyed by channel name.
    channel_sinks: DashMap<String, Vec<Arc<dyn ChannelSink>>>,
    /// Sequence counter for channel notifications.
    channel_sequence: AtomicU64,
    /// Callback that re-spawns a plugin a retry recovered, if the host set one.
    restart_handler: Option<PluginRestartHandler>,
}

impl Default for PluginManager {
    fn default() -> Self {
        Self::new()
    }
}

impl PluginManager {
    /// Create a new plugin manager.
    #[must_use]
    pub fn new() -> Self {
        Self {
            plugins: DashMap::new(),
            active_processes: DashMap::new(),
            active_wasm_instances: DashMap::new(),
            marketplaces: DashMap::new(),
            needs_refresh: AtomicBool::new(false),
            plugin_dirs: Vec::new(),
            marketplace_allowlist: Vec::new(),
            app_version: env!("CARGO_PKG_VERSION").to_string(),
            install_locks: DashMap::new(),
            public_key: None,
            plugin_options: DashMap::new(),
            channel_sinks: DashMap::new(),
            channel_sequence: AtomicU64::new(0),
            restart_handler: None,
        }
    }

    /// Set the application version for compatibility checks.
    pub fn set_app_version(&mut self, version: impl Into<String>) {
        self.app_version = version.into();
    }

    /// Supply a value for one of a plugin's `userConfig` options.
    ///
    /// The host resolves these — from its own configuration, or from the OS
    /// keychain, which is why a `sensitive` value arriving here as an
    /// unresolved `keyring://` reference is refused rather than injected.
    pub fn set_plugin_option(&self, plugin: &str, key: &str, value: impl Into<String>) {
        self.plugin_options
            .entry(plugin.to_string())
            .or_default()
            .insert(key.to_string(), value.into());
    }

    /// The `userConfig` values supplied for a plugin.
    #[must_use]
    pub fn plugin_options(&self, plugin: &str) -> HashMap<String, String> {
        self.plugin_options
            .get(plugin)
            .map(|e| e.value().clone())
            .unwrap_or_default()
    }

    /// Apply host-resolved `userConfig` values for every plugin at once.
    ///
    /// This is the settings-backed entry point: the host reads its own
    /// configuration (a settings file, the keychain, or an environment it
    /// controls), resolves the values, and hands the result here. Values are
    /// merged into whatever was already supplied, with the map winning.
    pub fn apply_options_from_map(&self, options: &HashMap<String, HashMap<String, String>>) {
        for (plugin, values) in options {
            let mut entry = self.plugin_options.entry(plugin.clone()).or_default();
            for (key, value) in values {
                entry.insert(key.clone(), value.clone());
            }
        }
    }

    /// Apply host-resolved values for one plugin, replacing the previous set.
    pub fn apply_options(&self, plugin: &str, values: impl IntoIterator<Item = (String, String)>) {
        let values: HashMap<String, String> = values.into_iter().collect();
        self.plugin_options.insert(plugin.to_string(), values);
    }

    /// Apply `userConfig` values from a settings-shaped JSON document.
    ///
    /// Accepts `{"plugins": {"<plugin>": {"options": {...}}}}`, which is the
    /// shape a settings file uses for per-plugin options, and the flatter
    /// `{"pluginOptions": {"<plugin>": {...}}}`. Scalar values are stringified
    /// exactly as they would be for the environment; an object or array is an
    /// error, because it has no environment-variable form and silently dropping
    /// it would leave the plugin thinking an option was configured.
    ///
    /// Returns how many values were applied.
    pub fn apply_options_from_settings(&self, settings: &Value) -> Result<usize, String> {
        // Three shapes reach this method: the full settings document
        // (`{"plugins": {name: {"options": ...}}}`), the legacy
        // `{"pluginOptions": {name: {...}}}`, and the `plugins` map itself
        // (what `PluginHostSettings::plugins` carries). The last shape was
        // silently ignored, so host-configured `userConfig` never reached a
        // plugin process.
        let per_plugin: Vec<(String, &Value)> =
            if let Some(plugins) = settings.get("plugins").and_then(Value::as_object) {
                plugins
                    .iter()
                    .filter_map(|(name, entry)| Some((name.clone(), entry.get("options")?)))
                    .collect()
            } else if let Some(options) = settings.get("pluginOptions").and_then(Value::as_object) {
                options
                    .iter()
                    .map(|(name, options)| (name.clone(), options))
                    .collect()
            } else if let Some(plugins) = settings.as_object() {
                plugins
                    .iter()
                    .filter_map(|(name, entry)| Some((name.clone(), entry.get("options")?)))
                    .collect()
            } else {
                Vec::new()
            };

        let mut applied = 0;
        for (plugin, options) in per_plugin {
            let options = options.as_object().ok_or_else(|| {
                format!("settings for plugin '{plugin}' must map option names to scalar values")
            })?;
            let mut values = HashMap::new();
            for (key, value) in options {
                let text = value_to_env_string(value).ok_or_else(|| {
                    format!("plugin '{plugin}' option '{key}' must be a string, number or boolean")
                })?;
                values.insert(key.clone(), text);
                applied += 1;
            }
            let mut entry = self.plugin_options.entry(plugin).or_default();
            entry.extend(values);
        }
        Ok(applied)
    }

    /// Register the callback a successful [`Self::retry_failed_plugins`] uses
    /// to re-spawn a plugin.
    ///
    /// A retry that only marks a plugin `Active` without spawning it is a
    /// plugin Codape reports as loaded but cannot run. With a handler set, the
    /// plugin becomes `Active` only after the handler returns `Ok(())`.
    pub fn set_restart_handler(
        &mut self,
        handler: impl Fn(&str) -> Result<(), String> + Send + Sync + 'static,
    ) {
        self.restart_handler = Some(PluginRestartHandler::new(handler));
    }

    /// Remove the restart callback, if any.
    pub fn clear_restart_handler(&mut self) {
        self.restart_handler = None;
    }

    /// Set the marketplace domain allowlist.
    pub fn set_marketplace_allowlist(&mut self, domains: Vec<String>) {
        self.marketplace_allowlist = domains;
    }

    /// Add a plugin directory to search.
    pub fn add_plugin_dir(&mut self, path: PathBuf) {
        self.plugin_dirs.push(path);
    }

    /// Discover plugins in registered directories.
    pub fn discover(&self) -> Vec<PluginManifest> {
        let mut found = Vec::new();
        for dir in &self.plugin_dirs {
            if !dir.exists() {
                continue;
            }
            if let Ok(entries) = std::fs::read_dir(dir) {
                for entry in entries.flatten() {
                    let manifest_path = entry.path().join("plugin.json");
                    if manifest_path.exists() {
                        // A manifest that does not parse is reported, not
                        // skipped in silence: the plugin simply not appearing
                        // is the hardest failure for an author to diagnose.
                        match std::fs::read_to_string(&manifest_path)
                            .map_err(|e| e.to_string())
                            .and_then(|content| {
                                serde_json::from_str::<PluginManifest>(&content)
                                    .map_err(|e| e.to_string())
                            }) {
                            Ok(manifest) => found.push(manifest),
                            Err(e) => tracing::warn!(
                                manifest = %manifest_path.display(),
                                "ignoring plugin: {e}"
                            ),
                        }
                    }
                }
            }
        }
        found
    }

    /// Load a discovered plugin.
    ///
    /// Skips loading if the plugin's `min_version` is incompatible.
    /// For process-runtime plugins, spawns the subprocess asynchronously.
    pub fn load_plugin(&self, manifest: PluginManifest, path: PathBuf) {
        manifest.warn_unimplemented_fields();

        if !self.is_version_compatible(manifest.min_version.as_deref()) {
            tracing::warn!(
                plugin = %manifest.name,
                min_version = ?manifest.min_version,
                app_version = %self.app_version,
                "skipping plugin: incompatible version"
            );
            let handle = PluginHandle {
                name: manifest.name.clone(),
                version: manifest.version.clone(),
                state: PluginState::Error(format!(
                    "requires Codape >= {} (current: {})",
                    manifest.min_version.as_deref().unwrap_or("unknown"),
                    self.app_version
                )),
                path,
                commands: Vec::new(),
                skills: Vec::new(),
                hooks: manifest.hooks.clone(),
                agents: manifest.agents.clone(),
                mcp_servers: manifest.mcp_servers.clone(),
                output_styles: manifest.output_styles.clone(),
                themes: manifest.themes.clone(),
                workflows: manifest.workflows.clone(),
                monitors: manifest.monitors.clone(),
                lsp_servers: manifest.lsp_servers.clone(),
                channels: manifest.channels.clone(),
                binaries: manifest.binaries.clone(),
                types: manifest.types.clone(),
                settings: manifest.settings.clone(),
                experimental: manifest.experimental,
                retry_count: 0,
                max_retries: 3,
                verified: false,
                last_retry_at: None,
            };
            self.plugins.insert(handle.name.clone(), handle);
            return;
        }

        let handle = PluginHandle {
            name: manifest.name.clone(),
            version: manifest.version.clone(),
            state: PluginState::Active,
            path,
            commands: manifest.commands.clone(),
            skills: manifest.skills.clone(),
            hooks: manifest.hooks.clone(),
            agents: manifest.agents.clone(),
            mcp_servers: manifest.mcp_servers.clone(),
            output_styles: manifest.output_styles.clone(),
            themes: manifest.themes.clone(),
            workflows: manifest.workflows.clone(),
            monitors: manifest.monitors.clone(),
            lsp_servers: manifest.lsp_servers.clone(),
            channels: manifest.channels.clone(),
            binaries: manifest.binaries.clone(),
            types: manifest.types.clone(),
            settings: manifest.settings.clone(),
            experimental: manifest.experimental.clone(),
            retry_count: 0,
            max_retries: 3,
            // A plugin loaded from a directory has no archive to check, so
            // nothing about it was verified. Only an install against a
            // configured key sets this.
            verified: false,
            last_retry_at: None,
        };
        self.plugins.insert(manifest.name.clone(), handle);

        // Spawn process plugins asynchronously (only if a tokio runtime is available)
        if manifest.runtime == RuntimeType::Process {
            let name = manifest.name;
            if tokio::runtime::Handle::try_current().is_ok() {
                tokio::spawn(async move {
                    tracing::debug!(
                        plugin = %name,
                        "process plugin loaded; spawn via PluginManager::spawn_plugin()"
                    );
                });
            }
        }
    }

    /// Unload a plugin, stop its runtime, and clean up its directory.
    pub fn unload_plugin(&self, name: &str) -> bool {
        // Stop the process first (only if a tokio runtime is available)
        if let Some((_, mut process)) = self.active_processes.remove(name)
            && tokio::runtime::Handle::try_current().is_ok()
        {
            drop(tokio::spawn(async move {
                let _ = process.terminate().await;
            }));
        }

        // Remove WASM instance if present
        let _ = self.active_wasm_instances.remove(name);

        if let Some((_, handle)) = self.plugins.remove(name) {
            // Clean up plugin directory if it exists
            if handle.path.exists()
                && let Err(e) = std::fs::remove_dir_all(&handle.path)
            {
                tracing::warn!("failed to remove plugin directory for '{}': {e}", name);
            }
            self.needs_refresh.store(true, Ordering::SeqCst);
            true
        } else {
            false
        }
    }

    /// Spawn a process plugin's subprocess and perform initialize handshake.
    ///
    /// Discovers commands and skills dynamically from the plugin process.
    ///
    /// A failure is recorded on the plugin as [`PluginState::Error`], which is
    /// what gives [`Self::retry_failed_plugins`] something real to retry. A
    /// success marks the plugin `Active`.
    pub async fn spawn_plugin(&self, name: &str) -> Result<(), String> {
        match self.spawn_plugin_inner(name).await {
            Ok(()) => {
                if let Some(mut entry) = self.plugins.get_mut(name) {
                    entry.state = PluginState::Active;
                    entry.retry_count = 0;
                }
                Ok(())
            }
            Err(e) => {
                self.set_plugin_state(name, PluginState::Error(e.clone()));
                Err(e)
            }
        }
    }

    async fn spawn_plugin_inner(&self, name: &str) -> Result<(), String> {
        let handle = self
            .plugins
            .get(name)
            .ok_or_else(|| format!("plugin '{name}' not found"))?;

        let manifest_path = handle.path.join("plugin.json");
        let manifest: PluginManifest = if manifest_path.exists() {
            let content = std::fs::read_to_string(&manifest_path)
                .map_err(|e| format!("failed to read plugin.json: {e}"))?;
            serde_json::from_str(&content)
                .map_err(|e| format!("failed to parse plugin.json: {e}"))?
        } else {
            return Err(format!("plugin '{name}' missing plugin.json"));
        };

        if manifest.runtime == RuntimeType::Wasm {
            // Resolve `userConfig` exactly as for a process plugin. The
            // values are handed to the module through the `codape.user_config`
            // import rather than an environment, because a WASM module has no
            // environment. Errors (a missing required option, a plaintext
            // default for a secret, an unresolved `keyring://` reference) stop
            // the spawn before anything is compiled.
            let provided = self.plugin_options(name);
            let option_values = manifest
                .resolve_options(&provided, |key| std::env::var(key).ok())
                .map_err(|e| format!("plugin '{name}' userConfig: {e}"))?;

            let wasm_file = manifest.entrypoint.as_deref().unwrap_or("plugin.wasm");
            let wasm_path = handle.path.join(wasm_file);

            let mut instance = PluginWasmInstance::new_with_options(&wasm_path, option_values)
                .map_err(|e| format!("failed to load WASM plugin '{name}': {e}"))?;

            instance
                .initialize()
                .map_err(|e| format!("WASM plugin '{name}' initialize failed: {e}"))?;

            let discovered_commands: Vec<String> = match instance.list_commands() {
                Ok(cmds) => cmds.into_iter().map(|c| c.name).collect(),
                Err(e) => {
                    tracing::warn!(plugin = %name, "failed to list commands: {e}");
                    manifest.commands.clone()
                }
            };

            let discovered_skills: Vec<String> = match instance.list_skills() {
                Ok(skills) => skills.into_iter().map(|s| s.name).collect(),
                Err(e) => {
                    tracing::warn!(plugin = %name, "failed to list skills: {e}");
                    manifest.skills.clone()
                }
            };

            drop(handle);
            if let Some(mut entry) = self.plugins.get_mut(name) {
                entry.commands = discovered_commands;
                entry.skills = discovered_skills;
            }

            self.active_wasm_instances
                .insert(name.to_string(), instance);
            tracing::info!(plugin = %name, "WASM plugin loaded successfully");
            return Ok(());
        }

        if manifest.runtime != RuntimeType::Process {
            return Err(format!(
                "plugin '{}' has unsupported runtime '{}'",
                name, manifest.runtime
            ));
        }

        // Resolve userConfig, then build the environment and the entrypoint
        // from it. A required option with no value, or a sensitive option
        // configured in a way we will not accept, stops the spawn: a plugin
        // that silently runs without the secret it asked for is worse than one
        // that does not run at all.
        let provided = self.plugin_options(name);
        let option_values = manifest
            .resolve_options(&provided, |key| std::env::var(key).ok())
            .map_err(|e| format!("plugin '{name}' userConfig: {e}"))?;
        let env = manifest.build_env(&option_values);

        // Determine entrypoint
        let entrypoint = manifest.entrypoint.as_deref().unwrap_or("bin/plugin");
        let entrypoint = substitute_user_config(entrypoint, &option_values);

        // Split entrypoint into command and args (supports "node index.js")
        let parts: Vec<&str> = entrypoint.split_whitespace().collect();
        if parts.is_empty() {
            return Err(format!("plugin '{name}' has empty entrypoint"));
        }

        let cmd = parts[0].to_string();
        let args: Vec<String> = parts[1..]
            .iter()
            .map(std::string::ToString::to_string)
            .collect();

        let mut process = PluginProcess::new(cmd, args, env, handle.path.clone());

        process.spawn()?;
        process.initialize().await?;

        // Discover commands and skills dynamically
        let discovered_commands: Vec<String> = match process.list_commands().await {
            Ok(cmds) => cmds.into_iter().map(|c| c.name).collect(),
            Err(e) => {
                tracing::warn!(plugin = %name, "failed to list commands: {e}");
                manifest.commands.clone()
            }
        };

        let discovered_skills: Vec<String> = match process.list_skills().await {
            Ok(skills) => skills.into_iter().map(|s| s.name).collect(),
            Err(e) => {
                tracing::warn!(plugin = %name, "failed to list skills: {e}");
                manifest.skills.clone()
            }
        };

        // Update handle with discovered commands/skills
        drop(handle);
        if let Some(mut entry) = self.plugins.get_mut(name) {
            entry.commands = discovered_commands;
            entry.skills = discovered_skills;
        }

        self.active_processes.insert(name.to_string(), process);
        tracing::info!(plugin = %name, "process plugin spawned successfully");
        Ok(())
    }

    /// Stop a plugin's runtime (process or wasm).
    pub async fn stop_plugin(&self, name: &str) -> bool {
        let process_stopped = if let Some((_, mut process)) = self.active_processes.remove(name) {
            if let Err(e) = process.terminate().await {
                tracing::warn!(plugin = %name, "failed to terminate process: {e}");
            }
            true
        } else {
            false
        };
        let wasm_stopped = self.active_wasm_instances.remove(name).is_some();

        process_stopped || wasm_stopped
    }

    /// Find the first active plugin that provides the given command.
    #[must_use]
    pub fn find_plugin_for_command(&self, command_name: &str) -> Option<String> {
        for entry in &self.plugins {
            if entry.commands.iter().any(|c| c == command_name) {
                return Some(entry.key().clone());
            }
        }
        None
    }

    /// Execute a command on an active plugin (process or wasm).
    pub async fn execute_command(
        &self,
        plugin_name: &str,
        command_name: &str,
        args: &[String],
    ) -> Result<String, String> {
        if let Some(mut entry) = self.active_processes.get_mut(plugin_name) {
            let result = entry.execute_command(command_name, args).await;
            let alive = entry.is_running();
            drop(entry);
            if !alive {
                self.active_processes.remove(plugin_name);
                self.set_plugin_state(
                    plugin_name,
                    PluginState::Error("plugin process exited unexpectedly".into()),
                );
            }
            return result;
        }
        if let Some(mut entry) = self.active_wasm_instances.get_mut(plugin_name) {
            return entry.execute_command(command_name, args);
        }
        Err(format!(
            "plugin '{plugin_name}' is not running (no active process or wasm instance)"
        ))
    }

    /// Execute a skill on an active plugin (process or wasm).
    pub async fn execute_skill(
        &self,
        plugin_name: &str,
        skill_name: &str,
        context: &Value,
    ) -> Result<String, String> {
        if let Some(mut entry) = self.active_processes.get_mut(plugin_name) {
            let result = entry.execute_skill(skill_name, context).await;
            let alive = entry.is_running();
            drop(entry);
            if !alive {
                self.active_processes.remove(plugin_name);
                self.set_plugin_state(
                    plugin_name,
                    PluginState::Error("plugin process exited unexpectedly".into()),
                );
            }
            return result;
        }
        if let Some(mut entry) = self.active_wasm_instances.get_mut(plugin_name) {
            return entry.execute_skill(skill_name, context);
        }
        Err(format!(
            "plugin '{plugin_name}' is not running (no active process or wasm instance)"
        ))
    }

    /// Mark that a refresh is needed.
    pub fn mark_needs_refresh(&self) {
        self.needs_refresh.store(true, Ordering::SeqCst);
    }

    /// Clear the refresh flag.
    pub fn clear_refresh_flag(&self) {
        self.needs_refresh.store(false, Ordering::SeqCst);
    }

    /// Check if a refresh is needed.
    #[must_use]
    pub fn needs_refresh(&self) -> bool {
        self.needs_refresh.load(Ordering::Relaxed)
    }
}

/// How long to wait before the next recovery attempt.
///
/// Exponential from a second and capped at a minute: long enough that a
/// half-written plugin file has settled, short enough that a plugin which
/// becomes usable is picked up without a restart.
#[must_use]
fn retry_backoff(retry_count: u32) -> std::time::Duration {
    let seconds = 1u64 << retry_count.min(6);
    std::time::Duration::from_secs(seconds.min(60))
}

#[cfg(test)]
mod tests;
