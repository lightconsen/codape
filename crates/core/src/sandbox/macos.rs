//! The macOS sandbox: `sandbox-exec` with a generated profile.

pub(in crate::sandbox) mod macos_impl {
    use crate::sandbox::{MemoryWatchdog, SandboxConfig, SandboxError, darwin};
    use std::fs;
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;
    use std::sync::Mutex;

    /// macOS sandbox using sandbox-exec.
    pub struct MacOsSandbox {
        config: SandboxConfig,
        profile_path: Option<PathBuf>,
        /// The physical-footprint watchdog for the child this handle prepared.
        ///
        /// `prepare` takes `&self` (the trait is shared with the other
        /// backends), so the handle is behind a mutex. It is `None` until
        /// `prepare` runs and is replaced if a caller prepares more than one
        /// command; `Drop` stops whichever thread is running.
        watchdog: Mutex<Option<MemoryWatchdog>>,
    }

    impl MacOsSandbox {
        // On Linux every setup step falls back rather than failing; the
        // `Result` matches the other platform backends.
        #[allow(clippy::unnecessary_wraps)]
        pub fn create(config: SandboxConfig) -> Result<Self, SandboxError> {
            let mut sandbox = Self {
                config,
                profile_path: None,
                watchdog: Mutex::new(None),
            };
            let profile = sandbox.generate_profile();
            let thread_id = format!("{:?}", std::thread::current().id());
            let profile_path = std::env::temp_dir().join(format!(
                "codape_sandbox_{}_{}.sb",
                std::process::id(),
                thread_id
            ));

            fs::write(&profile_path, &profile).map_err(|e| {
                SandboxError::CreationError(format!("failed to write sandbox profile: {e}"))
            })?;

            if let Err(e) = fs::set_permissions(&profile_path, fs::Permissions::from_mode(0o400)) {
                tracing::warn!("failed to set profile permissions: {e}");
            }

            sandbox.profile_path = Some(profile_path);
            tracing::debug!("macOS sandbox profile: {:?}", sandbox.profile_path);
            Ok(sandbox)
        }

        #[must_use]
        pub fn exec_command(&self) -> (&str, Vec<String>) {
            let profile = self
                .profile_path
                .as_ref()
                .map(|p| p.to_string_lossy().to_string())
                .unwrap_or_default();
            ("sandbox-exec", vec!["-f".to_string(), profile])
        }

        /// Install the memory ceiling, if one is configured.
        ///
        /// Two layers. The `pre_exec` closure installs the best-effort
        /// `RLIMIT_DATA` ceiling: modern Darwin rejects it with `EINVAL`, and
        /// the rejection is deliberately ignored rather than failing the
        /// spawn. Because that rejection is the common case, a real hard cap is
        /// provided by [`MemoryWatchdog`]: the same `pre_exec` writes the
        /// child's pid down a close-on-exec pipe, and a supervisor thread
        /// `SIGKILL`s the child once its physical footprint passes the ceiling.
        /// The watchdog is stored on this handle, so it stops when the handle
        /// (and therefore the child) is dropped.
        ///
        /// Where the kernel *does* honour `RLIMIT_DATA` the child never reaches
        /// the watchdog's threshold, so the two layers do not conflict.
        // The result is always `Ok`: Darwin's rejection of the limit is
        // deliberately ignored. The signature matches the other backends.
        #[allow(clippy::unnecessary_wraps)]
        pub fn prepare(&self, cmd: &mut std::process::Command) -> Result<(), SandboxError> {
            use std::os::unix::process::CommandExt;

            let Some(bytes) = self.config.max_memory_bytes else {
                return Ok(());
            };

            // A fresh watchdog replaces any previous one; the old thread stops
            // on drop, before the new child exists. The guard is released
            // immediately rather than held across the setup below.
            *self
                .watchdog
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = None;

            let Some((read_fd, write_fd)) = darwin::memory_watchdog::watchdog_pipe() else {
                // No pipe: keep only the best-effort rlimit layer rather than
                // failing a spawn the caller can still make.
                // SAFETY: as below; only `setrlimit` runs in the child.
                unsafe {
                    cmd.pre_exec(move || {
                        let _ = crate::sandbox::apply_darwin_memory_limit(bytes);
                        Ok(())
                    });
                }
                return Ok(());
            };

            // The write end is moved into the closure so it stays open until
            // the `Command` drops the closure after `spawn`; the child writes
            // its pid there from `pre_exec`.
            // SAFETY: `pre_exec` runs in the child between fork and exec. The
            // closure calls only `setrlimit`, `getpid` and `write`, which are
            // async-signal-safe, and it touches no shared state.
            unsafe {
                cmd.pre_exec(move || {
                    let _ = crate::sandbox::apply_darwin_memory_limit(bytes);
                    let pid = libc::getpid();
                    let buf = pid.to_ne_bytes();
                    let fd = write_fd.as_raw_fd();
                    let mut written = 0;
                    while written < buf.len() {
                        let n =
                            libc::write(fd, buf[written..].as_ptr().cast(), buf.len() - written);
                        if n <= 0 {
                            break;
                        }
                        written += usize::try_from(n).unwrap_or(0);
                    }
                    Ok(())
                });
            }

            *self
                .watchdog
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) =
                Some(MemoryWatchdog::spawn(read_fd, bytes));
            Ok(())
        }

