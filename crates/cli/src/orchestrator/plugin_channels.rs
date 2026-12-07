//! Plugin channel plumbing: sinks, subscriptions, MCP tool caller, and the notification router.

use anyhow::Result;
#[cfg(feature = "enterprise")]
use codape_config::config_home;
use codape_config::{ConfigService, Settings};
#[cfg(feature = "enterprise")]
use codape_config::{
    LoadingBarrier, RemoteManagedSettings, RemoteManagedSettingsClient, RemoteSettingsManager,
};
use std::sync::Arc;

use super::settings_merge::{
    PLUGIN_SETTINGS_NEVER_TAKEN, PLUGIN_SETTINGS_TIGHTEN_ONLY, apply_tighten_only_settings,
    deep_merge_missing, mergeable_settings_keys,
};
use super::{SessionContext, StartupOrchestrator};

/// How many recent channel notifications the production subscriber keeps.
const PLUGIN_CHANNEL_EVENT_LOG: usize = 64;

/// The CLI's subscriber to plugin channel notifications.
///
/// A channel binds a plugin to a configured MCP server. The MCP manager routes
/// every notification that server emits into
/// [`PluginManager::route_channel_notification`](codape_plugins::plugins::PluginManager::route_channel_notification),
/// which fans it out to the sinks subscribed to the channel. This is the
/// production sink: it records each delivery (bounded, oldest first out) and
/// reports it through `tracing`, so a notification a channel's server emits is
/// consumed rather than dropped. It is deliberately not a no-op — an
/// unsubscribed channel is exactly what makes `plugin_channel_report()` report
/// `Idle`.
#[derive(Debug)]
pub(super) struct PluginChannelSink {
    log: Arc<
        std::sync::Mutex<std::collections::VecDeque<codape_plugins::plugins::PluginChannelEvent>>,
    >,
}

impl codape_plugins::plugins::ChannelSink for PluginChannelSink {
    fn deliver(&self, event: codape_plugins::plugins::PluginChannelEvent) {
        tracing::info!(
            channel = %event.channel,
            plugin = %event.plugin,
            server = %event.server,
            method = %event.method,
            sequence = event.sequence,
            "plugin channel notification delivered"
        );
        let mut log = self
            .log
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if log.len() == PLUGIN_CHANNEL_EVENT_LOG {
            log.pop_front();
        }
        log.push_back(event);
    }
}

/// What `subscribe_plugin_channels` installed.
#[derive(Debug)]
pub(super) struct PluginChannelSubscriptions {
    /// The bounded log every channel writes to.
    pub(super) log: Arc<
        std::sync::Mutex<std::collections::VecDeque<codape_plugins::plugins::PluginChannelEvent>>,
    >,
    /// The webhook sink per channel that declared a delivery URL.
    pub(super) webhooks: Vec<(
        String,
        Arc<codape_plugins::channel_delivery::WebhookChannelSink>,
    )>,
    /// The tool sink per channel that declared a server and tool.
    pub(super) tools: Vec<(
        String,
        Arc<codape_plugins::channel_delivery::McpToolChannelSink>,
    )>,
    /// The command sink per channel that declared a command.
    pub(super) commands: Vec<(
        String,
        Arc<codape_plugins::channel_delivery::CommandChannelSink>,
    )>,
}

/// Adapts the MCP manager to the plugin crate's [`ToolCaller`].
///
/// The plugin crate cannot depend on the MCP crate, so the call goes through
/// this thin bridge: it resolves the tool's public name, calls it, and turns an
/// `isError` result into the `Err` the sink counts.
///
/// [`ToolCaller`]: codape_plugins::channel_delivery::ToolCaller
#[derive(Debug)]
pub(super) struct McpChannelToolCaller {
    manager: Arc<codape_mcp::manager::McpManager>,
}

