//! `impl AgentManager`: construction, wiring, spawning and lifecycle.
//!
//! One block, kept together because the methods share the manager's fields and
//! call each other; the types it operates on stay in `manager.rs`.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use codape_core::api_client::ApiClient;
use codape_core::confirmation_bus::ConfirmationBus;
use codape_core::hook_executor::HookExecutor;
use codape_core::job_record::{JobKind, JobRecord, JobState, JobStore};
use codape_core::orchestrator::{BackgroundFeatureRequest, QueryResult, run_background_feature};
use codape_core::permissions::{PermissionChecker, PermissionMode};
use codape_core::sandbox::SandboxConfig;
use codape_core::tool_executor::ToolExecutor;
use codape_core::types::{EngineEvent, Message, ModelId};
use tokio::sync::{Mutex, broadcast, mpsc, watch};

use super::{
    AgentError, AgentInstance, AgentManager, AgentMessage, AgentResult, AgentRunSpec, AgentStatus,
    AgentSubscription, AgentType, CustomAgentDef, ForkedContext, SpawnOptions, TaskKind,
    TaskManager, TeammateEvent, agent_type_name, available_agents_description,
    create_isolation_worktree, emit_teammate_event, job_description, job_record_id, now_ms,
    run_agent_task, system_prompt_for, validate_spawn_options,
};

impl AgentManager {
    /// Create a new AgentManager with the given task manager.
    #[must_use]
    pub fn new(task_manager: Arc<Mutex<TaskManager>>) -> Self {
        let (agent_event_broadcast, _) = broadcast::channel(256);
        Self {
            task_manager,
            agents: HashMap::new(),
            event_callback: None,
            api_client: None,
            model: ModelId::sonnet(),
            event_tx: None,
            permission_checker: None,
            confirmation_bus: None,
            tool_executor_factory: None,
            agent_event_broadcast: Some(agent_event_broadcast),
            custom_agents: crate::custom_agents::load_custom_agents(),
            hooks: None,
            test_mode: false,
            background_jobs: Vec::new(),
            artifact_namespace: Self::next_artifact_namespace(),
        }
    }

    /// Hand out a distinct namespace per manager. Combined with the pid at the
    /// call site, this makes the temp artifact directory unique to one manager
    /// in one process.
    fn next_artifact_namespace() -> u64 {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    }

    /// Create a new AgentManager with its own internal task manager.
    #[must_use]
    pub fn standalone() -> Self {
        Self::new(Arc::new(Mutex::new(TaskManager::new())))
    }

    /// Set the API client for forked/background AI execution.
    pub fn set_api_client(&mut self, client: Box<dyn ApiClient>) {
        self.api_client = Some(client);
    }

    /// Set the default model used when an agent has no explicit override.
    pub fn set_model(&mut self, model: ModelId) {
        self.model = model;
    }

    /// Set the callback for teammate events.
    pub fn set_event_callback<F>(&mut self, callback: F)
    where
        F: Fn(TeammateEvent) + Send + Sync + 'static,
    {
        self.event_callback = Some(Arc::new(callback));
    }

    /// Set the event sender for forwarding agent events to the parent engine.
    pub fn set_event_sender(&mut self, tx: mpsc::UnboundedSender<EngineEvent>) {
        self.event_tx = Some(tx);
    }

    /// Install the session's hook executor.
    ///
    /// The manager fires the sub-agent lifecycle hooks — `SubagentStart`,
    /// `SubagentStop` and `TeammateIdle` — through this executor. Without one
    /// those events never fire; the session that owns the hook registry (the
    /// CLI) shares it here so a hook configured on those events runs when a
    /// sub-agent is spawned, finishes, or goes idle.
    pub fn set_hooks(&mut self, hooks: Arc<dyn HookExecutor>) {
        self.hooks = Some(hooks);
    }

    /// Fire one hook event if an executor is installed.
    ///
    /// Non-gating: a failure is logged, never turned into a denial. The
    /// sub-agent has already started or stopped by the time the hook runs.
    async fn fire_hook(&self, event: &str, input: &str, context: &HashMap<String, String>) {
        let Some(hooks) = &self.hooks else {
            return;
        };
        let result = hooks.fire_hook(event, input, context).await;
        if !result.errors.is_empty() {
            tracing::warn!(event, errors = ?result.errors, "sub-agent hook errors");
        }
    }

