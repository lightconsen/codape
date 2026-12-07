//! The bridge worker's tests, beside the code they cover.

use super::*;
use crate::poller::{CapacityReport, SpawnMode, WorkAssignment};
use crate::state::BridgeSessionState;
use crate::transport::{InProcessTransport, TransportMessage};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::oneshot;

/// In-memory control plane used to exercise the worker without a server.
#[derive(Debug, Default)]
struct FakeControlPlane {
    registrations: Mutex<Vec<(String, usize)>>,
    assignments: Mutex<Vec<WorkAssignment>>,
    capacities: Mutex<Vec<CapacityReport>>,
    fetches: Mutex<usize>,
    claims: Mutex<Vec<(String, String)>>,
    /// Epoch returned by registration; `0` means "not reported".
    worker_epoch: u64,
    /// Outcomes returned by successive claim calls; empty means `Claimed`.
    claim_outcomes: Mutex<std::collections::VecDeque<Result<ClaimOutcome, String>>>,
}

impl FakeControlPlane {
    fn queue_claim_outcomes(&self, outcomes: Vec<Result<ClaimOutcome, String>>) {
        self.claim_outcomes.lock().unwrap().extend(outcomes);
    }

    fn claimed(&self) -> Vec<(String, String)> {
        self.claims.lock().unwrap().clone()
    }
}

#[async_trait::async_trait]
impl ControlPlaneClient for FakeControlPlane {
    async fn register(&self, env_id: &str, max_concurrent: usize) -> Result<u64, String> {
        self.registrations
            .lock()
            .unwrap()
            .push((env_id.to_string(), max_concurrent));
        Ok(self.worker_epoch)
    }

    async fn fetch_assignments(&self, _env_id: &str) -> Result<Vec<WorkAssignment>, String> {
        *self.fetches.lock().unwrap() += 1;
        Ok(std::mem::take(&mut *self.assignments.lock().unwrap()))
    }

    async fn claim_assignment(
        &self,
        env_id: &str,
        assignment_id: &str,
    ) -> Result<ClaimOutcome, String> {
        self.claims
            .lock()
            .unwrap()
            .push((env_id.to_string(), assignment_id.to_string()));
        self.claim_outcomes
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or(Ok(ClaimOutcome::Claimed))
    }

    async fn report_capacity(&self, _env_id: &str, report: &CapacityReport) -> Result<(), String> {
        self.capacities.lock().unwrap().push(report.clone());
        Ok(())
    }
}

fn sample_assignment(session_base: &Path) -> WorkAssignment {
    WorkAssignment {
        assignment_id: "a1".into(),
        session_id: "s1".into(),
        working_directory: session_base.display().to_string(),
        prompt: "Fix the bug".into(),
        spawn_mode: SpawnMode::SingleSession,
    }
}

/// Runner that finishes immediately with a fixed outcome.
#[derive(Debug)]
struct FixedRunner {
    outcome: Result<(), String>,
    runs: Mutex<Vec<String>>,
}

impl FixedRunner {
    fn succeeding() -> Self {
        Self {
            outcome: Ok(()),
            runs: Mutex::new(Vec::new()),
        }
    }

    fn failing(message: &str) -> Self {
        Self {
            outcome: Err(message.to_string()),
            runs: Mutex::new(Vec::new()),
        }
    }
}

#[async_trait::async_trait]
impl SessionRunner for FixedRunner {
    async fn run(
        &self,
        context: &SessionContext<'_>,
        _stop: SessionStop,
    ) -> Result<SessionOutput, String> {
        self.runs
            .lock()
            .unwrap()
            .push(context.session_id.to_string());
        self.outcome.clone().map(|()| SessionOutput {
            transcript: "{\"type\":\"result\",\"subtype\":\"success\"}\n".into(),
            usage: UsageStats::default(),
        })
    }
}

/// Runner that never finishes on its own; shutdown must cancel it.
#[derive(Debug, Default)]
struct PendingRunner {
    started: Arc<tokio::sync::Notify>,
    cancelled: Arc<AtomicBool>,
}

struct CancelFlag(Arc<AtomicBool>);

