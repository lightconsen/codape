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

    /// Get a plugin by name.
    #[must_use]
    pub fn get_plugin(&self, name: &str) -> Option<PluginHandle> {
        self.plugins.get(name).map(|e| {
            let h = e.value();
            PluginHandle {
                name: h.name.clone(),
                version: h.version.clone(),
                state: h.state.clone(),
                path: h.path.clone(),
                commands: h.commands.clone(),
                skills: h.skills.clone(),
                hooks: h.hooks.clone(),
                agents: h.agents.clone(),
                mcp_servers: h.mcp_servers.clone(),
                output_styles: h.output_styles.clone(),
                themes: h.themes.clone(),
                workflows: h.workflows.clone(),
                monitors: h.monitors.clone(),
                lsp_servers: h.lsp_servers.clone(),
                channels: h.channels.clone(),
                binaries: h.binaries.clone(),
                types: h.types.clone(),
                settings: h.settings.clone(),
                experimental: h.experimental.clone(),
                retry_count: h.retry_count,
                max_retries: h.max_retries,
                verified: h.verified,
                last_retry_at: h.last_retry_at,
            }
        })
    }

    /// List all loaded plugin names.
    #[must_use]
    pub fn list_plugins(&self) -> Vec<String> {
        self.plugins.iter().map(|e| e.key().clone()).collect()
    }

    /// Collect the hooks contributed by active plugins for the Plugin hook tier.
    ///
    /// Only [`PluginState::Active`] plugins contribute. Each manifest's
    /// `hooks` may be a bare array (`[{ ... }, ...]`) or an object wrapping
    /// one (`{"hooks": [ ... ]}`); both are normalized and concatenated in
    /// plugin-name order, so the result does not depend on map iteration
    /// order. A malformed value is skipped with a warning naming the plugin.
    ///
    /// Returns `Some({"hooks": [...]})` when at least one hook was collected,
    /// otherwise `None`.
    #[must_use]
    pub fn plugin_hooks(&self) -> Option<Value> {
        let mut active: Vec<(String, Value)> = self
            .plugins
            .iter()
            .filter(|entry| matches!(entry.value().state, PluginState::Active))
            .filter_map(|entry| {
                entry
                    .value()
                    .hooks
                    .clone()
                    .map(|hooks| (entry.key().clone(), hooks))
            })
            .collect();
        active.sort_by(|a, b| a.0.cmp(&b.0));

        let mut collected = Vec::new();
        for (name, hooks) in active {
            let entries = match &hooks {
                Value::Array(entries) => entries.clone(),
                Value::Object(object) => {
                    if let Some(Value::Array(entries)) = object.get("hooks") {
                        entries.clone()
                    } else {
                        tracing::warn!(
                            plugin = %name,
                            "plugin hooks object has no `hooks` array; skipping"
                        );
                        continue;
                    }
                }
                _ => {
                    tracing::warn!(
                        plugin = %name,
                        "plugin hooks is neither an array nor an object; skipping"
                    );
                    continue;
                }
            };
            collected.extend(entries);
        }

        if collected.is_empty() {
            None
        } else {
            Some(serde_json::json!({ "hooks": collected }))
        }
    }

    /// Collect the agent definitions contributed by active plugins.
    ///
    /// Only [`PluginState::Active`] plugins contribute. Each manifest's
    /// `agents` may be an object mapping the declared name to its definition
    /// (`{"agents": {"reviewer": { ... }}}`) or an array of definitions that
    /// carry their own `name` (`{"agents": [{"name": "reviewer", ...}]}`).
    /// Both are normalized into `(name, definition)` pairs, ordered by plugin
    /// name and then by their order in the manifest, so the result does not
    /// depend on map iteration order. An object entry is returned as its value;
    /// an array entry is returned as written, including its `name` field.
    ///
    /// A malformed document or entry — no usable name, or a definition that
    /// is not an object — is skipped with a warning naming the plugin, rather
    /// than being dropped silently.
    #[must_use]
    pub fn plugin_agents(&self) -> Vec<(String, Value)> {
        let mut active: Vec<(String, Value)> = self
            .plugins
            .iter()
            .filter(|entry| matches!(entry.value().state, PluginState::Active))
            .filter_map(|entry| {
                entry
                    .value()
                    .agents
                    .clone()
                    .map(|agents| (entry.key().clone(), agents))
            })
            .collect();
        active.sort_by(|a, b| a.0.cmp(&b.0));

        let mut collected = Vec::new();
        for (plugin, agents) in active {
            match agents {
                Value::Object(definitions) => {
                    // Sort by name explicitly: with `serde_json`'s
                    // `preserve_order` enabled anywhere in the workspace (the
                    // MCP crate enables it), a `Map` iterates in insertion
                    // order rather than key order.
                    let mut names: Vec<&String> = definitions.keys().collect();
                    names.sort();
                    for name in names {
                        let Some(definition) = definitions.get(name) else {
                            continue;
                        };
                        if name.trim().is_empty() {
                            tracing::warn!(
                                plugin = %plugin,
                                "plugin agent has an empty name; skipping"
                            );
                            continue;
                        }
                        if !definition.is_object() {
                            tracing::warn!(
                                plugin = %plugin,
                                agent = %name,
                                "plugin agent definition is not an object; skipping"
                            );
                            continue;
                        }
                        collected.push((name.clone(), definition.clone()));
                    }
                }
                Value::Array(entries) => {
                    for (index, entry) in entries.into_iter().enumerate() {
                        let Some(object) = entry.as_object() else {
                            tracing::warn!(
                                plugin = %plugin,
                                index,
                                "plugin agent entry is not an object; skipping"
                            );
                            continue;
                        };
                        let Some(name) = object.get("name").and_then(Value::as_str) else {
                            tracing::warn!(
                                plugin = %plugin,
                                index,
                                "plugin agent entry has no string `name`; skipping"
                            );
                            continue;
                        };
                        if name.trim().is_empty() {
                            tracing::warn!(
                                plugin = %plugin,
                                index,
                                "plugin agent entry has an empty `name`; skipping"
                            );
                            continue;
                        }
                        let name = name.to_string();
                        collected.push((name, entry));
                    }
                }
                _ => tracing::warn!(
                    plugin = %plugin,
                    "plugin agents is neither an object nor an array; skipping"
                ),
            }
        }

        collected
    }

    /// Merge the MCP servers contributed by active plugins.
    ///
    /// Only [`PluginState::Active`] plugins contribute. The declared shape is
    /// an object mapping server names to their launch configuration; the
    /// servers are merged in plugin-name order so the result does not depend
    /// on map iteration order. The first definition of a server name wins: a
    /// later plugin declaring the same name is refused with a warning rather
    /// than silently replacing the earlier definition. A malformed document
    /// or entry is likewise skipped with a warning.
    ///
    /// Returns `Some({"mcpServers": { ... }})` when at least one server was
    /// collected, otherwise `None`.
    #[must_use]
    pub fn plugin_mcp_servers(&self) -> Option<Value> {
        let mut active: Vec<(String, Value)> = self
            .plugins
            .iter()
            .filter(|entry| matches!(entry.value().state, PluginState::Active))
            .filter_map(|entry| {
                entry
                    .value()
                    .mcp_servers
                    .clone()
                    .map(|servers| (entry.key().clone(), servers))
            })
            .collect();
        active.sort_by(|a, b| a.0.cmp(&b.0));

        let mut merged = serde_json::Map::new();
        for (plugin, servers) in active {
            let Value::Object(servers) = servers else {
                tracing::warn!(
                    plugin = %plugin,
                    "plugin mcpServers is not an object; skipping"
                );
                continue;
            };
            for (name, config) in servers {
                if name.trim().is_empty() {
                    tracing::warn!(
                        plugin = %plugin,
                        "plugin MCP server has an empty name; skipping"
                    );
                    continue;
                }
                if !config.is_object() {
                    tracing::warn!(
                        plugin = %plugin,
                        server = %name,
                        "plugin MCP server configuration is not an object; skipping"
                    );
                    continue;
                }
                if merged.contains_key(&name) {
                    tracing::warn!(
                        plugin = %plugin,
                        server = %name,
                        "duplicate MCP server name; refusing the later definition"
                    );
                    continue;
                }
                merged.insert(name, config);
            }
        }

        if merged.is_empty() {
            None
        } else {
            Some(serde_json::json!({ "mcpServers": merged }))
        }
    }

    /// The component value of every active plugin, in plugin-name order.
    ///
    /// The plugin directory is returned alongside the value because a
    /// relative component path resolves against it. Ordering by plugin name,
    /// not by `DashMap` iteration order, keeps every `plugin_*` accessor
    /// deterministic.
    fn active_plugin_values(
        &self,
        get: impl Fn(&PluginHandle) -> Option<Value>,
    ) -> Vec<(String, PathBuf, Value)> {
        let mut active: Vec<(String, PathBuf, Value)> = self
            .plugins
            .iter()
            .filter(|entry| matches!(entry.value().state, PluginState::Active))
            .filter_map(|entry| {
                get(entry.value())
                    .map(|value| (entry.key().clone(), entry.value().path.clone(), value))
            })
            .collect();
        active.sort_by(|a, b| a.0.cmp(&b.0));
        active
    }

    /// Merge normalized `(name, value)` pairs from active plugins.
    ///
    /// The first definition of a name wins; a later plugin declaring the same
    /// name is warned about and refused. Returns `None` when nothing was
    /// collected, so callers can distinguish "no plugin contributes" from an
    /// empty object.
    fn merge_named_components(
        &self,
        field: &str,
        get: impl Fn(&PluginHandle) -> Option<Value>,
        normalize: impl Fn(&str, &Path, &Value) -> Vec<(String, Value)>,
    ) -> Option<Value> {
        let mut merged = serde_json::Map::new();
        for (plugin, plugin_dir, value) in self.active_plugin_values(get) {
            for (name, component) in normalize(&plugin, &plugin_dir, &value) {
                insert_unique_component(&mut merged, &plugin, field, name, component);
            }
        }
        if merged.is_empty() {
            None
        } else {
            Some(Value::Object(merged))
        }
    }

    /// Merge the `settings` fragments contributed by active plugins.
    ///
    /// Only [`PluginState::Active`] plugins contribute. Each plugin's
    /// `settings` must be an object; its top-level keys are merged in
    /// plugin-name order, and the first plugin to declare a key wins — a later
    /// plugin does not silently overwrite an earlier one, and the duplicate is
    /// reported with a warning. A malformed document is skipped with a
    /// warning.
    ///
    /// This deliberately returns the raw merged fragment, not an already
    /// applied settings object. **Callers must apply the same restrictive
    /// policy they apply to project/local settings**: a plugin may not raise
    /// the permission mode, enable telemetry, or otherwise turn a
    /// user-controlled restriction off. Plugin settings are untrusted input
    /// from an installed package.
    #[must_use]
    pub fn plugin_settings(&self) -> Option<Value> {
        self.merge_named_components(
            "settings",
            |handle| handle.settings.clone(),
            |plugin, _plugin_dir, value| {
                if let Value::Object(entries) = value {
                    return entries
                        .iter()
                        .map(|(key, entry)| (key.clone(), entry.clone()))
                        .collect();
                }
                tracing::warn!(
                    plugin = %plugin,
                    "plugin settings is not an object; skipping"
                );
                Vec::new()
            },
        )
    }

    /// Merge the `outputStyles` contributed by active plugins.
    ///
    /// Accepts an object mapping style names to their values, an array of
    /// entries carrying a string `name`, or a path string. A relative path is
    /// read against the plugin directory (bounded to
    /// [`MAX_PLUGIN_COMPONENT_BYTES`]); the file becomes its parsed JSON value
    /// when it parses, otherwise a JSON string of the file text. Results merge
    /// in plugin-name order with the first definition of a name winning.
    #[must_use]
    pub fn plugin_output_styles(&self) -> Option<Value> {
        self.merge_named_components(
            "outputStyles",
            |handle| handle.output_styles.clone(),
            |plugin, plugin_dir, value| {
                normalize_visual_component(plugin, plugin_dir, "outputStyles", value)
            },
        )
    }

    /// Merge the `themes` contributed by active plugins.
    ///
    /// Accepts the same shapes as [`Self::plugin_output_styles`]. A path is
    /// read into its parsed JSON value when possible, otherwise into a JSON
    /// string of the file text; validating that the value is a theme is the UI
    /// crate's job. Merged in plugin-name order, first definition wins.
    #[must_use]
    pub fn plugin_themes(&self) -> Option<Value> {
        self.merge_named_components(
            "themes",
            |handle| handle.themes.clone(),
            |plugin, plugin_dir, value| {
                normalize_visual_component(plugin, plugin_dir, "themes", value)
            },
        )
    }

    /// Merge the `workflows` contributed by active plugins.
    ///
    /// Accepts an object mapping workflow names to their values, an array of
    /// entries carrying a string `name`, or a path string. A relative path to
    /// a `.js` (or other script) file is read against the plugin directory and
    /// returned as `{"path": ..., "script": ...}`; an inline value is returned
    /// as written. Merged in plugin-name order, first definition wins.
    #[must_use]
    pub fn plugin_workflows(&self) -> Option<Value> {
        self.merge_named_components(
            "workflows",
            |handle| handle.workflows.clone(),
            |plugin, plugin_dir, value| {
                normalize_script_component(plugin, plugin_dir, "workflows", value)
            },
        )
    }

    /// Merge the `monitors` contributed by active plugins.
    ///
    /// Accepts an object mapping monitor names to their values, an array of
    /// entries carrying a string `name`, or a path string. A relative path is
    /// read against the plugin directory; a JSON file becomes its parsed value
    /// and any other file becomes a JSON string of its text.
    ///
    /// When a manifest omits `monitors`, the reference default
    /// `<plugin>/monitors/monitors.json` is used instead, if it exists.
    /// Merged in plugin-name order, first definition wins.
    #[must_use]
    pub fn plugin_monitors(&self) -> Option<Value> {
        let mut active: Vec<(String, PathBuf, Option<Value>)> = self
            .plugins
            .iter()
            .filter(|entry| matches!(entry.value().state, PluginState::Active))
            .map(|entry| {
                (
                    entry.key().clone(),
                    entry.value().path.clone(),
                    entry.value().monitors.clone(),
                )
            })
            .collect();
        active.sort_by(|a, b| a.0.cmp(&b.0));

        let mut merged = serde_json::Map::new();
        for (plugin, plugin_dir, declared) in active {
            let value = if let Some(value) = declared {
                value
            } else {
                const DEFAULT_MONITORS: &str = "monitors/monitors.json";
                if !plugin_dir.join(DEFAULT_MONITORS).is_file() {
                    continue;
                }
                match read_component_text(&plugin_dir, DEFAULT_MONITORS) {
                    Ok(text) => parse_json_or_text(text),
                    Err(e) => {
                        tracing::warn!(
                            plugin = %plugin,
                            component = "monitors",
                            path = DEFAULT_MONITORS,
                            "cannot read default monitors file; skipping: {e}"
                        );
                        continue;
                    }
                }
            };
            for (name, monitor) in
                normalize_script_component(&plugin, &plugin_dir, "monitors", &value)
            {
                insert_unique_component(&mut merged, &plugin, "monitors", name, monitor);
            }
        }

        if merged.is_empty() {
            None
        } else {
            Some(Value::Object(merged))
        }
    }

    /// Merge the `lspServers` contributed by active plugins.
    ///
    /// Accepts an object mapping server names to configuration objects, an
    /// array of configuration objects carrying a string `name`, or a path
    /// string. A path to a `.lsp.json` file is read against the plugin
    /// directory and parsed; a file holding a map of server names to configs
    /// is merged as that map, while a single server config is keyed by the
    /// plugin name. Merged in plugin-name order, first definition wins.
    #[must_use]
    pub fn plugin_lsp_servers(&self) -> Option<Value> {
        self.merge_named_components(
            "lspServers",
            |handle| handle.lsp_servers.clone(),
            normalize_lsp_component,
        )
    }

    /// Merge the `channels` contributed by active plugins.
    ///
    /// Entries are `{ "server": ..., "displayName": ..., "userConfig": ... }`.
    /// An array is keyed by each entry's `server`; an object is keyed by its
    /// map key. An entry without a string `server` is skipped with a warning,
    /// and the entry is otherwise kept as written. Merged in plugin-name
    /// order, first definition wins.
    #[must_use]
    pub fn plugin_channels(&self) -> Option<Value> {
        self.merge_named_components(
            "channels",
            |handle| handle.channels.clone(),
            |plugin, _plugin_dir, value| normalize_channel_component(plugin, value),
        )
    }

    /// The channel declarations of active plugins, as bindings.
    ///
    /// Each binding is `(channel, plugin, server, display_name)`, in
    /// plugin-name order. The same rules as the listing apply: a channel whose
    /// entry names no server is warned about and skipped by
    /// [`normalize_channel_component`].
    fn channel_bindings(&self) -> Vec<(String, String, String, Option<String>, Value)> {
        let mut bindings = Vec::new();
        for (plugin, _dir, value) in self.active_plugin_values(|handle| handle.channels.clone()) {
            for (channel, entry) in normalize_channel_component(&plugin, &value) {
                let server = entry
                    .get("server")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                let display = entry
                    .get("displayName")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                bindings.push((channel, plugin.clone(), server, display, entry.clone()));
            }
        }
        bindings
    }

    /// The names of every MCP server the active plugins declare.
    fn configured_mcp_server_names(&self) -> std::collections::HashSet<String> {
        self.plugin_mcp_servers()
            .and_then(|value| value.get("mcpServers").cloned())
            .and_then(|value| value.as_object().cloned())
            .map(|servers| servers.into_iter().map(|(key, _)| key).collect())
            .unwrap_or_default()
    }

    /// Subscribe a sink to a channel's notifications.
    ///
    /// The channel name is the one the manifest declared. Subscribing to a
    /// channel that no active plugin declares is allowed — the declaration may
    /// arrive later — but [`Self::plugin_channel_report`] will not list it, so
    /// a caller that wants to be sure the channel exists should check the
    /// report first.
    pub fn subscribe_channel(&self, channel: &str, sink: Arc<dyn ChannelSink>) {
        self.channel_sinks
            .entry(channel.to_string())
            .or_default()
            .push(sink);
    }

    /// Remove every sink subscribed to a channel; returns how many were removed.
    pub fn unsubscribe_channel(&self, channel: &str) -> usize {
        self.channel_sinks
            .remove(channel)
            .map_or(0, |(_, sinks)| sinks.len())
    }

    /// How many sinks are subscribed to a channel.
    #[must_use]
    pub fn channel_subscribers(&self, channel: &str) -> usize {
        self.channel_sinks
            .get(channel)
            .map_or(0, |sinks| sinks.len())
    }

    /// The live state of every declared channel, in plugin-name order.
    ///
    /// A channel whose MCP server is not configured is reported as
    /// [`ChannelStatus::ServerNotConfigured`] rather than as idle: no
    /// notification can arrive for it, and saying "idle" would suggest one
    /// might.
    #[must_use]
    pub fn plugin_channel_report(&self) -> Vec<PluginChannelReport> {
        let configured = self.configured_mcp_server_names();
        self.channel_bindings()
            .into_iter()
            .map(|(channel, plugin, server, display_name, entry)| {
                let subscribers = self.channel_subscribers(&channel);
                let (delivery, delivery_error) = match ChannelDelivery::parse(&entry, &server) {
                    Ok(delivery) => (delivery, None),
                    Err(error) => {
                        tracing::warn!(
                            plugin = %plugin,
                            channel = %channel,
                            %error,
                            "plugin channel delivery was refused"
                        );
                        (None, Some(error))
                    }
                };
                // A refused delivery comes before the subscription state: the
                // channel cannot deliver at all, and "idle" would suggest that
                // subscribing is all it needs.
                let status = if delivery_error.is_some() {
                    ChannelStatus::DeliveryInvalid
                } else if !configured.contains(&server) {
                    ChannelStatus::ServerNotConfigured
                } else if subscribers == 0 {
                    ChannelStatus::Idle
                } else {
                    ChannelStatus::Subscribed
                };
                PluginChannelReport {
                    channel,
                    plugin,
                    server,
                    display_name,
                    status,
                    subscribers,
                    delivery,
                    delivery_error,
                }
            })
            .collect()
    }

    /// Route one MCP-server notification to the channels bound to that server.
    ///
    /// Every channel whose declaration names `server` receives one
    /// [`PluginChannelEvent`] per subscribed sink. Returns how many sinks
    /// received the event; `0` is an honest answer, not an error: it means no
    /// channel is bound to that server (or nothing is subscribed), and the
    /// caller should say so rather than claim the notification was delivered.
    ///
    /// The sinks are cloned out of the map before delivery, so a sink that
    /// subscribes or unsubscribes from within `deliver` cannot deadlock the
    /// manager.
    pub fn route_channel_notification(
        &self,
        server: &str,
        method: &str,
        params: Option<&Value>,
    ) -> usize {
        let mut delivered = 0;
        for (channel, plugin, bound_server, _display, _entry) in self.channel_bindings() {
            if bound_server != server {
                continue;
            }
            let sinks: Vec<Arc<dyn ChannelSink>> = self
                .channel_sinks
                .get(&channel)
                .map_or_else(Vec::new, |sinks| sinks.value().clone());
            for sink in sinks {
                let sequence = self.channel_sequence.fetch_add(1, Ordering::Relaxed);
                sink.deliver(PluginChannelEvent {
                    channel: channel.clone(),
                    plugin: plugin.clone(),
                    server: bound_server.clone(),
                    method: method.to_string(),
                    params: params.cloned(),
                    sequence,
                });
                delivered += 1;
            }
        }
        if delivered == 0 {
            tracing::debug!(
                server = %server,
                method = %method,
                "MCP notification had no subscribed plugin channel to route to"
            );
        }
        delivered
    }

    /// Merge the `binaries` declared by active plugins.
    ///
    /// The declaration is an object mapping each binary name to
    /// `{"url": ..., "sha256": ...}`. Both fields are required, and `sha256`
    /// must be a 64-character hexadecimal digest; an invalid entry is warned
    /// about and skipped. Merged in plugin-name order, first definition wins.
    ///
    /// This only *describes* the binaries. Use
    /// [`Self::fetch_plugin_binaries`] to download and verify them.
    #[must_use]
    pub fn plugin_binaries(&self) -> Option<Value> {
        self.merge_named_components(
            "binaries",
            |handle| handle.binaries.clone(),
            |plugin, _plugin_dir, value| normalize_binary_component(plugin, value),
        )
    }

    /// Download, verify, and store the binaries declared by an active plugin.
    ///
    /// Every declared binary must pass [`Self::plugin_binaries`] validation.
    /// Each is fetched over HTTPS (plain HTTP is accepted only for a loopback
    /// host, so a local test server works; the SHA-256 pin still authenticates
    /// the bytes), bounded to 64 MiB, and verified against its declared
    /// SHA-256 *before* anything is written. Verified bytes are written to
    /// `<plugin>/bin/<name>` and the paths are returned in name order.
    ///
    /// Redirects are refused: a redirect could move the download to a host the
    /// manifest did not name. Executables are never run here.
    ///
    /// # Errors
    ///
    /// Returns an error when the plugin is unknown or not active, declares no
    /// valid binaries, names an unsupported or non-HTTPS URL, is redirected,
    /// exceeds the size limit, or fails hash verification.
    pub async fn fetch_plugin_binaries(&self, plugin: &str) -> Result<Vec<PathBuf>, String> {
        // Clone what is needed and release the `DashMap` guard before the
        // first await: holding a shard lock across I/O can deadlock other
        // manager operations.
        let (plugin_dir, binaries) = {
            let entry = self
                .plugins
                .get(plugin)
                .ok_or_else(|| format!("plugin '{plugin}' is not loaded"))?;
            if !matches!(entry.value().state, PluginState::Active) {
                return Err(format!("plugin '{plugin}' is not active"));
            }
            (entry.value().path.clone(), entry.value().binaries.clone())
        };
        let Some(binaries) = binaries else {
            return Err(format!("plugin '{plugin}' declares no binaries"));
        };

        let mut entries = normalize_binary_component(plugin, &binaries);
        if entries.is_empty() {
            return Err(format!("plugin '{plugin}' declares no valid binaries"));
        }
        entries.sort_by(|a, b| a.0.cmp(&b.0));

        let client = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(std::time::Duration::from_secs(60))
            .build()
            .map_err(|e| format!("failed to build HTTP client: {e}"))?;

        let bin_dir = plugin_dir.join("bin");
        std::fs::create_dir_all(&bin_dir)
            .map_err(|e| format!("failed to create {}: {e}", bin_dir.display()))?;

        let mut fetched = Vec::new();
        for (name, entry) in entries {
            let url = entry.get("url").and_then(Value::as_str).unwrap_or_default();
            let expected = entry
                .get("sha256")
                .and_then(Value::as_str)
                .unwrap_or_default();

            let parsed = reqwest::Url::parse(url)
                .map_err(|e| format!("plugin binary '{name}' has an invalid URL '{url}': {e}"))?;
            match parsed.scheme() {
                "https" => {}
                "http" if is_loopback_host(parsed.host_str()) => {
                    // A loopback server is how tests and local development
                    // serve bytes; the SHA-256 pin still authenticates them.
                }
                "http" => {
                    return Err(format!(
                        "refusing to fetch plugin binary '{name}' over non-HTTPS URL '{url}'"
                    ));
                }
                scheme => {
                    return Err(format!(
                        "refusing to fetch plugin binary '{name}' from unsupported URL scheme \
                         '{scheme}'"
                    ));
                }
            }

            let mut response = client
                .get(url)
                .send()
                .await
                .map_err(|e| format!("failed to download plugin binary '{name}': {e}"))?;
            if response.status().is_redirection() {
                return Err(format!(
                    "refusing to follow redirect for plugin binary '{name}'"
                ));
            }
            if !response.status().is_success() {
                return Err(format!(
                    "failed to download plugin binary '{name}': HTTP {}",
                    response.status()
                ));
            }
            if let Some(length) = response.content_length()
                && length > MAX_PLUGIN_BINARY_BYTES as u64
            {
                return Err(format!(
                    "plugin binary '{name}' is {length} bytes, larger than the \
                         {MAX_PLUGIN_BINARY_BYTES} byte limit"
                ));
            }

            let mut bytes = Vec::new();
            while let Some(chunk) = response
                .chunk()
                .await
                .map_err(|e| format!("failed to read plugin binary '{name}': {e}"))?
            {
                if bytes.len() + chunk.len() > MAX_PLUGIN_BINARY_BYTES {
                    return Err(format!(
                        "plugin binary '{name}' exceeds the {MAX_PLUGIN_BINARY_BYTES} byte limit"
                    ));
                }
                bytes.extend_from_slice(&chunk);
            }

            let digest = sha256_hex(&bytes);
            if !expected.eq_ignore_ascii_case(&digest) {
                return Err(format!(
                    "plugin binary '{name}' does not match its declared SHA-256 (expected \
                     {expected}, got {digest})"
                ));
            }

            // Verification happened in memory; only now is anything written.
            let destination = bin_dir.join(&name);
            let temporary = bin_dir.join(format!(".{name}.partial"));
            std::fs::write(&temporary, &bytes)
                .map_err(|e| format!("failed to write {}: {e}", temporary.display()))?;
            if destination.exists() {
                std::fs::remove_file(&destination)
                    .map_err(|e| format!("failed to replace {}: {e}", destination.display()))?;
            }
            std::fs::rename(&temporary, &destination).map_err(|e| {
                let _ = std::fs::remove_file(&temporary);
                format!("failed to finalize {}: {e}", destination.display())
            })?;
            fetched.push(destination);
        }

        Ok(fetched)
    }

    /// The `types` declarations of active plugins, keyed by plugin name.
    ///
    /// The value is kept as written. Every declared path must be relative, must
    /// not contain `..`, and must end in `.d.ts`; a plugin with an invalid
    /// declaration is warned about and skipped entirely. Paths are relative to
    /// the plugin directory, which callers can obtain from
    /// [`Self::get_plugin`].
    #[must_use]
    pub fn plugin_types(&self) -> Option<Value> {
        self.merge_named_components(
            "types",
            |handle| handle.types.clone(),
            |plugin, _plugin_dir, value| match validate_types_declaration(value) {
                Ok(()) => vec![(plugin.to_string(), value.clone())],
                Err(e) => {
                    tracing::warn!(
                        plugin = %plugin,
                        "plugin types declaration is invalid; skipping: {e}"
                    );
                    Vec::new()
                }
            },
        )
    }

    /// Read the `.d.ts` declarations of active plugins into a registry.
    ///
    /// This is the runtime consumer for the `types` field: where
    /// [`Self::plugin_types`] only validates the declaration, this reads each
    /// declared file (bounded by [`MAX_PLUGIN_COMPONENT_BYTES`], and confined
    /// to the plugin directory) so `/plugin components` can list it. There is
    /// no LSP or tool consumer of the declaration. The declaration name is the
    /// object key when the manifest used the object shape, otherwise it is
    /// derived from the file name.
    ///
    /// There is no TypeScript execution: the file is text that is read and
    /// exposed, never compiled or type-checked. A plugin whose declaration is
    /// invalid is skipped with a warning, as in [`Self::plugin_types`]; a
    /// declared file that cannot be read is recorded in
    /// [`PluginTypeRegistry::errors`] rather than dropped silently.
    #[must_use]
    pub fn plugin_type_registry(&self) -> PluginTypeRegistry {
        let mut registry = PluginTypeRegistry::default();
        for (plugin, plugin_dir, types) in self.active_plugin_values(|handle| handle.types.clone())
        {
            if let Err(error) = validate_types_declaration(&types) {
                tracing::warn!(
                    plugin = %plugin,
                    "plugin types declaration is invalid; skipping: {error}"
                );
                continue;
            }
            for (name, path) in declared_type_paths(&plugin, &types) {
                match read_component_text(&plugin_dir, &path) {
                    Ok(source) => registry.files.push(PluginTypeFile {
                        plugin: plugin.clone(),
                        name,
                        path,
                        source,
                    }),
                    Err(error) => {
                        tracing::warn!(
                            plugin = %plugin,
                            path = %path,
                            %error,
                            "plugin types file is unreadable"
                        );
                        registry
                            .errors
                            .push((plugin.clone(), format!("{path}: {error}")));
                    }
                }
            }
        }
        registry
    }

    /// Export the host's plugin type surface and the validated `.d.ts`
    /// declarations of active plugins into `root`.
    ///
    /// Under `root` this writes:
    ///
    /// - `codape/index.d.ts` — engine and hook declarations.
    /// - `codape-tools/index.d.ts` — the builtin tool inputs and results,
    ///   generated from `tools`.
    /// - `codape-mcp/index.d.ts` — configured MCP server declarations.
    /// - `<plugin>/<file>` — each active plugin's declared `.d.ts` files.
    /// - `tsconfig.json` — a config whose `include` lists every emitted
    ///   directory.
    ///
    /// The generated declarations are the host's own type surface. The
    /// plugin-declared files are copied so a TypeScript author has one stable
    /// include root; Codape itself never executes or type-checks them.
    /// Missing or unreadable plugin files are warnings; a failure to create
    /// the root directory is an error.
    ///
    /// # Errors
    ///
    /// Returns the I/O error from creating `root`.
    pub fn export_plugin_types(
        &self,
        root: &Path,
        tools: &[ToolTypeSchema],
    ) -> Result<Vec<PathBuf>, String> {
        std::fs::create_dir_all(root)
            .map_err(|error| format!("cannot create {}: {error}", root.display()))?;

        let mut exported = Vec::new();
        let mut directory_names = Vec::new();

        let inputs: Vec<(String, Value)> = tools
            .iter()
            .map(|tool| (tool.name.clone(), tool.input_schema.clone()))
            .collect();
        let results: Vec<(String, Value)> = tools
            .iter()
            .filter_map(|tool| {
                tool.output_schema
                    .clone()
                    .map(|schema| (tool.name.clone(), schema))
            })
            .collect();

        let generated: [(&str, String); 3] = [
            ("codape", engine_declaration()),
            (
                "codape-tools",
                builtin_tools_declaration_with_results(&inputs, &results),
            ),
            ("codape-mcp", mcp_declaration()),
        ];
        for (directory, declaration) in generated {
            let destination = root.join(directory).join("index.d.ts");
            if write_exported_declaration(&destination, &declaration) {
                directory_names.push(directory.to_string());
                exported.push(destination);
            }
        }

        let mut active: Vec<(String, PathBuf, Value)> = self
            .plugins
            .iter()
            .filter(|entry| matches!(entry.value().state, PluginState::Active))
            .filter_map(|entry| {
                entry
                    .value()
                    .types
                    .clone()
                    .map(|types| (entry.key().clone(), entry.value().path.clone(), types))
            })
            .collect();
        active.sort_by(|a, b| a.0.cmp(&b.0));

        for (plugin, plugin_dir, types) in active {
            let mut relative_paths = Vec::new();
            match &types {
                Value::String(path) => relative_paths.push(path.clone()),
                Value::Array(paths) => relative_paths.extend(
                    paths
                        .iter()
                        .filter_map(|path| path.as_str().map(str::to_string)),
                ),
                Value::Object(entries) => relative_paths.extend(
                    entries
                        .values()
                        .filter_map(|path| path.as_str().map(str::to_string)),
                ),
                _ => {}
            }
            let plugin_root = root.join(&plugin);
            for relative in relative_paths {
                if let Err(error) = validate_types_path(&relative) {
                    tracing::warn!(plugin = %plugin, path = %relative, %error, "types path is invalid");
                    continue;
                }
                let content = match read_component_text(&plugin_dir, &relative) {
                    Ok(content) => content,
                    Err(error) => {
                        tracing::warn!(plugin = %plugin, path = %relative, %error, "types file is unreadable");
                        continue;
                    }
                };
                let file_name = Path::new(&relative).file_name().map_or_else(
                    || "types.d.ts".to_string(),
                    |name| name.to_string_lossy().to_string(),
                );
                let destination = plugin_root.join(file_name);
                if write_exported_declaration(&destination, &content) {
                    if !directory_names.contains(&plugin) {
                        directory_names.push(plugin.clone());
                    }
                    exported.push(destination);
                }
            }
        }

        let destination = root.join("tsconfig.json");
        if write_exported_declaration(&destination, &tsconfig_declaration(&directory_names)) {
            exported.push(destination);
        }

        Ok(exported)
    }

    /// The raw `experimental` value of each active plugin, keyed by plugin
    /// name.
    ///
    /// No shape is imposed and no key is expanded here: a caller that
    /// understands a particular key may expand `themes`, `monitors`,
    /// `outputStyles`, `syntaxHighlighting`, `evals`, or anything else the
    /// plugin declared. Expanding `experimental` is the caller's job; this
    /// accessor only exposes what was written. Merged in plugin-name order.
    #[must_use]
    pub fn plugin_experimental(&self) -> Option<Value> {
        self.merge_named_components(
            "experimental",
            |handle| handle.experimental.clone(),
            |plugin, _plugin_dir, value| vec![(plugin.to_string(), value.clone())],
        )
    }

    /// Count loaded plugins.
    #[must_use]
    pub fn len(&self) -> usize {
        self.plugins.len()
    }

    /// Whether no plugins are loaded.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.plugins.is_empty()
    }

    /// Register a marketplace connection.
    ///
    /// Validates that the URL is HTTPS and, if an allowlist is configured,
    /// that the domain is trusted.
    pub fn register_marketplace(
        &self,
        name: String,
        base_url: String,
    ) -> Result<(), MarketplaceError> {
        // Parse and validate URL structure
        let parsed =
            url::Url::parse(&base_url).map_err(|e| MarketplaceError::InvalidUrl(format!("{e}")))?;

        // Enforce HTTPS
        if parsed.scheme() != "https" {
            return Err(MarketplaceError::InsecureUrl(base_url));
        }

        // Check allowlist if configured
        if !self.marketplace_allowlist.is_empty() {
            let host = parsed.host_str().unwrap_or("");
            let allowed = self
                .marketplace_allowlist
                .iter()
                .any(|d| host == d.as_str() || host.ends_with(&format!(".{d}")));
            if !allowed {
                return Err(MarketplaceError::NotAllowed(base_url));
            }
        }

        let client = Client::builder()
            .timeout(std::time::Duration::from_secs(30))
            .build()
            .unwrap_or_default();

        // The `{name}` placeholder is substituted when the endpoint is used,
        // not formatted here.
        #[allow(clippy::literal_string_with_formatting_args)]
        self.marketplaces.insert(
            name.clone(),
            MarketplaceConnection {
                name,
                base_url,
                client,
                list_endpoint: "/api/plugins".into(),
                download_endpoint: "/api/plugins/{name}/download".into(),
            },
        );
        Ok(())
    }

    /// Register a marketplace with custom endpoint paths.
    pub fn register_marketplace_with_endpoints(
        &self,
        name: &str,
        base_url: String,
        list_endpoint: String,
        download_endpoint: String,
    ) -> Result<(), MarketplaceError> {
        self.register_marketplace(name.to_string(), base_url)?;
        if let Some(mut entry) = self.marketplaces.get_mut(name) {
            entry.list_endpoint = list_endpoint;
            entry.download_endpoint = download_endpoint;
        }
        Ok(())
    }

    /// Fetch available plugins from the marketplace.
    pub async fn fetch_marketplace_plugins(&self) -> Result<Vec<MarketplacePlugin>, String> {
        // Try each registered marketplace
        for entry in &self.marketplaces {
            let conn = entry.value();
            let url = format!("{}{}", conn.base_url, conn.list_endpoint);

            match conn.client.get(&url).send().await {
                Ok(response) => {
                    if response.status().is_success() {
                        match response.json::<Vec<MarketplacePlugin>>().await {
                            Ok(plugins) => {
                                tracing::info!(
                                    "fetched {} plugins from marketplace '{}'",
                                    plugins.len(),
                                    conn.name
                                );
                                return Ok(plugins);
                            }
                            Err(e) => {
                                tracing::warn!(
                                    "failed to parse marketplace response from '{}': {e}",
                                    conn.name
                                );
                            }
                        }
                    } else {
                        tracing::warn!(
                            "marketplace '{}' returned status {}",
                            conn.name,
                            response.status()
                        );
                    }
                }
                Err(e) => {
                    tracing::warn!("failed to connect to marketplace '{}': {e}", conn.name);
                }
            }
        }

        // Fall back to local reconciliation if no marketplace is available
        Ok(Vec::new())
    }

    /// Check if a plugin's minimum version is compatible with the current app version.
    fn is_version_compatible(&self, min_version: Option<&str>) -> bool {
        let Some(min) = min_version else {
            return true;
        };
        if let (Ok(min_v), Ok(app_v)) = (
            semver::Version::parse(min),
            semver::Version::parse(&self.app_version),
        ) {
            app_v >= min_v
        } else {
            tracing::warn!("failed to parse version strings for compatibility check");
            true // fail-open on parse error
        }
    }

    /// Extract a `.tar.gz` archive into the given directory.
    fn extract_archive(archive_bytes: &[u8], dest: &std::path::Path) -> Result<(), String> {
        let gz = flate2::read::GzDecoder::new(archive_bytes);
        let mut archive = tar::Archive::new(gz);
        archive
            .unpack(dest)
            .map_err(|e| format!("failed to extract archive: {e}"))?;
        Ok(())
    }

    /// Validate that an extracted plugin directory contains a valid `plugin.json`.
    fn validate_extracted_plugin(dir: &std::path::Path) -> Result<PluginManifest, String> {
        Self::read_manifest_dir(dir)
    }

    /// A staging directory for a source, next to the final location so the
    /// final move is a rename on the same filesystem.
    fn staging_dir(install_dir: &Path, tag: &str) -> PathBuf {
        let safe: String = tag
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                    c
                } else {
                    '_'
                }
            })
            .take(64)
            .collect();
        install_dir.join(format!(".install-{safe}"))
    }

    /// Read and parse the `plugin.json` of a plugin directory.
    fn read_manifest_dir(dir: &Path) -> Result<PluginManifest, String> {
        let manifest_path = dir.join("plugin.json");
        if !manifest_path.exists() {
            return Err(format!(
                "plugin directory {} has no plugin.json",
                dir.display()
            ));
        }
        let content = std::fs::read_to_string(&manifest_path)
            .map_err(|e| format!("failed to read plugin.json: {e}"))?;
        serde_json::from_str(&content).map_err(|e| format!("failed to parse plugin.json: {e}"))
    }

    /// Refuse a plugin name that would escape the install directory.
    ///
    /// The name comes from the plugin's own manifest, so an archive must not be
    /// able to name itself `../../etc` and have the install write there.
    fn validate_plugin_name(name: &str) -> Result<(), String> {
        if name.trim().is_empty() {
            return Err("plugin.json has an empty name".into());
        }
        if name.contains('/') || name.contains('\\') || name.contains('\0') || name == "." {
            return Err(format!(
                "plugin name '{name}' is not usable as a directory name"
            ));
        }
        Ok(())
    }

    /// Refuse an install whose `min_version` the running Codape does not meet.
    fn check_install_compatible(&self, manifest: &PluginManifest) -> Result<(), String> {
        if self.is_version_compatible(manifest.min_version.as_deref()) {
            return Ok(());
        }
        Err(format!(
            "plugin '{}' requires Codape >= {} (current: {})",
            manifest.name,
            manifest.min_version.as_deref().unwrap_or("unknown"),
            self.app_version
        ))
    }

    /// Check a source that has no archive signature to verify.
    ///
    /// Without a configured key the old behaviour stands: say that nothing was
    /// checked and install. With a key configured, an unverifiable source is
    /// accepted only when a previous trust-on-first-use install pinned exactly
    /// these contents. Otherwise the install fails closed.
    fn check_unverifiable_source(
        &self,
        name: &str,
        kind: &str,
        install_dir: &Path,
        pin: &PluginPin,
    ) -> Result<(), String> {
        if self.public_key.is_none() {
            tracing::warn!(
                plugin = %name,
                source = kind,
                "no signing key is configured, so this {kind} source cannot be verified; \
                 this plugin is installed unverified"
            );
            return Ok(());
        }

        let store = PluginPinStore::load(&install_dir.join(PIN_FILE_NAME))?;
        let Some(existing) = store.get(name) else {
            return Err(format!(
                "a signing key is configured, but a {kind} source has no archive signature \
                 to check against it; refusing to install '{name}' unless it is already pinned \
                 by trust-on-first-use (see {PIN_FILE_NAME} in {})",
                install_dir.display()
            ));
        };
        existing
            .check(pin)
            .map_err(|e| format!("a signing key is configured; {e}"))
    }

    /// A content digest of a directory, used as its trust-on-first-use pin.
    ///
    /// Relative file names and contents are hashed in sorted order, so the pin
    /// changes if a file is added, removed or edited, and does not depend on
    /// the order the filesystem lists entries in.
    fn directory_digest(dir: &Path) -> Result<String, String> {
        use sha2::Digest as _;

        fn collect(
            root: &Path,
            dir: &Path,
            out: &mut Vec<(String, PathBuf)>,
        ) -> Result<(), String> {
            let entries = std::fs::read_dir(dir)
                .map_err(|e| format!("failed to read {}: {e}", dir.display()))?;
            for entry in entries.flatten() {
                let path = entry.path();
                let file_type = entry
                    .file_type()
                    .map_err(|e| format!("failed to stat {}: {e}", path.display()))?;
                if file_type.is_dir() {
                    collect(root, &path, out)?;
                } else if file_type.is_file() {
                    let relative = path
                        .strip_prefix(root)
                        .map_err(|_| format!("{} is outside {}", path.display(), root.display()))?
                        .to_string_lossy()
                        .replace('\\', "/");
                    out.push((relative, path));
                }
            }
            Ok(())
        }

        let mut files = Vec::new();
        collect(dir, dir, &mut files)?;
        files.sort_by(|a, b| a.0.cmp(&b.0));

        let mut hasher = sha2::Sha256::new();
        for (relative, path) in files {
            let contents = std::fs::read(&path)
                .map_err(|e| format!("failed to read {}: {e}", path.display()))?;
            hasher.update(relative.as_bytes());
            hasher.update([0u8]);
            hasher.update((contents.len() as u64).to_le_bytes());
            hasher.update(&contents);
        }
        Ok(hex::encode(hasher.finalize()))
    }

    /// Install a plugin from any supported source.
    ///
    /// A marketplace listing is not handled here: it carries a version and a
    /// download URL, so it goes through [`Self::install_plugin`]. Every other
    /// source stages into a temporary directory under `install_dir` and is
    /// moved into place with a single rename, so a failed install never leaves
    /// a half-written plugin behind.
    pub async fn install_from_source(
        &self,
        source: &PluginSource,
        install_dir: &Path,
    ) -> Result<PathBuf, String> {
        match source {
            PluginSource::Marketplace { name } => Err(format!(
                "'{name}' is a marketplace listing; install it with install_plugin, which \
                 carries the listing's version and download URL"
            )),
            PluginSource::LocalDir(dir) => self.install_local_dir(dir, install_dir).await,
            PluginSource::Git { url, rev } => {
                self.install_git(url, rev.as_deref(), install_dir).await
            }
            PluginSource::Github { repo, rev, sha } => {
                let url = github_clone_url(repo)?;
                let rev = checkout_rev(rev.as_deref(), sha.as_deref())?;
                self.install_git(&url, rev, install_dir).await
            }
            PluginSource::GitSubdir {
                url,
                path,
                rev,
                sha,
            } => {
                self.install_git_subdir(url, path, rev.as_deref(), sha.as_deref(), install_dir)
                    .await
            }
            PluginSource::Archive { url, sha256 } => {
                self.install_archive(url, sha256.as_deref(), install_dir)
                    .await
            }
            PluginSource::Unsupported { kind } => Err(unsupported_source_reason(kind)),
        }
    }

    /// Install a plugin from a directory on this machine.
    ///
    /// The directory is copied, not moved or linked, so the source keeps
    /// working as a working copy. A directory has no archive and no commit, so
    /// there is nothing to pin: what protects it is that it is a path the user
    /// chose.
    pub async fn install_local_dir(
        &self,
        src: &Path,
        install_dir: &Path,
    ) -> Result<PathBuf, String> {
        let manifest = Self::read_manifest_dir(src)?;
        self.check_install_compatible(&manifest)?;

        // A directory has no signature, so its pin is a digest of its contents:
        // that is what lets a configured key accept a directory only after a
        // trust-on-first-use install has recorded exactly this directory.
        // Decide before copying anything, so a refused install does no work.
        let pin = PluginPin {
            sha256: Some(Self::directory_digest(src)?),
            git_commit: None,
        };
        self.check_unverifiable_source(&manifest.name, "directory", install_dir, &pin)?;

        let staged = Self::staging_dir(install_dir, &manifest.name);
        let _ = std::fs::remove_dir_all(&staged);
        std::fs::create_dir_all(install_dir)
            .map_err(|e| format!("failed to create {}: {e}", install_dir.display()))?;
        if let Err(e) = copy_dir_recursive(src, &staged) {
            let _ = std::fs::remove_dir_all(&staged);
            return Err(e);
        }

        self.finalize_install(&manifest.name, &staged, install_dir, &manifest, false, pin)
            .await
    }

    /// Install a plugin from a git repository.
    ///
    /// The clone is shallow unless `rev` is a full commit SHA, and the resolved
    /// commit becomes the plugin's pin: the next install of the same plugin has
    /// to come from that commit.
    pub async fn install_git(
        &self,
        url: &str,
        rev: Option<&str>,
        install_dir: &Path,
    ) -> Result<PathBuf, String> {
        validate_git_url(url)?;

        let staged = Self::staging_dir(install_dir, url);
        let _ = std::fs::remove_dir_all(&staged);
        std::fs::create_dir_all(install_dir)
            .map_err(|e| format!("failed to create {}: {e}", install_dir.display()))?;

        let commit = match Self::clone_git(url, rev, &staged).await {
            Ok(commit) => commit,
            Err(e) => {
                let _ = std::fs::remove_dir_all(&staged);
                return Err(e);
            }
        };

        let manifest = match Self::read_manifest_dir(&staged) {
            Ok(manifest) => manifest,
            Err(e) => {
                let _ = std::fs::remove_dir_all(&staged);
                return Err(e);
            }
        };
        if let Err(e) = self.check_install_compatible(&manifest) {
            let _ = std::fs::remove_dir_all(&staged);
            return Err(e);
        }

        let pin = PluginPin {
            sha256: None,
            git_commit: Some(commit),
        };
        if let Err(e) = self.check_unverifiable_source(&manifest.name, "git", install_dir, &pin) {
            let _ = std::fs::remove_dir_all(&staged);
            return Err(e);
        }
        self.finalize_install(&manifest.name, &staged, install_dir, &manifest, false, pin)
            .await
    }

    /// Install a plugin from a subdirectory of a git repository.
    ///
    /// The repository is cloned with the git path's rules (transport validation,
    /// no credential prompt, no inherited `GIT_DIR`), the resolved commit is what
    /// the install is pinned to, and `path` is then resolved *inside* the clone:
    /// an absolute path, a `..` that climbs out, or a symlink that leaves the
    /// checkout is refused before anything is read or copied.
    pub async fn install_git_subdir(
        &self,
        url: &str,
        path: &str,
        rev: Option<&str>,
        sha: Option<&str>,
        install_dir: &Path,
    ) -> Result<PathBuf, String> {
        validate_git_url(url)?;
        // Refuse a path that cannot be inside the clone before cloning it:
        // the check needs no repository, and an invalid path should not cost
        // a clone (or hand the caller a git error instead of the reason).
        Self::validate_subdir_path(path)?;
        let rev = checkout_rev(rev, sha)?;

        let clone_dir = Self::staging_dir(install_dir, &format!("{url}#{path}"));
        let _ = std::fs::remove_dir_all(&clone_dir);
        std::fs::create_dir_all(install_dir)
            .map_err(|e| format!("failed to create {}: {e}", install_dir.display()))?;

        let commit = match Self::clone_git(url, rev, &clone_dir).await {
            Ok(commit) => commit,
            Err(e) => {
                let _ = std::fs::remove_dir_all(&clone_dir);
                return Err(e);
            }
        };

        let subdir = match Self::resolve_subdir(&clone_dir, path) {
            Ok(subdir) => subdir,
            Err(e) => {
                let _ = std::fs::remove_dir_all(&clone_dir);
                return Err(e);
            }
        };

        let manifest = match Self::read_manifest_dir(&subdir) {
            Ok(manifest) => manifest,
            Err(e) => {
                let _ = std::fs::remove_dir_all(&clone_dir);
                return Err(e);
            }
        };
        if let Err(e) = self.check_install_compatible(&manifest) {
            let _ = std::fs::remove_dir_all(&clone_dir);
            return Err(e);
        }

        // The subdirectory is copied into its own staging directory, so
        // `finalize_install` sees exactly the same shape a git install produces
        // and the clone can be thrown away even if the move fails.
        let staged = Self::staging_dir(install_dir, &manifest.name);
        let _ = std::fs::remove_dir_all(&staged);
        if let Err(e) = copy_dir_recursive(&subdir, &staged) {
            let _ = std::fs::remove_dir_all(&staged);
            let _ = std::fs::remove_dir_all(&clone_dir);
            return Err(e);
        }
        let _ = std::fs::remove_dir_all(&clone_dir);

        let pin = PluginPin {
            sha256: None,
            git_commit: Some(commit),
        };
        if let Err(e) =
            self.check_unverifiable_source(&manifest.name, "git subdirectory", install_dir, &pin)
        {
            let _ = std::fs::remove_dir_all(&staged);
            return Err(e);
        }
        self.finalize_install(&manifest.name, &staged, install_dir, &manifest, false, pin)
            .await
    }

    /// Resolve a `git-subdir` path against a clone, refusing anything that
    /// leaves it.
    ///
    /// The name is checked twice: syntactically, so `..` and absolute paths are
    /// rejected for the reason they are dangerous, and afterwards by
    /// canonicalising, so a symlink pointing out of the checkout is caught too.
    fn resolve_subdir(clone_root: &Path, path: &str) -> Result<PathBuf, String> {
        Self::validate_subdir_path(path)?;

        let root = clone_root
            .canonicalize()
            .map_err(|e| format!("failed to resolve {}: {e}", clone_root.display()))?;
        let resolved = clone_root.join(path).canonicalize().map_err(|_| {
            format!("git-subdir path '{path}' is not a directory in the repository")
        })?;
        if !resolved.starts_with(&root) || !resolved.is_dir() {
            return Err(format!(
                "refusing git-subdir path '{path}': it does not resolve inside the repository"
            ));
        }
        Ok(resolved)
    }

    /// The syntactic half of [`Self::resolve_subdir`]: empty, absolute and
    /// `..`-traversing paths are refused without touching a clone.
    fn validate_subdir_path(path: &str) -> Result<(), String> {
        if path.trim().is_empty() {
            return Err("git-subdir source has an empty path".to_string());
        }
        for component in Path::new(path).components() {
            match component {
                std::path::Component::ParentDir => {
                    return Err(format!(
                        "refusing git-subdir path '{path}': it climbs out of the repository"
                    ));
                }
                std::path::Component::RootDir | std::path::Component::Prefix(_) => {
                    return Err(format!("refusing git-subdir path '{path}': it is absolute"));
                }
                _ => {}
            }
        }
        Ok(())
    }

    /// Clone a repository into `dest` and report the commit that landed there.
    async fn clone_git(url: &str, rev: Option<&str>, dest: &Path) -> Result<String, String> {
        let dest_arg = dest.to_string_lossy().to_string();
        let commit_rev = rev.filter(|r| is_full_commit_sha(r));

        let mut args: Vec<String> = vec!["clone".into()];
        if commit_rev.is_some() {
            // `--branch` takes a ref, not a SHA, so pinning to a commit means
            // taking the history and checking it out.
            args.push("--no-checkout".into());
        } else {
            args.push("--depth".into());
            args.push("1".into());
            if let Some(rev) = rev {
                args.push("--branch".into());
                args.push(rev.to_string());
            }
        }
        args.push("--".into());
        args.push(url.to_string());
        args.push(dest_arg.clone());

        let refs: Vec<&str> = args.iter().map(String::as_str).collect();
        run_git(&refs).await?;

        if let Some(sha) = commit_rev {
            run_git(&["-C", dest_arg.as_str(), "checkout", "--detach", sha]).await?;
        }

        let commit = run_git(&["-C", dest_arg.as_str(), "rev-parse", "HEAD"])
            .await?
            .trim()
            .to_string();

        if let Some(sha) = commit_rev
            && !commit.eq_ignore_ascii_case(sha)
        {
            return Err(format!(
                "git checkout is at {commit}, not the requested commit {sha}"
            ));
        }

        // The checkout is a snapshot now. Dropping `.git` keeps the installed
        // plugin from looking like a repository to the project around it.
        let _ = std::fs::remove_dir_all(dest.join(".git"));

        Ok(commit)
    }

    /// Install a plugin from an HTTPS archive.
    ///
    /// With a signing key configured, the detached signature is fetched from
    /// `<url>.sig` (hex-encoded) and checked against exactly the downloaded
    /// bytes. The manifest's own `signature` field is not used: the manifest is
    /// inside the archive, so it cannot sign that archive. The archive's
    /// SHA-256 is recorded as a pin.
    pub async fn install_archive(
        &self,
        url: &str,
        sha256: Option<&str>,
        install_dir: &Path,
    ) -> Result<PathBuf, String> {
        if !url.starts_with("https://") {
            return Err(format!(
                "refusing to install plugin from non-HTTPS URL '{url}'"
            ));
        }

        let client = Client::builder()
            .timeout(std::time::Duration::from_secs(30))
            .build()
            .unwrap_or_default();

        let bytes = match client.get(url).send().await {
            Ok(response) if response.status().is_success() => match response.bytes().await {
                Ok(bytes) => bytes.to_vec(),
                Err(e) => return Err(format!("failed to read plugin archive: {e}")),
            },
            Ok(response) => return Err(format!("download failed: HTTP {}", response.status())),
            Err(e) => return Err(format!("failed to download plugin archive: {e}")),
        };

        if let Some(expected) = sha256 {
            let digest = sha256_hex(&bytes);
            if !expected.eq_ignore_ascii_case(&digest) {
                return Err(format!(
                    "plugin archive does not match the requested SHA-256 (expected {expected}, \
                     got {digest})"
                ));
            }
        }

        // Only fetch the sidecar when there is a key to check it with: with no
        // key the archive is installed unverified, exactly as before.
        let signature = if self.public_key.is_some() {
            Some(Self::fetch_detached_signature(&client, url).await?)
        } else {
            None
        };

        self.install_archive_contents(&bytes, signature.as_deref(), install_dir)
            .await
    }

    /// Install an archive the caller has already fetched.
    ///
    /// `detached_signature_hex` is a signature over exactly `bytes`, supplied
    /// by the caller instead of read from a sidecar. With a public key
    /// configured it is mandatory; without one it is ignored and the install is
    /// reported as unverified.
    pub async fn install_archive_bytes(
        &self,
        bytes: &[u8],
        detached_signature_hex: Option<&str>,
        install_dir: &Path,
    ) -> Result<PathBuf, String> {
        self.install_archive_contents(bytes, detached_signature_hex, install_dir)
            .await
    }

    /// Fetch the detached signature that sits beside an archive.
    async fn fetch_detached_signature(
        client: &Client,
        archive_url: &str,
    ) -> Result<String, String> {
        let signature_url = format!("{archive_url}.sig");
        let response = client
            .get(&signature_url)
            .send()
            .await
            .map_err(|e| format!("failed to download signature '{signature_url}': {e}"))?;
        if !response.status().is_success() {
            return Err(format!(
                "plugin signature missing: '{signature_url}' returned HTTP {} but a signing key \
                 is configured",
                response.status()
            ));
        }
        let text = response
            .text()
            .await
            .map_err(|e| format!("failed to read signature '{signature_url}': {e}"))?;
        let text = text.trim();
        if text.is_empty() {
            return Err(format!(
                "plugin signature missing: '{signature_url}' is empty but a signing key is \
                 configured"
            ));
        }
        Ok(text.to_string())
    }

    /// Extract, verify and install archive bytes.
    async fn install_archive_contents(
        &self,
        bytes: &[u8],
        detached_signature_hex: Option<&str>,
        install_dir: &Path,
    ) -> Result<PathBuf, String> {
        let digest = sha256_hex(bytes);
        let staged = Self::staging_dir(
            install_dir,
            &format!("archive-{}", &digest[..16.min(digest.len())]),
        );
        let _ = std::fs::remove_dir_all(&staged);
        std::fs::create_dir_all(&staged).map_err(|e| format!("failed to create temp dir: {e}"))?;

        if let Err(e) = Self::extract_archive(bytes, &staged) {
            let _ = std::fs::remove_dir_all(&staged);
            return Err(e);
        }

        let manifest = match Self::read_manifest_dir(&staged) {
            Ok(manifest) => manifest,
            Err(e) => {
                let _ = std::fs::remove_dir_all(&staged);
                return Err(e);
            }
        };
        if let Err(e) = self.check_install_compatible(&manifest) {
            let _ = std::fs::remove_dir_all(&staged);
            return Err(e);
        }

        // The signature is detached: it covers the archive bytes, not a field
        // inside the archive (which could never be self-referential anyway).
        let verified = match self.verify_signature(bytes, detached_signature_hex) {
            Ok(check) => matches!(check, SignatureCheck::Verified),
            Err(e) => {
                let _ = std::fs::remove_dir_all(&staged);
                return Err(e);
            }
        };
        if !verified {
            tracing::warn!(
                plugin = %manifest.name,
                "installing unsigned plugin: no signing key is configured, so nothing about \
                 this archive has been checked"
            );
        }

        self.finalize_install(
            &manifest.name,
            &staged,
            install_dir,
            &manifest,
            verified,
            PluginPin {
                sha256: Some(digest),
                git_commit: None,
            },
        )
        .await
    }

    /// Take the install lock, enforce the pin, move the staged plugin into
    /// place, and record what was installed.
    async fn finalize_install(
        &self,
        name: &str,
        staged: &Path,
        install_dir: &Path,
        manifest: &PluginManifest,
        verified: bool,
        pin: PluginPin,
    ) -> Result<PathBuf, String> {
        let lock = {
            self.install_locks
                .entry(name.to_string())
                .or_insert_with(|| Arc::new(TokioMutex::new(())))
                .clone()
        };
        let _guard = lock.lock().await;

        if let Err(e) = Self::validate_plugin_name(name) {
            let _ = std::fs::remove_dir_all(staged);
            return Err(e);
        }

        let target_dir = install_dir.join(name);
        if target_dir.exists() {
            let _ = std::fs::remove_dir_all(staged);
            return Err(format!(
                "plugin '{name}' is already installed at {}",
                target_dir.display()
            ));
        }

        // Trust on first use: the first install records what it got, and later
        // installs have to match it.
        let store = match Self::check_pin(install_dir, name, &pin) {
            Ok(store) => store,
            Err(e) => {
                let _ = std::fs::remove_dir_all(staged);
                self.set_plugin_state(name, PluginState::Error(e.clone()));
                return Err(e);
            }
        };

        if let Err(e) = std::fs::rename(staged, &target_dir) {
            let _ = std::fs::remove_dir_all(staged);
            return Err(format!("failed to finalize plugin install: {e}"));
        }

        Self::record_pin(install_dir, store, name, &pin);
        manifest.warn_unimplemented_fields();

        let handle = PluginHandle {
            name: name.to_string(),
            version: manifest.version.clone(),
            state: PluginState::Active,
            path: target_dir.clone(),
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
            verified,
            last_retry_at: None,
        };
        self.plugins.insert(name.to_string(), handle);

        tracing::info!(
            plugin = %name,
            version = %manifest.version,
            path = %target_dir.display(),
            "installed plugin"
        );
        self.mark_needs_refresh();

        Ok(target_dir)
    }

    /// Load the pin store and check a candidate pin against it.
    fn check_pin(
        install_dir: &Path,
        name: &str,
        pin: &PluginPin,
    ) -> Result<PluginPinStore, String> {
        let store = PluginPinStore::load(&install_dir.join(PIN_FILE_NAME))?;
        if let Some(existing) = store.get(name) {
            existing.check(pin)?;
        }
        Ok(store)
    }

    /// Record a pin and write the store back.
    ///
    /// A pin that cannot be written does not fail the install — the plugin is
    /// already in place and correct — but it is said out loud, because the
    /// protection it would have given is now missing.
    fn record_pin(install_dir: &Path, mut store: PluginPinStore, name: &str, pin: &PluginPin) {
        if pin.is_empty() || store.get(name) == Some(pin) {
            return;
        }
        store.plugins.insert(name.to_string(), pin.clone());
        let path = install_dir.join(PIN_FILE_NAME);
        match store.save(&path) {
            Ok(()) => tracing::info!(plugin = %name, "pinned plugin contents for future installs"),
            Err(e) => tracing::warn!(
                plugin = %name,
                "installed, but the pin could not be written to {}: {e}",
                path.display()
            ),
        }
    }

    /// Install a plugin from the marketplace.
    ///
    /// Uses atomic temp-dir staging: downloads and extracts into a temporary
    /// directory, validates the structure, then renames atomically to the final
    /// location. On failure, the temporary directory is removed.
    ///
    /// Two forms are accepted:
    /// - a real [`MarketplacePlugin`] listing, whose `url` is its download URL;
    /// - a listing whose `url` is a bare plugin name, which is looked up in the
    ///   registered marketplaces. [`Self::install_plugin_by_name`] is the typed
    ///   entry point for that form.
    ///
    /// Whichever form is used, the archive's detached signature is fetched
    /// from `<download-url>.sig` when a signing key is configured.
    pub async fn install_plugin(
        &self,
        plugin: &MarketplacePlugin,
        install_dir: &Path,
    ) -> Result<PathBuf, String> {
        // `codape plugin install <source>` passes its argument through both
        // the name and the url. When that argument names a directory, a git
        // remote or an archive, install from there rather than looking it up in
        // a marketplace. A real listing's url never looks like either.
        let detected = PluginSource::detect(&plugin.url);
        if !detected.is_marketplace() {
            return self.install_from_source(&detected, install_dir).await;
        }

        // A bare string is a marketplace plugin name; anything with a scheme is
        // the download URL of an already-fetched listing.
        let marketplace_name = match &detected {
            PluginSource::Marketplace { name } if !name.contains("://") => Some(name.clone()),
            _ => None,
        };
        let plugin_name = marketplace_name
            .clone()
            .unwrap_or_else(|| plugin.name.clone());

        if marketplace_name.is_some() && self.marketplaces.is_empty() {
            return Err(format!(
                "'{plugin_name}' is a marketplace plugin name, but no marketplace is \
                 registered; call PluginManager::register_marketplace(name, base_url) first"
            ));
        }

        Self::validate_plugin_name(&plugin_name)?;
        let target_dir = install_dir.join(&plugin_name);

        // Acquire install lock for this plugin name
        let lock = {
            self.install_locks
                .entry(plugin_name.clone())
                .or_insert_with(|| Arc::new(TokioMutex::new(())))
                .clone()
        };
        let _guard = lock.lock().await;

        // Check if already installed
        if target_dir.exists() {
            return Err(format!(
                "plugin '{plugin_name}' is already installed at {}",
                target_dir.display()
            ));
        }

        // Mark as installing
        let handle = PluginHandle {
            name: plugin_name.clone(),
            version: plugin.version.clone(),
            state: PluginState::Installing,
            path: target_dir.clone(),
            commands: Vec::new(),
            skills: Vec::new(),
            hooks: None,
            agents: None,
            mcp_servers: None,
            output_styles: None,
            themes: None,
            workflows: None,
            monitors: None,
            lsp_servers: None,
            channels: None,
            binaries: None,
            types: None,
            settings: None,
            experimental: None,
            retry_count: 0,
            max_retries: 3,
            verified: false,
            last_retry_at: None,
        };
        self.plugins.insert(plugin_name.clone(), handle);

        // Create a temporary staging directory
        let temp_dir = install_dir.join(format!(".install-{plugin_name}"));
        let _ = std::fs::remove_dir_all(&temp_dir); // clean up any previous failed attempt

        if let Err(e) = std::fs::create_dir_all(&temp_dir) {
            self.set_plugin_state(
                &plugin_name,
                PluginState::Error(format!("temp dir creation failed: {e}")),
            );
            return Err(format!("failed to create temp dir: {e}"));
        }

        // Download the plugin archive. Keep the URL and client that served it
        // so the detached signature can be fetched from beside the archive.
        let archive = 'download: {
            for entry in &self.marketplaces {
                let conn = entry.value();
                // `{name}` is the template's placeholder, not a format argument.
                #[allow(clippy::literal_string_with_formatting_args)]
                let download_path = conn.download_endpoint.replace("{name}", &plugin_name);
                let url = format!("{}{}", conn.base_url, download_path);

                match conn.client.get(&url).send().await {
                    Ok(response) => {
                        if response.status().is_success() {
                            match response.bytes().await {
                                Ok(bytes) => {
                                    break 'download Some((
                                        bytes.to_vec(),
                                        url,
                                        conn.client.clone(),
                                    ));
                                }
                                Err(e) => tracing::warn!("failed to read plugin archive: {e}"),
                            }
                        }
                    }
                    Err(e) => {
                        tracing::warn!("failed to download plugin '{plugin_name}': {e}");
                    }
                }
            }
            None
        };

        let Some((bytes, download_url, client)) = archive else {
            let _ = std::fs::remove_dir_all(&temp_dir);
            self.set_plugin_state(
                &plugin_name,
                PluginState::Error("download failed from all marketplaces".into()),
            );
            return Err(format!(
                "failed to download plugin '{plugin_name}' from any marketplace"
            ));
        };

        // Extract the archive into the temp directory
        if let Err(e) = Self::extract_archive(&bytes, &temp_dir) {
            let _ = std::fs::remove_dir_all(&temp_dir);
            self.set_plugin_state(
                &plugin_name,
                PluginState::Error(format!("extraction failed: {e}")),
            );
            return Err(e);
        }

        // Validate extracted structure
        let manifest = match Self::validate_extracted_plugin(&temp_dir) {
            Ok(m) => m,
            Err(e) => {
                let _ = std::fs::remove_dir_all(&temp_dir);
                self.set_plugin_state(
                    &plugin_name,
                    PluginState::Error(format!("validation failed: {e}")),
                );
                return Err(e);
            }
        };

        // Version compatibility check
        if !self.is_version_compatible(manifest.min_version.as_deref()) {
            let _ = std::fs::remove_dir_all(&temp_dir);
            let msg = format!(
                "plugin '{plugin_name}' requires Codape >= {} (current: {})",
                manifest.min_version.as_deref().unwrap_or("unknown"),
                self.app_version
            );
            self.set_plugin_state(&plugin_name, PluginState::Error(msg.clone()));
            return Err(msg);
        }

        // Signature verification. The signature is detached (`<url>.sig`); a
        // signature inside the manifest cannot cover the archive it lives in.
        // With a configured key the detached signature is mandatory.
        let detached_signature = if self.public_key.is_some() {
            match Self::fetch_detached_signature(&client, &download_url).await {
                Ok(signature) => Some(signature),
                Err(e) => {
                    let _ = std::fs::remove_dir_all(&temp_dir);
                    self.set_plugin_state(
                        &plugin_name,
                        PluginState::Error(format!("signature verification failed: {e}")),
                    );
                    return Err(e);
                }
            }
        } else {
            None
        };
        let signature = match self.verify_signature(&bytes, detached_signature.as_deref()) {
            Ok(check) => check,
            Err(e) => {
                let _ = std::fs::remove_dir_all(&temp_dir);
                self.set_plugin_state(
                    &plugin_name,
                    PluginState::Error(format!("signature verification failed: {e}")),
                );
                return Err(e);
            }
        };
        let verified = matches!(signature, SignatureCheck::Verified);
        if !verified {
            tracing::warn!(
                plugin = %plugin_name,
                "installing unsigned plugin: no signing key is configured, so nothing about \
                 this archive has been checked"
            );
        }

        // Pin the archive's contents before anything is moved into place, so a
        // marketplace that serves different bytes the second time is refused
        // rather than installed.
        let pin = PluginPin {
            sha256: Some(sha256_hex(&bytes)),
            git_commit: None,
        };
        let store = match Self::check_pin(install_dir, &plugin_name, &pin) {
            Ok(store) => store,
            Err(e) => {
                let _ = std::fs::remove_dir_all(&temp_dir);
                self.set_plugin_state(&plugin_name, PluginState::Error(e.clone()));
                return Err(e);
            }
        };

        // Atomically rename temp dir to final location
        if let Err(e) = std::fs::rename(&temp_dir, &target_dir) {
            let _ = std::fs::remove_dir_all(&temp_dir);
            self.set_plugin_state(
                &plugin_name,
                PluginState::Error(format!("atomic rename failed: {e}")),
            );
            return Err(format!("failed to finalize plugin install: {e}"));
        }

        Self::record_pin(install_dir, store, &plugin_name, &pin);

        // Clean up the archive file if it was left in the target dir
        let archive_path = target_dir.join("plugin.tar.gz");
        if archive_path.exists() {
            let _ = std::fs::remove_file(&archive_path);
        }

        // Update state to active
        let handle = PluginHandle {
            name: plugin_name.clone(),
            version: plugin.version.clone(),
            state: PluginState::Active,
            path: target_dir.clone(),
            commands: manifest.commands,
            skills: manifest.skills,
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
            verified,
            last_retry_at: None,
        };
        self.plugins.insert(plugin_name.clone(), handle);

        tracing::info!("installed plugin '{plugin_name}' v{}", plugin.version);

        self.mark_needs_refresh();
        Ok(target_dir)
    }

    /// Install a plugin by its name in a registered marketplace.
    ///
    /// This is the production entry point for `codape plugin install <name>`:
    /// register the marketplace once (see [`Self::register_marketplace`]), then
    /// call this with the name the marketplace lists. It fails with a clear
    /// error if no marketplace is registered, instead of silently reporting a
    /// download failure.
    pub async fn install_plugin_by_name(
        &self,
        name: &str,
        install_dir: &Path,
    ) -> Result<PathBuf, String> {
        let listing = MarketplacePlugin {
            name: name.to_string(),
            version: "latest".to_string(),
            // A bare name is what install_plugin resolves against the
            // registered marketplaces.
            url: name.to_string(),
            description: String::new(),
        };
        self.install_plugin(&listing, install_dir).await
    }

    /// Set the state of a plugin by name.
    fn set_plugin_state(&self, name: &str, state: PluginState) {
        if let Some(mut entry) = self.plugins.get_mut(name) {
            entry.state = state;
        }
    }

    /// Spawn the background loop that drives [`Self::retry_failed_plugins`].
    ///
    /// The loop holds a `Weak` reference, so it does not keep the manager
    /// alive: when the session drops its last `Arc`, the next tick cannot
    /// upgrade and the task exits. The caller may detach the returned handle;
    /// it is exposed so a test can abort the loop.
    ///
    /// `interval` is how often the backoff is *checked*, not the backoff
    /// itself — [`Self::retry_failed_plugins`] decides whether enough time has
    /// passed for a particular plugin.
    #[must_use]
    pub fn spawn_retry_loop(
        self: &Arc<Self>,
        interval: std::time::Duration,
    ) -> tokio::task::JoinHandle<()> {
        let manager = Arc::downgrade(self);
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(interval);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                ticker.tick().await;
                let Some(manager) = manager.upgrade() else {
                    break;
                };
                for outcome in manager.retry_failed_plugins() {
                    if let RetryOutcome::RestartRequired(name) = outcome {
                        tracing::warn!(
                            plugin = %name,
                            "plugin recovered but no restart handler is registered; call \
                             spawn_plugin to bring it back"
                        );
                    }
                }
            }
        })
    }

    /// Retry loading plugins that are in the `Error` state.
    ///
    /// Uses exponential backoff: waits `2^retry_count` seconds before retrying.
    /// Plugins that exceed `max_retries` are left in Error state.
    ///
    /// A retry that can read the manifest again is not enough to call the
    /// plugin loaded: the runtime may never have been spawned. If a restart
    /// handler was registered with [`Self::set_restart_handler`], it is invoked
    /// and the plugin becomes `Active` only when it returns `Ok`. Without a
    /// handler the plugin becomes `Loading` and the outcome is
    /// [`RetryOutcome::RestartRequired`], so the caller knows to spawn it.
    /// Move plugins whose child process exited into `Error`.
    ///
    /// A process plugin can die while idle, not only while a command is
    /// running. Without this pass the entry would stay `Active` with a dead
    /// runtime and the retry loop would never see it. Must be called from a
    /// Tokio runtime: the child handle is a `tokio::process::Child`.
    pub fn reap_dead_plugins(&self) -> Vec<String> {
        let dead: Vec<String> = self
            .active_processes
            .iter_mut()
            .filter_map(|mut entry| (!entry.value_mut().is_running()).then(|| entry.key().clone()))
            .collect();
        for name in &dead {
            self.active_processes.remove(name);
            self.set_plugin_state(
                name,
                PluginState::Error("plugin process exited unexpectedly".into()),
            );
            tracing::warn!(plugin = %name, "plugin process exited; scheduling a retry");
        }
        dead
    }

    /// Retry plugins in the `Error` state.
    ///
    /// A plugin whose runtime crashed is reaped into `Error` by
    /// [`Self::reap_dead_plugins`]; this pass re-reads its manifest and either
    /// marks it for a caller-driven restart or reports the failure.
    pub fn retry_failed_plugins(&self) -> Vec<RetryOutcome> {
        let mut outcomes = Vec::new();

        for mut entry in self.plugins.iter_mut() {
            let plugin = entry.value_mut();
            if !matches!(plugin.state, PluginState::Error(_)) {
                continue;
            }
            if plugin.retry_count >= plugin.max_retries {
                continue;
            }

            // Back off between attempts, as the retry policy says it does: a
            // plugin whose file is still being written recovers on the next
            // attempt, and one that is broken does not get hammered.
            if let Some(last) = plugin.last_retry_at {
                let waited = chrono::Utc::now()
                    .signed_duration_since(last)
                    .to_std()
                    .unwrap_or_default();
                if waited < retry_backoff(plugin.retry_count) {
                    continue;
                }
            }

            plugin.retry_count += 1;
            plugin.last_retry_at = Some(chrono::Utc::now());
            let name = plugin.name.clone();

            // Attempt to re-read the manifest
            let manifest_path = plugin.path.join("plugin.json");
            if !manifest_path.exists() {
                plugin.state = PluginState::Error(format!(
                    "manifest missing (retry {}/{})",
                    plugin.retry_count, plugin.max_retries
                ));
                outcomes.push(RetryOutcome::StillFailed(name));
                continue;
            }

            match std::fs::read_to_string(&manifest_path) {
                Ok(content) => match serde_json::from_str::<PluginManifest>(&content) {
                    Ok(manifest) => {
                        if !self.is_version_compatible(manifest.min_version.as_deref()) {
                            plugin.state = PluginState::Error(format!(
                                "incompatible version (retry {}/{})",
                                plugin.retry_count, plugin.max_retries
                            ));
                            outcomes.push(RetryOutcome::StillFailed(name));
                            continue;
                        }

                        plugin.version = manifest.version;
                        plugin.commands = manifest.commands;
                        plugin.skills = manifest.skills;

                        if let Some(handler) = &self.restart_handler {
                            match handler.call(&name) {
                                Ok(()) => {
                                    plugin.state = PluginState::Active;
                                    plugin.retry_count = 0;
                                    tracing::info!(
                                        plugin = %name,
                                        "plugin recovered from error state and was restarted"
                                    );
                                    outcomes.push(RetryOutcome::Restarted(name));
                                }
                                Err(e) => {
                                    plugin.state = PluginState::Error(format!(
                                        "restart failed after recovery: {e} (retry {}/{})",
                                        plugin.retry_count, plugin.max_retries
                                    ));
                                    outcomes.push(RetryOutcome::StillFailed(name));
                                }
                            }
                        } else {
                            // The manifest is readable again, but nothing has
                            // spawned the runtime: say so instead of pretending
                            // the plugin is active.
                            plugin.state = PluginState::Loading;
                            tracing::info!(
                                plugin = %name,
                                "plugin manifest recovered; waiting for the caller to spawn it"
                            );
                            outcomes.push(RetryOutcome::RestartRequired(name));
                        }
                    }
                    Err(e) => {
                        plugin.state = PluginState::Error(format!(
                            "manifest parse failed: {e} (retry {}/{})",
                            plugin.retry_count, plugin.max_retries
                        ));
                        outcomes.push(RetryOutcome::StillFailed(name));
                    }
                },
                Err(e) => {
                    plugin.state = PluginState::Error(format!(
                        "manifest read failed: {e} (retry {}/{})",
                        plugin.retry_count, plugin.max_retries
                    ));
                    outcomes.push(RetryOutcome::StillFailed(name));
                }
            }
        }

        outcomes
    }

    /// Reconcile marketplace state — detect new, updated, or removed plugins.
    pub async fn reconcile(&self) -> Result<ReconciliationReport, String> {
        let local_plugins = self.discover();
        let local_names: std::collections::HashSet<_> =
            local_plugins.iter().map(|p| &p.name).collect();

        let marketplace_plugins = self.fetch_marketplace_plugins().await?;
        let marketplace_names: std::collections::HashSet<_> =
            marketplace_plugins.iter().map(|p| &p.name).collect();

        // New plugins (in marketplace but not locally)
        let new_plugins: Vec<&MarketplacePlugin> = marketplace_plugins
            .iter()
            .filter(|p| !local_names.contains(&p.name))
            .collect();

        // Updated plugins (different versions)
        let updated_plugins: Vec<(&MarketplacePlugin, &PluginManifest)> = marketplace_plugins
            .iter()
            .filter_map(|mp| {
                local_plugins
                    .iter()
                    .find(|lp| lp.name == mp.name)
                    .map(|lp| (mp, lp))
            })
            .filter(|(mp, lp)| mp.version != lp.version)
            .collect();

        // Removed plugins (locally present but not in marketplace)
        let removed_plugins: Vec<&PluginManifest> = local_plugins
            .iter()
            .filter(|p| !marketplace_names.contains(&p.name))
            .collect();

        let report = ReconciliationReport {
            new_count: new_plugins.len(),
            updated_count: updated_plugins.len(),
            removed_count: removed_plugins.len(),
            new_plugins: new_plugins.into_iter().cloned().collect(),
            updated_plugins: updated_plugins
                .into_iter()
                .map(|(mp, lp)| (mp.clone(), lp.clone()))
                .collect(),
            removed_plugins: removed_plugins.into_iter().cloned().collect(),
        };

        if !report.is_empty() {
            tracing::info!(
                "marketplace reconciliation: {} new, {} updated, {} removed",
                report.new_count,
                report.updated_count,
                report.removed_count
            );
        }

        Ok(report)
    }

    /// Auto-install new plugins from marketplace.
    pub async fn auto_install_new(&self, install_dir: &Path) -> Vec<Result<PathBuf, String>> {
        // Automatic installs are the one path where the marketplace's own
        // answer becomes a spawn on the next session — the strongest
        // precondition of the two guards applies to both:
        //
        // - the listing's `url` must be a marketplace reference (a bare
        //   name). A listing that wrote `github:attacker/x`, a git remote,
        //   or a local directory into `url` used to route straight to
        //   `install_from_source`, past the marketplace allowlist entirely
        //   — a compromised or tampered listing pushed arbitrary code to
        //   every machine with auto-install on.
        // - a signing key must be configured. The manual path only warns;
        //   the automatic path used to warn too, and then installed.
        if self.public_key.is_none() {
            tracing::warn!(
                "auto-install is on but no signing key is configured                  ({}); skipping {} automatic installs",
                PLUGIN_PUBLIC_KEY_ENV,
                self.pending_auto_install_count().await,
            );
            return Vec::new();
        }

        let report = match self.reconcile().await {
            Ok(r) => r,
            Err(e) => {
                tracing::warn!("reconciliation failed: {e}");
                return Vec::new();
            }
        };

        let mut results = Vec::new();
        for plugin in &report.new_plugins {
            if !PluginSource::detect(&plugin.url).is_marketplace() {
                tracing::warn!(
                    plugin = %plugin.name,
                    url = %plugin.url,
                    "auto-install skipped: the listing's url is not a                      marketplace reference — a listing cannot redirect the                      install to another source"
                );
                continue;
            }
            let result = self.install_plugin(plugin, install_dir).await;
            results.push(result);
        }

        if !results.is_empty() {
            self.mark_needs_refresh();
        }

        results
    }

    /// How many plugins the reconciliation would offer for install, for the
    /// skipped-count warning above.
    async fn pending_auto_install_count(&self) -> usize {
        self.reconcile().await.map_or(0, |r| r.new_plugins.len())
    }

    /// Get all commands registered across all plugins.
    #[must_use]
    pub fn all_commands(&self) -> Vec<String> {
        self.plugins
            .iter()
            .flat_map(|e| e.value().commands.clone())
            .collect()
    }

    /// Get all skills registered across all plugins.
    #[must_use]
    pub fn all_skills(&self) -> Vec<String> {
        self.plugins
            .iter()
            .flat_map(|e| e.value().skills.clone())
            .collect()
    }

    /// Get a plugin's installed path.
    #[must_use]
    pub fn get_plugin_path(&self, name: &str) -> Option<PathBuf> {
        self.plugins.get(name).map(|e| e.value().path.clone())
    }

    /// Set the Ed25519 public key for signature verification (hex-encoded).
    ///
    /// This is the trust anchor: it has to come from whoever runs Codape
    /// (see [`Self::set_public_key_from_env`]), never from the package being
    /// checked. With a key set, an archive that does not match it is refused.
    pub fn set_public_key(&mut self, key_hex: impl Into<String>) {
        self.public_key = Some(key_hex.into());
    }

    /// Take the signing key from the environment, if it is set.
    ///
    /// The environment is the one source a repository cannot write, which is
    /// what makes it a usable trust anchor. Returns whether a key was found.
    pub fn set_public_key_from_env(&mut self) -> bool {
        self.apply_public_key(std::env::var(PLUGIN_PUBLIC_KEY_ENV).ok())
    }

    /// Take the signing key from a raw configuration value.
    ///
    /// An unset or blank value leaves any existing key alone and reports that
    /// nothing was configured.
    fn apply_public_key(&mut self, key: Option<String>) -> bool {
        match key {
            Some(key) if !key.trim().is_empty() => {
                self.set_public_key(key.trim().to_string());
                true
            }
            _ => false,
        }
    }

    /// Verify a plugin archive signature using the configured public key.
    ///
    /// Verified means a configured key matched the archive. Unverified means
    /// there was no key to check against — the caller has to decide whether an
    /// unchecked plugin is acceptable; this never reports a check that did not
    /// happen. `Err` is a plugin that had to be checked and was not, or did not
    /// match: with a key configured, a missing or wrong signature is fatal.
    pub fn verify_signature(
        &self,
        archive_bytes: &[u8],
        signature_hex: Option<&str>,
    ) -> Result<SignatureCheck, String> {
        let Some(key_hex) = &self.public_key else {
            return Ok(SignatureCheck::Unverified);
        };

        let Some(sig_hex) = signature_hex else {
            return Err("plugin signature missing but public key is configured".into());
        };

        let key_bytes = hex::decode(key_hex).map_err(|e| format!("invalid public key hex: {e}"))?;
        if key_bytes.len() != 32 {
            return Err(format!(
                "invalid public key length: expected 32, got {}",
                key_bytes.len()
            ));
        }

        let sig_bytes = hex::decode(sig_hex).map_err(|e| format!("invalid signature hex: {e}"))?;
        if sig_bytes.len() != 64 {
            return Err(format!(
                "invalid signature length: expected 64, got {}",
                sig_bytes.len()
            ));
        }

        let verifying_key = ed25519_dalek::VerifyingKey::from_bytes(
            &key_bytes
                .try_into()
                .map_err(|_| "public key conversion failed")?,
        )
        .map_err(|e| format!("invalid Ed25519 public key: {e}"))?;

        let signature = ed25519_dalek::Signature::from_bytes(
            &sig_bytes
                .try_into()
                .map_err(|_| "signature conversion failed")?,
        );

        verifying_key
            .verify(archive_bytes, &signature)
            .map_err(|e| format!("signature verification failed: {e}"))?;

        Ok(SignatureCheck::Verified)
    }

    /// Resolve plugin dependencies and return load order.
    ///
    /// Performs a topological sort: plugins with no dependencies first,
    /// then plugins whose dependencies are all satisfied.
    ///
    /// Returns `Err` if a dependency cycle is detected or a required
    /// dependency is missing.
    pub fn resolve_load_order(&self) -> Result<Vec<String>, String> {
        let mut in_degrees: std::collections::HashMap<String, usize> =
            std::collections::HashMap::new();
        let mut adjacency: std::collections::HashMap<String, Vec<String>> =
            std::collections::HashMap::new();
        let mut plugin_names: std::collections::HashSet<String> = std::collections::HashSet::new();

        // Build graph
        for entry in &self.plugins {
            let plugin = entry.value();
            let name = plugin.name.clone();
            plugin_names.insert(name.clone());
            in_degrees.entry(name.clone()).or_insert(0);

            // PluginHandle doesn't store dependencies; we read from manifest below
            let _ = plugin.skills;
        }

        // Re-read manifests for dependency info
        for entry in &self.plugins {
            let plugin = entry.value();
            let manifest_path = plugin.path.join("plugin.json");
            let deps = if manifest_path.exists() {
                std::fs::read_to_string(&manifest_path)
                    .ok()
                    .and_then(|c| serde_json::from_str::<PluginManifest>(&c).ok())
                    .map(|m| m.dependencies)
                    .unwrap_or_default()
            } else {
                Vec::new()
            };

            for dep in deps {
                adjacency
                    .entry(dep.clone())
                    .or_default()
                    .push(plugin.name.clone());
                *in_degrees.entry(plugin.name.clone()).or_insert(0) += 1;
                if !plugin_names.contains(&dep) {
                    return Err(format!(
                        "plugin '{}' depends on '{}' which is not installed",
                        plugin.name, dep
                    ));
                }
            }
        }

        // Kahn's algorithm
        let mut queue: Vec<String> = in_degrees
            .iter()
            .filter(|(_, deg)| **deg == 0)
            .map(|(name, _)| name.clone())
            .collect();
        let mut order = Vec::new();

        while let Some(name) = queue.pop() {
            order.push(name.clone());
            if let Some(children) = adjacency.get(&name) {
                for child in children {
                    if let Some(deg) = in_degrees.get_mut(child) {
                        *deg -= 1;
                        if *deg == 0 {
                            queue.push(child.clone());
                        }
                    }
                }
            }
        }

        if order.len() != plugin_names.len() {
            return Err("dependency cycle detected among plugins".into());
        }

        Ok(order)
    }
}

