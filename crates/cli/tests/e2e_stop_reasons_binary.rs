//! Provider stop reasons and retry classification through the real binary.
//!
//! The engine's stop-reason branches (`pause_turn`, `max_tokens`, `refusal`)
//! were only ever exercised through a mock `ApiClient`. Here the static
//! provider answers them over HTTP/SSE, so the branch runs with the real
//! transport, the real engine loop, and the real headless output path. The
//! retry test counts the requests that reach the provider: a failure that is
//! not retryable must be sent exactly once.

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

fn workspace_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("crates/cli has a parent")
        .parent()
        .expect("workspace root")
        .to_path_buf()
}

/// Start the static provider.
fn start_static_provider() -> (Child, String) {
    start_static_provider_recording(None)
}

/// As [`start_static_provider`], optionally logging every request body it
/// serves so a test can count them.
fn start_static_provider_recording(record: Option<&Path>) -> (Child, String) {
    let responses = workspace_root().join("tests/responses.json");
    let mut args = vec![
        "--port".to_string(),
        "0".to_string(),
        "--responses".to_string(),
        responses.to_str().expect("responses path").to_string(),
    ];
    if let Some(path) = record {
        args.push("--record".to_string());
        args.push(path.to_str().expect("record path").to_string());
    }

    let mut child = Command::new(env!("CARGO_BIN_EXE_static-anthropic-server"))
        .args(&args)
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

fn run_headless(cwd: &Path, base_url: &str, prompt: &str) -> std::process::Output {
    let home = tempfile::tempdir().expect("config home");
    std::fs::write(
        home.path().join("settings.json"),
        r#"{"config_version": 4, "telemetry_enabled": false}"#,
    )
    .expect("settings");

    let mut child = Command::new(env!("CARGO_BIN_EXE_codape"))
        .args(["-p", "--dangerously-skip-permissions"])
        .current_dir(cwd)
        .env("ANTHROPIC_API_KEY", "mock")
        .env("ANTHROPIC_BASE_URL", base_url)
        .env("ANTHROPIC_MODEL", "claude-sonnet-4-6")
        .env("CLAUDE_CONFIG_DIR", home.path())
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
        .write_all(format!("{prompt}\n").as_bytes())
        .expect("write prompt");
    child.wait_with_output().expect("wait")
}

/// Run headless with `--output-format stream-json`, so the test can read the
/// `result` frame a host would receive.
fn run_headless_stream(cwd: &Path, base_url: &str, prompt: &str) -> std::process::Output {
    run_headless_stream_with_env(cwd, base_url, prompt, &[])
}

/// As [`run_headless_stream`], with extra environment variables.
fn run_headless_stream_with_env(
    cwd: &Path,
    base_url: &str,
    prompt: &str,
    env: &[(&str, &str)],
) -> std::process::Output {
    let home = tempfile::tempdir().expect("config home");
    std::fs::write(
        home.path().join("settings.json"),
        r#"{"config_version": 4, "telemetry_enabled": false}"#,
    )
    .expect("settings");

    let mut command = Command::new(env!("CARGO_BIN_EXE_codape"));
    command
        .args([
            "-p",
            "--dangerously-skip-permissions",
            "--output-format",
            "stream-json",
            "--no-session-persistence",
        ])
        .current_dir(cwd)
        .env("ANTHROPIC_API_KEY", "mock")
        .env("ANTHROPIC_BASE_URL", base_url)
        .env("ANTHROPIC_MODEL", "claude-sonnet-4-6")
        .env("CLAUDE_CONFIG_DIR", home.path())
        .env("CODAPE_LOG", "off")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (key, value) in env {
        command.env(key, value);
    }
    let mut child = command.spawn().expect("spawn codape");

    child
        .stdin
        .take()
        .expect("stdin")
        .write_all(format!("{prompt}\n").as_bytes())
        .expect("write prompt");
    child.wait_with_output().expect("wait")
}

#[test]
fn a_paused_turn_is_re_sent_and_the_resumed_answer_is_reported() {
    let dir = tempfile::tempdir().expect("workspace");
    let (mut provider, base_url) = start_static_provider();

    let output = run_headless(dir.path(), &base_url, "pause-turn-once please");

    let _ = provider.kill();
    let _ = provider.wait();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success(), "{stdout}");
    // The run reports the answer the *resumed* request produced, not the
    // partial text the paused one delivered.
    assert!(
        stdout.contains("Resumed after the provider pause."),
        "the paused turn was not resumed:\n{stdout}"
    );
    // The resumed run ends on `Completed`, so nothing is appended to the
    // answer. A `Resume` reaching the output would mean the loop reported the
    // pause as the end of the run.
    assert!(
        !stdout.contains("Query completed"),
        "the pause was reported as a finished turn:\n{stdout}"
    );
}

