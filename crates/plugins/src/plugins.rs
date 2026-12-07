//! Plugin manager — loading, handles, marketplace reconciliation.

use crate::declarations::{
    ToolTypeSchema, builtin_tools_declaration_with_results, engine_declaration, mcp_declaration,
    tsconfig_declaration,
};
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

/// Plugin lifecycle state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PluginState {
    /// Plugin manifest discovered but not loaded.
    Discovered,
    /// Plugin is being loaded.
    Loading,
    /// Plugin is active and its commands/skills are registered.
    Active,
    /// Plugin failed to load.
    Error(String),
    /// Plugin was uninstalled.
    Uninstalled,
    /// Plugin is being downloaded from marketplace.
    Installing,
}

/// A handle to a loaded plugin.
#[derive(Debug)]
pub struct PluginHandle {
    /// The plugin name.
    pub name: String,
    /// The plugin version.
    pub version: String,
    /// Current state.
    pub state: PluginState,
    /// Path to the plugin directory.
    pub path: PathBuf,
    /// Commands registered by this plugin.
    pub commands: Vec<String>,
    /// Skills registered by this plugin.
    pub skills: Vec<String>,
    /// The manifest's `hooks` document, as written.
    ///
    /// Kept so [`PluginManager::plugin_hooks`] can contribute the plugin's
    /// hooks to the Plugin hook tier.
    pub hooks: Option<Value>,
    /// The manifest's `agents` document, as written.
    ///
    /// Kept so [`PluginManager::plugin_agents`] can expose the definitions an
    /// active plugin ships.
    pub agents: Option<Value>,
    /// The manifest's `mcpServers` document, as written.
    ///
    /// Kept so [`PluginManager::plugin_mcp_servers`] can merge the servers an
    /// active plugin starts.
    pub mcp_servers: Option<Value>,
    /// The manifest's `outputStyles` document, as written.
    ///
    /// Kept so [`PluginManager::plugin_output_styles`] can expose the styles
    /// active plugins ship.
    pub output_styles: Option<Value>,
    /// The manifest's `themes` document, as written.
    ///
    /// Kept so [`PluginManager::plugin_themes`] can expose the themes active
    /// plugins ship.
    pub themes: Option<Value>,
    /// The manifest's `workflows` document, as written.
    ///
    /// Kept so [`PluginManager::plugin_workflows`] can expose the workflows
    /// active plugins ship.
    pub workflows: Option<Value>,
    /// The manifest's `monitors` document, as written.
    ///
    /// Kept so [`PluginManager::plugin_monitors`] can expose the monitors
    /// active plugins ship.
    pub monitors: Option<Value>,
    /// The manifest's `lspServers` document, as written.
    ///
    /// Kept so [`PluginManager::plugin_lsp_servers`] can expose the language
    /// servers active plugins start.
    pub lsp_servers: Option<Value>,
    /// The manifest's `channels` document, as written.
    ///
    /// Kept so [`PluginManager::plugin_channels`] can expose the channels
    /// active plugins serve.
    pub channels: Option<Value>,
    /// The manifest's `binaries` document, as written.
    ///
    /// Kept so [`PluginManager::plugin_binaries`] can expose the pinned
    /// binaries an active plugin declares, and
    /// [`PluginManager::fetch_plugin_binaries`] can download them.
    pub binaries: Option<Value>,
    /// The manifest's `types` document, as written.
    ///
    /// Kept so [`PluginManager::plugin_types`] can expose the declaration
    /// paths an active plugin ships.
    pub types: Option<Value>,
    /// The manifest's `settings` document, as written.
    ///
    /// Kept so [`PluginManager::plugin_settings`] can merge the settings an
    /// active plugin contributes while it is enabled.
    pub settings: Option<Value>,
    /// The manifest's `experimental` document, as written.
    ///
    /// Kept so [`PluginManager::plugin_experimental`] can expose the raw
    /// per-plugin value to callers that know how to expand it.
    pub experimental: Option<Value>,
    /// Number of retry attempts for error recovery.
    pub retry_count: u32,
    /// Maximum retry attempts before giving up.
    pub max_retries: u32,
    /// Whether the installed archive matched a configured signing key.
    ///
    /// False means the code was installed without anything having been
    /// checked — either no key is configured or the plugin predates it.
    pub verified: bool,
    /// When the last recovery attempt was made, for the backoff between them.
    pub last_retry_at: Option<chrono::DateTime<chrono::Utc>>,
}

/// Plugin runtime type.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[derive(Default)]
pub enum RuntimeType {
    /// External process (JSON-RPC over stdio).
    #[default]
    Process,
    /// WASM module, run in-process by the `wasm-runtime` feature.
    Wasm,
}

impl std::fmt::Display for RuntimeType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Process => write!(f, "process"),
            Self::Wasm => write!(f, "wasm"),
        }
    }
}

/// A plugin author, as declared in `plugin.json`.
///
/// Claude's manifest writes this as an object (`{"name": ..., "email": ...}`)
/// and Codape manifests in the wild write it as a bare string. Both parse:
/// an object used to fail the whole manifest, which took the plugin with it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct PluginAuthor {
    /// Author name.
    pub name: String,
    /// Author contact address.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub email: Option<String>,
}

impl From<&str> for PluginAuthor {
    fn from(name: &str) -> Self {
        Self {
            name: name.to_string(),
            email: None,
        }
    }
}

impl From<String> for PluginAuthor {
    fn from(name: String) -> Self {
        Self { name, email: None }
    }
}

impl std::fmt::Display for PluginAuthor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.name)
    }
}

impl<'de> Deserialize<'de> for PluginAuthor {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Repr {
            /// `"author": "name"`.
            Name(String),
            /// `"author": {"name": ..., "email": ...}`.
            Full {
                name: String,
                #[serde(default)]
                email: Option<String>,
            },
        }

        Ok(match Repr::deserialize(deserializer)? {
            Repr::Name(name) => Self { name, email: None },
            Repr::Full { name, email } => Self { name, email },
        })
    }
}

/// One entry of a manifest's `userConfig` block.
///
/// The keys of the map are the option names, which become
/// `CODAPE_PLUGIN_OPTION_<KEY>` environment variables in the plugin process.
/// [`PluginManifest::resolve_options`] enforces the declaration: a supplied
/// value is checked against `type`, `options`, `min` and `max`, and a value
/// that does not fit is refused by name.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UserConfigField {
    /// Declared value type: `string`, `number`, `boolean`, `directory` or `file`.
    #[serde(rename = "type", default, skip_serializing_if = "Option::is_none")]
    pub value_type: Option<String>,
    /// Human-readable label.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Human-readable explanation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Whether the plugin needs this option to run.
    #[serde(default)]
    pub required: bool,
    /// Default value. Refused for `sensitive` options: a secret written into
    /// `plugin.json` is a secret in a file that gets committed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default: Option<Value>,
    /// Whether the value is a secret.
    #[serde(default)]
    pub sensitive: bool,
    /// Whether several values may be supplied.
    #[serde(default)]
    pub multiple: bool,
    /// Allowed values for a `string` option; a value outside the list is refused.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub options: Option<Value>,
    /// Minimum for a `number` option; a value below it is refused.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min: Option<Value>,
    /// Maximum for a `number` option; a value above it is refused.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max: Option<Value>,
}

/// Environment variable prefix for plugin options: `<PREFIX><KEY>`.
pub const PLUGIN_OPTION_ENV_PREFIX: &str = "CODAPE_PLUGIN_OPTION_";

