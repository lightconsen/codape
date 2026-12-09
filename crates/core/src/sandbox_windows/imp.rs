//! The Win32 implementation: AppContainer profile creation, ACL grants on
//! the configured paths, capability placement, and the suspended-child
//! spawn that joins the container token to the Job Object.
//!
//! Windows-only; the planning layer in the parent module is portable and
//! tested on every platform.

use super::{AclAccess, acl_plan, capability_names, mask_covers};
use crate::sandbox::{SandboxConfig, SandboxError};
use std::ffi::{OsStr, OsString, c_void};
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::{Mutex, OnceLock};

use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_ALREADY_EXISTS, HANDLE, HLOCAL, LocalFree, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows_sys::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, EXPLICIT_ACCESS_W, GRANT_ACCESS,
    GetNamedSecurityInfoW, NO_MULTIPLE_TRUSTEE, SE_FILE_OBJECT, SetEntriesInAclW,
    SetNamedSecurityInfoW, TRUSTEE_IS_SID, TRUSTEE_IS_UNKNOWN, TRUSTEE_W,
};
use windows_sys::Win32::Security::Isolation::{
    CreateAppContainerProfile, DeriveAppContainerSidFromAppContainerName,
};
use windows_sys::Win32::Security::{
    ACCESS_ALLOWED_ACE, ACE_HEADER, ACL, ACL_SIZE_INFORMATION, AclSizeInformation,
    CreateWellKnownSid, EqualSid, FreeSid, GetAce, GetAclInformation, GetSidSubAuthority,
    GetSidSubAuthorityCount, PSECURITY_DESCRIPTOR, PSID, SECURITY_CAPABILITIES,
    SECURITY_MAX_SID_SIZE, SID_AND_ATTRIBUTES, SYSTEM_MANDATORY_LABEL_ACE, WinBuiltinAnyPackageSid,
    WinCapabilityInternetClientSid,
};
use windows_sys::Win32::Security::{
    DACL_SECURITY_INFORMATION, LABEL_SECURITY_INFORMATION, SetFileSecurityW,
};
use windows_sys::Win32::Security::{TOKEN_DUPLICATE, TOKEN_QUERY};
use windows_sys::Win32::Storage::FileSystem::{
    FILE_GENERIC_EXECUTE, FILE_GENERIC_READ, FILE_GENERIC_WRITE,
};
use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress, LoadLibraryW};
use windows_sys::Win32::System::Threading::{
    CREATE_UNICODE_ENVIRONMENT, CreateProcessW, DeleteProcThreadAttributeList,
    EXTENDED_STARTUPINFO_PRESENT, GetCurrentProcess, GetExitCodeProcess,
    InitializeProcThreadAttributeList, LPPROC_THREAD_ATTRIBUTE_LIST, OpenProcessToken,
    PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES, PROCESS_INFORMATION, STARTUPINFOEXW,
    TerminateProcess, UpdateProcThreadAttribute, WaitForSingleObject,
};

/// `SE_GROUP_ENABLED`; windows-sys keeps it behind another feature.
const SE_GROUP_ENABLED: u32 = 0x4;
/// `ProcessAccessToken` information class for `NtSetInformationProcess`.
const PROCESS_ACCESS_TOKEN_CLASS: u32 = 9;
/// `OBJECT_INHERIT_ACE | CONTAINER_INHERIT_ACE`.
const INHERIT_ALL: u32 = 0x1 | 0x2;
/// Stop walking a large tree after this many entries rather than spending
/// unbounded time rewriting DACLs.
const MAX_ACL_WALK_ENTRIES: usize = 200_000;

// NtDll entry points that windows-sys does not bind.
//
// SAFETY: these are ordinary Win32/NT ABI declarations; the calls below
// pass valid process handles and correctly sized structures.
unsafe extern "system" {
    fn NtSetInformationProcess(
        ProcessHandle: HANDLE,
        ProcessInformationClass: u32,
        ProcessInformation: *const c_void,
        ProcessInformationLength: u32,
    ) -> i32;
    fn NtResumeProcess(ProcessHandle: HANDLE) -> i32;
}

/// The structure `NtSetInformationProcess(ProcessAccessToken)` expects.
#[repr(C)]
struct ProcessAccessToken {
    token: HANDLE,
    thread: HANDLE,
}

/// `CreateAppContainerToken` as exported by `kernelbase.dll`.
///
/// The signature is not in the public SDK but has been stable since Windows
/// 8 and is the one Chromium uses.
type CreateAppContainerTokenFn = unsafe extern "system" fn(
    base_token: HANDLE,
    security_capabilities: *const SECURITY_CAPABILITIES,
    token: *mut HANDLE,
) -> i32;

/// The function-pointer shape `GetProcAddress` returns.
type RawProc = unsafe extern "system" fn() -> isize;

/// Track whether the AppContainer runtime is present, once per process.
static AVAILABLE: OnceLock<bool> = OnceLock::new();

