//! stream-json elicitation through the real binary: the engine's question
//! becomes a `control_request` (subtype `elicitation`) frame, and the host's
//! `control_response` on stdin answers it so the turn proceeds.

use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

fn workspace_root() -> std::path::PathBuf {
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

struct Outcome {
    saw_elicitation: bool,
    question_header: String,
    question_count: usize,
    reached_result: bool,
    result_is_error: bool,
}

/// Run a turn that elicits, answering with `cancel` or a selection.
fn run_with_elicitation(cwd: &Path, base_url: &str, prompt: &str, cancel: bool) -> Outcome {
    let config_home = tempfile::tempdir().expect("config home");
    std::fs::write(
        config_home.path().join("settings.json"),
        r#"{"config_version": 4, "telemetry_enabled": false}"#,
    )
    .expect("seed config");

    // The prompt is positional: stdin carries the control answer, and reading
    // a prompt from stdin to EOF would close the channel before any request.
    let mut child = Command::new(env!("CARGO_BIN_EXE_codape"))
        .args(["-p", "--output-format", "stream-json", prompt])
        .current_dir(cwd)
        .env("ANTHROPIC_API_KEY", "mock")
        .env("ANTHROPIC_BASE_URL", base_url)
        .env("ANTHROPIC_MODEL", "claude-sonnet-4-6")
        .env("CLAUDE_CONFIG_DIR", config_home.path())
        .env("CODAPE_LOG", "off")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn codape");

    let mut stdin = Some(child.stdin.take().expect("stdin"));
    let stdout = child.stdout.take().expect("stdout");
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if tx.send(line).is_err() {
                break;
            }
        }
    });

    let mut outcome = Outcome {
        saw_elicitation: false,
        question_header: String::new(),
        question_count: 0,
        reached_result: false,
        result_is_error: false,
    };
    loop {
        let line = rx
            .recv_timeout(Duration::from_secs(30))
            .expect("the turn produced no result frame");
        let frame: serde_json::Value =
            serde_json::from_str(&line).unwrap_or(serde_json::Value::Null);
        match frame["type"].as_str().unwrap_or_default() {
            "control_request" => {
                let request_id = frame["request_id"].as_str().expect("request id");
                let body = if frame["request"]["subtype"] == "elicitation" {
                    let first = !outcome.saw_elicitation;
                    outcome.saw_elicitation = true;
                    let questions = frame["request"]["questions"]
                        .as_array()
                        .expect("elicitation carries questions");
                    outcome.question_count = questions.len();
                    let header = questions[0]["header"]
                        .as_str()
                        .unwrap_or_default()
                        .to_string();
                    outcome.question_header.clone_from(&header);
                    // The re-ask can elicit again; answer the first, cancel any
                    // repeat so the run closes on the model's answer.
                    if cancel || !first {
                        serde_json::json!({"behavior": "cancel", "message": ""})
                    } else {
                        serde_json::json!({
                            "behavior": "respond",
                            "message": "",
                            "elicitation": {"answers": [
                                {"header": header, "selected": ["Continue"], "other_text": null}
                            ]}
                        })
                    }
                } else {
                    // A tool approval surfacing mid-run (the re-ask may reach
                    // for Bash): deny it so the turn still closes.
                    serde_json::json!({"behavior": "deny", "message": "test denies tools"})
                };
                let response = serde_json::json!({
                    "type": "control_response",
                    "response": {
                        "subtype": "success",
                        "request_id": request_id,
                        "response": body,
                    }
                });
                let pipe = stdin.as_mut().expect("stdin");
                pipe.write_all(format!("{response}\n").as_bytes())
                    .expect("write control response");
                pipe.flush().expect("flush");
            }
            "result" => {
                drop(stdin.take());
                outcome.reached_result = true;
                outcome.result_is_error = frame["is_error"].as_bool().unwrap_or(false);
                break;
            }
            _ => {}
        }
    }

    let status = child.wait().expect("wait");
    assert!(status.success(), "codape failed");
    let _ = child.kill();
    let _ = child.wait();
    outcome
}

