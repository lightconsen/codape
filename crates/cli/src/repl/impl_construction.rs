//! Building and wiring a session: the engine, the artifact server, MCP, plugins.
//!
//! First slice of the `impl ReplLoop` split — the methods that are only called
//! while a session is being assembled.

use super::SessionHost;
use super::*;

impl ReplLoop {
    /// Create a new REPL loop without a QueryEngine.
    /// Use `with_engine` to wire up the QueryEngine for full conversation support.
    #[must_use]
    pub fn new(cwd: String, model: ModelId) -> Self {
        let mut commands = CommandRegistry::new();
        codape_commands::registry::register_all_commands(&mut commands);
        Self {
            host: codape_session::host_structs::SessionHost {
                commands,
                model: ModelSettings {
                    current: model,
                    fallback_model: None,
                    max_tokens: QueryEngine::DEFAULT_MAX_TOKENS,
                    max_tokens_from_agent: false,
                    reasoning_effort: None,
                    explicit_model_override: false,
                },
                telemetry: None,
                skills: Vec::new(),
                extra_sandbox_roots: Arc::new(parking_lot::RwLock::new(Vec::new())),
                plugins: PluginState {
                    agents: Vec::new(),
                    workflows: None,
                    themes: Vec::new(),
                    output_styles: Vec::new(),
                    monitors: None,
                    supervisor: None,
                    lsp_servers: Vec::new(),
                    lsp_defaults: Arc::new(std::sync::RwLock::new(None)),
                    other_components: Vec::new(),
                    manager: None,
                },
                tools: ToolActivity {
                    starts: std::collections::HashMap::new(),
                    use_summaries: std::collections::HashMap::new(),
                    names: std::collections::HashMap::new(),
                    last_usage: codape_core::types::UsageSummary::default(),
                },
                cwd,
                running: true,
                setup_error: None,
                last_terminal: None,
                session: SessionHandles {
                    engine: None,
                    event_rx: None,
                    effects: SessionEffects::default(),
                    api_client: None,
                    orchestrator: None,
                },
                background: BackgroundWork {
                    tasks: Vec::new(),
                    results_tx: None,
                    results_rx: None,
                },
                memory: MemoryState {
                    session_store: None,
                    long_term: None,
                    session_id: None,
                    auto_dream: None,
                    dream_shutdown: None,
                    team_sync: None,
                    writable: Arc::new(std::sync::atomic::AtomicBool::new(true)),
                },
                workflow_enabled: Arc::new(std::sync::atomic::AtomicBool::new(
                    codape_config::flags::FeatureFlags::from_env().workflow_scripts,
                )),
                macro_registry: MacroRegistry::new(),
                hooks: HookState {
                    settings: None,
                    layers: None,
                    active: 0,
                },
                hook_details: Vec::new(),
                mods: ModState {
                    submit_queue: codape_mods::ModSubmitQueue::default(),
                    auto_turns: 0,
                    prompts_this_turn: 0,
                },
                checkpoint_store: None,
                protocol_sink: None,
                permissions: SessionPermissions {
                    headless_control: false,
                    pending_destructive_cmd: None,
                    pending_shell_command: None,
                    confirmation_bus: None,
                    skip: false,
                    mode: None,
                    rules: None,
                    rules_installed: false,
                },
                agents: AgentRuntime {
                    _primary_executor: None,
                    dispatcher: None,
                    manager: None,
                    parent_snapshot: Arc::new(std::sync::Mutex::new(None)),
                    observable_rx: None,
                    pinned_agents: Vec::new(),
                    agent_names: std::collections::HashMap::new(),
                    agent_groups: std::collections::HashMap::new(),
                },
                mcp: McpState {
                    manager: Arc::new(std::sync::RwLock::new(None)),
                    prompt_commands: std::collections::HashSet::new(),
                    elicitation: None,
                    pending_elicitation: None,
                    pending_form: None,
                },
                artifacts: ArtifactPublishing {
                    server: None,
                    store_root: None,
                },
                running_query: None,
                teleport_manager: Some(codape_bridge::teleport::TeleportManager::from_env()),
                #[cfg(feature = "hot-reload")]
                #[cfg(feature = "hot-reload")]
                pending_setup: None,
                pending_deferred: None,
                last_backfill: None,
                options: SessionOptions {
                    no_persistence: false,
                    no_slash_commands: false,
                    json_schema: None,
                    max_budget_usd: None,
                    max_turns: None,
                    time_budget: None,
                    require_artifacts: Vec::new(),
                    require_values: false,
                    verify_on_finish: false,
                    verbose_tool_input: false,
                    replay_user_messages: false,
                    include_partial_messages: false,
                    betas: Vec::new(),
                    feature_flags: codape_config::flags::FeatureFlags::from_env(),
                    capabilities: codape_config::flags::FeatureFlags::from_env().capabilities(),
                    context_window_settings: codape_core::types::ContextWindowOverrides::default(),
                    pr_context: None,
                    chrome_enabled: true,
                    agent: None,
                    worktree: false,
                    fork_session: None,
                    from_pr: None,
                    session_name: None,
                    add_dir: Vec::new(),
                    input_format: "text".into(),
                    tmux_enabled: false,
                    debug_file: None,
                    resume_session: None,
                },
                transcript: std::sync::Mutex::new(None),
            },
            history: Vec::new(),
            command_history: CommandHistory::new(1000),
            mod_ui: ModUiState::default(),
            surface_claim: None,
            press_channel: false,
            // A loop built without the orchestrator is the terminal; the
            // orchestrator overrides these via `with_surface`.
            interactive: true,
            cron_rx: None,
            config_watcher: None,
            config_changed_rx: None,
            ui: UiPreferences {
                query_start_time: None,
                vim_mode_enabled: false,
                current_theme: "dark".into(),
                settings_vim_mode: None,
                settings_statusline_theme: None,
                settings_statusline_format: None,
                provider_label: String::new(),
                worktree_previous_cwd: None,
                keybindings: codape_ui::keybindings::KeyBindings::default(),
                keybinding_notes: Vec::new(),
                keybinding_sources: Vec::new(),
            },
            shell_results: ShellResults::new(),
            voice_runs: VoiceRuns::new(),
        }
    }

