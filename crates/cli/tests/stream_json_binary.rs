//! `--output-format stream-json` against the real binary and the static mock
//! provider.
//!
//! The unit tests in `codape-events` cover the frame types; the in-process
//! REPL test covers the mapping with a mock API client. Neither proves that the
//! *binary* emits the protocol, so this test runs `codape -p
//! --output-format stream-json` as a child process and parses what a host
//! would actually receive: one JSON object per line, exactly one `result`.

use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

fn workspace_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("crates/cli has a parent")
        .parent()
        .expect("workspace root")
        .to_path_buf()
}

/// Start the static provider on an OS-assigned port and return the base URL.
///
/// The server announces the bound address on stderr; reading it there avoids
/// guessing a free port and racing another test for it. The reader keeps
/// draining stderr afterwards, because the server logs every request and would
/// block on a full pipe otherwise.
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
        .expect("spawn static-anthropic-server");

    let stderr = child.stderr.take().expect("server stderr");
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut announced = false;
        for line in BufReader::new(stderr).lines().map_while(Result::ok) {
            if !announced && let Some(address) = line.split("listening on ").nth(1) {
                let _ = tx.send(address.trim().to_string());
                announced = true;
            }
            // Keep reading after the announcement: the server logs every
            // request to stderr, and a full pipe would stop it.
        }
    });

    let address = rx
        .recv_timeout(Duration::from_secs(10))
        .expect("static provider did not announce its address");
    (child, format!("http://{address}"))
}

fn run_codape(cwd: &Path, base_url: &str) -> (String, String, i32) {
    let mut child = Command::new(env!("CARGO_BIN_EXE_codape"))
        .args([
            "-p",
            "--output-format",
            "stream-json",
            "--dangerously-skip-permissions",
        ])
        .current_dir(cwd)
        .env("ANTHROPIC_API_KEY", "mock")
        .env("ANTHROPIC_BASE_URL", base_url)
        .env("HOME", cwd)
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

    // Read both pipes concurrently: a full stderr pipe would block the child
    // while this thread is still reading stdout.
    let stdout_pipe = child.stdout.take().expect("stdout");
    let stderr_pipe = child.stderr.take().expect("stderr");
    let stdout_reader = std::thread::spawn(move || {
        let mut text = String::new();
        BufReader::new(stdout_pipe)
            .read_to_string(&mut text)
            .expect("read stdout");
        text
    });
    let stderr_reader = std::thread::spawn(move || {
        let mut text = String::new();
        BufReader::new(stderr_pipe)
            .read_to_string(&mut text)
            .expect("read stderr");
        text
    });

    let status = child.wait().expect("wait for codape");
    let stdout = stdout_reader.join().expect("stdout reader");
    let stderr = stderr_reader.join().expect("stderr reader");
    (stdout, stderr, status.code().unwrap_or(-1))
}

/// The answer must reach the host as frames, not only inside `result`.
///
/// The engine task hands the engine back the moment it finishes, and events it
/// sent just before that can still be in the channel. Draining those without
/// the protocol sink appended their text to the answer and emitted nothing, so
/// a stream-json host could receive a `result` carrying the whole answer and no
/// `assistant`/`stream_event` frame at all. That was seen once on a loaded CI
/// runner and has not been reproduced locally — this stress run documents the
/// invariant and would catch a gross regression, but it does not force the
/// race, so passing it is not proof the bug is gone.
#[test]
fn every_rep_emits_protocol_frames_before_the_result() {
    let workspace = tempfile::tempdir().expect("temp workspace");
    let (mut provider, base_url) = start_static_provider();

    for rep in 0..8 {
        let (stdout, stderr, code) = run_codape(workspace.path(), &base_url);
        assert_eq!(code, 0, "rep {rep}: codape failed; stderr:\n{stderr}");
        let frames: Vec<serde_json::Value> = stdout
            .lines()
            .filter(|line| !line.trim().is_empty())
            .map(|line| {
                serde_json::from_str(line).unwrap_or_else(|error| {
                    panic!("rep {rep}: not one JSON object ({error}): {line}")
                })
            })
            .collect();
        assert!(
            frames.iter().any(|frame| {
                matches!(
                    frame["type"].as_str(),
                    Some("assistant" | "stream_event" | "user" | "system")
                )
            }),
            "rep {rep}: the answer arrived only in the result frame; frames: {frames:#?}"
        );
        let results = frames.iter().filter(|f| f["type"] == "result").count();
        assert_eq!(results, 1, "rep {rep}: expected exactly one result");
    }

    let _ = provider.kill();
    let _ = provider.wait();
}