/// Roots whose DACLs have already been updated by this process, keyed by
/// profile name, path, access and whether the tree was walked.
///
/// The profile SIDs are stable, so re-granting on every command would only
/// rewrite identical ACEs. New files inherit the directory ACE, so the
/// walk is needed once per root per profile per process. The profile name is
/// part of the key because the network and no-network profiles have
/// different SIDs.
type GrantedRoot = (&'static str, PathBuf, AclAccess, bool);
static GRANTED_ROOTS: OnceLock<Mutex<Vec<GrantedRoot>>> = OnceLock::new();

/// Whether this Windows installation can create and attach AppContainers.
///
/// Both the profile API (`userenv!CreateAppContainerProfile`) and the token
/// API (`kernelbase!CreateAppContainerToken`) have to be present. The
/// answer is cached; it cannot change within a process.
#[must_use]
pub fn app_container_available() -> bool {
    *AVAILABLE.get_or_init(|| {
        let userenv = load_module("userenv.dll");
        let kernelbase = load_module("kernelbase.dll");
        if userenv.is_null() || kernelbase.is_null() {
            return false;
        }
        let profile =
            unsafe { GetProcAddress(userenv, c"CreateAppContainerProfile".as_ptr().cast()) };
        let token =
            unsafe { GetProcAddress(kernelbase, c"CreateAppContainerToken".as_ptr().cast()) };
        profile.is_some() && token.is_some()
    })
}

fn load_module(name: &str) -> windows_sys::Win32::Foundation::HMODULE {
    let wide = wide(name);
    let handle = unsafe { GetModuleHandleW(wide.as_ptr()) };
    if handle.is_null() {
        unsafe { LoadLibraryW(wide.as_ptr()) }
    } else {
        handle
    }
}

fn create_app_container_token_fn() -> Option<CreateAppContainerTokenFn> {
    let kernelbase = load_module("kernelbase.dll");
    if kernelbase.is_null() {
        return None;
    }
    let proc = unsafe { GetProcAddress(kernelbase, c"CreateAppContainerToken".as_ptr().cast())? };
    // SAFETY: the export has the documented-for-Chromium signature above;
    // it is only ever called with matching arguments.
    Some(unsafe { std::mem::transmute::<RawProc, CreateAppContainerTokenFn>(proc) })
}

/// A live AppContainer profile and its SID.
pub struct AppContainer {
    /// The stable profile name. The two profiles (network and no network)
    /// have different SIDs, so ACL grants have to be keyed by this and not
    /// just by path.
    profile: &'static str,
    sid: PSID,
    capabilities: CapabilitySids,
}

// SAFETY: the SID is allocated by the OS and only read/owned by this
// handle; moving the handle between threads does not create aliasing.
#[allow(clippy::non_send_fields_in_send_ty)] // the raw SID is the reason the impl is manual
unsafe impl Send for AppContainer {}
// SAFETY: as above; the ACL/profile APIs are called with a stable SID.
unsafe impl Sync for AppContainer {}

/// Capability SIDs, kept in buffers whose addresses do not move.
struct CapabilitySids {
    // The `SID_AND_ATTRIBUTES` entries point into these allocations, so
    // each buffer is boxed to keep its address stable if the outer `Vec`
    // reallocates. That matters more than the extra indirection; the
    // buffers also have to outlive the entries even though the field is
    // not read directly.
    #[allow(dead_code, clippy::vec_box)]
    buffers: Vec<Box<[u8; SECURITY_MAX_SID_SIZE as usize]>>,
    attributes: Vec<SID_AND_ATTRIBUTES>,
}

impl CapabilitySids {
    fn from_names(names: &[&str]) -> Result<Self, SandboxError> {
        let mut buffers = Vec::new();
        let mut attributes = Vec::new();
        for name in names {
            if *name != super::INTERNET_CLIENT_CAPABILITY {
                return Err(SandboxError::IsolationUnavailable(format!(
                    "unsupported AppContainer capability '{name}'"
                )));
            }
            let mut buffer: Box<[u8; SECURITY_MAX_SID_SIZE as usize]> =
                Box::new([0; SECURITY_MAX_SID_SIZE as usize]);
            let mut size = SECURITY_MAX_SID_SIZE;
            let ok = unsafe {
                CreateWellKnownSid(
                    WinCapabilityInternetClientSid,
                    ptr::null_mut(),
                    buffer.as_mut_ptr().cast(),
                    &raw mut size,
                )
            };
            if ok == 0 {
                return Err(last_error("CreateWellKnownSid"));
            }
            let sid = buffer.as_mut_ptr().cast::<c_void>();
            buffers.push(buffer);
            attributes.push(SID_AND_ATTRIBUTES {
                Sid: sid,
                Attributes: SE_GROUP_ENABLED,
            });
        }
        Ok(Self {
            buffers,
            attributes,
        })
    }

    const fn as_ptr(&self) -> *const SID_AND_ATTRIBUTES {
        if self.attributes.is_empty() {
            ptr::null()
        } else {
            self.attributes.as_ptr()
        }
    }

    fn len(&self) -> u32 {
        u32::try_from(self.attributes.len()).unwrap_or(0)
    }
}

impl AppContainer {
    /// Create or derive the stable profile and grant the policy paths.
    ///
    /// The profile name is stable across processes on purpose: the SID in
    /// DACLs has to stay the same, or every command would add another ACE
    /// to every file. Two profiles exist because the capability set is
    /// fixed when the profile is created: one without capabilities (the
    /// default) and one with `internetClient` when the network is allowed.
    pub(crate) fn create(config: &SandboxConfig) -> Result<Self, SandboxError> {
        if !app_container_available() {
            return Err(SandboxError::IsolationUnavailable(
                "AppContainer APIs are not available on this Windows installation".into(),
            ));
        }

        let names = capability_names(config);
        let capabilities = CapabilitySids::from_names(&names)?;
        let profile = if config.allow_network {
            "Codape.Sandbox.Network"
        } else {
            "Codape.Sandbox"
        };
        let profile_wide = wide(profile);
        let display_wide = wide("Codape sandbox");
        let description_wide = wide("Filesystem and network isolation for Codape subprocesses");

        // Two builds in one process (the runtime tests, or a session that
        // allows the network for one server and not another) can ask for
        // the same stable profile concurrently. The Win32 profile store
        // answers a simultaneous create with E_UNEXPECTED rather than
        // ERROR_ALREADY_EXISTS, so the calls are serialized here and a
        // failed create always falls back to deriving the existing SID.
        //
        // Only the create/derive sequence is under the lock. The ACL plan
        // below is the slow, filesystem-heavy part (it writes a DACL and a
        // mandatory label for every system root, `PATH` entry and workspace
        // file), so holding this lock across it would serialize every
        // sandbox creation in the process behind the slowest one.
        let sid = {
            static PROFILE_LOCK: Mutex<()> = Mutex::new(());
            let _profile_guard = PROFILE_LOCK
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);

            let mut sid: PSID = ptr::null_mut();
            // SAFETY: every pointer is a live, NUL-terminated UTF-16 string
            // and `sid` is a valid out pointer. A zero-length capability
            // list is passed as null.
            let hr = unsafe {
                CreateAppContainerProfile(
                    profile_wide.as_ptr(),
                    display_wide.as_ptr(),
                    description_wide.as_ptr(),
                    capabilities.as_ptr(),
                    capabilities.len(),
                    &raw mut sid,
                )
            };
            if hr < 0 {
                // The profile from an earlier Codape process is reused,
                // which is exactly what the stable DACL design needs.
                let derived = unsafe {
                    DeriveAppContainerSidFromAppContainerName(profile_wide.as_ptr(), &raw mut sid)
                };
                if derived < 0 {
                    let already = (hr.cast_unsigned() & 0xffff_0000) == 0x8007_0000
                        && (hr.cast_unsigned() & 0xffff) == ERROR_ALREADY_EXISTS;
                    let detail = if already {
                        format!("DeriveAppContainerSidFromAppContainerName failed: 0x{derived:08X}")
                    } else {
                        format!("CreateAppContainerProfile failed: 0x{hr:08X}")
                    };
                    return Err(SandboxError::CreationError(detail));
                }
            }
            if sid.is_null() {
                return Err(SandboxError::CreationError(
                    "AppContainer profile returned a null SID".into(),
                ));
            }
            sid
        };

        let container = Self {
            profile,
            sid,
            capabilities,
        };
        container.apply_acl_plan(config)?;
        Ok(container)
    }

    /// The security capabilities to put in a token or a process attribute.
    fn security_capabilities(&self) -> SECURITY_CAPABILITIES {
        SECURITY_CAPABILITIES {
            AppContainerSid: self.sid,
            Capabilities: self.capabilities.as_ptr().cast_mut(),
            CapabilityCount: self.capabilities.len(),
            Reserved: 0,
        }
    }

    /// Grant the container SID access to the policy paths.
    ///
    /// A policy path the caller named is **required**: if its DACL or its
    /// mandatory integrity label cannot be set, the sandbox is refused
    /// rather than handed out with a boundary that silently does not hold.
    /// Ancestors and the system/`PATH` roots are best-effort, because a
    /// user cannot rewrite `C:\`'s DACL and failing the whole sandbox over
    /// that would be wrong.
    ///
    /// Write grants also lower the path's mandatory integrity label. An
    /// AppContainer token runs at Low integrity, so a Modify ACE alone is
    /// not enough: the default `NO_WRITE_UP` policy on a Medium-integrity
    /// directory blocks the write regardless of the DACL. That is the bug
    /// the Windows runtime job caught as "the granted workspace was not
    /// writable".
    fn apply_acl_plan(&self, config: &SandboxConfig) -> Result<(), SandboxError> {
        let system_roots = system_roots();
        let search_paths = search_path_dirs();
        let plan = acl_plan(config, &system_roots, &search_paths);

        let applied = GRANTED_ROOTS.get_or_init(|| Mutex::new(Vec::new()));
        let mut applied = applied
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        for grant in &plan {
            // Keyed by profile: the two stable profiles have different
            // SIDs, so a path granted to one must still be granted to the
            // other.
            let key = (
                self.profile,
                grant.path.clone(),
                grant.access,
                grant.recursive,
            );
            if applied.contains(&key) {
                continue;
            }
            if !grant.path.exists() {
                // Do not cache: the path may be created later in this
                // process, and then it should get its grant.
                tracing::debug!(
                    path = %grant.path.display(),
                    "sandbox: skipping ACL grant for a path that does not exist"
                );
                continue;
            }

            #[cfg(test)]
            #[cfg(test)]
            let started = std::time::Instant::now();
            let result = set_grant(&grant.path, self.sid, grant.access).and_then(|()| {
                if grant.access == AclAccess::Modify {
                    set_mandatory_label(&grant.path)
                } else {
                    Ok(())
                }
            });
            // A cold plan used to spend minutes here without saying which
            // path was responsible; the Windows runtime log is the only
            // place this is observable.
            #[cfg(test)]
            if started.elapsed() > std::time::Duration::from_secs(1) {
                eprintln!(
                    "[acl] {} {:?} took {:.1}s",
                    grant.path.display(),
                    grant.access,
                    started.elapsed().as_secs_f64()
                );
            }

            if let Err(error) = result {
                if grant.best_effort {
                    tracing::debug!(
                        path = %grant.path.display(),
                        %error,
                        "sandbox: best-effort ACL grant failed; the path may still be \
                         reachable through ALL APPLICATION PACKAGES"
                    );
                } else {
                    return Err(SandboxError::IsolationUnavailable(format!(
                        "could not grant the AppContainer access to {}: {error}",
                        grant.path.display()
                    )));
                }
            } else {
                tracing::debug!(
                    path = %grant.path.display(),
                    access = ?grant.access,
                    "sandbox: granted the AppContainer access"
                );
            }

            if grant.recursive {
                #[cfg(test)]
                #[cfg(test)]
                let walked = std::time::Instant::now();
                walk_and_grant(&grant.path, self.sid, grant.access);
                #[cfg(test)]
                if walked.elapsed() > std::time::Duration::from_secs(1) {
                    eprintln!(
                        "[acl] walk {} took {:.1}s",
                        grant.path.display(),
                        walked.elapsed().as_secs_f64()
                    );
                }
            }
            applied.push(key);
        }
        Ok(())
    }

    /// Replace the primary token of a suspended child with an AppContainer
    /// token, without resuming it.
    ///
    /// The caller must have created the process with `CREATE_SUSPENDED`;
    /// Windows only permits a primary-token replacement while the initial
    /// thread has not run.
    pub(crate) fn restrict_suspended(&self, process: HANDLE) -> Result<(), SandboxError> {
        let create_token = create_app_container_token_fn().ok_or_else(|| {
            SandboxError::IsolationUnavailable(
                "CreateAppContainerToken is not exported by this Windows installation".into(),
            )
        })?;

        let mut base_token: HANDLE = ptr::null_mut();
        let ok = unsafe {
            OpenProcessToken(
                GetCurrentProcess(),
                TOKEN_DUPLICATE | TOKEN_QUERY,
                &raw mut base_token,
            )
        };
        if ok == 0 {
            return Err(last_error("OpenProcessToken"));
        }

        let capabilities = self.security_capabilities();
        let mut token: HANDLE = ptr::null_mut();
        // SAFETY: the base token is valid and `capabilities` (including the
        // SID and capability buffers) outlives the call.
        let hr = unsafe { create_token(base_token, &raw const capabilities, &raw mut token) };
        unsafe { CloseHandle(base_token) };
        // `CreateAppContainerToken` returns an HRESULT: zero is success.
        if hr < 0 {
            return Err(SandboxError::CreationError(format!(
                "CreateAppContainerToken failed: 0x{hr:08X}"
            )));
        }

        let access = ProcessAccessToken {
            token,
            thread: ptr::null_mut(),
        };
        // SAFETY: `access` is the structure the information class expects
        // and `process` is the suspended child's handle.
        let status = unsafe {
            NtSetInformationProcess(
                process,
                PROCESS_ACCESS_TOKEN_CLASS,
                (&raw const access).cast(),
                std::mem::size_of_val(&access) as u32,
            )
        };
        unsafe { CloseHandle(token) };
        if status < 0 {
            return Err(nt_error(
                "NtSetInformationProcess(ProcessAccessToken)",
                status,
            ));
        }
        Ok(())
    }

    /// Resume a child suspended by `CREATE_SUSPENDED`.
    pub(crate) fn resume(process: HANDLE) -> Result<(), SandboxError> {
        // SAFETY: `process` is a live process handle owned by the caller.
        let status = unsafe { NtResumeProcess(process) };
        if status < 0 {
            return Err(nt_error("NtResumeProcess", status));
        }
        Ok(())
    }

    /// Spawn a process inside the container through the documented
    /// `STARTUPINFOEX` + `PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES`
    /// path.
    ///
    /// **Test-only alternative path.** Production (the shell tools and
    /// hooks) spawns with `CREATE_SUSPENDED` and calls
    /// [`Self::restrict_suspended`] instead, because
    /// `std::process::Command` cannot pass a process attribute list on
    /// stable Rust. This method exists so the Windows test can exercise
    /// the documented primitive; nothing outside `cfg(test)` calls it.
    ///
    /// The environment is inherited from this process.
    #[allow(dead_code)] // test-only: production uses `restrict_suspended`
    pub(crate) fn spawn(
        &self,
        program: &Path,
        args: &[OsString],
        cwd: Option<&Path>,
    ) -> Result<ContainedChild, SandboxError> {
        let program_string = program.to_string_lossy();
        let arg_strings: Vec<String> = args
            .iter()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        let mut command_line = super::build_command_line(&program_string, &arg_strings)
            .encode_utf16()
            .chain(Some(0))
            .collect::<Vec<u16>>();
        let program_wide = wide_os(program.as_os_str());
        let cwd_wide = cwd.map(|dir| wide_os(dir.as_os_str()));

        // Size the attribute list, then allocate and initialize it.
        let mut size = 0usize;
        unsafe {
            InitializeProcThreadAttributeList(ptr::null_mut(), 1, 0, &raw mut size);
        }
        if size == 0 {
            return Err(last_error("InitializeProcThreadAttributeList(size)"));
        }
        let mut buffer = vec![0u8; size];
        let list: LPPROC_THREAD_ATTRIBUTE_LIST = buffer.as_mut_ptr().cast();
        let ok = unsafe { InitializeProcThreadAttributeList(list, 1, 0, &raw mut size) };
        if ok == 0 {
            return Err(last_error("InitializeProcThreadAttributeList"));
        }

        let capabilities = self.security_capabilities();
        // SAFETY: `capabilities` points at live SIDs for the duration of
        // the two calls, and the attribute size is its own.
        let ok = unsafe {
            UpdateProcThreadAttribute(
                list,
                0,
                PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES as usize,
                (&raw const capabilities).cast(),
                std::mem::size_of_val(&capabilities),
                ptr::null_mut(),
                ptr::null(),
            )
        };
        if ok == 0 {
            unsafe { DeleteProcThreadAttributeList(list) };
            return Err(last_error("UpdateProcThreadAttribute"));
        }

        let mut startup: STARTUPINFOEXW = unsafe { std::mem::zeroed() };
        startup.StartupInfo.cb = std::mem::size_of::<STARTUPINFOEXW>() as u32;
        startup.lpAttributeList = list;

        let mut process_info: PROCESS_INFORMATION = unsafe { std::mem::zeroed() };
        // `bInheritHandles` is FALSE on purpose. With TRUE, every
        // inheritable handle in this process leaks into the container
        // child, including handles another thread is creating for its own
        // spawn: Rust's std holds a process-wide lock around `CreateProcess`
        // exactly to stop that, and this raw call does not take it. A
        // leaked write end of another caller's pipe outlives this child and
        // blocks that caller's read until the child exits. The security
        // capabilities travel in the attribute list, so no handle has to be
        // inherited for the container to work.
        //
        // SAFETY: all pointers are live for the duration of the call; the
        // command line is mutable because CreateProcessW may modify it.
        let ok = unsafe {
            CreateProcessW(
                program_wide.as_ptr(),
                command_line.as_mut_ptr(),
                ptr::null(),
                ptr::null(),
                0,
                EXTENDED_STARTUPINFO_PRESENT | CREATE_UNICODE_ENVIRONMENT,
                ptr::null(),
                cwd_wide.as_ref().map_or(ptr::null(), std::vec::Vec::as_ptr),
                &raw const startup.StartupInfo,
                &raw mut process_info,
            )
        };
        unsafe { DeleteProcThreadAttributeList(list) };
        if ok == 0 {
            return Err(last_error("CreateProcessW"));
        }

        Ok(ContainedChild {
            process: process_info.hProcess,
            thread: process_info.hThread,
        })
    }

    /// The profile SID, for the Windows test and diagnostics.
    #[must_use]
    #[allow(dead_code)] // test-only: read by the Windows confinement tests
    pub(crate) const fn sid(&self) -> PSID {
        self.sid
    }
}

