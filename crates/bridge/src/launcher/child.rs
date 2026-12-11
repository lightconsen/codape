//! Running one session child: spawning it inside a process tree, streaming
//! its stdout/stderr into permission decisions and usage accounting, and the
//! graceful-then-hard termination that shuts it down.

use std::path::Path;
use std::process::ExitStatus;
#[cfg(unix)]
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use codape_core::process_tree::{JobLimits, ProcessTree};
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWriteExt, BufReader};
use tokio::process::{Child, Command};

use crate::archive::{ProcessRegistry, UsageStats};
use crate::launcher::{
    ChildPermissionDecision, ChildPermissionRequest, SESSION_SHUTDOWN_GRACE, SessionOutput,
    SessionOutputLine, SessionStop,
};
/// Spawn a session child inside a process tree and register it for cleanup.
///
/// The tree is created and armed before the spawn, so on Windows the child is
/// created suspended and joined to the Job Object before it runs. When a
/// registry is supplied the tree is registered under `session_id`, which is
/// what lets [`codape_bridge::orchestrator::Bridge::complete_session`]'s
/// cleanup terminate the whole tree. Without a registry (a standalone runner)
/// the child is spawned normally.
pub(super) fn spawn_registered_child(
    command: &mut Command,
    session_id: &str,
    registry: Option<&ProcessRegistry>,
) -> Result<(Child, Option<Arc<ProcessTree>>), String> {
    let Some(registry) = registry else {
        let child = command
            .spawn()
            .map_err(|err| format!("failed to start the session process: {err}"))?;
        return Ok((child, None));
    };

    let tree = Arc::new(
        ProcessTree::create(JobLimits::default())
            .map_err(|err| format!("cannot create a process tree for the session: {err}"))?,
    );
    tree.prepare(command.as_std_mut());
    let mut child = command
        .spawn()
        .map_err(|err| format!("failed to start the session process: {err}"))?;
    if let Some(pid) = child.id()
        && let Err(err) = tree.attach_pid(pid)
    {
        // The child is not in the tree it was promised; it must not run
        // outside the job that would have owned it.
        let _ = child.start_kill();
        return Err(format!(
            "cannot attach the session process to its tree: {err}"
        ));
    }
    registry.track_tree(session_id, Arc::clone(&tree));
    Ok((child, Some(tree)))
}

/// Captured stdout for one session.
#[derive(Debug, Default)]
pub(super) struct StreamCapture {
    transcript: String,
    /// The turn's usage: the final `result` frame's totals when it carries
    /// them, otherwise the sum of every assistant frame's own usage.
    usage: UsageStats,
    /// Usage summed from the assistant frames, kept separately so the result
    /// frame can override it and tests can see both.
    streamed_usage: UsageStats,
    /// Detail from the final `result` frame when the turn reported an error.
    result_error: Option<String>,
}

/// How long a stopped session gets before it is killed.
///
/// `CODAPE_BRIDGE_SHUTDOWN_GRACE_SECS` overrides the default; a session whose
/// child has real cleanup to do (writing a transcript, stopping a database)
/// needs more than five seconds, and the right value depends on that child.
#[must_use]
pub(super) fn shutdown_grace() -> Duration {
    shutdown_grace_from(
        std::env::var("CODAPE_BRIDGE_SHUTDOWN_GRACE_SECS")
            .ok()
            .as_deref(),
    )
}

/// The override rule, pure so a test does not have to mutate the process
/// environment (which the workspace forbids outside `unsafe`).
#[must_use]
pub(super) fn shutdown_grace_from(value: Option<&str>) -> Duration {
    value
        .and_then(|value| value.trim().parse::<u64>().ok())
        .filter(|seconds| *seconds > 0)
        .map_or(SESSION_SHUTDOWN_GRACE, Duration::from_secs)
}