    /// Supply settings-file context-window overrides for this session.
    pub fn with_context_window_settings(
        &mut self,
        overrides: codape_core::types::ContextWindowOverrides,
    ) {
        self.host.options.context_window_settings = overrides;
    }

    /// Create a new REPL loop wired to a QueryEngine (14.1).
    ///
    /// # Arguments
    /// * `api_client` — API client implementation for LLM requests.
    /// * `cwd` — Current working directory.
    /// * `model` — Model to use.
    #[must_use]
    pub fn with_engine(api_client: Box<dyn ApiClient>, cwd: String, model: ModelId) -> Self {
        let mut commands = CommandRegistry::new();
        codape_commands::registry::register_all_commands(&mut commands);

        // Shared from here on by the session's dispatcher and every
        // sub-agent's. `--add-dir` is resolved later, so both have to see the
        // same list rather than a snapshot of it.
        let extra_sandbox_roots: codape_tools::SharedSandboxRoots =
            Arc::new(parking_lot::RwLock::new(Vec::new()));

        let session = SessionState::new(std::path::PathBuf::from(&cwd));
        let session_id = session.session_id;
        let checker = PermissionChecker::new(PermissionMode::default());
        let mut permission_engine = PermissionEngine::new(checker);
        let confirmation_bus = ConfirmationBus::new(10);
        let perm_path = std::path::PathBuf::from(&cwd)
            .join(".codape")
            .join("permissions.json");
        permission_engine.set_persist_path(perm_path);
        let (event_tx, event_rx) = mpsc::unbounded_channel::<EngineEvent>();
        permission_engine.add_hook(Arc::new(ExplainPermissionHook::new_with_event_tx(
            api_client.clone_box(),
            event_tx.clone(),
        )));
        permission_engine.add_hook(Arc::new(AutoClassifierHook::new(api_client.clone_box())));
        // A background run is one nobody is watching, so the tools that would
        // need watching are refused there. The hook existed and was tested;
        // nothing registered it, so it never ran.
        permission_engine.add_hook(Arc::new(BackgroundAgentDenyHook));

        let memory_base = std::path::PathBuf::from(&cwd)
            .join(".codape")
            .join("memory");
        let session_memory_store = Arc::new(SessionMemoryStore::new(memory_base.join("session")));
        let long_term_store = Arc::new(LongTermStore::new(memory_base.join("long_term")));

        let auto_dream = Arc::new(AutoDream::new(memory_base.clone(), DreamConfig::default()));
        let team_memory_service = Arc::new(TeamMemorySyncService::new(
            "default".to_string(),
            memory_base.join("team"),
        ));
        // The model-facing memory family. A write to a shared store is decided
        // by the model rather than assumed safe, and the service refuses such a
        // write outright when no classifier is installed.
        //
        // `org` is part of the advertised store set, so it has to be wired, not
        // merely named. The explicit environment override wins; otherwise the
        // org id from the orchestrator's remote-settings cache is used. When
        // neither exists the org store stays unconfigured and the tools report
        // that honestly.
        let org_id = configured_org_id(std::env::var("CODAPE_ORG_ID").ok()).or_else(cached_org_id);
        if org_id.is_none() {
            tracing::debug!("no organization id configured; org memory is not configured");
        }
        let org_memory_service = org_memory_service(&memory_base, org_id);
        let mut memory_service = codape_memory::service::MemoryService::new(
            Arc::clone(&long_term_store),
            Arc::clone(&team_memory_service),
        )
        .with_classifier(Arc::new(memory_tools::ModelMemoryClassifier::new(
            api_client.clone_box(),
        )));
        if let Some(org) = org_memory_service {
            memory_service = memory_service.with_org(org);
        }
        let memory_service = Arc::new(memory_service);
        let memory_writable = Arc::new(std::sync::atomic::AtomicBool::new(true));

        let engine = QueryEngine::new(
            api_client.clone_box(),
            model.clone(),
            session,
            permission_engine,
            event_tx.clone(),
        );

        let mut engine = engine;
        // Persistent session memory that survives compaction.
        engine.set_session_memory(Arc::new(
            codape_memory::session_memory_backend::StoreSessionMemoryBackend::new(Arc::clone(
                &session_memory_store,
            )),
        ));

        let mut agent_manager = AgentManager::standalone();
        // The manager's own constructor reads `.codape/agents` relative to the
        // process, which is wrong for a worktree session: refresh from the
        // session's cwd so a project definition applies to the checkout the
        // session actually runs in.
        agent_manager.set_custom_agents(codape_agents::load_custom_agents_for_project(
            std::path::Path::new(&cwd),
        ));
        agent_manager.set_api_client(api_client.clone_box());
        agent_manager.set_model(model.clone());
        // Teammate events are a callback surface on the manager; forward them
        // into the session's existing engine event channel so the UI renders
        // them and headless mode logs them, rather than leaving the callback
        // without a production subscriber.
        let teammate_event_tx = event_tx.clone();
        agent_manager.set_event_callback(move |event| {
            let (agent_id, lifecycle) = teammate_event_to_lifecycle(&event);
            tracing::info!(agent_id = %agent_id, event = ?event, "teammate event");
            let _ = teammate_event_tx.send(EngineEvent::AgentEvent {
                agent_id,
                event: lifecycle,
            });
        });
        agent_manager.set_event_sender(event_tx);
        agent_manager.set_permission_checker(engine.permission_checker());
        let mcp_slot: Arc<std::sync::RwLock<Option<Arc<codape_mcp::manager::McpManager>>>> =
            Arc::new(std::sync::RwLock::new(None));
        let mcp_for_subagents = Arc::clone(&mcp_slot);
        // Team and MCP-resource state is session-wide; the worktree state is
        // per checkout, so the sub-agent factory builds its own from the
        // child's cwd.
        let runtime_handles = RuntimeToolHandles::new(&cwd, &mcp_slot);
        let subagent_team = Arc::clone(&runtime_handles.team);
        let subagent_mcp = Arc::clone(&runtime_handles.mcp);
        let subagent_mcp_prompts = Arc::clone(&runtime_handles.mcp_prompts);
        // Background tools run inside a sub-agent's turn too, and a job record
        // written there must still name the session that owns it.
        let subagent_session_id = session_id.to_string();
        // A sub-agent's background job ends just as far from its own turn as a
        // session's does, so it announces through the same inbox.
        let subagent_settled = engine.settled_jobs();
        // `--add-dir` grants are session-wide, so a sub-agent gets the same
        // roots. Shared rather than copied: the roots are resolved after this
        // factory is built.
        let subagent_roots = Arc::clone(&extra_sandbox_roots);
        agent_manager.set_tool_executor_factory(move |cwd, sandbox| {
            let mut registry = codape_session::runtime_tools::baseline_registry();
            if let Some(mcp) = mcp_for_subagents.read().unwrap().as_ref() {
                mcp.register_tools_into(&registry);
            }
            RuntimeToolHandles {
                team: Arc::clone(&subagent_team),
                worktree: Arc::new(WorktreeToolState::new(&cwd)),
                mcp: Arc::clone(&subagent_mcp),
                mcp_prompts: Arc::clone(&subagent_mcp_prompts),
            }
            .install(&mut registry);
            let executor = Arc::new(ToolsExecutor::new(tool_sandbox::execution_config()));
            let mut dispatcher = RegistryToolDispatcher::new(
                Arc::new(registry),
                executor,
                ExecutionContext::Normal,
                cwd,
            );
            dispatcher.set_sandbox_override(sandbox);
            dispatcher.attach_extra_sandbox_roots(Arc::clone(&subagent_roots));
            dispatcher.set_rate_limiter(Arc::new(RateLimiter::new()));
            dispatcher.set_chrome_client(ChromeClient::new());
            dispatcher.set_session_id(subagent_session_id.clone());
            dispatcher.set_settled_jobs(Some(subagent_settled.clone()));
            // The child registry intentionally has no nested AgentManager. A
            // synchronous parent holds its manager while waiting, so nesting
            // through that same manager could deadlock; the built-in Agent
            // tool instead reports that nested delegation is unavailable.
            Box::new(dispatcher)
        });
        // The agent tool cannot reach the engine's live session, so it reads
        // a snapshot the REPL refreshes before each turn.
        let parent_context_snapshot =
            Arc::new(std::sync::Mutex::new(None::<ParentContextSnapshot>));
        let snapshot_for_agent_tool = Arc::clone(&parent_context_snapshot);
        // Production subscriber for the manager's streaming broadcast. The
        // parent engine bus carries lifecycle transitions; this receiver
        // carries the child's raw events for headless logging and future
        // frontends.
        let agent_observable_rx = agent_manager.subscribe_all();
        let agent_manager = Arc::new(tokio::sync::Mutex::new(agent_manager));

        let mut registry = registry_with(&runtime_handles);
        registry.register(Arc::new(
            AgentTool::new()
                .with_manager(Arc::clone(&agent_manager))
                .with_session_id(session_id.to_string())
                .with_cwd(cwd.clone())
                .with_parent_context_provider(move || {
                    snapshot_for_agent_tool.lock().unwrap().clone()
                }),
        ));
        // SendMessage is the other half of spawning an agent: it continues the
        // conversation an agent built instead of paying for a fresh one. It
        // needs the same manager, which is why the registered default (no
        // manager) is replaced here rather than used as-is.
        registry.register(Arc::new(
            SendMessageTool::new().with_manager(Arc::clone(&agent_manager)),
        ));
        // Workflow scripts spawn agents, so they are opt-in: the flag is what
        // turns the tool from "not enabled" into callable. `--betas` is
        // applied after this registry exists, so the wrapper shares the bit
        // with `apply_cli_config` rather than freezing it here.
        let lsp_defaults: Arc<std::sync::RwLock<Option<PluginLspDefaults>>> =
            Arc::new(std::sync::RwLock::new(None));
        let workflows_enabled = codape_config::flags::FeatureFlags::from_env().workflow_scripts;
        let workflow_tool = BetaGatedWorkflowTool::new(
            codape_workflow::WorkflowTool::new(Arc::new(WorkflowAgentRunner {
                manager: Arc::clone(&agent_manager),
                session_id: session_id.to_string(),
                cwd: cwd.clone(),
            }))
            .with_root(codape_workflow::default_root())
            .with_project_dir(std::path::Path::new(&cwd).join(".codape/workflows")),
        );
        workflow_tool.set_enabled(workflows_enabled);
        let workflow_enabled = workflow_tool.enabled_flag();
        // Plugin workflows are registered after this point (plugins load in a
        // later startup phase), so the session keeps the shared map.
        let workflow_scripts = workflow_tool.named_script_map();
        registry.register(Arc::new(workflow_tool));
        // The LSP default comes from plugin `lspServers`, which load later, so
        // the wrapper reads a shared handle per call.
        if let Some(original) = registry.get_tool_arc("LSP") {
            registry.register(Arc::new(LspWithPluginDefaults {
                original,
                defaults: Arc::clone(&lsp_defaults),
            }));
        }
        for tool in memory_tools::memory_tools(Arc::clone(&memory_service), &memory_writable) {
            registry.register(tool);
        }
        // A tool's declared exemptions are a property of the *call*, not the
        // tool — the Artifact family refuses a whole-tool allow rule for a
        // publish and honours it for a read — so the engine asks the registry
        // per call rather than being handed a table up front.
        let registry = Arc::new(registry);
        codape_tools::install_rule_exemptions(engine.permission_engine_mut(), &registry);
        SessionHost::install_permission_classes(engine.permission_checker(), &registry);
        let inner_executor = Arc::new(ToolsExecutor::new(tool_sandbox::execution_config()));
        let mut dispatcher = RegistryToolDispatcher::new(
            registry,
            inner_executor,
            ExecutionContext::Normal,
            std::path::PathBuf::from(&cwd),
        );
        // The same shared list the sub-agent factory holds, so a grant made
        // later reaches both.
        dispatcher.attach_extra_sandbox_roots(Arc::clone(&extra_sandbox_roots));
        // Whether this session turned feature flags on decides whether a
        // gated tool is offered at all — the tool listing the model sees is
        // filtered by it.
        dispatcher.set_feature_flags(codape_config::flags::FeatureFlags::from_env());

        // Shared task store with persistence
        let config_home = codape_config::config_home();
        let task_store = Arc::new(TaskStore::new().with_storage(config_home.join("tasks.jsonl")));
        let _ = task_store.load();
        dispatcher.set_task_store(Arc::clone(&task_store));

        // Shared cron scheduler with persistence. Durable definitions are
        // mirrored into this session's job records, so the next session can
        // adopt the ones that are genuinely resumable.
        let cron_scheduler = Arc::new(
            CronScheduler::new()
                .with_storage(config_home.join("scheduled_tasks.json"))
                .with_job_records(std::path::PathBuf::from(&cwd), session_id.to_string()),
        );
        let _ = cron_scheduler.load();
        dispatcher.set_cron_scheduler(Arc::clone(&cron_scheduler));

        // Shared rate limiter for web tools
        let rate_limiter = Arc::new(RateLimiter::new());
        dispatcher.set_rate_limiter(Arc::clone(&rate_limiter));

        // Chrome DevTools client for browser automation tools
        dispatcher.set_chrome_client(ChromeClient::new());

        // Tools that start durable background work attribute its record to
        // this session, so a later session can tell it apart from its own.
        dispatcher.set_session_id(session_id.to_string());

        // Background jobs announce themselves through the engine's own inbox:
        // the same queue `build_context` drains, so a job that ends between
        // two tool calls is a message on the next request rather than a poll.
        dispatcher.set_settled_jobs(Some(engine.settled_jobs()));

        // The file checkpoint store lets `/rewind` undo the files a turn
        // edited, not only the conversation history.
        let checkpoint_store: Option<Arc<codape_core::checkpoints::CheckpointStore>> =
            codape_core::checkpoints::CheckpointStore::new(&config_home.join("file-history"))
                .ok()
                .map(Arc::new);
        if let Some(store) = &checkpoint_store {
            dispatcher.set_checkpoint_store(Arc::clone(store));
        }

        let dispatcher = Arc::new(dispatcher);
        // The plan-mode tools have to move the engine's checker, and the
        // checker is reachable only through the engine. The closure holds the
        // `Arc<Mutex<..>>` rather than a reference, so it keeps working after
        // the engine is moved into the turn's task.
        {
            let checker = engine.permission_checker();
            let switch: codape_core::permissions::PlanModeSwitch = Arc::new(move |request| {
                use codape_core::permissions::{PermissionMode, PlanModeChange, PlanModeRequest};
                // A poisoned lock means some other thread panicked while
                // holding it. Report no change rather than a mode that is not
                // the one in force.
                let Ok(mut checker) = checker.lock() else {
                    return PlanModeChange {
                        changed: false,
                        mode: PermissionMode::Plan,
                    };
                };
                match request {
                    PlanModeRequest::Enter => {
                        let was_plan = checker.mode() == PermissionMode::Plan;
                        checker.enter_plan_mode();
                        PlanModeChange {
                            changed: !was_plan,
                            mode: checker.mode(),
                        }
                    }
                    PlanModeRequest::Exit => {
                        let restored = checker.exit_plan_mode();
                        PlanModeChange {
                            changed: restored.is_some(),
                            mode: checker.mode(),
                        }
                    }
                }
            });
            dispatcher.set_plan_mode_switch(Some(switch));
        }
        let primary_executor: Arc<dyn codape_core::tool_executor::ToolExecutor + Send + Sync> =
            dispatcher.clone();
        let arc_exec = ArcToolExecutor(Arc::clone(&primary_executor));
        engine.set_tool_executor(Box::new(arc_exec));
        engine.recover_orphaned_permissions();

        // Start cron background runner
        let cron_rx = cron_scheduler.spawn_runner();

        // Create event session and start its timeout checker

        let orchestrator = codape_core::orchestrator::Orchestrator::new(api_client.clone_box());
        let (bg_tx, bg_rx) = mpsc::unbounded_channel::<BackgroundTaskResult>();

        #[cfg(feature = "hot-reload")]
        let (config_watcher, config_changed_rx) = SessionHost::init_config_watcher(&cwd);

        Self {
            host: codape_session::host_structs::SessionHost {
                commands,
                model: ModelSettings {
                    current: model,
                    fallback_model: None,
                    max_tokens: QueryEngine::DEFAULT_MAX_TOKENS,
                    max_tokens_from_agent: false,
                    reasoning_effort: None,
                    explicit_model_override: false,
                },
                telemetry: None,
                skills: Vec::new(),
                extra_sandbox_roots,
                plugins: PluginState {
                    agents: Vec::new(),
                    workflows: Some(workflow_scripts),
                    themes: Vec::new(),
                    output_styles: Vec::new(),
                    monitors: None,
                    supervisor: None,
                    lsp_servers: Vec::new(),
                    lsp_defaults,
                    other_components: Vec::new(),
                    manager: None,
                },
                tools: ToolActivity {
                    starts: std::collections::HashMap::new(),
                    use_summaries: std::collections::HashMap::new(),
                    names: std::collections::HashMap::new(),
                    last_usage: codape_core::types::UsageSummary::default(),
                },
                cwd,
                running: true,
                setup_error: None,
                last_terminal: None,
                session: SessionHandles {
                    engine: Some(engine),
                    event_rx: Some(event_rx),
                    effects: SessionEffects::default(),
                    api_client: Some(api_client),
                    orchestrator: Some(orchestrator),
                },
                background: BackgroundWork {
                    tasks: Vec::new(),
                    results_tx: Some(bg_tx),
                    results_rx: Some(bg_rx),
                },
                memory: MemoryState {
                    session_store: Some(session_memory_store),
                    long_term: Some(long_term_store),
                    session_id: Some(session_id),
                    auto_dream: Some(auto_dream),
                    dream_shutdown: None,
                    team_sync: Some(team_memory_service),
                    writable: memory_writable,
                },
                workflow_enabled,
                macro_registry: MacroRegistry::new(),
                hooks: HookState {
                    settings: None,
                    layers: None,
                    active: 0,
                },
                hook_details: Vec::new(),
                mods: ModState {
                    submit_queue: codape_mods::ModSubmitQueue::default(),
                    auto_turns: 0,
                    prompts_this_turn: 0,
                },
                checkpoint_store,
                protocol_sink: None,
                permissions: SessionPermissions {
                    headless_control: false,
                    pending_destructive_cmd: None,
                    pending_shell_command: None,
                    confirmation_bus: Some(confirmation_bus),
                    skip: false,
                    mode: None,
                    rules: None,
                    rules_installed: false,
                },
                agents: AgentRuntime {
                    _primary_executor: Some(primary_executor),
                    dispatcher: Some(dispatcher),
                    manager: Some(agent_manager),
                    parent_snapshot: Arc::clone(&parent_context_snapshot),
                    observable_rx: agent_observable_rx,
                    pinned_agents: Vec::new(),
                    agent_names: std::collections::HashMap::new(),
                    agent_groups: std::collections::HashMap::new(),
                },
                mcp: McpState {
                    manager: mcp_slot,
                    prompt_commands: std::collections::HashSet::new(),
                    elicitation: None,
                    pending_elicitation: None,
                    pending_form: None,
                },
                artifacts: ArtifactPublishing {
                    server: None,
                    store_root: None,
                },
                running_query: None,
                teleport_manager: Some(codape_bridge::teleport::TeleportManager::from_env()),
                #[cfg(feature = "hot-reload")]
                #[cfg(feature = "hot-reload")]
                pending_setup: None,
                pending_deferred: None,
                last_backfill: None,
                options: SessionOptions {
                    no_persistence: false,
                    no_slash_commands: false,
                    json_schema: None,
                    max_budget_usd: None,
                    max_turns: None,
                    time_budget: None,
                    require_artifacts: Vec::new(),
                    require_values: false,
                    verify_on_finish: false,
                    verbose_tool_input: false,
                    replay_user_messages: false,
                    include_partial_messages: false,
                    betas: Vec::new(),
                    feature_flags: codape_config::flags::FeatureFlags::from_env(),
                    capabilities: codape_config::flags::FeatureFlags::from_env().capabilities(),
                    context_window_settings: codape_core::types::ContextWindowOverrides::default(),
                    pr_context: None,
                    chrome_enabled: true,
                    agent: None,
                    worktree: false,
                    fork_session: None,
                    from_pr: None,
                    session_name: None,
                    add_dir: Vec::new(),
                    input_format: "text".into(),
                    tmux_enabled: false,
                    debug_file: None,
                    resume_session: None,
                },
                transcript: std::sync::Mutex::new(None),
            },
            history: Vec::new(),
            command_history: CommandHistory::new(1000),
            mod_ui: ModUiState::default(),
            surface_claim: None,
            press_channel: false,
            // A loop built without the orchestrator is the terminal; the
            // orchestrator overrides these via `with_surface`.
            interactive: true,
            cron_rx: Some(cron_rx),
            config_watcher,
            config_changed_rx,
            ui: UiPreferences {
                query_start_time: None,
                vim_mode_enabled: false,
                current_theme: "dark".into(),
                settings_vim_mode: None,
                settings_statusline_theme: None,
                settings_statusline_format: None,
                provider_label: String::new(),
                worktree_previous_cwd: None,
                keybindings: codape_ui::keybindings::KeyBindings::default(),
                keybinding_notes: Vec::new(),
                keybinding_sources: Vec::new(),
            },
            shell_results: ShellResults::new(),
            voice_runs: VoiceRuns::new(),
        }
    }

