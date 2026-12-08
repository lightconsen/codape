//! The landlock ruleset: what the sandboxed process may read, execute and
//! write, expressed as the paths landlock is allowed to see.

use std::path::PathBuf;

use super::SandboxConfig;

/// The environment variable that switches the Landlock fallback off.
pub const LANDLOCK_ENV: &str = "CODAPE_LANDLOCK";

/// System roots a confined process needs just to start: the loader, its
/// libraries, name-service configuration, and the pseudo-filesystems most
/// programs touch.
///
/// These are read-only. They are added to every Landlock plan because a
/// path-beneath allowlist that named only the workspace would leave `execve`
/// unable to load libc.
pub const LANDLOCK_SYSTEM_READ_PATHS: &[&str] = &[
    "/usr", "/lib", "/lib64", "/bin", "/sbin", "/etc", "/proc", "/dev", "/sys", "/run",
];

/// System directories a confined process may execute from. This mirrors the
/// exec paths the other backends name; a configured `allowed_exec_paths`
/// extends it.
///
/// The library directories are included because executing a dynamically
/// linked program makes the kernel open its ELF interpreter (for example
/// `/lib64/ld-linux-x86-64.so.2`) with `MAY_EXEC`. Without `EXECUTE` on the
/// loader path, `execve` fails with `EACCES` even though the program itself is
/// under an allowed directory.
pub const LANDLOCK_SYSTEM_EXEC_PATHS: &[&str] = &[
    "/bin",
    "/sbin",
    "/usr/bin",
    "/usr/sbin",
    "/usr/local/bin",
    "/lib",
    "/lib64",
    "/usr/lib",
    "/usr/lib64",
];

/// The path rules Landlock would install for a config.
///
/// Pure, so the policy is compiled and tested on every platform; only the
/// syscall layer in `linux_impl` is Linux-only. Paths are de-duplicated and
/// kept in a stable order. Whether a path exists is decided when the ruleset
/// is built, not here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LandlockPlan {
    /// ABI version the access masks were chosen for.
    pub abi: u32,
    /// Paths granted `READ_FILE` and `READ_DIR`.
    pub read_paths: Vec<PathBuf>,
    /// Paths granted the write-side access rights.
    pub write_paths: Vec<PathBuf>,
    /// Paths granted `EXECUTE`.
    pub exec_paths: Vec<PathBuf>,
    /// Whether the ruleset handles the network access rights.
    ///
    /// Only possible from ABI 4. When true and [`SandboxConfig::allow_network`]
    /// is false, the ruleset handles `BIND_TCP`/`CONNECT_TCP` and adds no
    /// network rules, so both are denied.
    pub handle_network: bool,
}

/// Build the Landlock path plan for a config and ABI version.
#[must_use]
pub fn landlock_plan(config: &SandboxConfig, abi: u32) -> LandlockPlan {
    let mut read_paths = Vec::new();
    for path in LANDLOCK_SYSTEM_READ_PATHS {
        push_unique_path(&mut read_paths, PathBuf::from(path));
    }
    for path in &config.allowed_read_paths {
        push_unique_path(&mut read_paths, path.clone());
    }
    for path in &config.allowed_write_paths {
        // A path the child may write is also one it must be able to read.
        push_unique_path(&mut read_paths, path.clone());
    }
    for path in &config.additional_working_dirs {
        push_unique_path(&mut read_paths, path.clone());
    }
    // `/dev/null` is a write target for ordinary redirection (`2>/dev/null`);
    // `/dev` itself is only readable, so devices cannot be opened writable.
    push_unique_path(&mut read_paths, PathBuf::from("/dev/null"));

    let mut write_paths = Vec::new();
    for path in &config.allowed_write_paths {
        push_unique_path(&mut write_paths, path.clone());
    }
    for path in &config.additional_working_dirs {
        push_unique_path(&mut write_paths, path.clone());
    }
    push_unique_path(&mut write_paths, PathBuf::from("/dev/null"));

    let mut exec_paths = Vec::new();
    for path in LANDLOCK_SYSTEM_EXEC_PATHS {
        push_unique_path(&mut exec_paths, PathBuf::from(path));
    }
    for path in &config.allowed_exec_paths {
        push_unique_path(&mut exec_paths, path.clone());
    }

    LandlockPlan {
        abi,
        read_paths,
        write_paths,
        exec_paths,
        // Landlock's network rules arrived in ABI 4. Below that, the seccomp
        // table (installed alongside this fallback) is what denies the network.
        handle_network: abi >= 4 && !config.allow_network,
    }
}

