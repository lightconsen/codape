//! What a session host hands to whatever is presenting it.
//!
//! These types live here rather than in the transport crate because they are
//! the session's vocabulary: an engine, the stream it writes to, and the bus
//! its permission prompts arrive on. A transport consumes them; it does not
//! define them. Keeping them here is also what lets the host build a factory
//! without depending on the transport that will use it.

use std::sync::Arc;

use codape_core::engine::QueryEngine;
use codape_core::types::{EngineEvent, ModelId};

use codape_memory::team_memory::TeamMemorySyncService;

use crate::runtime_tools;

/// Builds the engine a session's queries run on.
///
/// The server cannot build one itself — an engine needs an API client, a
/// permission checker, and a tool dispatcher, and those belong to whatever
/// started the server. The factory is how they are handed over, and it also
/// returns the event stream, because whoever builds the engine is who can read
/// what it emits.
///
/// The confirmation bus travels with them for the same reason: the engine
/// asks *through* it when a call needs a person's decision, and only the
/// owner of the engine can install one. A factory that supplies no bus leaves
/// every `Ask` decision unanswered, and the engine reports those calls as
/// unapproved rather than running them.
pub type EngineFactory = Arc<dyn Fn(EngineRequest) -> SessionEngineParts + Send + Sync>;

/// What the caller of an [`EngineFactory`] says about the session it is building.
///
/// Only one field today, and it earns its place: the surface is baked into the
/// mod runtime at load (mods read it as `e.surface` on every hook fire), so it
/// has to be known when the engine is built, not negotiated afterwards. A host
/// that is an editor panel and a host that is a browser get different answers
/// here, and a mod that renders a file-tree affordance only in an editor depends
/// on that being true.
#[derive(Debug, Clone)]
pub struct EngineRequest {
    /// The surface this session will be presented in.
    pub surface: codape_core::surface::SurfaceDescriptor,
}

impl Default for EngineRequest {
    /// A request for a session with no declared surface: a served session reports
    /// itself as `web`, because the daemon cannot know what attached. The terminal
    /// never builds through a factory, so `terminal` is not a default here.
    fn default() -> Self {
        Self {
            surface: codape_core::surface::SurfaceDescriptor::new(
                codape_core::surface::SurfaceId::WEB,
                SERVED_SURFACE_CAPABILITIES,
            )
            .unwrap_or_else(|_| codape_core::surface::SurfaceDescriptor::terminal()),
        }
    }
}

/// What a served session's surface can present, as the daemon knows it.
///
/// These are **the transport's facts, not the client's claim**. A press crosses the
/// socket, so `interactive` is true. No pointer event and no image ever crosses it —
/// a client that asserted `mouse: true` would only convince mods to draw affordances
/// the wire cannot deliver, which is a worse failure than a modest one. That is why
/// the auth frame accepts a surface *id* and nothing else.
pub const SERVED_SURFACE_CAPABILITIES: codape_core::surface::SurfaceCapabilities =
    codape_core::surface::SurfaceCapabilities {
        interactive: true,
        mouse: false,
        images: false,
    };

/// What a factory hands over for one session.
pub struct SessionEngineParts {
    /// The engine, with its tool executor and permission rules installed.
    pub engine: QueryEngine,
    /// The event stream the engine writes to.
    pub events: tokio::sync::mpsc::UnboundedReceiver<EngineEvent>,
    /// Where the engine's permission prompts wait for an answer.
    pub confirmations: Option<codape_core::confirmation_bus::ConfirmationBus>,
    /// Where the engine's elicitation questions wait for an answer.
    pub elicitation: Option<codape_core::elicitation_bus::ElicitationBus>,
    /// The mod runtime's button handle, when this session loaded mods.
    ///
    /// A surface needs it to route a press: `activate(id)` runs the mod's
    /// `$.ui.onActivate` handler on the same worker, realm, and budget that
    /// drew the button. `None` means no mods are loaded, so a press has nothing
    /// to wake and the surface should not offer one — the stream-json handshake
    /// reports the same fact as its `mod_ui` capability.
    pub mod_ui: Option<codape_mods::ModUiHandle>,
}