/// A plugin manifest — parsed from plugin.json.
///
/// Unknown fields are a hard parse error (`deny_unknown_fields`): a field a
/// plugin author invents, or misspells, is reported by name instead of being
/// silently dropped on the floor. Fields that belong to Claude's documented
/// manifest but that Codape does not act on yet are declared here anyway and
/// reported by [`PluginManifest::unimplemented_fields`], which is logged when
/// the plugin is loaded.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PluginManifest {
    /// JSON schema URL (`$schema`), as written by the plugin scaffolding.
    #[serde(rename = "$schema", default, skip_serializing_if = "Option::is_none")]
    pub schema: Option<String>,
    /// Plugin name.
    pub name: String,
    /// Human-readable name, for display.
    #[serde(
        rename = "displayName",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub display_name: Option<String>,
    /// Plugin version.
    #[serde(default)]
    pub version: String,
    /// Plugin description.
    #[serde(default)]
    pub description: String,
    /// Plugin author — a string or an object.
    #[serde(default)]
    pub author: PluginAuthor,
    /// Project homepage.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub homepage: Option<String>,
    /// Source repository.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repository: Option<String>,
    /// License identifier.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub license: Option<String>,
    /// Search keywords.
    #[serde(default)]
    pub keywords: Vec<String>,
    /// Whether the plugin is enabled without being asked for.
    #[serde(
        rename = "defaultEnabled",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub default_enabled: Option<bool>,
    /// Free-form metadata.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata: Option<Value>,
    /// Minimum Codape version required.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_version: Option<String>,
    /// Commands this plugin provides.
    #[serde(default)]
    pub commands: Vec<String>,
    /// Skills this plugin provides.
    #[serde(default)]
    pub skills: Vec<String>,
    /// Other plugins this plugin depends on.
    #[serde(default)]
    pub dependencies: Vec<String>,
    /// Ed25519 signature carried inside the manifest (hex-encoded).
    ///
    /// Advisory only: the manifest lives inside the archive it would have to
    /// sign, so a signature here can never be checked against the archive
    /// bytes. Archive installs use a detached signature instead — a
    /// `<archive>.sig` sidecar, or one supplied by the caller.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signature: Option<String>,
    /// Runtime type: "process" (default) or "wasm".
    #[serde(default)]
    pub runtime: RuntimeType,
    /// Entrypoint command for process plugins (e.g., "bin/plugin", "node index.js").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entrypoint: Option<String>,
    /// Environment variables for the plugin process.
    #[serde(default)]
    pub env: HashMap<String, String>,
    /// Options the user configures, injected as `CODAPE_PLUGIN_OPTION_<KEY>`.
    #[serde(rename = "userConfig", default)]
    pub user_config: HashMap<String, UserConfigField>,
    /// Hooks this plugin contributes to the Plugin hook tier.
    ///
    /// Either a bare array (`[{ ... }, ...]`) or an object wrapping one
    /// (`{"hooks": [ ... ]}`). [`PluginManager::plugin_hooks`] normalizes both
    /// into the document the hooks loader accepts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hooks: Option<Value>,
    /// Agent definitions shipped by the plugin.
    ///
    /// Both documented shapes are accepted: an object mapping each agent name
    /// to its definition (`{"agents": {"name": { ... }}}`) and an array of
    /// definitions that carry their own `name` (`{"agents": [{"name": ...}]}`).
    /// [`PluginManager::plugin_agents`] normalizes both into pairs; an entry
    /// with no usable name is reported and refused, not dropped silently.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agents: Option<Value>,
    /// MCP servers the plugin contributes.
    ///
    /// The declared shape is an object mapping server names to their launch
    /// configuration. [`PluginManager::plugin_mcp_servers`] merges the
    /// servers of all active plugins; a duplicate server name is refused with
    /// a warning rather than one plugin silently replacing another.
    #[serde(
        rename = "mcpServers",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub mcp_servers: Option<Value>,

    // ── Component sources ────────────────────────────────────────────────
    // Retained on the manifest and copied into `PluginHandle`, so the
    // `PluginManager::plugin_*` accessors can expose them to the host.
    /// Output styles shipped by the plugin.
    #[serde(
        rename = "outputStyles",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub output_styles: Option<Value>,
    /// Themes shipped by the plugin.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub themes: Option<Value>,
    /// Workflows shipped by the plugin.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workflows: Option<Value>,
    /// Background monitor scripts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub monitors: Option<Value>,
    /// LSP servers the plugin starts.
    #[serde(
        rename = "lspServers",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub lsp_servers: Option<Value>,
    /// Channels the plugin serves.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channels: Option<Value>,
    /// Binaries to fetch, with their SHA-256 pins.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub binaries: Option<Value>,
    /// Type declarations for the plugin's authoring surface.
    #[serde(rename = "types", default, skip_serializing_if = "Option::is_none")]
    pub types: Option<Value>,
    /// Settings merged into the user's settings while the plugin is enabled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settings: Option<Value>,
    /// Experimental features (`themes`, `outputStyles`, `evals`, ...).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub experimental: Option<Value>,
}

impl PluginManifest {
    /// Fields this manifest declares that Codape accepts but does not act on.
    ///
    /// Every documented Claude component is now a real, validated component
    /// source, so this is empty. The method is kept because callers log the
    /// result at load time; if a future manifest field is accepted purely so a
    /// Claude-shaped file parses, it belongs here and in
    /// [`Self::warn_unimplemented_fields`] until a `plugin_*` accessor exists.
    #[must_use]
    pub const fn unimplemented_fields(&self) -> Vec<&'static str> {
        Vec::new()
    }

    /// Log the declared-but-unimplemented fields, if any.
    pub fn warn_unimplemented_fields(&self) {
        let fields = self.unimplemented_fields();
        if !fields.is_empty() {
            tracing::warn!(
                plugin = %self.name,
                fields = ?fields,
                "plugin.json declares fields Codape does not implement; they have no effect"
            );
        }
    }

    /// Resolve the values of the manifest's `userConfig` options.
    ///
    /// Resolution order for each declared option:
    /// 1. `provided` — a value the host has already resolved (from its own
    ///    configuration, or from the OS keychain: Codape's `keyring://`
    ///    convention lives in `codape-config`).
    /// 2. `lookup` — normally Codape's own environment, for
    ///    `CODAPE_PLUGIN_OPTION_<KEY>`.
    /// 3. The manifest's `default`, which a `sensitive` option may not have.
    ///
    /// Errors are deliberate and loud, because every one of them is a way for a
    /// secret to end up somewhere it should not: an option name that cannot be
    /// an environment variable, a plaintext default for a sensitive option, an
    /// unresolved `keyring://` reference, or a required option with no value.
    pub fn resolve_options<F>(
        &self,
        provided: &HashMap<String, String>,
        lookup: F,
    ) -> Result<HashMap<String, String>, String>
    where
        F: Fn(&str) -> Option<String>,
    {
        let mut values = HashMap::new();

        for (key, field) in &self.user_config {
            if !is_valid_option_key(key) {
                return Err(format!(
                    "userConfig option '{key}' is not a usable environment variable name \
                     (letters, digits and underscore, not starting with a digit)"
                ));
            }

            if field.sensitive && field.default.is_some() {
                return Err(format!(
                    "userConfig option '{key}' is sensitive but has a plaintext default in \
                     plugin.json; a secret belongs in the keychain or the environment, not in \
                     the manifest"
                ));
            }

            let env_key = format!("{PLUGIN_OPTION_ENV_PREFIX}{key}");
            let resolved = non_empty(provided.get(key).cloned())
                .or_else(|| non_empty(lookup(&env_key)))
                .or_else(|| {
                    field
                        .default
                        .as_ref()
                        .and_then(value_to_env_string)
                        .and_then(|v| non_empty(Some(v)))
                });

            let Some(value) = resolved else {
                if field.required {
                    return Err(format!(
                        "userConfig option '{key}' is required but no value was supplied \
                         (set {env_key} or configure the plugin)"
                    ));
                }
                tracing::debug!(
                    plugin = %self.name,
                    option = %key,
                    "optional userConfig option not supplied; not injecting it"
                );
                continue;
            };

            if field.sensitive && value.starts_with("keyring://") {
                return Err(format!(
                    "userConfig option '{key}' is sensitive and its value is still the \
                     keyring reference '{value}'; resolve it before handing it to a plugin \
                     (keychain access lives in codape-config, behind its `keyring` feature)"
                ));
            }

            validate_option_value(key, field, &value)?;

            values.insert(key.clone(), value);
        }

        Ok(values)
    }

    /// Build the environment a plugin process is spawned with.
    ///
    /// The manifest's static `env` is carried over, with `${user_config.KEY}`
    /// substitution applied, and one `CODAPE_PLUGIN_OPTION_<KEY>` variable is
    /// added per resolved option. Sensitive values travel the same way, which
    /// is Claude's design too — they are in the child's environment, visible to
    /// the plugin and to the process table of the same user.
    #[must_use]
    pub fn build_env(&self, values: &HashMap<String, String>) -> HashMap<String, String> {
        let mut env: HashMap<String, String> = self
            .env
            .iter()
            .map(|(k, v)| (k.clone(), substitute_user_config(v, values)))
            .collect();

        for (key, value) in values {
            env.insert(format!("{PLUGIN_OPTION_ENV_PREFIX}{key}"), value.clone());
        }

        for (key, value) in &env {
            if value.contains("${user_config.") {
                tracing::warn!(
                    plugin = %self.name,
                    variable = %key,
                    "environment variable still contains an unresolved \
                     ${{user_config.KEY}} placeholder"
                );
            }
        }

        env
    }
}