    /// Inherit the parent's current permission mode for each new agent.
    pub fn set_permission_checker(&mut self, checker: Arc<std::sync::Mutex<PermissionChecker>>) {
        self.permission_checker = Some(checker);
    }

    /// Route sub-agent approval prompts through the parent's frontend.
    pub fn set_confirmation_bus(&mut self, bus: ConfirmationBus) {
        self.confirmation_bus = Some(bus);
    }

    /// Set the tool executor factory for spawned agents.
    ///
    /// Since `codape-agents` cannot depend on `codape-tools`, the caller
    /// (e.g. the CLI or REPL) must provide a factory that creates a concrete
    /// `ToolExecutor` implementation such as `RegistryToolDispatcher`.
    pub fn set_tool_executor_factory<F>(&mut self, factory: F)
    where
        F: Fn(PathBuf, Option<SandboxConfig>) -> Box<dyn ToolExecutor + Send + Sync>
            + Send
            + Sync
            + 'static,
    {
        self.tool_executor_factory = Some(Arc::new(factory));
    }

    /// Enable test mode — spawn_agent will write a placeholder instead of
    /// requiring a real API client. Used by integration tests.
    pub const fn enable_test_mode(&mut self) {
        self.test_mode = true;
    }

    /// Subscribe to one agent's observable events.
    ///
    /// The returned [`AgentSubscription`] filters the manager-wide broadcast
    /// down to `agent_id`, so a subscriber does not have to match on the id
    /// itself. The special id `"all"` keeps the manager-wide behaviour and is
    /// equivalent to [`Self::subscribe_all`].
    #[must_use]
    pub fn subscribe_to_agent(&self, agent_id: &str) -> Option<AgentSubscription> {
        let filter = (agent_id != "all").then(|| agent_id.to_string());
        self.agent_event_broadcast
            .as_ref()
            .map(|tx| AgentSubscription {
                agent_id: filter,
                rx: tx.subscribe(),
            })
    }

    /// Subscribe to observable events from every agent.
    ///
    /// This is the manager-wide arm of [`Self::subscribe_to_agent`]; the
    /// special id `"all"` is what turns the filter off, so both entry points
    /// share one implementation.
    #[must_use]
    pub fn subscribe_all(&self) -> Option<AgentSubscription> {
        self.subscribe_to_agent("all")
    }

    /// Wait for an agent to complete (synchronous execution).
    pub async fn wait_for_completion(&self, agent_id: &str) -> Result<AgentResult, AgentError> {
        let (status_rx, output_file, transcript) = self.completion_watch(agent_id)?;
        Self::await_completion(status_rx, output_file, transcript).await
    }

    /// The handles one needs to await an agent's completion *without* holding
    /// the manager's lock.
    ///
    /// Waiting under the lock serialized everything that shares the manager —
    /// another spawn, a stop, a SendMessage — for the whole life of the
    /// agent, which is minutes for a real task.
    ///
    /// # Errors
    /// [`AgentError::NotFound`] when no agent carries this id.
    pub fn completion_watch(
        &self,
        agent_id: &str,
    ) -> Result<
        (
            tokio::sync::watch::Receiver<AgentStatus>,
            Option<PathBuf>,
            Option<Arc<std::sync::Mutex<Vec<Message>>>>,
        ),
        AgentError,
    > {
        let agent = self
            .agents
            .get(agent_id)
            .ok_or_else(|| AgentError::NotFound(agent_id.to_string()))?;
        Ok((
            agent.status_rx.clone(),
            agent.output_file.clone(),
            agent.transcript.clone(),
        ))
    }

    /// Await an agent's completion from its status watch, without the
    /// manager. The counterpart of [`Self::completion_watch`].
    pub async fn await_completion(
        mut status_rx: tokio::sync::watch::Receiver<AgentStatus>,
        output_file: Option<PathBuf>,
        transcript: Option<Arc<std::sync::Mutex<Vec<Message>>>>,
    ) -> Result<AgentResult, AgentError> {
        loop {
            let status = *status_rx.borrow();
            if matches!(
                status,
                AgentStatus::Completed | AgentStatus::Failed | AgentStatus::Stopped
            ) {
                let output = if let Some(ref path) = output_file {
                    tokio::fs::read_to_string(path).await.unwrap_or_default()
                } else {
                    String::new()
                };
                let token_usage = Self::read_token_usage(output_file.as_ref()).await;
                let messages = transcript
                    .as_ref()
                    .map(|messages| messages.lock().unwrap().clone())
                    .unwrap_or_default();
                return Ok(AgentResult {
                    output,
                    status,
                    token_usage,
                    messages,
                });
            }

            // `watch` retains the terminal value. Even if the agent finished
            // between the status read and this await, `changed()` returns
            // immediately instead of losing the completion notification.
            status_rx.changed().await.map_err(|_| {
                AgentError::ChannelClosed("agent stopped without a status".to_string())
            })?;
        }
    }