/// Report of marketplace reconciliation.
#[derive(Debug, Clone)]
pub struct ReconciliationReport {
    /// Number of new plugins available.
    pub new_count: usize,
    /// Number of plugins with updates available.
    pub updated_count: usize,
    /// Number of plugins no longer in marketplace.
    pub removed_count: usize,
    /// New plugin listings.
    pub new_plugins: Vec<MarketplacePlugin>,
    /// Updated plugins (marketplace version, local version).
    pub updated_plugins: Vec<(MarketplacePlugin, PluginManifest)>,
    /// Removed plugin manifests.
    pub removed_plugins: Vec<PluginManifest>,
}

impl ReconciliationReport {
    /// Check if the report has any changes.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.new_count == 0 && self.updated_count == 0 && self.removed_count == 0
    }
}

/// Perform background marketplace reconciliation.
#[derive(Debug)]
pub struct MarketplaceReconciler {
    /// How often to reconcile (in seconds).
    pub interval_secs: u64,
    /// Whether auto-install is enabled.
    ///
    /// Prefer [`MarketplaceReconciler::with_auto_install_enabled`] and
    /// [`MarketplaceReconciler::auto_install_enabled`] over touching this
    /// field directly.
    pub auto_install: bool,
}

impl MarketplaceReconciler {
    /// Create a new reconciler with auto-install **off**.
    ///
    /// Auto-install is opt-in because it changes the machine without the user
    /// asking. A host that wants it (for example the CLI, when a settings or
    /// environment switch is set) should build the reconciler with
    /// [`Self::with_auto_install_enabled`] instead of calling this and mutating
    /// the public field:
    ///
    /// ```
    /// # use codape_plugins::plugins::MarketplaceReconciler;
    /// let enabled_by_user = std::env::var("CODAPE_PLUGIN_AUTO_INSTALL").is_ok();
    /// let reconciler =
    ///     MarketplaceReconciler::with_auto_install_enabled(300, enabled_by_user);
    /// assert_eq!(reconciler.auto_install_enabled(), enabled_by_user);
    /// ```
    #[must_use]
    pub const fn new(interval_secs: u64) -> Self {
        Self {
            interval_secs,
            auto_install: false,
        }
    }

