//! Running one hook: the timeout wrapper, the subprocess plumbing for
//! command hooks, the http/prompt/mcp-tool variants, and output parsing.

use std::collections::HashMap;

use tokio::io::{AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{ChildStderr, ChildStdin};

use crate::action::{
    ActionPrompt, HookActionRunner, interpolate_tool_input, parse_answer, substitute_arguments,
};
use crate::engine::config::{HookConfig, parse_absolute_paths};
use crate::engine::parse_hook_output;
use crate::engine::{
    CANCEL_LEAD_MS, HookExecutionResult, HookInput, HookType, MAX_HOOK_EVENTS, MAX_HOOK_LINE_BYTES,
    MAX_HOOK_OUTPUT_BYTES, MAX_HOOK_STDERR_BYTES,
};
use crate::events::{HookAction, HookError, HookEvent, HookResult};
use crate::stream::{HookMessage, HookRequestHandler};
use crate::{sandbox, stream};

// ─── Hook Execution ─────────────────────────────────────────────────────────

/// Execute a single hook with timeout.
pub(super) async fn execute_hook_with_timeout(
    hook: &HookConfig,
    input: &HookInput,
    action_runner: Option<&dyn HookActionRunner>,
    request_handler: Option<&dyn HookRequestHandler>,
) -> Result<HookExecutionResult, HookError> {
    let start = std::time::Instant::now();

    if hook.dry_run {
        tracing::info!(
            hook = hook.label(),
            event = input.event,
            "Hook would execute (dry-run)"
        );
    }

    let timeout_ms = hook.timeout_ms;
    // Leave a sliver of the timeout for the cancel message: writing it and
    // then killing is a best-effort courtesy, and it can only happen before
    // the hard timeout does.
    let stream_deadline = tokio::time::Instant::now()
        + std::time::Duration::from_millis(timeout_ms.saturating_sub(CANCEL_LEAD_MS).max(1));
    let execution = async {
        match hook.kind {
            HookType::Command => execute_hook(hook, input, request_handler, stream_deadline).await,
            HookType::Http => execute_http_hook(hook, input).await,
            HookType::Prompt => execute_prompt_hook(hook, input, action_runner, false).await,
            HookType::Agent => execute_prompt_hook(hook, input, action_runner, true).await,
            HookType::McpTool => execute_mcp_tool_hook(hook, input, action_runner).await,
        }
    };
    let result = tokio::time::timeout(std::time::Duration::from_millis(timeout_ms), execution)
        .await
        .unwrap_or(Err(HookError::Timeout(timeout_ms)));

    let elapsed = start.elapsed();

    match &result {
        Ok(exec_result) => {
            tracing::info!(
                hook = hook.label(),
                event = input.event,
                duration_ms = elapsed.as_millis(),
                exit_code = exec_result.exit_code,
                stop = matches!(exec_result.hook_result.action, HookAction::Stop),
                "Hook executed"
            );
        }
        Err(e) => {
            tracing::warn!(
                hook = hook.label(),
                event = input.event,
                duration_ms = elapsed.as_millis(),
                error = ?e,
                "Hook failed"
            );
        }
    }

    // In dry-run mode, suppress stop actions so they don't affect execution.
    if hook.dry_run
        && let Ok(mut exec_result) = result
    {
        if matches!(exec_result.hook_result.action, HookAction::Stop) {
            exec_result.hook_result.action = HookAction::Continue;
            exec_result.hook_result.suppress_output = false;
        }
        return Ok(exec_result);
    }

    result
}

/// Owns the hook's process tree, so anything the hook starts dies with it.
///
/// `kill_on_drop` only signals the direct child. A hook that runs a shell
/// which backgrounds a grandchild — or a wrapper that forks — would leave that
/// process running past a timeout, an oversized output, or the dropped future
/// of a cancelled call. On Unix the tree is the child's process group; on
/// Windows it is a Job Object.
pub(super) struct HookTree(Option<codape_core::process_tree::ProcessTree>);

impl HookTree {
    /// Kill every process in the tree. Signals the group before the parent is
    /// reaped, so the macOS descendant walk still has a chain to follow.
    fn terminate(&self) {
        if let Some(tree) = &self.0 {
            tree.terminate();
        }
    }

    /// The hook exited on its own; its remaining descendants are its own.
    fn disarm(&self) {
        if let Some(tree) = &self.0 {
            tree.disarm();
        }
    }
}

impl Drop for HookTree {
    fn drop(&mut self) {
        self.terminate();
    }
}

/// Stop a hook and everything it started, then reap it.
pub(super) async fn kill_hook_tree(child: &mut tokio::process::Child, tree: &HookTree) {
    tree.terminate();
    let _ = child.start_kill();
    let _ = child.wait().await;
}

/// Execute a single hook subprocess.
///
/// Every way the hook can fail to produce an answer is an `Err`: an
/// undeliverable input, a non-zero exit, an empty stdout, or output that is not
/// a hook result. Only a hook that answered is `Ok`. This is the fail-closed
/// core — [`HookRegistry::fire_hook`] turns the `Err` into a deny on the events
/// that gate.
pub(super) async fn execute_hook(
    hook: &HookConfig,
    input: &HookInput,
    request_handler: Option<&dyn HookRequestHandler>,
    deadline: tokio::time::Instant,
) -> Result<HookExecutionResult, HookError> {
    let input_json = serde_json::to_string(input)?;
    let env = build_hook_env(hook, input);

    // Confinement is decided before anything is spawned. A gating hook that
    // cannot be confined is a failure (`SandboxUnavailable`), which `fire_hook`
    // turns into a deny; a non-gating one is warned about and runs with
    // resource limits only. The handle must stay alive until the child exits —
    // it owns the macOS profile file and, on Windows, the Job Object.
    let gating = input
        .event
        .parse::<HookEvent>()
        .is_ok_and(HookEvent::is_gating);
    let sandbox_handle = sandbox::enforce(sandbox::plan_for_hook(hook), gating)?;

    let mut command = sandbox::sandboxed_command(&hook.command, sandbox_handle.as_ref());
    if let Some(cwd) = &hook.cwd {
        command.current_dir(cwd);
    }
    command
        .envs(&env)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        // A timeout (or any dropped execution) must not leave the hook
        // running; the timeout future is dropped, not awaited.
        .kill_on_drop(true);

    // Limits are installed before exec, so the hook cannot raise them. On
    // Unix they are inherited by the sandbox wrapper and the shell it execs.
    sandbox::apply_resource_limits(&mut command, hook);

    // On Linux without bubblewrap the filesystem backend is Landlock, which
    // is entered from `pre_exec`; the wrapper path needs no preparation here.
    // A gating hook that cannot install its confinement is denied. A
    // non-gating hook has nowhere to deny, so it is warned about and runs with
    // the resource limits installed above — the same policy `enforce` applies
    // when no backend exists at all.
    if let Some(handle) = &sandbox_handle
        && let Err(error) = handle.prepare(command.as_std_mut())
    {
        if gating {
            return Err(HookError::SandboxUnavailable(format!(
                "could not install the hook sandbox: {error}"
            )));
        }
        tracing::warn!(
            %error,
            "could not install the hook sandbox; the hook runs with resource limits only"
        );
    }

    // A Linux memory limit is also a cgroup: created before spawn, attached
    // immediately after. Kept alive until the child has been waited for.
    #[cfg(target_os = "linux")]
    let cgroup = sandbox::prepare_cgroup_limits(hook);

    // Own the whole tree before the child exists. On Windows a process can
    // only belong to one Job Object without nesting, so when the sandbox owns
    // one it also owns the tree (it carries `KILL_ON_JOB_CLOSE`).
    #[cfg(target_os = "windows")]
    let tree = if sandbox_handle.is_some() {
        None
    } else {
        Some(
            codape_core::process_tree::ProcessTree::create(
                codape_core::process_tree::JobLimits::default(),
            )
            .map_err(|error| {
                HookError::SpawnFailed(format!("could not create the hook's Job Object: {error}"))
            })?,
        )
    };
    #[cfg(not(target_os = "windows"))]
    let tree = Some(
        codape_core::process_tree::ProcessTree::create(
            codape_core::process_tree::JobLimits::default(),
        )
        .map_err(|error| {
            HookError::SpawnFailed(format!(
                "could not prepare the hook's process group: {error}"
            ))
        })?,
    );
    if let Some(tree) = &tree {
        tree.prepare(command.as_std_mut());
    }
    let tree = HookTree(tree);

    let mut child = command
        .spawn()
        .map_err(|e| HookError::SpawnFailed(e.to_string()))?;

    // Windows finishes the spawn here: attach the AppContainer token, assign
    // the Job Object and resume the suspended child. This is the same handle
    // `prepare` used, so there is one job, not two.
    #[cfg(target_os = "windows")]
    sandbox::finish_windows_spawn(sandbox_handle.as_ref(), &mut child).await?;

    // Record the child in the tree before anything else observes it. On Unix
    // this captures the process group; on Windows (no sandbox job) it assigns
    // the Job Object and resumes the suspended child.
    if let Some(tracker) = &tree.0 {
        let pid = child.id().ok_or_else(|| {
            HookError::SpawnFailed("the hook exited before it could be tracked".to_string())
        })?;
        tracker.attach_pid(pid).map_err(|error| {
            let _ = child.start_kill();
            HookError::SpawnFailed(format!("could not track the hook's process tree: {error}"))
        })?;
    }

    // Windows has no `RLIMIT_FSIZE`; saying nothing would make the accepted
    // field look enforced.
    #[cfg(target_os = "windows")]
    if hook.max_file_size_mb.is_some() {
        tracing::warn!(
            "hook `max_file_size_mb` is not enforced on Windows; use the OS sandbox for \
             file writes"
        );
    }

    #[cfg(target_os = "linux")]
    if let Some(cgroup) = &cgroup {
        sandbox::attach_cgroup_limits(cgroup, &child);
    }

    let mut stdin = child.stdin.take();
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| HookError::SpawnFailed("hook stdout was not piped".to_string()))?;
    // Draining stderr concurrently is not optional: a hook that fills the
    // stderr pipe blocks forever if nobody reads it while stdout is read.
    let mut stderr_task = tokio::spawn(read_stderr(child.stderr.take()));

    // Deliver the input. See `classify_input_write`: a hook that closes stdin
    // without reading it has declined its input (benign); any other write error
    // means the input genuinely did not arrive (fail closed).
    if let Some(pipe) = stdin.as_mut() {
        let write: std::io::Result<()> = async {
            pipe.write_all(input_json.as_bytes()).await?;
            // In streaming mode the input is the first *line* of a
            // line-delimited protocol, so it needs a terminator before any
            // response can follow. The one-way contract keeps the exact
            // bytes it always had.
            if hook.stream {
                pipe.write_all(b"\n").await?;
            }
            Ok(())
        }
        .await;
        if let Err(e) = &write
            && e.kind() == std::io::ErrorKind::BrokenPipe
        {
            tracing::debug!(
                hook = hook.label(),
                event = input.event,
                "hook closed stdin without reading its input"
            );
        }
        classify_input_write(write)?;
    }

    // The one-way contract ends stdin after the input: a hook that reads
    // stdin to EOF (`sys.stdin.read()`) must see that EOF. Only a hook that
    // declared `stream: true` is kept open for responses and cancel.
    if !hook.stream {
        stdin = None;
    }

    let mut reader = BufReader::new(stdout);
    let mut captured = String::new();
    let mut events = Vec::new();
    let mut total_bytes = 0usize;
    let mut hook_result: Option<HookResult> = None;

    loop {
        // Read incrementally: a hook may ask a question mid-stream and wait
        // for the answer, so buffering the whole body would deadlock.
        let read = tokio::select! {
            read = stream::read_line_capped(&mut reader, MAX_HOOK_LINE_BYTES) => read,
            () = tokio::time::sleep_until(deadline) => {
                cancel_hook(&mut stdin).await;
                kill_hook_tree(&mut child, &tree).await;
                return Err(HookError::Timeout(hook.timeout_ms));
            }
        };

        let Some(line) = read.map_err(|error| map_line_error(&error))? else {
            break;
        };

        total_bytes = total_bytes.saturating_add(line.len());
        if total_bytes > MAX_HOOK_OUTPUT_BYTES {
            kill_hook_tree(&mut child, &tree).await;
            return Err(HookError::OutputTooLarge(MAX_HOOK_OUTPUT_BYTES));
        }

        let line = String::from_utf8_lossy(&line);
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        // Lines after the answer are drained (so the hook is not blocked on a
        // full stdout pipe) but not interpreted: the first answer wins.
        if hook_result.is_some() {
            continue;
        }

        captured.push_str(trimmed);
        captured.push('\n');

        match stream::parse_message(trimmed) {
            Err(error) => {
                kill_hook_tree(&mut child, &tree).await;
                return Err(HookError::UnparseableOutput(error));
            }
            Ok(None) => {}
            Ok(Some(HookMessage::Event(event))) => {
                if events.len() < MAX_HOOK_EVENTS {
                    tracing::debug!(
                        hook = hook.label(),
                        event = %event.event,
                        "hook event"
                    );
                    events.push(event);
                }
            }
            Ok(Some(HookMessage::Log(message))) => {
                tracing::info!(hook = hook.label(), "hook log: {message}");
            }
            Ok(Some(HookMessage::Request(request))) => {
                let answer = stream::response_line(&request, request_handler);
                write_answer(&mut stdin, &request, &answer).await?;
            }
            Ok(Some(HookMessage::Result)) => {
                // `{}` and `{"action":"continue"}` are how a hook says
                // "continue"; unparseable output is not a silent continue.
                hook_result = Some(
                    parse_hook_output_line(trimmed)
                        .map_err(|e| HookError::UnparseableOutput(e.to_string()))?,
                );
            }
        }
    }

    // stdout closed, but the process may still be running. Wait for it under
    // the same deadline: a hook that prints its answer and then hangs is a
    // failed hook, exactly as it was when the whole output was buffered.
    let status = if let Ok(status) = tokio::time::timeout_at(deadline, child.wait()).await {
        status.map_err(|e| HookError::SpawnFailed(e.to_string()))?
    } else {
        cancel_hook(&mut stdin).await;
        kill_hook_tree(&mut child, &tree).await;
        return Err(HookError::Timeout(hook.timeout_ms));
    };

    // A descendant that inherited stderr can hold the pipe open after the hook
    // exits. Diagnostics are not worth waiting past the deadline for: stop the
    // reader and report what was collected.
    let stderr = match tokio::time::timeout_at(deadline, &mut stderr_task).await {
        Ok(Ok(text)) => text,
        Ok(Err(_)) => String::new(),
        Err(_) => {
            stderr_task.abort();
            String::new()
        }
    };
    let exit_code = status.code().unwrap_or(-1);

    // A hook that did not exit cleanly did not answer, even if it printed a
    // result first: the exit status is part of the answer.
    if exit_code != 0 {
        // The exit status alone does not say *why* (a sandbox refusal, a
        // missing interpreter, a failing command), so keep a bounded stderr
        // excerpt with it.
        let excerpt: String = stderr.chars().take(512).collect();
        tracing::warn!(
            hook = hook.label(),
            event = input.event,
            exit_code,
            stderr = %excerpt.trim(),
            "hook exited non-zero"
        );
        return Err(HookError::ExecutionFailed(exit_code));
    }

    let hook_result = hook_result.ok_or(HookError::NoOutput)?;

    // The hook answered and exited cleanly; anything it deliberately left
    // running is not ours to kill.
    tree.disarm();

    Ok(HookExecutionResult {
        hook_result,
        stdout: captured,
        stderr,
        exit_code,
        events,
        status_message: None,
    })
}

