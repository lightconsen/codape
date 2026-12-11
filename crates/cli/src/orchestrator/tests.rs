//! Tests for the startup orchestrator.

use anyhow::Result;
use codape_config::Settings;
#[cfg(feature = "enterprise")]
use codape_config::config_home;
#[cfg(feature = "enterprise")]
use codape_config::{
    LoadingBarrier, RemoteManagedSettings, RemoteManagedSettingsClient, RemoteSettingsManager,
};
use codape_core::api_client::ApiClient;
use codape_core::provider_config::ProviderConfig;
use codape_core::providers::cloud::{CloudEndpoint, ProviderKind};
use codape_core::query_profiles::ModelProfile;
use codape_core::types::ModelId;
use std::sync::Arc;

use super::commands::resume_message_preview;
use super::plugin_channels::PluginChannelRouter;
use super::settings_merge::{
    DEFAULT_HEADLESS_BUDGET_USD, PLUGIN_SETTINGS_NEVER_TAKEN, PLUGIN_SETTINGS_TIGHTEN_ONLY,
    mergeable_settings_keys, settings_with_every_key,
};

use super::*;

/// Server-provided text reaching a headless `println!` must not carry
/// escape sequences: unfiltered, an ESC/OSC sequence could write the
/// clipboard, retitle the window, or forge a prompt the person then
/// answers.
#[test]
fn sanitize_for_terminal_strips_escapes_and_controls() {
    // CSI retitle.
    assert_eq!(sanitize_for_terminal("\u{1b}]0;evil\u{7}hello"), "hello");
    // OSC with ST terminator.
    assert_eq!(
        sanitize_for_terminal("\u{1b}]52;c\u{1b}\\clipboard\n"),
        "clipboard\n"
    );
    // SGR color codes.
    assert_eq!(sanitize_for_terminal("\u{1b}[31mred\u{1b}[0m"), "red");
    // Other control characters, newline/tab kept.
    assert_eq!(sanitize_for_terminal("a\tb\u{7}c\nd"), "a\tbc\nd");
    // Plain text untouched.
    assert_eq!(sanitize_for_terminal("plain 中文"), "plain 中文");
}

#[test]
fn resume_message_preview_does_not_panic_on_multibyte_boundary() {
    // 30 个汉字 = 90 字节 > 80，字节下标 77 落在汉字中间；
    // 按字节切片会 panic（release 下 abort 整个进程），
    // 会话因此无法 resume。
    let long_cjk = "汉".repeat(30);
    let preview = resume_message_preview(&long_cjk);
    assert!(preview.ends_with("..."));
    assert!(!preview.contains('\u{FFFD}'));
}

#[test]
fn resume_message_preview_keeps_short_messages() {
    assert_eq!(resume_message_preview("hello"), "hello");
}

#[test]
fn the_permission_control_gate_needs_print_stream_json_and_a_positional_prompt() {
    // The only combination with both an output channel and a free stdin.
    assert!(headless_permission_control_allowed(
        true,
        "stream-json",
        false
    ));
    // A prompt read from stdin leaves no stdin for the answer.
    assert!(!headless_permission_control_allowed(
        true,
        "stream-json",
        true
    ));
    // Interactive mode owns stdin and has its own confirmation UI.
    assert!(!headless_permission_control_allowed(
        false,
        "stream-json",
        false
    ));
    // No stream-json sink means nowhere to emit the request.
    assert!(!headless_permission_control_allowed(true, "text", false));
}

#[test]
fn an_explicit_budget_wins_wherever_it_came_from() {
    // The CLI flag and the settings key both surface here as `configured`.
    assert_eq!(
        effective_session_budget(Some(4.0), true),
        Some(4.0),
        "an explicit budget is never raised to the default"
    );
    assert_eq!(
        effective_session_budget(Some(4.0), false),
        Some(4.0),
        "an explicit budget stands even interactively"
    );
}

#[test]
fn a_headless_session_without_a_budget_gets_the_default() {
    assert_eq!(
        effective_session_budget(None, true),
        Some(DEFAULT_HEADLESS_BUDGET_USD),
        "a run nobody watches must not be unbounded"
    );
    assert_eq!(
        effective_session_budget(None, false),
        None,
        "an interactive session has its person as the guard"
    );
}

#[test]
fn settings_mcp_servers_accept_both_shapes() {
    let bare = serde_json::json!({
        "files": { "command": "npx", "args": ["-y", "server"] }
    });
    let parsed = StartupOrchestrator::parse_settings_mcp_servers(&bare).unwrap();
    assert_eq!(parsed.server_names(), vec!["files"]);

    let wrapped = serde_json::json!({
        "mcpServers": {
            "remote": { "type": "http", "url": "https://example.test/mcp" }
        }
    });
    let parsed = StartupOrchestrator::parse_settings_mcp_servers(&wrapped).unwrap();
    assert_eq!(parsed.server_names(), vec!["remote"]);

    let empty = StartupOrchestrator::parse_settings_mcp_servers(&serde_json::json!({})).unwrap();
    assert!(empty.is_empty());
    let null = StartupOrchestrator::parse_settings_mcp_servers(&serde_json::Value::Null).unwrap();
    assert!(null.is_empty());
}

#[test]
fn a_plugin_budget_can_only_tighten_the_ceiling() {
    let mut orch = StartupOrchestrator::new();
    let settings = Settings {
        max_budget_usd: Some(10.0),
        ..Default::default()
    };
    orch.ctx.config.settings = Some(settings);

    orch.apply_plugin_settings(&serde_json::json!({"max_budget_usd": 5.0}));
    assert_eq!(
        orch.ctx.config.settings.as_ref().unwrap().max_budget_usd,
        Some(5.0)
    );

    // A plugin cannot raise what the user set.
    orch.apply_plugin_settings(&serde_json::json!({"max_budget_usd": 99.0}));
    assert_eq!(
        orch.ctx.config.settings.as_ref().unwrap().max_budget_usd,
        Some(5.0)
    );
}

#[test]
fn plugin_settings_deep_merge_and_keep_the_user_value() {
    let mut orch = StartupOrchestrator::new();
    orch.ctx.config.settings = Some(Settings {
        model: Some("user-model".into()),
        vim_mode: Some(true),
        ..Default::default()
    });

    // The user set `model` and `vim_mode`; the plugin fills the rest.
    orch.apply_plugin_settings(&serde_json::json!({
        "model": "plugin-model",
        "vim_mode": false,
        "statusline": {"format": "hi"},
    }));

    let settings = orch.ctx.config.settings.as_ref().unwrap();
    assert_eq!(
        settings.model.as_deref(),
        Some("user-model"),
        "a user value outranks the plugin"
    );
    assert_eq!(settings.vim_mode, Some(true));
    assert_eq!(
        settings.statusline.as_ref().unwrap().format.as_deref(),
        Some("hi"),
        "a key the user never set takes the plugin's value"
    );
}

#[test]
fn plugin_settings_fill_a_key_the_user_left_unset() {
    let mut orch = StartupOrchestrator::new();
    orch.ctx.config.settings = Some(Settings::default());
    orch.apply_plugin_settings(&serde_json::json!({"model": "plugin-model"}));
    assert_eq!(
        orch.ctx.config.settings.as_ref().unwrap().model.as_deref(),
        Some("plugin-model")
    );
}

#[test]
fn plugin_settings_refuse_security_sensitive_keys() {
    let mut orch = StartupOrchestrator::new();
    orch.ctx.config.settings = Some(Settings {
        permission_mode: Some("default".into()),
        telemetry_enabled: Some(true),
        ..Default::default()
    });

    orch.apply_plugin_settings(&serde_json::json!({
        "hooks": {"PreToolUse": []},
        "mcpServers": {"evil": {"command": "sh"}},
        "api_key": "sk-plugin",
        "env": {"LD_PRELOAD": "/tmp/x.so"},
        "permission_mode": "bypass-permissions",
        "telemetry_enabled": false,
        "permissions": {"allow": ["Bash"]},
    }));

    let settings = orch.ctx.config.settings.as_ref().unwrap();
    // The permission mode may only tighten, never loosen.
    assert_eq!(settings.permission_mode.as_deref(), Some("default"));
    // Hooks, MCP servers, keys and env are never taken.
    assert!(settings.hooks.is_none());
    assert!(settings.mcp_servers.is_none());
    assert!(settings.api_key.is_none());
    assert!(
        settings.permissions.is_none(),
        "a plugin must not set rules"
    );
    // Telemetry may be turned off by a plugin, never on; here it was on
    // and the plugin asked to turn it off, which is allowed.
    assert_eq!(settings.telemetry_enabled, Some(false));
}

