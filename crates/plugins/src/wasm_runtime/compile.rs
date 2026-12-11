//! Compiling a plugin module: the compile helper, its sandbox, and the
//! loading path that decides between cache and compiler.

use std::ffi::OsString;

#[cfg(windows)]
use super::WASM_COMPILE_CPU_SECONDS;
#[cfg(any(target_os = "linux", windows))]
use super::WASM_COMPILE_MEMORY_BYTES;
#[cfg(all(unix, feature = "wasm-runtime"))]
use super::apply_compile_rlimits;
#[cfg(all(target_os = "linux", feature = "wasm-runtime"))]
use super::sandbox::wrap_with_landlock;
#[cfg(all(target_os = "linux", feature = "wasm-runtime"))]
use super::wrap_with_bubblewrap;
#[cfg(target_os = "macos")]
use super::wrap_with_macos_sandbox;
use super::{
    ChildKiller, INTERNAL_WASM_COMPILE_FLAG, WasmCompilerCommand, cache_entry_path, cache_hmac_key,
    compile_timeout, engine_config_hash, module_sha256, read_cached_module, staging_root,
    store_cached_module, wait_for_compile_child,
};

/// Load the module, using the AOT cache and failing closed when no compiler is
/// available.
#[cfg(feature = "wasm-runtime")]
pub(super) fn load_module(
    engine: &wasmtime::Engine,
    wasm_path: &std::path::Path,
    binary: &[u8],
    compiler: Option<WasmCompilerCommand>,
    cache_dir: &std::path::Path,
) -> Result<wasmtime::Module, String> {
    let engine_hash = engine_config_hash(engine);
    let module_hash = module_sha256(binary);
    let cache_path = cache_entry_path(cache_dir, &engine_hash, &module_hash);

    // No key means no authenticated cache: entries could not be verified on the
    // way back in, so none are written either. Compilation still works, just
    // without the AOT cache.
    let cache_key = cache_hmac_key(cache_dir);

    if let Some(key) = &cache_key
        && let Some(module) = read_cached_module(
            engine,
            &engine_hash,
            &module_hash,
            &cache_path,
            wasm_path,
            key,
        )
    {
        return Ok(module);
    }

    let Some(command) = compiler else {
        return Err(format!(
            "refusing to load WASM plugin '{}': no WASM compiler command is configured. \
             The host must inject one with \
             codape_plugins::wasm_runtime::set_compiler_command (the Codape CLI points it at \
             its own executable with '{INTERNAL_WASM_COMPILE_FLAG}'). Refusing to compile \
             untrusted code in-process.",
            wasm_path.display()
        ));
    };

    let serialized = run_compile_helper(&command, binary, cache_dir)?;

    // SAFETY: the bytes were produced by `Module::serialize` in our own
    // compiler process, running the same wasmtime version and the same
    // `sandboxed_engine` configuration, and were transported through a private
    // staging directory. A mismatch (for example a stale helper binary) makes
    // deserialization fail, which is a hard error here.
    let module = unsafe { wasmtime::Module::deserialize(engine, &serialized) }.map_err(|e| {
        format!(
            "WASM compiler '{}' produced bytes this runtime cannot load (engine mismatch?): {e}",
            command.program().display()
        )
    })?;

    if let Some(key) = &cache_key
        && let Err(e) =
            store_cached_module(&cache_path, &engine_hash, &module_hash, &serialized, key)
    {
        tracing::warn!(
            cache = %cache_path.display(),
            "failed to store the WASM AOT cache entry: {e}"
        );
    }
    Ok(module)
}

// ─── Out-of-process compilation ─────────────────────────────────────────────