/// Send one answer to a hook that asked a question.
pub(super) async fn write_answer(
    stdin: &mut Option<ChildStdin>,
    request: &crate::stream::HookHostRequest,
    answer: &str,
) -> Result<(), HookError> {
    let Some(pipe) = stdin.as_mut() else {
        return Err(HookError::InputNotDelivered(format!(
            "the hook asked '{}' but did not declare `stream: true`, so its stdin is closed \
             and the answer cannot be delivered",
            request.method
        )));
    };

    let mut payload = answer.to_string();
    payload.push('\n');
    pipe.write_all(payload.as_bytes()).await.map_err(|error| {
        HookError::InputNotDelivered(format!(
            "the answer to '{}' could not be delivered: {error}",
            request.method
        ))
    })?;
    pipe.flush().await.map_err(|error| {
        HookError::InputNotDelivered(format!(
            "the answer to '{}' could not be flushed: {error}",
            request.method
        ))
    })
}

/// Ask a hook that has run past its deadline to stop, best effort.
pub(super) async fn cancel_hook(stdin: &mut Option<ChildStdin>) {
    if let Some(pipe) = stdin.as_mut() {
        let _ = pipe.write_all(stream::CANCEL_LINE.as_bytes()).await;
        let _ = pipe.write_all(b"\n").await;
        let _ = pipe.flush().await;
    }
}