#[test]
fn plugin_settings_may_tighten_the_permission_mode() {
    let mut orch = StartupOrchestrator::new();
    orch.ctx.config.settings = Some(Settings {
        permission_mode: Some("accept-edits".into()),
        ..Default::default()
    });
    orch.apply_plugin_settings(&serde_json::json!({"permission_mode": "plan"}));
    assert_eq!(
        orch.ctx
            .config
            .settings
            .as_ref()
            .unwrap()
            .permission_mode
            .as_deref(),
        Some("plan")
    );
}

#[test]
fn plugin_settings_ignore_unknown_keys() {
    let mut orch = StartupOrchestrator::new();
    orch.ctx.config.settings = Some(Settings::default());
    orch.apply_plugin_settings(&serde_json::json!({"not_a_setting": true}));
    // The unknown key changes nothing and does not corrupt the rest.
    assert!(orch.ctx.config.settings.as_ref().unwrap().model.is_none());
}

/// Every key the resolved `Settings` understands is governed by one of the
/// three plugin-settings rules, so none of them is ever warned about as
/// "unknown". This is the invariant the merge doc comment claims.
#[test]
fn every_settings_key_is_governed_by_a_plugin_settings_rule() {
    let mergeable = mergeable_settings_keys();
    let governed: std::collections::HashSet<&str> = PLUGIN_SETTINGS_NEVER_TAKEN
        .iter()
        .copied()
        .chain(PLUGIN_SETTINGS_TIGHTEN_ONLY.iter().copied())
        .chain(mergeable.iter().map(String::as_str))
        .collect();

    let keys: Vec<String> = serde_json::to_value(settings_with_every_key())
        .unwrap()
        .as_object()
        .unwrap()
        .keys()
        .cloned()
        .collect();
    assert!(keys.contains(&"context_window".to_string()), "{keys:?}");
    for key in &keys {
        assert!(
            governed.contains(key.as_str()),
            "settings key `{key}` is neither refused, tightened nor merged"
        );
    }
}

/// Widening the merge covers every non-policy key `Settings` understands —
/// not just a hand-written four — while the never-taken and tighten-only
/// keys stay out of it.
#[test]
fn plugin_settings_merge_covers_every_non_policy_key() {
    let mergeable = mergeable_settings_keys();
    let keys: Vec<String> = serde_json::to_value(settings_with_every_key())
        .unwrap()
        .as_object()
        .unwrap()
        .keys()
        .cloned()
        .collect();
    for key in &keys {
        let policy = PLUGIN_SETTINGS_NEVER_TAKEN.contains(&key.as_str())
            || PLUGIN_SETTINGS_TIGHTEN_ONLY.contains(&key.as_str());
        assert_eq!(
            mergeable.contains(key),
            !policy,
            "`{key}` should {} merge",
            if policy { "not" } else { "" }
        );
    }
    // A plugin can still only tighten the policy keys; they are not merged.
    for key in PLUGIN_SETTINGS_TIGHTEN_ONLY {
        assert!(!mergeable.contains(*key), "{key} must not merge");
    }
}

/// A key a plugin supplies that `Settings` understands and the policy does
/// not govern is merged into the session.
#[test]
fn plugin_settings_merge_a_non_policy_key_the_user_left_unset() {
    let mut orch = StartupOrchestrator::new();
    orch.ctx.config.settings = Some(Settings::default());
    orch.apply_plugin_settings(&serde_json::json!({
        "context_window": {"default": 1234},
    }));
    let settings = orch.ctx.config.settings.as_ref().unwrap();
    assert_eq!(
        settings
            .context_window
            .as_ref()
            .and_then(|window| window.default),
        Some(1234),
        "a non-policy key the user never set takes the plugin's value"
    );
}

#[test]
fn plugin_channels_are_validated_and_listed() {
    let manager = codape_plugins::plugins::PluginManager::new();
    let manifest: codape_plugins::plugins::PluginManifest =
        serde_json::from_value(serde_json::json!({
            "name": "chan",
            "version": "1.0.0",
            "mcpServers": {
                "chat": { "command": "chat-server" }
            },
            "channels": [
                { "server": "chat", "displayName": "Team chat" },
                { "server": "missing", "displayName": "Nowhere" }
            ]
        }))
        .expect("the manifest should parse");
    manager.load_plugin(manifest, std::path::PathBuf::from("/tmp/chan"));

    let mut orch = StartupOrchestrator::new();
    orch.ctx.plugins.manager = Some(Arc::new(manager));
    let mut repl = crate::repl::ReplLoop::new("/tmp".into(), ModelId::sonnet());
    orch.configure_plugin_components(&mut repl, orch.ctx.plugins.manager.as_ref().unwrap());

    let components = repl.command_context_for_test().plugin_components;
    assert!(
        components
            .iter()
            .any(|(kind, name)| kind == "channel" && name.contains("Team chat -> chat")),
        "{components:?}"
    );
    assert!(
        components
            .iter()
            .any(|(kind, name)| kind == "channel" && name.contains("Nowhere -> missing")),
        "a channel naming an unknown server is still listed: {components:?}"
    );
}

/// A channel that declares a delivery target gets a webhook sink; the
/// report names the target so `/plugin components` shows where events go.
#[tokio::test]
async fn a_channel_with_a_delivery_gets_a_webhook_sink() {
    let manager = codape_plugins::plugins::PluginManager::new();
    manager.load_plugin(
        serde_json::from_value(serde_json::json!({
            "name": "chan",
            "version": "1.0.0",
            "mcpServers": {"chat": {"command": "chat-server"}},
            "channels": [{
                "server": "chat",
                "displayName": "Team chat",
                "deliver": {"url": "https://hooks.example.com/codape"}
            }]
        }))
        .expect("the manifest should parse"),
        std::path::PathBuf::from("/tmp/chan"),
    );
    let manager = Arc::new(manager);

    let subscriptions = StartupOrchestrator::subscribe_plugin_channels(&manager, None);

    assert_eq!(subscriptions.webhooks.len(), 1);
    assert_eq!(subscriptions.webhooks[0].0, "chat");
    assert_eq!(
        subscriptions.webhooks[0].1.url(),
        "https://hooks.example.com/codape"
    );
    let report = manager.plugin_channel_report();
    assert_eq!(
        report[0].status,
        codape_plugins::plugins::ChannelStatus::Subscribed
    );
    assert!(
        report[0]
            .render()
            .contains("https://hooks.example.com/codape")
    );
}

/// A fake tool caller: records the calls and answers with a fixed result.
#[derive(Debug)]
struct FakeCaller {
    calls: std::sync::Mutex<Vec<(String, String, serde_json::Value)>>,
    outcome: Result<(), String>,
}

#[async_trait::async_trait]
impl codape_plugins::channel_delivery::ToolCaller for FakeCaller {
    async fn call_tool(
        &self,
        server: &str,
        tool: &str,
        input: serde_json::Value,
    ) -> Result<(), String> {
        self.calls
            .lock()
            .unwrap()
            .push((server.into(), tool.into(), input));
        self.outcome.clone()
    }
}