impl std::fmt::Debug for SessionEngineParts {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SessionEngineParts")
            .field("has_confirmations", &self.confirmations.is_some())
            .field("has_elicitation", &self.elicitation.is_some())
            .field("has_mod_ui", &self.mod_ui.is_some())
            .finish_non_exhaustive()
    }
}

/// The engine every served session runs its queries on.
///
/// One per session, built from the same pieces the REPL uses: the routed
/// API client, the session's model, and the standard tool set behind the
/// registry dispatcher. Returns `None` when no provider is configured —
/// the server then says so rather than answering with something it did not
/// ask a model.
pub fn serve_engine_factory(
    cwd: &str,
    model: ModelId,
    context_window: codape_core::types::ContextWindowResolver,
    mcp_manager: Option<std::sync::Arc<codape_mcp::manager::McpManager>>,
    permission_mode: codape_core::permissions::PermissionMode,
    permissions: Option<codape_config::PermissionsSettings>,
    effort: Option<&str>,
    prompt_caching: Option<bool>,
    api_key: Option<&str>,
    provider: Option<&codape_config::ProviderSettings>,
) -> Option<crate::engine_factory::EngineFactory> {
    use crate::engine_factory::SessionEngineParts;
    use codape_tools::{
        ChromeClient, CronScheduler, ExecutionContext, RateLimiter, RegistryToolDispatcher,
        TaskStore, ToolExecutor as ToolsExecutor,
    };

    let env_key = std::env::var("ANTHROPIC_API_KEY").ok();
    let api_client = crate::provider::try_create_api_client(
        api_key.or(env_key.as_deref()),
        prompt_caching,
        provider,
    )?;
    let api_client = crate::provider::apply_effort(api_client, effort);

    let cwd = cwd.to_string();
    // One manager slot shared by every served session; the manager is the
    // same object the startup phases populated.
    let mcp_slot: runtime_tools::McpManagerSlot =
        std::sync::Arc::new(std::sync::RwLock::new(mcp_manager));
    Some(std::sync::Arc::new(
        move |request: crate::engine_factory::EngineRequest| {
            let handles = runtime_tools::RuntimeToolHandles::new(&cwd, &mcp_slot);
            let registry = crate::runtime_tools::registry_with(&handles);

            let config_home = codape_config::config_home();
            let session_id = uuid::Uuid::new_v4().to_string();

            // The same shared state the REPL installs. Without it a served
            // session's background tools, cron jobs, and rate-limited web
            // tools each behaved as if no session state existed.
            let task_store =
                std::sync::Arc::new(TaskStore::new().with_storage(config_home.join("tasks.jsonl")));
            let _ = task_store.load();
            let cron_scheduler = std::sync::Arc::new(
                CronScheduler::new()
                    .with_storage(config_home.join("scheduled_tasks.json"))
                    .with_job_records(std::path::PathBuf::from(&cwd), session_id.clone()),
            );
            let _ = cron_scheduler.load();

            let registry = std::sync::Arc::new(registry);
            let mut dispatcher = RegistryToolDispatcher::new(
                std::sync::Arc::clone(&registry),
                std::sync::Arc::new(ToolsExecutor::new(crate::tool_sandbox::execution_config())),
                ExecutionContext::Normal,
                std::path::PathBuf::from(&cwd),
            );
            let flags = codape_config::flags::FeatureFlags::from_env();
            dispatcher.set_feature_flags(flags.clone());
            dispatcher.set_task_store(task_store);
            dispatcher.set_cron_scheduler(cron_scheduler);
            dispatcher.set_rate_limiter(std::sync::Arc::new(RateLimiter::new()));
            dispatcher.set_chrome_client(ChromeClient::new());
            dispatcher.set_session_id(session_id);

            let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
            // A served session used to run on `Default` with no hooks, so a
            // configured `auto`/`bypass-permissions` mode and the classifier,
            // explanation and background-deny hooks were all ignored on this
            // path while they were active in the REPL.
            let mut checker = codape_core::permissions::PermissionChecker::new(permission_mode);
            // Reads stay inside the workspace the daemon serves.
            checker.set_read_roots(vec![std::path::PathBuf::from(&cwd)]);
            if let Err(error) = codape_config::permission_rules::install_settings_rules(
                &mut checker,
                permissions.as_ref(),
                std::path::Path::new(&cwd),
                None,
            ) {
                tracing::error!(%error, "served session permission rules were not installed");
            }
            let mut permission_engine =
                codape_core::permission_engine::PermissionEngine::new(checker);
            permission_engine.add_hook(std::sync::Arc::new(
                codape_core::permission_engine::ExplainPermissionHook::new_with_event_tx(
                    api_client.clone_box(),
                    tx.clone(),
                ),
            ));
            permission_engine.add_hook(std::sync::Arc::new(
                codape_core::permission_engine::AutoClassifierHook::new(api_client.clone_box()),
            ));
            permission_engine.add_hook(std::sync::Arc::new(
                codape_core::permission_engine::BackgroundAgentDenyHook,
            ));
            codape_tools::install_rule_exemptions(&mut permission_engine, &registry);
            let permission_classes = codape_tools::tool_permission_classes(&registry);
            permission_engine
                .checker()
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .set_permission_classes(permission_classes);

            let mut engine = codape_core::engine::QueryEngine::new(
                api_client.clone_box(),
                model.clone(),
                codape_core::state::SessionState::new(std::path::PathBuf::from(&cwd)),
                permission_engine,
                tx,
            );
            // A clone kept out of the engine: the dispatcher's shared bits
            // (feature flags, the Chrome switch, the provider-web-tools bit)
            // are what the engine's copy reads, and the engine owns its own
            // box after `set_tool_executor`.
            let tool_dispatcher = dispatcher.clone();
            engine.set_tool_executor(Box::new(dispatcher));
            engine.set_context_window_resolver(context_window.clone());
            engine.set_persist_learned_context_window(true);
            // The same flag behaviours the REPL installs: a served session
            // honours `coordinator_mode` and `history_snip` too.
            let memory_base = std::path::PathBuf::from(&cwd)
                .join(".codape")
                .join("memory");
            apply_engine_flag_behaviours(&mut engine, &flags, Some(&memory_base));
            // The dispatcher's clone of the bit has to match what the engine
            // will actually send: retiring the local web tools for a
            // declaration the endpoint cannot run would leave a served
            // session with no search at all.
            tool_dispatcher.set_provider_web_tools(engine.declares_server_tools());

            // Where the session's permission prompts wait for the client's
            // answer. Without one every `Ask` is reported to the model as an
            // unapproved call — a served session could read files and then
            // write nothing, and the IDE had no way to say yes.
            //
            // Capacity is small on purpose: one turn asks about one tool at
            // a time (the scheduler checks sequentially), so a queue deeper
            // than that is only ever the client failing to answer.
            let confirmations = codape_core::confirmation_bus::ConfirmationBus::new(16);
            engine.set_confirmation_bus(confirmations.clone());

            // The elicitation counterpart: a served session's questions wait on
            // this bus for the client's answer, the same way permission prompts do.
            let elicitation = codape_core::elicitation_bus::ElicitationBus::new(4);
            engine.set_elicitation_handler(Box::new(
                codape_core::elicitation::BusElicitationHandler::new(elicitation.clone()),
            ));

            // In-process JavaScript mods, on the same opt-in the CLI uses
            // (`CODAPE_MODS`, `CODAPE_MODS_DIR`). Without this a served session ran
            // with no hook executor at all, so a mod never drew anything and the
            // `mod_ui` frames had nothing to carry.
            let mod_ui =
                install_served_mods(&mut engine, &cwd, &model, permission_mode, &request.surface);

            SessionEngineParts {
                engine,
                events: rx,
                confirmations: Some(confirmations),
                elicitation: Some(elicitation),
                mod_ui,
            }
        },
    ))
}