impl Drop for AppContainer {
    fn drop(&mut self) {
        if !self.sid.is_null() {
            // SAFETY: the SID came from CreateAppContainerProfile or
            // DeriveAppContainerSidFromAppContainerName and is freed once.
            unsafe { FreeSid(self.sid) };
        }
    }
}

/// A process started by the test-only [`AppContainer::spawn`] path.
#[allow(dead_code)] // test-only: constructed only by `spawn`
pub struct ContainedChild {
    process: HANDLE,
    thread: HANDLE,
}

impl ContainedChild {
    /// Wait for the process to exit and return its exit code.
    #[allow(dead_code)] // test-only: only the Windows confinement test waits
    pub(crate) fn wait(&self) -> Result<u32, SandboxError> {
        // Bounded: a test-only helper must fail with a message, not hang
        // the whole job when a contained process never exits.
        // SAFETY: `process` is a live handle owned by this value.
        let wait = unsafe { WaitForSingleObject(self.process, 30_000) };
        if wait == WAIT_TIMEOUT {
            // Do not leave a stuck contained process behind: it can hold
            // inherited handles and outlive the test that started it, and
            // the job timeout would then hide which test actually hung.
            // SAFETY: `process` is a live handle owned by this value.
            unsafe { TerminateProcess(self.process, 1) };
            // Let the termination land before `Drop` closes the handle.
            unsafe { WaitForSingleObject(self.process, 5_000) };
            return Err(SandboxError::CreationError(
                "the contained process did not exit within 30 seconds".into(),
            ));
        }
        if wait != WAIT_OBJECT_0 {
            return Err(last_error("WaitForSingleObject"));
        }
        let mut code = 0u32;
        // SAFETY: `code` is a valid out pointer.
        let ok = unsafe { GetExitCodeProcess(self.process, &raw mut code) };
        if ok == 0 {
            return Err(last_error("GetExitCodeProcess"));
        }
        Ok(code)
    }
}