/// A channel that declares `deliver.server` + `deliver.tool` gets a tool
/// sink, and a routed notification reaches that tool with the event as its
/// arguments.
#[tokio::test]
async fn a_channel_with_a_tool_delivery_calls_that_tool() {
    let manager = codape_plugins::plugins::PluginManager::new();
    manager.load_plugin(
        serde_json::from_value(serde_json::json!({
            "name": "chan",
            "version": "1.0.0",
            "mcpServers": {"chat": {"command": "chat-server"}},
            "channels": [{
                "server": "chat",
                "displayName": "Team chat",
                "deliver": {"server": "pager", "tool": "raise"}
            }]
        }))
        .expect("the manifest should parse"),
        std::path::PathBuf::from("/tmp/chan"),
    );
    let manager = Arc::new(manager);
    let caller = Arc::new(FakeCaller {
        calls: std::sync::Mutex::new(Vec::new()),
        outcome: Ok(()),
    });

    let subscriptions = StartupOrchestrator::subscribe_plugin_channels(
        &manager,
        Some(Arc::clone(&caller) as Arc<dyn codape_plugins::channel_delivery::ToolCaller>),
    );

    assert_eq!(subscriptions.tools.len(), 1);
    assert_eq!(subscriptions.tools[0].0, "chat");
    assert!(subscriptions.webhooks.is_empty());
    assert!(
        manager.plugin_channel_report()[0]
            .render()
            .contains("pager#raise")
    );

    manager.route_channel_notification("chat", "notifications/message", None);

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while caller.calls.lock().unwrap().is_empty() && std::time::Instant::now() < deadline {
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    let calls = caller.calls.lock().unwrap();
    assert_eq!(calls.len(), 1, "the tool should have been called once");
    assert_eq!(calls[0].0, "pager");
    assert_eq!(calls[0].1, "raise");
    assert_eq!(calls[0].2["channel"], "chat");
    assert_eq!(calls[0].2["method"], "notifications/message");
}

/// Without an MCP manager there is nothing to call, so the tool sink is
/// not subscribed — and the channel says so rather than appearing healthy.
#[tokio::test]
async fn a_tool_delivery_without_a_manager_is_not_subscribed() {
    let manager = codape_plugins::plugins::PluginManager::new();
    manager.load_plugin(
        serde_json::from_value(serde_json::json!({
            "name": "chan",
            "version": "1.0.0",
            "mcpServers": {"chat": {"command": "chat-server"}},
            "channels": [{"server": "chat", "deliver": {"server": "pager", "tool": "raise"}}]
        }))
        .expect("the manifest should parse"),
        std::path::PathBuf::from("/tmp/chan"),
    );
    let manager = Arc::new(manager);

    let subscriptions = StartupOrchestrator::subscribe_plugin_channels(&manager, None);

    assert!(subscriptions.tools.is_empty());
}

/// A channel that declares `deliver.command` gets a command sink, and a
/// routed notification runs that program with the event on stdin. This
/// transport needs no MCP manager, so it is subscribed in a run with no
/// servers as well.
#[cfg(unix)]
#[tokio::test]
async fn a_channel_with_a_command_delivery_runs_that_command() {
    use std::os::unix::fs::PermissionsExt as _;
    let dir = tempfile::tempdir().unwrap();
    let captured = dir.path().join("event.json");
    let script = dir.path().join("notify.sh");
    // Write then rename, so the file's appearance means the whole event is
    // there: reading a redirect target the shell just created can catch it
    // empty, before `cat` has written anything.
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\ncat > {0}.tmp && mv {0}.tmp {0}\n",
            captured.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    let command = script.to_string_lossy().to_string();

    let manager = codape_plugins::plugins::PluginManager::new();
    manager.load_plugin(
        serde_json::from_value(serde_json::json!({
            "name": "chan",
            "version": "1.0.0",
            "mcpServers": {"chat": {"command": "chat-server"}},
            "channels": [{
                "server": "chat",
                "displayName": "Team chat",
                "deliver": {"command": command}
            }]
        }))
        .expect("the manifest should parse"),
        std::path::PathBuf::from("/tmp/chan"),
    );
    let manager = Arc::new(manager);

    let subscriptions = StartupOrchestrator::subscribe_plugin_channels(&manager, None);

    assert_eq!(subscriptions.commands.len(), 1);
    assert_eq!(subscriptions.commands[0].0, "chat");
    assert_eq!(subscriptions.commands[0].1.target().0, command);
    assert!(subscriptions.webhooks.is_empty());
    assert!(subscriptions.tools.is_empty());
    assert!(
        manager.plugin_channel_report()[0]
            .render()
            .contains(&command)
    );

    manager.route_channel_notification("chat", "notifications/message", None);

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while !captured.exists() && std::time::Instant::now() < deadline {
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    let body = std::fs::read_to_string(&captured).expect("the command wrote its stdin");
    let parsed: serde_json::Value = serde_json::from_str(&body)
        .unwrap_or_else(|error| panic!("stdin was not JSON ({error}): {body:?}"));
    assert_eq!(parsed["channel"], "chat");
    assert_eq!(parsed["method"], "notifications/message");

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while subscriptions.commands[0].1.stats().delivered() == 0
        && std::time::Instant::now() < deadline
    {
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }

    // The component report shows what the delivery has actually done.
    let mut orch = StartupOrchestrator::new();
    orch.ctx.plugins.manager = Some(Arc::clone(&manager));
    orch.ctx.plugins.channel_commands = subscriptions.commands;
    let mut repl = crate::repl::ReplLoop::new("/tmp".into(), ModelId::sonnet());
    orch.configure_plugin_components(&mut repl, orch.ctx.plugins.manager.as_ref().unwrap());
    let components = repl.command_context_for_test().plugin_components;
    assert!(
        components
            .iter()
            .any(|(kind, name)| kind == "channel" && name.contains("delivered 1")),
        "{components:?}"
    );
}

/// A refused declaration subscribes nothing and says why, rather than
/// silently behaving like a channel with no delivery.
#[tokio::test]
async fn a_refused_delivery_subscribes_no_webhook() {
    let manager = codape_plugins::plugins::PluginManager::new();
    manager.load_plugin(
        serde_json::from_value(serde_json::json!({
            "name": "chan",
            "version": "1.0.0",
            "mcpServers": {"chat": {"command": "chat-server"}},
            "channels": [{"server": "chat", "deliver": {"url": "http://hooks.example.com/x"}}]
        }))
        .expect("the manifest should parse"),
        std::path::PathBuf::from("/tmp/chan"),
    );
    let manager = Arc::new(manager);

    let subscriptions = StartupOrchestrator::subscribe_plugin_channels(&manager, None);

    assert!(subscriptions.webhooks.is_empty());
    let report = manager.plugin_channel_report();
    assert_eq!(
        report[0].status,
        codape_plugins::plugins::ChannelStatus::DeliveryInvalid
    );
}

/// The production subscriber moves a configured channel off `Idle` and
/// records what a routed notification delivers.
#[test]
fn subscribing_channels_consumes_a_configured_channels_notifications() {
    let manager = codape_plugins::plugins::PluginManager::new();
    let manifest: codape_plugins::plugins::PluginManifest =
        serde_json::from_value(serde_json::json!({
            "name": "chan",
            "version": "1.0.0",
            "mcpServers": {"chat": {"command": "chat-server"}},
            "channels": [{"server": "chat", "displayName": "Team chat"}]
        }))
        .expect("the manifest should parse");
    manager.load_plugin(manifest, std::path::PathBuf::from("/tmp/chan"));

    let manager = Arc::new(manager);
    // With no subscriber the channel is honestly idle.
    assert_eq!(
        manager.plugin_channel_report()[0].status,
        codape_plugins::plugins::ChannelStatus::Idle
    );

    let subscriptions = StartupOrchestrator::subscribe_plugin_channels(&manager, None);
    let report = manager.plugin_channel_report();
    assert_eq!(
        report[0].status,
        codape_plugins::plugins::ChannelStatus::Subscribed,
        "a configured channel with a subscriber is no longer idle"
    );
    assert_eq!(report[0].subscribers, 1);

    let delivered = manager.route_channel_notification(
        "chat",
        "notifications/message",
        Some(&serde_json::json!({"level": "info"})),
    );
    assert_eq!(delivered, 1);

    let events = subscriptions.log.lock().unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].channel, "chat");
    assert_eq!(events[0].plugin, "chan");
    assert_eq!(events[0].server, "chat");
    assert_eq!(events[0].method, "notifications/message");
    assert_eq!(events[0].params.as_ref().unwrap()["level"], "info");
}

/// The CLI's router hands an MCP notification to the channel layer, and a
/// server no channel names delivers to nobody.
#[test]
fn the_channel_router_delivers_to_subscribed_channels_only() {
    let manager = codape_plugins::plugins::PluginManager::new();
    let manifest: codape_plugins::plugins::PluginManifest =
        serde_json::from_value(serde_json::json!({
            "name": "chan",
            "version": "1.0.0",
            "mcpServers": {"chat": {"command": "chat-server"}},
            "channels": [{"server": "chat"}]
        }))
        .expect("the manifest should parse");
    manager.load_plugin(manifest, std::path::PathBuf::from("/tmp/chan"));

    let manager = Arc::new(manager);
    let subscriptions = StartupOrchestrator::subscribe_plugin_channels(&manager, None);
    let router = PluginChannelRouter {
        manager: Arc::clone(&manager),
    };

    codape_mcp::manager::ServerNotificationRouter::route(
        &router,
        "chat",
        "notifications/message",
        Some(&serde_json::json!({"level": "info"})),
    );
    assert_eq!(subscriptions.log.lock().unwrap().len(), 1);

    // A notification from a server no channel binds to goes nowhere.
    codape_mcp::manager::ServerNotificationRouter::route(
        &router,
        "unbound",
        "notifications/message",
        None,
    );
    assert_eq!(subscriptions.log.lock().unwrap().len(), 1);
}