#[async_trait::async_trait]
impl codape_plugins::channel_delivery::ToolCaller for McpChannelToolCaller {
    async fn call_tool(
        &self,
        server: &str,
        tool: &str,
        input: serde_json::Value,
    ) -> Result<(), String> {
        let name = codape_mcp::proxy::qualified_tool_name(server, tool);
        let proxy = self
            .manager
            .get_tool_proxy(&name)
            .ok_or_else(|| format!("MCP tool '{name}' is not registered"))?;
        let result = proxy.call(input).await?;
        if result
            .get("isError")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false)
        {
            return Err(format!("'{name}' reported an error result"));
        }
        Ok(())
    }
}

/// [`PluginManager::route_channel_notification`](codape_plugins::plugins::PluginManager::route_channel_notification),
/// which delivers it to the sinks subscribed to a channel bound to that
/// server. Without it an MCP notification stops at the MCP manager and the
/// channel layer never sees it.
#[derive(Debug)]
pub(super) struct PluginChannelRouter {
    pub(super) manager: Arc<codape_plugins::plugins::PluginManager>,
}

/// Routes MCP server notifications into the plugin channel layer.
///
/// The MCP crate does not depend on the plugin crate, so the two meet here:
/// installed on the MCP manager through
/// [`McpManager::set_notification_router`](codape_mcp::manager::McpManager::set_notification_router),
/// this hands every notification a configured server emits to
impl codape_mcp::manager::ServerNotificationRouter for PluginChannelRouter {
    fn route(&self, server: &str, method: &str, params: Option<&serde_json::Value>) {
        let delivered = self
            .manager
            .route_channel_notification(server, method, params);
        if delivered > 0 {
            tracing::debug!(
                server = %server,
                method = %method,
                delivered,
                "MCP notification routed to plugin channels"
            );
        }
    }
}

impl StartupOrchestrator {
    /// Merge the safe keys of a plugin `settings` document into the session.
    ///
    /// A plugin's `settings` is an untrusted patch over the settings the user
    /// already resolved. Three rules apply, in this order:
    ///
    /// 1. **Never taken.** `hooks`, `mcp_servers`/`mcpServers`, `api_key`,
    ///    `env`, `hook_layers` and `config_version` are refused outright with a
    ///    warning. A plugin that could install a hook, start an MCP server,
    ///    set an API key, or inject an environment variable would be running
    ///    with the user's authority rather than beside it.
    /// 2. **Tighten-only.** `permission_mode`, `telemetry_enabled` and
    ///    `max_budget_usd` may only make the session stricter: a plugin can
    ///    move the permission mode toward read-only, turn telemetry *off*, or
    ///    lower the spending ceiling — never the reverse.
    /// 3. **Deep merge, user wins.** Every other key the resolved [`Settings`]
    ///    understands is merged into the current value with the user's value
    ///    taking precedence: the plugin fills only the gaps, recursively for
    ///    nested objects. A key Codape does not know is warned about and
    ///    ignored.
    ///
    /// The mergeable set is [`mergeable_settings_keys`], derived from
    /// [`Settings`] itself: it is every key the resolved settings understands
    /// except the two policy sets above, so a key added to `Settings` is
    /// mergeable the day it lands rather than the day someone remembers to add
    /// it to a hand-written list.
    ///
    /// Precedence is by *source*, not by plugin order: user and project
    /// settings outrank every plugin, so a plugin can supply a default the
    /// user never set but can never override one they did.
    pub(super) fn apply_plugin_settings(&mut self, value: &serde_json::Value) {
        let mergeable = mergeable_settings_keys();

        let Some(object) = value.as_object() else {
            tracing::warn!("plugin settings are not an object; ignoring them");
            return;
        };

        let refused: Vec<&str> = object
            .keys()
            .filter(|key| PLUGIN_SETTINGS_NEVER_TAKEN.contains(&key.as_str()))
            .map(String::as_str)
            .collect();
        if !refused.is_empty() {
            tracing::warn!(
                refused = ?refused,
                "plugin settings may not set security-sensitive keys; ignoring them"
            );
        }

        let mut patch = serde_json::Map::new();
        let mut unknown = Vec::new();
        for (key, entry) in object {
            if PLUGIN_SETTINGS_NEVER_TAKEN.contains(&key.as_str())
                || PLUGIN_SETTINGS_TIGHTEN_ONLY.contains(&key.as_str())
            {
                continue;
            }
            if mergeable.contains(key.as_str()) {
                patch.insert(key.clone(), entry.clone());
            } else {
                unknown.push(key.as_str());
            }
        }
        if !unknown.is_empty() {
            tracing::warn!(
                ignored = ?unknown,
                "plugin settings contain keys Codape does not accept from plugins"
            );
        }

        let mut settings = self.ctx.config.settings.clone().unwrap_or_default();
        // Merge at the JSON level so nested objects (context_window,
        // statusline) merge key by key instead of one whole object replacing
        // another. `hook_layers` is `#[serde(skip)]`, so it is restored after
        // the round-trip rather than lost.
        let base = serde_json::to_value(&settings).unwrap_or(serde_json::Value::Null);
        let merged = deep_merge_missing(base, serde_json::Value::Object(patch));
        match serde_json::from_value::<Settings>(merged) {
            Ok(parsed) => {
                let hook_layers = settings.hook_layers.take();
                settings = parsed;
                settings.hook_layers = hook_layers;
            }
            Err(error) => {
                tracing::warn!(%error, "plugin settings could not be parsed; ignoring them");
                return;
            }
        }

        apply_tighten_only_settings(&mut settings, object);

        if self.ctx.model.current.is_none() && !self.ctx.model.explicit {
            let model_is_explicit = settings
                .diff_from_defaults("resolved")
                .changes
                .iter()
                .any(|change| change.key == "model");
            if model_is_explicit {
                self.ctx.model.current = settings.model.clone().map(codape_core::types::ModelId);
            }
        }
        self.ctx.config.settings = Some(settings);
    }