/// The stream opens with the handshake, exactly once, as its first frame.
///
/// A host parses this frame before it has any typed model of the rest of the
/// stream, so its spelling is the contract: the `system`/`init` discriminants,
/// a `protocol_version` integer, and the capability keys a host branches on —
/// `stream_events` and `can_use_tool` here. `--dangerously-skip-permissions`
/// keeps approvals off the channel, yet the run still declares `can_use_tool`:
/// the capability says the *mechanism* is wired, not that a prompt occurred.
#[test]
fn the_stream_opens_with_the_handshake_frame() {
    let workspace = tempfile::tempdir().expect("temp workspace");
    let (mut provider, base_url) = start_static_provider();

    let (stdout, stderr, code) = run_codape(workspace.path(), &base_url);
    let _ = provider.kill();
    let _ = provider.wait();
    assert_eq!(code, 0, "codape failed; stderr:\n{stderr}");

    let frames: Vec<serde_json::Value> = stdout
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).expect("each line is JSON"))
        .collect();

    let inits: Vec<&serde_json::Value> = frames
        .iter()
        .filter(|frame| frame["type"] == "system" && frame["subtype"] == "init")
        .collect();
    assert_eq!(inits.len(), 1, "the handshake appears exactly once");
    assert_eq!(
        frames[0]["subtype"].as_str(),
        Some("init"),
        "the handshake is the first frame the host reads"
    );

    let init = inits[0];
    assert_eq!(
        init["protocol_version"], 1,
        "the handshake declares the protocol version"
    );
    let capabilities = init["capabilities"]
        .as_object()
        .expect("capabilities is an object");
    assert_eq!(
        capabilities.get("stream_events"),
        Some(&serde_json::json!(true))
    );
    assert_eq!(
        capabilities.get("can_use_tool"),
        Some(&serde_json::json!(true))
    );
    assert_eq!(
        capabilities.get("tool_input_in_stream"),
        Some(&serde_json::json!(false)),
        "the harness does not pass the verbose tool-input flag"
    );
    // The mode the run actually settled on, not the one someone typed. This harness
    // passes `--dangerously-skip-permissions`, so the truth is `bypass-permissions`:
    // read off the engine's live checker, after settings and the flags were applied.
    // `can_use_tool: true` above says the approval channel is wired; a host that
    // renders prompts needs this key to know this run will never use it.
    assert_eq!(
        init["permission_mode"].as_str(),
        Some("bypass-permissions"),
        "the handshake names the effective permission mode: {init}"
    );
}

