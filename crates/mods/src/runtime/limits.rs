//! The three engine limits every hook call is held to, and how the
//! heap cap is resolved from the environment.

use std::time::Duration;

use crate::{DEFAULT_MEMORY_LIMIT, MIN_MEMORY_LIMIT, MODS_MEMORY_LIMIT_ENV};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ModLimits {
    /// Wall-clock budget for one [`ModRuntime::fire`] call.
    ///
    /// The budget covers the whole chain: every matching JavaScript hook and,
    /// when a hook calls `next`, the downstream (inner) executor as well.
    /// QuickJS's interrupt handler is driven by this budget, so a JavaScript
    /// loop that never returns is stopped at the deadline rather than left to
    /// run. The calling thread keeps a small grace period as a backstop for
    /// work the engine cannot interrupt (a downstream executor blocked in a
    /// native call); if that backstop fires, the worker is detached.
    pub hook_timeout: Duration,
    /// Most heap bytes the QuickJS runtime may allocate.
    ///
    /// Enforced by `JS_SetMemoryLimit`. An allocation past the cap throws an
    /// out-of-memory exception, which a hook sees as an ordinary error.
    /// [`DEFAULT_MEMORY_LIMIT`] unless overridden with
    /// [`MODS_MEMORY_LIMIT_ENV`]; never below [`MIN_MEMORY_LIMIT`].
    pub memory_limit: usize,
    /// Most stack bytes the engine may use.
    ///
    /// Enforced by `JS_SetMaxStackSize`; a runaway recursion throws a
    /// `RangeError` instead of overflowing the native stack. One `next(e)`
    /// level uses roughly four JavaScript frames, so this must leave room for
    /// `MAX_CHAIN_DEPTH` levels. Clamped to 256 KiB..=8 MiB; the worker
    /// thread's native stack is 16 MiB.
    pub max_stack_size: usize,
    /// Heap growth between automatic garbage collections.
    ///
    /// Enforced by `JS_SetGCThreshold`; clamped below `memory_limit`.
    pub gc_threshold: usize,
}

impl Default for ModLimits {
    fn default() -> Self {
        Self {
            hook_timeout: Duration::from_secs(5),
            memory_limit: configured_memory_limit(),
            // QuickJS defaults to a 256 KiB stack. A full `next` chain is
            // deeply nested JavaScript (the harness chain runner, the hook and
            // its `next` closure at every level), so 4 MiB leaves room for all
            // 64 links while still failing a runaway recursion quickly.
            // QuickJS treats values above 16 MiB as "unlimited".
            max_stack_size: 4 * 1024 * 1024,
            gc_threshold: 2 * 1024 * 1024,
        }
    }
}

/// Resolve the heap cap from [`MODS_MEMORY_LIMIT_ENV`], clamped to the sane
/// minimum. An unset or unparseable value yields [`DEFAULT_MEMORY_LIMIT`].
fn configured_memory_limit() -> usize {
    std::env::var(MODS_MEMORY_LIMIT_ENV)
        .ok()
        .and_then(|value| parse_memory_limit(&value))
        .unwrap_or(DEFAULT_MEMORY_LIMIT)
        .max(MIN_MEMORY_LIMIT)
}

/// Parse a byte count with an optional binary suffix.
///
/// Accepts `33554432`, `32768k`, `32m`, `1g`, and the `KiB`/`MiB`/`GiB`
/// spellings. Returns `None` for an empty, malformed or overflowing value.
pub(super) fn parse_memory_limit(value: &str) -> Option<usize> {
    let value = value.trim().to_ascii_lowercase();
    if value.is_empty() {
        return None;
    }
    // Longest spelling first: `mib` before `mb` and `m`.
    let (digits, multiplier) = [
        ("kib", 1024usize),
        ("kb", 1024),
        ("k", 1024),
        ("mib", 1024 * 1024),
        ("mb", 1024 * 1024),
        ("m", 1024 * 1024),
        ("gib", 1024 * 1024 * 1024),
        ("gb", 1024 * 1024 * 1024),
        ("g", 1024 * 1024 * 1024),
        ("b", 1),
    ]
    .into_iter()
    .find_map(|(suffix, multiplier)| {
        value
            .strip_suffix(suffix)
            .map(|digits| (digits, multiplier))
    })
    .unwrap_or((value.as_str(), 1));
    let digits: usize = digits.trim().parse().ok()?;
    digits.checked_mul(multiplier)
}