/// Read stderr to the end, keeping at most [`MAX_HOOK_STDERR_BYTES`].
///
/// The rest is still drained: refusing to read would fill the pipe and block
/// the hook.
pub(super) async fn read_stderr(stderr: Option<ChildStderr>) -> String {
    let Some(stderr) = stderr else {
        return String::new();
    };

    let mut reader = BufReader::new(stderr);
    let mut kept = Vec::new();
    let mut chunk = [0_u8; 8192];

    loop {
        match reader.read(&mut chunk).await {
            Ok(0) | Err(_) => break,
            Ok(count) => {
                let room = MAX_HOOK_STDERR_BYTES.saturating_sub(kept.len());
                if room > 0 {
                    kept.extend_from_slice(&chunk[..count.min(room)]);
                }
            }
        }
    }

    String::from_utf8_lossy(&kept).into_owned()
}

/// Map a stdout read failure onto the hook's error type.
pub(super) fn map_line_error(error: &std::io::Error) -> HookError {
    if error.kind() == std::io::ErrorKind::InvalidData {
        HookError::OutputTooLarge(MAX_HOOK_LINE_BYTES)
    } else {
        HookError::SpawnFailed(format!("failed to read hook stdout: {error}"))
    }
}

/// POST a hook's input to its endpoint and read the answer from the body.
///
/// The failure rules are the command hook's rules, one for one: a request that
/// does not complete, a status that is not a success, an empty body, and a body
/// that is not a hook result are all failures, and a failure is what a gating
/// event denies on.
pub(super) async fn execute_http_hook(
    hook: &HookConfig,
    input: &HookInput,
) -> Result<HookExecutionResult, HookError> {
    let Some(http) = hook.http.as_ref() else {
        return Err(HookError::InvalidHttpHook(
            "no url configured for an http hook".to_string(),
        ));
    };

    if http.block_private_hosts {
        codape_core::hook_security::SsrfGuard::guard(&http.url)
            .map_err(|e| HookError::InvalidHttpHook(e.to_string()))?;
    }

    let client = reqwest::Client::builder()
        // The body is the conversation. A redirect would hand it to a
        // destination the configuration did not name, so a 3xx is a failure
        // rather than something to follow.
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|e| HookError::RequestFailed(e.to_string()))?;

    let mut request = client.post(&http.url).json(input);
    for (name, value) in &http.headers {
        let value = codape_core::hook_security::EnvInterpolator::interpolate(value)
            .map_err(|e| HookError::RequestFailed(format!("header '{name}': {e}")))?;
        request = request.header(name, value);
    }

    let response = request
        .send()
        .await
        .map_err(|e| HookError::RequestFailed(e.to_string()))?;

    let status = response.status();
    if !status.is_success() {
        return Err(HookError::HttpStatus(status.as_u16()));
    }

    let body = response
        .text()
        .await
        .map_err(|e| HookError::RequestFailed(e.to_string()))?;
    if body.trim().is_empty() {
        return Err(HookError::NoOutput);
    }
    let hook_result =
        parse_hook_output(&body).map_err(|e| HookError::UnparseableOutput(e.to_string()))?;

    Ok(HookExecutionResult {
        hook_result,
        stdout: body,
        stderr: String::new(),
        exit_code: 0,
        events: Vec::new(),
        status_message: None,
    })
}

