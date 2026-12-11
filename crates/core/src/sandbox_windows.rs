//! Windows filesystem and network isolation for sandboxed subprocesses.
//!
//! The Windows backend used to be a Job Object and nothing else: it bounded
//! CPU, memory and UI reach, but a child could still read and write anything
//! its user could and use the network. This module adds a real security
//! boundary on top:
//!
//! 1. A per-user **AppContainer profile** is created (or an existing one is
//!    derived) and its SID is the identity the child runs under. An
//!    AppContainer token contains the container SID instead of the user's SID,
//!    so ordinary user files are unreadable unless the container SID was
//!    granted access.
//! 2. The container SID is granted read/execute on the configured read and
//!    execute paths and read/write on the configured write paths with
//!    `SetEntriesInAclW` + `SetNamedSecurityInfoW`. System roots are granted
//!    best-effort; they normally already include `ALL APPLICATION PACKAGES`.
//! 3. No capabilities are placed in the token unless `allow_network` is set.
//!    Without the `internetClient` capability an AppContainer has no network
//!    access, which is how this backend denies the network.
//!
//! ## Two ways to create the process
//!
//! The documented Windows way to start a process in an AppContainer is a
//! `STARTUPINFOEX` carrying `PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES` and
//! `CreateProcessW(..., EXTENDED_STARTUPINFO_PRESENT, ...)`. It is implemented
//! by `AppContainer::spawn`, which is **test-only**: the stable-Rust
//! `std::process::Command` cannot pass a process attribute list, so no
//! production caller can use it. The Windows test calls it to exercise the
//! documented primitive.
//!
//! Production instead creates the child with `CREATE_SUSPENDED`, then
//! `AppContainer::restrict_suspended` replaces its primary token with an
//! AppContainer token before the first thread runs, and `AppContainer::resume`
//! lets it go. The token is created with the undocumented-but-long-standing
//! `CreateAppContainerToken` export from `kernelbase.dll`; the call is resolved
//! dynamically and the sandbox reports itself unavailable when it is missing.
//! This is the same mechanism Chromium used to attach a LowBox token to a
//! suspended process.
//!
//! Both paths share the profile, SID, capability and ACL policy in this module.
//!
//! ## What is pure and what is Windows-only
//!
//! `acl_plan`, `capability_names`, `quote_windows_arg` and
//! `build_command_line` are deliberately platform-independent: they encode
//! the policy and are unit-tested on macOS and Linux as well. Every Win32 call
//! is behind `cfg(windows)`.
//!
//! ## Verification status
//!
//! The Windows-gated tests that spawn a real process are run by the
//! `test-windows` CI job. That job is currently advisory while it builds a
//! stable history, so treat the AppContainer path as reviewed-only until it
//! passes there consistently.

#![allow(unsafe_code)]
#![cfg_attr(not(target_os = "windows"), allow(dead_code))]

use crate::sandbox::SandboxConfig;
use std::path::PathBuf;

/// The capability a container needs in order to reach the network.
///
/// It is deliberately absent by default: an AppContainer without it cannot
/// open outbound connections.
pub(crate) const INTERNET_CLIENT_CAPABILITY: &str = "internetClient";

/// What an ACL grant allows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum AclAccess {
    /// Traverse a directory in the path to something else.
    ///
    /// An AppContainer token does not carry `SeChangeNotifyPrivilege`, so it
    /// cannot bypass traverse checking: every ancestor of an allowed path has
    /// to grant `FILE_TRAVERSE` explicitly. This is not read or list access.
    Traverse,
    /// Read and execute (for a directory: list and traverse). No writes.
    ReadExecute,
    /// Read, execute and write.
    Modify,
}

impl AclAccess {
    /// Strength order used when two policy sources name the same path.
    const fn rank(self) -> u8 {
        match self {
            Self::Traverse => 0,
            Self::ReadExecute => 1,
            Self::Modify => 2,
        }
    }