    /// Read token usage from the companion `.meta.json` file for an agent.
    async fn read_token_usage(output_file: Option<&PathBuf>) -> Option<u64> {
        let meta_path = output_file?.with_extension("meta.json");
        let content = tokio::fs::read_to_string(&meta_path).await.ok()?;
        let meta: serde_json::Value = serde_json::from_str(&content).ok()?;
        meta.get("token_usage")?.as_u64()
    }

    /// Emit a teammate event (notifies callback if registered).
    fn emit_event(&self, event: TeammateEvent) {
        emit_teammate_event(self.event_callback.as_ref(), event);
    }

    /// Spawn a new agent.
    ///
    /// Creates a task handle, forks context from the parent session,
    /// applies tool whitelist, and starts the agent process.
    ///
    /// If an API client is configured, the agent runs in a background
    /// tokio task using a real [`QueryEngine`]. If no API client is
    /// available, returns [`AgentError::Configuration`] in production.
    /// In tests, a placeholder output is written for convenience.
    ///
    /// # Arguments
    /// * `agent_type` — Type of agent to spawn.
    /// * `prompt` — User prompt / task for the agent.
    /// * `options` — Spawn configuration.
    /// * `parent_session_id` — ID of the parent session for context fork.
    /// * `cwd` — Working directory.
    /// * `message_count` — Number of recent messages for context.
    pub async fn spawn_agent(
        &mut self,
        agent_type: AgentType,
        prompt: &str,
        options: SpawnOptions,
        parent_session_id: &str,
        cwd: &str,
        message_count: usize,
    ) -> Result<&AgentInstance, AgentError> {
        // Refuse spawn options this manager cannot honor before doing any
        // work. An accepted-but-ignored isolation request is the dangerous
        // case: the caller believes the agent is confined to its own worktree
        // when it is in fact free to edit the caller's checkout.
        validate_spawn_options(&options)?;

        // Build forked context. When the caller supplies the parent's
        // conversation prefix, the fork reuses it verbatim (cache-aware fork);
        // otherwise the fork starts a fresh prefix.
        let mut context = ForkedContext::new(
            parent_session_id.to_string(),
            cwd.to_string(),
            message_count,
        )
        .with_tools(options.allowed_tools.clone().unwrap_or_default())
        .with_env(options.extra_env.clone())
        .with_conversation_prefix(options.parent_prefix.clone());
        if let Some(params) = options.parent_cache_safe_params.clone() {
            context = context.with_cache_safe_params(params);
        }

        // Create task handle for tracking
        let kind = TaskKind::LocalAgent {
            agent_type: agent_type_name(&agent_type),
            pid: None,
        };

        let mut task_manager = self.task_manager.lock().await;
        let task = task_manager.create_task(kind);
        let task_id = task.id.clone();
        let _ = task_manager.mark_running(&task_id);
        let task_handle = task_manager.get_task(&task_id).unwrap().clone();
        drop(task_manager);

        // Set up message channel
        let (msg_tx, msg_rx) = mpsc::unbounded_channel::<AgentMessage>();

        // Resolve where the agent actually runs. A `worktree` isolation
        // request creates a real git worktree and runs the agent there; the
        // caller's checkout is never the agent's working directory in that
        // case. A failed worktree creation is a hard error, never a silent
        // fallback to the caller's checkout.
        let base_directory = options.cwd.clone().unwrap_or_else(|| PathBuf::from(cwd));
        let worktree_path = if options.isolation.is_some() {
            Some(create_isolation_worktree(&base_directory, &task_id)?)
        } else {
            None
        };
        let working_directory = worktree_path
            .clone()
            .unwrap_or_else(|| base_directory.clone());

        // A background agent gets a durable record before its task starts, so
        // a process that dies at any point after this leaves something for the
        // next session to find instead of an invisible job. Synchronous agents
        // are not recorded: their call is already blocking the caller, and
        // there is no background work to adopt.
        let started_at_ms = now_ms();
        let background_job = if options.run_in_background {
            // The record lives in the session's store (the `cwd` argument),
            // even when the agent itself runs in a worktree or an overridden
            // directory. Adoption starts from the session's cwd, so a record
            // written elsewhere would never be found.
            let store = JobStore::new(cwd);
            let id = job_record_id("agent", &task_id, started_at_ms);
            let description =
                job_description(&format!("{}: ", agent_type_name(&agent_type)), prompt);
            let mut record = JobRecord::new(
                id.clone(),
                JobKind::Agent,
                description,
                &working_directory,
                Some(parent_session_id),
                started_at_ms,
            );
            // In-process work: the owner process is the only pid there is.
            record.pid = Some(std::process::id());
            if let Err(error) = store.write(&record) {
                tracing::warn!(
                    job = %id,
                    path = %store.root().display(),
                    error = %error,
                    "could not write the background agent job record"
                );
            }
            self.background_jobs.push((store.clone(), id.clone()));
            Some((store, id))
        } else {
            None
        };

        // Create output file path. Keep agent artifacts out of the project
        // unless the caller explicitly chose a working directory override.
        // When isolation created a worktree (itself a checkout) the artifacts
        // go to the temp directory so they do not pollute that checkout.
        //
        // Task ids restart at `task_0` for every manager, and managers restart
        // at nothing in every process, so the temp directory carries both the
        // pid and this manager's own namespace: two sessions running at once
        // would otherwise both write `agent-task_0-output.txt` and one would
        // read the other's output and fork metadata — and in tests every
        // spawning test collided this way. A caller-supplied `cwd` already
        // isolates itself and is left alone, which keeps the artifact next to
        // the work.
        let output_file = match (&worktree_path, &options.cwd) {
            (None, Some(dir)) => dir.join(format!("agent-{task_id}-output.txt")),
            _ => std::env::temp_dir()
                .join("codape-agents")
                .join(std::process::id().to_string())
                .join(self.artifact_namespace.to_string())
                .join(format!("agent-{task_id}-output.txt")),
        };

        if let Some(parent) = output_file.parent() {
            tokio::fs::create_dir_all(parent).await.map_err(|error| {
                AgentError::SpawnFailed(format!(
                    "could not create agent output directory {}: {error}",
                    parent.display()
                ))
            })?;
        }

        let agent_type_name_str = agent_type_name(&agent_type);
        let system_prompt = system_prompt_for(&agent_type, prompt, &self.custom_agents);

        // Merge custom agent options if this is a named custom agent
        let mut options = options;
        if let AgentType::Custom {
            prompt: ref custom_name,
        } = agent_type
            && let Some(def) = self.custom_agents.get(custom_name)
        {
            if !def.allowed_tools.is_empty() && options.allowed_tools.is_none() {
                options.allowed_tools = Some(def.allowed_tools.clone());
            }
            if options.model_override.is_none() {
                options.model_override = def.model.clone();
            }
            if options.max_tokens.is_none() {
                options.max_tokens = def.max_tokens;
            }
            if options.output_schema.is_none() {
                options.output_schema = def.output_schema.clone();
            }
        }

        let mut instance = AgentInstance::new(agent_type, options.clone(), task_handle);
        instance.context = Some(context);
        instance.message_tx = Some(msg_tx);
        instance.output_file = Some(output_file.clone());
        instance.working_directory = working_directory.clone();
        instance.worktree_path = worktree_path.clone();
        instance.job_record = background_job.clone();
        instance.transcript = Some(Arc::new(std::sync::Mutex::new(Vec::new())));
        let _ = instance.status_tx.send(AgentStatus::Running);
        instance.prompt = system_prompt.clone();

        let agent_id = task_id.clone();
        let (permission_mode, permission_rules) = self.permission_checker.as_ref().map_or_else(
            || (PermissionMode::default(), Vec::new()),
            |checker| {
                let checker = checker.lock().unwrap();
                (checker.mode(), checker.rule_specs())
            },
        );

        if let Some(ref api_client) = self.api_client {
            // Everything a child turn needs, resolved once. Kept on the
            // instance so a `SendMessage` after completion can start another
            // turn with exactly these settings instead of guessing them.
            let spec = AgentRunSpec {
                model: options
                    .model_override
                    .as_ref()
                    .map_or_else(|| self.model.clone(), |m| ModelId(m.clone())),
                system_prompt,
                working_directory,
                parent_working_directory: base_directory.clone(),
                permission_mode,
                permission_rules,
                confirmation_bus: self.confirmation_bus.clone(),
                max_tokens: options.max_tokens.unwrap_or(4096),
                max_duration: options.max_duration_seconds.unwrap_or(600),
                max_turns: options.max_turns.unwrap_or(50),
                allowed_tools: options.allowed_tools.clone(),
                writable: options.writable,
                sandbox_config: options.sandbox.clone(),
                output_file,
                agent_id: agent_id.clone(),
                parent_event_tx: self.event_tx.clone(),
                tool_factory: self.tool_executor_factory.clone(),
                broadcast_tx: self.agent_event_broadcast.clone(),
                retry_policy: options.retry_policy.clone(),
                output_schema: options.output_schema.clone(),
                run_in_background: options.run_in_background,
                // The fork is the first turn's: it seeds the child with the
                // parent's prefix. A resumed turn starts from the child's own
                // transcript instead and must not re-fork the parent.
                forked_context: instance.context.clone(),
                event_callback: self.event_callback.clone(),
                hooks: self.hooks.clone(),
                agent_subject: job_description("", prompt),
            };
            instance.spec = Some(spec.clone());
            let transcript = instance
                .transcript
                .clone()
                .expect("the transcript slot is created with the instance");
            instance.task_join_handle = Some(self.spawn_run(
                api_client.clone_box(),
                spec,
                prompt.to_string(),
                Vec::new(),
                transcript,
                msg_rx,
                instance.status_tx.clone(),
                background_job.clone(),
            ));
        } else if cfg!(test) || self.test_mode {
            // Test convenience: write placeholder and complete immediately
            let placeholder = format!("agent completed (test mode)\n\nAgent task: {prompt}");
            let _ = tokio::fs::write(&output_file, &placeholder).await;
            let _ = instance.status_tx.send(AgentStatus::Completed);
            if let Some((store, id)) = &background_job {
                let _ = store.settle(id, JobState::Done, now_ms(), None, None);
            }
            // Test mode completes synchronously, but it must report through
            // the same teammate surface a real completion does.
            self.emit_event(TeammateEvent::Idle {
                agent_id: agent_id.clone(),
                reason: "turn complete".to_string(),
            });
            self.emit_event(TeammateEvent::TaskCompleted {
                agent_id: agent_id.clone(),
                subject: job_description("", prompt),
                summary: placeholder,
            });
        } else {
            let error = "AgentManager requires an API client to spawn agents. \
                 Configure one via set_api_client() before calling spawn_agent().";
            if let Some((store, id)) = &background_job {
                let _ = store.settle(
                    id,
                    JobState::Failed,
                    now_ms(),
                    None,
                    Some(error.to_string()),
                );
            }
            return Err(AgentError::Configuration(error.into()));
        }

        let start_cwd = instance.working_directory.to_string_lossy().to_string();
        self.agents.insert(agent_id.clone(), instance);

        // The sub-agent is created and running (or, in test mode, has already
        // completed). This is the `SubagentStart` firing point: a hook sees the
        // id, type and working directory of the agent that just started.
        let mut start_ctx = HashMap::new();
        start_ctx.insert("agent_id".to_string(), agent_id.clone());
        start_ctx.insert("agent_type".to_string(), agent_type_name_str.clone());
        start_ctx.insert("session_id".to_string(), parent_session_id.to_string());
        start_ctx.insert("cwd".to_string(), start_cwd);
        self.fire_hook("SubagentStart", &agent_id, &start_ctx).await;

        tracing::info!(
            "agent spawned: task_id={agent_id}, type={agent_type_name_str}, prompt_len={}",
            prompt.len()
        );

        self.agents
            .get(&agent_id)
            .ok_or_else(|| AgentError::SpawnFailed("agent not found after spawn".into()))
    }

