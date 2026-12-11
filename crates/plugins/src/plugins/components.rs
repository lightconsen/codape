//! Reading and normalising the components a manifest declares — visual,
//!
//! Split out of the plugins monolith.

use super::*;

pub(super) const MAX_PLUGIN_BINARY_BYTES: usize = 64 * 1024 * 1024;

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
pub(super) fn write_exported_declaration(destination: &Path, content: &str) -> bool {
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
pub(super) fn validate_types_path(path: &str) -> Result<(), String> {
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
pub(super) fn read_component_text(plugin_dir: &Path, relative: &str) -> Result<String, String> {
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
pub(super) fn parse_json_or_text(text: String) -> Value {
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
pub(super) fn normalize_visual_component(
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
pub(super) fn normalize_script_component(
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
pub(super) fn normalize_lsp_component(
    plugin: &str,
    plugin_dir: &Path,
    value: &Value,
) -> Vec<(String, Value)> {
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
pub(super) fn normalize_channel_component(plugin: &str, value: &Value) -> Vec<(String, Value)> {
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
pub(super) fn normalize_binary_component(plugin: &str, value: &Value) -> Vec<(String, Value)> {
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
pub(super) fn validate_types_declaration(value: &Value) -> Result<(), String> {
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
pub(super) fn declared_type_paths(plugin: &str, value: &Value) -> Vec<(String, String)> {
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
pub(super) fn insert_unique_component(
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
pub(super) fn is_loopback_host(host: Option<&str>) -> bool {
    matches!(host, Some("localhost" | "127.0.0.1" | "[::1]" | "::1"))
}
