//! The Windows sandbox: an AppContainer plus Job Objects.

#[cfg(target_os = "windows")]
pub(in crate::sandbox) mod windows_impl {
    use crate::process_tree::{JobLimits, ProcessTree};
    use crate::sandbox::{SandboxConfig, SandboxError};
    use crate::sandbox_windows::{AppContainer, app_container_available};
    use std::os::windows::io::RawHandle;
    use std::os::windows::process::CommandExt;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};
    use windows_sys::Win32::Foundation::HANDLE;
    use windows_sys::Win32::System::Threading::{CREATE_SUSPENDED, TerminateProcess};

    /// Windows sandbox: an AppContainer for paths/network plus a Job Object for
    /// resource and UI limits.
    ///
    /// The AppContainer is optional only for the `limits_only` constructor,
    /// which exists for hook processes: the hooks engine creates its own child
    /// and cannot run the post-spawn token attach. A handle built by the normal
    /// [`Self::create`] always has a container; if one cannot be made, creation
    /// fails rather than silently degrading to limits-only.
    ///
    /// The Job Object is a [`ProcessTree`], so it is anonymous (not the shared
    /// named job this used to open) and carries
    /// `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`: **dropping the sandbox kills every
    /// process still in the job**, including descendants. Callers keep the
    /// handle alive for the child's lifetime.
    pub struct WindowsSandbox {
        job: ProcessTree,
        container: Option<AppContainer>,
        /// A private directory the container may write in, with a Low
        /// integrity label, exported to the child as `TEMP`/`TMP`/`TMPDIR`.
        ///
        /// The user's shared temp tree is deliberately not granted: lowering
        /// its label would let every Low-integrity process on the machine
        /// write there, and leaving its label alone means the container cannot
        /// write there at all.
        temp_dir: Option<PathBuf>,
    }

    // SAFETY: `job` is a kernel handle with no thread affinity, and
    // `AppContainer` is `Send + Sync` (its SID is immutable). Moving the
    // sandbox between threads does not alias anything.
    unsafe impl Send for WindowsSandbox {}
    // SAFETY: the Win32 calls used through `&self` (`post_spawn_raw`) take the
    // handle by value and are safe to call from any thread.
    unsafe impl Sync for WindowsSandbox {}

    impl WindowsSandbox {
        /// Create a fully confined child: AppContainer plus Job Object.
        pub fn create(mut config: SandboxConfig) -> Result<Self, SandboxError> {
            if !app_container_available() {
                return Err(SandboxError::IsolationUnavailable(
                    "AppContainer APIs are unavailable on this Windows installation; \
                     refusing to run under resource limits alone"
                        .into(),
                ));
            }
            // A shell needs somewhere to write temporary files. Give it a
            // private, Low-labelled directory rather than opening up the
            // user's shared temp tree.
            let temp_dir = create_private_temp_dir()?;
            if let Some(dir) = &temp_dir {
                config.allowed_write_paths.push(dir.clone());
                config.additional_working_dirs.push(dir.clone());
            }
            let container = match AppContainer::create(&config) {
                Ok(container) => container,
                Err(error) => {
                    if let Some(dir) = &temp_dir {
                        let _ = std::fs::remove_dir_all(dir);
                    }
                    return Err(error);
                }
            };
            Self::with_container(config, Some(container), temp_dir)
        }

        /// Create a handle that applies only the Job Object limits.
        ///
        /// There is deliberately no AppContainer here: a caller that cannot
        /// perform the post-spawn token attach must not be given a handle that
        /// pretends to confine paths. It exists for hooks, which still fail
        /// closed when they need a security boundary (see `hooks::sandbox`).
        pub fn create_limits_only(config: SandboxConfig) -> Result<Self, SandboxError> {
            Self::with_container(config, None, None)
        }

        fn with_container(
            config: SandboxConfig,
            container: Option<AppContainer>,
            temp_dir: Option<PathBuf>,
        ) -> Result<Self, SandboxError> {
            // One anonymous job per sandbox. It used to be the named
            // `CodapeSandboxJob`, which every handle in the process (and any
            // other process on the machine) shared: the last `SetInformation`
            // won, and terminating one sandbox killed every other one's child.
            let job = ProcessTree::create(JobLimits {
                max_cpu_seconds: config.max_cpu_seconds,
                max_memory_bytes: config.max_memory_bytes,
                kill_on_drop: true,
                ui_restrictions: true,
            })
            .map_err(|error| {
                SandboxError::CreationError(format!("CreateJobObject failed: {error}"))
            })?;

            Ok(Self {
                job,
                container,
                temp_dir,
            })
        }

        /// Ask `std::process::Command` to stop the child before its first
        /// instruction, so the AppContainer token can be attached.
        ///
        /// The signature is the common backend one: the Windows path cannot
        /// fail, but the other backends' `prepare` can and the caller handles
        /// one shape.
        #[allow(clippy::unnecessary_wraps)]
        pub fn prepare(&self, cmd: &mut std::process::Command) -> Result<(), SandboxError> {
            if self.container.is_some() {
                cmd.creation_flags(CREATE_SUSPENDED);
            }
            // Point the child at the writable temp directory. The inherited
            // values name the user's temp tree, which the container cannot
            // write in by design.
            if let Some(dir) = &self.temp_dir {
                cmd.env("TEMP", dir).env("TMP", dir).env("TMPDIR", dir);
            }
            Ok(())
        }

        /// Describe the container's access to `path`, for test failures.
        ///
        /// The Windows runtime job can only be debugged from its logs, so a
        /// failing confinement assertion includes this string: it separates a
        /// DACL that was never applied from a Low-integrity token blocked by a
        /// Medium-integrity label.
        /// Only the confinement tests call this, so it is compiled for them
        /// alone rather than shipping in a release build.
        #[cfg(test)]
        pub fn diagnose(&self, path: &std::path::Path) -> String {
            match &self.container {
                Some(container) => crate::sandbox_windows::diagnose_path(path, container.sid()),
                None => "no AppContainer (limits-only sandbox)".to_string(),
            }
        }

        /// Kill every process still in the sandbox's job.
        ///
        /// This is the tree kill `Drop` performs as well, exposed so a caller
        /// can stop a long-running child without waiting for its own teardown.
        pub fn terminate(&self) -> Result<(), SandboxError> {
            if self.job.terminate() {
                Ok(())
            } else {
                Err(SandboxError::CreationError(
                    "TerminateJobObject failed or the job was already empty".to_string(),
                ))
            }
        }

        pub fn post_spawn(&self, child: &std::process::Child) -> Result<(), SandboxError> {
            use std::os::windows::io::AsRawHandle;
            self.post_spawn_raw(child.as_raw_handle())
        }

        /// Attach the AppContainer token to a still-suspended child.
        ///
        /// A failure terminates the child: it was created suspended precisely
        /// so it could not run outside the container, and reporting the error
        /// while letting it run would defeat that.
        fn attach_container(&self, handle: HANDLE) -> Result<(), SandboxError> {
            let Some(container) = &self.container else {
                return Ok(());
            };
            if let Err(error) = container.restrict_suspended(handle) {
                unsafe { TerminateProcess(handle, 1) };
                return Err(error);
            }
            Ok(())
        }

        /// Resume a child whose token was replaced by [`Self::attach_container`].
        fn resume_child(&self, handle: HANDLE) -> Result<(), SandboxError> {
            if self.container.is_none() {
                return Ok(());
            }
            if let Err(error) = AppContainer::resume(handle) {
                unsafe { TerminateProcess(handle, 1) };
                return Err(error);
            }
            Ok(())
        }

        /// Finish setting up a spawned child: attach the AppContainer token,
        /// assign the Job Object, then resume.
        ///
        /// The child was created suspended by [`Self::prepare`]. Any failure
        /// before the resume terminates it — a child that ran even briefly
        /// outside the container would defeat the confinement, so this path is
        /// fail-closed. The job assignment stays after the token attach because
        /// once the token is replaced there is no need to touch the process as
        /// the user again.
        pub fn post_spawn_raw(&self, process: RawHandle) -> Result<(), SandboxError> {
            let handle = process as HANDLE;

            self.attach_container(handle)?;

            if let Err(error) = self.job.attach_raw(process) {
                let error = SandboxError::CreationError(format!(
                    "AssignProcessToJobObject failed: {error}"
                ));
                // A process still suspended never ran, so terminating it is
                // simply a refusal. A limits-only process is already running;
                // killing it would change the caller's semantics and the
                // caller reports the error either way.
                if self.container.is_some() {
                    unsafe { TerminateProcess(handle, 1) };
                }
                return Err(error);
            }

            self.resume_child(handle)?;
            Ok(())
        }
    }

    /// Create a unique private temp directory for one sandbox.
    fn create_private_temp_dir() -> Result<Option<PathBuf>, SandboxError> {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let base = std::env::var_os("LOCALAPPDATA")
            .map_or_else(std::env::temp_dir, PathBuf::from)
            .join("codape")
            .join("sandbox-tmp");
        let unique = format!(
            "{}-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |elapsed| elapsed.as_nanos())
        );
        let dir = base.join(unique);
        std::fs::create_dir_all(&dir).map_err(|error| {
            SandboxError::CreationError(format!(
                "could not create the sandbox temp directory {}: {error}",
                dir.display()
            ))
        })?;
        Ok(Some(dir))
    }

    impl Drop for WindowsSandbox {
        fn drop(&mut self) {
            // Kill the job first so nothing is still writing into the temp
            // directory while it is removed. `ProcessTree` would do this on
            // its own drop; doing it here just puts the order right.
            let _ = self.job.terminate();
            if let Some(dir) = self.temp_dir.take() {
                let _ = std::fs::remove_dir_all(dir);
            }
        }
    }
}