/// Run a child with piped stdout/stderr, streaming both concurrently.
///
/// The two pipes are drained by separate tasks, so a full stderr pipe cannot
/// block stdout (or the child). Stdout lines form the transcript and the final
/// `result` frame supplies usage. On a stop request the child is asked to exit
/// gracefully, given `grace`, and killed if it does not.
pub(super) async fn run_child_streaming(
    mut child: Child,
    session_id: &str,
    session_dir: &Path,
    output: Option<tokio::sync::mpsc::UnboundedSender<SessionOutputLine>>,
    permission_requests: Option<tokio::sync::mpsc::UnboundedSender<ChildPermissionRequest>>,
    decisions: Option<tokio::sync::mpsc::UnboundedReceiver<ChildPermissionDecision>>,
    stop: SessionStop,
    grace: Duration,
    // Whether the child leads its own process group, in which case the
    // graceful stop also reaches the session's own children.
    group_leader: bool,
) -> Result<SessionOutput, String> {
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| "session process has no stdout pipe".to_string())?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| "session process has no stderr pipe".to_string())?;
    let mut child_stdin = child.stdin.take();

    let stdout_session = session_id.to_string();
    let stderr_session = session_id.to_string();
    let stdout_output = output.clone();
    let stderr_output = output;
    let stdout_task = tokio::spawn(read_stdout(
        stdout,
        stdout_session,
        stdout_output,
        permission_requests,
    ));
    let stderr_task = tokio::spawn(read_stderr(stderr, stderr_session, stderr_output));

    // A runner with no launcher still needs a channel to select on, or the
    // select has to special-case its absence. Keeping a sender alive means
    // this receiver never reports "all senders dropped" and spins.
    let (keepalive_tx, keepalive_rx) = tokio::sync::mpsc::unbounded_channel();
    let mut decisions = decisions.unwrap_or(keepalive_rx);
    let _keepalive = keepalive_tx;
    let mut decision_channel_open = true;

    let (status, cancelled) = loop {
        tokio::select! {
            status = child.wait() => break (
                status.map_err(|err| format!("failed to wait for the session process: {err}"))?,
                false,
            ),
            () = stop.wait() => break (
                terminate_child(&mut child, grace, group_leader).await?,
                true,
            ),
            decision = decisions.recv(), if decision_channel_open => {
                match decision {
                    Some(decision) => {
                        write_child_decision(&mut child_stdin, decision).await;
                    }
                    // The launcher dropped every sender; stop polling rather
                    // than spin on a permanently ready `None`.
                    None => decision_channel_open = false,
                }
            }
        }
    };

    let capture = stdout_task
        .await
        .map_err(|err| format!("session stdout reader failed: {err}"))??;
    let stderr_text = stderr_task
        .await
        .map_err(|err| format!("session stderr reader failed: {err}"))??;

    // The transcript belongs to the session directory even when the turn
    // failed or the worker is shutting down; keep the partial stream.
    write_session_file(session_dir, "transcript.jsonl", &capture.transcript);
    write_session_file(session_dir, "stderr.log", &stderr_text);

    if cancelled {
        return Err("session terminated during bridge shutdown".to_string());
    }
    if let Some(error) = capture.result_error {
        return Err(error);
    }
    if !status.success() {
        let status = exit_status_label(status);
        let detail: String = stderr_text.trim().chars().take(200).collect();
        return Err(if detail.is_empty() {
            status
        } else {
            format!("{status}: {detail}")
        });
    }

    Ok(SessionOutput {
        transcript: capture.transcript,
        usage: capture.usage,
    })
}

/// Write one decision to the child as a `control_response` line.
///
/// A broken pipe is not an error: the child may have exited between asking
/// and being answered. Logging it keeps the session's reader alive and lets
/// the exit status explain what happened.
pub(super) async fn write_child_decision(
    stdin: &mut Option<tokio::process::ChildStdin>,
    decision: ChildPermissionDecision,
) {
    let Some(stdin) = stdin.as_mut() else {
        tracing::warn!(
            request_id = %decision.request_id,
            "session child has no stdin pipe; dropping permission decision"
        );
        return;
    };

    let frame = if decision.allow {
        let mut frame = codape_events::protocol::ControlResponseFrame::allow(
            &decision.request_id,
            &decision.message,
        );
        if decision.allow_session {
            frame = frame.with_allow_session(true);
        }
        frame
    } else {
        codape_events::protocol::ControlResponseFrame::deny(&decision.request_id, &decision.message)
    };
    let line = frame.to_line();

    if let Err(error) = stdin.write_all(line.as_bytes()).await {
        tracing::warn!(
            request_id = %decision.request_id,
            error = %error,
            "could not write a control response to the session child"
        );
        return;
    }
    if let Err(error) = stdin.flush().await {
        tracing::warn!(
            request_id = %decision.request_id,
            error = %error,
            "could not flush a control response to the session child"
        );
    }
}