fn push_unique_path(paths: &mut Vec<PathBuf>, path: PathBuf) {
    if !paths.contains(&path) {
        paths.push(path);
    }
}

/// The Landlock ABI version the kernel supports, or `None` when Landlock is
/// compiled out, disabled, or absent.
///
/// `landlock_create_ruleset(NULL, 0, LANDLOCK_CREATE_RULESET_VERSION)` returns
/// the ABI version without creating anything.
#[must_use]
#[cfg(target_os = "linux")]
pub fn landlock_abi_version() -> Option<u32> {
    const LANDLOCK_CREATE_RULESET_VERSION: u32 = 1;

    // SAFETY: the version query takes no attribute and no size; both are zero
    // by contract. A negative return is a failure (ENOSYS/EOPNOTSUPP/...).
    let ret = unsafe {
        libc::syscall(
            libc::SYS_landlock_create_ruleset,
            std::ptr::null::<u8>(),
            0usize,
            LANDLOCK_CREATE_RULESET_VERSION,
        )
    };
    if ret < 0 {
        None
    } else {
        u32::try_from(ret).ok()
    }
}

/// The Landlock ABI version — `None` outside Linux.
#[must_use]
#[cfg(not(target_os = "linux"))]
pub const fn landlock_abi_version() -> Option<u32> {
    None
}

/// Whether the kernel provides Landlock (ABI 1 or newer).
#[must_use]
#[cfg(target_os = "linux")]
pub fn landlock_available() -> bool {
    landlock_abi_version().is_some_and(|abi| abi >= 1)
}

/// Whether the kernel provides Landlock — always false outside Linux.
#[must_use]
#[cfg(not(target_os = "linux"))]
pub const fn landlock_available() -> bool {
    false
}

/// Whether an environment value explicitly switches Landlock off.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(super) fn landlock_disabled_by_env(value: Option<&str>) -> bool {
    matches!(value, Some("0" | "false" | "no"))
}

/// Whether Landlock is the filesystem backend in force.
///
/// It is the fallback used **when bubblewrap is not in force**: on a host
/// without `bwrap`, or with `CODAPE_BWRAP=0`. `CODAPE_LANDLOCK=0` (or
/// `false`/`no`) turns it off as well, which restores the old
/// seccomp-and-rlimits-only mode.
#[must_use]
#[cfg(target_os = "linux")]
pub fn landlock_in_force() -> bool {
    !crate::sandbox::bubblewrap_in_force()
        && landlock_available()
        && !landlock_disabled_by_env(std::env::var(LANDLOCK_ENV).ok().as_deref())
}

/// Whether Landlock is the filesystem backend in force — always false outside
/// Linux.
#[must_use]
#[cfg(not(target_os = "linux"))]
pub const fn landlock_in_force() -> bool {
    false
}

/// A Landlock ruleset built in the parent, for a child to install itself.
///
/// `SandboxHandle::prepare` on Linux builds a ruleset like this one and then
/// *also* installs the shell seccomp table. That table is written for shells
/// and rejects syscalls a WASM runtime needs, so a caller that wants path
/// confinement without the syscall allowlist — the WASM compiler helper — uses
/// this type directly:
///
/// 1. [`landlock_ruleset`] before spawning, with the paths the child may touch.
/// 2. Capture [`LandlockRuleset::raw_fd`] in a `pre_exec` closure and call
///    [`landlock_restrict`] there, before `execve`.
/// 3. Keep the value alive until the child has spawned; the descriptor is
///    close-on-exec, so it does not leak past the child's `execve`.
///
/// The ruleset is built from the same [`landlock_plan`] the shell fallback uses,
/// so the two paths confine the same way. Nothing here applies seccomp.
#[cfg(target_os = "linux")]
#[derive(Debug)]
pub struct LandlockRuleset {
    fd: std::os::fd::OwnedFd,
}

