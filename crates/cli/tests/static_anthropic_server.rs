//! Static Anthropic Server integration tests — verifying the binary starts,
//! loads recorded responses, and serves them correctly.
//!
//! These tests correspond to the equivalence test plan:
//! E2E mock server with real LLM responses for deterministic testing.

use std::process::{Child, Command, Stdio};
use std::time::Duration;

/// Start the static-anthropic-server binary and return it with the port it
/// bound.
///
/// The port is read from the server rather than picked here and handed over:
/// finding a free port and then binding it later is a race, and under a full
/// workspace run another test wins it often enough to matter.
fn start_server() -> (Child, u16) {
    let responses_path =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/responses.json");

    assert!(
        responses_path.exists(),
        "responses file not found: {}",
        responses_path.display()
    );

    // Prefer pre-built binary to avoid cargo compilation overhead in tests
    let binary_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/debug/static-anthropic-server");

    let mut child = if binary_path.exists() {
        Command::new(&binary_path)
            .args([
                "--port",
                "0",
                "--responses",
                responses_path.to_str().unwrap(),
            ])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
    } else {
        Command::new("cargo")
            .args([
                "run",
                "--quiet",
                "--bin",
                "static-anthropic-server",
                "--",
                "--port",
                "0",
                "--responses",
                responses_path.to_str().unwrap(),
            ])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
    }
    .expect("failed to spawn static-anthropic-server");

    let stderr = child.stderr.take().expect("piped stderr");
    let port = read_bound_port(stderr);

    (child, port)
}

/// Read the port the server announces, then keep draining its log.
///
/// The server logs a line per request; a stderr pipe nobody reads fills up and
/// blocks it, so the reader stays for the life of the process.
fn read_bound_port(stderr: std::process::ChildStderr) -> u16 {
    use std::io::{BufRead, BufReader};

    let mut reader = BufReader::new(stderr);
    let mut port = None;
    let mut line = String::new();

    while reader.read_line(&mut line).unwrap_or(0) > 0 {
        if let Some(rest) = line.split("listening on ").nth(1)
            && let Some(found) = rest
                .trim()
                .rsplit(':')
                .next()
                .and_then(|value| value.parse::<u16>().ok())
        {
            port = Some(found);
            break;
        }
        line.clear();
    }

    let port = port.expect("the server did not announce a port");

    std::thread::spawn(move || {
        let mut sink = String::new();
        while reader.read_line(&mut sink).unwrap_or(0) > 0 {
            sink.clear();
        }
    });

    port
}

/// Wait for the server to be accepting connections.
async fn wait_for_server(port: u16, max_attempts: u32) {
    for _ in 0..max_attempts {
        if std::net::TcpStream::connect(format!("127.0.0.1:{port}")).is_ok() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    panic!("server did not start within {max_attempts} attempts");
}

// ═══════════════════════════════════════════════════════════════════════════
//  Tests
// ═══════════════════════════════════════════════════════════════════════════

#[tokio::test]
async fn static_server_loads_responses_and_serves_tool_use() {
    let (mut child, port) = start_server();

    let addr = format!("http://127.0.0.1:{port}/v1/messages");
    wait_for_server(port, 50).await;

    // Send a prompt that triggers a tool_use response (fibonacci -> Write)
    let body = serde_json::json!({
        "model": "K2.6",
        "messages": [{"role": "user", "content": "Add a recursive fibonacci function to src/lib.rs with unit tests."}],
        "max_tokens": 1024,
        "stream": true,
    });

    let client = reqwest::Client::new();
    let resp = client
        .post(&addr)
        .header("Content-Type", "application/json")
        .json(&body)
        .send()
        .await
        .expect("request failed");

    assert_eq!(resp.status(), 200);
    let text = resp.text().await.unwrap();

    // Should contain a Write tool_use block
    assert!(
        text.contains("tool_use"),
        "expected tool_use in response, got: {text}"
    );
    assert!(text.contains("Write"), "expected Write tool, got: {text}");
    assert!(
        text.contains("src/lib.rs"),
        "expected file path in tool input"
    );

    let _ = child.kill();
}

#[tokio::test]
async fn static_server_serves_recorded_text_after_tool_result() {
    let (mut child, port) = start_server();

    let addr = format!("http://127.0.0.1:{port}/v1/messages");
    wait_for_server(port, 50).await;

    // Send a prompt that simulates a tool_result already in history
    let body = serde_json::json!({
        "model": "K2.6",
        "messages": [
            {"role": "user", "content": "Add a recursive fibonacci function to src/lib.rs with unit tests."},
            {"role": "assistant", "content": [{"type": "tool_use", "id": "tool_01", "name": "Write", "input": {}}]},
            {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "tool_01", "content": "File written successfully."}]}
        ],
        "max_tokens": 1024,
        "stream": true,
    });

    let client = reqwest::Client::new();
    let resp = client
        .post(&addr)
        .header("Content-Type", "application/json")
        .json(&body)
        .send()
        .await
        .expect("request failed");

    assert_eq!(resp.status(), 200);
    let text = resp.text().await.unwrap();

    // Should contain the recorded static text response, not a hardcoded "Done!"
    assert!(
        text.contains("text_delta"),
        "expected text_delta in response, got: {text}"
    );
    // The recorded fibonacci text is much longer than the old 42-char placeholder
    let text_content = extract_text_from_sse(&text);
    assert!(
        text_content.len() > 100,
        "expected recorded LLM text (>100 chars), got only {} chars: {text_content}",
        text_content.len()
    );

    let _ = child.kill();
}

