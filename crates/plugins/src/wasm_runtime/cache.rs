//! The compiled-module cache: reading, storing, and pruning entries.

use std::path::PathBuf;

use super::{
    WASM_CACHE_FORMAT_VERSION, WASM_CACHE_HEADER_LEN, WASM_CACHE_MAGIC, WASM_CACHE_MAX_BYTES,
    cache_entry_mac,
};

/// Verify an envelope — including its authentication tag — and return its
/// serialized module bytes.
#[cfg(feature = "wasm-runtime")]
pub(super) fn decode_cache_entry<'a>(
    entry: &'a [u8],
    engine_hash: &[u8; 32],
    module_hash: &[u8; 32],
    key: &[u8; 32],
) -> Result<&'a [u8], String> {
    use hmac::{Hmac, Mac as _};
    use sha2::Sha256;

    if entry.len() < WASM_CACHE_HEADER_LEN {
        return Err("cache entry is truncated".into());
    }
    if entry[..8] != WASM_CACHE_MAGIC[..] {
        return Err("cache entry has a bad magic number".into());
    }
    let version = u32::from_le_bytes(entry[8..12].try_into().expect("4 bytes"));
    if version != WASM_CACHE_FORMAT_VERSION {
        return Err(format!(
            "cache entry uses format version {version}, expected {WASM_CACHE_FORMAT_VERSION}"
        ));
    }
    if entry[12..44] != engine_hash[..] {
        return Err("cache entry was compiled by a different engine configuration".into());
    }
    if entry[44..76] != module_hash[..] {
        return Err("cache entry does not match the module file's SHA-256".into());
    }
    let len = usize::try_from(u64::from_le_bytes(
        entry[76..84].try_into().expect("8 bytes"),
    ))
    .map_err(|_| "cache entry payload length does not fit in memory".to_string())?;
    let payload = &entry[WASM_CACHE_HEADER_LEN..];
    if payload.len() != len {
        return Err(format!(
            "cache entry payload is {} bytes, header says {len}",
            payload.len()
        ));
    }

    // Constant-time comparison: the tag is a MAC, so a byte-by-byte compare
    // that returned early would leak the expected tag.
    let mut mac = Hmac::<Sha256>::new_from_slice(key).expect("HMAC accepts any key length");
    mac.update(&entry[..84]);
    mac.update(payload);
    mac.verify_slice(&entry[84..WASM_CACHE_HEADER_LEN])
        .map_err(|_| "cache entry authentication failed".to_string())?;

    Ok(payload)
}

/// Try to load a cached module. A corrupt or incompatible entry is deleted and
/// treated as a miss, so the next step compiles and replaces it.
#[cfg(feature = "wasm-runtime")]
pub(super) fn read_cached_module(
    engine: &wasmtime::Engine,
    engine_hash: &[u8; 32],
    module_hash: &[u8; 32],
    cache_path: &std::path::Path,
    wasm_path: &std::path::Path,
    key: &[u8; 32],
) -> Option<wasmtime::Module> {
    let entry = match std::fs::read(cache_path) {
        Ok(entry) => entry,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
        Err(e) => {
            tracing::warn!(
                cache = %cache_path.display(),
                "failed to read WASM AOT cache entry: {e}"
            );
            return None;
        }
    };
    let payload = match decode_cache_entry(&entry, engine_hash, module_hash, key) {
        Ok(payload) => payload,
        Err(e) => {
            tracing::warn!(
                cache = %cache_path.display(),
                "ignoring WASM AOT cache entry: {e}"
            );
            let _ = std::fs::remove_file(cache_path);
            return None;
        }
    };

    // SAFETY: the envelope verified that this payload is the `Module::serialize`
    // output of an engine with the same precompile-compatibility hash, for the
    // exact module bytes being loaded, and that it carries a valid HMAC under a
    // key that is not stored with the entry. `Module::deserialize` is only safe
    // on bytes the process itself trusts; the tag is what establishes that.
    match unsafe { wasmtime::Module::deserialize(engine, payload) } {
        Ok(module) => {
            tracing::debug!(
                module = %wasm_path.display(),
                cache = %cache_path.display(),
                "loaded WASM module from the AOT cache"
            );
            Some(module)
        }
        Err(e) => {
            tracing::warn!(
                cache = %cache_path.display(),
                "ignoring incompatible WASM AOT cache entry: {e}"
            );
            let _ = std::fs::remove_file(cache_path);
            None
        }
    }
}