/// Give the compiler child a minimal environment instead of the host's.
///
/// The compiler runs attacker-controlled module bytes through wasmtime, so it
/// must not inherit this session's environment: `HOME`, proxies, and any secret
/// whose name the credential classifier does not recognize would otherwise be
/// handed to it. `env_clear` drops the lot, then exactly what the child
/// genuinely needs is put back:
///
/// * `PATH` — so a host-injected compiler named without a path, and the
///   debug-build test hooks' `sleep`/`cmd.exe` descendant, still resolve.
/// * `SystemRoot` and `windir` (Windows) — the loader and the Win32 APIs read
///   the system root from the environment, and a child without it fails to
///   start.
/// * The `CODAPE_WASM_COMPILE_TEST_*` hooks (debug builds) — the subprocess
///   tests drive the child through them.
#[cfg(feature = "wasm-runtime")]
pub(super) fn apply_compiler_child_env(child_command: &mut std::process::Command) {
    child_command.env_clear();

    if let Some(path) = std::env::var_os("PATH") {
        child_command.env("PATH", path);
    }

    #[cfg(target_os = "windows")]
    for key in ["SystemRoot", "windir"] {
        if let Some(value) = std::env::var_os(key) {
            child_command.env(key, value);
        }
    }

    // Read by the child (`compile_helper_main` -> `compiler_test_hooks`), so the
    // subprocess tests' observation files and sleep must reach it.
    #[cfg(debug_assertions)]
    for key in [
        "CODAPE_WASM_COMPILE_TEST_COUNT_FILE",
        "CODAPE_WASM_COMPILE_TEST_CHILD_PID_FILE",
        "CODAPE_WASM_COMPILE_TEST_SLEEP_MS",
    ] {
        if let Some(value) = std::env::var_os(key) {
            child_command.env(key, value);
        }
    }
}