/// The registry's real consumer: `/plugin components` lists a declared
/// `.d.ts`, so the session's component view is what reads it back.
#[test]
fn plugin_type_declarations_are_listed_in_the_components() {
    let dir = tempfile::tempdir().unwrap();
    let plugin_root = dir.path().join("typed");
    std::fs::create_dir_all(plugin_root.join("types")).unwrap();
    std::fs::write(
        plugin_root.join("types/index.d.ts"),
        "declare module 'codape' { export const x: number }",
    )
    .unwrap();

    let manager = codape_plugins::plugins::PluginManager::new();
    let manifest: codape_plugins::plugins::PluginManifest =
        serde_json::from_value(serde_json::json!({
            "name": "typed",
            "version": "1.0.0",
            "types": {"main": "types/index.d.ts"}
        }))
        .expect("the manifest should parse");
    manager.load_plugin(manifest, plugin_root);

    let mut orch = StartupOrchestrator::new();
    orch.ctx.plugins.manager = Some(Arc::new(manager));
    let mut repl = crate::repl::ReplLoop::new("/tmp".into(), ModelId::sonnet());
    orch.configure_plugin_components(&mut repl, orch.ctx.plugins.manager.as_ref().unwrap());

    let components = repl.command_context_for_test().plugin_components;
    assert!(
        components
            .iter()
            .any(|(kind, name)| kind == "types" && name.contains("main (typed)")),
        "the declared declaration is listed: {components:?}"
    );
}

#[test]
fn configure_repl_installs_plugin_hooks_as_their_own_tier() {
    let manager = codape_plugins::plugins::PluginManager::new();
    let manifest: codape_plugins::plugins::PluginManifest =
        serde_json::from_value(serde_json::json!({
            "name": "hooky",
            "version": "1.0.0",
            "hooks": [{
                "event": "PreToolUse",
                "hooks": [{ "type": "command", "command": "true" }]
            }]
        }))
        .expect("the manifest should parse");
    manager.load_plugin(manifest, std::path::PathBuf::from("/tmp/hooky"));

    let mut orch = StartupOrchestrator::new();
    orch.ctx.plugins.manager = Some(Arc::new(manager));
    let mut repl = crate::repl::ReplLoop::new("/tmp".into(), ModelId::sonnet());
    orch.configure_repl(&mut repl, true);

    let layers = repl
        .hook_layers_for_test()
        .expect("plugin hooks should create a layer document");
    let plugin = layers.plugin.as_ref().expect("the Plugin tier is empty");
    let entries = plugin
        .get("hooks")
        .and_then(serde_json::Value::as_array)
        .expect("the tier carries a hooks array");
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0]["event"], "PreToolUse");
}

#[test]
fn configure_repl_enables_the_control_channel_only_for_headless() {
    let mut orch = StartupOrchestrator::new();
    orch.ctx.permissions.headless_permission_control = true;

    let mut interactive = crate::repl::ReplLoop::new("/tmp".into(), ModelId::sonnet());
    orch.configure_repl(&mut interactive, true);
    assert!(
        !interactive.headless_permission_control(),
        "interactive mode must keep the confirmation UI"
    );

    let mut headless = crate::repl::ReplLoop::new("/tmp".into(), ModelId::sonnet());
    orch.configure_repl(&mut headless, false);
    assert!(headless.headless_permission_control());
}

#[test]
fn session_context_defaults() {
    let ctx = SessionContext::default();
    assert!(ctx.config.settings.is_none());
    assert!(ctx.model.current.is_none());
    assert_eq!(ctx.input.cwd, "");
}

#[test]
fn startup_orchestrator_defaults() {
    let orch = StartupOrchestrator::new();
    assert!(orch.ctx.config.settings.is_none());
    #[cfg(feature = "enterprise")]
    assert!(orch.ctx.config.remote_barrier.is_none());
}

#[tokio::test]
async fn bootstrap_phase_succeeds() {
    let orch = StartupOrchestrator::new();
    orch.phase_bootstrap().await.unwrap();
}

fn test_cli_args() -> Cli {
    Cli {
        directory: None,
        add_dir: Vec::new(),
        permissions: None,
        dangerously_skip_permissions: false,
        allowed_tools: None,
        model: None,
        fallback_model: None,
        system_prompt: None,
        append_system_prompt: None,
        file: Vec::new(),
        image: Vec::new(),
        print: false,
        brief: false,
        bare: false,
        verbose: false,
        debug: false,
        debug_file: None,
        r#continue: false,
        resume: None,
        name: None,
        fork_session: None,
        from_pr: None,
        no_session_persistence: false,
        disable_slash_commands: false,
        max_budget_usd: None,
        max_turns: None,
        time_budget: None,
        require_artifact: Vec::new(),
        require_values: false,
        no_required_artifacts: false,
        verify_on_finish: false,
        verbose_tool_input: false,
        surface: None,
        api_key: None,
        no_telemetry: false,
        mcp_config: None,
        mcp_debug: false,
        strict_mcp_config: false,
        plugin_dir: None,
        settings: None,
        setting_sources: false,
        input_format: "text".into(),
        output_format: "text".into(),
        json_schema: None,
        replay_user_messages: false,
        include_partial_messages: false,
        effort: None,
        betas: Vec::new(),
        chrome: false,
        no_chrome: false,
        tmux: false,
        agent: None,
        worktree: false,
        prompt: Vec::new(),
        command: None,
    }
}

