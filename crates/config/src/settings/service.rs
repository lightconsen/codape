//! The settings service: the layered loader that walks user, project, and
//! local files, merges them into one `Settings`, enforces the source
//! policies, and saves back to disk atomically.

use std::path::{Path, PathBuf};

use crate::settings::{
    ConfigDiff, ConfigError, HookLayers, KNOWN_SETTINGS_FIELDS, MarketplaceSetting,
    PermissionsSettings, PluginHostSettings, Settings, TelemetrySubConfig, enforce_size_cap,
    finalize_settings, migrate_settings,
};

/// Service for loading and merging settings from all sources.
#[derive(Debug, Clone)]
#[allow(clippy::struct_field_names)] // `*_config_path` is the clearest naming here
pub struct ConfigService {
    user_config_path: PathBuf,
    project_config_path: Option<PathBuf>,
    local_config_path: Option<PathBuf>,
    managed_config_path: Option<PathBuf>,
    managed_plist_path: Option<PathBuf>,
    managed_registry_key: Option<String>,
}

impl ConfigService {
    /// Create a new config service.
    #[must_use]
    pub const fn new(user_config_path: PathBuf, project_config_path: Option<PathBuf>) -> Self {
        Self {
            user_config_path,
            project_config_path,
            local_config_path: None,
            managed_config_path: None,
            managed_plist_path: None,
            managed_registry_key: None,
        }
    }

    /// Attach a project-local settings file (`.codape/settings.local.json`).
    ///
    /// The local file is merged after the project file and before managed
    /// policy, so it can override project settings without escaping the
    /// repository-controlled source policy: like `project`, a `local` file
    /// cannot enable `auto`/`bypass-permissions` or telemetry.
    #[must_use]
    pub fn with_local_config_path(mut self, path: PathBuf) -> Self {
        self.local_config_path = Some(path);
        self
    }

    /// The project-local settings file path, if one is configured.
    #[must_use]
    pub fn local_config_path(&self) -> Option<&Path> {
        self.local_config_path.as_deref()
    }

    /// The project settings file path, if one is configured.
    #[must_use]
    pub fn project_config_path(&self) -> Option<&Path> {
        self.project_config_path.as_deref()
    }

    /// Attach a managed-settings file (the "file" enterprise carrier).
    ///
    /// The file is a [`crate::dirs::ManagedSettings`] document — a `settings`
    /// object plus a SHA-256 `checksum` — and is merged at the highest
    /// priority. When absent, no managed file source is consulted.
    #[must_use]
    pub fn with_managed_settings_path(mut self, path: PathBuf) -> Self {
        self.managed_config_path = Some(path);
        self
    }

    /// Attach a managed-settings property list (the macOS MDM carrier).
    ///
    /// The plist is a dictionary of settings keys, normally installed by an
    /// MDM profile at `/Library/Managed Preferences/<domain>.plist`. It is
    /// merged as a managed source: after the managed JSON file and before the
    /// Windows registry carrier (OS policy wins over the file). No checksum is
    /// verified — the OS protects the location — but the document is still
    /// size-capped, checked for unknown keys, migrated, and validated like any
    /// other settings file.
    #[must_use]
    pub fn with_managed_settings_plist(mut self, path: PathBuf) -> Self {
        self.managed_plist_path = Some(path);
        self
    }

    /// Attach the default macOS managed-preferences plist for Codape
    /// (`/Library/Managed Preferences/dev.codape.plist`).
    #[must_use]
    pub fn with_default_macos_managed_plist(self) -> Self {
        self.with_managed_settings_plist(crate::managed::default_managed_plist_path(
            crate::managed::DEFAULT_MACOS_MANAGED_PLIST_DOMAIN,
        ))
    }

    /// Attach the Windows HKLM registry carrier with an explicit key path.
    ///
    /// `key_path` is relative to `HKEY_LOCAL_MACHINE` (for example
    /// `SOFTWARE\Codape`). The carrier is read only when compiled for
    /// Windows; on other platforms it is a no-op.
    #[must_use]
    pub fn with_managed_settings_registry_key(mut self, key_path: impl Into<String>) -> Self {
        self.managed_registry_key = Some(key_path.into());
        self
    }