    /// Start serving artifacts and register the tool family.
    ///
    /// Failure is not fatal: a session that cannot publish still has every
    /// other tool, so the reason is logged and the family is left out.
    ///
    /// The tools land in the registry's dynamic tier — the same tier MCP tools
    /// use — because they arrive after the registry was shared. That keeps
    /// them out of plan mode, which is what we want: publishing is not a
    /// read-only planning action.
    pub async fn start_artifact_serving(&mut self) {
        // Starting twice would leak the first listener and register the tool
        // family twice; callers can ask unconditionally.
        if self.host.artifacts.server.is_some() {
            return;
        }
        let Some(dispatcher) = self.host.agents.dispatcher.as_ref() else {
            return;
        };

        let store = codape_artifacts::ArtifactStore::open(
            self.host
                .artifacts
                .store_root
                .clone()
                .unwrap_or_else(codape_artifacts::store::default_root),
        );

        // Prefer the well-known port so a URL stays valid across sessions; a
        // free one is better than no server when it is taken.
        let server = match codape_artifacts::ArtifactServer::start(store.clone(), 8722).await {
            Ok(server) => server,
            Err(error) => {
                tracing::debug!("artifact port 8722 unavailable ({error}); taking a free one");
                match codape_artifacts::ArtifactServer::start(store.clone(), 0).await {
                    Ok(server) => server,
                    Err(error) => {
                        tracing::warn!("artifact serving unavailable: {error}");
                        return;
                    }
                }
            }
        };

        let service = Arc::new(codape_artifacts::ArtifactService::new(
            store,
            server.origin(),
            self.host
                .memory
                .session_id
                .map_or_else(|| "local".to_string(), |id| id.to_string()),
        ));

        for tool in codape_artifacts::ArtifactTools::new(service).all() {
            dispatcher.registry().register_dynamic(tool);
        }
        tracing::info!(origin = server.origin(), "artifacts are served locally");

        self.host.artifacts.server = Some(server);
    }