/// Read stdout line by line, forwarding it to tracing, the transport, and the
/// captured transcript.
///
/// A `control_request` line is also handed to the launcher loop: the child is
/// waiting on the answer, and the transcript alone does not unblock it.
pub(super) async fn read_stdout<R>(
    reader: R,
    session_id: String,
    output: Option<tokio::sync::mpsc::UnboundedSender<SessionOutputLine>>,
    permission_requests: Option<tokio::sync::mpsc::UnboundedSender<ChildPermissionRequest>>,
) -> Result<StreamCapture, String>
where
    R: AsyncRead + Unpin,
{
    let mut capture = StreamCapture::default();
    let mut lines = BufReader::new(reader).lines();

    while let Some(line) = lines
        .next_line()
        .await
        .map_err(|err| format!("failed to read session stdout: {err}"))?
    {
        tracing::debug!(session_id = %session_id, stream = "stdout", "{}", line);
        forward_output(output.as_ref(), &session_id, "stdout", &line);
        capture.transcript.push_str(&line);
        capture.transcript.push('\n');

        let Ok(frame) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        match frame.get("type").and_then(Value::as_str) {
            Some("control_request") => {
                match codape_events::protocol::ControlRequestFrame::parse_line(&line) {
                    Ok(request) => {
                        // Only tool approvals become child permission requests;
                        // an elicitation question is not this reader's concern.
                        if let (Some(sender), Some(body)) =
                            (permission_requests.as_ref(), request.as_can_use_tool())
                        {
                            let _ = sender.send(ChildPermissionRequest {
                                session_id: session_id.clone(),
                                request_id: request.request_id.clone(),
                                tool_name: body.tool_name.clone(),
                                input: body.input.clone(),
                                reason: body.reason.clone(),
                                allow_session: body.allow_session,
                            });
                        }
                    }
                    // One malformed line must not take down the reader: the
                    // child is still waiting for an answer it will not get,
                    // but the rest of the transcript is still useful.
                    Err(error) => tracing::warn!(
                        session_id = %session_id,
                        error = %error,
                        "ignoring a malformed control_request from the session child"
                    ),
                }
                continue;
            }
            // An assistant frame carries its own usage; the turn's total is
            // the sum of them unless the result frame reports one.
            Some("assistant") => {
                if let Some(usage) = frame
                    .get("message")
                    .and_then(|message| message.get("usage"))
                {
                    capture.streamed_usage =
                        add_usage(capture.streamed_usage, usage_from_usage(usage));
                }
                continue;
            }
            Some("result") => {}
            _ => continue,
        }

        // The final `result` frame may carry the turn's totals, or it may not
        // carry usage at all (an older child, or a provider that reports per
        // message). The assistant frames' usage was accumulated above, so a
        // session that never emits totals still reports what it spent; the
        // result frame wins when it does carry them, because its numbers are
        // the provider's own totals rather than our sum.
        let from_result = usage_from_result(&frame);
        // Copied out, not moved: `streamed_usage` keeps accumulating.
        let streamed_so_far = capture.streamed_usage;
        capture.usage = if from_result.input_tokens == 0
            && from_result.output_tokens == 0
            && from_result.cache_read_tokens == 0
            && from_result.cache_creation_tokens == 0
        {
            streamed_so_far
        } else {
            from_result
        };
        if frame
            .get("is_error")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            capture.result_error = Some(result_error_message(&frame));
        }
    }

    Ok(capture)
}

/// Read stderr line by line, forwarding it to tracing and the transport, and
/// keeping the text.
pub(super) async fn read_stderr<R>(
    reader: R,
    session_id: String,
    output: Option<tokio::sync::mpsc::UnboundedSender<SessionOutputLine>>,
) -> Result<String, String>
where
    R: AsyncRead + Unpin,
{
    let mut text = String::new();
    let mut lines = BufReader::new(reader).lines();

    while let Some(line) = lines
        .next_line()
        .await
        .map_err(|err| format!("failed to read session stderr: {err}"))?
    {
        tracing::warn!(session_id = %session_id, stream = "stderr", "{}", line);
        forward_output(output.as_ref(), &session_id, "stderr", &line);
        text.push_str(&line);
        text.push('\n');
    }

    Ok(text)
}

