//! Plugin options: validating a declared option, turning a value into
//!
//! Split out of the plugins monolith.

use super::*;

/// Whether an option name can be turned into an environment variable safely.
pub(super) fn is_valid_option_key(key: &str) -> bool {
    let mut chars = key.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphabetic() || c == '_' => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Treat an empty or blank value as "not supplied".
pub(super) fn non_empty(value: Option<String>) -> Option<String> {
    value.filter(|v| !v.trim().is_empty())
}

/// Render a JSON default as an environment variable value.
///
/// Scalars stringify; a default that is an object or an array has no
/// environment-variable form and is not injected.
pub(super) fn value_to_env_string(value: &Value) -> Option<String> {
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
pub(super) fn validate_option_value(
    key: &str,
    field: &UserConfigField,
    value: &str,
) -> Result<(), String> {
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