#[test]
fn an_elicitation_response_lets_the_turn_proceed() {
    let dir = tempfile::tempdir().expect("workspace");
    let (mut provider, base_url) = start_static_provider();

    let outcome = run_with_elicitation(dir.path(), &base_url, "elicit a choice", false);

    let _ = provider.kill();
    let _ = provider.wait();
    assert!(
        outcome.saw_elicitation,
        "no elicitation control_request was emitted"
    );
    assert!(
        outcome.question_count >= 1,
        "the elicitation carried no question"
    );
    assert!(
        !outcome.question_header.is_empty(),
        "the question had no header"
    );
    assert!(
        outcome.reached_result,
        "the turn did not reach a result after the answer"
    );
    assert!(
        !outcome.result_is_error,
        "answering the elicitation ended the turn in error"
    );
}

#[test]
fn cancelling_an_elicitation_proceeds_gracefully() {
    let dir = tempfile::tempdir().expect("workspace");
    let (mut provider, base_url) = start_static_provider();

    let outcome = run_with_elicitation(dir.path(), &base_url, "elicit a choice", true);

    let _ = provider.kill();
    let _ = provider.wait();
    assert!(
        outcome.saw_elicitation,
        "no elicitation control_request was emitted"
    );
    assert!(
        outcome.reached_result,
        "a cancelled elicitation did not reach a result"
    );
    assert!(
        !outcome.result_is_error,
        "a cancelled elicitation ended the turn in error"
    );
}

/// A host whose stdin is closed can never answer a control_request. EOF must
/// cancel the elicitation so the turn still closes with a result frame
/// instead of waiting forever on a question nobody can hear.
#[test]
fn closed_stdin_cancels_an_elicitation_instead_of_hanging() {
    let dir = tempfile::tempdir().expect("workspace");
    let (mut provider, base_url) = start_static_provider();
    let config_home = tempfile::tempdir().expect("config home");
    std::fs::write(
        config_home.path().join("settings.json"),
        r#"{"config_version": 4, "telemetry_enabled": false}"#,
    )
    .expect("seed config");

    let mut child = Command::new(env!("CARGO_BIN_EXE_codape"))
        .args(["-p", "--output-format", "stream-json", "elicit a choice"])
        .current_dir(dir.path())
        .env("ANTHROPIC_API_KEY", "mock")
        .env("ANTHROPIC_BASE_URL", &base_url)
        .env("ANTHROPIC_MODEL", "claude-sonnet-4-6")
        .env("CLAUDE_CONFIG_DIR", config_home.path())
        .env("CODAPE_LOG", "off")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn codape");

    let stdout = child.stdout.take().expect("stdout");
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if tx.send(line).is_err() {
                break;
            }
        }
    });

    let result_is_error = loop {
        let line = rx
            .recv_timeout(Duration::from_secs(30))
            .expect("the turn hung with stdin closed instead of reaching a result");
        let frame: serde_json::Value =
            serde_json::from_str(&line).unwrap_or(serde_json::Value::Null);
        if frame["type"] == "result" {
            break frame["is_error"].as_bool().unwrap_or(false);
        }
    };

    let _ = child.kill();
    let _ = child.wait();
    let _ = provider.kill();
    let _ = provider.wait();

    assert!(
        !result_is_error,
        "a cancelled elicitation ended the turn in error"
    );
}

/// The handshake advertises the elicitation capability so a host knows it can
/// answer questions before any request arrives.
#[test]
fn the_handshake_advertises_elicitation() {
    let dir = tempfile::tempdir().expect("workspace");
    let (mut provider, base_url) = start_static_provider();

    let mut child = Command::new(env!("CARGO_BIN_EXE_codape"))
        .args(["-p", "--output-format", "stream-json", "hello"])
        .current_dir(dir.path())
        .env("ANTHROPIC_API_KEY", "mock")
        .env("ANTHROPIC_BASE_URL", &base_url)
        .env("ANTHROPIC_MODEL", "claude-sonnet-4-6")
        .env("CODAPE_LOG", "off")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn codape");
    let stdout = child.stdout.take().expect("stdout");
    let first = BufReader::new(stdout)
        .lines()
        .next()
        .expect("a first line")
        .expect("read line");
    let frame: serde_json::Value = serde_json::from_str(&first).expect("first line is JSON");
    let _ = child.kill();
    let _ = child.wait();
    let _ = provider.kill();
    let _ = provider.wait();

    assert_eq!(frame["type"], "system");
    assert_eq!(frame["subtype"], "init");
    assert_eq!(frame["capabilities"]["elicitation"], true);
}