    /// Get an agent by task ID.
    #[must_use]
    pub fn get_agent(&self, id: &str) -> Option<&AgentInstance> {
        self.agents.get(id)
    }

    /// Spawn one turn of an agent and wire its bookkeeping.
    ///
    /// Both the first turn (`spawn_agent`) and every continuation
    /// (`send_message`) go through here, so a resumed turn reports status,
    /// task state, the job record and the transcript exactly as the first one
    /// did. `seed` is the conversation the engine starts from: empty for the
    /// first turn (the fork seeds it instead), the child's transcript for a
    /// continuation.
    #[allow(clippy::too_many_arguments)]
    fn spawn_run(
        &self,
        api_client: Box<dyn ApiClient>,
        spec: AgentRunSpec,
        prompt: String,
        seed: Vec<Message>,
        transcript: Arc<std::sync::Mutex<Vec<Message>>>,
        mut msg_rx: mpsc::UnboundedReceiver<AgentMessage>,
        status_tx: watch::Sender<AgentStatus>,
        job_record: Option<(JobStore, String)>,
    ) -> tokio::task::JoinHandle<()> {
        let task_manager = Arc::clone(&self.task_manager);
        let task_id = spec.agent_id.clone();
        let transcript_for_task = Arc::clone(&transcript);

        tokio::spawn(async move {
            let result = run_agent_task(
                api_client,
                spec,
                prompt,
                seed,
                transcript_for_task,
                &mut msg_rx,
            )
            .await;

            match &result {
                Ok(agent_result) => {
                    let _ = status_tx.send(agent_result.status);
                    let mut task_manager = task_manager.lock().await;
                    if agent_result.status == AgentStatus::Completed {
                        let _ = task_manager.mark_completed(&task_id, Some(0));
                    } else {
                        let _ = task_manager.mark_failed(&task_id, "agent execution failed".into());
                    }
                }
                Err(error) => {
                    let _ = status_tx.send(AgentStatus::Failed);
                    let mut task_manager = task_manager.lock().await;
                    let _ = task_manager.mark_failed(&task_id, error.to_string());
                }
            }

            // The record must never be left claiming `Running` once the
            // task is over. `settle` refuses to overwrite an already
            // terminal record, so a cancellation that raced completion
            // keeps its `Interrupted` state.
            if let Some((store, id)) = &job_record {
                let (state, error) = match &result {
                    Ok(agent_result) if agent_result.status == AgentStatus::Completed => {
                        (JobState::Done, None)
                    }
                    Ok(_) => (JobState::Failed, Some("agent execution failed".to_string())),
                    Err(error) => (JobState::Failed, Some(error.to_string())),
                };
                if let Err(write_error) = store.settle(id, state, now_ms(), None, error) {
                    tracing::warn!(
                        job = %id,
                        path = %store.root().display(),
                        error = %write_error,
                        "could not settle the background agent job record"
                    );
                }
            }
        })
    }