    /// Whether this grant may be inherited by descendants.
    ///
    /// Traverse is deliberately not inheritable: it exists only to reach the
    /// granted path, not to widen access to everything below an ancestor.
    const fn inheritable(self) -> bool {
        !matches!(self, Self::Traverse)
    }
}

/// One path the container SID is granted access to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AclGrant {
    /// The path to change the DACL of.
    pub(crate) path: PathBuf,
    /// The access to grant.
    pub(crate) access: AclAccess,
    /// Whether the grant must also be applied to existing descendants.
    ///
    /// Inheritable ACEs cover files created *after* the grant. A workspace
    /// already full of files needs the walk or the container cannot read them.
    pub(crate) recursive: bool,
    /// Whether failure to change this path's DACL is survivable.
    ///
    /// System and `PATH` roots are best-effort: Windows system directories
    /// normally grant `ALL APPLICATION PACKAGES`, and a user may not be able
    /// to rewrite their DACL at all. The configured policy paths are required.
    pub(crate) best_effort: bool,
}

/// Build the ACL grants that confine a container.
///
/// Pure, so the policy can be read and tested on any host. The Win32 layer
/// supplies the platform's system roots and `PATH` directories; the test
/// supplies fixed ones.
///
/// Ordering is fixed (system roots, `PATH`, execute, read, write, working
/// directories) and duplicates are merged so the same path receives at most
/// one ACE and the strongest access wins.
///
/// There is deliberately **no blanket grant of the user's temp tree**: that
/// would hand every sandbox a shared, world-writable-by-low-integrity
/// directory. The Windows sandbox creates a private temp directory and names
/// it in `allowed_write_paths` instead.
#[must_use]
pub(crate) fn acl_plan(
    config: &SandboxConfig,
    system_roots: &[PathBuf],
    search_paths: &[PathBuf],
) -> Vec<AclGrant> {
    let mut grants: Vec<AclGrant> = Vec::new();

    for path in system_roots {
        push_path(&mut grants, path, AclAccess::ReadExecute, false, true);
    }
    for path in search_paths {
        push_path(&mut grants, path, AclAccess::ReadExecute, false, true);
    }
    for path in &config.allowed_exec_paths {
        push_path(&mut grants, path, AclAccess::ReadExecute, true, false);
    }
    for path in &config.allowed_read_paths {
        push_path(&mut grants, path, AclAccess::ReadExecute, true, false);
    }
    for path in &config.allowed_write_paths {
        push_path(&mut grants, path, AclAccess::Modify, true, false);
    }
    for path in &config.additional_working_dirs {
        push_path(&mut grants, path, AclAccess::Modify, true, false);
    }

    grants
}

/// Add a path and the traverse rights its ancestors need.
fn push_path(
    grants: &mut Vec<AclGrant>,
    path: &std::path::Path,
    access: AclAccess,
    recursive: bool,
    best_effort: bool,
) {
    push_grant(grants, path.to_path_buf(), access, recursive, best_effort);
    // Best-effort roots (the system directories and `PATH` entries) already
    // assume the platform grants the container access — that is what
    // "best-effort" means here, and it is true because those directories grant
    // ALL APPLICATION PACKAGES. Their ancestors are no different, and granting
    // each one costs a `SetNamedSecurityInfoW`; on the Windows CI runner `C:\`
    // alone took 252 seconds, plus 46s for `C:\hostedtoolcache` and 24s for
    // Chocolatey. Policy paths (the workspace and the private temp directory)
    // are the ones the container cannot otherwise reach, so only those get
    // their ancestor chain.
    if best_effort {
        return;
    }
    for ancestor in path.ancestors().skip(1) {
        // A relative path's last ancestor is the empty path; there is nothing
        // to grant there.
        if ancestor.as_os_str().is_empty() {
            continue;
        }
        // A drive root (`C:\`) grants ALL APPLICATION PACKAGES read and execute
        // on every supported Windows installation, and rewriting its DACL is
        // pathologically slow: one write took 194.7 seconds on the CI runner,
        // the single largest cost in creating a sandbox.
        if is_root_like(ancestor) {
            continue;
        }
        // Ancestors get traverse rights only, and are always best-effort: a
        // user cannot rewrite the DACL of `C:\` or another user's directory,
        // and failing the whole sandbox because of that would be wrong.
        push_grant(
            grants,
            ancestor.to_path_buf(),
            AclAccess::Traverse,
            false,
            true,
        );
    }
}