impl Drop for ContainedChild {
    fn drop(&mut self) {
        // SAFETY: both handles were returned by CreateProcessW and are
        // closed exactly once.
        unsafe {
            if !self.thread.is_null() {
                CloseHandle(self.thread);
            }
            if !self.process.is_null() {
                CloseHandle(self.process);
            }
        }
    }
}

/// Whether `dacl` already grants `permissions` to `sid` on the object
/// itself (an inherit-only ACE does not count).
/// The `ALL APPLICATION PACKAGES` SID (`S-1-15-2-1`).
///
/// Every AppContainer token is a member of this group, so a directory that
/// already grants it the access we need does not need our own ACE. That
/// matters because `SetNamedSecurityInfoW` is hooked by Defender on
/// managed machines: a cold ACL plan that rewrote every system root took
/// over eight minutes on the Windows CI runner.
///
/// The SID is created once and kept for the process; it is a tiny, fixed
/// allocation.
fn any_package_sid() -> PSID {
    static SID: OnceLock<usize> = OnceLock::new();
    let value = *SID.get_or_init(|| {
        let mut buffer: Box<[u8; SECURITY_MAX_SID_SIZE as usize]> =
            Box::new([0; SECURITY_MAX_SID_SIZE as usize]);
        let mut size = SECURITY_MAX_SID_SIZE;
        // SAFETY: the buffer is `SECURITY_MAX_SID_SIZE` bytes and suitably
        // aligned for a SID, and `size` is a valid in/out parameter.
        let ok = unsafe {
            CreateWellKnownSid(
                WinBuiltinAnyPackageSid,
                ptr::null_mut(),
                buffer.as_mut_ptr().cast(),
                &raw mut size,
            )
        };
        if ok == 0 {
            #[cfg(test)]
            eprintln!(
                "[acl] CreateWellKnownSid(AnyPackage) failed: {}",
                std::io::Error::last_os_error()
            );
            return 0;
        }
        let leaked: &'static mut [u8; SECURITY_MAX_SID_SIZE as usize] = Box::leak(buffer);
        leaked.as_mut_ptr() as usize
    });
    value as PSID
}