    /// Send a message to an agent, continuing its conversation.
    ///
    /// A running agent receives the message on its channel, which appends it
    /// to the turn already underway. A finished agent is *resumed* instead:
    /// its task is reopened under the same id and another turn runs with the
    /// conversation it built as the seed. That is what makes a sub-agent
    /// followable-up, matching what `SendMessage` promises the model.
    ///
    /// # Errors
    /// [`AgentError::NotFound`] when the manager never spawned the id, and
    /// [`AgentError::NotRunning`] when the agent cannot be continued —
    /// test mode, or a spawn that never reached the engine.
    pub async fn send_message(&mut self, agent_id: &str, content: &str) -> Result<(), AgentError> {
        let agent = self
            .agents
            .get_mut(agent_id)
            .ok_or_else(|| AgentError::NotFound(agent_id.to_string()))?;

        let msg = AgentMessage {
            agent_id: agent_id.to_string(),
            content: content.to_string(),
            message_id: None,
        };

        if agent.status() == AgentStatus::Running {
            // A running agent owns a live receiver. The send can still fail
            // if the turn ended between the status read and this call, and
            // reporting success then would tell the model a message landed
            // that nobody read — so the error is propagated.
            let tx = agent
                .message_tx
                .as_ref()
                .ok_or_else(|| AgentError::NotRunning(agent_id.to_string()))?;
            return tx.send(msg).map_err(|error| {
                AgentError::ChannelClosed(format!("agent {agent_id} did not accept it: {error}"))
            });
        }

        // Finished. Continue it if there is anything to continue from.
        let (Some(spec), Some(transcript)) = (agent.spec.clone(), agent.transcript.clone()) else {
            return Err(AgentError::NotRunning(agent_id.to_string()));
        };
        let seed = transcript.lock().unwrap().clone();
        if seed.is_empty() {
            return Err(AgentError::NotRunning(agent_id.to_string()));
        }
        let Some(api_client) = self.api_client.as_ref() else {
            return Err(AgentError::Configuration(
                "AgentManager has no API client, so a finished agent cannot be resumed".into(),
            ));
        };
        let client = api_client.clone_box();

        // A resumed turn starts from the child's own history: re-seeding the
        // parent's fork would overwrite the conversation being continued.
        let mut spec = spec;
        spec.forked_context = None;
        // The resumed turn is unwatched in exactly the way a background turn
        // is — nobody is sitting in front of it — so its permission requests
        // take the background path the first turn already used.
        spec.run_in_background = true;
        let task_id = spec.agent_id.clone();

        // The turn gets a fresh pair of channels; the old ones died with
        // their task.
        let (msg_tx, msg_rx) = mpsc::unbounded_channel::<AgentMessage>();
        agent.message_tx = Some(msg_tx);
        agent.options.run_in_background = true;

        let mut task_manager = self.task_manager.lock().await;
        // Reopening keeps the id, so `TaskOutput` and any watcher still
        // address the agent they have been following.
        if let Err(error) = task_manager.reopen_task(&task_id) {
            return Err(AgentError::NotRunning(format!(
                "{agent_id}: the task could not be reopened ({error})"
            )));
        }
        drop(task_manager);
        let _ = agent.task_handle.reopen();
        let status_tx = agent.status_tx.clone();
        let _ = status_tx.send(AgentStatus::Running);

        // The previous run's durable record, if any, was settled when that run
        // ended and `settle` refuses to overwrite a terminal record, so the
        // resumed turn writes none. Its bookkeeping is the reopened task and
        // the status channel, which the same `spawn_run` updates.
        let handle = self.spawn_run(
            client,
            spec,
            content.to_string(),
            seed,
            transcript,
            msg_rx,
            status_tx,
            None,
        );
        if let Some(instance) = self.agents.get_mut(agent_id) {
            instance.task_join_handle = Some(handle);
        }

        tracing::info!("agent resumed: task_id={task_id}");
        Ok(())
    }