impl Drop for CancelFlag {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

#[async_trait::async_trait]
impl SessionRunner for PendingRunner {
    async fn run(
        &self,
        _context: &SessionContext<'_>,
        stop: SessionStop,
    ) -> Result<SessionOutput, String> {
        let _cancel_flag = CancelFlag(Arc::clone(&self.cancelled));
        self.started.notify_one();
        stop.wait().await;
        Err("session cancelled by shutdown".into())
    }
}

/// Runner that emits output lines the way the process runner's readers
/// do, then finishes successfully.
#[derive(Debug)]
struct StreamingRunner {
    lines: Vec<(&'static str, &'static str)>,
}

#[async_trait::async_trait]
impl SessionRunner for StreamingRunner {
    async fn run(
        &self,
        context: &SessionContext<'_>,
        _stop: SessionStop,
    ) -> Result<SessionOutput, String> {
        if let Some(output) = &context.output {
            for (stream, line) in &self.lines {
                let _ = output.send(SessionOutputLine {
                    session_id: context.session_id.to_string(),
                    stream,
                    line: (*line).to_string(),
                });
            }
        }
        Ok(SessionOutput {
            transcript: "{\"type\":\"result\",\"subtype\":\"success\"}\n".into(),
            usage: UsageStats::default(),
        })
    }
}

/// Build a resolved config with fast polling for worker tests.
fn worker_config(tmp: &Path) -> BridgeLaunchConfig {
    let mut args = args_with("http://cp.example.test", "env-test");
    args.transport = "in-process".into();
    args.repo_root = Some(tmp.to_path_buf());
    args.session_base = Some(tmp.join("sessions"));
    args.archive_base = Some(tmp.join("archives"));
    let mut config = BridgeLaunchConfig::resolve(&args, tmp, |_| None).unwrap();
    config.poll_interval = Duration::from_millis(10);
    config
}

/// Wait until `check` returns true, or fail the test after two seconds.
async fn wait_until(mut check: impl FnMut() -> bool, what: &str) {
    tokio::time::timeout(Duration::from_secs(2), async {
        while !check() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for {what}"));
}

fn args_with(url: &str, env_id: &str) -> BridgeLaunchArgs {
    BridgeLaunchArgs {
        control_plane_url: Some(url.into()),
        env_id: Some(env_id.into()),
        repo_root: None,
        worktree_base: None,
        session_base: None,
        archive_base: None,
        max_concurrent: DEFAULT_MAX_CONCURRENT,
        transport: DEFAULT_TRANSPORT.into(),
        transport_url: None,
        connection_id: None,
        auth_token: None,
        heartbeat_interval_secs: 30,
        heartbeat_timeout_secs: 10,
        heartbeat_degraded_threshold: 2,
        heartbeat_lost_threshold: 5,
        poll_interval_secs: DEFAULT_POLL_INTERVAL_SECS,
        claim_path: None,
    }
}

#[test]
fn maps_every_field_from_arguments() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    std::fs::create_dir(&repo).unwrap();

    let args = BridgeLaunchArgs {
        control_plane_url: Some("https://cp.example.test".into()),
        env_id: Some("env-1".into()),
        repo_root: Some(repo.clone()),
        worktree_base: Some(tmp.path().join("wt")),
        session_base: Some(tmp.path().join("sessions")),
        archive_base: Some(tmp.path().join("archives")),
        max_concurrent: 7,
        transport: "websocket".into(),
        transport_url: Some("wss://gateway.example.test/bridge".into()),
        connection_id: Some("conn-1".into()),
        auth_token: Some("secret".into()),
        heartbeat_interval_secs: 15,
        heartbeat_timeout_secs: 4,
        heartbeat_degraded_threshold: 3,
        heartbeat_lost_threshold: 9,
        poll_interval_secs: 9,
        claim_path: Some("/api/assignments/{assignment_id}/claim".into()),
    };

    let config = BridgeLaunchConfig::resolve(&args, tmp.path(), |_| None).unwrap();
    assert_eq!(config.control_plane_url, "https://cp.example.test");
    assert_eq!(config.env_id, "env-1");
    assert_eq!(config.repo_root, repo);
    assert_eq!(config.worktree_base, tmp.path().join("wt"));
    assert_eq!(config.session_base, tmp.path().join("sessions"));
    assert_eq!(config.archive_base, tmp.path().join("archives"));
    assert_eq!(config.max_concurrent, 7);
    assert_eq!(config.heartbeat.interval_secs, 15);
    assert_eq!(config.heartbeat.timeout_secs, 4);
    assert_eq!(config.heartbeat.degraded_threshold, 3);
    assert_eq!(config.heartbeat.lost_threshold, 9);
    assert_eq!(config.transport, "websocket");
    assert_eq!(config.transport_url, "wss://gateway.example.test/bridge");
    assert_eq!(config.connection_id, "conn-1");
    assert_eq!(config.auth_token.as_deref(), Some("secret"));
    assert_eq!(config.poll_interval, Duration::from_secs(9));
    assert_eq!(config.claim_path, "/api/assignments/{assignment_id}/claim");
}

#[test]
fn environment_fills_required_and_optional_values() {
    let tmp = tempfile::tempdir().unwrap();
    let mut args = args_with("ignored", "ignored");
    args.control_plane_url = None;
    args.env_id = None;
    args.repo_root = None;
    args.transport_url = None;

    let repo = tmp.path().join("env-repo");
    std::fs::create_dir(&repo).unwrap();
    let config = BridgeLaunchConfig::resolve(&args, tmp.path(), |key| match key {
        ENV_CONTROL_PLANE_URL => Some("http://cp.example.test".into()),
        ENV_ENV_ID => Some("env-from-env".into()),
        ENV_REPO_ROOT => Some(repo.display().to_string()),
        ENV_TRANSPORT_URL => Some("ws://gateway.example.test:9000".into()),
        ENV_AUTH_TOKEN => Some("token-from-env".into()),
        _ => None,
    })
    .unwrap();

    assert_eq!(config.control_plane_url, "http://cp.example.test");
    assert_eq!(config.env_id, "env-from-env");
    assert_eq!(config.repo_root, repo);
    assert_eq!(config.transport_url, "ws://gateway.example.test:9000");
    assert_eq!(config.auth_token.as_deref(), Some("token-from-env"));
}

#[test]
fn approval_timeout_defaults_to_five_minutes_and_is_env_overridable() {
    let tmp = tempfile::tempdir().unwrap();
    let args = args_with("http://cp.example.test", "env-test");

    let default = BridgeLaunchConfig::resolve(&args, tmp.path(), |_| None).unwrap();
    assert_eq!(
        default.approval_timeout,
        Some(Duration::from_secs(DEFAULT_APPROVAL_TIMEOUT_SECS))
    );

    let configured = BridgeLaunchConfig::resolve(&args, tmp.path(), |key| {
        (key == ENV_APPROVAL_TIMEOUT_SECS).then(|| "45".to_string())
    })
    .unwrap();
    assert_eq!(configured.approval_timeout, Some(Duration::from_secs(45)));

    // Zero is the explicit request for the old, unbounded behaviour.
    let disabled = BridgeLaunchConfig::resolve(&args, tmp.path(), |key| {
        (key == ENV_APPROVAL_TIMEOUT_SECS).then(|| "0".to_string())
    })
    .unwrap();
    assert_eq!(disabled.approval_timeout, None);

    let invalid = BridgeLaunchConfig::resolve(&args, tmp.path(), |key| {
        (key == ENV_APPROVAL_TIMEOUT_SECS).then(|| "soon".to_string())
    })
    .unwrap_err()
    .to_string();
    assert!(invalid.contains(ENV_APPROVAL_TIMEOUT_SECS), "{invalid}");
}

#[test]
fn missing_required_values_are_reported_together() {
    let mut args = args_with("ignored", "ignored");
    args.control_plane_url = None;
    args.env_id = None;

    let error = BridgeLaunchConfig::resolve(&args, Path::new("."), |_| None).unwrap_err();
    let message = error.to_string();
    assert!(message.contains("--control-plane-url"), "{message}");
    assert!(message.contains(ENV_CONTROL_PLANE_URL), "{message}");
    assert!(message.contains("--env-id"), "{message}");
    assert!(message.contains(ENV_ENV_ID), "{message}");
}

#[test]
fn rejects_zero_concurrency_and_bad_heartbeat_thresholds() {
    let mut args = args_with("http://cp.example.test", "env-1");
    args.max_concurrent = 0;
    assert!(
        BridgeLaunchConfig::resolve(&args, Path::new("."), |_| None)
            .unwrap_err()
            .to_string()
            .contains("--max-concurrent")
    );

    let mut args = args_with("http://cp.example.test", "env-1");
    args.heartbeat_lost_threshold = 1;
    args.heartbeat_degraded_threshold = 2;
    assert!(
        BridgeLaunchConfig::resolve(&args, Path::new("."), |_| None)
            .unwrap_err()
            .to_string()
            .contains("--heartbeat-lost-threshold")
    );

    let mut args = args_with("http://cp.example.test", "env-1");
    args.poll_interval_secs = 0;
    assert!(
        BridgeLaunchConfig::resolve(&args, Path::new("."), |_| None)
            .unwrap_err()
            .to_string()
            .contains("--poll-interval-secs")
    );

    let mut args = args_with("http://cp.example.test", "env-1");
    args.claim_path = Some("/api/claims".into());
    assert!(
        BridgeLaunchConfig::resolve(&args, Path::new("."), |_| None)
            .unwrap_err()
            .to_string()
            .contains("{assignment_id}")
    );
}

#[test]
fn claim_path_can_come_from_the_environment() {
    let mut args = args_with("http://cp.example.test", "env-1");
    args.claim_path = None;
    let config = BridgeLaunchConfig::resolve(&args, Path::new("."), |key| {
        (key == ENV_CLAIM_PATH).then(|| "/api/assignments/{assignment_id}/claim".into())
    })
    .unwrap();
    assert_eq!(config.claim_path, "/api/assignments/{assignment_id}/claim");
}

#[test]
fn rejects_a_non_websocket_url_for_the_websocket_transport() {
    let mut args = args_with("unix:///run/control.sock", "env-1");
    args.transport_url = None;
    let error = BridgeLaunchConfig::resolve(&args, Path::new("."), |_| None).unwrap_err();
    assert!(error.to_string().contains("ws:// or wss://"));
}

#[test]
fn unknown_transport_fails_without_a_fallback() {
    let mut args = args_with("http://cp.example.test", "env-1");
    args.transport = "carrier-pigeon".into();
    args.transport_url = Some("ws://gateway.example.test".into());
    let config = BridgeLaunchConfig::resolve(&args, Path::new("."), |_| None).unwrap();

    let error = match create_transport(&config) {
        Ok(_) => panic!("an unknown transport must not fall back to a real one"),
        Err(error) => error.to_string(),
    };
    assert!(error.contains("carrier-pigeon"), "{error}");
    assert!(error.contains("websocket"), "{error}");
}

#[tokio::test]
async fn launcher_receives_a_frame_and_shuts_down() {
    use crate::transport::{Transport, TransportMessage};

    let tmp = tempfile::tempdir().unwrap();
    let mut args = args_with("http://cp.example.test", "env-test");
    args.transport = "in-process".into();
    args.repo_root = Some(tmp.path().to_path_buf());
    let config = BridgeLaunchConfig::resolve(&args, tmp.path(), |_| None).unwrap();

    let (bridge_transport, mut remote) =
        InProcessTransport::create_pair("bridge-env".into(), "gateway".into());
    remote.connect().await.unwrap();

    let control_plane = Arc::new(FakeControlPlane::default());
    let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
    let running = tokio::spawn(async move {
        run_with_control_plane(
            config,
            Box::new(bridge_transport),
            control_plane,
            Arc::new(FixedRunner::succeeding()),
            async move {
                let _ = shutdown_rx.await;
            },
        )
        .await
    });

    remote
        .send(TransportMessage {
            r#type: "heartbeat".into(),
            correlation_id: Some("beat-1".into()),
            payload: "{}".into(),
            metadata: std::collections::HashMap::new(),
        })
        .await
        .unwrap();

    let reply = tokio::time::timeout(Duration::from_secs(1), remote.receive())
        .await
        .expect("the bridge should answer the heartbeat")
        .unwrap();
    assert_eq!(reply.r#type, "heartbeat_ack");
    assert_eq!(reply.correlation_id.as_deref(), Some("beat-1"));

    shutdown_tx.send(()).unwrap();
    let result = tokio::time::timeout(Duration::from_secs(1), running)
        .await
        .expect("the bridge should shut down")
        .unwrap();
    assert!(result.is_ok());
}

#[tokio::test]
async fn worker_registers_spawns_reports_capacity_and_stops() {
    let tmp = tempfile::tempdir().unwrap();
    let mut args = args_with("http://cp.example.test", "env-test");
    args.transport = "in-process".into();
    args.repo_root = Some(tmp.path().to_path_buf());
    args.session_base = Some(tmp.path().join("sessions"));
    let mut config = BridgeLaunchConfig::resolve(&args, tmp.path(), |_| None).unwrap();
    config.poll_interval = Duration::from_millis(10);
    let session_base = config.session_base.clone();

    let control_plane = Arc::new(FakeControlPlane {
        worker_epoch: 42,
        ..FakeControlPlane::default()
    });
    control_plane
        .assignments
        .lock()
        .unwrap()
        .push(sample_assignment(&session_base));

    let (bridge_transport, mut remote) =
        InProcessTransport::create_pair("bridge-env".into(), "gateway".into());
    remote.connect().await.unwrap();

    let worker_control_plane = Arc::clone(&control_plane);
    let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
    let running = tokio::spawn(async move {
        run_with_control_plane(
            config,
            Box::new(bridge_transport),
            worker_control_plane,
            Arc::new(PendingRunner::default()),
            async move {
                let _ = shutdown_rx.await;
            },
        )
        .await
    });

    tokio::time::timeout(Duration::from_secs(2), async {
        while control_plane.registrations.lock().unwrap().is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the worker should register with the control plane");
    assert_eq!(
        control_plane.registrations.lock().unwrap().as_slice(),
        &[("env-test".to_string(), DEFAULT_MAX_CONCURRENT)]
    );

    let session_dir = session_base.join("s1");
    tokio::time::timeout(Duration::from_secs(2), async {
        while !session_dir.exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the fetched assignment should be spawned");

    assert_eq!(
        control_plane.claimed(),
        vec![("env-test".to_string(), "a1".to_string())],
        "the assignment should be claimed before it is spawned"
    );

    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let reported = control_plane
                .capacities
                .lock()
                .unwrap()
                .iter()
                .any(|report| report.active_sessions == 1);
            if reported {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("capacity should report the active session");

    // The spawn produced a fenced write observable on the gateway side of
    // the in-process transport.
    let write = tokio::time::timeout(Duration::from_secs(2), remote.receive())
        .await
        .expect("the worker should send a session_write after spawning")
        .unwrap();
    assert_eq!(write.r#type, "session_write");
    assert_eq!(
        write.metadata.get("worker_epoch").map(String::as_str),
        Some("42"),
        "the write must carry the epoch registration returned"
    );
    let payload: serde_json::Value = serde_json::from_str(&write.payload).unwrap();
    assert_eq!(payload["session_id"], "s1");
    assert_eq!(payload["state"], "running");

    shutdown_tx.send(()).unwrap();
    let result = tokio::time::timeout(Duration::from_secs(1), running)
        .await
        .expect("shutdown should stop the worker")
        .unwrap();
    assert!(result.is_ok());

    // Neither loop keeps running after shutdown.
    let fetches_at_shutdown = *control_plane.fetches.lock().unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(
        *control_plane.fetches.lock().unwrap(),
        fetches_at_shutdown,
        "assignment polling should have stopped"
    );
}

#[test]
fn usage_from_result_accepts_both_api_spellings() {
    let frame = serde_json::json!({
        "type": "result",
        "usage": {
            "input_tokens": 10,
            "output_tokens": 20,
            "cache_read_input_tokens": 30,
            "cache_creation_input_tokens": 40
        },
        "total_cost_usd": 0.25
    });
    let usage = usage_from_result(&frame);
    assert_eq!(usage.input_tokens, 10);
    assert_eq!(usage.output_tokens, 20);
    assert_eq!(usage.cache_read_tokens, 30);
    assert_eq!(usage.cache_creation_tokens, 40);
    assert!((usage.cost_usd - 0.25).abs() < f64::EPSILON);

    let short = serde_json::json!({
        "usage": {
            "input_tokens": 1,
            "output_tokens": 2,
            "cache_read_tokens": 3,
            "cache_creation_tokens": 4
        },
        "cost_usd": 0.5
    });
    let usage = usage_from_result(&short);
    assert_eq!(usage.cache_read_tokens, 3);
    assert_eq!(usage.cache_creation_tokens, 4);
    assert!((usage.cost_usd - 0.5).abs() < f64::EPSILON);
}

/// The shutdown grace is the default unless the override parses as a
/// positive number of seconds.
#[test]
fn the_shutdown_grace_can_be_overridden() {
    assert_eq!(shutdown_grace_from(Some("30")), Duration::from_secs(30));
    assert_eq!(shutdown_grace_from(Some(" 30 ")), Duration::from_secs(30));
    for ignored in ["0", "soon", "", "  "] {
        assert_eq!(
            shutdown_grace_from(Some(ignored)),
            SESSION_SHUTDOWN_GRACE,
            "{ignored:?} should keep the default"
        );
    }
    assert_eq!(shutdown_grace_from(None), SESSION_SHUTDOWN_GRACE);
}

/// A session whose child never emits totals still reports what it spent:
/// every assistant frame's own usage is summed. The result frame, when it
/// does carry totals, is the provider's own number and wins.
#[cfg(unix)]
#[tokio::test]
async fn streaming_usage_falls_back_to_the_per_message_usage() {
    let tmp = tempfile::tempdir().unwrap();
    let session_dir = tmp.path().join("session");
    let script = r#"printf '%s\n' '{"type":"assistant","session_id":"s1","message":{"usage":{"input_tokens":10,"output_tokens":5}}}' '{"type":"assistant","session_id":"s1","message":{"usage":{"input_tokens":7,"output_tokens":3}}}' '{"type":"result","subtype":"success","is_error":false}'"#;

    let child = Command::new("sh")
        .arg("-c")
        .arg(script)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();

    let output = run_child_streaming(
        child,
        "s1",
        &session_dir,
        None,
        None,
        None,
        SessionStop::new(),
        Duration::from_secs(2),
        false,
    )
    .await
    .unwrap();

    assert_eq!(output.usage.input_tokens, 17);
    assert_eq!(output.usage.output_tokens, 8);
}

/// The result frame's totals are preferred over the sum when both exist.
#[cfg(unix)]
#[tokio::test]
async fn result_totals_win_over_the_per_message_sum() {
    let tmp = tempfile::tempdir().unwrap();
    let session_dir = tmp.path().join("session");
    let script = r#"printf '%s\n' '{"type":"assistant","session_id":"s1","message":{"usage":{"input_tokens":10,"output_tokens":5}}}' '{"type":"result","subtype":"success","is_error":false,"usage":{"input_tokens":10,"output_tokens":5}}'"#;

    let child = Command::new("sh")
        .arg("-c")
        .arg(script)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();

    let output = run_child_streaming(
        child,
        "s1",
        &session_dir,
        None,
        None,
        None,
        SessionStop::new(),
        Duration::from_secs(2),
        false,
    )
    .await
    .unwrap();

    assert_eq!(output.usage.input_tokens, 10);
    assert_eq!(output.usage.output_tokens, 5);
}

#[cfg(unix)]
#[tokio::test]
async fn process_runner_streams_output_and_reports_usage() {
    let tmp = tempfile::tempdir().unwrap();
    let session_dir = tmp.path().join("session");
    let script = r#"printf '%s\n' '{"type":"system","subtype":"init","session_id":"s1"}' '{"type":"assistant","session_id":"s1"}' '{"type":"result","subtype":"success","is_error":false,"usage":{"input_tokens":11,"output_tokens":22,"cache_read_input_tokens":3,"cache_creation_input_tokens":4},"total_cost_usd":0.05}'; printf 'a warning\n' >&2"#;

    let child = Command::new("sh")
        .arg("-c")
        .arg(script)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();

    let (output_tx, mut output_rx) = tokio::sync::mpsc::unbounded_channel();
    let output = run_child_streaming(
        child,
        "s1",
        &session_dir,
        Some(output_tx),
        None,
        None,
        SessionStop::new(),
        Duration::from_secs(2),
        false,
    )
    .await
    .unwrap();

    let mut forwarded = Vec::new();
    while let Some(line) = output_rx.recv().await {
        forwarded.push(line);
    }
    assert_eq!(
        forwarded
            .iter()
            .filter(|line| line.stream == "stdout")
            .count(),
        3,
        "every stdout line should be forwarded: {forwarded:?}"
    );
    assert!(
        forwarded
            .iter()
            .any(|line| line.stream == "stderr" && line.line == "a warning"),
        "the stderr line should be forwarded: {forwarded:?}"
    );
    assert!(forwarded.iter().all(|line| line.session_id == "s1"));

    assert_eq!(output.usage.input_tokens, 11);
    assert_eq!(output.usage.output_tokens, 22);
    assert_eq!(output.usage.cache_read_tokens, 3);
    assert_eq!(output.usage.cache_creation_tokens, 4);
    assert!((output.usage.cost_usd - 0.05).abs() < f64::EPSILON);
    assert_eq!(output.transcript.lines().count(), 3);
    assert!(output.transcript.contains("\"type\":\"result\""));

    let transcript = std::fs::read_to_string(session_dir.join("transcript.jsonl")).unwrap();
    assert_eq!(transcript, output.transcript);
    let stderr = std::fs::read_to_string(session_dir.join("stderr.log")).unwrap();
    assert!(stderr.contains("a warning"), "{stderr}");
}

/// The full stdio round trip: the child asks, the launcher answers, and
/// the child reads the answer off its stdin.
#[cfg(unix)]
#[tokio::test]
async fn a_child_permission_request_is_answered_over_stdin() {
    let tmp = tempfile::tempdir().unwrap();
    let session_dir = tmp.path().join("session");
    let script = r#"printf '%s\n' '{"type":"control_request","request_id":"child-req-1","request":{"subtype":"can_use_tool","tool_name":"Bash","input":{"command":"ls"},"reason":"needs approval","allow_session":true}}'
IFS= read -r line
printf 'ECHO:%s\n' "$line""#;

    let child = Command::new("sh")
        .arg("-c")
        .arg(script)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();

    let (request_tx, mut request_rx) = tokio::sync::mpsc::unbounded_channel();
    let (decision_tx, decision_rx) = tokio::sync::mpsc::unbounded_channel();

    let task = tokio::spawn(async move {
        run_child_streaming(
            child,
            "sess-1",
            &session_dir,
            None,
            Some(request_tx),
            Some(decision_rx),
            SessionStop::new(),
            Duration::from_secs(5),
            false,
        )
        .await
    });

    let request = tokio::time::timeout(Duration::from_secs(5), request_rx.recv())
        .await
        .expect("the child's request should reach the launcher")
        .expect("the request channel should stay open");
    assert_eq!(request.session_id, "sess-1");
    assert_eq!(request.request_id, "child-req-1");
    assert_eq!(request.tool_name, "Bash");
    assert_eq!(request.input["command"], "ls");
    assert_eq!(request.reason, "needs approval");
    assert!(request.allow_session);

    decision_tx
        .send(ChildPermissionDecision {
            request_id: request.request_id.clone(),
            allow: true,
            allow_session: true,
            message: "approved".into(),
        })
        .unwrap();

    let output = tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("the child should exit once it has its answer")
        .unwrap()
        .unwrap();

    assert!(
        output.transcript.contains("\"type\":\"control_request\""),
        "the request should remain in the transcript: {}",
        output.transcript
    );
    let echoed = output
        .transcript
        .lines()
        .find_map(|line| line.strip_prefix("ECHO:"))
        .expect("the child should echo the response it read");
    let response: Value = serde_json::from_str(echoed).unwrap();
    assert_eq!(response["type"], "control_response");
    assert_eq!(response["response"]["subtype"], "success");
    assert_eq!(response["response"]["request_id"], "child-req-1");
    assert_eq!(response["response"]["response"]["behavior"], "allow");
    assert_eq!(response["response"]["response"]["allow_session"], true);
}

#[cfg(unix)]
#[tokio::test]
#[allow(clippy::await_holding_lock)] // ENV_LOCK keeps the fake `kill` off PATH; held across the await on purpose.
async fn shutdown_terminates_the_child_gracefully() {
    // `signal` runs `kill` resolved through PATH, and
    // `a_leading_child_is_stopped_through_its_process_group` puts a stand-in
    // `kill` at the front of PATH while it runs. Without this lock the two
    // race: that test's fake exits 0 without signalling anything, `signal`
    // reports the request delivered, and the marker this test asserts on is
    // never written. The lock is what makes PATH mutation safe, so a test
    // that depends on the real `kill` has to take it too.
    let _guard = crate::ENV_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let tmp = tempfile::tempdir().unwrap();
    let marker = tmp.path().join("terminated");
    let ready = tmp.path().join("ready");
    // The `ready` file is written *after* the trap is installed, so the
    // test can wait for the state it needs instead of sleeping and hoping.
    // A fixed sleep here made this test fail whenever the suite kept the
    // machine busy enough that `sh` had not reached `trap` yet: the signal
    // then hit a shell with the default disposition and never reached the
    // handler the assertion looks for.
    let script = "trap 'echo term > \"$1\"; exit 0' TERM; \
             echo ready > \"$2\"; while :; do sleep 0.05; done";
    let child = Command::new("sh")
        .arg("-c")
        .arg(script)
        .arg("sh")
        .arg(&marker)
        .arg(&ready)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();

    let session_dir = tmp.path().join("session");
    let stop = SessionStop::new();
    let task_stop = stop.clone();
    let handle = tokio::spawn(async move {
        run_child_streaming(
            child,
            "s1",
            &session_dir,
            None,
            None,
            None,
            task_stop,
            Duration::from_secs(2),
            false,
        )
        .await
    });

    // Wait for the trap to exist, then ask the child to stop. The wait is
    // bounded generously; it normally resolves in a few milliseconds.
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while !ready.exists() {
        assert!(
            std::time::Instant::now() < deadline,
            "the child should install its SIGTERM trap"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    stop.cancel();

    // The outer timeout is wider than `terminate_child`'s grace, so a slow
    // exit is reported as a failed assertion (with the marker state) rather
    // than as a harness timeout racing the code under test.
    let result = tokio::time::timeout(Duration::from_secs(8), handle)
        .await
        .expect("the child should stop well within the grace period")
        .unwrap();
    assert!(result.is_err(), "a cancelled session is not a success");
    assert!(
        marker.exists(),
        "the child should have run its SIGTERM handler"
    );
}

/// A session that leads its own process group is asked to stop through
/// that group, so its own children get the graceful request too.
///
/// This asserts the request (`kill -TERM -<pid>`) rather than the kernel's
/// delivery: whether a grandchild's `trap` runs depends on the shell, and a
/// test that depends on that measures `/bin/sh`, not this code. Delivery to
/// the direct child is covered by `shutdown_terminates_the_child_gracefully`.
#[cfg(unix)]
#[tokio::test]
#[allow(unsafe_code)] // PATH mutation is unsafe in edition 2024; ENV_LOCK guards it.
#[allow(clippy::await_holding_lock)] // ENV_LOCK serialises PATH mutation; held across the await on purpose.
async fn a_leading_child_is_stopped_through_its_process_group() {
    let _guard = crate::ENV_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let tmp = tempfile::tempdir().unwrap();
    let log = tmp.path().join("kill.log");
    // A stand-in for `kill` that records the request and exits 0.
    let fake = tmp.path().join("bin");
    std::fs::create_dir_all(&fake).unwrap();
    let kill = fake.join("kill");
    std::fs::write(
        &kill,
        // Records the request and does *not* run the real `kill`. This
        // test only asserts the request; delivering it is what
        // `shutdown_terminates_the_child_gracefully` covers. Exec-ing
        // `/bin/kill -TERM -<pid>` sends a real signal to a real group
        // from inside the test binary, and when that pid is stale and has
        // been reused, the group it names is the one this process is in:
        // nextest sees the binary abort with SIGTERM and reports the whole
        // run as cancelled. That is issue #25's shape, reproduced from
        // inside the suite.
        format!("#!/bin/sh\necho \"$@\" >> {}\n", log.display()),
    )
    .unwrap();
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&kill, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    let mut command = Command::new("sh");
    command
        .arg("-c")
        .arg("sleep 30")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    command.process_group(0);
    let mut child = command.spawn().unwrap();
    let pid = child.id().expect("child pid");

    let original_path = std::env::var("PATH").unwrap_or_default();
    // SAFETY: ENV_LOCK above keeps every other environment-touching test
    // out for the duration.
    unsafe {
        std::env::set_var("PATH", format!("{}:{original_path}", fake.display()));
    }
    let _ = terminate_child(&mut child, Duration::from_millis(100), true).await;
    unsafe {
        std::env::set_var("PATH", &original_path);
    }

    let recorded = std::fs::read_to_string(&log).unwrap_or_default();
    assert!(
        recorded.lines().any(|line| line == format!("-TERM -{pid}")),
        "expected the group to be signalled, kill was asked for: {recorded:?}"
    );
}

/// A group request that names the caller's own group is refused before
/// `kill` runs.
///
/// `kill -TERM -<pid>` signals a group, not a process. If the recorded pid
/// is the id of the group this process is in, the call takes down the
/// caller along with everything else in that group. Under `cargo nextest`
/// each test binary leads its own group, so its pgid *is* its pid, and a
/// stray group kill ends the binary and every test running inside it —
/// nextest reports them all as `SIGTERM`, which is the shape issue #25
/// keeps producing. The guard is the whole point of this test, so it
/// asserts that no `kill` ran at all rather than that one ran and failed.
#[cfg(unix)]
#[tokio::test]
#[allow(unsafe_code)] // PATH mutation and `getpgrp` are unsafe in edition 2024; ENV_LOCK guards the mutation.
#[allow(clippy::await_holding_lock)] // ENV_LOCK serialises PATH mutation; held across the await on purpose.
async fn a_group_request_for_our_own_group_is_refused() {
    let _guard = crate::ENV_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let tmp = tempfile::tempdir().unwrap();
    let log = tmp.path().join("kill.log");
    let fake = tmp.path().join("bin");
    std::fs::create_dir_all(&fake).unwrap();
    let kill = fake.join("kill");
    // Deliberately does *not* exec the real kill. If the guard is missing,
    // this records the request; if the guard works, nothing is recorded
    // and the assertion below is what catches a regression. Running the
    // real `kill -TERM -<our group>` would end this test run.
    std::fs::write(
        &kill,
        format!("#!/bin/sh\necho \"$@\" >> {}\n", log.display()),
    )
    .unwrap();
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&kill, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    // SAFETY: `getpgrp` only reads process state.
    let own_group = u32::try_from(unsafe { libc::getpgrp() }).unwrap();

    let original_path = std::env::var("PATH").unwrap_or_default();
    // SAFETY: ENV_LOCK above keeps every other environment-touching test
    // out for the duration.
    unsafe {
        std::env::set_var("PATH", format!("{}:{original_path}", fake.display()));
    }
    let delivered = signal(own_group, true).await;
    unsafe {
        std::env::set_var("PATH", &original_path);
    }

    assert!(
        !delivered,
        "a group request for the caller's own group must report no delivery"
    );
    let recorded = std::fs::read_to_string(&log).unwrap_or_default();
    assert!(
        recorded.is_empty(),
        "kill must not run for the caller's own group, it was asked for: {recorded:?}"
    );
}

/// The same pid as a *process* is still signalled; the guard rejects only
/// group requests, which is what keeps it from turning a legitimate stop
/// into a silent no-op.
#[cfg(unix)]
#[tokio::test]
#[allow(unsafe_code)] // PATH mutation and `getpgrp` are unsafe in edition 2024; ENV_LOCK guards the mutation.
#[allow(clippy::await_holding_lock)] // ENV_LOCK serialises PATH mutation; held across the await on purpose.
async fn a_process_request_for_our_own_pid_is_not_refused() {
    let _guard = crate::ENV_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let tmp = tempfile::tempdir().unwrap();
    let log = tmp.path().join("kill.log");
    let fake = tmp.path().join("bin");
    std::fs::create_dir_all(&fake).unwrap();
    let kill = fake.join("kill");
    std::fs::write(
        &kill,
        format!("#!/bin/sh\necho \"$@\" >> {}\n", log.display()),
    )
    .unwrap();
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&kill, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    // SAFETY: `getpgrp` only reads process state.
    let own_group = u32::try_from(unsafe { libc::getpgrp() }).unwrap();

    let original_path = std::env::var("PATH").unwrap_or_default();
    // SAFETY: ENV_LOCK above keeps every other environment-touching test
    // out for the duration.
    unsafe {
        std::env::set_var("PATH", format!("{}:{original_path}", fake.display()));
    }
    let _ = signal(own_group, false).await;
    unsafe {
        std::env::set_var("PATH", &original_path);
    }

    let recorded = std::fs::read_to_string(&log).unwrap_or_default();
    assert!(
        recorded
            .lines()
            .any(|line| line == format!("-TERM {own_group}")),
        "a pid request must reach kill as a plain pid, got: {recorded:?}"
    );
}

#[cfg(unix)]
#[tokio::test]
#[allow(clippy::await_holding_lock)] // ENV_LOCK keeps a PATH-mutating test out for the whole run; held across the await on purpose.
async fn shutdown_kills_a_child_that_ignores_sigterm() {
    // Both `sh` (to spawn the child) and `kill` (to probe for it) come from
    // PATH; a concurrent test that temporarily replaces PATH would make
    // them unresolvable and fail this test spuriously.
    let _guard = crate::ENV_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let tmp = tempfile::tempdir().unwrap();
    let script = "trap '' TERM; echo ready; while :; do sleep 0.05; done";
    let child = Command::new("sh")
        .arg("-c")
        .arg(script)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let pid = child.id().expect("child pid");

    let session_dir = tmp.path().join("session");
    let stop = SessionStop::new();
    let task_stop = stop.clone();
    let handle = tokio::spawn(async move {
        run_child_streaming(
            child,
            "s1",
            &session_dir,
            None,
            None,
            None,
            task_stop,
            Duration::from_millis(200),
            false,
        )
        .await
    });

    tokio::time::sleep(Duration::from_millis(100)).await;
    stop.cancel();

    let result = tokio::time::timeout(Duration::from_secs(2), handle)
        .await
        .expect("the kill should be bounded")
        .unwrap();
    assert!(result.is_err());
    // The child was reaped, so `kill -0` must report that it is gone.
    let probe = std::process::Command::new("kill")
        .arg("-0")
        .arg(pid.to_string())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .expect("run kill -0");
    assert!(
        !probe.success(),
        "the session child should not be left running"
    );
}

#[tokio::test]
async fn successful_session_is_completed_and_frees_its_slot() {
    let tmp = tempfile::tempdir().unwrap();
    let config = worker_config(tmp.path());
    let session_base = config.session_base.clone();
    let archive_base = config.archive_base.clone();

    let control_plane = Arc::new(FakeControlPlane::default());
    control_plane
        .assignments
        .lock()
        .unwrap()
        .push(sample_assignment(&session_base));
    let runner = Arc::new(FixedRunner::succeeding());
    let worker_runner = Arc::clone(&runner);
    let observed = Arc::clone(&control_plane);

    let (bridge_transport, mut remote) =
        InProcessTransport::create_pair("bridge-env".into(), "gateway".into());
    remote.connect().await.unwrap();

    let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
    let running = tokio::spawn(async move {
        run_with_control_plane(
            config,
            Box::new(bridge_transport),
            control_plane,
            worker_runner,
            async move {
                let _ = shutdown_rx.await;
            },
        )
        .await
    });

    wait_until(|| !runner.runs.lock().unwrap().is_empty(), "the runner").await;
    wait_until(
        || {
            observed
                .capacities
                .lock()
                .unwrap()
                .iter()
                .any(|report| report.active_sessions == 1)
        },
        "the active capacity report",
    )
    .await;
    // The next report after completion sees the freed slot.
    wait_until(
        || {
            observed
                .capacities
                .lock()
                .unwrap()
                .last()
                .is_some_and(|report| report.active_sessions == 0)
        },
        "the slot to be freed",
    )
    .await;
    assert!(
        archive_base.join("s1/metadata.json").exists(),
        "a successful session should be archived"
    );

    shutdown_tx.send(()).unwrap();
    let result = tokio::time::timeout(Duration::from_secs(1), running)
        .await
        .expect("shutdown should stop the worker")
        .unwrap();
    assert!(result.is_ok());
}

/// A runner that starts, then waits for the test to release it.
///
/// The capacity test needs the first session to *stay* running while the
/// worker polls again; a runner that finishes immediately can free the
/// slot before the assertion reads the claim list.
#[derive(Debug)]
struct GatedRunner {
    gate: tokio::sync::Semaphore,
    started: Mutex<Vec<String>>,
}

impl GatedRunner {
    fn new() -> Self {
        Self {
            gate: tokio::sync::Semaphore::new(0),
            started: Mutex::new(Vec::new()),
        }
    }

    fn release(&self) {
        self.gate.add_permits(1);
    }
}

#[async_trait::async_trait]
impl SessionRunner for GatedRunner {
    async fn run(
        &self,
        context: &SessionContext<'_>,
        _stop: SessionStop,
    ) -> Result<SessionOutput, String> {
        self.started
            .lock()
            .unwrap()
            .push(context.session_id.to_string());
        let permit = self
            .gate
            .acquire()
            .await
            .map_err(|_| "the gate closed".to_string())?;
        permit.forget();
        Ok(SessionOutput {
            transcript: "{\"type\":\"result\",\"subtype\":\"success\"}\n".into(),
            usage: UsageStats::default(),
        })
    }
}

/// Capacity is enforced, not just reported: with one slot and two queued
/// assignments, the second is not claimed until the first finishes.
///
/// The poller's `take_assignment` refuses to hand out more work than
/// `max_concurrent` allows. Without this the worker would claim an
/// assignment, leave it unspawned, and report capacity it does not have.
#[tokio::test]
async fn a_full_worker_does_not_claim_a_second_assignment() {
    let tmp = tempfile::tempdir().unwrap();
    let mut config = worker_config(tmp.path());
    config.max_concurrent = 1;
    let session_base = config.session_base.clone();

    let mut first = sample_assignment(&session_base);
    first.assignment_id = "a1".into();
    first.session_id = "s1".into();
    let mut second = sample_assignment(&session_base);
    second.assignment_id = "a2".into();
    second.session_id = "s2".into();

    let control_plane = Arc::new(FakeControlPlane::default());
    control_plane
        .assignments
        .lock()
        .unwrap()
        .extend([first, second]);
    let runner = Arc::new(GatedRunner::new());
    let worker_runner = Arc::clone(&runner);
    let observed = Arc::clone(&control_plane);

    let (bridge_transport, mut remote) =
        InProcessTransport::create_pair("bridge-env".into(), "gateway".into());
    remote.connect().await.unwrap();

    let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
    let running = tokio::spawn(async move {
        run_with_control_plane(
            config,
            Box::new(bridge_transport),
            control_plane,
            worker_runner,
            async move {
                let _ = shutdown_rx.await;
            },
        )
        .await
    });

    // The first session is running and holds the only slot. Give the
    // worker a few poll intervals to (incorrectly) claim the second one.
    wait_until(
        || runner.started.lock().unwrap().len() == 1,
        "the first session to start",
    )
    .await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    let claims_while_full = observed.claimed();
    assert_eq!(
        claims_while_full,
        vec![("env-test".to_string(), "a1".to_string())],
        "a full worker claimed more than its slots"
    );

    // Release the first session: the slot frees and the second is taken.
    runner.release();
    wait_until(
        || runner.started.lock().unwrap().len() == 2,
        "the second session after the slot freed",
    )
    .await;
    assert_eq!(observed.claimed()[1].1, "a2");

    shutdown_tx.send(()).unwrap();
    let _ = tokio::time::timeout(Duration::from_secs(1), running).await;
}

/// Session output is not only written locally: each line reaches the
/// gateway as a `session_output` frame on the active transport.
#[tokio::test]
async fn session_output_is_forwarded_over_the_transport() {
    let tmp = tempfile::tempdir().unwrap();
    let config = worker_config(tmp.path());
    let session_base = config.session_base.clone();

    let control_plane = Arc::new(FakeControlPlane::default());
    control_plane
        .assignments
        .lock()
        .unwrap()
        .push(sample_assignment(&session_base));
    let runner = Arc::new(StreamingRunner {
        lines: vec![("stdout", "hello from the child"), ("stderr", "a warning")],
    });

    let (bridge_transport, mut remote) =
        InProcessTransport::create_pair("bridge-env".into(), "gateway".into());
    remote.connect().await.unwrap();

    let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
    let running = tokio::spawn(async move {
        run_with_control_plane(
            config,
            Box::new(bridge_transport),
            control_plane,
            runner,
            async move {
                let _ = shutdown_rx.await;
            },
        )
        .await
    });

    let mut forwarded = Vec::new();
    while forwarded.len() < 2 {
        let frame = tokio::time::timeout(Duration::from_secs(2), remote.receive())
            .await
            .expect("the session output should reach the transport")
            .unwrap();
        if frame.r#type == "session_output" {
            let payload: serde_json::Value = serde_json::from_str(&frame.payload).unwrap();
            forwarded.push(payload);
        }
    }

    assert_eq!(forwarded[0]["session_id"], "s1");
    assert_eq!(forwarded[0]["stream"], "stdout");
    assert_eq!(forwarded[0]["line"], "hello from the child");
    assert_eq!(forwarded[1]["stream"], "stderr");
    assert_eq!(forwarded[1]["line"], "a warning");

    shutdown_tx.send(()).unwrap();
    let result = tokio::time::timeout(Duration::from_secs(1), running)
        .await
        .expect("shutdown should stop the worker")
        .unwrap();
    assert!(result.is_ok());
}

#[tokio::test]
async fn failed_session_fails_and_frees_its_slot() {
    let tmp = tempfile::tempdir().unwrap();
    let config = worker_config(tmp.path());
    let session_base = config.session_base.clone();
    let archive_base = config.archive_base.clone();

    let control_plane = Arc::new(FakeControlPlane::default());
    control_plane
        .assignments
        .lock()
        .unwrap()
        .push(sample_assignment(&session_base));
    let runner = Arc::new(FixedRunner::failing("exit code 7: boom"));
    let worker_runner = Arc::clone(&runner);
    let observed = Arc::clone(&control_plane);

    let (bridge_transport, mut remote) =
        InProcessTransport::create_pair("bridge-env".into(), "gateway".into());
    remote.connect().await.unwrap();

    let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
    let running = tokio::spawn(async move {
        run_with_control_plane(
            config,
            Box::new(bridge_transport),
            control_plane,
            worker_runner,
            async move {
                let _ = shutdown_rx.await;
            },
        )
        .await
    });

    wait_until(|| !runner.runs.lock().unwrap().is_empty(), "the runner").await;
    wait_until(
        || {
            observed
                .capacities
                .lock()
                .unwrap()
                .iter()
                .any(|report| report.active_sessions == 1)
        },
        "the active capacity report",
    )
    .await;
    wait_until(
        || {
            observed
                .capacities
                .lock()
                .unwrap()
                .last()
                .is_some_and(|report| report.active_sessions == 0)
        },
        "the failed slot to be freed",
    )
    .await;
    assert!(
        !archive_base.join("s1/metadata.json").exists(),
        "a failed session should not be archived as completed"
    );

    shutdown_tx.send(()).unwrap();
    let result = tokio::time::timeout(Duration::from_secs(1), running)
        .await
        .expect("shutdown should stop the worker")
        .unwrap();
    assert!(result.is_ok());
}

#[tokio::test]
async fn lost_claim_skips_the_session_and_frees_the_slot() {
    let tmp = tempfile::tempdir().unwrap();
    let mut config = worker_config(tmp.path());
    // With one slot, the second assignment can only run if the lost claim
    // released the slot taken for the first.
    config.max_concurrent = 1;
    let session_base = config.session_base.clone();

    let control_plane = Arc::new(FakeControlPlane::default());
    control_plane.queue_claim_outcomes(vec![Ok(ClaimOutcome::Lost), Ok(ClaimOutcome::Claimed)]);
    control_plane
        .assignments
        .lock()
        .unwrap()
        .push(sample_assignment(&session_base));
    control_plane
        .assignments
        .lock()
        .unwrap()
        .push(WorkAssignment {
            assignment_id: "a2".into(),
            session_id: "s2".into(),
            working_directory: session_base.display().to_string(),
            prompt: "Second".into(),
            spawn_mode: SpawnMode::SingleSession,
        });

    let runner = Arc::new(FixedRunner::succeeding());
    let worker_runner = Arc::clone(&runner);
    let observed = Arc::clone(&control_plane);

    let (bridge_transport, mut remote) =
        InProcessTransport::create_pair("bridge-env".into(), "gateway".into());
    remote.connect().await.unwrap();

    let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
    let running = tokio::spawn(async move {
        run_with_control_plane(
            config,
            Box::new(bridge_transport),
            control_plane,
            worker_runner,
            async move {
                let _ = shutdown_rx.await;
            },
        )
        .await
    });

    wait_until(
        || observed.claimed().len() >= 2,
        "both assignments to be claimed",
    )
    .await;
    wait_until(
        || !runner.runs.lock().unwrap().is_empty(),
        "the second session to run",
    )
    .await;

    // The first assignment was skipped; only the second spawned.
    assert_eq!(
        observed.claimed(),
        vec![
            ("env-test".to_string(), "a1".to_string()),
            ("env-test".to_string(), "a2".to_string())
        ]
    );
    assert_eq!(runner.runs.lock().unwrap().as_slice(), &["s2".to_string()]);
    assert!(!session_base.join("s1").exists());

    shutdown_tx.send(()).unwrap();
    let result = tokio::time::timeout(Duration::from_secs(1), running)
        .await
        .expect("shutdown should stop the worker")
        .unwrap();
    assert!(result.is_ok());
}

#[tokio::test]
async fn failed_claim_fails_the_session_and_frees_the_slot() {
    let tmp = tempfile::tempdir().unwrap();
    let mut config = worker_config(tmp.path());
    config.max_concurrent = 1;
    let session_base = config.session_base.clone();

    let control_plane = Arc::new(FakeControlPlane::default());
    control_plane.queue_claim_outcomes(vec![
        Err("control plane unavailable".into()),
        Ok(ClaimOutcome::Claimed),
    ]);
    control_plane
        .assignments
        .lock()
        .unwrap()
        .push(sample_assignment(&session_base));
    control_plane
        .assignments
        .lock()
        .unwrap()
        .push(WorkAssignment {
            assignment_id: "a2".into(),
            session_id: "s2".into(),
            working_directory: session_base.display().to_string(),
            prompt: "Second".into(),
            spawn_mode: SpawnMode::SingleSession,
        });

    let runner = Arc::new(FixedRunner::succeeding());
    let worker_runner = Arc::clone(&runner);
    let observed = Arc::clone(&control_plane);

    let (bridge_transport, mut remote) =
        InProcessTransport::create_pair("bridge-env".into(), "gateway".into());
    remote.connect().await.unwrap();

    let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
    let running = tokio::spawn(async move {
        run_with_control_plane(
            config,
            Box::new(bridge_transport),
            control_plane,
            worker_runner,
            async move {
                let _ = shutdown_rx.await;
            },
        )
        .await
    });

    wait_until(
        || observed.claimed().len() >= 2,
        "both assignments to be claimed",
    )
    .await;
    wait_until(
        || !runner.runs.lock().unwrap().is_empty(),
        "the second session to run",
    )
    .await;

    // The failed claim spawned nothing and freed its slot for `s2`.
    assert_eq!(runner.runs.lock().unwrap().as_slice(), &["s2".to_string()]);
    assert!(!session_base.join("s1").exists());

    shutdown_tx.send(()).unwrap();
    let result = tokio::time::timeout(Duration::from_secs(1), running)
        .await
        .expect("shutdown should stop the worker")
        .unwrap();
    assert!(result.is_ok());
}

#[tokio::test]
async fn shutdown_cancels_a_running_session() {
    let tmp = tempfile::tempdir().unwrap();
    let config = worker_config(tmp.path());
    let session_base = config.session_base.clone();

    let control_plane = Arc::new(FakeControlPlane::default());
    control_plane
        .assignments
        .lock()
        .unwrap()
        .push(sample_assignment(&session_base));
    let runner = Arc::new(PendingRunner::default());
    let worker_runner = Arc::clone(&runner);

    let (bridge_transport, mut remote) =
        InProcessTransport::create_pair("bridge-env".into(), "gateway".into());
    remote.connect().await.unwrap();

    let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
    let running = tokio::spawn(async move {
        run_with_control_plane(
            config,
            Box::new(bridge_transport),
            control_plane,
            worker_runner,
            async move {
                let _ = shutdown_rx.await;
            },
        )
        .await
    });

    tokio::time::timeout(Duration::from_secs(2), runner.started.notified())
        .await
        .expect("the session runner should start");

    shutdown_tx.send(()).unwrap();
    let result = tokio::time::timeout(Duration::from_secs(1), running)
        .await
        .expect("shutdown should stop the worker promptly")
        .unwrap();
    assert!(result.is_ok());
    assert!(
        runner.cancelled.load(Ordering::SeqCst),
        "shutdown should cancel the running session task"
    );
}

#[tokio::test]
async fn launcher_reports_a_connect_failure() {
    use crate::transport::{TransportError, TransportMessage};
    use async_trait::async_trait;

    #[derive(Debug)]
    struct RefusingTransport;

    #[async_trait]
    impl Transport for RefusingTransport {
        async fn connect(&mut self) -> Result<(), TransportError> {
            Err(TransportError::ConnectionLost("refused by test".into()))
        }

        async fn disconnect(&mut self) -> Result<(), TransportError> {
            Ok(())
        }

        fn is_connected(&self) -> bool {
            false
        }

        async fn send(&mut self, _: TransportMessage) -> Result<(), TransportError> {
            Err(TransportError::NotConnected)
        }

        async fn receive(&mut self) -> Result<TransportMessage, TransportError> {
            Err(TransportError::NotConnected)
        }

        fn connection_id(&self) -> &'static str {
            "refusing"
        }
    }

    let tmp = tempfile::tempdir().unwrap();
    let mut args = args_with("http://cp.example.test", "env-test");
    args.transport = "in-process".into();
    args.repo_root = Some(tmp.path().to_path_buf());
    let config = BridgeLaunchConfig::resolve(&args, tmp.path(), |_| None).unwrap();

    let error = run_with_control_plane(
        config,
        Box::new(RefusingTransport),
        Arc::new(FakeControlPlane::default()),
        Arc::new(FixedRunner::succeeding()),
        async {},
    )
    .await
    .unwrap_err()
    .to_string();
    assert!(error.contains("could not connect"), "{error}");
    assert!(error.contains("refused by test"), "{error}");
}

// ─── Permission timeouts and the missing lifecycle states ───

async fn permission_test_bridge(tmp: &Path, epoch: u64) -> Bridge {
    let mut config = worker_config(tmp).bridge_config();
    config.archive_base = tmp.join("archives");
    let (transport, _remote) =
        InProcessTransport::create_pair("bridge-perm".into(), "gateway-perm".into());
    let mut bridge = Bridge::with_control_plane(
        config,
        Box::new(transport),
        Arc::new(FakeControlPlane {
            worker_epoch: epoch,
            ..FakeControlPlane::default()
        }),
    );
    bridge.connect().await.unwrap();
    if epoch != 0 {
        bridge.register().await.unwrap();
    }
    bridge
}

async fn spawn_permission_session(bridge: &mut Bridge, tmp: &Path) {
    std::fs::create_dir_all(tmp.join("sessions")).unwrap();
    let assignment = sample_assignment(&tmp.join("sessions"));
    bridge.spawn_session(&assignment).await.unwrap();
    bridge.mark_session_running("s1").unwrap();
}

fn running_permission_session() -> (
    HashMap<String, RunningSession>,
    tokio::sync::mpsc::UnboundedReceiver<ChildPermissionDecision>,
) {
    let (permission_tx, decisions) =
        tokio::sync::mpsc::unbounded_channel::<ChildPermissionDecision>();
    let mut running = HashMap::new();
    running.insert(
        "s1".to_string(),
        RunningSession {
            handle: tokio::spawn(async {}),
            stop: SessionStop::new(),
            permission_tx,
        },
    );
    (running, decisions)
}

fn child_request(request_id: &str) -> ChildPermissionRequest {
    ChildPermissionRequest {
        session_id: "s1".into(),
        request_id: request_id.into(),
        tool_name: "Bash".into(),
        input: serde_json::json!({ "command": "rm -rf /tmp/x" }),
        reason: "needs approval".into(),
        allow_session: false,
    }
}

#[tokio::test]
async fn an_unanswered_child_permission_times_out_and_denies() {
    let tmp = tempfile::tempdir().unwrap();
    let mut bridge = permission_test_bridge(tmp.path(), 0).await;
    spawn_permission_session(&mut bridge, tmp.path()).await;
    let (running, mut decisions) = running_permission_session();

    let (timeout_tx, mut timeout_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    let mut tracker = PermissionTracker::new(Some(Duration::from_millis(50)), timeout_tx);

    tracker
        .register(&mut bridge, &running, child_request("child-req-timeout"))
        .await;
    assert_eq!(tracker.len(), 1);
    assert_eq!(
        bridge.session_state("s1"),
        Some(&BridgeSessionState::AwaitingPermission)
    );

    let request_id = tokio::time::timeout(Duration::from_secs(2), timeout_rx.recv())
        .await
        .expect("the bounded wait should expire")
        .expect("the timeout channel should stay open");
    assert_eq!(request_id, "child-req-timeout");

    tracker.expire(&mut bridge, &request_id);

    let decision = decisions
        .recv()
        .await
        .expect("the child should receive a decision");
    assert!(!decision.allow);
    assert!(
        decision.message.contains("timed out"),
        "the message must report the timeout, not a denial by the user: {}",
        decision.message
    );
    assert_eq!(tracker.len(), 0, "the pending map is empty");
    assert_eq!(
        bridge.session_state("s1"),
        Some(&BridgeSessionState::Running),
        "the session leaves AwaitingPermission after its last request"
    );
    assert!(matches!(
        bridge.get_permission_response("child-req-timeout"),
        Some(PermissionResponse::Deny)
    ));

    // A gateway answer that arrives after the deadline cannot resolve the
    // dead request or overwrite the denial the child already received.
    assert!(!bridge.respond_to_permission(
        "child-req-timeout",
        PermissionResponse::Allow { always: true }
    ));
    assert!(matches!(
        bridge.get_permission_response("child-req-timeout"),
        Some(PermissionResponse::Deny)
    ));
}

#[tokio::test]
async fn a_timely_child_permission_answer_beats_the_deadline() {
    let tmp = tempfile::tempdir().unwrap();
    let mut bridge = permission_test_bridge(tmp.path(), 0).await;
    spawn_permission_session(&mut bridge, tmp.path()).await;
    let (running, mut decisions) = running_permission_session();

    let (timeout_tx, mut timeout_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    let mut tracker = PermissionTracker::new(Some(Duration::from_millis(50)), timeout_tx);

    tracker
        .register(&mut bridge, &running, child_request("child-req-answered"))
        .await;
    assert_eq!(tracker.len(), 1);

    assert!(bridge.respond_to_permission(
        "child-req-answered",
        PermissionResponse::Allow { always: true }
    ));
    tracker.deliver(&mut bridge, "child-req-answered");

    let decision = decisions
        .recv()
        .await
        .expect("the child should receive the answer");
    assert!(decision.allow);
    assert!(decision.allow_session);
    assert_eq!(tracker.len(), 0);
    assert_eq!(
        bridge.session_state("s1"),
        Some(&BridgeSessionState::Running)
    );

    // Dropping the pending entry stops the bounded wait: no timeout fires
    // after the answer.
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert!(
        timeout_rx.try_recv().is_err(),
        "an answered request must not report a timeout"
    );
}

/// A permission answer in the shape the gateway sends it back.
fn permission_answer(request_id: &str, allowed: bool) -> TransportMessage {
    TransportMessage {
        r#type: "permission_response".into(),
        correlation_id: Some(request_id.to_string()),
        payload: serde_json::json!({
            "request_id": request_id,
            "allowed": allowed,
            "always": false,
        })
        .to_string(),
        metadata: std::collections::HashMap::new(),
    }
}

#[tokio::test]
async fn a_child_permission_round_trips_through_the_relay_exactly_once() {
    let tmp = tempfile::tempdir().unwrap();
    let mut config = worker_config(tmp.path()).bridge_config();
    config.archive_base = tmp.path().join("archives");
    let (transport, mut gateway) =
        InProcessTransport::create_pair("bridge-perm".into(), "gateway-perm".into());
    gateway.connect().await.unwrap();
    let mut bridge = Bridge::with_control_plane(
        config,
        Box::new(transport),
        Arc::new(FakeControlPlane::default()),
    );
    bridge.connect().await.unwrap();
    spawn_permission_session(&mut bridge, tmp.path()).await;
    let (running, mut decisions) = running_permission_session();

    // No timeout: the relay is what decides whether an answer may resolve.
    let (timeout_tx, _timeout_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    let mut tracker = PermissionTracker::new(None, timeout_tx);
    let mut events = bridge.subscribe();

    // The child asks; the launcher registers it under the child's own id
    // and flushes it over the transport.
    tracker
        .register(&mut bridge, &running, child_request("child-req-1"))
        .await;

    // It reaches the gateway as a `permission_request`, carrying the
    // child's id and the session it belongs to.
    let request = tokio::time::timeout(Duration::from_secs(2), gateway.receive())
        .await
        .expect("the request reaches the gateway")
        .unwrap();
    assert_eq!(request.r#type, "permission_request");
    assert_eq!(request.correlation_id.as_deref(), Some("child-req-1"));
    let payload: Value = serde_json::from_str(&request.payload).unwrap();
    assert_eq!(payload["request_id"], "child-req-1");
    assert_eq!(payload["session_id"], "s1");

    // The gateway answers; the bridge relays it, resolves the router and
    // broadcasts the resolution, which the launcher turns into a decision.
    let reply = bridge
        .handle_transport_message(&permission_answer("child-req-1", true))
        .unwrap();
    assert_eq!(reply.r#type, "permission_result");
    let resolved = loop {
        let event = tokio::time::timeout(Duration::from_secs(2), events.recv())
            .await
            .expect("a resolution is broadcast")
            .expect("the event channel stays open");
        if let BridgeEvent::PermissionResolved { request_id, .. } = event {
            break request_id;
        }
    };
    assert_eq!(resolved, "child-req-1");
    tracker.deliver(&mut bridge, &resolved);

    let decision = decisions
        .recv()
        .await
        .expect("the child receives its answer");
    assert_eq!(decision.request_id, "child-req-1");
    assert!(decision.allow);
    assert!(
        decisions.try_recv().is_err(),
        "the child must receive exactly one answer"
    );

    // A replay of the same answer is refused by the relay: it resolves
    // nothing and never reaches the child a second time.
    let replay = bridge
        .handle_transport_message(&permission_answer("child-req-1", true))
        .unwrap();
    let replay_payload: Value = serde_json::from_str(&replay.payload).unwrap();
    assert_eq!(replay_payload["resolved"], false);
    assert!(
        events.try_recv().is_err(),
        "a duplicate must not broadcast a second resolution"
    );
    assert!(
        decisions.try_recv().is_err(),
        "a duplicate must not reach the child"
    );
}

#[tokio::test]
async fn launcher_drives_each_missing_state_and_refuses_invalid_moves() {
    let tmp = tempfile::tempdir().unwrap();
    let mut bridge = permission_test_bridge(tmp.path(), 0).await;
    spawn_permission_session(&mut bridge, tmp.path()).await;

    // The spawner's sequence for a directory session: Preparing then
    // Spawning, never CreatingWorktree.
    assert_eq!(
        bridge.sessions.get("s1").unwrap().state_machine.history,
        vec![
            BridgeSessionState::Assigned,
            BridgeSessionState::Preparing,
            BridgeSessionState::Spawning,
            BridgeSessionState::Running,
        ]
    );

    let (running, mut decisions) = running_permission_session();
    let (timeout_tx, _timeout_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    let mut tracker = PermissionTracker::new(None, timeout_tx);
    tracker
        .register(&mut bridge, &running, child_request("child-req-state"))
        .await;
    assert_eq!(
        bridge.session_state("s1"),
        Some(&BridgeSessionState::AwaitingPermission)
    );

    // A waiting session cannot skip the return to Running.
    assert!(
        bridge
            .sessions
            .get_mut("s1")
            .unwrap()
            .state_machine
            .transition(BridgeSessionState::Archiving)
            .is_err()
    );

    assert!(bridge.respond_to_permission("child-req-state", PermissionResponse::Deny));
    tracker.deliver(&mut bridge, "child-req-state");
    assert!(decisions.recv().await.is_some());
    assert_eq!(
        bridge.session_state("s1"),
        Some(&BridgeSessionState::Running)
    );

    // A failed runner leaves the session Failed *and released*: the
    // worktree/directories are cleaned and the tracking entry is gone,
    // so a re-assignment cannot reuse the failed run's dirty tree.
    finish_session(
        &mut bridge,
        SessionCompletion {
            session_id: "s1".into(),
            outcome: Err("child exited 1".into()),
        },
    )
    .await;
    assert!(
        !bridge.sessions.contains_key("s1"),
        "a failed session's entry must not survive: {:#?}",
        bridge.session_state("s1")
    );
}

#[tokio::test]
async fn finish_session_reports_completed_for_a_successful_outcome() {
    let tmp = tempfile::tempdir().unwrap();
    let mut bridge = permission_test_bridge(tmp.path(), 9).await;
    spawn_permission_session(&mut bridge, tmp.path()).await;

    finish_session(
        &mut bridge,
        SessionCompletion {
            session_id: "s1".into(),
            outcome: Ok(SessionOutput {
                transcript: "{\"type\":\"result\",\"subtype\":\"success\"}\n".into(),
                usage: UsageStats::default(),
            }),
        },
    )
    .await;

    assert!(
        !bridge.sessions.contains_key("s1"),
        "a completed session is removed from tracking"
    );
    let frames = bridge.take_pending_session_writes();
    let states: Vec<String> = frames
        .iter()
        .map(|frame| {
            let payload: Value = serde_json::from_str(&frame.payload).unwrap();
            payload["state"].as_str().unwrap().to_string()
        })
        .collect();
    assert_eq!(
        states,
        vec!["completed".to_string()],
        "the final write is Completed, not Failed"
    );
}

/// Build a real, long-lived session child command, as the runner would.
#[cfg(unix)]
fn long_lived_child() -> Command {
    let mut command = Command::new("sh");
    command
        .args(["-c", "sleep 60"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    command
}

/// Whether `pid` names a live process, via the POSIX `kill -0` probe the
/// workspace uses elsewhere instead of `libc::kill`.
#[cfg(unix)]
fn process_is_alive(pid: u32) -> bool {
    std::process::Command::new("kill")
        .arg("-0")
        .arg(pid.to_string())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .expect("run kill -0")
        .success()
}

/// A session child spawned through the runner's registration path is
/// registered with the bridge and killed by the cleanup that ends the
/// session — not merely forgotten.
#[cfg(unix)]
#[tokio::test]
async fn a_spawned_session_process_is_registered_and_killed_by_cleanup() {
    let tmp = tempfile::tempdir().unwrap();
    let mut bridge = permission_test_bridge(tmp.path(), 0).await;
    spawn_permission_session(&mut bridge, tmp.path()).await;

    // The registry the bridge's cleanup reads from.
    let registry = bridge.process_registry();

    let mut command = long_lived_child();
    let (child, tree) = spawn_registered_child(&mut command, "s1", Some(&registry))
        .expect("the session child should spawn");
    let pid = child.id().expect("the child should have a pid");
    assert!(tree.is_some(), "a registered child owns a process tree");
    assert!(
        registry.contains("s1"),
        "the spawned session child must be registered for cleanup"
    );
    assert!(
        process_is_alive(pid),
        "the session child should be running before cleanup"
    );
    // A pid alone cannot prove liveness after cleanup: the kernel may
    // reuse it for a process another test started in the meantime, which
    // made this assertion fail only when the suite ran in parallel. The
    // start time distinguishes the child from a stranger.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let start_time = codape_core::process_tree::process_start_time(pid);
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    assert!(
        start_time.is_some(),
        "a running child must have a kernel start time"
    );

    // Drive the child the way the worker's runner does, so this is a real
    // running session rather than a bare process.
    let session_dir = tmp.path().join("sessions/s1");
    let handle = tokio::spawn(async move {
        run_child_streaming(
            child,
            "s1",
            &session_dir,
            None,
            None,
            None,
            SessionStop::new(),
            Duration::from_secs(5),
            false,
        )
        .await
    });

    // Ending the session runs cleanup, which must terminate the process it
    // registered.
    bridge
        .complete_session("s1", "", UsageStats::default())
        .await
        .unwrap();
    assert!(
        !registry.contains("s1"),
        "cleanup deregisters the session's process"
    );

    let outcome = tokio::time::timeout(Duration::from_secs(5), handle)
        .await
        .expect("the killed child should stop the reader")
        .unwrap();
    assert!(outcome.is_err(), "a killed session is not a success");

    // The process is gone, not merely removed from the map.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    assert!(
        codape_core::process_tree::process_start_time(pid) != start_time,
        "the session child should not be left running after cleanup"
    );
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    assert!(
        !process_is_alive(pid),
        "the session child should not be left running after cleanup"
    );
}

/// A failed session never reaches `complete_session`, so it must be
/// deregistered directly or the registry would grow without bound.
#[cfg(unix)]
#[tokio::test]
async fn fail_session_deregisters_the_session_process() {
    let tmp = tempfile::tempdir().unwrap();
    let mut bridge = permission_test_bridge(tmp.path(), 0).await;
    spawn_permission_session(&mut bridge, tmp.path()).await;
    let registry = bridge.process_registry();

    let mut command = long_lived_child();
    let (mut child, _tree) = spawn_registered_child(&mut command, "s1", Some(&registry))
        .expect("the session child should spawn");
    assert!(registry.contains("s1"));

    bridge.fail_session("s1", "child exited 1".into());

    assert!(
        !registry.contains("s1"),
        "a failed session must be deregistered"
    );

    let _ = child.start_kill();
    let _ = child.wait().await;
}