fn dacl_grants(dacl: *const ACL, sid: PSID, permissions: u32) -> bool {
    let mut size: ACL_SIZE_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: `dacl` is a live ACL and `size` is a valid out pointer.
    let ok = unsafe {
        GetAclInformation(
            dacl,
            std::ptr::from_mut(&mut size).cast(),
            std::mem::size_of_val(&size) as u32,
            AclSizeInformation,
        )
    };
    if ok == 0 {
        return false;
    }
    for index in 0..size.AceCount {
        let mut ace: *mut c_void = ptr::null_mut();
        // SAFETY: `index` is below the ACE count just read.
        if unsafe { GetAce(dacl, index, &raw mut ace) } == 0 || ace.is_null() {
            continue;
        }
        // SAFETY: the header precedes every ACE body.
        let header = unsafe { &*(ace.cast::<ACE_HEADER>()) };
        if header.AceType != ACCESS_ALLOWED_ACE_TYPE || header.AceFlags & INHERIT_ONLY_ACE != 0 {
            continue;
        }
        let allowed = unsafe { &*(ace.cast::<ACCESS_ALLOWED_ACE>()) };
        let ace_sid = std::ptr::from_ref(&allowed.SidStart)
            .cast::<c_void>()
            .cast_mut();
        let any_package = any_package_sid();
        // SAFETY: all three are valid SIDs for the duration of the calls.
        let grants_us = unsafe { EqualSid(ace_sid, sid) } != 0
            || (!any_package.is_null() && unsafe { EqualSid(ace_sid, any_package) } != 0);
        if grants_us && mask_covers(allowed.Mask, permissions) {
            return true;
        }
    }
    false
}