    /// Mark an agent as completed and emit a TaskCompleted event.
    pub async fn complete_agent(
        &mut self,
        agent_id: &str,
        subject: &str,
        summary: &str,
    ) -> Result<(), AgentError> {
        let instance = self
            .agents
            .get_mut(agent_id)
            .ok_or_else(|| AgentError::NotFound(agent_id.to_string()))?;

        let mut task_manager = self.task_manager.lock().await;
        let _ = task_manager.mark_completed(agent_id, Some(0));
        drop(task_manager);

        let _ = instance.status_tx.send(AgentStatus::Completed);
        if let Some((store, id)) = &instance.job_record {
            let _ = store.settle(id, JobState::Done, now_ms(), None, None);
        }

        // Emit teammate event
        self.emit_event(TeammateEvent::TaskCompleted {
            agent_id: agent_id.to_string(),
            subject: subject.to_string(),
            summary: summary.to_string(),
        });

        // This explicit completion is a lifecycle end, so the sub-agent's
        // `SubagentStop` hook fires here too. A normally-completing spawned
        // agent fires it from inside its task instead.
        let mut ctx = HashMap::new();
        ctx.insert("agent_id".to_string(), agent_id.to_string());
        ctx.insert("status".to_string(), "Completed".to_string());
        self.fire_hook("SubagentStop", agent_id, &ctx).await;

        Ok(())
    }