/// An answer cut off at the output ceiling with text but no tool call is not
/// the end of a turn: the engine asks the model to continue, and the
/// continued answer finishes the task. The truncated text still reaches the
/// host — it was produced — but the run is no longer reported as truncated.
#[test]
fn an_answer_cut_off_by_the_output_limit_is_continued_to_a_finished_task() {
    let dir = tempfile::tempdir().expect("workspace");
    let (mut provider, base_url) = start_static_provider();

    let output = run_headless(dir.path(), &base_url, "run out of output room");

    let _ = provider.kill();
    let _ = provider.wait();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success(), "{stdout}");
    // The truncated first answer is on the record, then the continuation.
    assert!(stdout.contains("The answer was cut off"), "{stdout}");
    assert!(
        stdout.contains("Continued after the cut-off"),
        "the cut-off answer was not continued:\n{stdout}"
    );
    assert!(
        !stdout.contains("TokenLimitStop"),
        "a continued run was still reported as truncated:\n{stdout}"
    );
}

/// A run whose every answer truncates — the model never escapes the ceiling
/// — ends as the failure it is, with the produced text on the frame. The
/// continuation is bounded; a host still has to be able to tell a truncated
/// run from a finished one.
#[test]
fn a_run_that_never_escapes_the_output_limit_reports_a_failed_result_frame() {
    let dir = tempfile::tempdir().expect("workspace");
    let (mut provider, base_url) = start_static_provider();

    let output = run_headless_stream(dir.path(), &base_url, "never enough output room");

    let _ = provider.kill();
    let _ = provider.wait();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success(), "{stdout}");

    let result = stdout
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .find(|frame| frame["type"] == "result")
        .unwrap_or_else(|| panic!("no result frame:\n{stdout}"));
    assert_eq!(
        result["subtype"], "error_max_output_tokens",
        "a truncated run reported itself as finished: {result}"
    );
    assert_eq!(
        result["is_error"], true,
        "a truncated run reported is_error: false: {result}"
    );
    // The text the model produced before it ran out still belongs to the
    // host: a failure status must not throw the answer away.
    assert!(
        result["result"]
            .as_str()
            .is_some_and(|text| text.contains("cut off")),
        "the truncated run dropped the text it produced: {result}"
    );
}

/// A run that spent its ceiling thinking and produced nothing is not a
/// truncated answer, and the host has to be able to tell.
///
/// Both arrive as `max_tokens` and both are failures, but they want different
/// remedies: a truncated answer wants a shorter answer, this one wants a
/// larger ceiling or a lower reasoning effort. Reporting the second as the
/// first is what two terminal-bench runs came back as — `error_max_output_tokens`
/// with zero text, which reads as "the model was cut off" when in fact the
/// model never wrote anything.
#[test]
fn a_run_that_spent_its_ceiling_thinking_reports_no_output() {
    let dir = tempfile::tempdir().expect("workspace");
    let (mut provider, base_url) = start_static_provider();

    // A 64K window with no room above the ceiling: there is nowhere to grow,
    // so the turn is reported instead of re-asked.
    let output = run_headless_stream_with_env(
        dir.path(),
        &base_url,
        "think-only-no-output",
        &[
            ("CODAPE_CONTEXT_WINDOW", "64000"),
            ("CODAPE_MAX_TOKENS", "32000"),
        ],
    );

    let _ = provider.kill();
    let _ = provider.wait();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success(), "{stdout}");

    let result = stdout
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .find(|frame| frame["type"] == "result")
        .unwrap_or_else(|| panic!("no result frame:\n{stdout}"));
    assert_eq!(
        result["subtype"], "error_no_output",
        "a thinking-only run reported itself as a truncated answer: {result}"
    );
    assert_eq!(result["is_error"], true, "{result}");
    // Nothing was produced, so nothing is passed off as the answer.
    assert!(
        result["result"]
            .as_str()
            .is_none_or(|text| !text.contains("cut off")),
        "a no-op run reported an answer it never produced: {result}"
    );
}

