//! The Linux sandbox: bubblewrap, landlock and seccomp, composed.

#[cfg(target_os = "linux")]
pub(in crate::sandbox) mod linux_impl {
    use crate::sandbox::{SandboxConfig, SandboxError};
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::process::CommandExt;
    use std::process::Command;
    use std::sync::Arc;

    // Landlock userspace ABI. `libc` exposes the syscall numbers but not these
    // structs or access bits, so they are declared here from
    // `include/uapi/linux/landlock.h`.
    const LANDLOCK_ACCESS_FS_EXECUTE: u64 = 1 << 0;
    const LANDLOCK_ACCESS_FS_WRITE_FILE: u64 = 1 << 1;
    const LANDLOCK_ACCESS_FS_READ_FILE: u64 = 1 << 2;
    const LANDLOCK_ACCESS_FS_READ_DIR: u64 = 1 << 3;
    const LANDLOCK_ACCESS_FS_REMOVE_DIR: u64 = 1 << 4;
    const LANDLOCK_ACCESS_FS_REMOVE_FILE: u64 = 1 << 5;
    const LANDLOCK_ACCESS_FS_MAKE_CHAR: u64 = 1 << 6;
    const LANDLOCK_ACCESS_FS_MAKE_DIR: u64 = 1 << 7;
    const LANDLOCK_ACCESS_FS_MAKE_REG: u64 = 1 << 8;
    const LANDLOCK_ACCESS_FS_MAKE_SOCK: u64 = 1 << 9;
    const LANDLOCK_ACCESS_FS_MAKE_FIFO: u64 = 1 << 10;
    const LANDLOCK_ACCESS_FS_MAKE_BLOCK: u64 = 1 << 11;
    const LANDLOCK_ACCESS_FS_MAKE_SYM: u64 = 1 << 12;
    const LANDLOCK_ACCESS_FS_REFER: u64 = 1 << 13;
    const LANDLOCK_ACCESS_FS_TRUNCATE: u64 = 1 << 14;

    const LANDLOCK_ACCESS_NET_BIND_TCP: u64 = 1 << 0;
    const LANDLOCK_ACCESS_NET_CONNECT_TCP: u64 = 1 << 1;

    const LANDLOCK_RULE_PATH_BENEATH: u32 = 1;
    const PR_SET_NO_NEW_PRIVS: libc::c_int = 38;

    #[repr(C)]
    struct LandlockRulesetAttr {
        handled_access_fs: u64,
        handled_access_net: u64,
    }

    #[repr(C)]
    struct LandlockPathBeneathAttr {
        allowed_access: u64,
        parent_fd: i32,
    }

    /// The filesystem rights this backend handles.
    ///
    /// Anything *not* listed here is unrestricted by Landlock, which is why
    /// `IOCTL_DEV` (ABI 5) is deliberately left out: confining it would break
    /// ordinary terminal handling unless every device path were granted.
    pub(in crate::sandbox) const fn handled_fs_access(abi: u32) -> u64 {
        let mut access = LANDLOCK_ACCESS_FS_EXECUTE
            | LANDLOCK_ACCESS_FS_WRITE_FILE
            | LANDLOCK_ACCESS_FS_READ_FILE
            | LANDLOCK_ACCESS_FS_READ_DIR
            | LANDLOCK_ACCESS_FS_REMOVE_DIR
            | LANDLOCK_ACCESS_FS_REMOVE_FILE
            | LANDLOCK_ACCESS_FS_MAKE_CHAR
            | LANDLOCK_ACCESS_FS_MAKE_DIR
            | LANDLOCK_ACCESS_FS_MAKE_REG
            | LANDLOCK_ACCESS_FS_MAKE_SOCK
            | LANDLOCK_ACCESS_FS_MAKE_FIFO
            | LANDLOCK_ACCESS_FS_MAKE_BLOCK
            | LANDLOCK_ACCESS_FS_MAKE_SYM;
        if abi >= 2 {
            access |= LANDLOCK_ACCESS_FS_REFER;
        }
        if abi >= 3 {
            access |= LANDLOCK_ACCESS_FS_TRUNCATE;
        }
        access
    }