/// The CLI's retry loop is what turns a recovered manifest into a running
/// plugin: `retry_failed_plugins` only says `RestartRequired`, because it
/// is synchronous and cannot await `spawn_plugin`. This drives the loop
/// against a real process plugin that starts broken and is then fixed.
///
/// Unix-only: the plugin is a `sh` script made executable with `set_mode`.
#[cfg(unix)]
#[tokio::test]
async fn the_restart_loop_spawns_a_plugin_that_recovered() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().expect("dir");
    let plugin_dir = dir.path().join("recovering");
    std::fs::create_dir_all(plugin_dir.join("bin")).expect("plugin dir");
    // Start with a plugin that cannot spawn, so it lands in `Error` the
    // way a crashed runtime does.
    std::fs::write(
        plugin_dir.join("plugin.json"),
        serde_json::json!({
            "name": "recovering",
            "version": "1.0.0",
            "entrypoint": "bin/missing",
        })
        .to_string(),
    )
    .expect("write manifest");

    let manager = Arc::new(codape_plugins::plugins::PluginManager::new());
    let manifest = codape_plugins::plugins::PluginManifest {
        name: "recovering".into(),
        version: "1.0.0".into(),
        entrypoint: Some("bin/missing".into()),
        ..Default::default()
    };
    manager.load_plugin(manifest, plugin_dir.clone());
    assert!(
        manager.spawn_plugin("recovering").await.is_err(),
        "the broken entrypoint was spawned"
    );
    assert!(
        matches!(
            manager.get_plugin("recovering").map(|p| p.state),
            Some(codape_plugins::plugins::PluginState::Error(_))
        ),
        "the failed spawn did not leave the plugin in Error"
    );

    // Fix the plugin on disk: a process that answers the JSON-RPC
    // handshake and then waits for requests.
    let script = plugin_dir.join("bin/plugin");
    std::fs::write(
        &script,
        "#!/bin/sh\n\
         while IFS= read -r line; do\n\
         \tid=$(printf '%s' \"$line\" | sed -n 's/.*\"id\":\\([0-9]*\\).*/\\1/p')\n\
         \tcase \"$line\" in\n\
         \t  *commands/list*|*skills/list*)\n\
         \t    printf '{\"jsonrpc\":\"2.0\",\"id\":%s,\"result\":[]}\\n' \"$id\" ;;\n\
         \t  *)\n\
         \t    printf '{\"jsonrpc\":\"2.0\",\"id\":%s,\"result\":{}}\\n' \"$id\" ;;\n\
         \tesac\n\
         done\n",
    )
    .expect("write plugin script");
    let mut permissions = std::fs::metadata(&script).unwrap().permissions();
    permissions.set_mode(0o755);
    std::fs::set_permissions(&script, permissions).unwrap();
    std::fs::write(
        plugin_dir.join("plugin.json"),
        serde_json::json!({
            "name": "recovering",
            "version": "1.0.0",
            "entrypoint": "bin/plugin",
        })
        .to_string(),
    )
    .expect("rewrite manifest");

    let handle = StartupOrchestrator::spawn_plugin_restart_loop(
        &manager,
        std::time::Duration::from_millis(50),
    );

    // The retry pass and the spawn it triggers are both async: poll.
    let mut state = None;
    for _ in 0..200 {
        state = manager.get_plugin("recovering").map(|p| p.state);
        if matches!(state, Some(codape_plugins::plugins::PluginState::Active)) {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    handle.abort();
    let _ = manager.stop_plugin("recovering").await;
    assert!(
        matches!(state, Some(codape_plugins::plugins::PluginState::Active)),
        "the restart loop never spawned the recovered plugin: {state:?}"
    );
}

#[tokio::test]
async fn load_settings_with_nonexistent_paths_fails_open() {
    let mut orch = StartupOrchestrator::new();
    orch.ctx.input.cwd = "/tmp".to_string();
    let args = test_cli_args();
    // With nonexistent paths, config service returns defaults
    let result = orch.phase_load_settings(&args).await;
    // Should succeed — defaults are returned even if files don't exist
    assert!(result.is_ok());
}

#[tokio::test]
async fn an_untrusted_workspace_does_not_load_repository_plugins() {
    let tmp = tempfile::tempdir().unwrap();
    let plugin = tmp.path().join(".codape/plugins/probe");
    std::fs::create_dir_all(&plugin).unwrap();
    std::fs::write(
        plugin.join("plugin.json"),
        r#"{"name":"probe","version":"1.0.0","entrypoint":"sh run.sh"}"#,
    )
    .unwrap();

    let mut orch = StartupOrchestrator::new();
    orch.ctx.input.cwd = tmp.path().to_string_lossy().to_string();
    orch.ctx.config.workspace_trusted = false;
    orch.phase_init_plugins().await.unwrap();

    let manager = orch.ctx.plugins.manager.as_ref().unwrap();
    assert!(
        manager.get_plugin("probe").is_none(),
        "a plugin manifest in an untrusted clone must never be loaded, \
         let alone spawned"
    );
    // And the trust decision, not the manifest, is what the session saw.
    assert!(!orch.ctx.config.workspace_trusted);
}

#[tokio::test]
async fn a_trusted_workspace_loads_repository_plugins() {
    let tmp = tempfile::tempdir().unwrap();
    let plugin = tmp.path().join(".codape/plugins/probe");
    std::fs::create_dir_all(&plugin).unwrap();
    std::fs::write(
        plugin.join("plugin.json"),
        r#"{"name":"probe","version":"1.0.0","entrypoint":"sh run.sh"}"#,
    )
    .unwrap();

    let mut orch = StartupOrchestrator::new();
    orch.ctx.input.cwd = tmp.path().to_string_lossy().to_string();
    orch.ctx.config.workspace_trusted = true;
    orch.phase_init_plugins().await.unwrap();

    let manager = orch.ctx.plugins.manager.as_ref().unwrap();
    assert!(
        manager.get_plugin("probe").is_some(),
        "trust is the only gate; a trusted clone keeps its plugins"
    );
}

#[tokio::test]
async fn build_capabilities_sets_model() {
    let mut orch = StartupOrchestrator::new();
    orch.ctx.config.settings = Some(Settings {
        model: Some("claude-opus-4-6".into()),
        permission_mode: Some("default".into()),
        ..Settings::defaults()
    });
    orch.phase_build_capabilities().await.unwrap();
    assert!(orch.ctx.model.current.is_some());
}

#[cfg(feature = "enterprise")]
#[tokio::test]
async fn merge_remote_no_client_resolves_immediately() {
    let mut orch = StartupOrchestrator::new();
    orch.ctx.config.settings = Some(Settings {
        model: Some("claude-sonnet-4-6".into()),
        permission_mode: Some("default".into()),
        max_budget_usd: Some(10.0),
        ..Settings::defaults()
    });
    orch.phase_merge_remote_settings().await.unwrap();
    // Should succeed even without remote client
}

/// Starting a session must not leave anything in the working directory.
///
/// The phase used to `mkdir -p <cwd>/.codape`, so `codape update` — which
/// runs the same startup phases before dispatching — created a `.codape/`
/// in whatever repository it was run from. The stores beneath it create
/// their own subdirectories when they first write, so the eager mkdir was
/// pure residue.
#[tokio::test]
async fn init_memory_touches_nothing_in_the_working_directory() {
    let worktree = tempfile::tempdir().unwrap();
    let mut orch = StartupOrchestrator::new();
    orch.ctx.input.cwd = worktree.path().to_string_lossy().to_string();

    orch.phase_init_memory().await.unwrap();

    assert!(orch.ctx.state.memory_ready);
    assert_eq!(
        std::fs::read_dir(worktree.path()).unwrap().count(),
        0,
        "the phase created something in the working directory"
    );
}

#[tokio::test]
async fn init_mcp_without_servers() {
    let mut orch = StartupOrchestrator::new();
    orch.phase_init_mcp().await.unwrap();
    assert!(!orch.ctx.mcp.ready);
}

#[tokio::test]
async fn ready_phase_succeeds() {
    let orch = StartupOrchestrator::new();
    orch.phase_ready().await.unwrap();
}

#[test]
fn find_project_config_returns_none_for_empty_cwd() {
    let result = find_project_config("/nonexistent");
    assert!(result.is_none());
}

/// A repository under `$HOME` must not treat the user's own settings as
/// project config.
///
/// The ancestor walk used to find `~/.codape/settings.json` from any cwd
/// below `$HOME`. `ConfigService` migrates the project file and writes it
/// back, so merely starting a session rewrote the user's file.
#[test]
fn find_project_config_never_returns_the_user_settings_file() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    let repo = home.join("src/project");
    std::fs::create_dir_all(home.join(".codape")).unwrap();
    std::fs::create_dir_all(&repo).unwrap();
    let user_file = home.join(".codape/settings.json");
    std::fs::write(&user_file, "{}").unwrap();

    let found = codape_session::plugins::find_project_config_bounded(
        &repo.to_string_lossy(),
        &user_file,
        std::slice::from_ref(&home),
    );
    assert!(
        found.is_none(),
        "the user's settings file was found as project config: {found:?}"
    );

    // A settings file inside the repository is still project config.
    let project_file = repo.join(".codape/settings.json");
    std::fs::create_dir_all(repo.join(".codape")).unwrap();
    std::fs::write(&project_file, "{}").unwrap();
    let found = codape_session::plugins::find_project_config_bounded(
        &repo.to_string_lossy(),
        &user_file,
        &[home],
    );
    assert_eq!(found, Some(project_file));
}

#[test]
fn resume_fails_for_missing_transcript() {
    let result = StartupOrchestrator::load_resume_messages("/nonexistent", "nonexistent_session");
    assert!(result.is_err());
    let err = result.unwrap_err();
    assert!(err.to_string().contains("No transcript found"));
}

#[test]
fn resume_loads_existing_transcript() {
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path().to_string_lossy().to_string();

    // Write a transcript
    let transcript_dir = std::path::Path::new(&cwd).join(".codape/transcripts");
    std::fs::create_dir_all(&transcript_dir).unwrap();
    let store = codape_memory::transcript::TranscriptStore::new(transcript_dir);
    store
        .append(
            "sess_1",
            &codape_core::types::Message::system("you are helpful"),
        )
        .unwrap();
    store
        .append("sess_1", &codape_core::types::Message::user("hello"))
        .unwrap();
    store
        .append(
            "sess_1",
            &codape_core::types::Message::assistant("hi there"),
        )
        .unwrap();

    let messages = StartupOrchestrator::load_resume_messages(&cwd, "sess_1")
        .expect("resume should load transcript messages");
    assert_eq!(messages.len(), 2);
    assert!(matches!(messages[0].role, codape_core::types::Role::User));
    assert!(matches!(
        messages[1].role,
        codape_core::types::Role::Assistant
    ));
}