    /// Stop the local artifact server, if one is running.
    ///
    /// The server owns a background task, so it is shut down explicitly rather
    /// than left to whether the caller still holds the [`ReplLoop`].
    pub async fn stop_artifact_serving(&mut self) {
        if let Some(server) = self.host.artifacts.server.take() {
            // Graceful shutdown drains open connections — which a keep-alive
            // client can stretch past any deadline the run itself honors.
            // Same teardown rule as every other post-`result` await: bound it,
            // and let runtime shutdown take the server if it overruns.
            let grace = codape_session::session_lifecycle::TEARDOWN_JOIN_GRACE;
            if tokio::time::timeout(grace, server.shutdown())
                .await
                .is_err()
            {
                tracing::warn!("artifact server outlived its shutdown grace");
            }
        }
    }

    /// Publish artifacts somewhere other than the default location.
    pub fn with_artifact_store_root(&mut self, root: std::path::PathBuf) {
        self.host.artifacts.store_root = Some(root);
    }

    /// Wire the MCP manager into this REPL loop.
    ///
    /// Keeps the live server connections for the session and registers the
    /// tools they expose into the same registry as the built-in tools, so
    /// there is one execution path rather than a separate MCP one.
    ///
    /// # Panics
    ///
    /// Panics if the MCP slot's lock is poisoned.
    pub fn with_mcp_manager(&mut self, mcp_manager: Arc<codape_mcp::manager::McpManager>) {
        if let Some(ref dispatcher) = self.host.agents.dispatcher {
            mcp_manager.register_tools_into(dispatcher.registry());
        }
        *self.host.mcp.manager.write().expect("MCP slot poisoned") = Some(mcp_manager);
        // The manager has already run `start_all` (and therefore discovery) by
        // the time the session attaches it, so the first registration is free.
        self.refresh_mcp_prompt_commands();
    }