/// Whether an option name can be turned into an environment variable safely.
fn is_valid_option_key(key: &str) -> bool {
    let mut chars = key.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphabetic() || c == '_' => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Treat an empty or blank value as "not supplied".
fn non_empty(value: Option<String>) -> Option<String> {
    value.filter(|v| !v.trim().is_empty())
}

/// Render a JSON default as an environment variable value.
///
/// Scalars stringify; a default that is an object or an array has no
/// environment-variable form and is not injected.
fn value_to_env_string(value: &Value) -> Option<String> {
    match value {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(b.to_string()),
        Value::Null | Value::Array(_) | Value::Object(_) => None,
    }
}

/// Check a resolved `userConfig` value against the option's declared schema.
///
/// The manifest declares what a value must look like (`type`, `options`,
/// `min`, `max`); the host is the only place that can enforce it, because the
/// value arrives as an environment string from the user's configuration. A
/// value that does not fit the declaration is refused with the option name and
/// the constraint, so the user learns which key is wrong instead of watching
/// the plugin fail on a value it never expected.
///
/// `type` is treated as advisory only in the sense that an unknown type
/// (`directory`, `file`, or a value Codape does not know) is accepted as a
/// string: the declaration still has to be a string to reach a plugin's
/// environment. A `min`/`max` pair implies a numeric option even when `type`
/// is absent, matching Claude's manifests, where `min`/`max` carry the numeric
/// intent on their own.
fn validate_option_value(key: &str, field: &UserConfigField, value: &str) -> Result<(), String> {
    if let Some(allowed) = declared_options(field)
        && !allowed.is_empty()
        && !allowed.iter().any(|candidate| candidate == value)
    {
        return Err(format!(
            "userConfig option '{key}' value '{value}' is not one of the allowed options \
                 ({}); update the plugin configuration",
            allowed.join(", ")
        ));
    }

    let declared_type = field.value_type.as_deref().map(str::to_ascii_lowercase);
    let wants_number =
        declared_type.as_deref() == Some("number") || field.min.is_some() || field.max.is_some();

    if wants_number {
        let parsed: f64 = value.parse().map_err(|_| {
            format!("userConfig option '{key}' expects a number but the value '{value}' is not one")
        })?;
        if let Some(min) = field.min.as_ref().and_then(Value::as_f64)
            && parsed < min
        {
            return Err(format!(
                "userConfig option '{key}' value {parsed} is below the declared minimum {min}"
            ));
        }
        if let Some(max) = field.max.as_ref().and_then(Value::as_f64)
            && parsed > max
        {
            return Err(format!(
                "userConfig option '{key}' value {parsed} is above the declared maximum {max}"
            ));
        }
        return Ok(());
    }

    if declared_type.as_deref() == Some("boolean") && value != "true" && value != "false" {
        return Err(format!(
            "userConfig option '{key}' expects a boolean (true or false) but the value \
             '{value}' is not one"
        ));
    }

    Ok(())
}

/// The allowed values of an option's `options` list, as environment strings.
///
/// A malformed `options` (not an array, or holding a non-scalar) yields `None`
/// and the constraint is not applied: the list cannot be checked, and refusing
/// every value because the manifest is malformed would make the option
/// unusable.
fn declared_options(field: &UserConfigField) -> Option<Vec<String>> {
    let Value::Array(items) = field.options.as_ref()? else {
        return None;
    };
    Some(
        items
            .iter()
            .filter_map(value_to_env_string)
            .collect::<Vec<_>>(),
    )
}

/// Substitute `${user_config.KEY}` references with resolved option values.
///
/// Unknown keys are left as they were written, so a manifest author can see
/// what did not resolve rather than getting an empty string.
#[must_use]
pub fn substitute_user_config<S: std::hash::BuildHasher>(
    text: &str,
    values: &HashMap<String, String, S>,
) -> String {
    let mut out = text.to_string();
    for (key, value) in values {
        out = out.replace(&format!("${{user_config.{key}}}"), value);
    }
    out
}

/// Environment variable carrying the plugin signing key.
pub const PLUGIN_PUBLIC_KEY_ENV: &str = "CODAPE_PLUGIN_PUBLIC_KEY";

/// What a signature check against the configured key concluded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SignatureCheck {
    /// A configured key matched the archive.
    Verified,
    /// No key is configured, so nothing was checked.
    Unverified,
}

/// A host callback that re-spawns a plugin a retry recovered.
type RestartCallback = Arc<dyn Fn(&str) -> Result<(), String> + Send + Sync>;

/// A callback a host registers to re-spawn a plugin that a retry recovered.
///
/// `retry_failed_plugins` runs synchronously and cannot await a spawn, so the
/// host can either spawn asynchronously here (for example with `tokio::spawn`)
/// and return `Ok(())`, or leave the handler unset and act on the
/// [`RetryOutcome::RestartRequired`] signal the retry returns.
#[derive(Clone)]
pub struct PluginRestartHandler {
    inner: RestartCallback,
}

impl std::fmt::Debug for PluginRestartHandler {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("PluginRestartHandler")
    }
}

impl PluginRestartHandler {
    /// Wrap a restart callback.
    #[must_use]
    pub fn new(f: impl Fn(&str) -> Result<(), String> + Send + Sync + 'static) -> Self {
        Self { inner: Arc::new(f) }
    }

    /// Invoke the callback for a plugin.
    pub fn call(&self, plugin: &str) -> Result<(), String> {
        (self.inner)(plugin)
    }
}

/// What a single retry of an errored plugin did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RetryOutcome {
    /// The manifest was readable again and the registered restart callback
    /// re-spawned the plugin successfully.
    Restarted(String),
    /// The manifest was readable again, but no restart callback is registered:
    /// the caller has to call [`PluginManager::spawn_plugin`] for this plugin.
    RestartRequired(String),
    /// The plugin is still in `Error`; the reason is in its state.
    StillFailed(String),
}

/// Marketplace plugin listing.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MarketplacePlugin {
    /// Plugin name.
    pub name: String,
    /// Current version.
    pub version: String,
    /// Download URL for the plugin archive.
    pub url: String,
    /// Description.
    pub description: String,
}

/// Errors from marketplace operations.
#[derive(Debug, thiserror::Error)]
pub enum MarketplaceError {
    /// URL is not HTTPS.
    #[error("marketplace URL must use HTTPS: {0}")]
    InsecureUrl(String),
    /// URL is malformed.
    #[error("invalid marketplace URL: {0}")]
    InvalidUrl(String),
    /// URL is not in the allowlist.
    #[error("marketplace URL not in allowlist: {0}")]
    NotAllowed(String),
}

/// Marketplace connection state.
#[derive(Debug)]
pub struct MarketplaceConnection {
    /// The marketplace name.
    pub name: String,
    /// Base URL for the marketplace API.
    pub base_url: String,
    /// HTTP client for API calls.
    pub client: Client,
    /// Endpoint path for listing plugins (default: `/api/plugins`).
    pub list_endpoint: String,
    /// Endpoint path template for downloading a plugin (default: `/api/plugins/{name}/download`).
    pub download_endpoint: String,
}

/// Where a plugin is installed from.
///
/// Codape is local-first, so the source kinds that earn their place are the
/// ones that work without a package registry behind them: a directory on this
/// machine, a git repository, and a plain HTTPS archive. Marketplace listings
/// stay where they were, behind [`PluginManager::install_plugin`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PluginSource {
    /// A listing fetched from a registered marketplace over HTTPS.
    Marketplace {
        /// Listing name.
        name: String,
    },
    /// A directory on this machine holding a `plugin.json`.
    LocalDir(PathBuf),
    /// A git repository, cloned shallowly.
    Git {
        /// Clone URL.
        url: String,
        /// Branch, tag, or full commit SHA to check out.
        rev: Option<String>,
    },
    /// A subdirectory of a git repository, cloned and then narrowed to `path`.
    ///
    /// The reference's `git-subdir` source. The clone, transport validation and
    /// commit pinning are the git path's; the only addition is that the plugin
    /// directory is a named subdirectory rather than the repository root, and
    /// that name may not escape the clone.
    GitSubdir {
        /// Clone URL.
        url: String,
        /// Directory inside the repository that holds `plugin.json`.
        path: String,
        /// Branch or tag to check out (the reference's `ref`).
        rev: Option<String>,
        /// Full commit SHA to check out and pin to.
        sha: Option<String>,
    },
    /// A GitHub repository in `owner/repo` shorthand.
    ///
    /// The reference's `github` source. Resolved to
    /// `https://github.com/<owner>/<repo>.git` and installed by the git path, so
    /// the transport validation, `GIT_TERMINAL_PROMPT=0` and commit pinning all
    /// apply unchanged.
    Github {
        /// Repository in `owner/repo` form.
        repo: String,
        /// Branch or tag to check out (the reference's `ref`).
        rev: Option<String>,
        /// Full commit SHA to check out and pin to.
        sha: Option<String>,
    },
    /// A `plugin.tar.gz` (or `.tgz`) fetched over HTTPS.
    Archive {
        /// Archive URL.
        url: String,
        /// Expected SHA-256 of the archive, if the caller pinned one.
        sha256: Option<String>,
    },
    /// A source kind the reference defines but Codape does not implement.
    ///
    /// Recognised so the refusal is explicit rather than a fall-through to "a
    /// marketplace listing that could not be downloaded": `install_plugin`
    /// routes a listing whose url is not a marketplace URL straight here, so a
    /// third-party listing must not be able to name a source that executes.
    Unsupported {
        /// The recognised scheme (`npm`, `command`).
        kind: String,
    },
}