#[cfg(target_os = "linux")]
impl LandlockRuleset {
    /// The raw descriptor, for capture by a `pre_exec` closure.
    #[must_use]
    pub fn raw_fd(&self) -> std::os::fd::RawFd {
        use std::os::fd::AsRawFd;
        self.fd.as_raw_fd()
    }
}

/// Build a Landlock ruleset for `config`, or `None` when Landlock is absent or
/// the ruleset cannot be created.
///
/// A `None` return is a fallback, not a failure: the caller keeps whatever other
/// confinement it has (rlimits, the process-group kill) and says so.
#[cfg(target_os = "linux")]
#[must_use]
pub fn landlock_ruleset(config: &SandboxConfig) -> Option<LandlockRuleset> {
    let abi = landlock_abi_version()?;
    if abi < 1 {
        return None;
    }
    let plan = landlock_plan(config, abi);
    match crate::sandbox::linux::linux_impl::build_landlock_ruleset(&plan) {
        Ok(fd) => Some(LandlockRuleset { fd }),
        Err(error) => {
            tracing::warn!(
                %error,
                "landlock: could not build the ruleset; continuing without path confinement"
            );
            None
        }
    }
}

/// Install a ruleset built by [`landlock_ruleset`] in the calling process.
///
/// Only async-signal-safe calls (`prctl`, `landlock_restrict_self`), so it is
/// meant for a `pre_exec` closure: the child restricts itself after `fork` and
/// before `execve`, and the restriction is inherited by everything it runs.
///
/// # Errors
///
/// Returns the kernel's error when `no_new_privs` cannot be set or the ruleset
/// cannot be enforced.
#[cfg(target_os = "linux")]
pub fn landlock_restrict(ruleset_fd: std::os::fd::RawFd) -> std::io::Result<()> {
    crate::sandbox::linux::linux_impl::restrict_self(ruleset_fd)
}

// ─── Linux: cgroup v2 limits ────────────────────────────────────────────────

