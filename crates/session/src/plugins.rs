//! Plugin-manager construction and the settings it is seeded from.
//!
//! A plugin manager is session state; the signing key is its trust anchor.

use codape_plugins::plugins::PLUGIN_PUBLIC_KEY_ENV;
use codape_plugins::plugins::PluginManager;

/// Find project config in CWD or nearest ancestor.
///
/// The walk stops at the home directory. Without that, a session started
/// anywhere under `$HOME` — which is where most repositories live — found
/// `~/.codape/settings.json` as the nearest ancestor and treated the user's
/// own file as *project* config. The two files are loaded by different
/// paths, and the project one is migrated and written back on load, so
/// simply running `codape` rewrote `~/.codape/settings.json` with a
/// migration merge every time. The user file is the fallback for
/// [`config_home`](codape_config::config_home), never a project override.
pub fn find_project_config(cwd: &str) -> Option<std::path::PathBuf> {
    // Both boundaries matter: `CLAUDE_CONFIG_DIR` may point outside the
    // home directory, and the user's file may be under either one.
    let user_file = codape_config::config_home().join("settings.json");
    let boundaries = [
        codape_config::config_home(),
        home::home_dir().unwrap_or_default(),
    ];
    crate::plugins::find_project_config_bounded(cwd, &user_file, &boundaries)
}

/// Marketplaces configured in settings plus the legacy environment pair.
///
/// Later duplicates (by name or URL) are dropped so a settings entry wins
/// over the environment fallback rather than being registered twice.
pub fn configured_marketplaces(
    configured: &[codape_config::MarketplaceSetting],
) -> Vec<(String, String)> {
    let mut entries: Vec<(String, String)> = configured
        .iter()
        .filter_map(|marketplace| {
            let name = marketplace.name.trim();
            let url = marketplace.url.trim();
            (!name.is_empty() && !url.is_empty()).then(|| (name.to_string(), url.to_string()))
        })
        .collect();

    if let Ok(url) = std::env::var("CODAPE_MARKETPLACE_URL") {
        let url = url.trim().to_string();
        if !url.is_empty() {
            let name =
                std::env::var("CODAPE_MARKETPLACE_NAME").unwrap_or_else(|_| "default".into());
            entries.push((name, url));
        }
    }

    let mut seen_names = std::collections::HashSet::new();
    let mut seen_urls = std::collections::HashSet::new();
    entries.retain(|(name, url)| {
        let new_name = seen_names.insert(name.clone());
        let new_url = seen_urls.insert(url.clone());
        new_name && new_url
    });
    entries
}

/// Register configured marketplaces on a plugin manager.
///
/// A registration failure (for example an HTTP URL) is reported and
/// skipped; it must not stop an install that may still be a direct URL.
pub fn register_marketplaces(
    manager: &codape_plugins::plugins::PluginManager,
    marketplaces: &[(String, String)],
) {
    for (name, url) in marketplaces {
        match manager.register_marketplace(name.clone(), url.clone()) {
            Ok(()) => tracing::info!(marketplace = %name, "registered plugin marketplace"),
            Err(error) => {
                tracing::warn!(marketplace = %name, %url, "marketplace not registered: {error}");
            }
        }
    }
}

/// `find_project_config` with the user's file and the stop
/// boundaries passed in, so the rule can be tested without touching a real
/// config home or the process environment.
pub fn find_project_config_bounded(
    cwd: &str,
    user_file: &std::path::Path,
    boundaries: &[std::path::PathBuf],
) -> Option<std::path::PathBuf> {
    let mut current = std::path::Path::new(cwd);
    loop {
        let candidate = current.join(".codape/settings.json");
        if candidate.exists() && candidate != user_file {
            return Some(candidate);
        }
        if boundaries.contains(&current.to_path_buf()) {
            break;
        }
        match current.parent() {
            Some(parent) => current = parent,
            None => break,
        }
    }
    None
}

/// Build a plugin manager, taking the signing key from the environment.
///
/// The key is the trust anchor for plugin signatures, so it comes from the
/// process environment — a source a repository cannot write — rather than from
/// anything a plugin package carries.
pub fn plugin_manager_with_signing_key() -> PluginManager {
    let mut manager = PluginManager::new();
    if manager.set_public_key_from_env() {
        tracing::info!(
            "plugin signature verification enabled from {}",
            PLUGIN_PUBLIC_KEY_ENV
        );
    } else {
        tracing::debug!(
            "no {} set — plugin signatures are not checked and installs are marked unverified",
            PLUGIN_PUBLIC_KEY_ENV
        );
    }
    manager
}

/// The user's settings file — where a preference that belongs to this
/// machine, rather than to the repository, is kept.
pub fn user_settings_path() -> std::path::PathBuf {
    codape_config::config_home().join("settings.json")
}