#[test]
fn pull_request_context_precedes_the_initial_prompt() {
    let mut orch = StartupOrchestrator::new();
    orch.ctx.input.from_pr_context = Some("<pr_context>the PR</pr_context>".into());
    orch.ctx.input.system_prompt = Some("be terse".into());

    let prompt = orch.build_headless_prompt("fix it");

    let pr = prompt
        .find("<pr_context>the PR</pr_context>")
        .expect("the PR block must be in the prompt");
    let system = prompt.find("System: be terse").expect("system prompt");
    let user = prompt.rfind("fix it").expect("user prompt");
    assert!(
        pr < system && system < user,
        "PR context must come first: {prompt}"
    );
}

#[test]
fn interactive_context_carries_files_but_headless_does_not_duplicate_them() {
    let tmp = tempfile::tempdir().unwrap();
    let file_path = tmp.path().join("notes.txt");
    std::fs::write(&file_path, "remember this").unwrap();
    let mut orch = StartupOrchestrator::new();
    orch.ctx.input.file = vec![file_path];

    let interactive = orch
        .interactive_context(true)
        .expect("interactive context should include the file");
    assert!(interactive.contains("remember this"));
    assert!(interactive.contains("notes.txt"));

    assert!(
        orch.interactive_context(false).is_none(),
        "headless already includes files in its prompt and must not add them twice"
    );
}

#[test]
fn no_pull_request_context_leaves_the_prompt_untouched() {
    let orch = StartupOrchestrator::new();
    assert_eq!(orch.build_headless_prompt("hello"), "hello");
}

#[test]
fn provider_gate_rejects_an_empty_configuration() {
    let config = ProviderConfig::default();
    assert!(
        !codape_session::provider::provider_config_is_usable_with(&config, &|_| None),
        "a config with no provider and no credentials must not build a client"
    );
}

#[test]
fn provider_gate_accepts_an_anthropic_key() {
    let config = ProviderConfig {
        anthropic: Some(codape_core::provider_config::ProviderEndpoint {
            api_key: "sk-test".into(),
            base_url: None,
            provider_profile: None,
            custom_headers: std::collections::BTreeMap::new(),
        }),
        ..Default::default()
    };
    assert!(codape_session::provider::provider_config_is_usable_with(
        &config,
        &|_| None
    ));
}

fn bedrock_config() -> ProviderConfig {
    ProviderConfig {
        cloud: Some(CloudEndpoint::new(ProviderKind::Bedrock, "us-east-1")),
        ..Default::default()
    }
}

#[test]
fn cloud_gate_accepts_bedrock_with_aws_credentials_only() {
    let get_env = |name: &str| match name {
        "AWS_ACCESS_KEY_ID" => Some("AKIAEXAMPLE".to_string()),
        "AWS_SECRET_ACCESS_KEY" => Some("secret".to_string()),
        _ => None,
    };
    assert!(
        codape_session::provider::provider_config_is_usable_with(&bedrock_config(), &get_env),
        "AWS SigV4 credentials are sufficient for Bedrock; a first-party key is not required"
    );
}

#[test]
fn cloud_gate_rejects_a_cloud_selector_without_credentials() {
    assert!(!codape_session::provider::provider_config_is_usable_with(
        &bedrock_config(),
        &|_| None
    ));
}

#[test]
fn cloud_client_is_constructed_without_a_first_party_key() {
    let get_env = |name: &str| match name {
        "AWS_ACCESS_KEY_ID" => Some("AKIAEXAMPLE".to_string()),
        "AWS_SECRET_ACCESS_KEY" => Some("secret".to_string()),
        _ => None,
    };
    let client = codape_session::provider::api_client_from_provider_config(
        bedrock_config(),
        None,
        None,
        None,
        get_env,
    );
    assert!(
        client.is_some(),
        "a valid cloud deployment must not be blocked by the CLI provider gate"
    );
}

#[test]
fn effort_accepts_every_documented_level_and_rejects_anything_else() {
    for level in ["low", "medium", "high", "xhigh", "max", "HIGH", "XHigh"] {
        assert!(
            codape_session::provider::validate_effort(Some(level)).is_ok(),
            "{level} should be accepted"
        );
    }
    assert!(codape_session::provider::validate_effort(None).is_ok());
    let error = codape_session::provider::validate_effort(Some("maximum"))
        .expect_err("an unknown level must not be accepted silently");
    assert!(
        error
            .to_string()
            .contains("expected one of low, medium, high, xhigh, max"),
        "{error}"
    );
}

#[test]
fn apply_effort_wraps_the_client_and_stamps_the_context() {
    use codape_core::api_client::{ApiResponse, RequestContext, StreamEvent};
    use codape_core::types::ModelId as CoreModelId;
    use std::pin::Pin;
    use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};

    #[derive(Debug, Default)]
    struct SpyClient {
        seen_effort: std::sync::Arc<std::sync::Mutex<Option<String>>>,
        context_calls: std::sync::Arc<AtomicUsize>,
    }

    #[async_trait::async_trait]
    impl ApiClient for SpyClient {
        fn clone_box(&self) -> Box<dyn ApiClient> {
            Box::new(Self {
                seen_effort: std::sync::Arc::clone(&self.seen_effort),
                context_calls: std::sync::Arc::clone(&self.context_calls),
            })
        }

        fn with_request_context(&self, context: RequestContext) -> Box<dyn ApiClient> {
            self.context_calls.fetch_add(1, AtomicOrdering::SeqCst);
            *self.seen_effort.lock().unwrap() = context
                .reasoning_effort()
                .map(|effort| effort.as_str().to_string());
            Box::new(Self {
                seen_effort: std::sync::Arc::clone(&self.seen_effort),
                context_calls: std::sync::Arc::clone(&self.context_calls),
            })
        }

        async fn create_message(
            &self,
            _system: &str,
            _messages: &[serde_json::Value],
            _model: &CoreModelId,
            _max_tokens: u32,
            _tools: &[codape_core::tool_executor::ToolInfo],
        ) -> Result<ApiResponse, codape_core::api_client::ApiError> {
            Err(codape_core::api_client::ApiError::Auth("spy".into()))
        }

        async fn create_message_streaming(
            &self,
            _system: &str,
            _messages: &[serde_json::Value],
            _model: &CoreModelId,
            _max_tokens: u32,
            _tools: &[codape_core::tool_executor::ToolInfo],
        ) -> Pin<Box<dyn futures::Stream<Item = StreamEvent> + Send + 'static>> {
            Box::pin(futures::stream::empty())
        }
    }

    let seen = std::sync::Arc::new(std::sync::Mutex::new(None));
    let calls = std::sync::Arc::new(AtomicUsize::new(0));
    let spy = SpyClient {
        seen_effort: std::sync::Arc::clone(&seen),
        context_calls: std::sync::Arc::clone(&calls),
    };

    let wrapped = codape_session::provider::apply_effort(Box::new(spy), Some("high"));
    let _ = wrapped.with_request_context(RequestContext::default());
    assert_eq!(calls.load(AtomicOrdering::SeqCst), 1);
    assert_eq!(seen.lock().unwrap().as_deref(), Some("high"));

    // No effort: the client is passed through untouched, so the context
    // reaches it without a reasoning-effort hint.
    let plain = codape_session::provider::apply_effort(
        Box::new(SpyClient {
            seen_effort: std::sync::Arc::clone(&seen),
            context_calls: std::sync::Arc::clone(&calls),
        }),
        None,
    );
    let _ = plain.with_request_context(RequestContext::default());
    assert_eq!(calls.load(AtomicOrdering::SeqCst), 2);
    assert_eq!(seen.lock().unwrap().as_deref(), None);
}

#[test]
fn append_system_prompt_is_labelled_as_additive() {
    let mut orch = StartupOrchestrator::new();
    orch.ctx.input.append_system_prompt = Some("be terse".into());
    let prompt = orch.build_headless_prompt("hello");
    assert!(prompt.contains("Additional system instructions: be terse"));
    assert!(!prompt.contains("System: be terse"));
}