/// Hand one line to the worker's output channel, if one was supplied.
///
/// A closed channel means the worker is gone; the local transcript is still
/// written, so this is not an error.
pub(super) fn forward_output(
    output: Option<&tokio::sync::mpsc::UnboundedSender<SessionOutputLine>>,
    session_id: &str,
    stream: &'static str,
    line: &str,
) {
    if let Some(output) = output {
        let _ = output.send(SessionOutputLine {
            session_id: session_id.to_string(),
            stream,
            line: line.to_string(),
        });
    }
}

/// Add two usage reports, field by field.
pub(super) fn add_usage(total: UsageStats, add: UsageStats) -> UsageStats {
    UsageStats {
        input_tokens: total.input_tokens.saturating_add(add.input_tokens),
        output_tokens: total.output_tokens.saturating_add(add.output_tokens),
        cache_read_tokens: total
            .cache_read_tokens
            .saturating_add(add.cache_read_tokens),
        cache_creation_tokens: total
            .cache_creation_tokens
            .saturating_add(add.cache_creation_tokens),
        cost_usd: total.cost_usd + add.cost_usd,
    }
}

/// Read a usage object in either spelling.
pub(super) fn usage_from_usage(usage: &Value) -> UsageStats {
    let tokens = |keys: &[&str]| -> usize {
        usize::try_from(
            keys.iter()
                .find_map(|key| usage.get(*key))
                .and_then(Value::as_u64)
                .unwrap_or(0),
        )
        .unwrap_or(usize::MAX)
    };
    UsageStats {
        input_tokens: tokens(&["input_tokens"]),
        output_tokens: tokens(&["output_tokens"]),
        cache_read_tokens: tokens(&["cache_read_input_tokens", "cache_read_tokens"]),
        cache_creation_tokens: tokens(&["cache_creation_input_tokens", "cache_creation_tokens"]),
        cost_usd: usage.get("cost_usd").and_then(Value::as_f64).unwrap_or(0.0),
    }
}

/// Extract usage from a stream-json `result` frame.
///
/// The protocol preserves provider fields it does not model, so both the
/// Anthropic spelling (`cache_read_input_tokens`) and the shorter archive
/// spelling (`cache_read_tokens`) are accepted.
pub(super) fn usage_from_result(frame: &Value) -> UsageStats {
    let usage = frame.get("usage");
    let tokens = |keys: &[&str]| -> usize {
        usize::try_from(
            usage
                .and_then(|usage| keys.iter().find_map(|key| usage.get(*key)))
                .and_then(Value::as_u64)
                .unwrap_or(0),
        )
        .unwrap_or(usize::MAX)
    };

    UsageStats {
        input_tokens: tokens(&["input_tokens"]),
        output_tokens: tokens(&["output_tokens"]),
        cache_read_tokens: tokens(&["cache_read_input_tokens", "cache_read_tokens"]),
        cache_creation_tokens: tokens(&["cache_creation_input_tokens", "cache_creation_tokens"]),
        cost_usd: frame
            .get("total_cost_usd")
            .or_else(|| frame.get("cost_usd"))
            .and_then(Value::as_f64)
            .unwrap_or(0.0),
    }
}

/// Build the failure detail from an error `result` frame.
pub(super) fn result_error_message(frame: &Value) -> String {
    let subtype = frame
        .get("subtype")
        .and_then(Value::as_str)
        .unwrap_or("error");
    let detail = frame
        .get("error")
        .and_then(Value::as_str)
        .or_else(|| frame.get("result").and_then(Value::as_str))
        .unwrap_or("");
    if detail.trim().is_empty() {
        format!("session reported {subtype}")
    } else {
        format!("session reported {subtype}: {}", detail.trim())
    }
}

