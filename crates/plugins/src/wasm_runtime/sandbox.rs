//! Confining the compiler: rlimits, bubblewrap, landlock and seccomp.

use std::path::PathBuf;

use super::{WASM_COMPILE_CPU_SECONDS, WASM_COMPILE_MEMORY_BYTES};

/// The sandbox policy the compiler helper runs under, shared by the Landlock
/// fallback and its plan test.
///
/// The compiler reads its own binary and the staging directory and writes only
/// the staging directory. `landlock_plan` adds the system read/exec roots the
/// dynamic loader needs, so the plan is complete without naming them here.
///
/// Pure, so the plan it produces can be asserted on every host; only the Linux
/// fallback that consumes it is platform-gated.
#[cfg(feature = "wasm-runtime")]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(super) fn compile_sandbox_config(
    work_dir: &std::path::Path,
    compiler: &std::path::Path,
) -> codape_core::sandbox::SandboxConfig {
    use codape_core::sandbox::SandboxConfig;

    let compiler = std::fs::canonicalize(compiler).unwrap_or_else(|_| compiler.to_path_buf());
    let mut allowed_read_paths = vec![work_dir.to_path_buf(), compiler.clone()];
    if let Some(parent) = compiler.parent() {
        allowed_read_paths.push(parent.to_path_buf());
    }
    let mut allowed_exec_paths = vec![compiler];
    // A host may inject a wrapper script (`compile.sh`) that execs the real
    // helper. Landlock does not follow that indirection, so the helper next
    // to this executable must be explicitly executable.
    if let Ok(exe) = std::env::current_exe() {
        let exe = std::fs::canonicalize(&exe).unwrap_or(exe);
        allowed_read_paths.push(exe.clone());
        if let Some(parent) = exe.parent() {
            allowed_read_paths.push(parent.to_path_buf());
            allowed_exec_paths.push(parent.to_path_buf());
            if let Some(grandparent) = parent.parent() {
                allowed_read_paths.push(grandparent.to_path_buf());
                allowed_exec_paths.push(grandparent.to_path_buf());
            }
        }
        for candidate in [
            exe.parent().map(|p| p.join("codape-wasm-compile")),
            exe.parent()
                .and_then(std::path::Path::parent)
                .map(|p| p.join("codape-wasm-compile")),
        ]
        .into_iter()
        .flatten()
        {
            if candidate.is_file() {
                allowed_read_paths.push(candidate.clone());
                allowed_exec_paths.push(candidate);
            }
        }
    }
    // Debug builds extend the write set with the test hooks' observation
    // directories; release builds never mutate it.
    #[cfg(debug_assertions)]
    let mut allowed_write_paths = vec![work_dir.to_path_buf()];
    #[cfg(not(debug_assertions))]
    let allowed_write_paths = vec![work_dir.to_path_buf()];
    // Debug builds add the orchestrator's child-spawn test hook (`sleep`).
    #[cfg(debug_assertions)]
    {
        allowed_exec_paths.push(PathBuf::from("/bin/sleep"));
        allowed_exec_paths.push(PathBuf::from("/usr/bin/sleep"));
        // The test hooks record their observation files outside the staging
        // directory; grant exactly those directories instead of disabling the
        // sandbox for the test.
        for key in [
            "CODAPE_WASM_COMPILE_TEST_COUNT_FILE",
            "CODAPE_WASM_COMPILE_TEST_CHILD_PID_FILE",
        ] {
            if let Some(path) = std::env::var_os(key)
                && let Some(parent) = std::path::Path::new(&path).parent()
            {
                allowed_write_paths.push(parent.to_path_buf());
            }
        }
    }

    SandboxConfig {
        allowed_read_paths,
        allowed_write_paths,
        allowed_exec_paths,
        additional_working_dirs: vec![work_dir.to_path_buf()],
        max_cpu_seconds: Some(WASM_COMPILE_CPU_SECONDS),
        max_memory_bytes: Some(WASM_COMPILE_MEMORY_BYTES),
        allow_network: false,
        ..SandboxConfig::default()
    }
}

/// Confine the compiler's paths with Landlock when bubblewrap is not in force.
///
/// This is the Linux fallback that keeps path confinement even without
/// `bwrap`: the compiler may read the staging directory and its own binary and
/// write only the staging directory. It deliberately does **not** install the
/// core seccomp table — that table is written for shells and rejects syscalls
/// wasmtime needs — so the confinement is paths only, exactly like the
/// bubblewrap path which also runs without the syscall table. rlimits and the
/// process-group kill still apply through the caller's `pre_exec`.
///
/// Returns `None` (and leaves the command alone) when Landlock is unavailable
/// or the ruleset cannot be built; the caller then has rlimits and the
/// process-group kill only, which is the same fallback as before.
#[cfg(all(target_os = "linux", feature = "wasm-runtime"))]
pub(in crate::wasm_runtime) fn wrap_with_landlock(
    child_command: &mut std::process::Command,
    work_dir: &std::path::Path,
    compiler: &std::path::Path,
) -> Option<codape_core::sandbox::LandlockRuleset> {
    use codape_core::sandbox::{landlock_restrict, landlock_ruleset};
    use std::os::unix::process::CommandExt;

    // Test hook, as in `wrap_with_bubblewrap`.
    #[cfg(debug_assertions)]
    if std::env::var_os("CODAPE_WASM_COMPILE_TEST_NO_SANDBOX").is_some() {
        return None;
    }

    let config = compile_sandbox_config(work_dir, compiler);
    let Some(ruleset) = landlock_ruleset(&config) else {
        tracing::warn!(
            "Landlock is unavailable for WASM compilation; compiling with rlimits and the \
             process-group kill but no filesystem sandbox"
        );
        return None;
    };
    let ruleset_fd = ruleset.raw_fd();

    // SAFETY: `pre_exec` runs in the child between fork and exec. The closure
    // calls only `prctl` and `landlock_restrict_self`, which are
    // async-signal-safe, and captures one descriptor.
    unsafe {
        child_command.pre_exec(move || {
            landlock_restrict(ruleset_fd).map_err(|error| {
                std::io::Error::new(
                    error.kind(),
                    format!("could not install the WASM compile Landlock ruleset: {error}"),
                )
            })
        });
    }
    Some(ruleset)
}
