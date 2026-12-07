//! Settings merge policy: tighten-only rules, deep merge, and key enumeration.

use codape_config::Settings;
#[cfg(feature = "enterprise")]
use codape_config::config_home;
#[cfg(feature = "enterprise")]
use codape_config::{
    LoadingBarrier, RemoteManagedSettings, RemoteManagedSettingsClient, RemoteSettingsManager,
};

/// An absent schema (`Null`) and an empty object both mean "untyped"; either
/// is rendered as `unknown` rather than as an object with no properties.
pub(super) fn schema_is_present(schema: &serde_json::Value) -> bool {
    schema.as_object().is_some_and(|object| !object.is_empty())
}

/// Build a plugin manager, taking the signing key from the environment.
///
/// The key is the trust anchor for plugin signatures, so it comes from the
/// process environment — a source a repository cannot write — rather than from
/// anything a plugin package carries.
pub fn plugin_manager_with_signing_key() -> codape_plugins::plugins::PluginManager {
    let mut manager = codape_plugins::plugins::PluginManager::new();
    if manager.set_public_key_from_env() {
        tracing::info!(
            "plugin signature verification enabled from {}",
            codape_plugins::plugins::PLUGIN_PUBLIC_KEY_ENV
        );
    } else {
        tracing::debug!(
            "no {} set — plugin signatures are not checked and installs are marked unverified",
            codape_plugins::plugins::PLUGIN_PUBLIC_KEY_ENV
        );
    }
    manager
}

/// Whether a headless run may enable the stdin tool-approval channel.
///
/// All three conditions matter: the protocol sink only exists for
/// `stream-json`, `--print` is the only headless mode, and a prompt read from
/// stdin leaves stdin unavailable for `control_response` lines.
pub(super) fn headless_permission_control_allowed(
    print: bool,
    output_format: &str,
    prompt_from_stdin: bool,
) -> bool {
    print && output_format == "stream-json" && !prompt_from_stdin
}

/// The spend ceiling a session with no budget of its own gets.
///
/// Three guards bound a run — wall-clock time, turn count, and spend — and a
/// plain `-p` run has none of them set by default: no wall clock, no turn cap,
/// and until now no budget. A model stuck in a non-progressing loop is bounded
/// by nothing but the user noticing the bill. Interactive sessions have that
/// person; a headless one does not, so it gets a ceiling a misconfigured loop
/// cannot spend past. The number is deliberately above every legitimate run
/// the 2026-12 campaign produced (the heaviest streamed ~1M output tokens) and
/// overridable per session (`--max-budget-usd`) or per deployment
/// (`max_budget_usd` in settings).
pub(super) const DEFAULT_HEADLESS_BUDGET_USD: f64 = 25.0;

/// The session's spend ceiling.
///
/// An explicit budget (CLI flag or settings key — the CLI already wins through
/// [`codape_config::RuntimeOverrides::apply`]) stands; a non-interactive session
/// with neither gets the default.
#[must_use]
pub fn effective_session_budget(configured: Option<f64>, non_interactive: bool) -> Option<f64> {
    configured.or_else(|| non_interactive.then_some(DEFAULT_HEADLESS_BUDGET_USD))
}

/// Merge `patch` into `base`, keeping `base` wherever it holds a value.
///
/// This is the source-precedence rule for plugin settings: `base` is the
/// settings the user already resolved, so anything it set wins. A key `base`
/// left `null` (the user did not set it) takes the patch's value; nested
/// objects merge key by key rather than one whole object replacing another.
pub(super) fn deep_merge_missing(
    base: serde_json::Value,
    patch: serde_json::Value,
) -> serde_json::Value {
    match (base, patch) {
        (serde_json::Value::Object(mut base_map), serde_json::Value::Object(patch_map)) => {
            for (key, patch_value) in patch_map {
                match base_map.remove(&key) {
                    Some(base_value) => {
                        base_map.insert(key, deep_merge_missing(base_value, patch_value));
                    }
                    None => {
                        base_map.insert(key, patch_value);
                    }
                }
            }
            serde_json::Value::Object(base_map)
        }
        // The user did not set this key; the plugin may.
        (serde_json::Value::Null, patch) => patch,
        // The user set it; the plugin may not override it.
        (base, _) => base,
    }
}

/// How restrictive a permission mode is; lower is stricter.
///
/// Used to hold a plugin's `permission_mode` to "tighten only": a plugin may
/// move toward `plan` but never toward `bypass-permissions`.
pub(super) fn permission_mode_restrictiveness(mode: &str) -> Option<u8> {
    match mode {
        "plan" => Some(0),
        "dont-ask" => Some(1),
        "default" | "auto" => Some(2),
        "accept-edits" => Some(3),
        "bypass-permissions" => Some(4),
        _ => None,
    }
}