/// The `owner/repo` shorthand in a spec string becomes a git clone URL.
fn github_clone_url(repo: &str) -> Result<String, String> {
    let mut parts = repo.split('/');
    let (Some(owner), Some(name), None) = (parts.next(), parts.next(), parts.next()) else {
        return Err(format!("github source '{repo}' is not in owner/repo form"));
    };
    for segment in [owner, name] {
        if segment.is_empty()
            || segment == "."
            || segment == ".."
            || !segment
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        {
            return Err(format!("github source '{repo}' is not in owner/repo form"));
        }
    }
    Ok(format!("https://github.com/{owner}/{name}.git"))
}

/// Split an optional `@rev` suffix off a spec's payload.
///
/// The *last* `@` wins so that a scp-like clone URL (`git@host:path`), which has
/// its own `@`, keeps its owner.
fn split_rev(spec: &str) -> (&str, Option<&str>) {
    match spec.rsplit_once('@') {
        Some((head, rev)) if !rev.is_empty() => (head, Some(rev)),
        _ => (spec, None),
    }
}

/// A revision that reads as a full commit SHA is a `sha`; anything else is a
/// branch or tag (`ref`).
fn classify_rev(rev: Option<&str>) -> (Option<String>, Option<String>) {
    match rev {
        Some(r) if is_full_commit_sha(r) => (None, Some(r.to_string())),
        Some(r) => (Some(r.to_string()), None),
        None => (None, None),
    }
}

/// Which revision to check out: an explicit commit wins over a branch or tag.
///
/// A `sha` that is not a full commit SHA is refused here rather than passed to
/// `git` as if it were a branch name — a caller that asked for a commit and
/// silently got a branch tip is the failure this avoids.
fn checkout_rev<'a>(rev: Option<&'a str>, sha: Option<&'a str>) -> Result<Option<&'a str>, String> {
    if let Some(sha) = sha
        && !is_full_commit_sha(sha)
    {
        return Err(format!(
            "'{sha}' is not a full 40-character commit SHA, so it cannot be a source's sha"
        ));
    }
    Ok(sha.or(rev))
}

/// Why an [`PluginSource::Unsupported`] kind is not implemented.
#[must_use]
pub fn unsupported_source_reason(kind: &str) -> String {
    match kind {
        // The reference's own message for this branch, quoted so the gap is
        // attributed rather than invented.
        "npm" => "NPM marketplace sources not yet implemented".to_string(),
        "command" => "a command source runs a command named by a marketplace entry; Codape \
                      has no sandbox for that and no consent step, so it is not implemented"
            .to_string(),
        other => format!("source kind '{other}' is not implemented"),
    }
}

impl PluginSource {
    /// Classify a source argument.
    ///
    /// An existing directory is a local source; something that looks like a git
    /// remote is cloned; an HTTPS URL ending in `.tar.gz`/`.tgz` is downloaded.
    /// Anything else is treated as a marketplace listing name, which is what
    /// `codape plugin install <name>` has always meant.
    ///
    /// The reference's structured sources that a string cannot express by shape
    /// alone get a `scheme:` prefix: `github:owner/repo[@rev]` and
    /// `git-subdir:<url>#<path>[@rev]`. The schemes Codape deliberately does not
    /// implement (`npm:`, `command:`) are recognised so they refuse out loud
    /// instead of being mistaken for a marketplace plugin by that name.
    #[must_use]
    pub fn detect(spec: &str) -> Self {
        if let Some(rest) = spec.strip_prefix("github:") {
            let (repo, rev) = split_rev(rest);
            let (rev, sha) = classify_rev(rev);
            return Self::Github {
                repo: repo.to_string(),
                rev,
                sha,
            };
        }
        if let Some(rest) = spec.strip_prefix("git-subdir:") {
            let (url, tail) = rest.split_once('#').unwrap_or((rest, ""));
            let (path, rev) = split_rev(tail);
            let (rev, sha) = classify_rev(rev);
            return Self::GitSubdir {
                url: url.to_string(),
                path: path.to_string(),
                rev,
                sha,
            };
        }
        for scheme in ["npm", "command"] {
            if spec
                .strip_prefix(scheme)
                .is_some_and(|rest| rest.starts_with(':'))
            {
                return Self::Unsupported {
                    kind: scheme.to_string(),
                };
            }
        }
        if std::path::Path::new(spec).is_dir() {
            return Self::LocalDir(PathBuf::from(spec));
        }
        if looks_like_git_url(spec) {
            return Self::Git {
                url: spec.to_string(),
                rev: None,
            };
        }
        if spec.starts_with("https://")
            && (ends_with_ignore_case(spec, ".tar.gz") || ends_with_ignore_case(spec, ".tgz"))
        {
            return Self::Archive {
                url: spec.to_string(),
                sha256: None,
            };
        }
        Self::Marketplace {
            name: spec.to_string(),
        }
    }

    /// Whether this source needs a marketplace connection.
    #[must_use]
    pub const fn is_marketplace(&self) -> bool {
        matches!(self, Self::Marketplace { .. })
    }
}

/// Whether a string looks like a git remote rather than a plugin name.
fn looks_like_git_url(spec: &str) -> bool {
    const GIT_SCHEMES: [&str; 5] = ["https://", "ssh://", "git://", "git+https://", "file://"];
    if GIT_SCHEMES.iter().any(|s| spec.starts_with(s)) {
        let lowered = spec.to_ascii_lowercase();
        // Only the well-known forges are guessed at without a `.git` suffix;
        // anything else needs the suffix to be recognised.
        return ends_with_ignore_case(spec, ".git")
            || lowered.contains("github.com/")
            || lowered.contains("gitlab.com/")
            || lowered.contains("codeberg.org/")
            || lowered.contains("bitbucket.org/");
    }
    is_scp_like_git_url(spec)
}

/// Whether `text` ends with `suffix`, ignoring ASCII case.
fn ends_with_ignore_case(text: &str, suffix: &str) -> bool {
    text.get(text.len().saturating_sub(suffix.len())..)
        .is_some_and(|tail| tail.eq_ignore_ascii_case(suffix))
}

/// Whether a string uses git's `user@host:path` shorthand.
fn is_scp_like_git_url(spec: &str) -> bool {
    let Some((user_host, path)) = spec.split_once(':') else {
        return false;
    };
    !path.is_empty()
        && !user_host.is_empty()
        && user_host.contains('@')
        && !user_host.contains('/')
        && !user_host.contains(' ')
}

/// Refuse git transports that run commands.
///
/// `git clone ext::sh -c '...'` runs an arbitrary command, so the transport is
/// checked before `git` is ever spawned. Only transports that fetch from a
/// remote (or from a local path) are allowed.
fn validate_git_url(url: &str) -> Result<(), String> {
    // `ext::` (and friends) hand the "URL" to a shell. The transport prefix is
    // whatever precedes the first `::`, so a plain `https://` URL is unaffected.
    if let Some((transport, _)) = url.split_once("::") {
        let named_transport = !transport.is_empty()
            && transport
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '+' || c == '-');
        if named_transport {
            return Err(format!(
                "refusing git URL '{url}': the {transport}:: transport can run arbitrary \
                 commands"
            ));
        }
    }
    let allowed = url.starts_with("https://")
        || url.starts_with("ssh://")
        || url.starts_with("git://")
        || url.starts_with("git+https://")
        || url.starts_with("file://")
        || is_scp_like_git_url(url);
    if !allowed {
        return Err(format!(
            "refusing git URL '{url}': expected https://, ssh://, git://, file:// or \
             user@host:path"
        ));
    }
    Ok(())
}

/// A recorded pin for an installed plugin.
///
/// Trust-on-first-use: the first install records what it got, and later
/// installs of the same plugin have to match it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginPin {
    /// SHA-256 of the installed archive, when the plugin came from one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    /// Commit the plugin was cloned at, when it came from git.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_commit: Option<String>,
}