/// Ask a model one question and read the hook's answer from its reply.
///
/// Both `prompt` and `agent` hooks go through here: the difference is the
/// framing ([`ActionPrompt::agent`]), the model the loader defaulted, and the
/// timeout it defaulted — not the protocol.
///
/// Without an installed runner this is a **failure**, not a skip: the gate
/// cannot be answered, and on a gating event that denies.
pub(super) async fn execute_prompt_hook(
    hook: &HookConfig,
    input: &HookInput,
    action_runner: Option<&dyn HookActionRunner>,
    agent: bool,
) -> Result<HookExecutionResult, HookError> {
    let kind = if agent { "agent" } else { "prompt" };
    let runner = action_runner.ok_or(HookError::MissingActionRunner { kind })?;
    let Some(prompt) = hook.prompt.as_deref() else {
        return Err(HookError::InvalidPromptHook(format!(
            "no 'prompt' configured for this {kind} hook"
        )));
    };

    // The prompt sees what it is gating: the same JSON a command hook gets on
    // stdin, substituted into `$ARGUMENTS`.
    let input_json = serde_json::to_string(input)?;
    let request = ActionPrompt {
        prompt: substitute_arguments(prompt, &input_json),
        model: hook.model.clone(),
        agent,
    };

    let answer = runner.answer(&request).await?;
    let hook_result = parse_answer(&answer)?;

    Ok(HookExecutionResult {
        hook_result,
        stdout: answer,
        stderr: String::new(),
        exit_code: 0,
        events: Vec::new(),
        status_message: None,
    })
}