/// Load mods for a served session and install them as the engine's hooks.
///
/// Returns the button handle the surface routes presses to, or `None` when mods
/// are not opted into, failed to load, or loaded nothing.
///
/// The surface is the one the client declared on its auth frame (#195), or `web`
/// when it declared nothing: the daemon does not guess what attached, but it will
/// believe the client about what it *is*, because that is a fact only the client
/// has. Capabilities never come from the client — see
/// [`SERVED_SURFACE_CAPABILITIES`](crate::engine_factory::SERVED_SURFACE_CAPABILITIES)
/// — so a mod branching on `e.surfaceCapabilities.mouse` is asking whether pointer
/// events cross this transport, and the answer is no whatever the host turns out to
/// be. A mod that only makes sense in a terminal should check `e.surface` for
/// `terminal`, which is exactly what it can no longer assume here.
///
/// The inner executor is `None`: settings hooks belong to the process that owns
/// the config home, and a served session still does not run them. Widening that
/// is a separate change with its own surface contract.
///
/// One runtime per session, so one QuickJS worker thread per session: a mod that
/// loops or leaks is confined to the conversation that triggered it, which is how
/// every other per-session resource in a served daemon is scoped.
fn install_served_mods(
    engine: &mut QueryEngine,
    cwd: &str,
    model: &ModelId,
    permission_mode: codape_core::permissions::PermissionMode,
    surface: &codape_core::surface::SurfaceDescriptor,
) -> Option<codape_mods::ModUiHandle> {
    let session = codape_mods::ModSession {
        cwd: cwd.to_string(),
        model: model.0.clone(),
        permission_mode: format!("{permission_mode:?}"),
        surface: surface.clone(),
    };
    match codape_mods::JsHookExecutor::load_from_env(session, None) {
        Some(Ok(executor)) => {
            let handle = executor.ui_handle();
            engine.set_hooks(std::sync::Arc::new(executor));
            Some(handle)
        }
        Some(Err(error)) => {
            tracing::warn!("served mods were not loaded: {error}");
            None
        }
        None => None,
    }
}

