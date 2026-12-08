//! Finding mods on disk and reading their sources.
//!
//! Whether the runtime is enabled, where mods live, and the description of
//! one mod that the rest of the crate works from.

use std::ffi::OsStr;

use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

use super::MAX_MOD_BYTES;
use crate::{MODS_DIR_ENV, MODS_ENV};

pub fn is_enabled() -> bool {
    env_flag(MODS_ENV) || std::env::var_os(MODS_DIR_ENV).is_some_and(|value| !value.is_empty())
}

pub fn mods_dir() -> PathBuf {
    std::env::var_os(MODS_DIR_ENV)
        .filter(|value| !value.is_empty())
        .map_or_else(|| codape_config::config_home().join("mods"), PathBuf::from)
}

fn env_flag(name: &str) -> bool {
    std::env::var(name).is_ok_and(|value| {
        matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModInfo {
    /// The file name, as loaded (`options.name`).
    pub name: String,
    /// The full path the file was read from.
    pub path: PathBuf,
    /// Lowercase hex SHA-256 of the **original file bytes**, before any
    /// TypeScript/JSX transform. Informational only; see `docs/mods.md`.
    pub sha256: String,
    /// Whether the mod evaluated and registered.
    pub loaded: bool,
    /// Why the mod was skipped; empty when it loaded.
    pub errors: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModKind {
    JavaScript,
    Jsx,
    TypeScript,
    Tsx,
}

/// List the mod files directly in `path`, sorted by file name.
pub(super) fn collect_mod_files(path: &Path) -> Result<Vec<(String, PathBuf, ModKind)>, String> {
    let mut files = Vec::new();
    match std::fs::read_dir(path) {
        Ok(entries) => {
            for entry in entries {
                let entry = entry.map_err(|error| {
                    format!("could not read an entry in {}: {error}", path.display())
                })?;
                let file_path = entry.path();
                if !file_path.is_file() {
                    continue;
                }
                let Some(kind) = file_path.extension().and_then(ModKind::from_extension) else {
                    continue;
                };
                let name = file_path
                    .file_name()
                    .and_then(OsStr::to_str)
                    .unwrap_or("<unnamed>")
                    .to_string();
                files.push((name, file_path, kind));
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            tracing::debug!(dir = %path.display(), "mods directory does not exist");
        }
        Err(error) => {
            return Err(format!(
                "could not read the mods directory {}: {error}",
                path.display()
            ));
        }
    }
    files.sort_by(|left, right| left.0.cmp(&right.0));
    Ok(files)
}

/// Report one skipped mod once: in the log and in the runtime's error list.
pub(super) fn record_load_error(errors: &mut Vec<String>, path: &Path, error: &str) {
    let message = format!("{}: {error}", path.display());
    tracing::warn!("{message}");
    errors.push(message);
}

/// Read one mod file and hash its original bytes.
///
/// Returns the source and the lowercase hex SHA-256 of the bytes on disk. The
/// hash is taken before any TypeScript/JSX lowering, so it identifies the file
/// the person installed rather than the runtime's transformed copy.
pub(super) fn read_source(path: &Path) -> Result<(String, String), String> {
    let metadata =
        std::fs::metadata(path).map_err(|error| format!("could not inspect the file: {error}"))?;
    if metadata.len() > MAX_MOD_BYTES {
        return Err(format!(
            "the file is larger than the {MAX_MOD_BYTES}-byte limit"
        ));
    }
    let bytes = std::fs::read(path).map_err(|error| format!("could not read the file: {error}"))?;
    let sha256 = hex::encode(Sha256::digest(&bytes));
    let source = String::from_utf8(bytes)
        .map_err(|_| "could not read the file: the file is not valid UTF-8".to_string())?;
    Ok((source, sha256))
}