/// Write a cache entry atomically and prune the cache back to its size bound.
#[cfg(feature = "wasm-runtime")]
pub(super) fn store_cached_module(
    cache_path: &std::path::Path,
    engine_hash: &[u8; 32],
    module_hash: &[u8; 32],
    payload: &[u8],
    key: &[u8; 32],
) -> std::io::Result<()> {
    use std::io::Write as _;

    let parent = cache_path
        .parent()
        .ok_or_else(|| std::io::Error::other("cache entry has no parent directory"))?;
    std::fs::create_dir_all(parent)?;

    let entry = encode_cache_entry(engine_hash, module_hash, payload, key);
    let tmp = parent.join(format!(
        ".{}.{}.tmp",
        hex::encode(module_hash),
        std::process::id()
    ));
    {
        let mut file = std::fs::File::create(&tmp)?;
        file.write_all(&entry)?;
        file.sync_all()?;
    }

    if let Err(rename_error) = std::fs::rename(&tmp, cache_path) {
        let _ = std::fs::remove_file(&tmp);
        // Another process may have written the same entry first. That is a
        // success as long as a complete file is there now.
        if !cache_path.is_file() {
            return Err(rename_error);
        }
    }

    if let Some(root) = parent.parent() {
        prune_cache(root, WASM_CACHE_MAX_BYTES);
    }
    Ok(())
}

/// Delete the oldest cache entries until the cache is at or below `max_bytes`.
///
/// Only engine-hash directories (64 hex characters) are considered, so the
/// staging directories used by in-flight compilations are never pruned. The
/// most recent entry is kept even when it alone exceeds the bound, so a single
/// large module cannot turn every load into a recompile.
#[cfg(feature = "wasm-runtime")]
fn prune_cache(root: &std::path::Path, max_bytes: u64) {
    let mut entries: Vec<(PathBuf, u64, std::time::SystemTime)> = Vec::new();
    collect_cache_files(root, &mut entries);

    let mut total: u64 = entries.iter().map(|(_, size, _)| *size).sum();
    if total <= max_bytes {
        return;
    }

    entries.sort_by_key(|(_, _, modified)| *modified);
    while entries.len() > 1 && total > max_bytes {
        let (path, size, _) = entries.remove(0);
        if std::fs::remove_file(&path).is_ok() {
            total = total.saturating_sub(size);
        }
    }
    tracing::debug!(
        root = %root.display(),
        total_bytes = total,
        "pruned the WASM AOT cache"
    );
}

/// Collect cache files under engine-hash directories only.
#[cfg(feature = "wasm-runtime")]
fn collect_cache_files(
    root: &std::path::Path,
    entries: &mut Vec<(PathBuf, u64, std::time::SystemTime)>,
) {
    let Ok(dirs) = std::fs::read_dir(root) else {
        return;
    };
    for dir in dirs.flatten() {
        let name = dir.file_name();
        let name = name.to_string_lossy();
        if name.len() != 64 || !name.chars().all(|c| c.is_ascii_hexdigit()) {
            continue;
        }
        let Ok(files) = std::fs::read_dir(dir.path()) else {
            continue;
        };
        for file in files.flatten() {
            let Ok(metadata) = file.metadata() else {
                continue;
            };
            if !metadata.is_file() {
                continue;
            }
            let Ok(modified) = metadata.modified() else {
                continue;
            };
            entries.push((file.path(), metadata.len(), modified));
        }
    }
}

/// Wrap serialized module bytes in the self-describing, authenticated cache
/// envelope.
///
/// The envelope makes the checks the runtime needs explicit at read time: the
/// entry was produced by a compatible engine, it belongs to the module file
/// whose bytes produced `module_hash`, and it was written by a process holding
/// `key`.
#[cfg(feature = "wasm-runtime")]
pub(super) fn encode_cache_entry(
    engine_hash: &[u8; 32],
    module_hash: &[u8; 32],
    payload: &[u8],
    key: &[u8; 32],
) -> Vec<u8> {
    let mut entry = Vec::with_capacity(WASM_CACHE_HEADER_LEN + payload.len());
    entry.extend_from_slice(WASM_CACHE_MAGIC);
    entry.extend_from_slice(&WASM_CACHE_FORMAT_VERSION.to_le_bytes());
    entry.extend_from_slice(engine_hash);
    entry.extend_from_slice(module_hash);
    entry.extend_from_slice(&(payload.len() as u64).to_le_bytes());
    entry.extend_from_slice(&cache_entry_mac(key, engine_hash, module_hash, payload));
    entry.extend_from_slice(payload);
    entry
}