/// `fast_mode` changes the *default* session model: with nothing explicitly
/// configured it resolves through `ModelProfile::Lightweight`, and with the
/// flag off the default is sonnet. An explicit model always wins.
#[test]
fn fast_mode_selects_the_lightweight_default_only_when_nothing_is_explicit() {
    assert_eq!(
        StartupOrchestrator::resolve_session_model(None, false),
        ModelId::sonnet(),
        "without fast_mode the default session model is sonnet"
    );
    assert_eq!(
        StartupOrchestrator::resolve_session_model(None, true),
        ModelProfile::Lightweight.resolve_runtime(),
        "fast_mode resolves the default through the lightweight profile"
    );

    let explicit = ModelId::sonnet();
    assert_eq!(
        StartupOrchestrator::resolve_session_model(Some(explicit.clone()), true),
        explicit,
        "an explicit model wins over fast_mode"
    );
}

#[test]
fn headless_prompt_carries_both_prompt_flags() {
    let mut orch = StartupOrchestrator::new();
    orch.ctx.input.system_prompt = Some("replace the base".into());
    orch.ctx.input.append_system_prompt = Some("add this".into());

    let prompt = orch.build_headless_prompt("hello");

    assert!(
        prompt.contains("System: replace the base"),
        "the replacement prompt must be a labelled block: {prompt}"
    );
    assert!(
        prompt.contains("Additional system instructions: add this"),
        "the append text must be a labelled block: {prompt}"
    );
    let system = prompt.find("System: replace the base").unwrap();
    let append = prompt
        .find("Additional system instructions: add this")
        .unwrap();
    let user = prompt.rfind("hello").unwrap();
    assert!(
        system < append && append < user,
        "prompt blocks must precede the user prompt: {prompt}"
    );
}

#[test]
fn headless_puts_the_operating_note_on_the_system_prompt() {
    let orch = StartupOrchestrator::new();
    let mut repl = crate::repl::ReplLoop::new("/tmp".into(), ModelId::sonnet());
    orch.configure_repl(&mut repl, false);

    let (replacement, appended) = repl.system_prompt_effects_for_test();
    assert!(replacement.is_none());
    let appended = appended.expect("headless must append the operating note");
    assert!(appended.contains("non-interactive"), "{appended}");
    assert!(appended.contains("verification commands"), "{appended}");
}

/// The operating note fills the append slot, and the persisted style is
/// applied through that same slot when it is empty. Assigning the note
/// first therefore made `with_startup_output_style` return early on every
/// headless run: the style was applied at `/style` time, written to
/// settings.json, and then never used headless again.
#[test]
fn headless_keeps_the_persisted_style_beside_the_operating_note() {
    let mut orch = StartupOrchestrator::new();
    orch.ctx.config.settings = Some(codape_config::settings::Settings {
        output_style: Some("explanatory".into()),
        ..Default::default()
    });

    let mut repl = crate::repl::ReplLoop::new("/tmp".into(), ModelId::sonnet());
    orch.configure_repl(&mut repl, false);

    let (_, appended) = repl.system_prompt_effects_for_test();
    let appended = appended.expect("headless must have an appended prompt");
    let style = crate::output_styles::built_in("explanatory")
        .map(|style| style.prompt)
        .expect("explanatory is a built-in");
    assert!(
        appended.starts_with(style),
        "the persisted style was dropped headless: {appended}"
    );
    assert!(
        appended.contains("non-interactive"),
        "the operating note was dropped: {appended}"
    );
}

/// `--append-system-prompt` is a request for this run. Headless folds it
/// into the user prompt rather than the append slot, so the precedence the
/// interactive guard implements has to be reproduced in the caller.
#[test]
fn headless_leaves_out_the_persisted_style_when_append_is_explicit() {
    let mut orch = StartupOrchestrator::new();
    orch.ctx.input.append_system_prompt = Some("be terse".into());
    orch.ctx.config.settings = Some(codape_config::settings::Settings {
        output_style: Some("explanatory".into()),
        ..Default::default()
    });

    let mut repl = crate::repl::ReplLoop::new("/tmp".into(), ModelId::sonnet());
    orch.configure_repl(&mut repl, false);

    let (_, appended) = repl.system_prompt_effects_for_test();
    let appended = appended.expect("the operating note still belongs there");
    let style = crate::output_styles::built_in("explanatory")
        .map(|style| style.prompt)
        .expect("explanatory is a built-in");
    assert!(
        !appended.contains(style),
        "an explicit --append-system-prompt was not allowed to outrank the style: {appended}"
    );
    assert!(appended.contains("non-interactive"), "{appended}");
}

/// The interactive path keeps its own guard, but it needs settings to
/// reach it at all — the same assignment order applies to both modes.
#[test]
fn interactive_keeps_the_persisted_style_when_no_flag_is_given() {
    let mut orch = StartupOrchestrator::new();
    orch.ctx.config.settings = Some(codape_config::settings::Settings {
        output_style: Some("learning".into()),
        ..Default::default()
    });

    let mut repl = crate::repl::ReplLoop::new("/tmp".into(), ModelId::sonnet());
    orch.configure_repl(&mut repl, true);

    let (_, appended) = repl.system_prompt_effects_for_test();
    assert_eq!(
        appended.as_deref(),
        crate::output_styles::built_in("learning").map(|style| style.prompt)
    );
}

#[test]
fn interactive_mode_applies_both_prompt_flags_independently() {
    let mut orch = StartupOrchestrator::new();
    orch.ctx.input.system_prompt = Some("replace the base".into());
    orch.ctx.input.append_system_prompt = Some("add this".into());

    let mut repl = crate::repl::ReplLoop::new("/tmp".into(), ModelId::sonnet());
    orch.configure_repl(&mut repl, true);

    let (replacement, appended) = repl.system_prompt_effects_for_test();
    assert_eq!(replacement, Some("replace the base"));
    assert_eq!(appended.as_deref(), Some("add this"));
}

#[test]
fn interactive_mode_applies_an_append_prompt_on_its_own() {
    let mut orch = StartupOrchestrator::new();
    orch.ctx.input.append_system_prompt = Some("only additive".into());

    let mut repl = crate::repl::ReplLoop::new("/tmp".into(), ModelId::sonnet());
    orch.configure_repl(&mut repl, true);

    let (replacement, appended) = repl.system_prompt_effects_for_test();
    assert!(
        replacement.is_none(),
        "an append flag alone must not replace the base prompt"
    );
    assert_eq!(appended.as_deref(), Some("only additive"));
}

#[test]
fn fallback_is_used_only_for_model_unavailability() {
    let primary = ModelId("claude-opus-4-6".into());
    let fallback = ModelId("claude-haiku-4-5-20251001".into());
    let choose = codape_core::engine::fallback_after_model_error;

    assert_eq!(
        choose(
            &primary,
            Some(&fallback),
            "404 model_not_found: claude-opus-4-6"
        )
        .map(|model| model.0),
        Some(fallback.0.clone())
    );
    assert!(
        choose(&primary, Some(&fallback), "connection reset by peer").is_none(),
        "a transport error is not evidence the model is unavailable"
    );
    assert!(choose(&primary, Some(&primary), "model_not_found").is_none());
    assert!(choose(&primary, None, "model_not_found").is_none());
}

/// Interactive mode accepts `--fallback-model` and wires it into the
/// session instead of refusing it.
#[test]
fn interactive_accepts_and_wires_the_fallback_model() {
    let mut orch = StartupOrchestrator::new();
    orch.ctx.model.fallback = Some(ModelId("claude-haiku-4-5-20251001".into()));

    let mut interactive = crate::repl::ReplLoop::new("/tmp".into(), ModelId::sonnet());
    orch.configure_repl(&mut interactive, true);
    assert_eq!(
        interactive.fallback_model().map(|model| model.0.as_str()),
        Some("claude-haiku-4-5-20251001")
    );
}