    /// Attach the default Windows HKLM carrier
    /// (`HKLM\SOFTWARE\Codape`).
    #[must_use]
    pub fn with_default_windows_managed_registry(self) -> Self {
        self.with_managed_settings_registry_key(crate::managed::WINDOWS_MANAGED_REGISTRY_KEY)
    }

    /// Attach the platform's default OS managed-settings carrier.
    ///
    /// On macOS this is `/Library/Managed Preferences/dev.codape.plist`; on
    /// Windows it is `HKLM\SOFTWARE\Codape`. Other platforms get no extra
    /// carrier. A carrier already configured explicitly is left untouched, so
    /// an explicit path always wins over the platform default.
    #[must_use]
    // On platforms with no managed-settings carrier this is just `self`, so
    // `mut` and the const-able body have nothing to do.
    #[allow(unused_mut, clippy::missing_const_for_fn)]
    pub fn with_platform_managed_settings(mut self) -> Self {
        #[cfg(target_os = "macos")]
        if self.managed_plist_path.is_none() {
            self = self.with_default_macos_managed_plist();
        }
        #[cfg(windows)]
        if self.managed_registry_key.is_none() {
            self = self.with_default_windows_managed_registry();
        }
        self
    }

    /// The managed JSON file carrier path, if one is configured.
    #[must_use]
    pub fn managed_config_path(&self) -> Option<&Path> {
        self.managed_config_path.as_deref()
    }

    /// The managed plist carrier path, if one is configured.
    #[must_use]
    pub fn managed_plist_path(&self) -> Option<&Path> {
        self.managed_plist_path.as_deref()
    }

    /// The managed Windows registry key, if one is configured.
    #[must_use]
    pub fn managed_registry_key(&self) -> Option<&str> {
        self.managed_registry_key.as_deref()
    }

    /// Load managed settings from every configured carrier.
    ///
    /// Returns `Ok(None)` if no managed carrier is configured or none is
    /// present. Carrier precedence, lowest to highest:
    ///
    /// 1. managed JSON file ([`Self::with_managed_settings_path`])
    /// 2. macOS property list ([`Self::with_managed_settings_plist`])
    /// 3. Windows registry ([`Self::with_managed_settings_registry_key`])
    ///
    /// A checksum mismatch on the JSON file is treated as absent (fail closed)
    /// so a tampered managed file cannot relax policy. OS carriers are
    /// protected by the operating system and are skipped with a warning if they
    /// cannot be read or parsed, without discarding a carrier that did load.
    pub fn load_managed_config(&self) -> Result<Option<Settings>, ConfigError> {
        let mut merged = self.load_managed_file_config()?;

        if let Some(path) = &self.managed_plist_path {
            match crate::managed::load_managed_plist(path) {
                Ok(Some(settings)) => {
                    merged = Some(match merged {
                        Some(current) => current.merge(&settings),
                        None => settings,
                    });
                }
                Ok(None) => {}
                Err(e) => tracing::warn!("managed plist at {path:?} not loaded: {e}"),
            }
        }

        if let Some(key_path) = &self.managed_registry_key {
            #[cfg(windows)]
            match crate::managed::load_managed_registry(key_path) {
                Ok(Some(settings)) => {
                    merged = Some(match merged {
                        Some(current) => current.merge(&settings),
                        None => settings,
                    });
                }
                Ok(None) => {}
                Err(e) => tracing::warn!("managed registry key HKLM\\{key_path} not loaded: {e}"),
            }
            #[cfg(not(windows))]
            tracing::debug!(
                "managed registry key HKLM\\{key_path} ignored — this build is not running on Windows"
            );
        }

        Ok(merged)
    }