    /// Register a slash command for every prompt the manager has discovered.
    ///
    /// Commands are named `mcp__<server>__<prompt>`, with any character that
    /// is not an ASCII identifier character replaced by `_`. The raw server
    /// and prompt names are captured for `prompts/get`; only the command name
    /// is sanitised. Registration is idempotent.
    ///
    /// Called when the manager is attached and again, lazily, before an
    /// `/mcp` or `mcp__…` command runs. A `prompts/list_changed` notification
    /// updates the manager's registry from the stream task; the next such
    /// command therefore picks up prompts added after connection. A prompt a
    /// server stops offering keeps its command and reports the server's error
    /// when invoked, because the command registry has no removal operation.
    pub(super) fn refresh_mcp_prompt_commands(&mut self) {
        // `--disable-slash-commands` clears the registry; registering prompt
        // commands here anyway would resurrect them behind the flag's back.
        if self.host.options.no_slash_commands {
            return;
        }
        let Some(manager) = self
            .host
            .mcp
            .manager
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .cloned()
        else {
            return;
        };

        for entry in manager.list_prompts() {
            let command_name = prompt_command_name(&entry.server, &entry.prompt.name);
            if self.host.mcp.prompt_commands.contains(&command_name) {
                continue;
            }
            if self.host.commands.find(&command_name).is_some() {
                // Somebody else already owns this name; leave it alone but do
                // not try to register it on every refresh.
                self.host.mcp.prompt_commands.insert(command_name);
                continue;
            }

            let description = entry.prompt.description.clone().unwrap_or_else(|| {
                format!("MCP prompt '{}' from '{}'", entry.prompt.name, entry.server)
            });
            let name_static: &'static str = Box::leak(command_name.clone().into_boxed_str());
            let description_static: &'static str = Box::leak(description.into_boxed_str());
            let slot = Arc::clone(&self.host.mcp.manager);
            let server = entry.server.clone();
            let prompt_name = entry.prompt.name.clone();
            let declared = entry.prompt.arguments.clone();
            let handler = Arc::new(move |_ctx: &CommandContext, args: &[String]| {
                execute_mcp_prompt_command(&slot, &server, &prompt_name, &declared, args)
            });

            self.host.commands.register(SlashCommand::local(
                name_static,
                description_static,
                true,
                true,
                true,
                handler,
            ));
            self.host.mcp.prompt_commands.insert(command_name);
        }
    }