/// A no-op turn with room to grow is asked once more at a larger ceiling.
///
/// The distinction only earns its keep if the recoverable case is actually
/// recovered: a model that ran out of room thinking is exactly the case where
/// the next request can carry more.
#[test]
fn a_no_op_turn_is_re_asked_at_a_larger_ceiling() {
    let dir = tempfile::tempdir().expect("workspace");
    let (mut provider, base_url) = start_static_provider();

    // 200K window: half of it is 100K, so a 4 096-token ceiling has room to
    // double.
    let output = run_headless_stream_with_env(
        dir.path(),
        &base_url,
        "think-only-then-answer",
        &[
            ("CODAPE_CONTEXT_WINDOW", "200000"),
            ("CODAPE_MAX_TOKENS", "4096"),
        ],
    );

    let _ = provider.kill();
    let _ = provider.wait();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success(), "{stdout}");
    assert!(
        stdout.contains("Answered after a larger ceiling."),
        "the no-op turn was not re-asked with more room:\n{stdout}"
    );
}

/// A no-op turn is sent back once by the stall continuation.
///
/// The re-ask raises the ceiling for one request; if that request produces
/// nothing either, the headless driver re-submits the run once (the stall
/// continuation), and the continuation's turn starts back at the original
/// ceiling — the raise was a retry, not a decision. Here the continuation's
/// turn answers normally, so the run ends `success` with that answer; when
/// the continuation stalls too, the run still reports the no-op it was.
#[test]
fn a_no_op_turn_that_stays_a_no_op_is_reported_as_one() {
    let dir = tempfile::tempdir().expect("workspace");
    let bodies = dir.path().join("requests.jsonl");
    let (mut provider, base_url) = start_static_provider_recording(Some(&bodies));

    let output = run_headless_stream_with_env(
        dir.path(),
        &base_url,
        "think-only-always",
        &[
            ("CODAPE_CONTEXT_WINDOW", "200000"),
            ("CODAPE_MAX_TOKENS", "4096"),
        ],
    );

    let _ = provider.kill();
    let _ = provider.wait();

    let served = std::fs::read_to_string(&bodies).unwrap_or_default();
    assert_eq!(
        served.lines().count(),
        3,
        "expected the stalled turn (request + re-ask) and one continuation turn:\n{served}"
    );
    let ceilings: Vec<u64> = served
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .filter_map(|body| body["max_tokens"].as_u64())
        .collect();
    assert_eq!(ceilings.len(), 3, "a request carried no ceiling: {served}");
    // The stalled turn re-asked at a raised ceiling; the continuation turn
    // starts back at the original one.
    assert!(ceilings[1] > ceilings[0], "{ceilings:?}");
    assert_eq!(ceilings[2], ceilings[0], "{ceilings:?}");

    let stdout = String::from_utf8_lossy(&output.stdout);
    let result = stdout
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        // Two turns, two frames: the run's verdict is the LAST one — the
        // continuation's — not the stalled turn's.
        .rev()
        .find(|frame| frame["type"] == "result")
        .unwrap_or_else(|| panic!("no result frame:\n{stdout}"));
    // The continuation's answer is the run's answer: a stalled turn costs a
    // re-submission, not the run.
    assert_eq!(result["subtype"], "success", "{result}");
    assert_eq!(result["is_error"], false, "{result}");
}