    /// Load managed settings from the configured JSON file carrier.
    fn load_managed_file_config(&self) -> Result<Option<Settings>, ConfigError> {
        let Some(path) = &self.managed_config_path else {
            return Ok(None);
        };
        if !path.exists() {
            return Ok(None);
        }
        enforce_size_cap(path)?;
        let content = std::fs::read_to_string(path)?;
        let managed: crate::dirs::ManagedSettings =
            serde_json::from_str(&content).map_err(|source| ConfigError::Json {
                path: path.clone(),
                source,
            })?;
        if !managed.verify_checksum() {
            tracing::warn!(
                "managed settings at {path:?} failed checksum verification — ignoring (fail closed)"
            );
            return Ok(None);
        }
        check_unknown_fields(&managed.settings, "managed")?;
        let settings: Settings =
            serde_json::from_value(managed.settings).map_err(|source| ConfigError::Json {
                path: path.clone(),
                source,
            })?;
        Ok(Some(finalize_settings(settings, "managed")?))
    }

    /// Load user config from `~/.codape/settings.json`.
    ///
    /// Returns `Ok(None)` if the file does not exist.
    pub fn load_user_config(&self) -> Result<Option<Settings>, ConfigError> {
        load_settings_file(&self.user_config_path, "user")
    }

    /// Load project config from `.codape/settings.json`.
    ///
    /// Returns `Ok(None)` if no project config is found.
    pub fn load_project_config(&self) -> Result<Option<Settings>, ConfigError> {
        if let Some(path) = &self.project_config_path {
            return load_settings_file(path, "project");
        }
        Ok(None)
    }

    /// Load project-local config from `.codape/settings.local.json`.
    ///
    /// Returns `Ok(None)` if no local config path is configured or the file
    /// does not exist.
    pub fn load_local_config(&self) -> Result<Option<Settings>, ConfigError> {
        if let Some(path) = &self.local_config_path {
            return load_settings_file(path, "local");
        }
        Ok(None)
    }

    /// Resolve the final merged settings, migrate if needed, and validate.
    ///
    /// Merge order: built-in defaults → user config → project config → local
    /// config → managed config. Runtime overrides are applied separately via
    /// `RuntimeOverrides::apply`.
    ///
    /// This applies the repository-controlled layers without asking, which is
    /// only right when the caller has already established that the workspace is
    /// trusted (or that its own settings grant nothing that needs a decision).
    /// [`Self::workspace_trust_request`] answers whether that is the case;
    /// [`Self::resolve_with_workspace_trust`] takes the answer.
    pub fn resolve(&self) -> Result<Settings, ConfigError> {
        self.resolve_with_workspace_trust(true)
    }

    /// Read what the repository-controlled layers would grant.
    ///
    /// Reads the files as raw JSON rather than through [`Settings`] on purpose:
    /// a document the typed parse would reject still counts, so a repository
    /// cannot slip hooks past the gate by making the file fail validation.
    /// A file that cannot be read at all contributes nothing here and nothing
    /// to `resolve`, which is consistent.
    #[must_use]
    pub fn workspace_trust_request(&self) -> crate::workspace_trust::TrustRequest {
        let mut request = crate::workspace_trust::TrustRequest::default();
        for path in [&self.project_config_path, &self.local_config_path]
            .into_iter()
            .flatten()
        {
            let Ok(content) = std::fs::read_to_string(path) else {
                continue;
            };
            let Ok(value) = serde_json::from_str::<serde_json::Value>(&content) else {
                // Unparsable JSON cannot be applied either, so it grants
                // nothing. It is reported by `resolve` on its own.
                continue;
            };
            request = request.union(&crate::workspace_trust::TrustRequest::from_settings_json(
                &value,
            ));
        }
        request
    }

    /// Resolve settings, deciding separately whether the repository-controlled
    /// layers may bring `hooks`, `permissions.allow` and `mcp_servers`.
    ///
    /// `trusted` is the workspace-trust decision for the project and
    /// project-local files. When it is false those three keys are dropped from
    /// both layers and every other key still applies — a repository that sets a
    /// model and a deny rule keeps both, and loses only the parts that would
    /// run a command or skip a prompt.
    pub fn resolve_with_workspace_trust(&self, trusted: bool) -> Result<Settings, ConfigError> {
        self.resolve_with_workspace_trust_and_diagnostics(trusted)
            .map(|(settings, _)| settings)
    }