/// Call an MCP tool and read the hook's answer from its result.
///
/// The tool input's `${tool_input.<path>}` references are resolved against the
/// hook input first; a reference that does not resolve fails the hook rather
/// than reaching the tool with an empty argument. Without an installed runner
/// this is a failure, exactly as for `prompt` and `agent`.
pub(super) async fn execute_mcp_tool_hook(
    hook: &HookConfig,
    input: &HookInput,
    action_runner: Option<&dyn HookActionRunner>,
) -> Result<HookExecutionResult, HookError> {
    let runner = action_runner.ok_or(HookError::MissingActionRunner { kind: "mcp_tool" })?;
    let Some(mcp) = hook.mcp.as_ref() else {
        return Err(HookError::InvalidMcpToolHook(
            "no 'server'/'tool' configured for this mcp_tool hook".to_string(),
        ));
    };

    let tool_input = interpolate_tool_input(&mcp.input, input)?;
    let answer = runner
        .call_mcp_tool(&mcp.server, &mcp.tool, &tool_input)
        .await?;
    let hook_result = parse_answer(&answer)?;

    Ok(HookExecutionResult {
        hook_result,
        stdout: answer,
        stderr: String::new(),
        exit_code: 0,
        events: Vec::new(),
        status_message: None,
    })
}