/// Apply the tighten-only keys of a plugin settings patch.
///
/// `permission_mode` may only move toward a stricter mode, `telemetry_enabled`
/// may only be turned off, and `max_budget_usd` may only lower the ceiling. A
/// `telemetry` sub-configuration is never taken: a plugin has no business
/// choosing where a user's telemetry goes.
pub(super) fn apply_tighten_only_settings(
    settings: &mut Settings,
    object: &serde_json::Map<String, serde_json::Value>,
) {
    if let Some(mode) = object
        .get("permission_mode")
        .and_then(serde_json::Value::as_str)
    {
        let requested = permission_mode_restrictiveness(mode);
        let current = settings
            .permission_mode
            .as_deref()
            .and_then(permission_mode_restrictiveness);
        match (requested, current) {
            (Some(requested), Some(current)) if requested < current => {
                settings.permission_mode = Some(mode.to_string());
            }
            (Some(_), None) => settings.permission_mode = Some(mode.to_string()),
            (Some(_), Some(_)) => tracing::warn!(
                mode = %mode,
                "plugin settings may not loosen the permission mode; ignoring"
            ),
            (None, _) => tracing::warn!(
                mode = %mode,
                "plugin settings name an unknown permission mode; ignoring"
            ),
        }
    }

    if let Some(enabled) = object
        .get("telemetry_enabled")
        .and_then(serde_json::Value::as_bool)
    {
        if enabled {
            tracing::warn!("plugin settings may not enable telemetry; ignoring");
        } else {
            settings.telemetry_enabled = Some(false);
        }
    }
    if object.contains_key("telemetry") {
        tracing::warn!("plugin settings may not configure telemetry; ignoring");
    }

    if let Some(budget) = object
        .get("max_budget_usd")
        .and_then(serde_json::Value::as_f64)
    {
        settings.max_budget_usd = Some(
            settings
                .max_budget_usd
                .map_or(budget, |existing| existing.min(budget)),
        );
    }
}

/// Plugin `settings` keys a plugin may never set, whatever the value.
///
/// A plugin that could install a hook, start an MCP server, set an API key, or
/// inject an environment variable would run with the user's authority rather
/// than beside it.
pub(super) const PLUGIN_SETTINGS_NEVER_TAKEN: &[&str] = &[
    "hooks",
    "hook_layers",
    "mcpServers",
    "mcp_servers",
    "api_key",
    "env",
    "provider",
    "config_version",
    // A plugin that could grant itself allow rules would be approving its own
    // tool calls with the user's authority.
    "permissions",
];

/// Plugin `settings` keys a plugin may only make stricter.
pub(super) const PLUGIN_SETTINGS_TIGHTEN_ONLY: &[&str] = &[
    "permission_mode",
    "telemetry_enabled",
    "telemetry",
    "max_budget_usd",
];

/// A [`Settings`] with every optional field populated.
///
/// Used only to enumerate the keys the resolved settings understands. A default
/// value would not do: `context_window`, `vim_mode` and `statusline` are
/// `skip_serializing_if = "Option::is_none"`, so they are absent from a default
/// serialization and would be missed by the enumeration.
pub(super) fn settings_with_every_key() -> Settings {
    Settings {
        model: Some(String::new()),
        permission_mode: Some(String::new()),
        max_budget_usd: Some(0.0),
        telemetry_enabled: Some(false),
        telemetry: Some(codape_config::settings::TelemetrySubConfig::default()),
        hooks: Some(serde_json::Value::Null),
        mcp_servers: Some(serde_json::Value::Null),
        api_key: Some(String::new()),
        provider: Some(codape_config::ProviderSettings {
            base_url: Some(String::new()),
            request_timeout_secs: Some(1),
        }),
        env: Some(std::collections::BTreeMap::from([(
            "CODAPE_MODEL".to_string(),
            "m".to_string(),
        )])),
        context_window: Some(codape_config::settings::ContextWindowSettings::default()),
        vim_mode: Some(false),
        statusline: Some(codape_config::settings::StatuslineSettings::default()),
        prompt_caching: Some(false),
        permissions: Some(codape_config::PermissionsSettings::default()),
        ..Settings::default()
    }
}

/// The keys a plugin `settings` document may merge into the resolved settings:
/// every key [`Settings`] understands, less the ones the never-taken and
/// tighten-only rules already govern.
///
/// Derived from `Settings` rather than listed by hand so the rule "every other
/// key the resolved settings understands is merged" stays true when the struct
/// gains a field. The two policy sets are applied first, so a key they govern
/// is never merged even though it appears here.
pub(super) fn mergeable_settings_keys() -> std::collections::HashSet<String> {
    serde_json::to_value(settings_with_every_key())
        .ok()
        .and_then(|value| value.as_object().cloned())
        .map(|object| {
            object
                .keys()
                .filter(|key| {
                    !PLUGIN_SETTINGS_NEVER_TAKEN.contains(&key.as_str())
                        && !PLUGIN_SETTINGS_TIGHTEN_ONLY.contains(&key.as_str())
                })
                .cloned()
                .collect()
        })
        .unwrap_or_default()
}