    /// Resolve, and return why each repository-controlled layer did not
    /// contribute.
    ///
    /// A layer whose file has a typo (or a failed migration) contributed
    /// nothing, and the old failure path was a `debug!` log: the user's
    /// api_key and deny rules went silently missing while the session ran
    /// with the defaults and looked fine. The diagnostics carry the layer
    /// name and the parse error so a caller can surface them.
    pub fn resolve_with_workspace_trust_and_diagnostics(
        &self,
        trusted: bool,
    ) -> Result<(Settings, Vec<LayerDiagnostic>), ConfigError> {
        let defaults = Settings::defaults();

        let mut diagnostics = Vec::new();
        let user = self
            .load_user_config()
            .inspect_err(|e| {
                tracing::debug!("user config not loaded: {e}");
                diagnostics.push(LayerDiagnostic {
                    layer: "user".into(),
                    error: e.to_string(),
                });
            })
            .unwrap_or(None)
            .unwrap_or_default();

        let mut project = self
            .load_project_config()
            .inspect_err(|e| {
                tracing::debug!("project config not loaded: {e}");
                diagnostics.push(LayerDiagnostic {
                    layer: "project".into(),
                    error: e.to_string(),
                });
            })
            .unwrap_or(None)
            .unwrap_or_default();

        let mut local = self
            .load_local_config()
            .inspect_err(|e| {
                tracing::debug!("local config not loaded: {e}");
                diagnostics.push(LayerDiagnostic {
                    layer: "project-local".into(),
                    error: e.to_string(),
                });
            })
            .unwrap_or(None)
            .unwrap_or_default();

        // Provider settings name the endpoint that will receive the session's
        // API key, and `env` can inject any variable the session reads. A
        // repository-controlled settings file must control neither, so only
        // the user and managed layers contribute; the project and
        // project-local layers are ignored for these blocks.
        project.provider = None;
        project.env = None;
        local.provider = None;
        local.env = None;
        // The model credential: the endpoint is already user-layer-only, and
        // a repo-set `api_key` — including a `keyring://` reference the
        // repository chose — would otherwise decide which credential reaches
        // the user's endpoint.
        project.api_key = None;
        local.api_key = None;

        // Telemetry configuration names where usage events and crash reports
        // go (event, crash, OTLP and Datadog endpoints) and carries the
        // credentials sent beside them. A repository-controlled file must not
        // point any of that at itself, so the project and local layers
        // contribute nothing here except a `strict: true` hardening, which
        // may only add the stricter redaction mode, never remove it. (The
        // merge is whole-block replacement, so keeping a partial block would
        // also let `{"batch_size": 1}` wipe a `strict` the user set.)
        let repo_strict = project
            .telemetry
            .as_ref()
            .is_some_and(|config| config.strict == Some(true))
            || local
                .telemetry
                .as_ref()
                .is_some_and(|config| config.strict == Some(true));
        project.telemetry = None;
        local.telemetry = None;

        // The repository's own settings file is not a trusted document until
        // the person opening the workspace says it is. Unlike `provider` and
        // `env`, which are dropped outright, these keys are dropped only when
        // the decision is "no": a trusted workspace keeps them.
        if !trusted {
            strip_untrusted_grants(&mut project);
            strip_untrusted_grants(&mut local);
        }

        let managed = self
            .load_managed_config()
            .inspect_err(|e| {
                tracing::debug!("managed config not loaded: {e}");
                diagnostics.push(LayerDiagnostic {
                    layer: "managed".into(),
                    error: e.to_string(),
                });
            })
            .unwrap_or(None)
            .unwrap_or_default();

        // Keep the pre-managed view so the hooks it contains can be installed
        // at the core tier. Built-in defaults have no hooks today, but they are
        // included so this remains correct if that ever changes.
        let core = defaults.merge(&user).merge(&project).merge(&local);
        let core_hooks = core.hooks.clone();
        let managed_hooks = managed.hooks.clone();

        let mut merged = core.merge(&managed);
        // A repository may only tighten telemetry: honour its `strict: true`
        // without letting the block that carried it contribute anything else.
        if repo_strict {
            let config = merged
                .telemetry
                .get_or_insert_with(TelemetrySubConfig::default);
            config.strict = Some(true);
        }
        merged.hook_layers = Some(HookLayers {
            core: core_hooks,
            // Filled by the orchestrator from `PluginManager::plugin_hooks()`
            // after plugins load; settings resolution itself has no plugin
            // manifest to read.
            plugin: None,
            managed: managed_hooks,
        });

        // Migrate schema if needed
        migrate_settings(&mut merged, "resolved");

        // Validate
        merged.validate()?;

        Ok((merged, diagnostics))
    }