/// Strip a verbatim (`\\?\`) prefix from a path.
///
/// `std::fs::canonicalize` returns verbatim paths on Windows, and a DACL call
/// on `\\?\C:\` is not the same object as one on `C:\`: the grants would be
/// duplicated (one of them ineffective) and the verbatim root would be granted
/// in a way that can never succeed.
fn normalize_path(path: PathBuf) -> PathBuf {
    let text = path.as_os_str().to_string_lossy();
    if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
        return PathBuf::from(format!(r"\\{rest}"));
    }
    if let Some(rest) = text.strip_prefix(r"\\?\") {
        return PathBuf::from(rest);
    }
    path
}

/// Merge a grant into the plan, keeping one entry per path.
fn push_grant(
    grants: &mut Vec<AclGrant>,
    path: PathBuf,
    access: AclAccess,
    recursive: bool,
    best_effort: bool,
) {
    let path = normalize_path(path);
    if let Some(existing) = grants.iter_mut().find(|grant| grant.path == path) {
        if access.rank() > existing.access.rank() {
            existing.access = access;
        }
        existing.recursive |= recursive && access.inheritable();
        // If any source requires the path, the merge is required.
        existing.best_effort &= best_effort;
        return;
    }
    grants.push(AclGrant {
        path,
        access,
        recursive,
        best_effort,
    });
}

/// The capabilities an AppContainer token is given.
///
/// Pure: the only capability this backend ever grants is `internetClient`, and
/// only when the policy allows the network. Anything else would silently widen
/// the boundary.
#[must_use]
pub(crate) fn capability_names(config: &SandboxConfig) -> Vec<&'static str> {
    if config.allow_network {
        vec![INTERNET_CLIENT_CAPABILITY]
    } else {
        Vec::new()
    }
}

/// Quote one argument for the Windows command line.
///
/// `CreateProcessW` parses its command line itself; an argument containing a
/// space, tab or quote has to be wrapped in quotes and its backslashes/quotes
/// escaped the way `CommandLineToArgvW` expects.
#[must_use]
pub(crate) fn quote_windows_arg(arg: &str) -> String {
    let needs_quotes = arg.is_empty() || arg.contains([' ', '\t', '"']);
    if !needs_quotes {
        return arg.to_string();
    }

    let mut quoted = String::with_capacity(arg.len() + 2);
    quoted.push('"');
    let mut backslashes = 0usize;
    for ch in arg.chars() {
        match ch {
            '\\' => backslashes += 1,
            '"' => {
                // Backslashes before a quote are doubled, then the quote is
                // escaped.
                quoted.extend(std::iter::repeat_n('\\', backslashes * 2 + 1));
                quoted.push('"');
                backslashes = 0;
            }
            _ => {
                quoted.extend(std::iter::repeat_n('\\', backslashes));
                backslashes = 0;
                quoted.push(ch);
            }
        }
    }
    // Backslashes immediately before the closing quote are doubled.
    quoted.extend(std::iter::repeat_n('\\', backslashes * 2));
    quoted.push('"');
    quoted
}

/// Build the `lpCommandLine` for [`CreateProcessW`] from a program and
/// arguments.
#[must_use]
pub(crate) fn build_command_line(program: &str, args: &[String]) -> String {
    let mut line = quote_windows_arg(program);
    for arg in args {
        line.push(' ');
        line.push_str(&quote_windows_arg(arg));
    }
    line
}

/// Whether `path` is a filesystem root (`/`, `C:\`, or the `C:/` spelling the
/// cross-platform tests use).
///
/// `file_name()` is enough on Windows (a drive root has none) but not on a Unix
/// host, where `C:/` is an ordinary one-component relative path.
#[must_use]
fn is_root_like(path: &std::path::Path) -> bool {
    path.file_name().is_none() || path.components().count() <= 1
}