    /// The `/mcp` registry output with the discovered prompts appended under
    /// the server that offers them.
    /// Run `/mcp`'s registry dispatch.
    ///
    /// `add`, `remove` and `test` come back as deferred work, because the
    /// registry is synchronous and cannot reach `codape-mcp`. The caller
    /// stores it on `pending_deferred` and the async entry point drains it —
    /// `/mcp` is intercepted before the generic command path, so it has to
    /// hand its own work on rather than swallow it.
    pub(super) fn run_mcp_command(&self, args: &[String]) -> CommandResult {
        let ctx = self.build_context();
        let mut result = self.host.commands.execute("mcp", &ctx, args);
        let listing = self.mcp_prompt_listing();
        if !listing.is_empty() {
            if !result.output.is_empty() {
                result.output.push('\n');
            }
            result.output.push_str(&listing);
        }
        result
    }

    /// Render discovered prompts grouped by server for `/mcp`.
    fn mcp_prompt_listing(&self) -> String {
        let Some(manager) = self
            .host
            .mcp
            .manager
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .cloned()
        else {
            return String::new();
        };

        let mut by_server: std::collections::BTreeMap<String, Vec<_>> =
            std::collections::BTreeMap::new();
        for entry in manager.list_prompts() {
            by_server
                .entry(entry.server.clone())
                .or_default()
                .push(entry);
        }
        if by_server.is_empty() {
            return String::new();
        }

        let mut output = String::from("Prompts:");
        for (server, entries) in by_server {
            output.push_str("\n  ");
            output.push_str(&server);
            output.push(':');
            for entry in entries {
                output.push_str("\n    /");
                output.push_str(&prompt_command_name(&server, &entry.prompt.name));
                if let Some(ref description) = entry.prompt.description {
                    output.push_str(" - ");
                    output.push_str(description);
                }
                if !entry.prompt.arguments.is_empty() {
                    let names: Vec<String> = entry
                        .prompt
                        .arguments
                        .iter()
                        .map(codape_mcp::prompts::McpPromptArgument::display)
                        .collect();
                    output.push_str(" (args: ");
                    output.push_str(&names.join(", "));
                    output.push(')');
                }
            }
        }
        output
    }

