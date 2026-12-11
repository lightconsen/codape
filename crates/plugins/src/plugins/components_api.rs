//! The components the manager exposes to the session: hooks, agents, MCP
//! servers, settings, output styles, themes, workflows, monitors, LSP
//! servers, channels, binaries and types, merged across the active plugins.
//!
//! Split out of the plugins monolith.

use super::*;

impl PluginManager {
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
}