/// Install the engine behaviours gated by a session's feature flags.
///
/// `coordinator_mode` installs a started [`CoordinatorState`] so the engine's
/// existing per-turn phase advance runs; `history_snip` makes compaction prefer
/// the snip strategy as soon as it is warranted; `streaming_tool_execution`
/// and `tool_use_summaries` reach the engine's own setters; and
/// `team_collaboration` installs a [`TeamContext`] built from the stored team
/// memory entries. All are read from the final flag set, so `--betas`
/// participates. Shared with the `serve` engine factory so both production
/// engine-construction paths honour the flags.
///
/// [`TeamContext`]: codape_core::TeamContext
///
/// [`CoordinatorState`]: codape_core::coordinator::CoordinatorState
pub fn apply_engine_flag_behaviours(
    engine: &mut QueryEngine,
    flags: &codape_config::flags::FeatureFlags,
    memory_base: Option<&std::path::Path>,
) {
    if flags.coordinator_mode {
        let mut coordinator = codape_core::coordinator::CoordinatorState::new();
        coordinator.start();
        engine.set_coordinator(coordinator);
    }
    engine.set_history_snip(flags.history_snip);
    // Both are engine behaviours with setters: the streaming loop consults
    // the first, and the tool path consults the second.
    engine.set_streaming_tool_execution(flags.streaming_tool_execution);
    engine.set_tool_use_summaries(flags.tool_use_summaries);
    // Provider-run tools are advertised on the request rather than executed
    // here; the engine checks the transport before declaring any, and says so
    // when the endpoint cannot carry them.
    engine.set_server_tools(flags.server_tools);

    if flags.team_collaboration {
        // The team id names the collaboration; shared notes come from the
        // same stored team-memory entries `/team-memory` reads. An empty
        // context is still installed — the engine injects nothing from it,
        // and a later write is visible without rebuilding the engine.
        let team_id = std::env::var("CODAPE_TEAM_ID").unwrap_or_else(|_| "local".to_string());
        let mut context = codape_core::TeamContext::new(team_id);
        if let Some(memory_base) = memory_base {
            let service =
                TeamMemorySyncService::new("default".to_string(), memory_base.join("team"));
            match service.list() {
                Ok(entries) => {
                    for entry in entries {
                        context.add_note(entry.topic, entry.content, "team-memory".to_string());
                    }
                }
                Err(error) => {
                    // Collaboration is additive: an unreadable store leaves
                    // the context empty rather than failing startup.
                    tracing::warn!(%error, "could not load team memory for team context");
                }
            }
        }
        engine.set_team_context(std::sync::Arc::new(std::sync::Mutex::new(context)));
    }
}