    /// Give the TUI a way to answer questions from MCP servers.
    ///
    /// The manager was handed the inbound translation layer during startup;
    /// this is the other end, which `run_tui` attaches to the event loop.
    pub fn with_mcp_elicitation_handler(&mut self, handler: Arc<SessionElicitationHandler>) {
        self.host.mcp.elicitation = Some(handler);
    }

    /// Wire a plugin manager into this REPL loop.
    ///
    /// Registers plugin-discovered slash commands and layers the plugin
    /// tool executor as a fallback behind the primary tool registry.
    pub fn with_plugin_manager(
        &mut self,
        plugin_manager: Arc<codape_plugins::plugins::PluginManager>,
    ) {
        // Register plugin commands as /{plugin}/{command} slash commands
        codape_plugins::command_bridge::PluginCommandBridge::register_commands(
            &plugin_manager,
            &mut self.host.commands,
        );

        // If we have a primary tool executor and an engine, layer plugin fallback
        if let Some(ref dispatcher) = self.host.agents.dispatcher
            && let Some(ref mut engine) = self.host.session.engine
        {
            let primary: Arc<dyn codape_core::tool_executor::ToolExecutor + Send + Sync> =
                dispatcher.clone();
            let plugin_exec = Arc::new(codape_plugins::tool_executor::PluginToolExecutor::new(
                Arc::clone(&plugin_manager),
            ));
            let fallback = PluginToolFallbackExecutor {
                primary: ArcToolExecutor(primary),
                plugin: plugin_exec,
            };
            engine.set_tool_executor(Box::new(fallback));
        }

        self.host.plugins.manager = Some(plugin_manager);
    }
}
