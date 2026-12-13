//! The per-message ledger frame, end to end through the real binary.
//!
//! The budget questions the Terminal-Bench campaign could not answer from
//! Codape artifacts (`which turn spent 4 K thinking tokens? did the ceiling
//! cut the message or did the model stop?`) need one thing: the provider's
//! own `usage`/`stop_reason` on the stream, per message. This drives the
//! built binary against the scripted provider and asserts the frames are
//! there, shaped like the API's fields, and *before* the tool results of the
//! message they describe — the ordering a transcript writer keys its turn on.
//!
//!     cargo build -p codape-cli --bins
//!     cargo test -p codape-cli --test e2e_stream_message_stats

use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

fn workspace_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(|p| p.parent())
        .expect("workspace root")
        .to_path_buf()
}

fn start_provider() -> (std::process::Child, String) {
    let responses = workspace_root().join("tests/responses.json");
    assert!(
        responses.exists(),
        "missing fixture: {}",
        responses.display()
    );
    let mut child = Command::new(env!("CARGO_BIN_EXE_static-anthropic-server"))
        .args(["--port", "0", "--responses", &responses.to_string_lossy()])
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn provider");
    let stderr = child.stderr.take().expect("provider stderr");
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut reader = BufReader::new(stderr);
        let mut line = String::new();
        loop {
            line.clear();
            if reader.read_line(&mut line).unwrap_or(0) == 0 {
                return;
            }
            if let Some(rest) = line.strip_prefix("[static-anthropic-server] listening on ") {
                let _ = tx.send(rest.trim().to_string());
            }
        }
    });
    let address = rx
        .recv_timeout(Duration::from_secs(15))
        .expect("provider announced a port");
    (child, format!("http://{address}"))
}

#[test]
fn every_assistant_message_lands_a_stats_frame_before_its_tool_results() {
    let (mut provider, base_url) = start_provider();
    let home = tempfile::tempdir().expect("config home");
    std::fs::write(
        home.path().join("settings.json"),
        r#"{"config_version": 4, "telemetry_enabled": false}"#,
    )
    .expect("seed settings");
    let workspace = tempfile::tempdir().expect("workspace");
    let output = Command::new(env!("CARGO_BIN_EXE_codape"))
        .args([
            "-p",
            "--dangerously-skip-permissions",
            "--output-format",
            "stream-json",
            "record the glycan answer to answer.json",
        ])
        .current_dir(workspace.path())
        .env("ANTHROPIC_API_KEY", "mock")
        .env("ANTHROPIC_BASE_URL", &base_url)
        .env("ANTHROPIC_MODEL", "claude-sonnet-4-6")
        .env("CLAUDE_CONFIG_DIR", home.path())
        .env("CODAPE_LOG", "off")
        .stdin(Stdio::null())
        .output()
        .expect("run codape");
    let _ = provider.kill();

    let stream = String::from_utf8_lossy(&output.stdout).to_string();
    let frames: Vec<serde_json::Value> = stream
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect();

    // The scripted scenario makes a Write tool call: the message that issued
    // it must have a stats frame carrying the provider's own numbers.
    let stats = frames.iter().position(|f| {
        f["type"] == "assistant"
            && f["message"]["usage"].is_object()
            && f["message"]["stop_reason"].is_string()
            && f["message"]["content"]
                .as_array()
                .is_some_and(Vec::is_empty)
    });
    assert!(
        stats.is_some(),
        "no per-message stats frame in the stream; a consumer cannot attribute \
         spend or tell stop-from-ceiling from stop-by-choice\n{stream}"
    );
    let first_stats = stats.expect("checked above");
    // One stats frame per provider message: the scripted run answers twice
    // (the tool call, then the closing line), so both stop reasons appear —
    // an aggregate could not tell them apart, which is the whole point.
    let stops: Vec<&str> = frames
        .iter()
        .filter(|f| {
            f["type"] == "assistant"
                && f["message"]["usage"].is_object()
                && f["message"]["content"]
                    .as_array()
                    .is_some_and(Vec::is_empty)
        })
        .filter_map(|f| f["message"]["stop_reason"].as_str())
        .collect();
    assert!(
        stops.contains(&"tool_use") && stops.contains(&"end_turn"),
        "expected one stats frame per message with its own stop reason, got {stops:?}"
    );
    let spent = frames[first_stats]["message"]["usage"]["output_tokens"].clone();
    assert!(
        spent.as_u64().unwrap_or(0) > 0,
        "usage must carry numbers: {spent}"
    );
    // API spelling, same dual naming as the result frame.
    assert!(
        frames[first_stats]["message"]["usage"]
            .get("cache_read_input_tokens")
            .is_some()
    );

    // Order is the contract a writer keys turns on: the stats frame describes
    // the message that made the call, so it precedes that call's result.
    let result_at = frames.iter().position(|f| {
        f["type"] == "user"
            && f["message"]["content"]
                .as_array()
                .unwrap_or(&Vec::new())
                .iter()
                .any(|b| b["type"] == "tool_result")
    });
    if let Some(result_at) = result_at {
        assert!(
            first_stats < result_at,
            "a stats frame after the tool result belongs to no turn a writer \
             can reconstruct (stats@{first_stats}, first result@{result_at})"
        );
    }
}
