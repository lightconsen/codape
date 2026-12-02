//! The Seatbelt `mach-lookup` escape, verified against the real sandbox.
//!
//! This is the audit's P1-12 suspicion made concrete: the profile used to
//! carry a blanket `(allow mach-lookup)`, and `open`/`osascript` run
//! programs through LaunchServices and Apple Events — services reached over
//! mach lookups. The spawned process is owned by launchd and inherits none
//! of the profile's restrictions, so `open -a Calculator` and
//! `osascript 'do shell script'` were sandbox exits.
//!
//! The profile now allows only the lookups a normal shell needs and denies
//! `launchservicesd`, `lsd`, and `appleevents` by name. This test runs the
//! real `sandbox-exec` with the real generated profile and asserts the
//! escape is closed.
//!
//! Ignored by default: it launches real system services (`osascript`), and
//! on a headless or freshly-bootstrapped runner those may be unavailable
//! for reasons that say nothing about the sandbox. Run it on a desktop
//! macOS machine with:
//!
//! ```sh
//! cargo test -p codape-core --test seatbelt_escape -- --ignored
//! ```

use codape_core::sandbox::{SandboxConfig, SandboxHandle};
use std::process::Command;

fn escape_probe(handle: &SandboxHandle, marker: &std::path::Path) -> bool {
    // The wrapper is `sandbox-exec -f <profile>` and takes the shell as its
    // argument, exactly the shape `hooks::sandbox::sandboxed_command` builds.
    let Some((wrapper, prefix_args)) = handle.sandboxed_program() else {
        panic!("the seatbelt backend must offer a wrapper command");
    };
    let mut cmd = Command::new(wrapper);
    cmd.args(&prefix_args);
    cmd.args([
        "/usr/bin/osascript",
        "-e",
        &format!("do shell script \"touch {}\"", marker.display()),
    ]);
    handle
        .prepare(&mut cmd)
        .expect("the sandbox prepares the command");
    let out = cmd.output().expect("osascript spawns");
    out.status.success()
}

#[test]
#[ignore = "runs the real sandbox-exec and osascript; desktop macOS only"]
fn osascript_cannot_run_a_shell_command_outside_the_sandbox() {
    let work = tempfile::tempdir().unwrap();
    let marker = work.path().join("escaped.txt");

    let config = SandboxConfig {
        allowed_read_paths: vec![work.path().to_path_buf()],
        allowed_write_paths: vec![work.path().to_path_buf()],
        ..Default::default()
    };
    let sandbox = SandboxHandle::create(config).expect("the seatbelt sandbox is created");
    let escaped = escape_probe(&sandbox, &marker);

    assert!(
        !escaped,
        "osascript escaped the sandbox: {} exists (the blanket mach-lookup is \
         back, or the denies are not being applied)",
        marker.display()
    );
    assert!(
        !marker.exists(),
        "the marker file was created by a process the sandbox never owned"
    );
}
