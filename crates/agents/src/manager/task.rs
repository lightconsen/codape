//! Running one agent's task: the engine, the submission, and the events
//! forwarded to the parent.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::mpsc;

use codape_core::api_client::ApiClient;
use codape_core::engine::{QueryEngine, SubmitOptions};
use codape_core::permissions::RuleCompileContext;
use codape_core::types::EngineEvent;
use codape_core::types::Message;

use super::{
    AgentError, AgentLifecycleEvent, AgentMessage, AgentObservableEvent, AgentResult, AgentRunSpec,
    AgentStatus, BackgroundAgentDenyHook, FailureAction, PermissionChecker, PermissionEngine,
    SdkElicitationHandler, SessionState, StructuredOutputValidator, TeammateEvent,
    ValidationResult, agent_log_dir, agent_log_path, effective_allowed_tools, emit_lifecycle,
    emit_teammate_event, engine_event_to_wire, final_failure_output, fire_agent_hook,
    seed_session_from_fork,
};

/// Run the actual agent task inside a spawned tokio task.
///
/// Creates a [`QueryEngine`], runs the submission, collects text output,
/// and forwards lifecycle events to the parent.
#[allow(clippy::too_many_lines)]
pub(super) async fn run_agent_task(
    api_client: Box<dyn ApiClient>,
    spec: AgentRunSpec,
    user_prompt: String,
    seed: Vec<Message>,
    transcript: Arc<std::sync::Mutex<Vec<Message>>>,
    msg_rx: &mut mpsc::UnboundedReceiver<AgentMessage>,
) -> Result<AgentResult, AgentError> {
    use std::fmt::Write as _;
    use tokio::io::AsyncWriteExt as _;

    let AgentRunSpec {
        model,
        system_prompt,
        working_directory,
        parent_working_directory,
        permission_mode,
        permission_rules,
        confirmation_bus,
        max_tokens,
        max_duration,
        max_turns,
        allowed_tools,
        writable,
        sandbox_config,
        output_file,
        agent_id,
        parent_event_tx,
        tool_factory,
        broadcast_tx,
        retry_policy,
        output_schema,
        run_in_background,
        forked_context,
        event_callback,
        hooks,
        agent_subject,
    } = spec;

    // Notify parent that the agent started
    emit_lifecycle(
        parent_event_tx.as_ref(),
        &agent_id,
        AgentLifecycleEvent::Started,
    );

    // `on_failure` decides whether a failed attempt is retried at all.
    // `retry` re-runs the attempt up to `max_retries`; `escalate_to_parent`
    // stops at the first failure and marks the result as escalated, even if
    // `max_retries` is non-zero.
    let on_failure = retry_policy
        .as_ref()
        .map_or(FailureAction::EscalateToParent, |r| r.on_failure);
    let max_retries = if matches!(on_failure, FailureAction::Retry) {
        retry_policy.as_ref().map_or(0, |r| r.max_retries)
    } else {
        0
    };
    let escalation_prompt = retry_policy
        .as_ref()
        .and_then(|r| r.escalation_prompt.clone());

    // Set up agent log file. The directory and path come from the same
    // helpers `read_agent_log` uses, so the writer and reader cannot drift.
    let log_dir = agent_log_dir();
    let log_path = agent_log_path(&agent_id);

    let fork_task = user_prompt.clone();
    let mut attempt_prompt = user_prompt;
    // A continuation starts from the conversation the child already built.
    // The fork never applies there: it would replace that conversation with
    // the parent's prefix.
    let base_seed = seed;
    let mut final_output = String::new();
    let mut final_status = AgentStatus::Completed;
    let mut final_error: Option<String> = None;
    let mut total_token_usage: Option<u64> = None;
    // Whether the child request's system prompt/model/tool set matches the
    // parent's, i.e. whether the reused prefix can actually hit the provider
    // cache. Recorded in the meta file so the decision is observable.
    let mut cache_safe: Option<bool> = None;

    for attempt in 0..=max_retries {
        // Drain any messages sent by the parent before this attempt
        while let Ok(msg) = msg_rx.try_recv() {
            let _ = write!(attempt_prompt, "\n\n[Message from parent]: {}", msg.content);
        }

        // Seed the child session. A continuation carries its own history; the
        // first turn carries the parent's prefix. The engine appends the task
        // itself in `submit`, so for a fork this is exactly
        // `ForkedContext::fork_messages(task)` at the provider layer.
        let mut session = SessionState::new(working_directory.clone());
        session.messages.clone_from(&base_seed);
        let mut seeded_prefix_messages = base_seed.len();
        if let Some(ref fork) = forked_context {
            match seed_session_from_fork(&mut session, fork, &fork_task) {
                Ok(seeded) => seeded_prefix_messages = seeded,
                Err(error) => tracing::warn!(
                    agent_id = %agent_id,
                    error = %error,
                    "could not reuse the parent prefix; starting the child from a fresh prefix"
                ),
            }
        }

        let mut checker = PermissionChecker::new(permission_mode);
        // The child's reads stay inside its own working directory (a
        // worktree's root, or the parent's) — the same scope the parent's
        // checker was seeded with for its own cwd.
        checker.set_read_roots(vec![working_directory.clone()]);
        // A child gets the parent's rules recompiled against its own working
        // directory, so relative patterns follow a worktree. A recompile that
        // fails is fail-closed: the rules are the parent's deny and ask
        // grant, and a child that starts without them runs *wider* than the
        // session the person configured. The old path logged the error and
        // continued with an empty rule set.
        if !permission_rules.is_empty() {
            let home = home::home_dir();
            let ctx = RuleCompileContext {
                cwd: &working_directory,
                home: home.as_deref(),
            };
            // Relative path patterns follow the child's cwd; the parent's
            // absolute spelling is kept beside it, so a rule the parent wrote
            // for its own tree still denies when the child names a path
            // there.
            let mut specs = permission_rules.clone();
            for spec in &mut specs {
                if let codape_core::permissions::RuleMatcher::Glob { patterns } = &mut spec.matcher
                {
                    let parent_relative: Vec<String> = patterns
                        .iter()
                        .filter(|p| p.starts_with("./") || p.starts_with("../"))
                        .map(|p| {
                            parent_working_directory
                                .join(p.trim_start_matches("./"))
                                .to_string_lossy()
                                .into_owned()
                        })
                        .collect();
                    patterns.extend(parent_relative);
                }
            }
            if let Err(error) = checker.add_specs(&specs, &ctx) {
                tracing::error!(
                    %error,
                    "sub-agent permission rules did not compile — refusing the spawn"
                );
                return Err(AgentError::SpawnFailed(format!(
                    "sub-agent permission rules did not compile ({error}); \
                     refusing to run a child without the parent's deny rules"
                )));
            }
        }
        let mut permission_engine = PermissionEngine::new(checker);
        // A background child runs with `agent_id = Some(..)`, which makes its
        // permission requests background-agent requests. The hook is installed
        // for every child because it is a no-op for an interactive run.
        permission_engine.add_hook(Arc::new(BackgroundAgentDenyHook));

        let (event_tx, mut event_rx) = mpsc::unbounded_channel::<EngineEvent>();

        let mut engine = QueryEngine::new(
            api_client.clone_box(),
            model.clone(),
            session,
            permission_engine,
            event_tx,
        );

        // A sub-agent must never read from the parent's terminal directly.
        // Interactive questions use the parent's structured channels instead.
        engine.set_elicitation_handler(Box::new(SdkElicitationHandler::default()));
        if let Some(bus) = confirmation_bus.clone() {
            engine.set_confirmation_bus(bus);
        }

        let mut advertised_tool_names = Vec::new();
        if let Some(ref factory) = tool_factory {
            let executor = factory(working_directory.clone(), sandbox_config.clone());
            advertised_tool_names = executor
                .list_tools()
                .into_iter()
                .map(|tool| tool.name)
                .collect();
            engine.set_tool_executor(executor);
        }

        if let Some(ref fork) = forked_context
            && fork.reuses_parent_prefix()
        {
            let safe = fork.is_cache_safe(&model.0, &system_prompt, &advertised_tool_names);
            cache_safe = Some(safe);
            tracing::debug!(
                agent_id = %agent_id,
                prefix_messages = seeded_prefix_messages,
                prefix_fingerprint = %fork.prefix_fingerprint(),
                cache_safe = safe,
                "seeded the child session from the parent prefix"
            );
        }

        // Only an agent the person is not watching is a background run. A
        // synchronous sub-agent waits on its parent's turn, so its permission
        // requests stay in the interactive path; tagging every child with an
        // id made `permission_context_for` call them all background and the
        // deny hook refused even read-only tools.
        let options = SubmitOptions {
            agent_id: run_in_background.then(|| agent_id.clone()),
            custom_system_prompt: Some(system_prompt.clone()),
            allowed_tools_override: effective_allowed_tools(allowed_tools.clone(), writable),
            max_turns,
            task_budget_tokens: u64::from(max_tokens),
            ..SubmitOptions::default()
        };

        let timeout = Duration::from_secs(max_duration);
        let engine_result =
            tokio::time::timeout(timeout, engine.submit(attempt_prompt.clone(), options)).await;

        // Capture total token usage before dropping the engine
        let usage = engine.total_usage();
        let attempt_tokens = usage.input_tokens + usage.output_tokens;
        total_token_usage = Some(total_token_usage.unwrap_or(0) + attempt_tokens as u64);

        // Keep the conversation the child just built. This is the only copy:
        // `drop(engine)` below takes the session with it, and the transcript
        // is what a later `SendMessage` continues from.
        if let Ok(mut messages) = transcript.lock() {
            messages.clone_from(&engine.session().messages);
        }

        // Drop engine to release event_tx so recv drains reliably
        drop(engine);

        // Collect text output from events and forward to observability channels
        let mut attempt_output = String::new();
        while let Ok(Some(event)) =
            tokio::time::timeout(Duration::from_secs(2), event_rx.recv()).await
        {
            // Also drain any messages from parent while collecting events
            while let Ok(msg) = msg_rx.try_recv() {
                let _ = write!(attempt_prompt, "\n\n[Message from parent]: {}", msg.content);
            }

            match &event {
                EngineEvent::TextDelta(text) => {
                    attempt_output.push_str(text);
                    // Let the parent observe the sub-agent's output as it is
                    // produced, rather than only in the final Completed
                    // summary.
                    emit_lifecycle(
                        parent_event_tx.as_ref(),
                        &agent_id,
                        AgentLifecycleEvent::TextDelta(text.clone()),
                    );
                }
                EngineEvent::ToolCallStart { name, summary, .. } => {
                    // The engine's start event carries the activity summary,
                    // not the parsed tool input (the input never leaves the
                    // engine as a standalone event). Surface the summary here
                    // so a subscriber still gets a usable payload.
                    emit_lifecycle(
                        parent_event_tx.as_ref(),
                        &agent_id,
                        AgentLifecycleEvent::ToolCall {
                            name: name.clone(),
                            args: serde_json::json!({ "summary": summary }),
                        },
                    );
                }
                _ => {}
            }

            // Forward to broadcast subscribers
            if let Some(ref tx) = broadcast_tx {
                let observable = AgentObservableEvent {
                    agent_id: agent_id.clone(),
                    event: event.clone(),
                };
                let _ = tx.send(observable);
            }

            // Append to NDJSON log file
            if let Some(wire_event) = engine_event_to_wire(&event)
                && let Ok(json) = serde_json::to_string(&wire_event)
            {
                let _ = async {
                    let _ = tokio::fs::create_dir_all(&log_dir).await;

                    let mut file = tokio::fs::OpenOptions::new()
                        .create(true)
                        .append(true)
                        .open(&log_path)
                        .await?;
                    file.write_all(json.as_bytes()).await?;
                    file.write_all(b"\n").await?;
                    Ok::<(), std::io::Error>(())
                }
                .await;
            }
        }

        // The turn's work is done: the engine returned and its event stream is
        // drained. Report idleness before the terminal Completed/Failed event
        // so observers can distinguish "waiting for more work" from "finished".
        emit_lifecycle(
            parent_event_tx.as_ref(),
            &agent_id,
            AgentLifecycleEvent::Idle {
                reason: "turn complete".to_string(),
            },
        );
        // The same real idle point feeds the manager-level teammate callback,
        // so observers registered through `set_event_callback` see it too.
        emit_teammate_event(
            event_callback.as_ref(),
            TeammateEvent::Idle {
                agent_id: agent_id.clone(),
                reason: "turn complete".to_string(),
            },
        );
        // And the `TeammateIdle` hook, fired where the teammate really goes
        // idle rather than only through the `mark_idle` API.
        let mut idle_ctx = HashMap::new();
        idle_ctx.insert("agent_id".to_string(), agent_id.clone());
        idle_ctx.insert("reason".to_string(), "turn complete".to_string());
        fire_agent_hook(hooks.as_ref(), "TeammateIdle", &agent_id, &idle_ctx).await;

        match engine_result {
            Ok(Ok(_)) => {
                // Validate output against schema if provided
                if let Some(ref schema) = output_schema {
                    let validator =
                        StructuredOutputValidator::new(schema.clone()).with_max_retries(2);
                    match validator.validate(&attempt_output, 0) {
                        ValidationResult::Valid(_) => {}
                        ValidationResult::Invalid { error, .. } => {
                            if attempt < max_retries {
                                let retry_note =
                                    format!("\n\n{}", validator.retry_instruction(&error));
                                attempt_prompt.push_str(&retry_note);
                                continue;
                            }
                            let err_msg = format!("validation failed: {error}");
                            let (output, error) = final_failure_output(
                                &attempt_output,
                                &err_msg,
                                on_failure,
                                max_retries,
                            );
                            final_output = output;
                            final_error = Some(error);
                            final_status = AgentStatus::Failed;
                            break;
                        }
                    }
                }
                final_output = attempt_output;
                final_status = AgentStatus::Completed;
                final_error = None;
                break;
            }
            Ok(Err(e)) => {
                let err_msg = format!("engine error: {e}");
                if attempt < max_retries {
                    // Build retry prompt with error context
                    let mut retry_note =
                        format!("\n\n[Previous attempt failed: {err_msg}. Retrying...]");
                    if let Some(ref ep) = escalation_prompt {
                        let _ = write!(retry_note, "\n{ep}");
                    }
                    attempt_prompt.push_str(&retry_note);
                    continue;
                }
                let (output, error) =
                    final_failure_output(&attempt_output, &err_msg, on_failure, max_retries);
                final_output = output;
                final_error = Some(error);
                final_status = AgentStatus::Failed;
            }
            Err(_) => {
                let err_msg = format!("agent timed out after {max_duration}s");
                if attempt < max_retries {
                    let mut retry_note = format!(
                        "\n\n[Previous attempt timed out after {max_duration}s. Retrying...]"
                    );
                    if let Some(ref ep) = escalation_prompt {
                        let _ = write!(retry_note, "\n{ep}");
                    }
                    attempt_prompt.push_str(&retry_note);
                    continue;
                }
                let (output, error) =
                    final_failure_output(&attempt_output, &err_msg, on_failure, max_retries);
                final_output = output;
                final_error = Some(error);
                final_status = AgentStatus::Failed;
            }
        }
    }

    let (status, error) = (final_status, final_error);

    // Notify parent of completion/failure
    let lifecycle = error.as_ref().map_or_else(
        || AgentLifecycleEvent::Completed {
            summary: final_output.clone(),
        },
        |err| AgentLifecycleEvent::Failed { error: err.clone() },
    );
    emit_lifecycle(parent_event_tx.as_ref(), &agent_id, lifecycle);

    // A normally completing agent is the production completion path: report
    // it through the manager's teammate callback in addition to the parent
    // engine event stream.
    if status == AgentStatus::Completed {
        emit_teammate_event(
            event_callback.as_ref(),
            TeammateEvent::TaskCompleted {
                agent_id: agent_id.clone(),
                subject: agent_subject,
                summary: final_output.clone(),
            },
        );
    }

    // The sub-agent has stopped: the engine returned and its event stream is
    // drained. This is the `SubagentStop` firing point for a normally
    // completing (or failing) agent. A cancelled agent is aborted before it
    // reaches here, so `AgentManager::stop_agent` fires the event instead.
    let mut stop_ctx = HashMap::new();
    stop_ctx.insert("agent_id".to_string(), agent_id.clone());
    stop_ctx.insert("status".to_string(), format!("{status:?}"));
    if let Some(err) = &error {
        stop_ctx.insert("error".to_string(), err.clone());
    }
    fire_agent_hook(hooks.as_ref(), "SubagentStop", &agent_id, &stop_ctx).await;

    // Write output to file
    let _ = tokio::fs::write(&output_file, &final_output).await;

    // Write companion meta file with token usage, final status and the
    // fork's cache decision. A reused prefix whose request parameters differ
    // is still a valid conversation fork, but it is not a cache hit — saying
    // so here keeps the distinction observable.
    let meta_path = output_file.with_extension("meta.json");
    let fork_meta = forked_context.as_ref().map(|fork| {
        serde_json::json!({
            "reused": fork.reuses_parent_prefix(),
            "prefix_messages": fork.fork_point,
            "prefix_fingerprint": fork.prefix_fingerprint(),
            "cache_safe": cache_safe.unwrap_or(false),
        })
    });
    let meta = serde_json::json!({
        "status": status,
        "token_usage": total_token_usage,
        "error": error,
        "escalated": matches!(on_failure, FailureAction::EscalateToParent)
            && status == AgentStatus::Failed,
        "fork": fork_meta,
    });
    let _ = tokio::fs::write(&meta_path, meta.to_string()).await;

    let messages = transcript
        .lock()
        .map(|messages| messages.clone())
        .unwrap_or_default();
    Ok(AgentResult {
        output: final_output,
        status,
        token_usage: total_token_usage,
        messages,
    })
}
