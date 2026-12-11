//! The memory cap on macOS: `setrlimit` plus the watchdog that turns a
//! kernel kill into a message.
//!
//! `setrlimit` alone is not enough. A child that allocates past the cap is
//! killed by the kernel, which a harness reports as a signal rather than an
//! out-of-memory; the watchdog is what names the cause.

#[cfg(unix)]
use super::{RlimitResource, memory_limit_resource};

/// Apply `cur`/`max` to `resource`, returning the kernel's errno on rejection.
///
/// Split out from [`attempt_memory_limit`] so a test can force a rejection
/// (`cur > max`) and observe the error without changing the calling process's
/// real limits.
#[cfg(unix)]
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(super) fn try_setrlimit(
    resource: RlimitResource,
    cur: libc::rlim_t,
    max: libc::rlim_t,
) -> Result<(), i32> {
    let limit = libc::rlimit {
        rlim_cur: cur,
        rlim_max: max,
    };
    // SAFETY: setrlimit only reads the struct passed to it and either installs
    // the limit or fails without changing the process.
    if unsafe { libc::setrlimit(resource, &raw const limit) } == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error()
            .raw_os_error()
            .unwrap_or_default())
    }
}

/// Attempt to install `bytes` as both the soft and hard memory ceiling.
///
/// Returns the kernel's errno when it refuses, so a rejection is observable
/// instead of being silently folded into the caller's state. A rejection is
/// not an error for spawning; see [`apply_darwin_memory_limit`].
#[cfg(unix)]
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(super) fn attempt_memory_limit(darwin: bool, bytes: u64) -> Result<(), i32> {
    let value = bytes as libc::rlim_t;
    try_setrlimit(memory_limit_resource(darwin), value, value)
}

/// Try to install a Darwin memory ceiling in the **calling** process.
///
/// macOS rejects `RLIMIT_AS` and does not enforce `RLIMIT_RSS`, so
/// `RLIMIT_DATA` is the only memory-shaped limit worth attempting. It is
/// best-effort by design: modern Darwin (Monterey and later, including Sonoma
/// and the macOS 15 line) returns `EINVAL` for every useful finite value, just
/// as it does for `RLIMIT_AS`. The call therefore reports whether the kernel
/// accepted the limit (via `attempt_memory_limit`) instead of turning an
/// unsupported limit into a spawn failure. Callers install it from `pre_exec`,
/// where it is inherited by the sandbox wrapper and the program it execs.
///
/// A `true` result is not a full address-space cap: `RLIMIT_DATA` bounds the
/// data segment, not mappings the allocator creates with `mmap`. It is a
/// ceiling where the kernel honours it and a documented no-op where it does
/// not — see `docs/sandbox.md`.
#[cfg(target_os = "macos")]
#[must_use]
pub fn apply_darwin_memory_limit(bytes: u64) -> bool {
    attempt_memory_limit(true, bytes).is_ok()
}

// ─── macOS: physical-footprint watchdog ─────────────────────────────────────

/// How often the macOS watchdog samples the child's physical footprint.
///
/// 20 ms keeps the overrun window small: the watchdog decides from a sample
/// taken up to one interval ago, and a runaway allocator can allocate a lot in
/// that time. Fifty `proc_pid_rusage` calls a second are cheap — one syscall,
/// no subprocess — even for a long-lived child.
// The watchdog itself is macOS-only; other hosts still unit-test the pure
// decision logic, so there the constant is only referenced from tests.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(in crate::sandbox) const MEMORY_WATCHDOG_POLL_MILLIS: u64 = 20;
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(in crate::sandbox) const MEMORY_WATCHDOG_POLL: std::time::Duration =
    std::time::Duration::from_millis(MEMORY_WATCHDOG_POLL_MILLIS);

/// The pure decision at the heart of the macOS memory watchdog: is a sampled
/// footprint over the configured ceiling?
///
/// Split out so it can be unit-tested on every host, not only the one with the
/// `libproc` backend. A footprint exactly *at* the limit is not over it — the
/// limit is a ceiling, and killing a child that never exceeded it would be
/// wrong.
// Called by the macOS watchdog; other hosts exercise it from the tests only.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
#[must_use]
pub(in crate::sandbox) const fn memory_watchdog_over_limit(
    footprint_bytes: u64,
    limit_bytes: u64,
) -> bool {
    footprint_bytes > limit_bytes
}

/// Whether a freshly sampled process is still the one the watchdog started.
///
/// The pid alone is not enough: Darwin recycles pids, and a recycled pid would
/// let the watchdog `SIGKILL` an unrelated process. The start time
/// (`pbi_start_tvsec`/`pbi_start_tvusec`, folded into microseconds) recorded at
/// spawn is compared against the value read now; a mismatch means the original
/// child has exited and the pid now names something else.
// Called by the macOS watchdog; other hosts exercise it from the tests only.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
#[must_use]
pub(in crate::sandbox) const fn memory_watchdog_same_process(
    expected_start: u64,
    observed_start: u64,
) -> bool {
    expected_start == observed_start
}