/// Apply one ACE to one path.
fn set_grant(path: &Path, sid: PSID, access: AclAccess) -> Result<(), SandboxError> {
    let wide_path = wide_os(path.as_os_str());
    let mut old_dacl: *mut ACL = ptr::null_mut();
    let mut descriptor: PSECURITY_DESCRIPTOR = ptr::null_mut();
    #[cfg(test)]
    let read_started = std::time::Instant::now();
    // SAFETY: the path is NUL-terminated and every out pointer is valid.
    let err = unsafe {
        GetNamedSecurityInfoW(
            wide_path.as_ptr(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            ptr::null_mut(),
            ptr::null_mut(),
            &raw mut old_dacl,
            ptr::null_mut(),
            &raw mut descriptor,
        )
    };
    #[cfg(test)]
    {
        if read_started.elapsed() > std::time::Duration::from_secs(1) {
            eprintln!(
                "[acl] read {} took {:.1}s",
                path.display(),
                read_started.elapsed().as_secs_f64()
            );
        }
    }
    if err != windows_sys::Win32::Foundation::ERROR_SUCCESS {
        return Err(win32_error("GetNamedSecurityInfoW", err));
    }
    // A null DACL grants everyone, the container included. Replacing it
    // with a single ACE could lock the owner out, so leave it alone.
    if old_dacl.is_null() {
        unsafe { LocalFree(descriptor as HLOCAL) };
        return Ok(());
    }

    let permissions = match access {
        // FILE_TRAVERSE | FILE_READ_ATTRIBUTES: reach the object without
        // listing or reading it.
        AclAccess::Traverse => 0x0000_0020 | 0x0000_0080,
        AclAccess::ReadExecute => FILE_GENERIC_READ | FILE_GENERIC_EXECUTE,
        AclAccess::Modify => {
            FILE_GENERIC_READ | FILE_GENERIC_EXECUTE | FILE_GENERIC_WRITE | 0x0001_0000
            // DELETE
        }
    };

    // Skip the write when the DACL already grants this. Security API
    // calls are slow on managed machines (Defender hooks them), and a
    // later sandbox in another process usually finds the grant an
    // earlier one made.
    if dacl_grants(old_dacl, sid, permissions) {
        // SAFETY: the descriptor is owned by this function.
        unsafe { LocalFree(descriptor as HLOCAL) };
        return Ok(());
    }

    let mut entry: EXPLICIT_ACCESS_W = unsafe { std::mem::zeroed() };
    entry.grfAccessPermissions = permissions;
    entry.grfAccessMode = GRANT_ACCESS;
    entry.grfInheritance = if access.inheritable() { INHERIT_ALL } else { 0 };
    entry.Trustee = TRUSTEE_W {
        pMultipleTrustee: ptr::null_mut(),
        MultipleTrusteeOperation: NO_MULTIPLE_TRUSTEE,
        TrusteeForm: TRUSTEE_IS_SID,
        TrusteeType: TRUSTEE_IS_UNKNOWN,
        ptstrName: sid.cast::<u16>(),
    };

    let mut new_dacl: *mut ACL = ptr::null_mut();
    // SAFETY: `entry` is initialized, `old_dacl` lives in `descriptor`,
    // and `new_dacl` is a valid out pointer.
    let err = unsafe { SetEntriesInAclW(1, &raw const entry, old_dacl, &raw mut new_dacl) };
    if err != windows_sys::Win32::Foundation::ERROR_SUCCESS {
        unsafe { LocalFree(descriptor as HLOCAL) };
        return Err(win32_error("SetEntriesInAclW", err));
    }

    #[cfg(test)]
    let write_started = std::time::Instant::now();
    // SAFETY: both ACLs are live and correctly sized for the calls.
    let err = unsafe {
        SetNamedSecurityInfoW(
            wide_path.as_ptr().cast_mut(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            ptr::null_mut(),
            ptr::null_mut(),
            new_dacl,
            ptr::null_mut(),
        )
    };
    #[cfg(test)]
    {
        if write_started.elapsed() > std::time::Duration::from_secs(1) {
            eprintln!(
                "[acl] write {} took {:.1}s",
                path.display(),
                write_started.elapsed().as_secs_f64()
            );
        }
    }
    unsafe {
        LocalFree(new_dacl as HLOCAL);
        LocalFree(descriptor as HLOCAL);
    }
    if err != windows_sys::Win32::Foundation::ERROR_SUCCESS {
        return Err(win32_error("SetNamedSecurityInfoW", err));
    }
    Ok(())
}

/// Grant access to an existing tree.
///
/// Inheritable ACEs only cover objects created after the grant, so the
/// workspace as it stands has to be walked. Symlinks are skipped: their
/// target may be outside the policy paths, and following it would grant
/// access the policy did not name.
fn walk_and_grant(root: &Path, sid: PSID, access: AclAccess) {
    let mut seen = 0usize;
    for entry in walkdir::WalkDir::new(root).follow_links(false) {
        let Ok(entry) = entry else {
            continue;
        };
        if entry.path() == root {
            continue;
        }
        seen += 1;
        if seen > MAX_ACL_WALK_ENTRIES {
            tracing::warn!(
                path = %root.display(),
                limit = MAX_ACL_WALK_ENTRIES,
                "sandbox: stopping the ACL walk; descendants past this point rely on \
                 inherited ACEs"
            );
            return;
        }
        if entry.file_type().is_symlink() {
            continue;
        }
        let result = set_grant(entry.path(), sid, access).and_then(|()| {
            if access == AclAccess::Modify {
                set_mandatory_label(entry.path())
            } else {
                Ok(())
            }
        });
        if let Err(error) = result {
            tracing::debug!(
                path = %entry.path().display(),
                %error,
                "sandbox: could not grant the AppContainer access to a descendant"
            );
        }
    }
}

/// Lower a path's mandatory integrity label to Low.
///
/// An AppContainer token runs at Low integrity and the default
/// `SYSTEM_MANDATORY_LABEL_NO_WRITE_UP` policy refuses writes to anything
/// labelled Medium or higher. A `Modify` ACE for the container SID is
/// therefore not sufficient for a write path: the DACL says yes and the
/// integrity policy still says no. This is what the Windows runtime job
/// reported as "the granted workspace was not writable".
///
/// The SDDL is `S:(ML;;NW;;;LW)`: a SACL with one mandatory-label ACE,
/// `no-write-up`, Low integrity. Directories mark their ACE inheritable so
/// files created later are Low as well; the recursive walk handles files
/// that already exist.
fn set_mandatory_label(path: &Path) -> Result<(), SandboxError> {
    // `SDDL_REVISION_1`; the SD is allocated by the Win32 call.
    const SDDL_REVISION_1: u32 = 1;
    /// `SECURITY_MANDATORY_LOW_RID`.
    const LOW_INTEGRITY_RID: u32 = 0x1000;

    // Nothing to do when the path is already Low; this is the common case
    // for every sandbox after the first one in a session.
    if mandatory_label_rid(path) == Some(LOW_INTEGRITY_RID) {
        return Ok(());
    }
    let sddl = wide("S:(ML;;NW;;;LW)");
    let mut descriptor: PSECURITY_DESCRIPTOR = ptr::null_mut();
    // SAFETY: `sddl` is NUL-terminated, `descriptor` is a valid out
    // pointer, and the size pointer may be null.
    let ok = unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl.as_ptr(),
            SDDL_REVISION_1,
            &raw mut descriptor,
            ptr::null_mut(),
        )
    };
    if ok == 0 {
        return Err(last_error(
            "ConvertStringSecurityDescriptorToSecurityDescriptorW",
        ));
    }

    let wide_path = wide_os(path.as_os_str());
    // SAFETY: the path is NUL-terminated and `descriptor` is a live SD
    // returned by the call above. `LABEL_SECURITY_INFORMATION` selects the
    // SACL, so the DACL is untouched.
    let ok =
        unsafe { SetFileSecurityW(wide_path.as_ptr(), LABEL_SECURITY_INFORMATION, descriptor) };
    let error = if ok == 0 {
        Some(std::io::Error::last_os_error())
    } else {
        None
    };
    // SAFETY: `descriptor` is owned by this function (LocalAlloc).
    unsafe { LocalFree(descriptor as HLOCAL) };
    match error {
        Some(_) => Err(last_error("SetFileSecurityW")),
        None => Ok(()),
    }
}

