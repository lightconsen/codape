//! Plugin channels: the event a notification carries, where it may be
//!
//! Split out of the plugins monolith.

use super::*;

/// One notification routed from an MCP server to a plugin channel.
///
/// A channel declaration binds a channel name to a configured MCP server. When
/// that server emits a JSON-RPC notification, [`PluginManager::route_channel_notification`]
/// turns it into one of these and hands it to every sink subscribed to the
/// channel. The shape is deliberately transport-free: it carries what the
/// server said (method and params) and enough context (plugin, channel,
/// server) for a consumer to act on it, but it is not a transport message.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PluginChannelEvent {
    /// The channel name, as declared in the manifest.
    pub channel: String,
    /// The plugin that declared the channel.
    pub plugin: String,
    /// The MCP server the channel is bound to.
    pub server: String,
    /// The JSON-RPC notification method (for example
    /// `notifications/resources/updated`).
    pub method: String,
    /// The notification parameters, as sent.
    pub params: Option<Value>,
    /// A monotonically increasing sequence number, per manager, so a consumer
    /// can order and de-duplicate deliveries.
    pub sequence: u64,
}

/// Where a channel's notifications are delivered.
///
/// A declaration opts in with a `deliver` object on the channel. Three forms
/// exist, and exactly one may appear:
///
/// ```json
/// "channels": {
///   "ops":  { "server": "ops-server", "deliver": { "url": "https://hooks.example.com/codape" } },
///   "page": { "server": "ops-server", "deliver": { "server": "pager", "tool": "raise" } },
///   "mail": { "server": "ops-server", "deliver": { "command": "/home/me/notify.sh", "args": ["--ops"] } }
/// }
/// ```
///
/// **Webhook** — `https` is required everywhere except for a loopback host,
/// where plain `http` is allowed: that is the shape a local integration or a
/// test server uses, and it cannot leave the machine by accident. Anything
/// else (other schemes, a remote `http` URL) is refused when the manifest is
/// read, so a plugin cannot quietly send its events somewhere in the clear.
///
/// **MCP tool** — the event object is passed as the arguments of `tool` on
/// another server. Delivering to the channel's *own* server is refused: the
/// delivery would feed the notifications that produced it.
///
/// **Command** — the program at `command` runs once per event with the event
/// as JSON on its stdin. The path must be absolute and is executed directly,
/// with no shell, so neither the arguments nor the event can be reinterpreted
/// as code. See [`crate::channel_delivery::CommandChannelSink`] for the
/// environment and timeout; the command is not sandboxed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ChannelDelivery {
    /// POST the event as JSON to a URL.
    Webhook {
        /// Absolute URL the event is POSTed to.
        url: String,
    },
    /// Call a tool on another MCP server, with the event as its arguments.
    McpTool {
        /// The server exposing the tool.
        server: String,
        /// The tool to call.
        tool: String,
    },
    /// Run a local command, with the event as JSON on its stdin.
    Command {
        /// Absolute path to the program. No shell, no `PATH` lookup.
        command: String,
        /// Arguments passed verbatim.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        args: Vec<String>,
    },
}

impl ChannelDelivery {
    /// Read the `deliver` object from a channel declaration.
    ///
    /// `source_server` is the MCP server the channel is bound to; a tool
    /// delivery aimed at that same server is refused.
    ///
    /// `Ok(None)` means the channel declares no delivery. `Err` carries the
    /// reason a declared one was refused; the channel still exists, but the
    /// report marks it [`ChannelStatus::DeliveryInvalid`] instead of silently
    /// dropping the configuration.
    pub fn parse(entry: &Value, source_server: &str) -> Result<Option<Self>, String> {
        let Some(deliver) = entry.get("deliver") else {
            return Ok(None);
        };
        match [
            deliver.get("url").is_some(),
            deliver.get("server").is_some() || deliver.get("tool").is_some(),
            deliver.get("command").is_some(),
        ] {
            [true, false, false] => Self::parse_webhook(deliver).map(Some),
            [false, true, false] => Self::parse_tool(deliver, source_server).map(Some),
            [false, false, true] => Self::parse_command(deliver).map(Some),
            [false, false, false] => {
                Err("deliver needs one of `url`, `server`+`tool`, or `command`".to_string())
            }
            // Two transports in one object would leave which one runs to this
            // function's order, so it is refused.
            _ => Err(
                "deliver names more than one transport; use exactly one of `url`, \
                      `server`+`tool`, or `command`"
                    .to_string(),
            ),
        }
    }

    fn parse_webhook(deliver: &Value) -> Result<Self, String> {
        let Some(url) = deliver.get("url").and_then(Value::as_str) else {
            return Err("deliver needs a `url` string".to_string());
        };
        let url = url.trim();
        if url.is_empty() {
            return Err("deliver.url is empty".to_string());
        }
        let parsed =
            url::Url::parse(url).map_err(|error| format!("deliver.url is not a URL: {error}"))?;
        match parsed.scheme() {
            "https" => {}
            "http" if is_loopback_host(parsed.host_str()) => {}
            "http" => {
                return Err(format!(
                    "deliver.url uses plain http to {}; use https, or a loopback host",
                    parsed.host_str().unwrap_or("an unnamed host")
                ));
            }
            other => return Err(format!("deliver.url scheme '{other}' is not supported")),
        }
        Ok(Self::Webhook {
            url: parsed.to_string(),
        })
    }