impl PluginPin {
    /// Whether this pin records anything.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.sha256.is_none() && self.git_commit.is_none()
    }

    /// Compare a candidate pin against this one.
    ///
    /// Only the fields recorded here are checked, so a plugin pinned by commit
    /// is not silently re-checked against a hash it never had.
    pub fn check(&self, candidate: &Self) -> Result<(), String> {
        if let Some(expected) = &self.sha256 {
            match &candidate.sha256 {
                Some(actual) if actual == expected => {}
                Some(actual) => {
                    return Err(format!(
                        "plugin archive does not match its pinned SHA-256 (pinned {expected}, \
                         got {actual})"
                    ));
                }
                None => return Err("plugin no longer comes from an archive to hash".into()),
            }
        }
        if let Some(expected) = &self.git_commit {
            match &candidate.git_commit {
                Some(actual) if actual == expected => {}
                Some(actual) => {
                    return Err(format!(
                        "plugin does not match its pinned commit (pinned {expected}, got {actual})"
                    ));
                }
                None => return Err("plugin no longer comes from a git checkout".into()),
            }
        }
        Ok(())
    }
}

/// The on-disk record of pinned plugin contents.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PluginPinStore {
    /// Plugin name to pin.
    #[serde(default)]
    pub plugins: HashMap<String, PluginPin>,
}

impl PluginPinStore {
    /// Read the pin file, if it exists.
    ///
    /// A pin file that cannot be parsed is an error rather than an empty store:
    /// silently forgetting the pins would turn the next install into a fresh
    /// first use.
    pub fn load(path: &std::path::Path) -> Result<Self, String> {
        if !path.exists() {
            return Ok(Self::default());
        }
        let content = std::fs::read_to_string(path)
            .map_err(|e| format!("failed to read pin file {}: {e}", path.display()))?;
        serde_json::from_str(&content)
            .map_err(|e| format!("failed to parse pin file {}: {e}", path.display()))
    }

    /// Write the pin file.
    pub fn save(&self, path: &std::path::Path) -> Result<(), String> {
        let json = serde_json::to_string_pretty(self)
            .map_err(|e| format!("failed to serialize pin file: {e}"))?;
        std::fs::write(path, json)
            .map_err(|e| format!("failed to write pin file {}: {e}", path.display()))
    }

    /// The pin recorded for a plugin, if any.
    #[must_use]
    pub fn get(&self, name: &str) -> Option<&PluginPin> {
        self.plugins.get(name)
    }
}

/// The pin file name inside an install directory.
pub const PIN_FILE_NAME: &str = ".codape-pins.json";