/// Whether an ACE mask grants every requested bit.
///
/// ACEs commonly store the generic bits (`GENERIC_READ`, `GENERIC_EXECUTE`,
/// `GENERIC_ALL`) rather than the specific rights they stand for. Comparing the
/// raw mask against `FILE_TRAVERSE | FILE_READ_ATTRIBUTES` therefore said "not
/// granted" for directories that already grant the container access, and every
/// sandbox creation rewrote them. `C:\` alone cost 238 seconds of
/// `SetNamedSecurityInfoW` on the Windows CI runner.
///
/// Pure, so the expansion is tested on every platform.
#[must_use]
pub(crate) const fn mask_covers(mask: u32, needed: u32) -> bool {
    const GENERIC_READ: u32 = 0x8000_0000;
    const GENERIC_WRITE: u32 = 0x4000_0000;
    const GENERIC_EXECUTE: u32 = 0x2000_0000;
    const GENERIC_ALL: u32 = 0x1000_0000;
    const READ_CONTROL: u32 = 0x0002_0000;
    const SYNCHRONIZE: u32 = 0x0010_0000;
    const FILE_READ_DATA: u32 = 0x0000_0001;
    const FILE_WRITE_DATA: u32 = 0x0000_0002;
    const FILE_APPEND_DATA: u32 = 0x0000_0004;
    const FILE_READ_EA: u32 = 0x0000_0008;
    const FILE_WRITE_EA: u32 = 0x0000_0010;
    const FILE_EXECUTE: u32 = 0x0000_0020;
    const FILE_READ_ATTRIBUTES: u32 = 0x0000_0080;
    const FILE_WRITE_ATTRIBUTES: u32 = 0x0000_0100;

    if mask & needed == needed || mask & GENERIC_ALL != 0 {
        return true;
    }
    let mut effective = mask;
    if mask & GENERIC_READ != 0 {
        effective |=
            FILE_READ_DATA | FILE_READ_EA | FILE_READ_ATTRIBUTES | READ_CONTROL | SYNCHRONIZE;
    }
    if mask & GENERIC_WRITE != 0 {
        effective |= FILE_WRITE_DATA
            | FILE_APPEND_DATA
            | FILE_WRITE_EA
            | FILE_WRITE_ATTRIBUTES
            | READ_CONTROL
            | SYNCHRONIZE;
    }
    if mask & GENERIC_EXECUTE != 0 {
        // `FILE_EXECUTE` is the directory form of `FILE_TRAVERSE`.
        effective |= FILE_EXECUTE | FILE_READ_ATTRIBUTES | READ_CONTROL | SYNCHRONIZE;
    }
    effective & needed == needed
}

// ─── Win32 implementation ───────────────────────────────────────────────────

#[cfg(target_os = "windows")]
mod imp;

#[cfg(target_os = "windows")]
pub(crate) use imp::AppContainer;

/// Whether the AppContainer runtime is available — always false off Windows.
#[cfg(not(target_os = "windows"))]
#[must_use]
pub(crate) const fn app_container_available() -> bool {
    false
}

#[cfg(target_os = "windows")]
pub(crate) use imp::app_container_available;

/// Describe a path's DACL and mandatory label for a failure message.
///
/// Windows only: the values it reports do not exist elsewhere.
#[cfg(target_os = "windows")]
/// Only the confinement tests call this (via `PlatformSandbox::diagnose`).
#[cfg(test)]
pub(crate) use imp::diagnose_path;

#[cfg(test)]
mod tests {
    use super::*;

    fn config() -> SandboxConfig {
        SandboxConfig {
            // Forward slashes so `Path::ancestors` behaves the same on the
            // macOS host these pure tests run on as it does on Windows.
            allowed_read_paths: vec![PathBuf::from("C:/work/project")],
            allowed_write_paths: vec![PathBuf::from("C:/work/project")],
            allowed_exec_paths: vec![PathBuf::from("C:/tools/bin")],
            additional_working_dirs: vec![PathBuf::from("C:/work/project")],
            allow_network: false,
            ..SandboxConfig::default()
        }
    }