/// When the stall continuation's own turn stalls too, the run still reports
/// the no-op it was — the continuation is bounded at one re-submission.
#[test]
fn a_stall_continuation_that_stalls_too_reports_the_no_op() {
    let dir = tempfile::tempdir().expect("workspace");
    let bodies = dir.path().join("requests.jsonl");
    let (mut provider, base_url) = start_static_provider_recording(Some(&bodies));

    let output = run_headless_stream_with_env(
        dir.path(),
        &base_url,
        "think-only-forever",
        &[
            ("CODAPE_CONTEXT_WINDOW", "200000"),
            ("CODAPE_MAX_TOKENS", "4096"),
        ],
    );

    let _ = provider.kill();
    let _ = provider.wait();

    let served = std::fs::read_to_string(&bodies).unwrap_or_default();
    assert_eq!(
        served.lines().count(),
        4,
        "expected two stalled turns, each a request plus one re-ask:\n{served}"
    );
    let ceilings: Vec<u64> = served
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .filter_map(|body| body["max_tokens"].as_u64())
        .collect();
    assert_eq!(ceilings.len(), 4, "a request carried no ceiling: {served}");
    assert!(ceilings[1] > ceilings[0], "{ceilings:?}");
    assert!(ceilings[3] > ceilings[2], "{ceilings:?}");

    let stdout = String::from_utf8_lossy(&output.stdout);
    let result = stdout
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .rev()
        .find(|frame| frame["type"] == "result")
        .unwrap_or_else(|| panic!("no result frame:\n{stdout}"));
    assert_eq!(result["subtype"], "error_no_output", "{result}");
    assert_eq!(result["is_error"], true, "{result}");
}

#[test]
fn a_refusal_is_a_finished_turn_not_an_error() {
    let dir = tempfile::tempdir().expect("workspace");
    let (mut provider, base_url) = start_static_provider();

    let output = run_headless(dir.path(), &base_url, "decline-this-request now");

    let _ = provider.kill();
    let _ = provider.wait();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success(), "{stdout}");
    assert_eq!(
        stdout.trim(),
        "I can't help with that.",
        "a refusal was decorated with an internal reason:\n{stdout}"
    );
}

// ── Retry classification ───────────────────────────────────────────────────

async fn read_body(socket: &mut TcpStream) -> serde_json::Value {
    let mut buffer = Vec::new();
    let header_end = loop {
        let mut chunk = [0u8; 1024];
        let read = socket.read(&mut chunk).await.expect("read");
        assert!(read > 0, "closed before headers");
        buffer.extend_from_slice(&chunk[..read]);
        if let Some(position) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
            break position + 4;
        }
    };
    let headers = String::from_utf8_lossy(&buffer[..header_end]).to_string();
    let length = headers
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse::<usize>().ok())
                .flatten()
        })
        .unwrap_or(0);
    while buffer.len() < header_end + length {
        let mut chunk = vec![0u8; length.max(1)];
        let read = socket.read(&mut chunk).await.expect("read body");
        assert!(read > 0, "closed before body");
        buffer.extend_from_slice(&chunk[..read]);
    }
    serde_json::from_slice(&buffer[header_end..header_end + length]).expect("request body")
}

/// A `400` is the provider's verdict on the request itself; retrying it would
/// only repeat it. Exactly one streaming request may reach the provider.
#[tokio::test(flavor = "multi_thread")]
async fn a_non_retryable_failure_is_requested_only_once() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let base_url = format!("http://{}", listener.local_addr().expect("addr"));
    let streaming = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let total = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let seen_streaming = std::sync::Arc::clone(&streaming);
    let seen_total = std::sync::Arc::clone(&total);
    let server = tokio::spawn(async move {
        loop {
            let Ok(Ok((mut socket, _))) =
                tokio::time::timeout(Duration::from_secs(20), listener.accept()).await
            else {
                break;
            };
            let body = read_body(&mut socket).await;
            seen_total.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if body["stream"].as_bool().unwrap_or(false) {
                seen_streaming.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
            let message = r#"{"type":"error","error":{"type":"invalid_request_error","message":"malformed request"}}"#;
            let response = format!(
                "HTTP/1.1 400 Bad Request\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{message}",
                message.len()
            );
            let _ = socket.write_all(response.as_bytes()).await;
            let _ = socket.shutdown().await;
        }
    });

    let dir = tempfile::tempdir().expect("workspace");
    let cwd = dir.path().to_path_buf();
    let base = base_url.clone();
    let output = tokio::task::spawn_blocking(move || run_headless(&cwd, &base, "hello there"))
        .await
        .expect("join");
    server.abort();
    let _ = server.await;

    assert_eq!(
        streaming.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "a 400 was retried: {} requests in total reached the provider",
        total.load(std::sync::atomic::Ordering::SeqCst)
    );
    // A failed stream is re-asked once as a plain request (streaming cannot be
    // resumed at an offset), and that second request is refused too. The side
    // request for a session title is the only other traffic.
    assert_eq!(
        total.load(std::sync::atomic::Ordering::SeqCst),
        3,
        "a non-retryable failure multiplied beyond the one streaming request, \
         its non-streaming re-ask, and the title request"
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stdout.contains("malformed request") || stderr.contains("malformed request"),
        "the provider's message was lost:\nstdout: {stdout}\nstderr: {stderr}"
    );
}