/// SHA-256, hex-encoded.
///
/// The workspace has `sha2`, but this crate cannot take a dependency on it
/// without touching `Cargo.toml` and `Cargo.lock`, which are shared. The
/// function is the published algorithm verbatim and is checked against the
/// NIST vectors in the tests; it is used for integrity pinning only, never as a
/// signature. Swap it for `sha2` the moment this crate may add dependencies.
#[must_use]
// The working variables carry the names the specification gives them.
#[allow(clippy::many_single_char_names)]
pub fn sha256_hex(data: &[u8]) -> String {
    const K: [u32; 64] = [
        0x428a_2f98,
        0x7137_4491,
        0xb5c0_fbcf,
        0xe9b5_dba5,
        0x3956_c25b,
        0x59f1_11f1,
        0x923f_82a4,
        0xab1c_5ed5,
        0xd807_aa98,
        0x1283_5b01,
        0x2431_85be,
        0x550c_7dc3,
        0x72be_5d74,
        0x80de_b1fe,
        0x9bdc_06a7,
        0xc19b_f174,
        0xe49b_69c1,
        0xefbe_4786,
        0x0fc1_9dc6,
        0x240c_a1cc,
        0x2de9_2c6f,
        0x4a74_84aa,
        0x5cb0_a9dc,
        0x76f9_88da,
        0x983e_5152,
        0xa831_c66d,
        0xb003_27c8,
        0xbf59_7fc7,
        0xc6e0_0bf3,
        0xd5a7_9147,
        0x06ca_6351,
        0x1429_2967,
        0x27b7_0a85,
        0x2e1b_2138,
        0x4d2c_6dfc,
        0x5338_0d13,
        0x650a_7354,
        0x766a_0abb,
        0x81c2_c92e,
        0x9272_2c85,
        0xa2bf_e8a1,
        0xa81a_664b,
        0xc24b_8b70,
        0xc76c_51a3,
        0xd192_e819,
        0xd699_0624,
        0xf40e_3585,
        0x106a_a070,
        0x19a4_c116,
        0x1e37_6c08,
        0x2748_774c,
        0x34b0_bcb5,
        0x391c_0cb3,
        0x4ed8_aa4a,
        0x5b9c_ca4f,
        0x682e_6ff3,
        0x748f_82ee,
        0x78a5_636f,
        0x84c8_7814,
        0x8cc7_0208,
        0x90be_fffa,
        0xa450_6ceb,
        0xbef9_a3f7,
        0xc671_78f2,
    ];

    let mut state: [u32; 8] = [
        0x6a09_e667,
        0xbb67_ae85,
        0x3c6e_f372,
        0xa54f_f53a,
        0x510e_527f,
        0x9b05_688c,
        0x1f83_d9ab,
        0x5be0_cd19,
    ];

    let mut message = data.to_vec();
    let bit_len = (data.len() as u64).wrapping_mul(8);
    message.push(0x80);
    while message.len() % 64 != 56 {
        message.push(0);
    }
    message.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in message.as_chunks::<64>().0 {
        let mut w = [0u32; 64];
        for (i, word) in chunk.as_chunks::<4>().0.iter().enumerate() {
            w[i] = u32::from_be_bytes([word[0], word[1], word[2], word[3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }

        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = state;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);

            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }

        for (slot, value) in state.iter_mut().zip([a, b, c, d, e, f, g, h]) {
            *slot = slot.wrapping_add(value);
        }
    }

    let mut bytes = [0u8; 32];
    for (i, word) in state.iter().enumerate() {
        bytes[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
    }
    hex::encode(bytes)
}

/// Whether a revision is a full commit SHA rather than a branch or tag name.
fn is_full_commit_sha(rev: &str) -> bool {
    rev.len() == 40 && rev.chars().all(|c| c.is_ascii_hexdigit())
}

/// Run a git command and return its standard output.
///
/// Credential prompts are turned off: a plugin install that cannot authenticate
/// fails with a message instead of hanging on a prompt nobody sees.
async fn run_git(args: &[&str]) -> Result<String, String> {
    let output = tokio::process::Command::from(codape_core::git_hardening::git_command())
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        // Never inherit a repository selection from the caller: an install must
        // operate on the URL it was given, not on whatever repo the process
        // happens to be pointed at.
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .output()
        .await
        .map_err(|e| format!("failed to run git: {e} (is git installed?)"))?;

    if !output.status.success() {
        return Err(format!(
            "git {} failed: {}",
            args.first().copied().unwrap_or(""),
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }

    Ok(String::from_utf8_lossy(&output.stdout).to_string())
}

/// Copy a directory tree, skipping anything that is not a regular file or
/// directory.
fn copy_dir_recursive(from: &std::path::Path, to: &std::path::Path) -> Result<(), String> {
    std::fs::create_dir_all(to).map_err(|e| format!("failed to create {}: {e}", to.display()))?;
    let entries =
        std::fs::read_dir(from).map_err(|e| format!("failed to read {}: {e}", from.display()))?;
    for entry in entries.flatten() {
        let source = entry.path();
        let target = to.join(entry.file_name());
        let file_type = entry
            .file_type()
            .map_err(|e| format!("failed to stat {}: {e}", source.display()))?;
        if file_type.is_dir() {
            copy_dir_recursive(&source, &target)?;
        } else if file_type.is_file() {
            std::fs::copy(&source, &target)
                .map_err(|e| format!("failed to copy {}: {e}", source.display()))?;
        }
    }
    Ok(())
}

use crate::runtime::PluginProcess;
use crate::wasm_runtime::PluginWasmInstance;

/// Largest plugin component file the manager will read from disk (1 MiB).
///
/// Component paths in `plugin.json` are relative to the plugin directory. A
/// declaration is data from the plugin, so reading it is bounded: an enormous
/// (or endless) file must not be pulled into memory just because a manifest
/// named it.
pub const MAX_PLUGIN_COMPONENT_BYTES: u64 = 1024 * 1024;

/// Largest single binary [`PluginManager::fetch_plugin_binaries`] will fetch.
const MAX_PLUGIN_BINARY_BYTES: usize = 64 * 1024 * 1024;

/// Whether a declared component path tries to leave its plugin directory.
fn has_component_path_traversal(path: &str) -> bool {
    // Split on both separators: a manifest written on Windows still has to be
    // refused on Unix, and vice versa.
    path.split(['/', '\\']).any(|segment| segment == "..")
}

/// Whether a declared component path is absolute on any supported platform.
fn is_absolute_component_path(path: &str) -> bool {
    if path.starts_with('/') || path.starts_with('\\') {
        return true;
    }
    // A Windows drive (`C:\...`) is absolute even when parsed on Unix.
    let bytes = path.as_bytes();
    bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':'
}

/// Reject a component path that is absolute, empty, or traverses with `..`.
fn validate_relative_component_path(path: &str) -> Result<(), String> {
    if path.trim().is_empty() {
        return Err("path is empty".to_string());
    }
    if is_absolute_component_path(path) {
        return Err(format!("'{path}' must be relative to the plugin directory"));
    }
    if has_component_path_traversal(path) {
        return Err(format!("'{path}' must not contain '..'"));
    }
    Ok(())
}

/// Write one exported declaration, creating its parent directory.
///
/// A failed write is a warning, not an error: one declaration that cannot be
/// written should not stop the rest of the type surface from being exported.
/// Returns whether the file was written.
fn write_exported_declaration(destination: &Path, content: &str) -> bool {
    if let Some(parent) = destination.parent()
        && let Err(error) = std::fs::create_dir_all(parent)
    {
        tracing::warn!(
            path = %parent.display(),
            %error,
            "cannot create the types directory"
        );
        return false;
    }
    match std::fs::write(destination, content) {
        Ok(()) => true,
        Err(error) => {
            tracing::warn!(
                path = %destination.display(),
                %error,
                "types file was not exported"
            );
            false
        }
    }
}

/// The extra constraint on a `types` declaration path.
fn validate_types_path(path: &str) -> Result<(), String> {
    validate_relative_component_path(path)?;
    if !path.ends_with(".d.ts") {
        return Err(format!("'{path}' must end in .d.ts"));
    }
    Ok(())
}

/// Read a declared component file, bounded to
/// [`MAX_PLUGIN_COMPONENT_BYTES`].
///
/// The path is validated lexically first; when both paths can be resolved,
/// the canonicalized target must still be inside the canonicalized plugin
/// directory, so a symlink cannot turn a relative declaration into a read of
/// an arbitrary file.
fn read_component_text(plugin_dir: &Path, relative: &str) -> Result<String, String> {
    validate_relative_component_path(relative)?;

    let full = plugin_dir.join(relative);
    if let (Ok(root), Ok(target)) = (plugin_dir.canonicalize(), full.canonicalize())
        && !target.starts_with(&root)
    {
        return Err(format!(
            "'{relative}' resolves outside the plugin directory"
        ));
    }

    let file = std::fs::File::open(&full)
        .map_err(|e| format!("failed to open '{}': {e}", full.display()))?;
    let metadata = file
        .metadata()
        .map_err(|e| format!("failed to stat '{}': {e}", full.display()))?;
    if !metadata.is_file() {
        return Err(format!("'{}' is not a file", full.display()));
    }
    if metadata.len() > MAX_PLUGIN_COMPONENT_BYTES {
        return Err(format!(
            "'{}' is {} bytes, larger than the {} byte component limit",
            full.display(),
            metadata.len(),
            MAX_PLUGIN_COMPONENT_BYTES
        ));
    }

    let mut bytes = Vec::new();
    file.take(MAX_PLUGIN_COMPONENT_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("failed to read '{}': {e}", full.display()))?;
    if bytes.len() as u64 > MAX_PLUGIN_COMPONENT_BYTES {
        return Err(format!(
            "'{}' grew past the {} byte component limit",
            full.display(),
            MAX_PLUGIN_COMPONENT_BYTES
        ));
    }
    String::from_utf8(bytes).map_err(|e| format!("'{}' is not valid UTF-8: {e}", full.display()))
}

/// A JSON value when the text parses, otherwise the text itself.
fn parse_json_or_text(text: String) -> Value {
    serde_json::from_str(&text).unwrap_or(Value::String(text))
}

/// Derive a component name from a path's file name.
///
/// `themes/dark.json` becomes `dark`; `types/index.d.ts` becomes `index`.
/// Used only for the reference path-string shapes, which carry no name.
fn component_name_from_path(path: &str) -> Option<String> {
    let file = path.rsplit(['/', '\\']).next()?.trim();
    if file.is_empty() {
        return None;
    }
    let name = file
        .strip_suffix(".d.ts")
        .or_else(|| file.strip_suffix(".lsp.json"))
        .or_else(|| file.strip_suffix(".json"))
        .or_else(|| file.strip_suffix(".mjs"))
        .or_else(|| file.strip_suffix(".cjs"))
        .or_else(|| file.strip_suffix(".js"))
        .or_else(|| file.strip_suffix(".ts"))
        .unwrap_or(file);
    if name.is_empty() {
        None
    } else {
        Some(name.to_string())
    }
}

/// Whether a string in a component declaration is meant as a path.
///
/// Inline scripts and inline styles are strings too, so only strings that
/// look like file references are resolved. A newline is never a path.
#[allow(clippy::case_sensitive_file_extension_comparisons)]
fn looks_like_component_path(field: &str, value: &str) -> bool {
    let value = value.trim();
    if value.is_empty() || value.contains('\n') || value.contains('\r') {
        return false;
    }
    if value.starts_with("./")
        || value.starts_with("../")
        || value.contains('/')
        || value.contains('\\')
    {
        return true;
    }
    let lower = value.to_ascii_lowercase();
    match field {
        "types" => lower.ends_with(".d.ts"),
        "workflows" => {
            lower.ends_with(".js")
                || lower.ends_with(".mjs")
                || lower.ends_with(".cjs")
                || lower.ends_with(".ts")
        }
        "lspServers" => lower.ends_with(".lsp.json") || lower.ends_with(".json"),
        _ => lower.ends_with(".json"),
    }
}

/// Resolve one value of a `themes`/`outputStyles` declaration.
///
/// A path is read and returned as JSON when it parses, otherwise as the file
/// text. A non-path value is passed through as written.
fn resolve_visual_value(
    plugin: &str,
    plugin_dir: &Path,
    field: &str,
    value: &Value,
) -> Option<Value> {
    let Value::String(text) = value else {
        return Some(value.clone());
    };
    if !looks_like_component_path(field, text) {
        return Some(value.clone());
    }
    match read_component_text(plugin_dir, text) {
        Ok(content) => Some(parse_json_or_text(content)),
        Err(e) => {
            tracing::warn!(
                plugin = %plugin,
                component = field,
                path = %text,
                "cannot read plugin component; skipping: {e}"
            );
            None
        }
    }
}

/// Normalize a `themes` or `outputStyles` declaration into `(name, value)`.
fn normalize_visual_component(
    plugin: &str,
    plugin_dir: &Path,
    field: &str,
    value: &Value,
) -> Vec<(String, Value)> {
    match value {
        Value::Object(entries) => entries
            .iter()
            .filter_map(|(name, entry)| {
                if name.trim().is_empty() {
                    tracing::warn!(
                        plugin = %plugin,
                        component = field,
                        "plugin component has an empty name; skipping"
                    );
                    return None;
                }
                resolve_visual_value(plugin, plugin_dir, field, entry)
                    .map(|resolved| (name.clone(), resolved))
            })
            .collect(),
        Value::Array(entries) => {
            let mut collected = Vec::new();
            for (index, entry) in entries.iter().enumerate() {
                match entry {
                    Value::Object(object) => {
                        let Some(name) = object.get("name").and_then(Value::as_str) else {
                            tracing::warn!(
                                plugin = %plugin,
                                component = field,
                                index,
                                "plugin component entry has no string `name`; skipping"
                            );
                            continue;
                        };
                        if name.trim().is_empty() {
                            tracing::warn!(
                                plugin = %plugin,
                                component = field,
                                index,
                                "plugin component entry has an empty `name`; skipping"
                            );
                            continue;
                        }
                        collected.push((name.to_string(), entry.clone()));
                    }
                    Value::String(text) if looks_like_component_path(field, text) => {
                        let Some(name) = component_name_from_path(text) else {
                            tracing::warn!(
                                plugin = %plugin,
                                component = field,
                                index,
                                "cannot derive a component name from '{text}'; skipping"
                            );
                            continue;
                        };
                        if let Some(resolved) =
                            resolve_visual_value(plugin, plugin_dir, field, entry)
                        {
                            collected.push((name, resolved));
                        }
                    }
                    _ => tracing::warn!(
                        plugin = %plugin,
                        component = field,
                        index,
                        "plugin component entry is neither an object with `name` nor a path; \
                         skipping"
                    ),
                }
            }
            collected
        }
        Value::String(text) => {
            let Some(name) = component_name_from_path(text) else {
                tracing::warn!(
                    plugin = %plugin,
                    component = field,
                    "cannot derive a component name from '{text}'; skipping"
                );
                return Vec::new();
            };
            if !looks_like_component_path(field, text) {
                tracing::warn!(
                    plugin = %plugin,
                    component = field,
                    "single-string plugin component is not a path; skipping"
                );
                return Vec::new();
            }
            resolve_visual_value(plugin, plugin_dir, field, value)
                .map(|resolved| vec![(name, resolved)])
                .unwrap_or_default()
        }
        _ => {
            tracing::warn!(
                plugin = %plugin,
                component = field,
                "plugin component is neither an object nor an array; skipping"
            );
            Vec::new()
        }
    }
}

/// Resolve one value of a `workflows` or `monitors` declaration.
///
/// Workflows resolve to `{path, script}` so the caller gets both the
/// declaration and the text. Monitors resolve to parsed JSON when the file is
/// JSON, otherwise to the text. Inline values pass through as written.
fn resolve_script_value(
    plugin: &str,
    plugin_dir: &Path,
    field: &str,
    value: &Value,
) -> Option<Value> {
    let Value::String(text) = value else {
        return Some(value.clone());
    };
    if !looks_like_component_path(field, text) {
        return Some(value.clone());
    }
    match read_component_text(plugin_dir, text) {
        Ok(content) => {
            if field == "workflows" {
                Some(serde_json::json!({"path": text, "script": content}))
            } else {
                Some(parse_json_or_text(content))
            }
        }
        Err(e) => {
            tracing::warn!(
                plugin = %plugin,
                component = field,
                path = %text,
                "cannot read plugin component; skipping: {e}"
            );
            None
        }
    }
}

/// Normalize a `workflows` or `monitors` declaration into `(name, value)`.
fn normalize_script_component(
    plugin: &str,
    plugin_dir: &Path,
    field: &str,
    value: &Value,
) -> Vec<(String, Value)> {
    match value {
        Value::Object(entries) => entries
            .iter()
            .filter_map(|(name, entry)| {
                if name.trim().is_empty() {
                    tracing::warn!(
                        plugin = %plugin,
                        component = field,
                        "plugin component has an empty name; skipping"
                    );
                    return None;
                }
                resolve_script_value(plugin, plugin_dir, field, entry)
                    .map(|resolved| (name.clone(), resolved))
            })
            .collect(),
        Value::Array(entries) => {
            let mut collected = Vec::new();
            for (index, entry) in entries.iter().enumerate() {
                match entry {
                    Value::Object(object) => {
                        let Some(name) = object.get("name").and_then(Value::as_str) else {
                            tracing::warn!(
                                plugin = %plugin,
                                component = field,
                                index,
                                "plugin component entry has no string `name`; skipping"
                            );
                            continue;
                        };
                        if name.trim().is_empty() {
                            tracing::warn!(
                                plugin = %plugin,
                                component = field,
                                index,
                                "plugin component entry has an empty `name`; skipping"
                            );
                            continue;
                        }
                        collected.push((name.to_string(), entry.clone()));
                    }
                    Value::String(text) => {
                        let Some(name) = component_name_from_path(text) else {
                            tracing::warn!(
                                plugin = %plugin,
                                component = field,
                                index,
                                "cannot derive a component name from '{text}'; skipping"
                            );
                            continue;
                        };
                        if let Some(resolved) =
                            resolve_script_value(plugin, plugin_dir, field, entry)
                        {
                            collected.push((name, resolved));
                        }
                    }
                    _ => tracing::warn!(
                        plugin = %plugin,
                        component = field,
                        index,
                        "plugin component entry is neither an object with `name` nor a path; \
                         skipping"
                    ),
                }
            }
            collected
        }
        Value::String(text) => {
            let Some(name) = component_name_from_path(text) else {
                tracing::warn!(
                    plugin = %plugin,
                    component = field,
                    "cannot derive a component name from '{text}'; skipping"
                );
                return Vec::new();
            };
            if !looks_like_component_path(field, text) {
                // An inline script has no name of its own; the plugin name is
                // the only stable identifier.
                return vec![(plugin.to_string(), value.clone())];
            }
            resolve_script_value(plugin, plugin_dir, field, value)
                .map(|resolved| vec![(name, resolved)])
                .unwrap_or_default()
        }
        _ => {
            tracing::warn!(
                plugin = %plugin,
                component = field,
                "plugin component is neither an object nor an array; skipping"
            );
            Vec::new()
        }
    }
}

/// Normalize an `lspServers` declaration into `(name, config)`.
fn normalize_lsp_component(plugin: &str, plugin_dir: &Path, value: &Value) -> Vec<(String, Value)> {
    let resolve_config = |name: &str, entry: &Value| -> Option<Value> {
        match entry {
            Value::Object(_) => Some(entry.clone()),
            Value::String(text) if looks_like_component_path("lspServers", text) => {
                match read_component_text(plugin_dir, text) {
                    Ok(content) => match serde_json::from_str::<Value>(&content) {
                        Ok(parsed) if parsed.is_object() => Some(parsed),
                        Ok(_) => {
                            tracing::warn!(
                                plugin = %plugin,
                                server = %name,
                                path = %text,
                                "LSP server file is not a JSON object; skipping"
                            );
                            None
                        }
                        Err(e) => {
                            tracing::warn!(
                                plugin = %plugin,
                                server = %name,
                                path = %text,
                                "LSP server file is not valid JSON; skipping: {e}"
                            );
                            None
                        }
                    },
                    Err(e) => {
                        tracing::warn!(
                            plugin = %plugin,
                            server = %name,
                            path = %text,
                            "cannot read LSP server file; skipping: {e}"
                        );
                        None
                    }
                }
            }
            _ => {
                tracing::warn!(
                    plugin = %plugin,
                    server = %name,
                    "plugin LSP server configuration is neither an object nor a path; skipping"
                );
                None
            }
        }
    };

    match value {
        Value::Object(entries) => entries
            .iter()
            .filter_map(|(name, entry)| {
                if name.trim().is_empty() {
                    tracing::warn!(
                        plugin = %plugin,
                        "plugin LSP server has an empty name; skipping"
                    );
                    return None;
                }
                resolve_config(name, entry).map(|config| (name.clone(), config))
            })
            .collect(),
        Value::Array(entries) => {
            let mut collected = Vec::new();
            for (index, entry) in entries.iter().enumerate() {
                let Some(object) = entry.as_object() else {
                    tracing::warn!(
                        plugin = %plugin,
                        index,
                        "plugin LSP server entry is not an object; skipping"
                    );
                    continue;
                };
                let Some(name) = object.get("name").and_then(Value::as_str) else {
                    tracing::warn!(
                        plugin = %plugin,
                        index,
                        "plugin LSP server entry has no string `name`; skipping"
                    );
                    continue;
                };
                if name.trim().is_empty() {
                    tracing::warn!(
                        plugin = %plugin,
                        index,
                        "plugin LSP server entry has an empty `name`; skipping"
                    );
                    continue;
                }
                collected.push((name.to_string(), entry.clone()));
            }
            collected
        }
        Value::String(text) if looks_like_component_path("lspServers", text) => {
            match read_component_text(plugin_dir, text) {
                Ok(content) => match serde_json::from_str::<Value>(&content) {
                    Ok(parsed) => {
                        // A file may hold one server config or a map of
                        // server name to config; a map merges by name.
                        if let Value::Object(entries) = &parsed
                            && entries.len() > 1
                            && entries.values().all(Value::is_object)
                        {
                            return entries
                                .iter()
                                .map(|(name, config)| (name.clone(), config.clone()))
                                .collect();
                        }
                        vec![(plugin.to_string(), parsed)]
                    }
                    Err(e) => {
                        tracing::warn!(
                            plugin = %plugin,
                            path = %text,
                            "LSP server file is not valid JSON; skipping: {e}"
                        );
                        Vec::new()
                    }
                },
                Err(e) => {
                    tracing::warn!(
                        plugin = %plugin,
                        path = %text,
                        "cannot read LSP server file; skipping: {e}"
                    );
                    Vec::new()
                }
            }
        }
        _ => {
            tracing::warn!(
                plugin = %plugin,
                "plugin lspServers is neither an object, an array, nor a path; skipping"
            );
            Vec::new()
        }
    }
}

/// Normalize a `channels` declaration into `(name, entry)`.
///
/// Entries must carry a string `server`; the entry itself is kept as written.
fn normalize_channel_component(plugin: &str, value: &Value) -> Vec<(String, Value)> {
    match value {
        Value::Object(entries) => entries
            .iter()
            .filter_map(|(name, entry)| {
                if name.trim().is_empty() {
                    tracing::warn!(
                        plugin = %plugin,
                        "plugin channel has an empty name; skipping"
                    );
                    return None;
                }
                let Some(server) = entry.get("server").and_then(Value::as_str) else {
                    tracing::warn!(
                        plugin = %plugin,
                        channel = %name,
                        "plugin channel entry has no string `server`; skipping"
                    );
                    return None;
                };
                if server.trim().is_empty() {
                    tracing::warn!(
                        plugin = %plugin,
                        channel = %name,
                        "plugin channel entry has an empty `server`; skipping"
                    );
                    return None;
                }
                Some((name.clone(), entry.clone()))
            })
            .collect(),
        Value::Array(entries) => {
            let mut collected = Vec::new();
            for (index, entry) in entries.iter().enumerate() {
                let Some(object) = entry.as_object() else {
                    tracing::warn!(
                        plugin = %plugin,
                        index,
                        "plugin channel entry is not an object; skipping"
                    );
                    continue;
                };
                let Some(server) = object.get("server").and_then(Value::as_str) else {
                    tracing::warn!(
                        plugin = %plugin,
                        index,
                        "plugin channel entry has no string `server`; skipping"
                    );
                    continue;
                };
                if server.trim().is_empty() {
                    tracing::warn!(
                        plugin = %plugin,
                        index,
                        "plugin channel entry has an empty `server`; skipping"
                    );
                    continue;
                }
                collected.push((server.to_string(), entry.clone()));
            }
            collected
        }
        _ => {
            tracing::warn!(
                plugin = %plugin,
                "plugin channels is neither an object nor an array; skipping"
            );
            Vec::new()
        }
    }
}

/// Whether a string is a 64-character hexadecimal SHA-256 digest.
fn is_sha256_hex(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// Whether a binary name is a plain file name inside `<plugin>/bin`.
fn is_safe_binary_name(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && !name.contains('/')
        && !name.contains('\\')
        && !name.contains('\0')
}

/// Normalize a `binaries` declaration into `(name, entry)`.
///
/// Every entry needs a string `url` and a 64-hex `sha256`; an invalid entry is
/// reported and skipped rather than fetched unverified.
fn normalize_binary_component(plugin: &str, value: &Value) -> Vec<(String, Value)> {
    let Value::Object(entries) = value else {
        tracing::warn!(
            plugin = %plugin,
            "plugin binaries is not an object; skipping"
        );
        return Vec::new();
    };

    let mut collected = Vec::new();
    for (name, entry) in entries {
        if name.trim().is_empty() {
            tracing::warn!(
                plugin = %plugin,
                "plugin binary has an empty name; skipping"
            );
            continue;
        }
        if !is_safe_binary_name(name) {
            tracing::warn!(
                plugin = %plugin,
                binary = %name,
                "plugin binary name is not a plain file name; skipping"
            );
            continue;
        }
        let Some(object) = entry.as_object() else {
            tracing::warn!(
                plugin = %plugin,
                binary = %name,
                "plugin binary entry is not an object; skipping"
            );
            continue;
        };
        let Some(url) = object.get("url").and_then(Value::as_str) else {
            tracing::warn!(
                plugin = %plugin,
                binary = %name,
                "plugin binary entry has no string `url`; skipping"
            );
            continue;
        };
        if url.trim().is_empty() {
            tracing::warn!(
                plugin = %plugin,
                binary = %name,
                "plugin binary entry has an empty `url`; skipping"
            );
            continue;
        }
        let Some(sha256) = object.get("sha256").and_then(Value::as_str) else {
            tracing::warn!(
                plugin = %plugin,
                binary = %name,
                "plugin binary entry has no string `sha256`; skipping"
            );
            continue;
        };
        if !is_sha256_hex(sha256) {
            tracing::warn!(
                plugin = %plugin,
                binary = %name,
                "plugin binary entry has a malformed SHA-256; skipping"
            );
            continue;
        }
        collected.push((name.clone(), entry.clone()));
    }
    collected
}

/// Validate a `types` declaration.
///
/// The accepted shapes are a path string, an array of path strings, or an
/// object whose values are path strings. Every path must be relative, must not
/// contain `..`, and must end in `.d.ts`.
fn validate_types_declaration(value: &Value) -> Result<(), String> {
    match value {
        Value::String(path) => validate_types_path(path),
        Value::Array(paths) => {
            for path in paths {
                let path = path
                    .as_str()
                    .ok_or_else(|| "every `types` entry must be a path string".to_string())?;
                validate_types_path(path)?;
            }
            Ok(())
        }
        Value::Object(entries) => {
            for (name, path) in entries {
                let path = path
                    .as_str()
                    .ok_or_else(|| format!("`types` entry '{name}' must be a path string"))?;
                validate_types_path(path)?;
            }
            Ok(())
        }
        _ => Err(
            "`types` must be a path string, an array of paths, or an object of paths".to_string(),
        ),
    }
}

/// The `(name, path)` pairs of a validated `types` declaration.
///
/// The object shape carries its own names; the string and array shapes do not,
/// so a name is derived from the file name (falling back to the plugin name
/// when even that fails). Used by [`PluginManager::plugin_type_registry`] so
/// every declaration has a stable handle to list or print by.
fn declared_type_paths(plugin: &str, value: &Value) -> Vec<(String, String)> {
    match value {
        Value::String(path) => vec![(
            component_name_from_path(path).unwrap_or_else(|| plugin.to_string()),
            path.clone(),
        )],
        Value::Array(paths) => paths
            .iter()
            .filter_map(|path| path.as_str())
            .map(|path| {
                (
                    component_name_from_path(path).unwrap_or_else(|| plugin.to_string()),
                    path.to_string(),
                )
            })
            .collect(),
        Value::Object(entries) => entries
            .iter()
            .filter_map(|(name, path)| path.as_str().map(|path| (name.clone(), path.to_string())))
            .collect(),
        _ => Vec::new(),
    }
}

/// Insert a component into a merged map, refusing a duplicate name.
///
/// Components merge in plugin-name order, so "first wins" is deterministic: a
/// later plugin cannot silently replace an earlier plugin's definition.
fn insert_unique_component(
    merged: &mut serde_json::Map<String, Value>,
    plugin: &str,
    field: &str,
    name: String,
    component: Value,
) {
    if name.trim().is_empty() {
        tracing::warn!(
            plugin = %plugin,
            component = field,
            "plugin component has an empty name; skipping"
        );
        return;
    }
    if merged.contains_key(&name) {
        tracing::warn!(
            plugin = %plugin,
            component = field,
            name = %name,
            "duplicate plugin component name; refusing the later definition"
        );
        return;
    }
    merged.insert(name, component);
}

/// Whether a host is loopback, for the plain-HTTP exception below.
fn is_loopback_host(host: Option<&str>) -> bool {
    matches!(host, Some("localhost" | "127.0.0.1" | "[::1]" | "::1"))
}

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

/// One `.d.ts` declaration made available to the session.
///
/// `source` is the file text. Codape has no TypeScript runtime, so "loaded"
/// here means exactly this: the declaration is read into memory and exposed
/// through [`PluginTypeRegistry`] so `/plugin components` can list it and
/// [`PluginManager::export_plugin_types`] can write it to a stable directory.
/// There is no LSP or tool that consumes the declaration at runtime — Codape
/// does not run a TypeScript language server against it — and it is never
/// executed, type-checked, or compiled.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginTypeFile {
    /// The plugin that exported the declaration.
    pub plugin: String,
    /// The declaration name (an object key, or derived from the file name).
    pub name: String,
    /// The path, relative to the plugin directory.
    pub path: String,
    /// The file text, read from disk.
    pub source: String,
}

/// The `.d.ts` declarations of the active plugins, read into memory.
///
/// This is the runtime consumer for the manifest `types` field: the plugin
/// crate validated the declaration, [`PluginManager::export_plugin_types`]
/// writes it to a stable directory, and this registry reads the files back so
/// `/plugin components` can list them. There is no TypeScript execution here —
/// see [`PluginTypeFile`] for what "loaded" means.
#[derive(Debug, Clone, Default)]
pub struct PluginTypeRegistry {
    files: Vec<PluginTypeFile>,
    errors: Vec<(String, String)>,
}

impl PluginTypeRegistry {
    /// The declarations that were read, in plugin-name order.
    #[must_use]
    pub fn list(&self) -> &[PluginTypeFile] {
        &self.files
    }

    /// The declaration with the given name, if any.
    #[must_use]
    pub fn get(&self, name: &str) -> Option<&PluginTypeFile> {
        self.files.iter().find(|file| file.name == name)
    }

    /// The source text of a declaration, for printing.
    #[must_use]
    pub fn render(&self, name: &str) -> Option<&str> {
        self.get(name).map(|file| file.source.as_str())
    }

    /// Whether any declaration was read.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.files.is_empty()
    }

    /// Declarations that could not be read, as `(plugin, error)`.
    ///
    /// A missing file is reported here rather than silently skipped: a plugin
    /// whose types do not load is exactly the case a caller needs to know
    /// about.
    #[must_use]
    pub fn errors(&self) -> &[(String, String)] {
        &self.errors
    }
}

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