/// `ACCESS_ALLOWED_ACE_TYPE`; windows-sys does not export the constant.
const ACCESS_ALLOWED_ACE_TYPE: u8 = 0;
/// `SYSTEM_MANDATORY_LABEL_ACE_TYPE`; likewise not exported.
const SYSTEM_MANDATORY_LABEL_ACE_TYPE: u8 = 0x11;
/// `INHERIT_ONLY_ACE`: the ACE applies to children only, not the object.
const INHERIT_ONLY_ACE: u8 = 0x08;

/// Describe what the container SID can do on `path`, for test failures.
///
/// The Windows runtime job can only be debugged from its logs, so the
/// confinement tests put this string in their panic message. It separates
/// the two failure modes:
///
/// - no ACE (or a `set_grant` error): the DACL was never applied;
/// - ACE present but the integrity label is Medium/absent: the AppContainer
///   is blocked by Mandatory Integrity Control, not by the DACL.
#[must_use]
#[allow(dead_code)] // called from the Windows runtime tests
pub fn diagnose_path(path: &Path, sid: PSID) -> String {
    // Traverse is `FILE_TRAVERSE | FILE_READ_ATTRIBUTES`; printing the
    // mask (not just presence) distinguishes an ancestor we granted from
    // an unrelated ACE naming the same SID.
    const FILE_TRAVERSE: u32 = 0x20;
    let scan = ace_for(path, sid, DACL_SECURITY_INFORMATION);
    let label = mandatory_label_rid(path);
    let ancestors: Vec<String> = path
        .ancestors()
        .skip(1)
        .filter(|ancestor| !ancestor.as_os_str().is_empty())
        .map(|ancestor| {
            let scan = ace_for(ancestor, sid, DACL_SECURITY_INFORMATION);
            match scan.allow {
                Some((mask, flags)) => format!(
                    "{}={mask:#010X} flags={flags:#04X}{}{}",
                    ancestor.display(),
                    if mask & FILE_TRAVERSE != 0 {
                        ""
                    } else {
                        " (no-traverse)"
                    },
                    if flags & INHERIT_ONLY_ACE != 0 {
                        " (inherit-only)"
                    } else {
                        ""
                    }
                ),
                None => format!("{}=none", ancestor.display()),
            }
        })
        .collect();
    let write_bit = scan.allow.is_some_and(|(mask, flags)| {
        mask & FILE_GENERIC_WRITE != 0 && flags & INHERIT_ONLY_ACE == 0
    });

    format!(
        "path={} exists={} allow={:?} deny={:?} has_write={} label_rid={:?} ancestors=[{}]",
        path.display(),
        path.exists(),
        scan.allow
            .map(|(mask, flags)| format!("0x{mask:08X}/flags=0x{flags:02X}")),
        scan.deny
            .map(|(mask, flags)| format!("0x{mask:08X}/flags=0x{flags:02X}")),
        write_bit,
        label,
        ancestors.join(", ")
    )
}

/// What the DACL says about one SID: the first allow ACE and the first
/// deny ACE, with their flags. `INHERIT_ONLY_ACE` (0x08) matters: such an
/// ACE does not apply to the object itself.
#[derive(Debug, Clone, Copy)]
struct AceScan {
    allow: Option<(u32, u8)>,
    deny: Option<(u32, u8)>,
}

/// `ACCESS_DENIED_ACE_TYPE`; windows-sys does not export the constant.
const ACCESS_DENIED_ACE_TYPE: u8 = 1;

/// Scan the DACL for ACEs naming `sid`.
fn ace_for(path: &Path, sid: PSID, information: u32) -> AceScan {
    let wide_path = wide_os(path.as_os_str());
    let mut dacl: *mut ACL = ptr::null_mut();
    let mut descriptor: PSECURITY_DESCRIPTOR = ptr::null_mut();
    // SAFETY: the path is NUL-terminated; `dacl` and `descriptor` are
    // valid out pointers. The DACL argument is reused for the SACL when
    // `information` asks for a label.
    let error = unsafe {
        GetNamedSecurityInfoW(
            wide_path.as_ptr(),
            SE_FILE_OBJECT,
            information,
            ptr::null_mut(),
            ptr::null_mut(),
            if information == DACL_SECURITY_INFORMATION {
                &raw mut dacl
            } else {
                ptr::null_mut()
            },
            if information == DACL_SECURITY_INFORMATION {
                ptr::null_mut()
            } else {
                &raw mut dacl
            },
            &raw mut descriptor,
        )
    };
    if error != windows_sys::Win32::Foundation::ERROR_SUCCESS || dacl.is_null() {
        if !descriptor.is_null() {
            // SAFETY: the descriptor is owned by this function.
            unsafe { LocalFree(descriptor as HLOCAL) };
        }
        return AceScan {
            allow: None,
            deny: None,
        };
    }

    let mut size: ACL_SIZE_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: `dacl` is a live ACL and `size` is a valid out pointer.
    let ok = unsafe {
        GetAclInformation(
            dacl,
            std::ptr::from_mut(&mut size).cast(),
            std::mem::size_of_val(&size) as u32,
            AclSizeInformation,
        )
    };
    let mut scan = AceScan {
        allow: None,
        deny: None,
    };
    if ok != 0 {
        for index in 0..size.AceCount {
            let mut ace: *mut c_void = ptr::null_mut();
            // SAFETY: `index` is below the ACE count just read.
            if unsafe { GetAce(dacl, index, &raw mut ace) } == 0 || ace.is_null() {
                continue;
            }
            // SAFETY: an access-allowed ACE begins with its header; the
            // SID starts at `SidStart` for both shapes inspected here.
            let header = unsafe { &*(ace.cast::<ACE_HEADER>()) };
            if header.AceType != ACCESS_ALLOWED_ACE_TYPE && header.AceType != ACCESS_DENIED_ACE_TYPE
            {
                continue;
            }
            let allowed = unsafe { &*(ace.cast::<ACCESS_ALLOWED_ACE>()) };
            let ace_sid = std::ptr::from_ref(&allowed.SidStart)
                .cast::<c_void>()
                .cast_mut();
            // SAFETY: both are valid SIDs for the duration of the call.
            if unsafe { EqualSid(ace_sid, sid) } != 0 {
                let entry = (allowed.Mask, header.AceFlags);
                if header.AceType == ACCESS_ALLOWED_ACE_TYPE {
                    if scan.allow.is_none() {
                        scan.allow = Some(entry);
                    }
                } else if scan.deny.is_none() {
                    scan.deny = Some(entry);
                }
            }
        }
    }

    // SAFETY: the descriptor is owned by this function; the ACL points
    // into it.
    unsafe { LocalFree(descriptor as HLOCAL) };
    scan
}