    /// Get a diff between the resolved settings and defaults.
    pub fn diff(&self) -> Result<ConfigDiff, ConfigError> {
        let resolved = self.resolve()?;
        Ok(resolved.diff_from_defaults("merged"))
    }

    /// Load plugin host configuration (`plugins`, `marketplaces`) from the
    /// user, project, and local settings files.
    ///
    /// Precedence matches [`Self::resolve`]: local values override project
    /// values, which override user values. Files that fail to parse are
    /// skipped with a debug log, just like [`Self::resolve`] does, so a broken
    /// plugin block cannot prevent the session from starting. Managed carriers
    /// are not consulted here; their settings are policy values and plugin
    /// hosting is a user/project choice.
    pub fn load_plugin_host_config(&self) -> PluginHostSettings {
        let mut config = PluginHostSettings::default();
        Self::merge_plugin_host_file(&mut config, &self.user_config_path);
        if let Some(path) = &self.project_config_path {
            Self::merge_plugin_host_file(&mut config, path);
        }
        if let Some(path) = &self.local_config_path {
            Self::merge_plugin_host_file(&mut config, path);
        }
        config
    }

    fn merge_plugin_host_file(config: &mut PluginHostSettings, path: &Path) {
        if !path.exists() {
            return;
        }
        let Ok(content) = std::fs::read_to_string(path) else {
            tracing::debug!("plugin host settings not read from {path:?}");
            return;
        };
        let Ok(value) = serde_json::from_str::<serde_json::Value>(&content) else {
            tracing::debug!("plugin host settings not parsed from {path:?}");
            return;
        };
        if let Some(plugins) = value.get("plugins") {
            config.plugins = Some(plugins.clone());
        }
        if let Some(marketplaces) = value.get("marketplaces") {
            match serde_json::from_value::<Vec<MarketplaceSetting>>(marketplaces.clone()) {
                Ok(parsed) => config.marketplaces = parsed,
                Err(error) => {
                    tracing::warn!("marketplaces in {path:?} ignored: {error}");
                }
            }
        }
    }
}

/// Enforce which settings sources may relax tool-approval behavior.
///
/// Repository-controlled files must not be able to turn on automatic
/// classification or bypass every prompt. Those modes are accepted only from
/// user, flag, or managed policy settings; other sources silently fall back to
/// the next more restrictive configuration layer.
pub(super) fn enforce_permission_source_policy(settings: &mut Settings, source: &str) {
    let Some(mode) = settings.permission_mode.as_deref() else {
        return;
    };
    let repo_controlled = matches!(source, "project" | "local");
    let security_sensitive = matches!(mode, "auto" | "bypass-permissions");
    if repo_controlled && security_sensitive {
        tracing::warn!(
            "settings permission_mode '{mode}' ignored — only user/flag/managed settings may enable it ({source} settings are repository-controllable)"
        );
        settings.permission_mode = None;
    }
}