    /// Mark an agent as idle and emit an Idle event.
    //
    // Kept `async` for the same reason as `send_message`.
    #[allow(clippy::unused_async, clippy::unused_async_trait_impl)]
    pub async fn mark_idle(&self, agent_id: &str, reason: &str) -> Result<(), AgentError> {
        if !self.agents.contains_key(agent_id) {
            return Err(AgentError::NotFound(agent_id.to_string()));
        }

        self.emit_event(TeammateEvent::Idle {
            agent_id: agent_id.to_string(),
            reason: reason.to_string(),
        });

        // The `TeammateIdle` hook fires alongside the teammate idle event.
        let mut ctx = HashMap::new();
        ctx.insert("agent_id".to_string(), agent_id.to_string());
        ctx.insert("reason".to_string(), reason.to_string());
        self.fire_hook("TeammateIdle", agent_id, &ctx).await;

        Ok(())
    }

    /// Stop an agent.
    pub async fn stop_agent(&mut self, agent_id: &str) -> Result<(), AgentError> {
        let instance = self
            .agents
            .get_mut(agent_id)
            .ok_or_else(|| AgentError::NotFound(agent_id.to_string()))?;

        let mut task_manager = self.task_manager.lock().await;
        let _ = task_manager.stop_task(agent_id);
        drop(task_manager);

        let _ = instance.status_tx.send(AgentStatus::Stopped);
        // Cancellation is a lifecycle end: the record must not stay
        // `Running`, or a later session would report work nobody is doing.
        if let Some((store, id)) = &instance.job_record
            && let Err(error) = store.settle(
                id,
                JobState::Interrupted,
                now_ms(),
                None,
                Some("agent stopped before completion".to_string()),
            )
        {
            tracing::warn!(
                job = %id,
                path = %store.root().display(),
                error = %error,
                "could not settle the cancelled agent job record"
            );
        }
        // Drop the actual task as well as its status. A stopped background
        // agent must not keep running invisibly.
        if let Some(handle) = instance.task_join_handle.take() {
            handle.abort();
        }

        // Cancellation ends the sub-agent's lifecycle, so `SubagentStop`
        // fires here too. An agent that ran to completion fires it from
        // inside its own task instead.
        let mut ctx = HashMap::new();
        ctx.insert("agent_id".to_string(), agent_id.to_string());
        ctx.insert("status".to_string(), "Stopped".to_string());
        self.fire_hook("SubagentStop", agent_id, &ctx).await;

        Ok(())
    }