        // No-op on macOS; the signature matches the other backends.
        #[allow(clippy::unused_self, clippy::unnecessary_wraps)]
        pub const fn post_spawn(&self, _child: &std::process::Child) -> Result<(), SandboxError> {
            Ok(())
        }

        // No-op on macOS; the signature matches the other backends.
        #[allow(clippy::unused_self, clippy::unnecessary_wraps)]
        pub const fn post_spawn_pid(&self, _pid: u32) -> Result<(), SandboxError> {
            Ok(())
        }

        /// Generate a sandbox-exec profile string.
        pub fn generate_profile(&self) -> String {
            use std::fmt::Write;
            let mut profile = String::from("(version 1)\n\n(deny default)\n\n");

            // Core IPC / system lookups. The blanket `(allow mach-lookup)`
            // this replaced was a sandbox exit: `open` and `osascript` run
            // programs through LaunchServices / Apple Events, and the
            // spawned process is owned by launchd, outside every restriction
            // this profile writes. The allowlist covers the lookups a
            // normal shell needs (logging, DNS-adjacent config, directory
            // lookups); the launchers are named and denied.
            profile.push_str("(allow mach-lookup (global-name \"com.apple.system.logger\"))\n");
            profile.push_str(
                "(allow mach-lookup (global-name \"com.apple.SystemConfiguration.configd\"))\n",
            );
            profile.push_str(
                "(allow mach-lookup (global-name \"com.apple.system.opendirectoryd-membership\"))\n",
            );
            profile.push_str(
                "(deny mach-lookup (global-name \"com.apple.coreservices.launchservicesd\"))\n",
            );
            profile.push_str("(deny mach-lookup (global-name \"com.apple.lsd.*\"))\n");
            profile.push_str("(deny mach-lookup (global-name \"com.apple.appleevents\"))\n");
            profile.push_str("(allow ipc-posix-shm)\n");
            profile.push_str("(allow signal (target same-sandbox))\n");
            profile.push_str("(allow sysctl-read)\n\n");

            // Reading file *contents* is confined below. Two allowances keep
            // that confinement from being fatal to every process: the root
            // directory itself, which the loader reads before anything else,
            // and metadata everywhere, so `stat` on a path still answers
            // without disclosing what is in the file.
            profile.push_str("(allow file-read-metadata)\n");
            profile.push_str("(allow file-read* (literal \"/\"))\n");
            profile.push_str("(allow process-fork)\n");
            profile.push_str("(allow process-exec-interpreter)\n\n");

            // Allow executing common system shells and utilities
            let system_exec_paths = [
                "/bin/sh",
                "/bin/bash",
                "/usr/bin/sh",
                "/usr/bin/bash",
                "/usr/bin/env",
            ];
            for path in &system_exec_paths {
                let _ = writeln!(profile, "(allow process-exec (literal \"{path}\"))");
            }
            profile.push('\n');

            // System roots the shell, its loader and the tools it runs need in
            // order to start at all. Everything outside these and the paths
            // below is unreadable; a child cannot read a file just because it
            // can name it. `/private/var/select/sh` is where the system's `sh`
            // looks up which shell to hand off to.
            let system_read_paths = [
                "/usr",
                "/bin",
                "/sbin",
                "/System",
                "/Library",
                "/private/etc",
                "/private/var/db",
                "/private/var/select",
                "/dev",
            ];
            profile.push_str("(allow file-read*\n");
            for path in &system_read_paths {
                let _ = writeln!(profile, "  (subpath \"{path}\")");
            }
            for path in &self.config.allowed_read_paths {
                let p = path.to_string_lossy();
                let _ = writeln!(profile, "  (subpath \"{p}\")");
            }
            profile.push_str(")\n\n");

            for path in &self.config.allowed_write_paths {
                let p = path.to_string_lossy();
                let _ = writeln!(profile, "(allow file-write* (subpath \"{p}\"))");
            }

            for dir in &self.config.additional_working_dirs {
                let d = dir.to_string_lossy();
                let _ = writeln!(profile, "(allow file-read* file-write* (subpath \"{d}\"))");
            }

            // `subpath` rather than `literal`: a configured exec path is
            // normally a directory such as `/usr/bin`, and `literal` on a
            // directory matches the directory itself and nothing inside it —
            // which silently allowed no program at all. `subpath` also matches
            // the path itself, so it is correct for a single binary too.
            for path in &self.config.allowed_exec_paths {
                let p = path.to_string_lossy();
                let _ = writeln!(profile, "(allow process-exec (subpath \"{p}\"))");
            }

            if self.config.allow_network {
                profile.push_str("(allow network*)\n");
            } else {
                profile.push_str("(deny network*)\n");
            }

            profile.push_str("(allow file-read-data (literal \"/dev/zero\"))\n");
            profile.push_str("(allow file-read-data (literal \"/dev/random\"))\n");
            profile.push_str("(allow file-read-data (literal \"/dev/urandom\"))\n");
            profile.push_str("(allow file-write-data (literal \"/dev/null\"))\n");

            profile
        }
    }

    impl Drop for MacOsSandbox {
        fn drop(&mut self) {
            if let Some(ref path) = self.profile_path {
                let _ = fs::remove_file(path);
            }
        }
    }
}