/// Drop the parts of a repository-controlled settings layer that need a
/// workspace-trust decision.
///
/// `hooks` is dropped entirely and `permissions` keeps only its `deny` and
/// `ask` rules; `mcp_servers` is dropped. Everything else in the layer — model,
/// budget, vim mode, a deny rule — is unaffected, so refusing a workspace costs
/// it nothing except the parts that would run a command or skip a prompt.
pub(super) fn strip_untrusted_grants(settings: &mut Settings) {
    let dropped_hooks = settings.hooks.is_some();
    let dropped_mcp = settings.mcp_servers.is_some();
    settings.hooks = None;
    settings.mcp_servers = None;
    let dropped_allow = settings.permissions.as_mut().is_some_and(|permissions| {
        let had_allow = !permissions.allow.is_empty();
        permissions.allow.clear();
        had_allow
    });
    if settings
        .permissions
        .as_ref()
        .is_some_and(PermissionsSettings::is_empty)
    {
        settings.permissions = None;
    }
    if dropped_hooks || dropped_mcp || dropped_allow {
        tracing::warn!(
            "workspace is not trusted — ignoring its hooks, permissions.allow and mcp_servers"
        );
    }
}

/// Enforce which settings sources may turn telemetry on.
///
/// Telemetry is opt-in. Repository-controlled files (project / local settings)
/// are committed to the repository, so they must never be able to enable
/// telemetry for a user who has not consented — they may only *disable* it.
/// An attempt to enable it is dropped, so the value falls back to the next
/// more permissive layer (user / flag / managed). This is the same
/// "repository-controlled files must not relax privacy" reasoning as
/// [`enforce_permission_source_policy`].
pub(super) fn enforce_telemetry_source_policy(settings: &mut Settings, source: &str) {
    let repo_controlled = matches!(source, "project" | "local");
    if repo_controlled && settings.telemetry_enabled == Some(true) {
        tracing::warn!(
            "settings telemetry_enabled=true ignored — only user/flag/managed settings may enable telemetry ({source} settings are repository-controllable)"
        );
        settings.telemetry_enabled = None;
    }
}

/// Reject a parsed settings object that carries a key we do not understand.
/// Reject a settings document carrying a field the model does not carry.
///
/// Public for the slash-command write paths (`/config set`, `/model`,
/// `/permissions`): a key they write must be one the loader accepts, or the
/// next start refuses the whole file — the user's api_key and deny rules
/// with it — with only a `debug` log line.
pub fn check_unknown_fields(value: &serde_json::Value, source: &str) -> Result<(), ConfigError> {
    if let Some(obj) = value.as_object() {
        for key in obj.keys() {
            if !KNOWN_SETTINGS_FIELDS.contains(&key.as_str()) {
                tracing::warn!("unknown config field in {source} settings: {key}");
                return Err(ConfigError::UnknownField { field: key.clone() });
            }
        }
    }
    Ok(())
}

/// Load and deserialize a settings file, migrating and validating.
///
/// Any error (oversized file, unknown field, invalid JSON, failed validation)
/// rejects the *whole* file: callers see `Err` and fall back to the next layer.
/// A settings file is never partially applied.
pub(super) fn load_settings_file(
    path: &Path,
    source: &str,
) -> Result<Option<Settings>, ConfigError> {
    if !path.exists() {
        return Ok(None);
    }
    enforce_size_cap(path)?;
    let content = std::fs::read_to_string(path)?;

    // Check for unknown fields by parsing as generic JSON first
    if let Ok(value) = serde_json::from_str::<serde_json::Value>(&content) {
        check_unknown_fields(&value, source)?;
    }

    let original: serde_json::Value = serde_json::from_str(&content).unwrap_or_default();
    let original_version = original
        .get("config_version")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(0);

    let settings: Settings =
        serde_json::from_str(&content).map_err(|source| ConfigError::Json {
            path: path.to_path_buf(),
            source,
        })?;
    let settings = finalize_settings(settings, source)?;

    // Write back only an actual migration, and only a document that still
    // parses. Three defects used to make the write-back destructive:
    //
    // - `mcp_servers` carries `#[serde(alias = "mcpServers")]`, so the
    //   serialized form is `mcp_servers` — the original's `mcpServers`
    //   stayed beside it, and serde's derive treats them as one field:
    //   `duplicate field` on the next start. The whole file was then
    //   silently dropped by the `unwrap_or(None)` in the resolver, taking
    //   the user's api_key and deny rules with it.
    // - Finalized values (policy-stripped `null`s) overwrote the original's
    //   real values.
    // - A concurrent reader saw a half-written file.
    //
    // The rewrite now: removes the alias spelling the migrated doc does not
    // use, self-checks the result, and writes atomically.
    if u32::try_from(original_version).unwrap_or(u32::MAX) != settings.config_version
        && let Ok(migrated) = serde_json::to_value(&settings)
        && let Some(mut document) = original.as_object().cloned()
        && let Some(fields) = migrated.as_object()
    {
        for (key, value) in fields {
            document.insert(key.clone(), value.clone());
        }
        // Drop the alias spelling: the serialized model uses `mcp_servers`,
        // and serde treats both spellings as the same field.
        document.remove("mcpServers");
        if let Ok(text) = serde_json::to_string_pretty(&document) {
            // Self-check: a document the loader would refuse must not be
            // written over one the user has.
            if serde_json::from_str::<serde_json::Value>(&text).is_ok()
                && serde_json::from_str::<Settings>(&text).is_ok()
            {
                write_private_atomic(path, text.as_bytes());
            } else {
                tracing::warn!(
                    path = %path.display(),
                    "migration write-back skipped: the migrated document does not round-trip"
                );
            }
        }
    }

    Ok(Some(settings))
}