    /// List all agents.
    #[must_use]
    pub fn list_agents(&self) -> Vec<&AgentInstance> {
        self.agents.values().collect()
    }

    /// Count running agents.
    #[must_use]
    pub fn running_count(&self) -> usize {
        self.agents
            .values()
            .filter(|a| a.status() == AgentStatus::Running)
            .count()
    }

    // ─── Custom (named) agents ──────────────────────────────────────────

    /// Replace the loaded custom agent definitions.
    ///
    /// Production managers load `~/.codape/agents/` and `.codape/agents/` in
    /// [`AgentManager::new`]. Tests and embedders use this to install a
    /// known set without touching the user's home directory.
    pub fn set_custom_agents(&mut self, agents: HashMap<String, CustomAgentDef>) {
        self.custom_agents = agents;
    }

    /// Add or replace one custom agent definition.
    pub fn register_custom_agent(&mut self, def: CustomAgentDef) {
        self.custom_agents.insert(def.name.clone(), def);
    }

    /// Look up a custom agent definition by name.
    #[must_use]
    pub fn custom_agent(&self, name: &str) -> Option<&CustomAgentDef> {
        self.custom_agents.get(name)
    }

    /// Whether a custom agent with this name is configured.
    #[must_use]
    pub fn has_custom_agent(&self, name: &str) -> bool {
        self.custom_agents.contains_key(name)
    }

    /// Names of all configured custom agents, sorted for stable output.
    #[must_use]
    pub fn custom_agent_names(&self) -> Vec<String> {
        let mut names: Vec<String> = self.custom_agents.keys().cloned().collect();
        names.sort();
        names
    }

    /// Spawn a configured custom agent by name.
    ///
    /// This is the production entry point for named agents: it resolves the
    /// [`CustomAgentDef`], reports an error listing the available names when
    /// the lookup fails, and delegates to [`AgentManager::spawn_agent`] with
    /// [`AgentType::Custom`]. `spawn_agent` merges the definition's system
    /// prompt, tool whitelist, model, token limit and output schema into the
    /// spawn.
    ///
    /// # Errors
    /// Returns [`AgentError::UnknownCustomAgent`] when no definition matches.
    pub async fn spawn_named_agent(
        &mut self,
        name: &str,
        prompt: &str,
        options: SpawnOptions,
        parent_session_id: &str,
        cwd: &str,
        message_count: usize,
    ) -> Result<&AgentInstance, AgentError> {
        if !self.custom_agents.contains_key(name) {
            return Err(AgentError::UnknownCustomAgent {
                name: name.to_string(),
                available: available_agents_description(&self.custom_agent_names()),
            });
        }

        self.spawn_agent(
            AgentType::Custom {
                prompt: name.to_string(),
            },
            prompt,
            options,
            parent_session_id,
            cwd,
            message_count,
        )
        .await
    }

    // ─── Background Agent Execution ──────────────────────────────────────────

    /// Run a background feature via this manager's API client.
    ///
    /// Requires `set_api_client` to have been called first.
    pub async fn run_background_feature(
        &self,
        request: BackgroundFeatureRequest,
    ) -> Result<QueryResult, AgentError> {
        let client = self.api_client.as_ref().ok_or_else(|| {
            AgentError::SpawnFailed("API client not configured on AgentManager".into())
        })?;
        run_background_feature(client.as_ref(), request)
            .await
            .map_err(|e| AgentError::SpawnFailed(e.to_string()))
    }
}