/// Fold `proc_bsdinfo`'s start time into a single microsecond value.
///
/// Pure, so the folding is asserted on every host rather than only where the
/// struct exists.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
#[must_use]
pub(in crate::sandbox) const fn memory_watchdog_start_micros(tv_sec: u64, tv_usec: u64) -> u64 {
    tv_sec.saturating_mul(1_000_000).saturating_add(tv_usec)
}

/// The macOS supervisor that turns the best-effort `RLIMIT_DATA` attempt into a
/// real hard cap.
///
/// `SandboxConfig::max_memory_bytes` cannot be enforced by the kernel on modern
/// Darwin: `RLIMIT_AS` and `RLIMIT_DATA` are both rejected with `EINVAL` (see
/// [`apply_darwin_memory_limit`]). The watchdog closes that gap in user space —
/// a thread samples the child's physical footprint through libproc, then
/// `SIGSTOP`s and `SIGKILL`s it once the sample exceeds the ceiling, so it
/// cannot keep allocating between the decision and the kill. When the child
/// leads its own process group, the whole group is stopped and killed, so
/// descendants die with it. The `RLIMIT_*` attempt is kept as a secondary
/// layer: on the kernels that honour it, the child never reaches the
/// watchdog's threshold in the first place.
#[cfg(target_os = "macos")]
pub(in crate::sandbox) mod memory_watchdog {
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    use super::{
        MEMORY_WATCHDOG_POLL, MEMORY_WATCHDOG_POLL_MILLIS, memory_watchdog_over_limit,
        memory_watchdog_same_process, memory_watchdog_start_micros,
    };

    /// A running watchdog for one child. Dropping it stops the sampling thread.
    pub(in crate::sandbox) struct MemoryWatchdog {
        stop: Arc<AtomicBool>,
        thread: Option<std::thread::JoinHandle<()>>,
    }

    impl MemoryWatchdog {
        /// Start watching the child whose pid is written to `read_fd`.
        ///
        /// `read_fd` is the parent's end of a pipe whose write end the child
        /// holds; the child writes its own pid there from `pre_exec`, before
        /// `execve`. Reading the pid from the child rather than taking it from
        /// `Child::id()` keeps the watchdog correct for the callers that spawn
        /// through `std::process::Command` and only hand the pid back later.
        ///
        /// The thread is best-effort: if it cannot be spawned the watchdog is
        /// inert, and the caller keeps the documented `RLIMIT_*` fallback.
        pub(in crate::sandbox) fn spawn(read_fd: OwnedFd, limit_bytes: u64) -> Self {
            let stop = Arc::new(AtomicBool::new(false));
            let thread_stop = Arc::clone(&stop);
            let thread = std::thread::Builder::new()
                .name("codape-mem-watchdog".into())
                .spawn(move || watch(read_fd, limit_bytes, &thread_stop))
                .ok();
            Self { stop, thread }
        }
    }