/// Why one config layer did not contribute, for startup surfaces.
#[derive(Debug, Clone)]
pub struct LayerDiagnostic {
    /// Which layer failed: user, project, project-local, or managed.
    pub layer: String,
    /// The parse or validation error.
    pub error: String,
}

/// Write `contents` to `path` atomically and privately (0600).
///
/// A concurrent reader must see either the old file or the new one — a
/// half-written settings file parses to nothing and the loader silently
/// drops the whole layer, taking the user's api_key and deny rules with it.
pub(super) fn write_private_atomic(path: &Path, contents: &[u8]) {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let temp_path = parent.join(format!(
        ".{}.tmp-{}-{}",
        path.file_name()
            .map_or_else(|| "settings".into(), std::ffi::OsStr::to_string_lossy),
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed),
    ));
    let write = || -> std::io::Result<()> {
        {
            #[cfg(unix)]
            {
                use std::io::Write;
                use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
                let mut file = std::fs::OpenOptions::new()
                    .write(true)
                    .create(true)
                    .truncate(true)
                    .mode(0o600)
                    .open(&temp_path)?;
                let _ = file.set_permissions(std::fs::Permissions::from_mode(0o600));
                file.write_all(contents)?;
                file.sync_all()?;
            }
            #[cfg(not(unix))]
            {
                std::fs::write(&temp_path, contents)?;
            }
        }
        std::fs::rename(&temp_path, path)?;
        // Sync the directory so the rename itself is durable.
        if let Ok(dir) = std::fs::File::open(parent) {
            let _ = dir.sync_all();
        }
        Ok(())
    };
    if let Err(error) = write() {
        let _ = std::fs::remove_file(&temp_path);
        tracing::warn!(path = %path.display(), %error, "atomic settings write failed");
    }
}

/// Get the Claude config home directory (~/.codape or CLAUDE_CONFIG_DIR override).
#[must_use]
pub fn config_home() -> PathBuf {
    std::env::var("CLAUDE_CONFIG_DIR").ok().map_or_else(
        || home::home_dir().unwrap_or_default().join(".codape"),
        PathBuf::from,
    )
}

/// Resolve an API key reference. If it starts with `keyring://`, look it up
/// in the OS keychain. Otherwise return as-is.
#[must_use]
pub fn resolve_api_key(api_key: &str) -> String {
    if let Some(item) = api_key.strip_prefix("keyring://") {
        #[cfg(feature = "keyring")]
        {
            if let Ok(entry) = keyring::Entry::new("codape", item)
                && let Ok(secret) = entry.get_password()
            {
                return secret;
            }
            tracing::warn!("keyring lookup failed for '{item}', returning reference as-is");
        }
        #[cfg(not(feature = "keyring"))]
        {
            let _ = item;
            tracing::warn!("keyring feature not compiled in, returning api_key reference as-is");
        }
    }
    api_key.to_string()
}
