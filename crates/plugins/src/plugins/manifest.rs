//! The plugin manifest and the types it is made of — lifecycle state,
//!
//! Split out of the plugins monolith.

use super::options::is_valid_option_key;
use super::options::non_empty;
use super::options::validate_option_value;
use super::options::value_to_env_string;
use super::*;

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