    impl Drop for MemoryWatchdog {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
            // The thread wakes within one poll interval and returns; joining
            // keeps a finished child's watchdog from outliving the handle.
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        }
    }

    /// Create the pid pipe, with the child's write end marked close-on-exec.
    ///
    /// Close-on-exec is what makes the handoff one-shot: the child writes its
    /// pid from `pre_exec` (before `execve`) and the descriptor is gone by the
    /// time the sandbox wrapper runs, so nothing the child later spawns
    /// inherits it. Returns `None` when the pipe cannot be made; the caller
    /// then keeps only the `RLIMIT_*` fallback.
    pub(in crate::sandbox) fn watchdog_pipe() -> Option<(OwnedFd, OwnedFd)> {
        let mut fds = [0 as RawFd; 2];
        // SAFETY: `fds` is a two-element array, the size `pipe` expects.
        if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
            return None;
        }
        // SAFETY: both descriptors were just returned by `pipe` and are owned
        // here.
        let read = unsafe { OwnedFd::from_raw_fd(fds[0]) };
        let write = unsafe { OwnedFd::from_raw_fd(fds[1]) };
        // SAFETY: `write` is a live descriptor.
        let flags = unsafe { libc::fcntl(write.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) };
        if flags == -1 {
            return None;
        }
        Some((read, write))
    }

    // Owning the descriptor is the point: it keeps the pipe's read end open
    // for as long as the thread runs, even though the body only reads from it.
    #[allow(clippy::needless_pass_by_value)]
    fn watch(read_fd: OwnedFd, limit_bytes: u64, stop: &AtomicBool) {
        let Some(pid) = read_child_pid(&read_fd, stop) else {
            return;
        };
        let Some(start) = process_start_micros(pid) else {
            return;
        };
        loop {
            if stop.load(Ordering::Relaxed) {
                return;
            }
            std::thread::sleep(MEMORY_WATCHDOG_POLL);
            match (process_start_micros(pid), physical_footprint(pid)) {
                // The pid is gone, or it now names a different process: the
                // original child has exited and there is nothing to kill.
                (Some(now), _) if !memory_watchdog_same_process(start, now) => return,
                (None, _) => return,
                (Some(_), Some(footprint))
                    if memory_watchdog_over_limit(footprint, limit_bytes) =>
                {
                    kill_child(pid);
                    return;
                }
                _ => {}
            }
        }
    }

    /// Read the pid the child wrote from `pre_exec`.
    ///
    /// The read is polled with a timeout rather than left blocking: a spawn
    /// that fails leaves no child to write, and the thread has to notice the
    /// watchdog being stopped so `Drop`'s join cannot hang. A `poll` returning
    /// readable with a zero-length read means every write end is closed (the
    /// child exited without writing), which ends the wait.
    fn read_child_pid(read_fd: &OwnedFd, stop: &AtomicBool) -> Option<libc::pid_t> {
        let mut buf = [0u8; std::mem::size_of::<libc::pid_t>()];
        let mut read = 0;
        while read < buf.len() {
            if stop.load(Ordering::Relaxed) {
                return None;
            }
            let mut poll_fd = libc::pollfd {
                fd: read_fd.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: `poll_fd` is one initialised `pollfd`; `poll` reads it
            // and writes only `revents`.
            let ready = unsafe {
                libc::poll(
                    std::ptr::from_mut(&mut poll_fd),
                    1,
                    libc::c_int::try_from(MEMORY_WATCHDOG_POLL_MILLIS).unwrap_or(libc::c_int::MAX),
                )
            };
            if ready == 0 {
                continue;
            }
            if ready < 0 {
                return None;
            }
            // SAFETY: `read_fd` is a live descriptor and `buf[read..]` is a
            // valid destination of the given length.
            let n = unsafe {
                libc::read(
                    read_fd.as_raw_fd(),
                    buf[read..].as_mut_ptr().cast(),
                    buf.len() - read,
                )
            };
            if n <= 0 {
                return None;
            }
            read += usize::try_from(n).unwrap_or(0);
        }
        Some(libc::pid_t::from_ne_bytes(buf))
    }

    /// `pbi_start_tvsec`/`pbi_start_tvusec` for `pid`, or `None` if it is gone.
    fn process_start_micros(pid: libc::pid_t) -> Option<u64> {
        let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
        let size = libc::c_int::try_from(std::mem::size_of::<libc::proc_bsdinfo>())
            .unwrap_or(libc::c_int::MAX);
        // SAFETY: `info` is a correctly sized out buffer for
        // `PROC_PIDTBSDINFO`; `proc_pidinfo` only writes within `size` bytes.
        let written = unsafe {
            libc::proc_pidinfo(
                pid,
                libc::PROC_PIDTBSDINFO,
                0,
                std::ptr::from_mut(&mut info).cast(),
                size,
            )
        };
        if written != size {
            return None;
        }
        Some(memory_watchdog_start_micros(
            info.pbi_start_tvsec,
            info.pbi_start_tvusec,
        ))
    }

    /// The child's physical footprint in bytes, or `None` if it is gone.
    ///
    /// `proc_pid_rusage`'s `ri_phys_footprint` is the quantity jetsam uses:
    /// it counts dirty and compressed pages, not just resident ones, so a child
    /// whose memory is being compressed still looks like it is over its
    /// ceiling. `libc` now types `rusage_info_v4`, so the buffer size is no
    /// longer the hand-written union trap it used to be.
    fn physical_footprint(pid: libc::pid_t) -> Option<u64> {
        let mut info: libc::rusage_info_v4 = unsafe { std::mem::zeroed() };
        // SAFETY: `info` is the correctly sized struct for `RUSAGE_INFO_V4`,
        // and the call returns non-zero without writing a usable value on
        // failure.
        let result = unsafe {
            libc::proc_pid_rusage(
                pid,
                libc::RUSAGE_INFO_V4,
                std::ptr::from_mut(&mut info).cast(),
            )
        };
        if result != 0 {
            return None;
        }
        Some(info.ri_phys_footprint)
    }

    /// Stop and then `SIGKILL` the child, and its process group when it leads
    /// one.
    ///
    /// The `SIGSTOP` matters: the watchdog decides from a sample taken up to
    /// one poll interval ago, and a process that is over its ceiling must not
    /// keep allocating between that decision and the kill. A stopped process
    /// cannot run, and `SIGKILL` still terminates it (it cannot be blocked or
    /// ignored, and a stopped process is woken to die).
    ///
    /// A child started with `process_group(0)` (the WASM compiler) is its own
    /// group leader, so targeting `-pid` takes its descendants too. A child
    /// that shares this process's group must **not** be treated that way —
    /// `-pid` would name a group this process belongs to — so the group is
    /// only targeted when `getpgid(pid) == pid`.
    fn kill_child(pid: libc::pid_t) {
        // SAFETY: `getpgid` and `kill` take plain integers; the pid was just
        // verified to be the child.
        unsafe {
            if libc::getpgid(pid) == pid {
                libc::kill(-pid, libc::SIGSTOP);
                libc::kill(-pid, libc::SIGKILL);
            } else {
                libc::kill(pid, libc::SIGSTOP);
                libc::kill(pid, libc::SIGKILL);
            }
        }
    }
}