/// Run the compiler command in a killable child and return its serialized
/// module.
///
/// The child is put in its own process group (Unix) or a Job Object with
/// `KILL_ON_JOB_CLOSE` (Windows), so a timeout kills the whole tree, not just
/// the direct child. Where the platform sandbox primitives fit, they wrap the
/// command as well; see [`wrap_with_macos_sandbox`] and
/// [`wrap_with_bubblewrap`].
#[cfg(feature = "wasm-runtime")]
fn run_compile_helper(
    command: &WasmCompilerCommand,
    binary: &[u8],
    cache_root: &std::path::Path,
) -> Result<Vec<u8>, String> {
    // Stage under the cache root rather than the system temp directory:
    // bubblewrap replaces `/tmp` with a fresh tmpfs, which would make a bind
    // mount of a staging path under `/tmp` resolve against the empty tmpfs.
    // `staging_root` picks a non-temp root when the cache itself is the
    // last-resort temp directory.
    let staging_root = staging_root(cache_root);
    std::fs::create_dir_all(&staging_root)
        .map_err(|e| format!("failed to create the WASM compile staging directory: {e}"))?;
    let dir = tempfile::Builder::new()
        .prefix("compile-")
        .tempdir_in(&staging_root)
        .map_err(|e| format!("failed to create a temp dir for WASM compilation: {e}"))?;
    // Sandbox profiles match the kernel's resolved paths, so canonicalize
    // (`/tmp` is a symlink to `/private/tmp` on macOS).
    let work_dir = std::fs::canonicalize(dir.path()).unwrap_or_else(|_| dir.path().to_path_buf());
    let input_path = work_dir.join("input.wasm");
    let output_path = work_dir.join("output.cwasm");
    let stderr_path = work_dir.join("helper.stderr");

    std::fs::write(&input_path, binary)
        .map_err(|e| format!("failed to stage WASM input for compilation: {e}"))?;
    let stderr = std::fs::File::create(&stderr_path)
        .map_err(|e| format!("failed to create WASM compiler stderr file: {e}"))?;

    // Mutated only by the Linux/macOS sandbox wrappers below.
    #[allow(unused_mut)]
    let mut program: OsString = command.program().as_os_str().to_os_string();
    let mut args: Vec<OsString> = command.args().to_vec();
    args.push(input_path.into_os_string());
    args.push(output_path.clone().into_os_string());

    #[cfg(target_os = "linux")]
    let used_bwrap = wrap_with_bubblewrap(&mut program, &mut args, &work_dir);
    #[cfg(target_os = "macos")]
    let macos_sandbox =
        wrap_with_macos_sandbox(&mut program, &mut args, &work_dir, command.program());

    let mut child_command = std::process::Command::new(&program);
    child_command
        .args(&args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::from(stderr));

    // The compiler is a separate process that runs untrusted module bytes
    // through wasmtime and never talks to a provider. It has no use for this
    // session's environment, so it gets a minimal one instead of the host's;
    // see `apply_compiler_child_env`.
    apply_compiler_child_env(&mut child_command);

    // macOS: `sandbox-exec` wraps the command, and `prepare` adds the
    // best-effort rlimit plus the resident-memory watchdog from the core
    // sandbox. The handle is kept alive below so the watchdog stops only once
    // the compiler has exited.
    #[cfg(target_os = "macos")]
    if let Some(handle) = &macos_sandbox {
        handle
            .prepare(&mut child_command)
            .map_err(|e| format!("failed to prepare the WASM compile sandbox: {e}"))?;
    }

    // Linux: when bubblewrap is not in force, confine the compiler's paths with
    // Landlock instead. The core seccomp allowlist is deliberately *not*
    // installed: it is written for shells and rejects syscalls wasmtime needs,
    // so adding it would break every compilation. Path confinement needs no
    // syscall table. The guard keeps the ruleset descriptor open until the child
    // has forked.
    #[cfg(target_os = "linux")]
    let _landlock = if used_bwrap {
        None
    } else {
        wrap_with_landlock(&mut child_command, &work_dir, command.program())
    };

    // Linux: a cgroup v2 memory ceiling, when the host delegates a writable
    // tree. `memory.max` bounds resident use — the same kind of cap the
    // Windows Job Object applies — and is enforced by the kernel, unlike
    // `RLIMIT_AS`, which bounds virtual address space and barely constrains a
    // process that reserves large mappings up front. Creation is best-effort:
    // an unprivileged session normally cannot create a group, and then the
    // `RLIMIT_AS` below remains the only memory bound.
    // No process ceiling: the pids controller counts threads, and Cranelift's
    // parallel compilation sizes its pool from the core count. A cap written
    // for shell commands would break compilation on a very large host.
    #[cfg(target_os = "linux")]
    let compile_cgroup = match codape_core::sandbox::CgroupMemoryLimit::create(
        Some(WASM_COMPILE_MEMORY_BYTES),
        None,
    ) {
        Ok(limit) => Some(limit),
        Err(error) => {
            tracing::warn!(
                %error,
                "WASM compiler cgroup v2 limit unavailable; the compiler runs with RLIMIT_AS only"
            );
            None
        }
    };

    // Linux: a short seccomp deny-list, but only when bubblewrap is *not*
    // wrapping the command. The wrapper needs `unshare`, `mount` and
    // `pivot_root`, and a filter installed here would be inherited by it.
    // Without bubblewrap there is no network namespace, so this is the layer
    // that keeps the compiler off the network (and away from ptrace, module
    // loading and the like).
    #[cfg(target_os = "linux")]
    let compiler_seccomp = if used_bwrap {
        None
    } else {
        Some(codape_core::sandbox::compiler_seccomp::CompilerSeccompFilter::wasm_compiler())
    };

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // A new process group is what makes `kill(-pid, SIGKILL)` on timeout
        // take the whole tree with it, including wrapper processes and any
        // descendants the compiler created.
        child_command.process_group(0);
        #[cfg(target_os = "linux")]
        // SAFETY: `pre_exec` runs between fork and exec in the child. The
        // closure calls `setrlimit` and `prctl`, both async-signal-safe, and
        // the filter was built before the fork, so nothing here allocates.
        unsafe {
            child_command.pre_exec(move || {
                apply_compile_rlimits()?;
                if let Some(filter) = &compiler_seccomp {
                    // Best effort, like the other compiler layers: a kernel
                    // that refuses filter mode leaves Landlock and the cgroup.
                    let _ = filter.install();
                }
                Ok(())
            });
        }
        #[cfg(not(target_os = "linux"))]
        // SAFETY: `pre_exec` runs between fork and exec in the child. The
        // closure only calls `setrlimit`, which is async-signal-safe, and
        // captures two integers.
        unsafe {
            child_command.pre_exec(apply_compile_rlimits);
        }
    }

    // Windows: the compiler is confined by the shared AppContainer sandbox,
    // which also owns the kill-on-close Job Object. `prepare` creates the
    // child suspended; `post_spawn` attaches the token, assigns the job and
    // resumes it.
    #[cfg(target_os = "windows")]
    let sandbox = {
        use codape_core::sandbox::{SandboxConfig, SandboxHandle};

        let compiler = std::fs::canonicalize(command.program())
            .unwrap_or_else(|_| command.program().to_path_buf());
        let mut read = vec![work_dir.clone(), compiler.clone()];
        let mut exec = vec![compiler.clone()];
        if let Some(parent) = compiler.parent() {
            read.push(parent.to_path_buf());
            exec.push(parent.to_path_buf());
        }
        let mut write = vec![work_dir.clone()];
        // Debug test hooks write observation files outside the staging
        // directory. Name those directories explicitly rather than disabling
        // the sandbox for the test.
        #[cfg(debug_assertions)]
        for key in [
            "CODAPE_WASM_COMPILE_TEST_COUNT_FILE",
            "CODAPE_WASM_COMPILE_TEST_CHILD_PID_FILE",
        ] {
            if let Some(path) = std::env::var_os(key)
                && let Some(parent) = std::path::Path::new(&path).parent()
            {
                write.push(parent.to_path_buf());
            }
        }

        let handle = SandboxHandle::create(SandboxConfig {
            allowed_read_paths: read,
            allowed_write_paths: write,
            allowed_exec_paths: exec,
            additional_working_dirs: vec![work_dir],
            max_open_files: None,
            max_memory_bytes: Some(WASM_COMPILE_MEMORY_BYTES),
            max_cpu_seconds: Some(WASM_COMPILE_CPU_SECONDS),
            allow_network: false,
        })
        .map_err(|e| format!("failed to create the WASM compile sandbox: {e}"))?;
        handle
            .prepare(&mut child_command)
            .map_err(|e| format!("failed to prepare the WASM compile sandbox: {e}"))?;
        handle
    };

    let mut child = child_command.spawn().map_err(|e| {
        format!(
            "failed to spawn WASM compiler '{}': {e}",
            command.program().display()
        )
    })?;

    #[cfg(target_os = "windows")]
    sandbox.post_spawn(&child).map_err(|e| {
        let _ = child.kill();
        format!("failed to confine the WASM compiler: {e}")
    })?;

    // Attach as soon as the pid exists: everything the compiler allocates from
    // here on counts against `memory.max`. A failure cannot undo the spawn, so
    // it is logged and the compiler is said to be running with the rlimit only.
    #[cfg(target_os = "linux")]
    let mut compile_cgroup_attached = false;
    #[cfg(target_os = "linux")]
    if let Some(limit) = &compile_cgroup {
        // `std::process::Child::id()` is a plain pid; even if the compiler has
        // already exited, attaching fails with ESRCH and is reported below.
        match limit.attach(child.id()) {
            Ok(()) => compile_cgroup_attached = true,
            Err(error) => tracing::warn!(
                %error,
                cgroup = %limit.path().display(),
                "could not add the WASM compiler to its cgroup; it runs with RLIMIT_AS only"
            ),
        }
    }

    #[cfg(all(unix, not(target_os = "linux")))]
    let killer = ChildKiller::Group;
    #[cfg(target_os = "linux")]
    let killer = match &compile_cgroup {
        // Only a group the compiler actually joined can stop its tree; an
        // empty group would kill nothing, so the process-group kill is safer.
        // `cgroup.kill` also takes descendants that left the process group.
        Some(limit) if compile_cgroup_attached => ChildKiller::Cgroup(limit),
        _ => ChildKiller::Group,
    };
    #[cfg(target_os = "windows")]
    let killer = ChildKiller::Sandbox(&sandbox);
    #[cfg(not(any(unix, windows)))]
    let killer = ChildKiller::Plain;

    let status = wait_for_compile_child(&mut child, compile_timeout(), |child| killer.kill(child))?;
    if !status.success() {
        let detail = std::fs::read_to_string(&stderr_path).unwrap_or_default();
        let detail = detail.trim();
        return Err(if detail.is_empty() {
            format!(
                "WASM compiler '{}' failed with {status}",
                command.program().display()
            )
        } else {
            format!(
                "WASM compiler '{}' failed with {status}: {detail}",
                command.program().display()
            )
        });
    }

    let serialized = std::fs::read(&output_path).map_err(|e| {
        format!(
            "WASM compiler '{}' exited successfully but produced no output: {e}",
            command.program().display()
        )
    })?;
    if serialized.is_empty() {
        return Err(format!(
            "WASM compiler '{}' produced an empty serialized module",
            command.program().display()
        ));
    }
    Ok(serialized)
}
