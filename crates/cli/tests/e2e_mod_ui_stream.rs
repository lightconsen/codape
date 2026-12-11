//! A mod's UI through the real binary's stream-json output: the element tree
//! crosses the worker boundary and is emitted as a `mod_ui` system frame.

use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

fn workspace_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("crates/cli has a parent")
        .parent()
        .expect("workspace root")
        .to_path_buf()
}

fn start_static_provider() -> (Child, String) {
    let responses = workspace_root().join("tests/responses.json");
    let mut child = Command::new(env!("CARGO_BIN_EXE_static-anthropic-server"))
        .args([
            "--port",
            "0",
            "--responses",
            responses.to_str().expect("responses path"),
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn static provider");

    let stderr = child.stderr.take().expect("server stderr");
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut announced = false;
        for line in BufReader::new(stderr).lines().map_while(Result::ok) {
            if !announced && let Some(address) = line.split("listening on ").nth(1) {
                let _ = tx.send(address.trim().to_string());
                announced = true;
            }
        }
    });
    let address = rx
        .recv_timeout(Duration::from_secs(10))
        .expect("static provider did not announce its address");
    (child, format!("http://{address}"))
}

#[test]
fn a_mod_ui_tree_reaches_the_stream_json_host() {
    let mods = tempfile::tempdir().expect("mods");
    std::fs::write(
        mods.path().join("hello.js"),
        "function register(on) { on('SessionStart', '*', function ($) { \
         $.ui.render($.ui.text('mod-says-hi')); }); }",
    )
    .expect("mod");
    let workspace = tempfile::tempdir().expect("workspace");
    let config_home = tempfile::tempdir().expect("config home");
    std::fs::write(
        config_home.path().join("settings.json"),
        r#"{"config_version": 4, "telemetry_enabled": false}"#,
    )
    .expect("settings");
    let (mut provider, base_url) = start_static_provider();

    let mut child = Command::new(env!("CARGO_BIN_EXE_codape"))
        .args([
            "-p",
            "--dangerously-skip-permissions",
            "--output-format",
            "stream-json",
        ])
        .current_dir(workspace.path())
        .env("ANTHROPIC_API_KEY", "mock")
        .env("ANTHROPIC_BASE_URL", &base_url)
        .env("ANTHROPIC_MODEL", "claude-sonnet-4-6")
        .env("CLAUDE_CONFIG_DIR", config_home.path())
        .env("CODAPE_MODS", "1")
        .env("CODAPE_MODS_DIR", mods.path())
        .env("CODAPE_LOG", "off")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn codape");
    child
        .stdin
        .take()
        .expect("stdin")
        .write_all(b"hello\n")
        .expect("write prompt");
    let output = child.wait_with_output().expect("wait");

    let _ = provider.kill();
    let _ = provider.wait();
    assert!(
        output.status.success(),
        "codape failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let frame = stdout
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .find(|frame| frame.to_string().contains("mod-says-hi"))
        .unwrap_or_else(|| panic!("no mod UI frame in:\n{stdout}"));
    assert_eq!(frame["type"], "system");
    assert_eq!(frame["subtype"], "mod_ui");
    assert!(
        frame.to_string().contains("\"text\":\"mod-says-hi\""),
        "{frame}"
    );
}

fn surface_mod_js() -> String {
    "function register(on) { on('SessionStart', '*', function ($, e) { \
     $.ui.render($.ui.text('surface=' + e.surface \
     + ' interactive=' + e.surfaceCapabilities.interactive \
     + ' mouse=' + e.surfaceCapabilities.mouse)); }); }"
        .to_string()
}

fn run_headless(
    workspace: &std::path::Path,
    mods: &std::path::Path,
    args: &[&str],
    extra_env: &[(&str, &str)],
) -> String {
    let config_home = tempfile::tempdir().expect("config home");
    std::fs::write(
        config_home.path().join("settings.json"),
        r#"{"config_version": 4, "telemetry_enabled": false}"#,
    )
    .expect("settings");
    let (mut provider, base_url) = start_static_provider();
    let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_codape"));
    command
        .args(["-p"])
        .args(args)
        .current_dir(workspace)
        .env("ANTHROPIC_API_KEY", "mock")
        .env("ANTHROPIC_BASE_URL", &base_url)
        .env("ANTHROPIC_MODEL", "claude-sonnet-4-6")
        .env("CLAUDE_CONFIG_DIR", config_home.path())
        .env("CODAPE_MODS", "1")
        .env("CODAPE_MODS_DIR", mods)
        .env("CODAPE_LOG", "off")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    for (key, value) in extra_env {
        command.env(key, value);
    }
    let mut child = command.spawn().expect("spawn codape");
    child
        .stdin
        .take()
        .expect("stdin")
        .write_all(b"hello\n")
        .expect("write prompt");
    let output = child.wait_with_output().expect("wait");
    let _ = provider.kill();
    let _ = provider.wait();
    assert!(
        output.status.success(),
        "codape failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).to_string()
}

/// A host that says it is an editor gets believed — and the capabilities still
/// say what the stream carries, not what an editor could do.
#[test]
fn a_declared_surface_reaches_the_mod_over_stream_json() {
    let mods = tempfile::tempdir().expect("mods");
    std::fs::write(mods.path().join("surface.js"), surface_mod_js()).expect("mod");
    let workspace = tempfile::tempdir().expect("workspace");

    let stdout = run_headless(
        workspace.path(),
        mods.path(),
        &["--output-format", "stream-json"],
        &[("CODAPE_SURFACE", "ide")],
    );

    assert!(
        stdout.contains("surface=ide"),
        "the declared id reached the mod realm: {stdout}"
    );
    // stream-json has a press channel, so buttons mean something...
    assert!(
        stdout.contains("interactive=true"),
        "the control line makes a press real: {stdout}"
    );
    // ...and no pointer event ever crosses it.
    assert!(
        stdout.contains("mouse=false"),
        "a headless run has no mouse whatever the host is: {stdout}"
    );
}

/// Without the control channel there is nothing to press, and a text run says so
/// instead of reporting the terminal's affordances from behind a pipe.
#[test]
fn a_text_only_run_reports_no_press_channel() {
    let mods = tempfile::tempdir().expect("mods");
    std::fs::write(mods.path().join("surface.js"), surface_mod_js()).expect("mod");
    let workspace = tempfile::tempdir().expect("workspace");

    let stdout = run_headless(workspace.path(), mods.path(), &[], &[]);

    assert!(
        stdout.contains("surface=terminal"),
        "an undeclared headless run keeps its own id: {stdout}"
    );
    assert!(
        stdout.contains("interactive=false"),
        "no control channel, so no affordance is promised: {stdout}"
    );
    assert!(stdout.contains("mouse=false"), "and no pointer: {stdout}");
}

/// `--surface` is validated where the flag is parsed, so a typo is a startup error
/// rather than a silently different capability report for every mod.
#[test]
fn an_invalid_surface_id_is_refused_at_parse_time() {
    let workspace = tempfile::tempdir().expect("workspace");
    let mods = tempfile::tempdir().expect("mods");
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_codape"))
        .args(["-p", "--surface", "Web App", "hello"])
        .current_dir(workspace.path())
        .env("CODAPE_MODS_DIR", mods.path())
        .env("CODAPE_LOG", "off")
        .stdin(std::process::Stdio::null())
        .output()
        .expect("spawn");
    assert!(!output.status.success(), "a bad id should not start a run");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("not a usable surface id"),
        "the message should say what is wrong: {stderr}"
    );
}