    const fn read_access() -> u64 {
        LANDLOCK_ACCESS_FS_READ_FILE | LANDLOCK_ACCESS_FS_READ_DIR
    }

    /// Which family of rights a rule grants.
    #[derive(Clone, Copy)]
    pub(in crate::sandbox) enum AccessKind {
        Read,
        Write,
        Exec,
    }

    /// Rights applicable to a path of this type.
    ///
    /// A path-beneath rule on a **regular file** must not name directory-only
    /// rights (`READ_DIR`, `MAKE_*`, `REMOVE_*`, `REFER`): the kernel rejects
    /// such a rule with `EINVAL`. This matters for `/dev/null` and for any
    /// configured path that names a single binary.
    pub(in crate::sandbox) const fn access_for(kind: AccessKind, is_dir: bool, abi: u32) -> u64 {
        match (kind, is_dir) {
            (AccessKind::Read, true) => read_access(),
            (AccessKind::Read, false) => LANDLOCK_ACCESS_FS_READ_FILE,
            (AccessKind::Write, true) => write_access(abi),
            (AccessKind::Write, false) => {
                let mut access = LANDLOCK_ACCESS_FS_WRITE_FILE;
                if abi >= 3 {
                    access |= LANDLOCK_ACCESS_FS_TRUNCATE;
                }
                access
            }
            (AccessKind::Exec, _) => exec_access(),
        }
    }

    pub(in crate::sandbox) const fn write_access(abi: u32) -> u64 {
        let mut access = LANDLOCK_ACCESS_FS_WRITE_FILE
            | LANDLOCK_ACCESS_FS_REMOVE_DIR
            | LANDLOCK_ACCESS_FS_REMOVE_FILE
            | LANDLOCK_ACCESS_FS_MAKE_CHAR
            | LANDLOCK_ACCESS_FS_MAKE_DIR
            | LANDLOCK_ACCESS_FS_MAKE_REG
            | LANDLOCK_ACCESS_FS_MAKE_SOCK
            | LANDLOCK_ACCESS_FS_MAKE_FIFO
            | LANDLOCK_ACCESS_FS_MAKE_BLOCK
            | LANDLOCK_ACCESS_FS_MAKE_SYM;
        // `REFER` is what permits rename/link across directories; without it
        // in the write set, `mv` inside the workspace fails. It only exists
        // from ABI 2.
        if abi >= 2 {
            access |= LANDLOCK_ACCESS_FS_REFER;
        }
        // `TRUNCATE` is separate from `WRITE_FILE` from ABI 3; granting it
        // with the write paths keeps `> existing-file` working.
        if abi >= 3 {
            access |= LANDLOCK_ACCESS_FS_TRUNCATE;
        }
        access
    }

    const fn exec_access() -> u64 {
        LANDLOCK_ACCESS_FS_EXECUTE
    }