    fn plan() -> Vec<AclGrant> {
        acl_plan(
            &config(),
            &[PathBuf::from("C:/Windows")],
            &[
                PathBuf::from("C:/tools/bin"),
                PathBuf::from("C:/Windows/System32/WindowsPowerShell/v1.0"),
            ],
        )
    }

    fn grant_for<'a>(plan: &'a [AclGrant], path: &str) -> &'a AclGrant {
        plan.iter()
            .find(|grant| grant.path.as_path() == std::path::Path::new(path))
            .unwrap_or_else(|| panic!("{path} should be granted"))
    }

    #[test]
    fn acl_plan_grants_read_execute_on_system_and_search_paths() {
        let plan = plan();
        for path in ["C:/Windows", "C:/Windows/System32/WindowsPowerShell/v1.0"] {
            let grant = grant_for(&plan, path);
            assert_eq!(grant.access, AclAccess::ReadExecute);
            assert!(!grant.recursive);
            assert!(grant.best_effort, "{path} should be best-effort");
        }
    }

    /// Best-effort roots already rely on the platform granting the container
    /// access, so they do not spend a DACL write on every ancestor. On the CI
    /// runner those ancestor writes were where the 480 seconds went.
    #[test]
    fn best_effort_roots_do_not_grant_their_ancestors() {
        let plan = plan();
        for ancestor in [
            "C:/Windows/System32/WindowsPowerShell",
            "C:/Windows/System32",
        ] {
            assert!(
                !plan
                    .iter()
                    .any(|grant| grant.path == std::path::Path::new(ancestor)),
                "{ancestor} is an ancestor of a search path and should not be granted"
            );
        }
    }

    /// Policy paths are the ones the container cannot otherwise reach, so
    /// their ancestor chain is still granted — except a drive root, which
    /// already grants ALL APPLICATION PACKAGES and costs minutes to rewrite.
    #[test]
    fn policy_paths_still_get_their_ancestor_traverse_grants() {
        let plan = plan();
        let grant = grant_for(&plan, "C:/work");
        assert_eq!(grant.access, AclAccess::Traverse);
        assert!(
            !plan
                .iter()
                .any(|grant| grant.path == std::path::Path::new("C:/")),
            "a drive root must never be rewritten"
        );
    }

    /// The generic bits stand for specific rights, so an ACE that grants
    /// `GENERIC_EXECUTE` already grants traverse and read-attributes.
    #[test]
    fn generic_ace_bits_cover_the_specific_rights_they_stand_for() {
        const GENERIC_READ: u32 = 0x8000_0000;
        const GENERIC_EXECUTE: u32 = 0x2000_0000;
        const GENERIC_ALL: u32 = 0x1000_0000;
        const FILE_TRAVERSE: u32 = 0x0000_0020;
        const FILE_READ_ATTRIBUTES: u32 = 0x0000_0080;
        let traverse = FILE_TRAVERSE | FILE_READ_ATTRIBUTES;

        assert!(mask_covers(traverse, traverse), "the specific bits match");
        assert!(mask_covers(GENERIC_EXECUTE, traverse));
        assert!(
            !mask_covers(GENERIC_READ, traverse),
            "GENERIC_READ covers read-attributes but not FILE_TRAVERSE, \
             which is the directory form of FILE_EXECUTE"
        );
        assert!(mask_covers(GENERIC_ALL, traverse));
        assert!(!mask_covers(0, traverse));
        assert!(
            !mask_covers(FILE_TRAVERSE, traverse),
            "traverse alone does not grant read-attributes"
        );
    }

    /// A path named by the policy is required even when it is also on `PATH`.
    #[test]
    fn acl_plan_treats_a_configured_exec_path_as_required() {
        let plan = plan();
        let grant = grant_for(&plan, "C:/tools/bin");
        assert_eq!(grant.access, AclAccess::ReadExecute);
        assert!(!grant.best_effort);
        assert!(grant.recursive, "an exec tree may already contain files");
    }

    #[test]
    fn acl_plan_grants_read_write_on_the_workspace() {
        let plan = plan();
        let grant = grant_for(&plan, "C:/work/project");
        assert_eq!(grant.access, AclAccess::Modify);
        assert!(grant.recursive, "existing files need the ACL walk");
        assert!(!grant.best_effort, "a policy path must be granted");
    }

    /// The user's whole temp tree is never granted: a sandbox gets a private
    /// temp directory named in its own policy instead.
    #[test]
    fn acl_plan_does_not_grant_the_user_temp_tree() {
        let plan = plan();
        assert!(
            !plan
                .iter()
                .any(|grant| grant.path == std::path::Path::new("C:/Users/me/AppData/Local/Temp")),
            "the shared temp tree must not be granted"
        );
    }

    /// Ancestors are traverse-only and best-effort, so a user who cannot
    /// rewrite `C:\`'s DACL does not lose the whole sandbox.
    #[test]
    fn acl_plan_treats_ancestors_as_best_effort() {
        let plan = plan();
        for path in ["C:/work", "C:/tools"] {
            let grant = grant_for(&plan, path);
            assert_eq!(grant.access, AclAccess::Traverse);
            assert!(
                grant.best_effort,
                "{path} is an ancestor; failing to grant it must not abort the sandbox"
            );
        }
    }

    /// `canonicalize` produces verbatim paths; the plan must fold them back so
    /// one path does not get two ACEs (one of them on `\\?\C:\`).
    #[test]
    fn acl_plan_normalizes_verbatim_paths() {
        let mut config = config();
        config.allowed_write_paths = vec![PathBuf::from(r"\\?\C:\work\project")];
        let plan = acl_plan(&config, &[], &[]);
        let grant = grant_for(&plan, "C:/work/project");
        assert_eq!(grant.access, AclAccess::Modify);
        assert!(
            !plan
                .iter()
                .any(|g| g.path.to_string_lossy().starts_with(r"\\?\")),
            "verbatim paths must not survive into the plan"
        );
    }

    /// An AppContainer token has no bypass-traverse privilege.
    #[test]
    fn acl_plan_grants_traverse_on_ancestors() {
        let plan = plan();
        for path in ["C:/work", "C:/tools"] {
            let grant = grant_for(&plan, path);
            assert_eq!(grant.access, AclAccess::Traverse);
            assert!(!grant.recursive, "traverse must not widen the subtree");
        }
    }

    /// Traverse is weaker than read/execute, so merging must not downgrade.
    #[test]
    fn acl_plan_keeps_the_strongest_access_for_a_shared_path() {
        let plan = plan();
        // C:/Windows is both a system root and an ancestor of a search path.
        let grant = grant_for(&plan, "C:/Windows");
        assert_eq!(grant.access, AclAccess::ReadExecute);
    }

    /// The workspace appears in three fields; it must not produce three ACEs.
    #[test]
    fn acl_plan_deduplicates_and_upgrades() {
        let plan = plan();
        let project = PathBuf::from("C:/work/project");
        let entries: Vec<&AclGrant> = plan.iter().filter(|grant| grant.path == project).collect();
        assert_eq!(entries.len(), 1, "duplicate ACL entries: {entries:?}");
        assert_eq!(entries[0].access, AclAccess::Modify);
    }

    #[test]
    fn no_network_means_no_capabilities() {
        assert!(capability_names(&config()).is_empty());
    }

    #[test]
    fn network_permission_grants_only_internet_client() {
        let mut config = config();
        config.allow_network = true;
        assert_eq!(capability_names(&config), vec!["internetClient"]);
    }

    #[test]
    fn command_line_quotes_arguments_with_spaces() {
        let line = build_command_line(
            r"C:\Program Files\PowerShell\pwsh.exe",
            &["-Command".to_string(), "Write-Output hi".to_string()],
        );
        assert_eq!(
            line,
            r#""C:\Program Files\PowerShell\pwsh.exe" -Command "Write-Output hi""#
        );
    }

    #[test]
    fn command_line_leaves_plain_arguments_alone() {
        assert_eq!(
            build_command_line("cmd.exe", &["/C".to_string(), "echo".to_string()]),
            "cmd.exe /C echo"
        );
    }

    #[test]
    fn command_line_escapes_quotes_and_trailing_backslashes() {
        assert_eq!(quote_windows_arg(r#"a"b"#), r#""a\"b""#);
        assert_eq!(
            quote_windows_arg(r"C:\dir with space\"),
            r#""C:\dir with space\\""#
        );
        assert_eq!(quote_windows_arg(""), r#""""#);
    }

    #[test]
    fn acl_plan_is_stable_order_for_the_same_input() {
        assert_eq!(plan(), plan());
    }

    #[cfg(target_os = "windows")]
    mod windows {
        use super::*;
        use std::ffi::OsString;

        /// A scratch tree outside `%TEMP%`, which the sandbox always grants.
        fn scratch(name: &str) -> PathBuf {
            let base = std::env::var_os("LOCALAPPDATA")
                .map(PathBuf::from)
                .unwrap_or_else(std::env::temp_dir);
            base.join(format!("codape-appcontainer-{}-{name}", std::process::id()))
        }

        /// The documented `STARTUPINFOEX` path, exercised on Windows.
        ///
        /// The container can write inside the granted directory and cannot
        /// write into a sibling `denied` directory that was never granted.
        #[test]
        fn spawn_in_container_confines_a_real_process() {
            if !app_container_available() {
                assert!(
                    std::env::var("CODAPE_REQUIRE_APP_CONTAINER").as_deref() != Ok("1"),
                    "AppContainer is unavailable on this runner but \
                     CODAPE_REQUIRE_APP_CONTAINER=1"
                );
                eprintln!("skipping: AppContainer APIs are not available");
                return;
            }

            let root = scratch("spawn");
            let allowed = root.join("allowed");
            let denied = root.join("denied");
            let _ = std::fs::remove_dir_all(&root);
            std::fs::create_dir_all(&allowed).unwrap();
            std::fs::create_dir_all(&denied).unwrap();

            let config = SandboxConfig {
                allowed_read_paths: vec![allowed.clone()],
                allowed_write_paths: vec![allowed.clone()],
                additional_working_dirs: vec![allowed.clone()],
                ..SandboxConfig::default()
            };
            let container = AppContainer::create(&config).unwrap();
            assert!(!container.sid().is_null());

            let system_root =
                std::env::var_os("SystemRoot").unwrap_or_else(|| OsString::from(r"C:\Windows"));
            let cmd = PathBuf::from(system_root).join("System32").join("cmd.exe");
            let script = format!(
                "echo inside> {} & echo outside> {}",
                allowed.join("inside.txt").display(),
                denied.join("outside.txt").display()
            );
            let child = match container.spawn(
                &cmd,
                &[OsString::from("/C"), OsString::from(script)],
                Some(&allowed),
            ) {
                Ok(child) => child,
                Err(error) => panic!(
                    "the container should spawn cmd.exe ({error}); {}",
                    diagnose_path(&cmd, container.sid())
                ),
            };
            let _ = child.wait();

            let acl = std::process::Command::new("icacls")
                .arg(&allowed)
                .output()
                .map_or_else(
                    |error| format!("<icacls failed: {error}>"),
                    |out| String::from_utf8_lossy(&out.stdout).into_owned(),
                );
            assert!(
                allowed.join("inside.txt").exists(),
                "the granted workspace was not writable; {}\nicacls:\n{acl}",
                diagnose_path(&allowed, container.sid())
            );
            assert!(
                !denied.join("outside.txt").exists(),
                "a path outside the policy was writable"
            );

            let _ = std::fs::remove_dir_all(&root);
        }
    }
}