/// The mandatory integrity label RID (0x1000 Low, 0x2000 Medium, …).
fn mandatory_label_rid(path: &Path) -> Option<u32> {
    let wide_path = wide_os(path.as_os_str());
    let mut sacl: *mut ACL = ptr::null_mut();
    let mut descriptor: PSECURITY_DESCRIPTOR = ptr::null_mut();
    // SAFETY: the path is NUL-terminated and the out pointers are valid.
    let error = unsafe {
        GetNamedSecurityInfoW(
            wide_path.as_ptr(),
            SE_FILE_OBJECT,
            LABEL_SECURITY_INFORMATION,
            ptr::null_mut(),
            ptr::null_mut(),
            ptr::null_mut(),
            &raw mut sacl,
            &raw mut descriptor,
        )
    };
    if error != windows_sys::Win32::Foundation::ERROR_SUCCESS || sacl.is_null() {
        if !descriptor.is_null() {
            // SAFETY: the descriptor is owned by this function.
            unsafe { LocalFree(descriptor as HLOCAL) };
        }
        return None;
    }

    let mut size: ACL_SIZE_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: `sacl` is a live ACL and `size` is a valid out pointer.
    let ok = unsafe {
        GetAclInformation(
            sacl,
            std::ptr::from_mut(&mut size).cast(),
            std::mem::size_of_val(&size) as u32,
            AclSizeInformation,
        )
    };
    let mut found = None;
    if ok != 0 {
        for index in 0..size.AceCount {
            let mut ace: *mut c_void = ptr::null_mut();
            // SAFETY: `index` is below the ACE count just read.
            if unsafe { GetAce(sacl, index, &raw mut ace) } == 0 || ace.is_null() {
                continue;
            }
            // SAFETY: the header precedes every ACE body.
            let header = unsafe { &*(ace.cast::<ACE_HEADER>()) };
            if header.AceType != SYSTEM_MANDATORY_LABEL_ACE_TYPE {
                continue;
            }
            let label = unsafe { &*(ace.cast::<SYSTEM_MANDATORY_LABEL_ACE>()) };
            let label_sid = std::ptr::from_ref(&label.SidStart)
                .cast::<c_void>()
                .cast_mut();
            // SAFETY: the SID is part of the ACE; a label SID always has
            // at least one subauthority.
            let count = unsafe { *GetSidSubAuthorityCount(label_sid) };
            if count == 0 {
                continue;
            }
            // SAFETY: `count - 1` is a valid subauthority index.
            let rid = unsafe { *GetSidSubAuthority(label_sid, u32::from(count - 1)) };
            found = Some(rid);
            break;
        }
    }

    // SAFETY: the descriptor is owned by this function.
    unsafe { LocalFree(descriptor as HLOCAL) };
    found
}

/// The system roots a shell and its loader need.
fn system_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    let system_root =
        std::env::var_os("SystemRoot").map_or_else(|| PathBuf::from(r"C:\Windows"), PathBuf::from);
    roots.push(system_root.clone());
    roots.push(system_root.join("System32"));
    roots.push(system_root.join("SysWOW64"));
    for variable in ["ProgramFiles", "ProgramFiles(x86)", "ProgramW6432"] {
        if let Some(value) = std::env::var_os(variable) {
            roots.push(PathBuf::from(value));
        }
    }
    if let Some(local) = std::env::var_os("LOCALAPPDATA") {
        roots.push(PathBuf::from(local).join("Microsoft").join("WindowsApps"));
    }
    dedup(roots)
}

/// The directories on `PATH`, which hold the shell and its toolchain.
fn search_path_dirs() -> Vec<PathBuf> {
    let Some(path) = std::env::var_os("PATH") else {
        return Vec::new();
    };
    dedup(
        path.to_string_lossy()
            .split(';')
            .filter(|entry| !entry.trim().is_empty())
            .map(PathBuf::from)
            .collect(),
    )
}

fn dedup(paths: Vec<PathBuf>) -> Vec<PathBuf> {
    let mut unique = Vec::with_capacity(paths.len());
    for path in paths {
        if !unique.contains(&path) {
            unique.push(path);
        }
    }
    unique
}

fn wide(value: &str) -> Vec<u16> {
    OsStr::new(value).encode_wide().chain(Some(0)).collect()
}

fn wide_os(value: &OsStr) -> Vec<u16> {
    value.encode_wide().chain(Some(0)).collect()
}

fn last_error(operation: &str) -> SandboxError {
    let error = std::io::Error::last_os_error();
    SandboxError::CreationError(format!("{operation} failed: {error}"))
}

fn win32_error(operation: &str, code: u32) -> SandboxError {
    SandboxError::CreationError(format!(
        "{operation} failed: {}",
        std::io::Error::from_raw_os_error(code.cast_signed())
    ))
}

fn nt_error(operation: &str, status: i32) -> SandboxError {
    let code = unsafe { windows_sys::Win32::Foundation::RtlNtStatusToDosError(status) };
    SandboxError::CreationError(format!(
        "{operation} failed: NTSTATUS 0x{status:08X} ({})",
        std::io::Error::from_raw_os_error(code.cast_signed())
    ))
}