/// A live cgroup v2 group carrying a memory and/or process ceiling.
///
/// This is the reusable helper the shell tools and command hooks use, and the
/// one a WASM helper can use without borrowing policy from either:
///
/// 1. [`CgroupMemoryLimit::create`] before spawning, with the configured
///    memory ceiling (and a process ceiling).
/// 2. Spawn the child.
/// 3. [`CgroupMemoryLimit::attach`] its pid as soon as it exists.
/// 4. Keep the value alive until the child exits; dropping it removes the
///    group.
///
/// Creation is deliberately fallible. Most unprivileged sessions cannot create
/// groups in the systemd-managed tree, and a read-only `/sys/fs/cgroup` cannot
/// carry one at all. Callers **warn and fall back to `RLIMIT_AS`**, never
/// pretend the cgroup limit is in force. `CODAPE_CGROUP_ROOT` names a
/// writable delegated tree for containers and tests.
#[cfg(target_os = "linux")]
pub mod cgroup {
    use crate::sandbox::SandboxError;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};

    /// Environment override for the cgroup v2 tree to create groups under.
    pub const CGROUP_ROOT_ENV: &str = "CODAPE_CGROUP_ROOT";

    /// Default process ceiling for a limited child. A shell command that
    /// forks without bound is a resource hazard even when its memory is
    /// bounded.
    pub const DEFAULT_PIDS_MAX: u64 = 256;

    static NEXT_ID: AtomicU64 = AtomicU64::new(0);

    /// A live cgroup v2 group. Dropping it removes the directory (best effort).
    #[derive(Debug)]
    pub struct CgroupMemoryLimit {
        dir: PathBuf,
    }

    impl CgroupMemoryLimit {
        /// Create a group and write `memory.max` and/or `pids.max`.
        ///
        /// Tries the process's own cgroup first, then the cgroup v2 mount
        /// root. A candidate that is not writable, or whose parent has not
        /// delegated the needed controllers, is reported in the error the
        /// caller logs on the way to the rlimit-only fallback.
        ///
        /// # Errors
        ///
        /// Returns [`SandboxError::CgroupError`] when no candidate tree can be
        /// created or configured. The caller should warn and continue.
        pub fn create(
            memory_max_bytes: Option<u64>,
            pids_max: Option<u64>,
        ) -> Result<Self, SandboxError> {
            if memory_max_bytes.is_none() && pids_max.is_none() {
                return Err(SandboxError::CgroupError(
                    "no memory or process limit was configured".to_string(),
                ));
            }
            Self::create_group(memory_max_bytes, pids_max)
        }

        /// Create a group with no resource limits, purely to own a process
        /// tree so [`Self::kill`] can stop all of it at once.
        ///
        /// A process that calls `setsid()` leaves the process group a plain
        /// group kill signals; a cgroup is not escaped that way. This is how
        /// the plugin monitor supervisor keeps whole-tree ownership on Linux
        /// without imposing a resource ceiling a monitor did not ask for.
        ///
        /// # Errors
        ///
        /// As [`Self::create`].
        pub fn create_owning() -> Result<Self, SandboxError> {
            Self::create_group(None, None)
        }

        fn create_group(
            memory_max_bytes: Option<u64>,
            pids_max: Option<u64>,
        ) -> Result<Self, SandboxError> {
            let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
            let name = cgroup_name(std::process::id(), id);
            let mut reasons = Vec::new();

            for parent in candidate_parents() {
                if !parent.join("cgroup.controllers").is_file() {
                    reasons.push(format!("{} is not a cgroup v2 tree", parent.display()));
                    continue;
                }

                let dir = parent.join(&name);
                match std::fs::create_dir(&dir) {
                    Ok(()) => {}
                    Err(error) => {
                        reasons.push(format!("{}: {error}", dir.display()));
                        continue;
                    }
                }

                match configure(&dir, memory_max_bytes, pids_max) {
                    Ok(()) => return Ok(Self { dir }),
                    Err(error) => {
                        // Do not leave a half-configured group behind.
                        let _ = std::fs::remove_dir(&dir);
                        reasons.push(format!("{}: {error}", dir.display()));
                    }
                }
            }

            Err(SandboxError::CgroupError(format!(
                "no writable cgroup v2 tree with the needed controllers ({}); set {} to a \
                 delegated writable tree, or accept the RLIMIT_AS fallback",
                reasons.join("; "),
                CGROUP_ROOT_ENV
            )))
        }

        /// Add a spawned child to the group.
        ///
        /// # Errors
        ///
        /// Returns [`SandboxError::CgroupError`] when `cgroup.procs` cannot be
        /// written. The child is already running, so callers warn rather than
        /// treating this as a spawn failure.
        pub fn attach(&self, pid: u32) -> Result<(), SandboxError> {
            std::fs::write(self.dir.join("cgroup.procs"), pid.to_string()).map_err(|error| {
                SandboxError::CgroupError(format!(
                    "could not add pid {pid} to {}: {error}",
                    self.dir.display()
                ))
            })
        }

        /// The cgroup directory, for logging and tests.
        #[must_use]
        pub fn path(&self) -> &Path {
            &self.dir
        }

        /// `SIGKILL` every process in the group. Returns whether a kill was
        /// issued.
        ///
        /// `cgroup.kill` (Linux 5.14+) stops the whole group with a single
        /// write and is the preferred path. Older kernels fall back to
        /// signalling each pid in `cgroup.procs`: that reads a file, so it is
        /// not async-signal-safe in the strict sense, but it is bounded,
        /// allocation-light and spawns nothing — which is what a
        /// signal-handler/panic-hook caller needs.
        pub fn kill(&self) -> bool {
            if std::fs::write(self.dir.join("cgroup.kill"), "1").is_ok() {
                return true;
            }
            let Ok(procs) = std::fs::read_to_string(self.dir.join("cgroup.procs")) else {
                return false;
            };
            let mut issued = false;
            for line in procs.lines() {
                if let Ok(pid) = line.trim().parse::<libc::pid_t>() {
                    // SAFETY: signalling a pid read from this group's own
                    // `cgroup.procs`; a failure means it already exited.
                    unsafe { libc::kill(pid, libc::SIGKILL) };
                    issued = true;
                }
            }
            issued
        }
    }

    impl Drop for CgroupMemoryLimit {
        fn drop(&mut self) {
            if let Err(error) = std::fs::remove_dir(&self.dir) {
                tracing::debug!(
                    cgroup = %self.dir.display(),
                    %error,
                    "could not remove cgroup; a child may still be attached"
                );
            }
        }
    }

    /// The `0::<path>` line of a `/proc/self/cgroup` body.
    ///
    /// cgroup v2 has a single unified hierarchy, so the only relevant line is
    /// the one with an empty controller list.
    pub(in crate::sandbox) fn current_cgroup_from_proc(content: &str) -> Option<&str> {
        content.lines().find_map(|line| line.strip_prefix("0::"))
    }

    /// A group name that cannot collide with a concurrent process or group.
    pub(in crate::sandbox) fn cgroup_name(pid: u32, id: u64) -> String {
        format!("codape-{pid}-{id}")
    }

    /// Candidate parent directories, most specific first.
    fn candidate_parents() -> Vec<PathBuf> {
        if let Some(root) = std::env::var_os(CGROUP_ROOT_ENV) {
            return vec![PathBuf::from(root)];
        }

        let mount = Path::new("/sys/fs/cgroup");
        let mut parents = Vec::new();

        if let Ok(content) = std::fs::read_to_string("/proc/self/cgroup")
            && let Some(relative) = current_cgroup_from_proc(&content)
        {
            let path = if relative == "/" {
                mount.to_path_buf()
            } else {
                mount.join(relative.trim_start_matches('/'))
            };
            if path.exists() {
                parents.push(path);
            }
        }
        if !parents.iter().any(|path| path == mount) {
            parents.push(mount.to_path_buf());
        }
        parents
    }

    /// Turn on the controllers a child group needs, then write its limits.
    fn configure(
        dir: &Path,
        memory_max_bytes: Option<u64>,
        pids_max: Option<u64>,
    ) -> Result<(), std::io::Error> {
        let wanted: Vec<&str> = match (memory_max_bytes.is_some(), pids_max.is_some()) {
            (true, true) => vec!["memory", "pids"],
            (true, false) => vec!["memory"],
            (false, true) => vec!["pids"],
            (false, false) => Vec::new(),
        };

        // In cgroup v2 a controller exists in the child only when the parent
        // delegated it through `cgroup.subtree_control`. A non-delegated tree
        // makes this write fail; the caller falls back rather than pretending.
        let parent = dir
            .parent()
            .ok_or_else(|| std::io::Error::other("cgroup directory has no parent"))?;
        let enabled = std::fs::read_to_string(parent.join("cgroup.subtree_control"))
            .unwrap_or_default()
            .split_whitespace()
            .map(ToOwned::to_owned)
            .collect::<Vec<_>>();
        let mut additions = String::new();
        for controller in &wanted {
            if !enabled.iter().any(|name| name == controller) {
                additions.push('+');
                additions.push_str(controller);
                additions.push(' ');
            }
        }
        if !additions.is_empty() {
            std::fs::write(parent.join("cgroup.subtree_control"), additions.trim_end())?;
        }

        if let Some(bytes) = memory_max_bytes {
            std::fs::write(dir.join("memory.max"), bytes.to_string())?;
            // OOM-kill the whole group rather than whichever process is
            // first; best effort, the file is absent on older kernels.
            let _ = std::fs::write(dir.join("memory.oom.group"), "1");
        }
        if let Some(pids) = pids_max {
            std::fs::write(dir.join("pids.max"), pids.to_string())?;
        }
        Ok(())
    }
}

#[cfg(target_os = "linux")]
pub use cgroup::CgroupMemoryLimit;

// ─── Public Handle ──────────────────────────────────────────────────────────