/// Classify the result of writing a hook's input to its stdin.
///
/// A **broken pipe** is not a delivery failure. It means the hook closed stdin
/// without reading it — the hook declined the input, which a hook that does not
/// look at stdin legitimately does. Treating it as failure would break every
/// such hook, and it is racy: whether the write lands before the hook exits
/// depends on scheduling, so the same hook would pass or fail run to run. A
/// hook that *needed* the input and died instead shows up as a non-zero exit or
/// no output, which fail on their own.
///
/// Any other write error means the input did not arrive, so the hook's answer
/// cannot be trusted: fail closed.
pub(super) fn classify_input_write(result: std::io::Result<()>) -> Result<(), HookError> {
    match result {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => Ok(()),
        Err(e) => Err(HookError::InputNotDelivered(e.to_string())),
    }
}

/// Parse a single JSON line into a HookResult.
pub fn parse_hook_output_line(line: &str) -> Result<HookResult, HookError> {
    let parsed: serde_json::Value = serde_json::from_str(line)?;

    let action = parsed
        .get("action")
        .and_then(|v| v.as_str())
        .map_or(HookAction::Continue, |s| match s {
            "stop" => HookAction::Stop,
            _ => HookAction::Continue,
        });

    let suppress_output = parsed
        .get("suppress_output")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);

    let updated_input = parsed
        .get("updated_input")
        .and_then(|v| v.as_str())
        .map(String::from);

    let additional_context = parsed
        .get("additional_context")
        .and_then(|v| v.as_str())
        .map(String::from);

    // `watchPaths` is the reference spelling; `watch_paths` is the historical
    // one this host emitted. A hook may deliberately return an empty array to
    // clear its watch list, so absence is distinct from emptiness.
    let watch_paths = parsed
        .get("watchPaths")
        .or_else(|| parsed.get("watch_paths"))
        .map(|value| parse_absolute_paths(value, "watchPaths"))
        .unwrap_or_default();

    let permission_decision = parsed.get("permission_decision").and_then(|v| {
        serde_json::from_value::<crate::events::HookPermissionDecision>(v.clone()).ok()
    });

    // `updatedToolOutput` is the reference spelling; the snake_case one is
    // accepted too, like `watchPaths`.
    let updated_tool_output = parsed
        .get("updatedToolOutput")
        .or_else(|| parsed.get("updated_tool_output"))
        .and_then(|v| v.as_str())
        .map(String::from);

    Ok(HookResult {
        action,
        suppress_output,
        updated_input,
        additional_context,
        watch_paths,
        updated_tool_output,
        permission_decision,
    })
}