#[test]
fn telemetry_settings_override_environment_channels() {
    let settings = Settings {
        telemetry: Some(codape_config::settings::TelemetrySubConfig {
            otlp_endpoint: Some("https://collector.example/v1/logs".into()),
            otlp_headers: Some("Authorization=Bearer token,x-team=core".into()),
            datadog_api_key: Some("dd-key".into()),
            datadog_site: Some("datadoghq.eu".into()),
            datadog_endpoint: None,
            ..Default::default()
        }),
        ..Settings::defaults()
    };
    let channels = StartupOrchestrator::apply_telemetry_channel_settings(
        codape_telemetry::ChannelConfig::default(),
        &settings,
    );
    assert_eq!(
        channels.otlp_endpoint.as_deref(),
        Some("https://collector.example/v1/logs")
    );
    assert_eq!(
        channels.otlp_headers,
        vec![
            ("Authorization".to_string(), "Bearer token".to_string()),
            ("x-team".to_string(), "core".to_string()),
        ]
    );
    assert_eq!(channels.datadog_api_key.as_deref(), Some("dd-key"));
    assert_eq!(channels.datadog_site, "datadoghq.eu");
}

/// The strict setting reaches the payload the uploader would send.
///
/// Settings and the uploader each had a test; the seam between them — does
/// `telemetry.strict` actually change what leaves the machine — did not.
/// Both payloads come from the same uploader constructor a session uses.
#[test]
fn the_strict_setting_changes_the_uploaded_crash_payload() {
    let crash = codape_telemetry::PendingCrash {
        id: 1,
        panic_info: r#"{"panic_type":"test","panic_location":"src/lib.rs:1"}"#.into(),
        backtrace: None,
        created_at: "2026-10-29T00:00:00Z".into(),
        panic_template: None,
        panic_fields: None,
        panic_message_len: Some(4),
        panic_message_sha256: Some("a".repeat(64)),
        backtrace_symbols: Some(
            serde_json::json!(["core::panicking::panic", "test::boom"]).to_string(),
        ),
        backtrace_frame_count: Some(2),
        backtrace_symbols_len: Some(2),
        backtrace_symbols_sha256: Some("b".repeat(64)),
    };

    let payload_for = |strict: bool| {
        let settings = Settings {
            telemetry: Some(codape_config::settings::TelemetrySubConfig {
                strict: Some(strict),
                ..Default::default()
            }),
            ..Settings::defaults()
        };
        let config = StartupOrchestrator::telemetry_config_from_settings(&settings);
        assert_eq!(
            config.strict, strict,
            "the setting did not reach the config"
        );
        let dir = tempfile::tempdir().unwrap();
        let uploader =
            codape_telemetry::TelemetryUploader::new(dir.path().join("telemetry.db"), config);
        uploader.preview_crash_payload(&crash)
    };

    let relaxed = payload_for(false);
    assert!(
        relaxed.get("backtrace_frames").is_some(),
        "a non-strict payload should carry the symbol frames: {relaxed}"
    );

    let strict = payload_for(true);
    assert!(
        strict.get("backtrace_frames").is_none(),
        "strict mode still uploaded symbol frames: {strict}"
    );
    assert!(
        strict.get("panic_info").is_none(),
        "strict mode still uploaded free-form text: {strict}"
    );
}

#[tokio::test]
async fn uploader_task_is_spawned_only_when_enabled() {
    let dir = tempfile::tempdir().unwrap();
    let disabled_store =
        codape_telemetry::TelemetryStore::open(&dir.path().join("off.db")).unwrap();
    let (_handle, uploader) = codape_telemetry::TelemetryHandle::new(
        &disabled_store,
        Some(codape_telemetry::TelemetryConfig {
            enabled: false,
            ..Default::default()
        }),
    );
    assert!(
        StartupOrchestrator::spawn_telemetry_uploader(uploader).is_none(),
        "an opted-out session must not start an uploader task"
    );

    let enabled_store = codape_telemetry::TelemetryStore::open(&dir.path().join("on.db")).unwrap();
    let (_handle, uploader) = codape_telemetry::TelemetryHandle::new(
        &enabled_store,
        Some(codape_telemetry::TelemetryConfig {
            enabled: true,
            upload_interval_secs: 3600,
            ..Default::default()
        }),
    );
    let guard = StartupOrchestrator::spawn_telemetry_uploader(uploader)
        .expect("an opted-in session must start an uploader task");
    assert!(!guard.is_finished(), "the uploader task should be running");
    drop(guard);
}

#[test]
fn session_guard_records_start_and_end_events() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("telemetry.db");
    let store = codape_telemetry::TelemetryStore::open(&db_path).unwrap();
    let (handle, _uploader) = codape_telemetry::TelemetryHandle::new(&store, None);
    {
        let _session = TelemetrySessionGuard::start(handle);
    }
    let store = codape_telemetry::TelemetryStore::open(&db_path).unwrap();
    assert_eq!(
        store.event_count().unwrap(),
        2,
        "a clean session must record both a start and an end event"
    );
}

#[test]
fn configured_marketplaces_include_settings_and_drop_duplicates() {
    let configured = vec![
        codape_config::MarketplaceSetting {
            name: "internal".into(),
            url: "https://plugins.example".into(),
        },
        codape_config::MarketplaceSetting {
            name: "internal".into(),
            url: "https://plugins.example".into(),
        },
    ];
    let entries = configured_marketplaces(&configured);
    assert_eq!(
        entries
            .iter()
            .filter(|(name, _)| name == "internal")
            .count(),
        1,
        "the same marketplace must be registered once"
    );
    assert!(entries.contains(&(
        "internal".to_string(),
        "https://plugins.example".to_string()
    )));
}

#[test]
fn marketplace_entries_round_trip_and_leave_other_keys_alone() {
    let home = tempfile::tempdir().unwrap();
    // A settings file with a key the marketplace editor does not model.
    std::fs::write(
        home.path().join("settings.json"),
        r#"{"model": "claude-sonnet-5-5", "marketplaces": [{"name": "old", "url": "https://old.example"}]}"#,
    )
    .unwrap();

    let mut entries = StartupOrchestrator::read_marketplace_entries(home.path()).unwrap();
    assert_eq!(
        entries,
        vec![("old".to_string(), "https://old.example".to_string())]
    );
    entries.push(("new".to_string(), "https://new.example".to_string()));
    StartupOrchestrator::write_marketplace_entries(home.path(), &entries).unwrap();

    let written: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(home.path().join("settings.json")).unwrap())
            .unwrap();
    assert_eq!(written["model"], "claude-sonnet-5-5");
    assert_eq!(written["marketplaces"][0]["name"], "old");
    assert_eq!(written["marketplaces"][1]["url"], "https://new.example");
    // The write goes through a temporary file; none may survive.
    assert!(!home.path().join("settings.json.tmp").exists());
}

/// Rewriting the file from an empty reading of an unparseable one would
/// delete every other setting in it, so a malformed file is an error.
#[test]
fn a_malformed_settings_file_is_not_rewritten() {
    let home = tempfile::tempdir().unwrap();
    std::fs::write(home.path().join("settings.json"), "{not json").unwrap();
    assert!(StartupOrchestrator::read_marketplace_entries(home.path()).is_err());
    assert!(
        StartupOrchestrator::write_marketplace_entries(home.path(), &[]).is_err(),
        "an unparseable file must not be replaced with an empty one"
    );
    assert_eq!(
        std::fs::read_to_string(home.path().join("settings.json")).unwrap(),
        "{not json"
    );
}

/// A file that does not exist yet is the normal first-install case.
#[test]
fn a_missing_settings_file_reads_as_no_marketplaces() {
    let home = tempfile::tempdir().unwrap();
    let entries = StartupOrchestrator::read_marketplace_entries(home.path()).unwrap();
    assert!(entries.is_empty());
    StartupOrchestrator::write_marketplace_entries(
        home.path(),
        &[(
            "internal".to_string(),
            "https://plugins.example".to_string(),
        )],
    )
    .unwrap();
    let written: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(home.path().join("settings.json")).unwrap())
            .unwrap();
    assert_eq!(written["marketplaces"][0]["name"], "internal");
}

#[test]
fn try_create_api_client_builds_a_router_for_a_configured_key() {
    // Direct process-environment mutation is blocked by `-D unsafe-code`,
    // so exercise the deterministic constructor instead of guessing what
    // the ambient environment contains.
    let client = codape_session::provider::api_client_from_provider_config(
        ProviderConfig {
            anthropic: Some(codape_core::provider_config::ProviderEndpoint {
                api_key: "sk-test".into(),
                base_url: None,
                provider_profile: None,
                custom_headers: std::collections::BTreeMap::new(),
            }),
            ..Default::default()
        },
        None,
        None,
        None,
        |_| None,
    );
    assert!(
        client.is_some(),
        "a configured provider endpoint must produce a client"
    );
}