/// A retryable failure is retried: the same request goes out more than once
/// and the second answer completes the turn.
#[tokio::test(flavor = "multi_thread")]
async fn a_retryable_failure_is_requested_again() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let base_url = format!("http://{}", listener.local_addr().expect("addr"));
    let streaming = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let seen = std::sync::Arc::clone(&streaming);
    let server = tokio::spawn(async move {
        loop {
            let Ok(Ok((mut socket, _))) =
                tokio::time::timeout(Duration::from_secs(20), listener.accept()).await
            else {
                break;
            };
            let body = read_body(&mut socket).await;
            let is_streaming = body["stream"].as_bool().unwrap_or(false);
            if !is_streaming {
                // The title side request answers normally throughout.
                let text = r#"{"title":"Retry session"}"#;
                let message = format!(
                    r#"{{"id":"msg_title","type":"message","role":"assistant","content":[{{"type":"text","text":{}}}],"stop_reason":"end_turn","stop_sequence":null,"usage":{{"input_tokens":1,"output_tokens":1}}}}"#,
                    serde_json::to_string(text).expect("json")
                );
                let response = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{message}",
                    message.len()
                );
                let _ = socket.write_all(response.as_bytes()).await;
                let _ = socket.shutdown().await;
                continue;
            }
            if seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                let _ = socket
                    .write_all(
                        b"HTTP/1.1 503 Service Unavailable\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
                    )
                    .await;
            } else {
                let events = text_stream("Answer after the retry.");
                socket
                    .write_all(
                        format!(
                            "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{events}",
                            events.len()
                        )
                        .as_bytes(),
                    )
                    .await
                    .ok();
            }
            let _ = socket.shutdown().await;
        }
    });

    let dir = tempfile::tempdir().expect("workspace");
    let cwd = dir.path().to_path_buf();
    let base = base_url.clone();
    let output = tokio::task::spawn_blocking(move || run_headless(&cwd, &base, "hello there"))
        .await
        .expect("join");
    server.abort();
    let _ = server.await;

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success(), "{stdout}");
    assert!(
        streaming.load(std::sync::atomic::Ordering::SeqCst) >= 2,
        "the 503 was not retried"
    );
    assert!(
        stdout.contains("Answer after the retry."),
        "the retried answer was lost:\n{stdout}"
    );
}

fn text_stream(text: &str) -> String {
    let delta = serde_json::json!({
        "type": "content_block_delta",
        "index": 0,
        "delta": {"type": "text_delta", "text": text},
    });
    format!(
        "event: content_block_start\n\
         data: {{\"type\":\"content_block_start\",\"index\":0,\"content_block\":{{\"type\":\"text\",\"text\":\"\"}}}}\n\n\
         event: content_block_delta\n\
         data: {delta}\n\n\
         event: content_block_stop\n\
         data: {{\"type\":\"content_block_stop\",\"index\":0}}\n\n\
         event: message_delta\n\
         data: {{\"type\":\"message_delta\",\"delta\":{{\"stop_reason\":\"end_turn\"}},\"usage\":{{\"input_tokens\":1,\"output_tokens\":1}}}}\n\n\
         event: message_stop\n\
         data: {{\"type\":\"message_stop\"}}\n\n"
    )
}