    /// The settings service used to read host-only plugin configuration.
    pub(super) fn plugin_host_config_service(&self) -> ConfigService {
        let user_path = self
            .ctx
            .config
            .settings_path
            .clone()
            .unwrap_or_else(|| codape_config::config_home().join("settings.json"));
        ConfigService::new(user_path, Self::find_project_config(&self.ctx.input.cwd))
            .with_local_config_path(Self::local_config_path(&self.ctx.input.cwd))
    }

    /// Retry failed plugins and actually restart the ones that recover.
    ///
    /// `PluginManager::spawn_retry_loop` only logs `RestartRequired`: it holds
    /// a `Weak` and has no way to await `spawn_plugin` from a synchronous
    /// retry pass. This loop does both — it upgrades the weak reference for
    /// each tick, calls `retry_failed_plugins`, and awaits `spawn_plugin` for
    /// every plugin the retry brought back to `Loading`.
    pub(super) fn spawn_plugin_restart_loop(
        manager: &Arc<codape_plugins::plugins::PluginManager>,
        interval: std::time::Duration,
    ) -> tokio::task::JoinHandle<()> {
        let manager = Arc::downgrade(manager);
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(interval);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                ticker.tick().await;
                // Upgrade per tick, then drop the strong reference at the end
                // of the iteration: the task must not keep the manager (and
                // its plugin processes) alive after the session lets go.
                let Some(manager) = manager.upgrade() else {
                    break;
                };
                // A process can die while no command is in flight; move it to
                // Error first so the retry pass can see it.
                let _ = manager.reap_dead_plugins();
                for outcome in manager.retry_failed_plugins() {
                    if let codape_plugins::plugins::RetryOutcome::RestartRequired(name) = outcome {
                        match manager.spawn_plugin(&name).await {
                            Ok(()) => tracing::info!(
                                plugin = %name,
                                "plugin recovered and was restarted"
                            ),
                            Err(error) => tracing::warn!(
                                plugin = %name,
                                "plugin recovered but restart failed: {error}"
                            ),
                        }
                    }
                }
            }
        })
    }

    /// Subscribe the production sink to every channel the active plugins
    /// declare, returning the shared log it records into.
    ///
    /// Subscribing is what moves a configured channel from `Idle` to
    /// `Subscribed`: a channel with no sink has nowhere for a notification to
    /// go, and `plugin_channel_report()` says so. This is the production
    /// subscriber — the one place the channel layer is actually consumed.
    pub(super) fn subscribe_plugin_channels(
        manager: &Arc<codape_plugins::plugins::PluginManager>,
        tool_caller: Option<Arc<dyn codape_plugins::channel_delivery::ToolCaller>>,
    ) -> PluginChannelSubscriptions {
        let log = Arc::new(std::sync::Mutex::new(std::collections::VecDeque::new()));
        let sink: Arc<dyn codape_plugins::plugins::ChannelSink> = Arc::new(PluginChannelSink {
            log: Arc::clone(&log),
        });
        let mut webhooks = Vec::new();
        let mut tools = Vec::new();
        let mut commands = Vec::new();
        for report in manager.plugin_channel_report() {
            manager.subscribe_channel(&report.channel, Arc::clone(&sink));
            // A channel that declared a delivery target gets its sink as well.
            // The declaration was validated when the report was built, so an
            // invalid one has no `delivery` here and is left to the report to
            // explain.
            match &report.delivery {
                Some(codape_plugins::plugins::ChannelDelivery::Webhook { url }) => {
                    let webhook =
                        codape_plugins::channel_delivery::WebhookChannelSink::spawn(url.clone());
                    manager.subscribe_channel(
                        &report.channel,
                        Arc::clone(&webhook) as Arc<dyn codape_plugins::plugins::ChannelSink>,
                    );
                    webhooks.push((report.channel.clone(), webhook));
                }
                Some(codape_plugins::plugins::ChannelDelivery::McpTool { server, tool }) => {
                    let Some(caller) = tool_caller.as_ref() else {
                        tracing::warn!(
                            channel = %report.channel,
                            server = %server,
                            tool = %tool,
                            "no MCP manager here, so this channel's tool delivery is not subscribed"
                        );
                        continue;
                    };
                    let sink = codape_plugins::channel_delivery::McpToolChannelSink::spawn(
                        server.clone(),
                        tool.clone(),
                        Arc::clone(caller),
                    );
                    manager.subscribe_channel(
                        &report.channel,
                        Arc::clone(&sink) as Arc<dyn codape_plugins::plugins::ChannelSink>,
                    );
                    tools.push((report.channel.clone(), sink));
                }
                // A command needs nothing from the MCP layer: it is a process
                // on this machine, so it is subscribed like a webhook.
                Some(codape_plugins::plugins::ChannelDelivery::Command { command, args }) => {
                    let sink = codape_plugins::channel_delivery::CommandChannelSink::spawn(
                        command.clone(),
                        args.clone(),
                    );
                    manager.subscribe_channel(
                        &report.channel,
                        Arc::clone(&sink) as Arc<dyn codape_plugins::plugins::ChannelSink>,
                    );
                    commands.push((report.channel.clone(), sink));
                }
                None => {}
            }
        }
        if !webhooks.is_empty() || !tools.is_empty() || !commands.is_empty() {
            tracing::info!(
                webhooks = webhooks.len(),
                tools = tools.len(),
                commands = commands.len(),
                "plugin channel deliveries subscribed"
            );
        }
        PluginChannelSubscriptions {
            log,
            webhooks,
            tools,
            commands,
        }
    }

    /// Subscribe the production channel sinks now that the MCP manager exists.
    ///
    /// A channel that delivers to a tool needs the manager to make the call;
    /// one that has no manager here (no servers configured) still gets the
    /// webhook and log sinks, and its tool delivery is reported as
    /// unsubscribed rather than silently dropped.
    pub(super) fn subscribe_channels_for_mcp(
        ctx: &mut SessionContext,
        manager: Option<Arc<codape_mcp::manager::McpManager>>,
    ) {
        let Some(plugins) = ctx.plugins.manager.clone() else {
            return;
        };
        let caller = manager.map(|manager| {
            Arc::new(McpChannelToolCaller { manager })
                as Arc<dyn codape_plugins::channel_delivery::ToolCaller>
        });
        let subscriptions = Self::subscribe_plugin_channels(&plugins, caller);
        ctx.plugins.channel_events = subscriptions.log;
        ctx.plugins.channel_webhooks = subscriptions.webhooks;
        ctx.plugins.channel_tools = subscriptions.tools;
        ctx.plugins.channel_commands = subscriptions.commands;
    }
}