/// Ask the child to exit, wait at most `grace`, then kill it.
pub(super) async fn terminate_child(
    child: &mut Child,
    grace: Duration,
    // Only read on Unix; Windows has no signals.
    #[cfg_attr(not(unix), allow(unused_variables))] group_leader: bool,
) -> Result<ExitStatus, String> {
    // The child may have exited between the stop signal and this point.
    if let Some(status) = child
        .try_wait()
        .map_err(|err| format!("failed to inspect the session process: {err}"))?
    {
        return Ok(status);
    }

    #[cfg(unix)]
    {
        if let Some(pid) = child.id() {
            // The workspace denies `unsafe`, so this goes through the POSIX
            // `kill` utility rather than `libc::kill`.
            //
            // A session spawned through `spawn_registered_child` is its own
            // group leader (`ProcessTree` calls `process_group(0)`), so its
            // group is signalled and the session's own children get the
            // graceful request too. The caller says whether that is the case:
            // a pid that is merely *some* group's id would signal an unrelated
            // group, and guessing by trying the group first did exactly that
            // in a test harness.
            signal(pid, group_leader).await;
        }
    }
    #[cfg(not(unix))]
    {
        // Windows has no SIGTERM; TerminateProcess is the platform's
        // termination request.
        let _ = child.start_kill();
    }

    if let Ok(status) = tokio::time::timeout(grace, child.wait()).await {
        status.map_err(|err| format!("failed to wait for the session process: {err}"))
    } else {
        let _ = child.start_kill();
        child
            .wait()
            .await
            .map_err(|err| format!("failed to kill the session process: {err}"))
    }
}

/// `kill -TERM` the process, or the process group it leads when `group` is
/// set. Returns whether the signal was delivered.
///
/// A pid of 0 is refused before it reaches `kill`: `kill -TERM 0` and
/// `kill -TERM -0` both signal **the caller's own process group**, so under
/// `cargo test` — where every test binary shares the runner's group — that
/// request would end the job. A session child always has a real pid, so 0 here
/// can only come from a spawn that failed strangely, not from a session to
/// stop.
///
/// A group request for the caller's own group is refused for the same reason.
/// `-<pid>` names a *group*, not a process, so if the recorded pid happens to
/// equal the id of the group this process is in, the call signals everything
/// in it. That is not a hypothetical: `cargo nextest` gives each test binary
/// its own group, so the binary is the group leader and its pgid is its own
/// pid; killing that group takes down every test running in the binary at
/// once and nextest reports them all as `SIGTERM`. [`super::process_tree`]'s
/// `signs_a_target` already carries this guard; this fn did not.
#[cfg(unix)]
pub(super) async fn signal(pid: u32, group: bool) -> bool {
    if pid <= 1 {
        return false;
    }
    if group {
        // SAFETY: `getpgrp` only reads process state.
        #[allow(unsafe_code)]
        let own_group = unsafe { libc::getpgrp() };
        if u32::try_from(own_group).is_ok_and(|own| own == pid) {
            tracing::warn!(pid, "refusing to signal the caller's own process group");
            return false;
        }
    }
    let target = if group {
        format!("-{pid}")
    } else {
        pid.to_string()
    };
    match Command::new("kill")
        .arg("-TERM")
        .arg(&target)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .await
    {
        Ok(status) if status.success() => true,
        Ok(status) => {
            tracing::debug!(
                pid,
                group,
                status = ?status.code(),
                "SIGTERM was not delivered"
            );
            false
        }
        Err(err) => {
            tracing::warn!(pid, error = %err, "could not run kill to terminate the session process");
            false
        }
    }
}

pub(super) fn exit_status_label(status: ExitStatus) -> String {
    status.code().map_or_else(
        || "terminated by signal".to_string(),
        |code| format!("exit code {code}"),
    )
}

/// Write a session artifact, logging rather than failing when it cannot be
/// written (the turn's outcome is more important than the local copy).
pub(super) fn write_session_file(session_dir: &Path, name: &str, contents: &str) {
    if let Err(err) = std::fs::create_dir_all(session_dir) {
        tracing::warn!(
            dir = %session_dir.display(),
            error = %err,
            "cannot create session directory for {name}"
        );
        return;
    }
    if let Err(err) = std::fs::write(session_dir.join(name), contents) {
        tracing::warn!(
            dir = %session_dir.display(),
            file = name,
            error = %err,
            "cannot write session artifact"
        );
    }
}