#[tokio::test]
async fn static_server_returns_404_for_non_messages_endpoint() {
    let (mut child, port) = start_server();

    let addr = format!("http://127.0.0.1:{port}/v1/models");
    wait_for_server(port, 50).await;

    let resp = reqwest::get(&addr).await.expect("request failed");
    assert_eq!(resp.status(), 404);

    let _ = child.kill();
}

#[tokio::test]
async fn static_server_json_schema_mode_returns_structured_output() {
    let (mut child, port) = start_server();

    let addr = format!("http://127.0.0.1:{port}/v1/messages");
    wait_for_server(port, 50).await;

    // Send a prompt that includes a json_schema in the system prompt
    let body = serde_json::json!({
        "model": "K2.6",
        "system": "You must respond with JSON matching this schema: {\"type\":\"object\",\"properties\":{\"greeting\":{\"type\":\"string\"}}}",
        "messages": [{"role": "user", "content": "Say hello"}],
        "max_tokens": 1024,
        "stream": true,
    });

    let client = reqwest::Client::new();
    let resp = client
        .post(&addr)
        .header("Content-Type", "application/json")
        .json(&body)
        .send()
        .await
        .expect("request failed");

    assert_eq!(resp.status(), 200);
    let text = resp.text().await.unwrap();
    assert!(
        text.contains("greeting"),
        "expected greeting in structured output, got: {text}"
    );

    let _ = child.kill();
}

#[tokio::test]
async fn static_server_simulates_error_for_error_trigger_prompt() {
    let (mut child, port) = start_server();

    let addr = format!("http://127.0.0.1:{port}/v1/messages");
    wait_for_server(port, 50).await;

    let body = serde_json::json!({
        "model": "K2.6",
        "messages": [{"role": "user", "content": "simulate error please"}],
        "max_tokens": 1024,
        "stream": true,
    });

    let client = reqwest::Client::new();
    let resp = client
        .post(&addr)
        .header("Content-Type", "application/json")
        .json(&body)
        .send()
        .await
        .expect("request failed");

    assert_eq!(resp.status(), 500);

    let _ = child.kill();
}

#[tokio::test]
async fn static_server_non_streaming_mode_returns_json() {
    let (mut child, port) = start_server();

    let addr = format!("http://127.0.0.1:{port}/v1/messages");
    wait_for_server(port, 50).await;

    let body = serde_json::json!({
        "model": "K2.6",
        "messages": [{"role": "user", "content": "Hello! Can you help me with coding?"}],
        "max_tokens": 1024,
        "stream": false,
    });

    let client = reqwest::Client::new();
    let resp = client
        .post(&addr)
        .header("Content-Type", "application/json")
        .json(&body)
        .send()
        .await
        .expect("request failed");

    assert_eq!(resp.status(), 200);
    assert_eq!(
        resp.headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok()),
        Some("application/json")
    );

    let json: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(json.get("type").unwrap(), "message");
    assert_eq!(json.get("role").unwrap(), "assistant");
    assert!(json.get("content").is_some());

    let _ = child.kill();
}

// ─── Helpers ──────────────────────────────────────────────────────────────

/// Extract text content from SSE response by concatenating text_delta events.
fn extract_text_from_sse(sse: &str) -> String {
    let mut result = String::new();
    for line in sse.lines() {
        if line.starts_with("data: ") {
            let json_str = line.trim_start_matches("data: ");
            if let Ok(value) = serde_json::from_str::<serde_json::Value>(json_str)
                && let Some(text) = value
                    .get("delta")
                    .and_then(|d| d.get("text"))
                    .and_then(|t| t.as_str())
            {
                result.push_str(text);
            }
        }
    }
    result
}

// ─── A script that did not load must not pretend to have loaded ────────────
//
// `StaticResponses::load` used to turn an unreadable or malformed file into an
// empty map, the server answered from its built-in scenarios, and the banner said
// `responses loaded from: <path>`. Every E2E that pointed at the wrong fixture was
// therefore indistinguishable from one that read it — and one suite was: the Python
// SDK E2E resolved `sdks/tests/responses.json`, a path that has never existed, and
// passed. These tests hold the new contract: named a script, got a script, or stop.