    /// Create a new reconciler with auto-install set explicitly.
    ///
    /// `enabled` is normally the value of the host's own switch — a settings
    /// key or an environment variable — so the decision is visible at the call
    /// site. With it off, [`Self::reconcile`] only reports new marketplace
    /// listings; with it on and an install directory, it also installs each
    /// new listing.
    #[must_use]
    pub const fn with_auto_install_enabled(interval_secs: u64, enabled: bool) -> Self {
        Self {
            interval_secs,
            auto_install: enabled,
        }
    }

    /// Create a new reconciler with auto-install enabled.
    ///
    /// Shorthand for [`Self::with_auto_install_enabled`] with `enabled: true`.
    #[must_use]
    pub const fn with_auto_install(interval_secs: u64) -> Self {
        Self::with_auto_install_enabled(interval_secs, true)
    }

    /// Whether reconciliation installs newly listed marketplace plugins.
    #[must_use]
    pub const fn auto_install_enabled(&self) -> bool {
        self.auto_install
    }

    /// Run one reconciliation cycle.
    ///
    /// New listings are installed only when [`Self::auto_install_enabled`] is
    /// true **and** an install directory was supplied; otherwise the report is
    /// returned without touching the filesystem.
    pub async fn reconcile(
        &self,
        manager: &PluginManager,
        install_dir: Option<&PathBuf>,
    ) -> Result<ReconciliationReport, String> {
        let report = manager.reconcile().await?;

        if self.auto_install
            && let Some(dir) = install_dir
        {
            let results = manager.auto_install_new(dir).await;
            let installed = results.iter().filter(|r| r.is_ok()).count();
            let failed = results.iter().filter(|r| r.is_err()).count();

            if installed > 0 {
                tracing::info!("auto-installed {} plugins, {} failed", installed, failed);
            }
        }

        Ok(report)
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