    fn parse_tool(deliver: &Value, source_server: &str) -> Result<Self, String> {
        let Some(server) = deliver.get("server").and_then(Value::as_str) else {
            return Err("deliver needs a `server` string for a tool delivery".to_string());
        };
        let Some(tool) = deliver.get("tool").and_then(Value::as_str) else {
            return Err("deliver needs a `tool` string for a tool delivery".to_string());
        };
        let (server, tool) = (server.trim(), tool.trim());
        if server.is_empty() {
            return Err("deliver.server is empty".to_string());
        }
        if tool.is_empty() {
            return Err("deliver.tool is empty".to_string());
        }
        if server == source_server {
            return Err(format!(
                "deliver.server '{server}' is the channel's own server; delivering there would \
                 feed the notifications that produced the event"
            ));
        }
        Ok(Self::McpTool {
            server: server.to_string(),
            tool: tool.to_string(),
        })
    }

    fn parse_command(deliver: &Value) -> Result<Self, String> {
        let Some(command) = deliver.get("command").and_then(Value::as_str) else {
            return Err("deliver needs a `command` string".to_string());
        };
        let command = command.trim();
        if command.is_empty() {
            return Err("deliver.command is empty".to_string());
        }
        // An absolute path, not a `PATH` lookup: the manifest says exactly
        // which file runs, and a changed `PATH` cannot redirect it.
        let path = std::path::Path::new(command);
        if !path.is_absolute() {
            return Err(format!(
                "deliver.command '{command}' must be an absolute path"
            ));
        }
        let args = match deliver.get("args") {
            None => Vec::new(),
            Some(Value::Array(items)) => items
                .iter()
                .map(|item| {
                    item.as_str()
                        .map(str::to_string)
                        .ok_or_else(|| "deliver.args must be strings".to_string())
                })
                .collect::<Result<Vec<_>, _>>()?,
            Some(_) => return Err("deliver.args must be an array of strings".to_string()),
        };
        Ok(Self::Command {
            command: command.to_string(),
            args,
        })
    }

    /// A short description for a report line.
    #[must_use]
    pub fn describe(&self) -> String {
        match self {
            Self::Webhook { url } => url.clone(),
            Self::McpTool { server, tool } => format!("{server}#{tool}"),
            Self::Command { command, args } if args.is_empty() => command.clone(),
            Self::Command { command, args } => format!("{command} {}", args.join(" ")),
        }
    }
}

/// A consumer of channel notifications.
///
/// The manager owns the delivery decision; a sink only receives. A sink that
/// has gone away is dropped on the next delivery, so a consumer that stops
/// reading does not keep the manager alive.
pub trait ChannelSink: Send + Sync + std::fmt::Debug {
    /// Deliver one notification.
    fn deliver(&self, event: PluginChannelEvent);
}

/// How a declared channel currently stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChannelStatus {
    /// The channel's MCP server is configured and at least one sink is
    /// subscribed, so a notification would be delivered.
    Subscribed,
    /// The channel's MCP server is configured but nothing is subscribed; a
    /// notification would arrive and be dropped.
    Idle,
    /// The channel names an MCP server that is not configured. No notification
    /// can arrive, and Codape says so instead of pretending the channel works.
    ServerNotConfigured,
    /// The channel declares a `deliver` block that was refused (a bad scheme,
    /// a plain-http remote URL, a missing url). Nothing is delivered until the
    /// declaration is fixed.
    DeliveryInvalid,
}

/// The live state of one declared plugin channel.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginChannelReport {
    /// The channel name.
    pub channel: String,
    /// The plugin that declared it.
    pub plugin: String,
    /// The MCP server it names.
    pub server: String,
    /// The display name, when the declaration carried one.
    pub display_name: Option<String>,
    /// How the channel currently stands.
    pub status: ChannelStatus,
    /// How many sinks are subscribed.
    pub subscribers: usize,
    /// Where notifications are delivered, when the declaration opted in.
    pub delivery: Option<ChannelDelivery>,
    /// Why a declared `deliver` block was refused, when it was.
    pub delivery_error: Option<String>,
}

impl PluginChannelReport {
    /// A short, human-readable line for `/plugin channels`.
    #[must_use]
    pub fn render(&self) -> String {
        let label = self.display_name.as_deref().unwrap_or(&self.channel);
        let state = match self.status {
            ChannelStatus::Subscribed => format!("subscribed ({} sinks)", self.subscribers),
            ChannelStatus::Idle => "idle (no subscriber)".to_string(),
            ChannelStatus::ServerNotConfigured => "server not configured".to_string(),
            ChannelStatus::DeliveryInvalid => match &self.delivery_error {
                Some(error) => format!("delivery refused: {error}"),
                None => "delivery refused".to_string(),
            },
        };
        let target = match &self.delivery {
            Some(delivery) => format!(" -> {}", delivery.describe()),
            None => String::new(),
        };
        format!("{label} -> {} [{state}]{target}", self.server)
    }
}