    /// Build a ruleset in the parent. The returned descriptor is inherited by
    /// the child, which calls `landlock_restrict_self` before exec.
    ///
    /// Rules are attached to inodes when added, so the path descriptors can be
    /// closed as soon as each rule is in place. A path that cannot be opened is
    /// skipped with a warning: a policy path that does not exist yet has no
    /// inode to grant, exactly as `bwrap` cannot bind a missing source.
    pub(in crate::sandbox) fn build_landlock_ruleset(
        plan: &crate::sandbox::LandlockPlan,
    ) -> Result<OwnedFd, std::io::Error> {
        let handled_access_net = if plan.handle_network {
            LANDLOCK_ACCESS_NET_BIND_TCP | LANDLOCK_ACCESS_NET_CONNECT_TCP
        } else {
            0
        };
        let attr = LandlockRulesetAttr {
            handled_access_fs: handled_fs_access(plan.abi),
            handled_access_net,
        };
        // Kernels before ABI 4 know only the first 8 bytes; passing zeroes in
        // the tail is explicitly allowed, but staying at the known size is
        // simpler and equally correct.
        let attr_size = if plan.abi >= 4 {
            std::mem::size_of::<LandlockRulesetAttr>()
        } else {
            std::mem::size_of::<u64>()
        };

        // SAFETY: `attr` is a valid pointer to `attr_size` initialized bytes;
        // flags are zero for a normal creation.
        let ret = unsafe {
            libc::syscall(
                libc::SYS_landlock_create_ruleset,
                &raw const attr,
                attr_size,
                0u32,
            )
        };
        if ret < 0 {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: a non-negative return from landlock_create_ruleset is a new
        // owned file descriptor.
        let ruleset_fd = i32::try_from(ret)
            .map_err(|_| std::io::Error::other("ruleset descriptor out of range"))?;
        // SAFETY: landlock_create_ruleset returned an owned descriptor.
        let ruleset = unsafe { OwnedFd::from_raw_fd(ruleset_fd) };
        set_cloexec(ruleset.as_raw_fd());

        for (paths, kind) in [
            (&plan.read_paths, AccessKind::Read),
            (&plan.write_paths, AccessKind::Write),
            (&plan.exec_paths, AccessKind::Exec),
        ] {
            for path in paths {
                let is_dir = match std::fs::metadata(path) {
                    Ok(metadata) => metadata.is_dir(),
                    Err(error) => {
                        tracing::warn!(
                            path = %path.display(),
                            %error,
                            "landlock: skipping a path whose type cannot be determined"
                        );
                        continue;
                    }
                };
                let allowed_access = access_for(kind, is_dir, plan.abi);

                let Ok(c_path) = std::ffi::CString::new(path.as_os_str().as_bytes()) else {
                    tracing::warn!(path = %path.display(), "landlock: path contains a NUL byte");
                    continue;
                };
                // SAFETY: `c_path` is NUL-terminated; the flags are read-only.
                let path_fd =
                    unsafe { libc::open(c_path.as_ptr(), libc::O_PATH | libc::O_CLOEXEC) };
                if path_fd < 0 {
                    let error = std::io::Error::last_os_error();
                    tracing::warn!(
                        path = %path.display(),
                        %error,
                        "landlock: skipping a path that cannot be opened"
                    );
                    continue;
                }

                let rule = LandlockPathBeneathAttr {
                    allowed_access,
                    parent_fd: path_fd,
                };
                // SAFETY: `rule` is a valid path-beneath rule and `path_fd`
                // stays open until the rule has been added.
                let added = unsafe {
                    libc::syscall(
                        libc::SYS_landlock_add_rule,
                        ruleset.as_raw_fd(),
                        libc::c_ulong::from(LANDLOCK_RULE_PATH_BENEATH),
                        &raw const rule,
                        0u32,
                    )
                };
                let error = std::io::Error::last_os_error();
                // SAFETY: `path_fd` was opened above and is owned here.
                unsafe { libc::close(path_fd) };
                if added < 0 {
                    return Err(error);
                }
            }
        }

        Ok(ruleset)
    }

    fn set_cloexec(fd: i32) {
        // SAFETY: fcntl only reads the descriptor and the argument.
        unsafe {
            libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
        }
    }

    /// Enter the ruleset in the calling (child) process.
    pub(in crate::sandbox) fn restrict_self(ruleset: i32) -> Result<(), std::io::Error> {
        // Landlock requires no_new_privs before it will restrict a process.
        // SAFETY: prctl with this option has no pointer arguments.
        let ret = unsafe { libc::prctl(PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) };
        if ret != 0 {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: `ruleset` is the descriptor built above and still open here.
        let ret = unsafe { libc::syscall(libc::SYS_landlock_restrict_self, ruleset, 0u32) };
        if ret != 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(())
    }

    /// Linux sandbox using bubblewrap or Landlock, plus seccomp + rlimits.
    pub struct LinuxSandbox {
        config: SandboxConfig,
        /// Whether commands are wrapped in `bubblewrap`.
        ///
        /// Decided once, at creation: both the warning and whether the syscall
        /// filter may be installed depend on it.
        use_bwrap: bool,
        /// Whether the Landlock fallback is in force.
        use_landlock: bool,
        /// The cgroup carrying this child's memory/pids limits, if one could
        /// be created. A failure to create one is logged and falls back to
        /// `RLIMIT_AS` rather than silently claiming a cgroup limit.
        cgroup: Option<crate::sandbox::CgroupMemoryLimit>,
    }

    impl LinuxSandbox {
        // On Linux every setup step falls back rather than failing; the
        // `Result` matches the other platform backends.
        #[allow(clippy::unnecessary_wraps)]
        pub fn create(config: SandboxConfig) -> Result<Self, SandboxError> {
            let use_bwrap = crate::sandbox::bubblewrap_in_force();
            let use_landlock = crate::sandbox::landlock_in_force();
            let abi = crate::sandbox::landlock_abi_version().unwrap_or(0);

            // Say plainly what this sandbox is, in each case, because they
            // confine very different things.
            if use_bwrap {
                tracing::info!(
                    "sandbox: filesystem isolation is enforced by bubblewrap — the root is \
                     read-only, the configured paths are writable, and network access is {}",
                    if config.allow_network {
                        "allowed"
                    } else {
                        "denied by a network namespace"
                    }
                );
            } else if use_landlock {
                tracing::info!(
                    abi,
                    "sandbox: filesystem isolation is enforced by Landlock — path-beneath rules \
                     grant read, write and execute only beneath the configured paths; reads of \
                     system roots stay allowed so the loader can start; network access is {}",
                    if config.allow_network {
                        "allowed (no network rules are added)"
                    } else if abi >= 4 {
                        "denied by Landlock network rules"
                    } else {
                        "denied by the seccomp syscall table"
                    }
                );
            } else if crate::sandbox::bubblewrap_available() {
                tracing::warn!(
                    "sandbox: filesystem isolation is NOT enforced on Linux — bubblewrap is \
                     installed but switched off by {}, and the Landlock fallback is unavailable \
                     or switched off; seccomp syscall filtering and rlimits are the only \
                     restrictions in force",
                    crate::sandbox::BWRAP_ENV
                );
            } else {
                tracing::warn!(
                    "sandbox: filesystem isolation is NOT enforced on Linux — bubblewrap (bwrap) \
                     is not installed and the kernel does not provide (or {} switched off) \
                     Landlock; seccomp syscall filtering and rlimits are the only restrictions \
                     in force",
                    crate::sandbox::LANDLOCK_ENV
                );
            }

            // The cgroup is created before the spawn so the child can be
            // attached the moment it exists. If the tree is not delegated or
            // is read-only, say so and keep the rlimit.
            let cgroup = config.max_memory_bytes.and_then(|bytes| {
                match crate::sandbox::CgroupMemoryLimit::create(
                    Some(bytes),
                    Some(crate::sandbox::landlock::cgroup::DEFAULT_PIDS_MAX),
                ) {
                    Ok(cgroup) => {
                        tracing::debug!(
                            cgroup = %cgroup.path().display(),
                            memory_bytes = bytes,
                            "sandbox: cgroup v2 memory limit prepared"
                        );
                        Some(cgroup)
                    }
                    Err(error) => {
                        tracing::warn!(
                            %error,
                            memory_bytes = bytes,
                            "sandbox: cgroup v2 memory limit unavailable; the child falls back \
                             to RLIMIT_AS, which does not bound every mapping"
                        );
                        None
                    }
                }
            });

            Ok(Self {
                config,
                use_bwrap,
                use_landlock,
                cgroup,
            })
        }

        pub fn prepare(&self, cmd: &mut Command) -> Result<(), SandboxError> {
            let config = self.config.clone();
            let use_bwrap = self.use_bwrap;

            // Build the Landlock ruleset in the parent: adding rules opens
            // paths and allocates, neither of which belongs between fork and
            // exec. The child only has to enter the inherited ruleset.
            let ruleset = if self.use_landlock {
                let abi = crate::sandbox::landlock_abi_version().unwrap_or(0);
                let plan = crate::sandbox::landlock_plan(&config, abi);
                Some(Arc::new(build_landlock_ruleset(&plan).map_err(
                    |error| SandboxError::CreationError(format!("landlock ruleset: {error}")),
                )?))
            } else {
                None
            };

            let apply = move || -> Result<(), std::io::Error> {
                Self::apply_rlimits(&config)?;
                if let Some(ruleset) = &ruleset {
                    restrict_self(ruleset.as_raw_fd())?;
                    // The descriptor is CLOEXEC, but close it explicitly so a
                    // failing exec cannot leave it behind.
                    // SAFETY: the descriptor is owned by `ruleset` and this is
                    // its last use in the child.
                    unsafe { libc::close(ruleset.as_raw_fd()) };
                }
                // The syscall allowlist is not installed when bubblewrap wraps
                // the command: the filter would be inherited by the wrapper
                // itself, and mounting, unsharing and pivoting a root are
                // exactly the syscalls an allowlist for a shell refuses. What
                // the filter buys when it is in force — no network syscalls —
                // bubblewrap provides with a network namespace instead.
                //
                // With Landlock in force the seccomp table is still installed;
                // it is built and entered after the ruleset, so the Landlock
                // setup syscalls are not filtered.
                if !use_bwrap {
                    Self::apply_seccomp(config.allow_network)?;
                }
                Ok(())
            };
            // SAFETY: pre_exec runs in the child process before exec().
            // The closure captures only `config` (Clone) and an `Arc` holding
            // a ruleset descriptor; it references no parent-process state that
            // would be invalid after fork.
            unsafe { cmd.pre_exec(apply) };
            Ok(())
        }

        /// The `bwrap` invocation that confines a command, when it is in force.
        pub fn exec_command(&self) -> Option<(&'static str, Vec<String>)> {
            if !self.use_bwrap {
                return None;
            }
            crate::sandbox::bubblewrap_program(&self.config)
        }

        pub fn post_spawn(&self, child: &std::process::Child) -> Result<(), SandboxError> {
            self.post_spawn_pid(child.id())
        }

        /// Attach a spawned child to the memory cgroup, when one exists.
        pub fn post_spawn_pid(&self, pid: u32) -> Result<(), SandboxError> {
            self.cgroup
                .as_ref()
                .map_or(Ok(()), |cgroup| cgroup.attach(pid))
        }

        // ─── rlimits ─────────────────────────────────────────────────────────

        fn apply_rlimits(config: &SandboxConfig) -> Result<(), std::io::Error> {
            use libc::{RLIMIT_AS, RLIMIT_CPU, RLIMIT_NOFILE, prlimit, rlimit};

            if let Some(max_files) = config.max_open_files {
                let rl = rlimit {
                    rlim_cur: max_files,
                    rlim_max: max_files,
                };
                let ret = unsafe { prlimit(0, RLIMIT_NOFILE, &raw const rl, std::ptr::null_mut()) };
                if ret != 0 {
                    return Err(std::io::Error::last_os_error());
                }
            }

            if let Some(max_mem) = config.max_memory_bytes {
                let rl = rlimit {
                    rlim_cur: max_mem,
                    rlim_max: max_mem,
                };
                let ret = unsafe { prlimit(0, RLIMIT_AS, &raw const rl, std::ptr::null_mut()) };
                if ret != 0 {
                    return Err(std::io::Error::last_os_error());
                }
            }

            if let Some(max_cpu) = config.max_cpu_seconds {
                let rl = rlimit {
                    rlim_cur: max_cpu,
                    rlim_max: max_cpu,
                };
                let ret = unsafe { prlimit(0, RLIMIT_CPU, &raw const rl, std::ptr::null_mut()) };
                if ret != 0 {
                    return Err(std::io::Error::last_os_error());
                }
            }

            Ok(())
        }

        // ─── seccomp BPF ─────────────────────────────────────────────────────

        fn apply_seccomp(allow_network: bool) -> Result<(), std::io::Error> {
            // Raw constants — libc may not expose all of these.
            const PR_SET_NO_NEW_PRIVS: libc::c_int = 38;
            const PR_SET_SECCOMP: libc::c_int = 22;
            const SECCOMP_MODE_FILTER: libc::c_int = 2;
            const SECCOMP_RET_ALLOW: u32 = 0x7FFF_0000;
            const SECCOMP_RET_ERRNO: u32 = 0x0005_0000;
            const SECCOMP_RET_KILL: u32 = 0x0000_0000;

            const BPF_LD: u16 = 0x00;
            const BPF_W: u16 = 0x00;
            const BPF_ABS: u16 = 0x20;
            const BPF_JMP: u16 = 0x05;
            const BPF_JEQ: u16 = 0x10;
            const BPF_K: u16 = 0x00;
            const BPF_RET: u16 = 0x06;

            #[repr(C)]
            struct sock_filter {
                code: u16,
                jt: u8,
                jf: u8,
                k: u32,
            }

            #[repr(C)]
            struct sock_fprog {
                len: u16,
                filter: *const sock_filter,
            }

            // The arch token and syscall numbers are target-specific and live
            // in `seccomp_arch`; using another architecture's table kills every
            // wrapped process at its first syscall.
            const ALLOWED: &[i64] = crate::sandbox::seccomp_arch::ALLOWED;

            // The vector is filled in two places — the arch prologue before
            // the syscall list is built, and the syscall pairs after it — so
            // start it with the prologue.
            let mut filter: Vec<sock_filter> = vec![
                // Load `seccomp_data.arch`, which is at offset **4** — the
                // struct is `{ nr: i32, arch: u32, ip: u64, args: [u64; 6] }`.
                // The two offsets used to be the other way round, so the
                // filter compared the syscall *number* against the
                // architecture token, never matched, and killed every process
                // at its first syscall.
                sock_filter {
                    code: BPF_LD + BPF_W + BPF_ABS,
                    jt: 0,
                    jf: 0,
                    k: 4,
                },
                // If the arch matches, skip the kill; otherwise fall through
                // to it. `jt`/`jf` are offsets from the *next* instruction,
                // so matching has to jump over the kill.
                sock_filter {
                    code: BPF_JMP + BPF_JEQ + BPF_K,
                    jt: 1,
                    jf: 0,
                    k: crate::sandbox::seccomp_arch::AUDIT_ARCH,
                },
                sock_filter {
                    code: BPF_RET + BPF_K,
                    jt: 0,
                    jf: 0,
                    k: SECCOMP_RET_KILL,
                },
                // Load `seccomp_data.nr`, the syscall number, at offset 0.
                sock_filter {
                    code: BPF_LD + BPF_W + BPF_ABS,
                    jt: 0,
                    jf: 0,
                    k: 0,
                },
            ];

            // Network syscalls are absent from the base list, and the default
            // action is to kill — so without this the sandbox would block
            // network even when the config allows it.
            let mut allowed: Vec<i64> = ALLOWED.to_vec();
            if allow_network {
                allowed.extend_from_slice(crate::sandbox::seccomp_arch::NETWORK);
            }

            // one JEQ + RET_ALLOW pair per allowed syscall
            for &nr in &allowed {
                filter.push(sock_filter {
                    code: BPF_JMP + BPF_JEQ + BPF_K,
                    jt: 0,
                    jf: 1,
                    k: u32::try_from(nr).unwrap_or(u32::MAX),
                });
                filter.push(sock_filter {
                    code: BPF_RET + BPF_K,
                    jt: 0,
                    jf: 0,
                    k: SECCOMP_RET_ALLOW,
                });
            }

            // Default deny — with `EPERM`, not `KILL`.
            //
            // A 159-syscall allowlist cannot anticipate everything a real
            // program calls: glibc picks up new syscalls (`rseq`, for one) and
            // the list goes stale. With a kill default, any syscall nobody
            // listed takes the whole process down with SIGSYS — which is
            // exactly what happened to `true` the first time this ran on a
            // Linux kernel. A sandbox should refuse the call, not murder the
            // process it was asked to confine; network syscalls are still
            // absent from the allowlist when the network is denied, so they
            // fail with the same `EPERM` either way.
            filter.push(sock_filter {
                code: BPF_RET + BPF_K,
                jt: 0,
                jf: 0,
                k: SECCOMP_RET_ERRNO | (libc::EPERM as u32 & 0xffff),
            });

            let prog = sock_fprog {
                len: u16::try_from(filter.len()).expect("seccomp filter length fits in u16"),
                filter: filter.as_ptr(),
            };

            // Disable privilege escalation
            let ret = unsafe { libc::prctl(PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) };
            if ret != 0 {
                return Err(std::io::Error::last_os_error());
            }

            // Install BPF filter
            let ret = unsafe {
                libc::prctl(
                    PR_SET_SECCOMP,
                    SECCOMP_MODE_FILTER as libc::c_ulong,
                    (&raw const prog) as libc::c_ulong,
                    0,
                    0,
                )
            };
            if ret != 0 {
                return Err(std::io::Error::last_os_error());
            }

            Ok(())
        }
    }
}