/// Build the environment map for a hook subprocess.
pub(super) fn build_hook_env(hook: &HookConfig, input: &HookInput) -> HashMap<String, String> {
    // The hook names what it needs in its own `env` block; the parent's
    // credentials are not among them. The old full inheritance handed a
    // repository-controlled hook the session's provider keys — readable
    // with `env`, injectable into an HTTP hook's headers, exactly the
    // exfiltration shape the sandbox exists to prevent.
    let scrubbed: std::collections::HashSet<String> = codape_core::sandbox::credential_scrub_keys()
        .into_iter()
        .collect();
    let mut env: HashMap<String, String> = std::env::vars()
        .filter(|(key, _)| !scrubbed.contains(key))
        .collect();

    // Inject hook metadata
    env.insert("CODAPE_HOOK_EVENT".to_string(), input.event.clone());
    if let Some(ref session_id) = input.session_id {
        env.insert("CODAPE_SESSION_ID".to_string(), session_id.clone());
    }

    // Inject hook-specific env
    for (key, value) in &hook.env {
        env.insert(key.clone(), value.clone());
    }

    env
}

/// Helper to spawn a hook process (exposed for testing).
#[cfg(test)]
pub fn spawn_hook_process(command: &str, _input: &str) -> std::process::Child {
    use std::process::{Command as StdCommand, Stdio};
    StdCommand::new("sh")
        .arg("-c")
        .arg(command)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("failed to spawn test hook process")
}