fn server_command(args: &[&str], cwd: Option<&std::path::Path>) -> std::process::Command {
    // Cargo exports the path of its own package's binaries to the integration tests
    // it runs. That is the binary built *for this run*, in whatever target directory
    // the caller picked — which is what `cargo llvm-cov` moves. Preferring it is what
    // keeps these tests off the build lock: with only the `cargo run` fallback they
    // each tried to rebuild the server and timed out at 20 s in the Coverage job.
    let from_cargo = std::env::var("CARGO_BIN_EXE_static-anthropic-server")
        .ok()
        .filter(|path| std::path::Path::new(path).exists());
    let prebuilt = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/debug/static-anthropic-server");
    let mut cmd = if let Some(path) = from_cargo.or_else(|| {
        prebuilt
            .exists()
            .then(|| prebuilt.to_string_lossy().into_owned())
    }) {
        let mut cmd = std::process::Command::new(path);
        cmd.args(args);
        cmd
    } else {
        // Last resort: `--manifest-path` because these tests set the server's working
        // directory to a tempdir, and cargo finds its workspace by walking up from the
        // cwd — without it the fallback dies on "could not find Cargo.toml" (exit 101).
        let manifest = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml");
        let mut cmd = std::process::Command::new("cargo");
        cmd.args([
            "run",
            "--quiet",
            "--locked",
            "--manifest-path",
            manifest.to_str().expect("utf-8 manifest path"),
            "--bin",
            "static-anthropic-server",
            "--",
        ]);
        cmd.args(args);
        cmd
    };
    if let Some(cwd) = cwd {
        cmd.current_dir(cwd);
    }
    cmd.stdout(Stdio::piped());
    cmd.stderr(Stdio::piped());
    cmd
}

/// Start the server, collect what it printed before it either exits or is killed.
///
/// Bounded: a server that never announces itself is a failure to report, not a
/// test to hang on.
fn startup_report(args: &[&str], cwd: Option<&std::path::Path>) -> (i32, String) {
    use std::io::{BufRead, BufReader};

    let mut child = server_command(args, cwd).spawn().expect("spawn server");
    let stderr = child.stderr.take().expect("piped stderr");
    let (tx, rx) = std::sync::mpsc::channel::<String>();
    let reader = std::thread::spawn(move || {
        let mut reader = BufReader::new(stderr);
        let mut line = String::new();
        while reader.read_line(&mut line).unwrap_or(0) > 0 {
            tx.send(line.clone()).ok();
            line.clear();
        }
    });
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    let mut lines = String::new();
    while std::time::Instant::now() < deadline {
        if let Ok(line) = rx.recv_timeout(Duration::from_millis(200)) {
            lines.push_str(&line);
            // Wait for the whole announcement, in whatever order it arrives: the
            // point of one test below is precisely which line comes first.
            if lines.contains("responses:") && lines.contains("http://") {
                break;
            }
        }
        if child.try_wait().expect("poll the server's exit").is_some() {
            // Drain whatever it managed to print on its way out.
            while let Ok(line) = rx.recv_timeout(Duration::from_millis(200)) {
                lines.push_str(&line);
            }
            break;
        }
    }
    // The exit status is read once, here, on every path: a server still running
    // when the assertions begin is a process nobody reaps, and a killed process has
    // no code on unix, which is what -1 below means for "it stayed up".
    let _ = child.kill();
    let code = child
        .wait()
        .ok()
        .and_then(|status| status.code())
        .unwrap_or(-1);
    let _ = reader.join();
    (code, lines)
}

fn write_script(dir: &std::path::Path, name: &str, body: &str) -> std::path::PathBuf {
    let path = dir.join(name);
    std::fs::write(&path, body).expect("write script");
    path
}

#[test]
fn a_script_that_cannot_be_read_stops_the_server() {
    let dir = tempfile::tempdir().expect("tempdir");
    let missing = dir.path().join("does-not-exist.json");
    let (code, report) = startup_report(
        &["--port", "0", "--responses", missing.to_str().unwrap()],
        Some(dir.path()),
    );
    assert_eq!(code, 1, "an unreadable script must stop it, got: {report}");
    assert!(
        report.contains("cannot read script"),
        "the error must name the problem, got: {report}"
    );
}