#[test]
fn stream_json_writes_one_frame_per_line() {
    let workspace = tempfile::tempdir().expect("temp workspace");
    let (mut provider, base_url) = start_static_provider();

    let started = Instant::now();
    let (stdout, stderr, code) = run_codape(workspace.path(), &base_url);
    let _ = provider.kill();
    let _ = provider.wait();

    assert!(
        started.elapsed() < Duration::from_secs(60),
        "the binary did not finish"
    );
    assert_eq!(code, 0, "codape failed; stderr:\n{stderr}");
    assert!(
        !stdout.trim().is_empty(),
        "stream-json wrote nothing; stderr:\n{stderr}"
    );

    let frames: Vec<serde_json::Value> = stdout
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| {
            serde_json::from_str(line)
                .unwrap_or_else(|error| panic!("line is not one JSON object ({error}): {line}"))
        })
        .collect();

    let results: Vec<_> = frames
        .iter()
        .filter(|frame| frame["type"] == "result")
        .collect();
    assert_eq!(
        results.len(),
        1,
        "a turn must emit exactly one result; frames: {frames:#?}"
    );
    assert_eq!(results[0]["subtype"], "success");
    assert_eq!(results[0]["is_error"], false);
    assert!(
        results[0]["session_id"]
            .as_str()
            .is_some_and(|s| !s.is_empty()),
        "the result frame must name the session"
    );
    // `num_turns` is a measurement a host acts on, not a decorative field:
    // it bounds `--max-turns` and tells a supervisor whether a run answered
    // immediately or spent its budget working. Every closing frame used to
    // write a hardcoded 1, so a 30-call run looked like a single exchange.
    assert_eq!(
        results[0]["num_turns"], 1,
        "a plain question-and-answer run consumed exactly one model turn; result: {}",
        results[0]
    );

    // The protocol reports the turn as it happens; a text answer arrives as
    // streaming frames, not as one printed blob.
    assert!(
        frames.iter().any(|frame| {
            matches!(
                frame["type"].as_str(),
                Some("assistant" | "stream_event" | "user" | "system")
            )
        }),
        "no non-result protocol frame was emitted; frames: {frames:#?}"
    );
}

/// Reasoning reaches a stream-json host as its own delta, ahead of the answer.
///
/// The engine kept the thinking block for the provider round trip and emitted
/// nothing, so a host attached to the binary saw an answer with no reasoning
/// even when the provider sent a page of it. The frame carries the provider's
/// own `thinking_delta` shape, so a host that already understands an Anthropic
/// stream needs no new case.
#[test]
fn reasoning_reaches_the_host_as_its_own_delta() {
    let workspace = tempfile::tempdir().expect("temp workspace");
    let (mut provider, base_url) = start_static_provider();

    let mut child = Command::new(env!("CARGO_BIN_EXE_codape"))
        .args([
            "-p",
            "--output-format",
            "stream-json",
            "--dangerously-skip-permissions",
        ])
        .current_dir(workspace.path())
        .env("ANTHROPIC_API_KEY", "mock")
        .env("ANTHROPIC_BASE_URL", &base_url)
        .env("HOME", workspace.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn codape");

    child
        .stdin
        .take()
        .expect("stdin")
        .write_all(b"reason-then-answer\n")
        .expect("write prompt");

    let output = child.wait_with_output().expect("wait for codape");
    let _ = provider.kill();
    let _ = provider.wait();

    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).to_string();
    assert_eq!(output.status.code(), Some(0), "codape failed:\n{stderr}");

    let frames: Vec<serde_json::Value> = stdout
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| {
            serde_json::from_str(line)
                .unwrap_or_else(|error| panic!("line is not one JSON object ({error}): {line}"))
        })
        .collect();

    let thinking_at = frames.iter().position(|frame| {
        frame["type"] == "stream_event" && frame["event"]["delta"]["type"] == "thinking_delta"
    });
    let answer_at = frames.iter().position(|frame| {
        frame["type"] == "stream_event" && frame["event"]["delta"]["type"] == "text_delta"
    });
    let thinking_at = thinking_at.unwrap_or_else(|| {
        panic!("no thinking_delta frame; a host saw the answer alone: {frames:#?}")
    });
    let answer_at = answer_at.unwrap_or_else(|| panic!("no text_delta frame: {frames:#?}"));

    assert!(
        thinking_at < answer_at,
        "reasoning arrived after the answer it explains: {frames:#?}"
    );
    let reasoning = frames[thinking_at]["event"]["delta"]["thinking"]
        .as_str()
        .unwrap_or_default();
    assert!(
        reasoning.contains("say what I am considering"),
        "the reasoning text did not survive the frame: {reasoning}"
    );

    // The answer is still the answer: reasoning must not be mixed into it.
    let answered = frames[answer_at]["event"]["delta"]["text"]
        .as_str()
        .unwrap_or_default();
    assert!(
        !answered.contains("say what I am considering"),
        "reasoning leaked into the answer text: {answered}"
    );
}
