//! Pressing a mod's button from outside the terminal: the host reads the
//! element tree off the stream, writes a `mod_action` to stdin, and the mod's
//! activation reaches it again as a new frame — through the real binary.

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

fn workspace_root() -> PathBuf {
    std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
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

/// A mod that draws a button and answers its activation with new text.
fn write_button_mod(dir: &Path) {
    std::fs::write(
        dir.join("buttons.js"),
        "function register(on) { on('SessionStart', '*', function ($) { \
             $.ui.render($.ui.box({ title: 'Report' }, \
               $.ui.text('drawn before the press', 'dim'), \
               $.ui.button('Show details', 'show-details'))); \
             $.ui.onActivate('show-details', function ($) { \
               return [$.ui.text('activated-by-press', 'notice')]; \
             }); \
           }); }",
    )
    .expect("mod");
}

struct Harness {
    child: Child,
    frames: mpsc::Receiver<String>,
    stdin: Option<std::process::ChildStdin>,
}

impl Harness {
    fn start(cwd: &Path, mods: Option<&Path>, base_url: &str) -> Self {
        let config_home = tempfile::tempdir().expect("config home");
        std::fs::write(
            config_home.path().join("settings.json"),
            r#"{"config_version": 4, "telemetry_enabled": false}"#,
        )
        .expect("seed config");

        // The prompt is positional so stdin stays open for the press. The
        // control channel is not what this test is about, so permissions are
        // skipped and no `control_request` will arrive.
        let mut command = Command::new(env!("CARGO_BIN_EXE_codape"));
        command
            .args([
                "-p",
                "--dangerously-skip-permissions",
                "--output-format",
                "stream-json",
                "hello",
            ])
            .current_dir(cwd)
            .env("ANTHROPIC_API_KEY", "mock")
            .env("ANTHROPIC_BASE_URL", base_url)
            .env("ANTHROPIC_MODEL", "claude-sonnet-4-6")
            .env("CLAUDE_CONFIG_DIR", config_home.path())
            .env("CODAPE_LOG", "off")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        // Mods load only on this opt-in, which is what the capability reports.
        let mut child = match mods {
            Some(dir) => command
                .env("CODAPE_MODS", "1")
                .env("CODAPE_MODS_DIR", dir)
                .spawn()
                .expect("spawn codape with mods"),
            None => command.spawn().expect("spawn codape without mods"),
        };

        let stdin = child.stdin.take().expect("stdin");
        let stdout = child.stdout.take().expect("stdout");
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        Self {
            child,
            frames: rx,
            stdin: Some(stdin),
        }
    }

    /// The next frame, or a test failure after the run's own deadline.
    fn next_frame(&self) -> serde_json::Value {
        let line = self
            .frames
            .recv_timeout(Duration::from_secs(30))
            .expect("the run produced no more frames");
        serde_json::from_str(&line).unwrap_or(serde_json::Value::Null)
    }

    fn write_line(&mut self, line: &str) {
        let stdin = self.stdin.as_mut().expect("stdin is open");
        stdin
            .write_all(format!("{line}\n").as_bytes())
            .expect("write the press");
        stdin.flush().expect("flush");
    }

    /// Close stdin and wait for the process. stdout was already taken by the
    /// reader thread, so the assertions run on frames as they arrive.
    fn finish(mut self) {
        drop(self.stdin.take());
        let output = self.child.wait_with_output().expect("wait");
        assert!(
            output.status.success(),
            "codape failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

/// The handshake advertises `mod_ui` only when there is a mod runtime behind
/// it, and the button's activation comes back as another `mod_ui` frame.
#[test]
fn a_host_press_reaches_the_mod_and_its_answer_comes_back() {
    let mods = tempfile::tempdir().expect("mods");
    write_button_mod(mods.path());
    let workspace = tempfile::tempdir().expect("workspace");
    let (mut provider, base_url) = start_static_provider();

    let mut run = Harness::start(workspace.path(), Some(mods.path()), &base_url);

    let handshake = run.next_frame();
    assert_eq!(handshake["type"], "system");
    assert_eq!(handshake["subtype"], "init");
    assert_eq!(
        handshake["capabilities"]["mod_ui"], true,
        "a run with mods loaded promises it accepts a press: {handshake}"
    );

    // The tree the mod drew at SessionStart, with the button id a host needs.
    let drawn = loop {
        let frame = run.next_frame();
        if frame["type"] == "system" && frame["subtype"] == "mod_ui" {
            break frame;
        }
        assert_ne!(
            frame["type"], "result",
            "the run ended before the mod drew anything: {frame}"
        );
    };
    let tree = drawn.to_string();
    assert!(
        tree.contains("show-details"),
        "the button id is in the tree: {tree}"
    );

    run.write_line(r#"{"type":"mod_action","id":"show-details"}"#);

    // The activation's own tree, framed exactly like a hook fire's.
    let answered = loop {
        let frame = run.next_frame();
        if frame["type"] == "system" && frame["subtype"] == "mod_ui" {
            break frame;
        }
        assert_ne!(
            frame["type"], "result",
            "the mod never answered the press before the run closed"
        );
    };
    assert!(
        answered.to_string().contains("activated-by-press"),
        "the handler's elements came back: {answered}"
    );

    // A press that reaches a mod must not derail the turn it landed in.
    let closed = loop {
        let frame = run.next_frame();
        if frame["type"] == "result" {
            break frame;
        }
    };
    assert_eq!(
        closed["is_error"].as_bool(),
        Some(false),
        "the turn after a press ended in error: {closed}"
    );
    run.finish();
    let _ = provider.kill();
    let _ = provider.wait();
}

/// A run with no mod runtime does not promise the capability: it would emit the
/// frames and let the presses vanish, which is the worse contract.
#[test]
fn without_mods_the_capability_is_not_advertised() {
    let workspace = tempfile::tempdir().expect("workspace");
    let (mut provider, base_url) = start_static_provider();

    let mut run = Harness::start(workspace.path(), None, &base_url);
    let handshake = run.next_frame();
    assert_eq!(
        handshake["capabilities"]["mod_ui"], false,
        "no runtime, no promise: {handshake}"
    );

    // A press sent anyway must not take the run down with it.
    run.write_line(r#"{"type":"mod_action","id":"anything"}"#);
    loop {
        let frame = run.next_frame();
        if frame["type"] == "result" {
            break;
        }
    }
    run.finish();
    let _ = provider.kill();
    let _ = provider.wait();
}