#[test]
fn a_malformed_script_names_the_file_and_the_error() {
    let dir = tempfile::tempdir().expect("tempdir");
    let script = write_script(dir.path(), "broken.json", r#"{"fibonacci": "#);
    let (code, report) = startup_report(
        &["--port", "0", "--responses", script.to_str().unwrap()],
        Some(dir.path()),
    );
    assert_eq!(code, 1, "truncated JSON must stop it, got: {report}");
    assert!(report.contains("not valid JSON"), "got: {report}");
    assert!(
        report.contains("broken.json"),
        "the message must say which file, got: {report}"
    );
}

#[test]
fn a_script_of_the_wrong_shape_is_refused_with_the_shape() {
    let dir = tempfile::tempdir().expect("tempdir");
    let array = write_script(dir.path(), "array.json", r#"["not", "a", "map"]"#);
    let (code, report) = startup_report(
        &["--port", "0", "--responses", array.to_str().unwrap()],
        Some(dir.path()),
    );
    assert_eq!(code, 1, "an array is not a script, got: {report}");
    assert!(report.contains("expected an object"), "got: {report}");

    let number = write_script(dir.path(), "number.json", r#"{"fibonacci": 42}"#);
    let (code, report) = startup_report(
        &["--port", "0", "--responses", number.to_str().unwrap()],
        Some(dir.path()),
    );
    assert_eq!(code, 1, "a non-text answer is not a script, got: {report}");
    assert!(
        report.contains("\"fibonacci\"") && report.contains("number"),
        "the message must name the key and what it held, got: {report}"
    );
}

#[test]
fn the_banner_counts_what_was_actually_read() {
    let dir = tempfile::tempdir().expect("tempdir");
    let script = write_script(dir.path(), "two.json", r#"{"hello": "hi", "bash": "ls"}"#);
    let (_, report) = startup_report(
        &["--port", "0", "--responses", script.to_str().unwrap()],
        Some(dir.path()),
    );
    assert!(
        report.contains("2 scripted answers"),
        "the banner must report the loaded count, got: {report}"
    );
    assert!(
        !report.contains("built-in scenarios only"),
        "a real script must not be described as built-ins, got: {report}"
    );
    // Ordering is part of the contract for a harness: it waits for `listening on`
    // to learn the port and starts spawning the agent immediately. A load report
    // printed after that line is a report the harness has not read when it acts.
    let loaded = report.find("scripted answers").expect("load report");
    let listening = report.find("listening on").expect("bind announcement");
    assert!(
        loaded < listening,
        "the load report must precede the bind announcement, got: {report}"
    );
}

#[test]
fn naming_no_script_keeps_the_built_in_scenarios_working() {
    // The other half of the rule: refusing is for a script that was asked for and
    // failed. A server started with no `--responses` is a documented mode.
    let dir = tempfile::tempdir().expect("tempdir");
    let (code, report) = startup_report(&["--port", "0"], Some(dir.path()));
    assert_eq!(
        code, -1,
        "with no script named it keeps running, stderr: {report}"
    );
    assert!(report.contains("listening on"), "got: {report}");
    assert!(
        report.contains("built-in scenarios only"),
        "and says so, got: {report}"
    );
}

/// The double used to decide streaming by looking for `"stream":true` in the raw
/// body, so the answer depended on the caller's JSON spacing rather than on the
/// request. A host probing with `json.dumps` (which writes `"stream": true`) got
/// plain text for a prompt that yields a tool call, and reasonably concluded the
/// trigger did not exist.
#[tokio::test]
async fn request_body_spacing_does_not_change_the_mode() {
    let (mut child, port) = start_server();
    wait_for_server(port, 50).await;
    let addr = format!("http://127.0.0.1:{port}/v1/messages");

    let body = serde_json::json!({
        "model": "K2.6",
        "max_tokens": 1024,
        "stream": true,
        "messages": [{"role": "user", "content": "run a command with sudo"}],
    });
    let client = reqwest::Client::new();

    // Compact, the way `serde_json` and therefore codape itself send it.
    let compact = client
        .post(&addr)
        .header("Content-Type", "application/json")
        .body(body.to_string())
        .send()
        .await
        .expect("compact request");
    let compact = compact.text().await.expect("compact body");

    // The same document with the spaces Python's default writer adds.
    let spaced = body
        .as_object()
        .expect("object")
        .into_iter()
        .map(|(key, value)| format!("\"{key}\": {value}"))
        .collect::<Vec<_>>()
        .join(", ");
    let spaced = client
        .post(&addr)
        .header("Content-Type", "application/json")
        .body(format!("{{{spaced}}}"))
        .send()
        .await
        .expect("spaced request");
    let spaced = spaced.text().await.expect("spaced body");

    assert!(
        compact.contains("tool_use"),
        "compact request lost the tool call: {compact}"
    );
    assert!(
        spaced.contains("tool_use"),
        "a space after the colon changed the model's answer: {spaced}"
    );
    assert!(
        spaced.contains("data:"),
        "the spaced request was not streamed: {spaced}"
    );

    let _ = child.kill();
}
