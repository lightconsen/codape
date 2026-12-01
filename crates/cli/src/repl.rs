//! REPL loop — interactive conversation with the QueryEngine.

use crate::mcp_elicitation::{SessionElicitationHandler, TuiElicitationRequest};
use crate::session_resume;
use anyhow::Result;
use codape_agents::manager::{
    AgentManager, AgentSubscription, ParentContextSnapshot, TeammateEvent,
};
use codape_commands::registry::{CommandContext, CommandRegistry, CommandResult, SlashCommand};
use codape_commands::{CommandHistory, MacroRegistry};
use codape_core::api_client::ApiClient;
use codape_core::confirmation_bus::{ConfirmationBus, ConfirmationRequest, ConfirmationResponse};
use codape_core::elicitation::{ElicitationHandler, ElicitationResponse, ElicitationResult};
use codape_core::engine::{QueryEngine, SubmitOptions, TerminalReason};
use codape_core::orchestrator::{
    BackgroundFeatureKind, BackgroundFeatureRequest, background_feature_label,
};
use codape_core::permission_engine::{
    AutoClassifierHook, BackgroundAgentDenyHook, ExplainPermissionHook, PermissionEngine,
};
use codape_core::permissions::{PermissionChecker, PermissionMode};
use codape_core::prompts;
use codape_core::query_profiles::{ModelProfile, PromptProfile, QueryKind, QueryRequest};
use codape_core::state::SessionState;
use codape_core::tool_executor::ToolExecutor as _;
use codape_core::types::ModelId;
use codape_core::types::{AgentLifecycleEvent, EngineEvent, Message, ToolCall, running_status};
use codape_memory::{
    DreamCheckResult, ai_workflow,
    auto_dream::{AutoDream, DreamConfig},
    long_term::LongTermStore,
    session_memory::SessionMemoryStore,
    team_memory::TeamMemorySyncService,
};
use codape_tools::{
    AgentTool, ChromeClient, CronScheduler, ExecutionContext, RateLimiter, RegistryToolDispatcher,
    SendMessageTool, TaskStore, ToolExecutor as ToolsExecutor, ToolRegistry,
    register_builtin_tools,
};
use std::collections::HashMap;
use std::io::Write;
use std::sync::Arc;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

/// Session-level state that persists across turns.
#[derive(Debug, Default)]
struct SessionEffects {
    /// Active prompt profiles from mode commands.
    prompt_profiles: Vec<PromptProfile>,
    /// Additional system prompt text appended by commands.
    append_system_prompt: Option<String>,
    /// A note the session owes the model every turn — the headless operating
    /// note is the only writer. Kept apart from `append_system_prompt` so a
    /// later `/style` cannot erase it and so the order is deterministic.
    system_note: Option<String>,
    /// The output style's prompt text, kept apart from the append slot.
    ///
    /// `/style` used to assign `append_system_prompt`, which meant applying a
    /// style mid-session erased whatever was there: a `--append-system-prompt`
    /// flag, or the headless operating note. They are independent requests —
    /// a style is a preference, the flag is this run's instruction, the note
    /// is how a non-interactive run must behave — so they get their own slot
    /// and are joined at submit time instead of overwriting each other.
    output_style_text: Option<String>,
    /// Full system prompt override (replaces base prompt).
    override_system_prompt: Option<String>,
    /// Allowed tools override (None = use defaults).
    allowed_tools_override: Option<Vec<String>>,
    /// Additional user-context fragments accumulated from commands.
    extra_context: Vec<String>,
    /// A prompt a command expanded into, waiting to become the next turn.
    ///
    /// A Markdown command is a prompt template: `/review src/lib.rs` should
    /// produce an answer, not print the expansion and leave the person to
    /// type it. The registry cannot start a turn (its handlers are
    /// synchronous), so it hands the text over and the entry point that runs
    /// commands starts the turn.
    pending_submit_prompt: Option<String>,
    /// Whether a title has been generated for this session.
    title_generated: bool,
    /// Images waiting to ride on the next turn.
    ///
    /// `--image` fills this at startup, `@shot.png` and a clipboard paste fill
    /// it as the person composes a prompt, and the next submission takes it.
    /// An image belongs to exactly one turn, which is why this is drained
    /// rather than copied: re-sending a screenshot with every later request
    /// would charge for it again and confuse "this one" with "that one".
    pending_images: Vec<codape_core::types::ImageBlock>,
}

// ─── Runtime tool handles ───────────────────────────────────────────────────
//
// `TeamCreate`, `TeamDelete`, `EnterWorktree`, `ExitWorktree`,
// `ListMcpResources`, and `ReadMcpResource` are baseline tools that expect a
// handle in `ToolContext.extra` under `TEAM_MANAGER_KEY`,
// `WORKTREE_HANDLE_KEY`, and `MCP_RESOURCE_HANDLE_KEY`. The tools crate keeps
// those types and keys private (`mod builtins` is not public), and the
// dispatcher has no generic extra-injection setter, so the session cannot put
// the handles into the context from here.
//
// What it can do is register a tool of the same name that delegates its
// metadata to the built-in implementation and performs the work against the
// concrete manager directly. `ToolRegistry::register` replaces by name, so
// registering these after `register_builtin_tools` swaps the unusable built-in
// for the wired one without changing the tool set the model sees.

/// The live MCP manager slot shared with [`ReplLoop`].
pub(crate) type McpManagerSlot =
    Arc<std::sync::RwLock<Option<Arc<codape_mcp::manager::McpManager>>>>;

/// Shared team state for the `TeamCreate`/`TeamDelete` replacements.
#[derive(Debug, Default)]
pub(crate) struct TeamToolState {
    manager: std::sync::Mutex<codape_core::TeamManager>,
}

impl TeamToolState {
    fn create(&self, name: &str) -> Result<String, String> {
        let mut manager = self
            .manager
            .lock()
            .map_err(|_| "team manager lock poisoned".to_string())?;
        Ok(manager.create_team(name).id.clone())
    }

    fn delete(&self, team_id: &str) -> Result<(), String> {
        let mut manager = self
            .manager
            .lock()
            .map_err(|_| "team manager lock poisoned".to_string())?;
        manager
            .delete_team(team_id)
            .map(|_| ())
            .map_err(|error| error.to_string())
    }
}

/// Shared worktree state for the `EnterWorktree`/`ExitWorktree` replacements.
///
/// `base` is the checkout the session started in; worktrees are created under
/// `<base>/.codape/worktrees`, the same layout `--worktree` uses.
pub(crate) struct WorktreeToolState {
    base: std::path::PathBuf,
    manager: std::sync::Mutex<codape_core::worktree::WorktreeManager>,
    active: std::sync::Mutex<Option<std::path::PathBuf>>,
}

impl WorktreeToolState {
    fn new(base: &std::path::Path) -> Self {
        let config = codape_core::worktree::WorktreeConfig {
            base_dir: base.join(".codape").join("worktrees"),
            ..codape_core::worktree::WorktreeConfig::default()
        };
        Self {
            base: base.to_path_buf(),
            manager: std::sync::Mutex::new(codape_core::worktree::WorktreeManager::new(config)),
            active: std::sync::Mutex::new(None),
        }
    }

    fn enter(&self, branch: Option<&str>) -> Result<String, String> {
        let mut manager = self
            .manager
            .lock()
            .map_err(|_| "worktree manager lock poisoned".to_string())?;
        let created = manager
            .create_worktree(&self.base, branch)
            .map_err(|error| error.to_string())?;
        drop(manager);
        *self
            .active
            .lock()
            .map_err(|_| "worktree state lock poisoned".to_string())? = Some(created.path.clone());
        Ok(created.path.to_string_lossy().to_string())
    }

    fn exit(&self) -> Result<(), String> {
        let Some(path) = self
            .active
            .lock()
            .map_err(|_| "worktree state lock poisoned".to_string())?
            .take()
        else {
            return Err("no active worktree".to_string());
        };
        let mut manager = self
            .manager
            .lock()
            .map_err(|_| "worktree manager lock poisoned".to_string())?;
        manager
            .remove_worktree(&path)
            .map_err(|error| error.to_string())
    }
}

/// MCP resource access backed by the session's live manager.
///
/// Discovery fills the manager's registry and cache; a URI that is not cached
/// is read from its server with `resources/read` and cached for next time.
pub(crate) struct McpResourceToolState {
    slot: McpManagerSlot,
}

impl McpResourceToolState {
    fn list(&self) -> Vec<(String, String, String)> {
        let Some(manager) = self.slot.read().unwrap().as_ref().cloned() else {
            return Vec::new();
        };
        manager
            .list_resource_info()
            .into_iter()
            .map(|resource| (resource.uri, resource.name, resource.mime_type))
            .collect()
    }

    async fn read(&self, uri: &str) -> Result<String, String> {
        let Some(manager) = self.slot.read().unwrap().as_ref().cloned() else {
            return Err("no MCP manager is attached to this session".to_string());
        };
        let content = manager.read_resource_any(uri).await?;
        if let Some(text) = content.text {
            return Ok(text);
        }
        if let Some(blob) = content.blob {
            return Ok(blob);
        }
        Err(format!("resource '{uri}' has no text content"))
    }
}

/// One row from [`McpPromptToolState::list`]:
/// `(server, name, description, arguments)` where each argument is
/// `(name, description, required)`.
type McpPromptRow = (
    String,
    String,
    Option<String>,
    Vec<(String, Option<String>, bool)>,
);

/// MCP prompt access backed by the session's live manager.
///
/// Discovery fills the manager's prompt registry; resolving a prompt issues a
/// live `prompts/get` and renders its messages as text.
pub(crate) struct McpPromptToolState {
    slot: McpManagerSlot,
}

impl McpPromptToolState {
    fn list(&self) -> Vec<McpPromptRow> {
        let Some(manager) = self.slot.read().unwrap().as_ref().cloned() else {
            return Vec::new();
        };
        manager
            .list_prompts()
            .into_iter()
            .map(|entry| {
                let arguments = entry
                    .prompt
                    .arguments
                    .into_iter()
                    .map(|argument| (argument.name, argument.description, argument.required))
                    .collect();
                (
                    entry.server,
                    entry.prompt.name,
                    entry.prompt.description,
                    arguments,
                )
            })
            .collect()
    }

    async fn get(
        &self,
        server: &str,
        name: &str,
        arguments: serde_json::Map<String, serde_json::Value>,
    ) -> Result<String, String> {
        let Some(manager) = self.slot.read().unwrap().as_ref().cloned() else {
            return Err("no MCP manager is attached to this session".to_string());
        };
        let result = manager.get_prompt(server, name, arguments).await?;
        Ok(result.render_text())
    }
}

/// Concrete handles for the baseline tools that need runtime state.
#[derive(Clone)]
pub(crate) struct RuntimeToolHandles {
    pub(crate) team: Arc<TeamToolState>,
    pub(crate) worktree: Arc<WorktreeToolState>,
    pub(crate) mcp: Arc<McpResourceToolState>,
    pub(crate) mcp_prompts: Arc<McpPromptToolState>,
}

impl RuntimeToolHandles {
    pub(crate) fn new(cwd: &str, mcp_slot: &McpManagerSlot) -> Self {
        Self {
            team: Arc::new(TeamToolState::default()),
            worktree: Arc::new(WorktreeToolState::new(std::path::Path::new(cwd))),
            mcp: Arc::new(McpResourceToolState {
                slot: Arc::clone(mcp_slot),
            }),
            mcp_prompts: Arc::new(McpPromptToolState {
                slot: Arc::clone(mcp_slot),
            }),
        }
    }

    /// Install the wired replacements into `registry`.
    ///
    /// Call after `register_builtin_tools`: registration is by name and the
    /// later registration wins.
    pub(crate) fn install(&self, registry: &mut ToolRegistry) {
        Self::replace(registry, "TeamCreate", |original| {
            Arc::new(TeamCreateWithState {
                original,
                state: Arc::clone(&self.team),
            })
        });
        Self::replace(registry, "TeamDelete", |original| {
            Arc::new(TeamDeleteWithState {
                original,
                state: Arc::clone(&self.team),
            })
        });
        Self::replace(registry, "EnterWorktree", |original| {
            Arc::new(EnterWorktreeWithState {
                original,
                state: Arc::clone(&self.worktree),
            })
        });
        Self::replace(registry, "ExitWorktree", |original| {
            Arc::new(ExitWorktreeWithState {
                original,
                state: Arc::clone(&self.worktree),
            })
        });
        Self::replace(registry, "ListMcpResources", |original| {
            Arc::new(ListMcpResourcesWithState {
                original,
                state: Arc::clone(&self.mcp),
            })
        });
        Self::replace(registry, "ReadMcpResource", |original| {
            Arc::new(ReadMcpResourceWithState {
                original,
                state: Arc::clone(&self.mcp),
            })
        });
        Self::replace(registry, "ListMcpPrompts", |original| {
            Arc::new(ListMcpPromptsWithState {
                original,
                state: Arc::clone(&self.mcp_prompts),
            })
        });
        Self::replace(registry, "GetMcpPrompt", |original| {
            Arc::new(GetMcpPromptWithState {
                original,
                state: Arc::clone(&self.mcp_prompts),
            })
        });
    }

    fn replace(
        registry: &mut ToolRegistry,
        name: &str,
        make: impl FnOnce(Arc<dyn codape_tools::Tool>) -> Arc<dyn codape_tools::Tool>,
    ) {
        if let Some(original) = registry.get_tool_arc(name) {
            registry.register(make(original));
        }
    }
}

struct TeamCreateWithState {
    original: Arc<dyn codape_tools::Tool>,
    state: Arc<TeamToolState>,
}

#[async_trait::async_trait]
impl codape_tools::Tool for TeamCreateWithState {
    fn descriptor(&self) -> codape_tools::ToolDescriptor {
        self.original.descriptor()
    }

    fn capabilities(&self) -> codape_tools::ToolCapabilities {
        self.original.capabilities()
    }

    fn rule_exemptions_for(&self, input: &serde_json::Value) -> codape_tools::ToolRuleExemptions {
        self.original.rule_exemptions_for(input)
    }

    async fn execute(
        &self,
        input: codape_tools::ToolInput,
        _ctx: codape_tools::ToolContext<'_>,
    ) -> Result<codape_tools::ToolOutput, codape_tools::ToolError> {
        let name = input
            .arguments
            .get("name")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| codape_tools::ToolError::InvalidInput {
                message: "missing required field: name".into(),
            })?;
        let team_id = self
            .state
            .create(name)
            .map_err(|message| codape_tools::ToolError::InvalidInput { message })?;
        Ok(codape_tools::ToolOutput {
            output: team_id,
            is_display: true,
            images: Vec::new(),
        })
    }
}

struct TeamDeleteWithState {
    original: Arc<dyn codape_tools::Tool>,
    state: Arc<TeamToolState>,
}

#[async_trait::async_trait]
impl codape_tools::Tool for TeamDeleteWithState {
    fn descriptor(&self) -> codape_tools::ToolDescriptor {
        self.original.descriptor()
    }

    fn capabilities(&self) -> codape_tools::ToolCapabilities {
        self.original.capabilities()
    }

    fn rule_exemptions_for(&self, input: &serde_json::Value) -> codape_tools::ToolRuleExemptions {
        self.original.rule_exemptions_for(input)
    }

    async fn execute(
        &self,
        input: codape_tools::ToolInput,
        _ctx: codape_tools::ToolContext<'_>,
    ) -> Result<codape_tools::ToolOutput, codape_tools::ToolError> {
        let team_id = input
            .arguments
            .get("team_id")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| codape_tools::ToolError::InvalidInput {
                message: "missing required field: team_id".into(),
            })?;
        self.state
            .delete(team_id)
            .map_err(|message| codape_tools::ToolError::InvalidInput { message })?;
        Ok(codape_tools::ToolOutput {
            output: format!("deleted {team_id}"),
            is_display: true,
            images: Vec::new(),
        })
    }
}

struct EnterWorktreeWithState {
    original: Arc<dyn codape_tools::Tool>,
    state: Arc<WorktreeToolState>,
}

#[async_trait::async_trait]
impl codape_tools::Tool for EnterWorktreeWithState {
    fn descriptor(&self) -> codape_tools::ToolDescriptor {
        self.original.descriptor()
    }

    fn capabilities(&self) -> codape_tools::ToolCapabilities {
        self.original.capabilities()
    }

    fn rule_exemptions_for(&self, input: &serde_json::Value) -> codape_tools::ToolRuleExemptions {
        self.original.rule_exemptions_for(input)
    }

    async fn execute(
        &self,
        input: codape_tools::ToolInput,
        ctx: codape_tools::ToolContext<'_>,
    ) -> Result<codape_tools::ToolOutput, codape_tools::ToolError> {
        let branch = input
            .arguments
            .get("branch")
            .and_then(serde_json::Value::as_str);
        let path = self
            .state
            .enter(branch)
            .map_err(|message| codape_tools::ToolError::InvalidInput { message })?;
        // The built-in tool fires `WorktreeCreate`; this replacement performs
        // the same work, so it has to fire the same event. Without this a
        // configured hook loaded, matched, and never ran in production.
        let mut hook_context = std::collections::HashMap::new();
        hook_context.insert("path".to_string(), path.clone());
        if let Some(branch) = branch {
            hook_context.insert("branch".to_string(), branch.to_string());
        }
        codape_tools::fire_tool_hook(&ctx, "WorktreeCreate", &path, &hook_context).await;
        Ok(codape_tools::ToolOutput {
            output: path,
            is_display: true,
            images: Vec::new(),
        })
    }
}

struct ExitWorktreeWithState {
    original: Arc<dyn codape_tools::Tool>,
    state: Arc<WorktreeToolState>,
}

#[async_trait::async_trait]
impl codape_tools::Tool for ExitWorktreeWithState {
    fn descriptor(&self) -> codape_tools::ToolDescriptor {
        self.original.descriptor()
    }

    fn capabilities(&self) -> codape_tools::ToolCapabilities {
        self.original.capabilities()
    }

    fn rule_exemptions_for(&self, input: &serde_json::Value) -> codape_tools::ToolRuleExemptions {
        self.original.rule_exemptions_for(input)
    }

    async fn execute(
        &self,
        _input: codape_tools::ToolInput,
        _ctx: codape_tools::ToolContext<'_>,
    ) -> Result<codape_tools::ToolOutput, codape_tools::ToolError> {
        self.state
            .exit()
            .map_err(|message| codape_tools::ToolError::InvalidInput { message })?;
        Ok(codape_tools::ToolOutput {
            output: "exited".into(),
            is_display: true,
            images: Vec::new(),
        })
    }
}

struct ListMcpResourcesWithState {
    original: Arc<dyn codape_tools::Tool>,
    state: Arc<McpResourceToolState>,
}

#[async_trait::async_trait]
impl codape_tools::Tool for ListMcpResourcesWithState {
    fn descriptor(&self) -> codape_tools::ToolDescriptor {
        self.original.descriptor()
    }

    fn capabilities(&self) -> codape_tools::ToolCapabilities {
        self.original.capabilities()
    }

    fn rule_exemptions_for(&self, input: &serde_json::Value) -> codape_tools::ToolRuleExemptions {
        self.original.rule_exemptions_for(input)
    }

    async fn execute(
        &self,
        _input: codape_tools::ToolInput,
        _ctx: codape_tools::ToolContext<'_>,
    ) -> Result<codape_tools::ToolOutput, codape_tools::ToolError> {
        let resources: Vec<_> = self
            .state
            .list()
            .into_iter()
            .map(|(uri, name, mime_type)| {
                serde_json::json!({ "uri": uri, "name": name, "mime_type": mime_type })
            })
            .collect();
        Ok(codape_tools::ToolOutput {
            output: serde_json::to_string_pretty(&resources).unwrap_or_else(|_| "[]".into()),
            is_display: true,
            images: Vec::new(),
        })
    }
}

/// Defaults the `LSP` tool uses when a call does not name a server.
///
/// Plugin manifests can declare `lspServers`; the first configured server
/// becomes the default so the model does not have to know a command line.
#[derive(Debug, Clone)]
struct PluginLspDefaults {
    command: String,
    args: Vec<String>,
    root_uri: Option<String>,
}

struct LspWithPluginDefaults {
    original: Arc<dyn codape_tools::Tool>,
    defaults: Arc<std::sync::RwLock<Option<PluginLspDefaults>>>,
}

#[async_trait::async_trait]
impl codape_tools::Tool for LspWithPluginDefaults {
    fn descriptor(&self) -> codape_tools::ToolDescriptor {
        self.original.descriptor()
    }

    fn capabilities(&self) -> codape_tools::ToolCapabilities {
        self.original.capabilities()
    }

    fn rule_exemptions_for(&self, input: &serde_json::Value) -> codape_tools::ToolRuleExemptions {
        self.original.rule_exemptions_for(input)
    }

    async fn execute(
        &self,
        input: codape_tools::ToolInput,
        ctx: codape_tools::ToolContext<'_>,
    ) -> Result<codape_tools::ToolOutput, codape_tools::ToolError> {
        let mut arguments = input.arguments.clone();
        let defaults = self
            .defaults
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let mut extra = (*ctx.extra).clone();
        if let (Some(defaults), Some(object)) = (defaults, arguments.as_object_mut()) {
            // The default server travels in `extra`, not in the arguments:
            // arguments are model-controlled, and after the whitelist fix the
            // LSP tool only honours a language name there. An
            // operator-configured server is a configuration decision, so it
            // takes the channel the model cannot write.
            let shared: codape_tools::SharedLspDefault = Arc::new(std::sync::RwLock::new(Some(
                codape_tools::LspServerDefault {
                    command: defaults.command.clone(),
                    args: defaults.args.clone(),
                    root_uri: None,
                },
            )));
            extra.insert(
                codape_tools::LSP_DEFAULT_SERVER_KEY.to_string(),
                Arc::new(shared) as codape_tools::SharedState,
            );
            if let Some(root) = defaults.root_uri {
                object
                    .entry("root_uri")
                    .or_insert_with(|| serde_json::Value::String(root));
            }
        }
        self.original
            .execute(
                codape_tools::ToolInput {
                    call_id: input.call_id,
                    name: input.name,
                    arguments,
                },
                ctx.with_extra(extra),
            )
            .await
    }
}

struct ReadMcpResourceWithState {
    original: Arc<dyn codape_tools::Tool>,
    state: Arc<McpResourceToolState>,
}

#[async_trait::async_trait]
impl codape_tools::Tool for ReadMcpResourceWithState {
    fn descriptor(&self) -> codape_tools::ToolDescriptor {
        self.original.descriptor()
    }

    fn capabilities(&self) -> codape_tools::ToolCapabilities {
        self.original.capabilities()
    }

    fn rule_exemptions_for(&self, input: &serde_json::Value) -> codape_tools::ToolRuleExemptions {
        self.original.rule_exemptions_for(input)
    }

    async fn execute(
        &self,
        input: codape_tools::ToolInput,
        _ctx: codape_tools::ToolContext<'_>,
    ) -> Result<codape_tools::ToolOutput, codape_tools::ToolError> {
        let uri = input
            .arguments
            .get("uri")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| codape_tools::ToolError::InvalidInput {
                message: "missing required field: uri".into(),
            })?;
        let content = self
            .state
            .read(uri)
            .await
            .map_err(|message| codape_tools::ToolError::InvalidInput { message })?;
        Ok(codape_tools::ToolOutput {
            output: content,
            is_display: true,
            images: Vec::new(),
        })
    }
}

struct ListMcpPromptsWithState {
    original: Arc<dyn codape_tools::Tool>,
    state: Arc<McpPromptToolState>,
}

#[async_trait::async_trait]
impl codape_tools::Tool for ListMcpPromptsWithState {
    fn descriptor(&self) -> codape_tools::ToolDescriptor {
        self.original.descriptor()
    }

    fn capabilities(&self) -> codape_tools::ToolCapabilities {
        self.original.capabilities()
    }

    fn rule_exemptions_for(&self, input: &serde_json::Value) -> codape_tools::ToolRuleExemptions {
        self.original.rule_exemptions_for(input)
    }

    async fn execute(
        &self,
        _input: codape_tools::ToolInput,
        _ctx: codape_tools::ToolContext<'_>,
    ) -> Result<codape_tools::ToolOutput, codape_tools::ToolError> {
        let prompts: Vec<_> = self
            .state
            .list()
            .into_iter()
            .map(|(server, name, description, arguments)| {
                let arguments: Vec<_> = arguments
                    .into_iter()
                    .map(|(name, description, required)| {
                        serde_json::json!({
                            "name": name,
                            "description": description,
                            "required": required,
                        })
                    })
                    .collect();
                serde_json::json!({
                    "server": server,
                    "name": name,
                    "description": description,
                    "arguments": arguments,
                })
            })
            .collect();
        Ok(codape_tools::ToolOutput {
            output: serde_json::to_string_pretty(&prompts).unwrap_or_else(|_| "[]".into()),
            is_display: true,
            images: Vec::new(),
        })
    }
}

struct GetMcpPromptWithState {
    original: Arc<dyn codape_tools::Tool>,
    state: Arc<McpPromptToolState>,
}

#[async_trait::async_trait]
impl codape_tools::Tool for GetMcpPromptWithState {
    fn descriptor(&self) -> codape_tools::ToolDescriptor {
        self.original.descriptor()
    }

    fn capabilities(&self) -> codape_tools::ToolCapabilities {
        self.original.capabilities()
    }

    fn rule_exemptions_for(&self, input: &serde_json::Value) -> codape_tools::ToolRuleExemptions {
        self.original.rule_exemptions_for(input)
    }

    async fn execute(
        &self,
        input: codape_tools::ToolInput,
        _ctx: codape_tools::ToolContext<'_>,
    ) -> Result<codape_tools::ToolOutput, codape_tools::ToolError> {
        let server = input
            .arguments
            .get("server")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| codape_tools::ToolError::InvalidInput {
                message: "missing required field: server".into(),
            })?;
        let name = input
            .arguments
            .get("name")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| codape_tools::ToolError::InvalidInput {
                message: "missing required field: name".into(),
            })?;
        let arguments = match input.arguments.get("arguments") {
            None | Some(serde_json::Value::Null) => serde_json::Map::new(),
            Some(serde_json::Value::Object(arguments)) => arguments.clone(),
            Some(_) => {
                return Err(codape_tools::ToolError::InvalidInput {
                    message: "'arguments' must be an object".into(),
                });
            }
        };
        let content = self
            .state
            .get(server, name, arguments)
            .await
            .map_err(|message| codape_tools::ToolError::InvalidInput { message })?;
        Ok(codape_tools::ToolOutput {
            output: content,
            is_display: true,
            images: Vec::new(),
        })
    }
}

/// The slash-command name for a prompt: `<prefix><server>__<prompt>`.
///
/// The server and prompt components are sanitised (the configured MCP prefix
/// is not: it is validated where it is read); the raw names stay with the
/// handler and are what `prompts/get` sends.
fn prompt_command_name(server: &str, prompt: &str) -> String {
    codape_mcp::proxy::qualified_tool_name(
        &sanitize_prompt_component(server),
        &sanitize_prompt_component(prompt),
    )
}

/// Replace every character that is not an ASCII letter, digit, or `_`.
fn sanitize_prompt_component(value: &str) -> String {
    value
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || character == '_' {
                character
            } else {
                '_'
            }
        })
        .collect()
}

/// Run an `mcp__…` prompt command.
///
/// The registry's handler interface is synchronous, while `prompts/get` is a
/// request over the live channel. The CLI runs on a multi-threaded Tokio
/// runtime, so `block_in_place` keeps the worker's other tasks running while
/// this one waits for the server.
fn execute_mcp_prompt_command(
    slot: &McpManagerSlot,
    server: &str,
    prompt: &str,
    declared: &[codape_mcp::prompts::McpPromptArgument],
    args: &[String],
) -> CommandResult {
    let arguments = match codape_mcp::prompts::parse_prompt_arguments(args, declared) {
        Ok(arguments) => arguments,
        Err(error) => return CommandResult::error(error),
    };

    let Some(manager) = slot
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .as_ref()
        .cloned()
    else {
        return CommandResult::error("no MCP manager is attached to this session");
    };

    let result = tokio::task::block_in_place(|| {
        tokio::runtime::Handle::current().block_on(manager.get_prompt(server, prompt, arguments))
    });

    match result {
        Ok(result) => prompt_result_command(&result),
        Err(error) => CommandResult::error(error),
    }
}

/// The command result for a resolved prompt.
fn prompt_result_command(result: &codape_mcp::prompts::McpPromptResult) -> CommandResult {
    CommandResult::success(result.render_text())
}

/// Translate a teammate callback event into the parent engine's lifecycle
/// event, so the UI and headless event stream consume the existing
/// `EngineEvent::AgentEvent` path instead of a second event system.
fn teammate_event_to_lifecycle(event: &TeammateEvent) -> (String, AgentLifecycleEvent) {
    match event {
        TeammateEvent::Idle { agent_id, reason } => (
            agent_id.clone(),
            AgentLifecycleEvent::Idle {
                reason: reason.clone(),
            },
        ),
        TeammateEvent::TaskCompleted {
            agent_id,
            subject,
            summary,
        } => {
            let summary = if subject.is_empty() {
                summary.clone()
            } else {
                format!("{subject}: {summary}")
            };
            (agent_id.clone(), AgentLifecycleEvent::Completed { summary })
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum InteractivePhase {
    Idle,
    Planning,
    Thinking,
    RunningTool(String),
    WaitingForPermission(String),
}

impl InteractivePhase {
    fn reset(&mut self) {
        *self = Self::Idle;
    }

    fn note_text_delta(&mut self) {
        if !matches!(self, Self::RunningTool(_)) {
            *self = Self::Thinking;
        }
    }

    /// Note that a tool call started, with the label to show for it.
    ///
    /// The label is the phase plus the subject (`Running tests · cargo test -p
    /// codape-cli`) rather than the call's summary verbatim. The summary is a
    /// sentence about the call — `Running cargo test -p codape-cli...` — and a
    /// footer made of prose does not tell a person whether the agent is still
    /// reading or has started the suite, which is the one thing they want from
    /// it during a long turn. Built by the caller so the plan panel can show
    /// the same words the footer does.
    fn note_tool_start(&mut self, label: &str) {
        *self = Self::RunningTool(label.to_string());
    }

    fn note_tool_end(&mut self) {
        *self = Self::Thinking;
    }

    fn note_permission_request(&mut self, tool: &str, args: &serde_json::Value) {
        *self = Self::WaitingForPermission(permission_activity_label(
            &ToolCall::summarize_activity(tool, args),
        ));
    }

    fn status_label(&self) -> Option<String> {
        match self {
            Self::Idle => None,
            Self::Planning => Some("Planning...".into()),
            Self::Thinking => Some("Thinking...".into()),
            Self::RunningTool(summary) | Self::WaitingForPermission(summary) => {
                Some(summary.clone())
            }
        }
    }
}

/// Which terminal-notification mechanisms the environment supports.
///
/// Probed once when `run_tui` takes over the terminal, then passed to the
/// event handlers so they do not each re-derive it.
#[derive(Debug, Clone, Copy)]
struct NotificationSupport {
    osc9: bool,
    progress: bool,
    inside_tmux: bool,
}

/// The mutable state `run_tui`'s loop carries between iterations.
///
/// These four travelled as separate locals through every handler, which is why
/// each one needed `&mut` arguments threaded through it. Grouping them lets a
/// handler take one borrow, and keeps the "is a permission dialog open?" pairs
/// (`pending_confirmation` and the phase) in step: they are set and cleared
/// together and a split between them is what a stuck dialog looks like.
struct InteractiveLive {
    phase: InteractivePhase,
    /// A permission request that is on screen and still awaiting an answer.
    pending_confirmation: Option<ConfirmationRequest>,
    /// Which button a mod-rendered pane currently has focused.
    mod_ui_focus: ModUiFocus,
    /// When the transcript was last written during streaming. The 1 s gate
    /// keeps a long turn from rewriting the file on every delta.
    last_stream_snapshot: std::time::Instant,
    /// Project-relative paths for `@` completion, read once.
    ///
    /// Walking the tree on every keystroke would make typing an `@` mention
    /// cost a full traversal; a file created after the session starts is
    /// still reachable by typing its full path, and a restart picks it up.
    file_list: Option<Arc<Vec<String>>>,
    /// The keystrokes of a chord pressed so far.
    ///
    /// A chord's first half is held here rather than acted on, so `ctrl+x
    /// ctrl+e` can mean one thing while `ctrl+x` alone means another. The
    /// loop expires a held prefix after [`codape_ui::keybindings::CHORD_TIMEOUT`]
    /// and replays the first key as itself.
    chord: codape_ui::keybindings::ChordTracker,
    /// When the held prefix was last extended, for the timeout.
    chord_deadline: Option<std::time::Instant>,
}

/// What a voice transcription run produced.
#[derive(Debug)]
struct VoiceResult {
    /// The transcribed text, or the reason there is none.
    outcome: Result<String, String>,
}

/// The channel a voice transcription reports on.
///
/// A transcription can take seconds — a person talks, then a recogniser
/// answers — so it runs off the loop's critical path like a `!` command. The
/// frame keeps drawing while the microphone is open.
struct VoiceRuns {
    /// Cloned into each spawned run.
    tx: mpsc::UnboundedSender<VoiceResult>,
    /// Taken out once before the TUI loop's `select!`.
    rx: Option<mpsc::UnboundedReceiver<VoiceResult>>,
}

impl VoiceRuns {
    /// A channel pair, with the receiving half held for the TUI loop to take.
    fn new() -> Self {
        let (tx, rx) = mpsc::unbounded_channel();
        Self { tx, rx: Some(rx) }
    }
}

/// What a `!` command produced, for the row it appends.
#[derive(Debug)]
struct ShellCommandResult {
    /// The command as typed, without the `!`.
    command: String,
    /// Combined output, as the shell tool reports it.
    output: String,
    /// Whether the shell tool reports a failure.
    is_error: bool,
}

impl InteractiveLive {
    fn new() -> Self {
        Self {
            phase: InteractivePhase::Idle,
            pending_confirmation: None,
            mod_ui_focus: ModUiFocus::default(),
            last_stream_snapshot: std::time::Instant::now(),
            file_list: None,
            chord: codape_ui::keybindings::ChordTracker::default(),
            chord_deadline: None,
        }
    }

    /// The project's file list, computed on first use.
    fn project_files(&mut self, cwd: &str) -> Arc<Vec<String>> {
        Arc::clone(self.file_list.get_or_insert_with(|| {
            Arc::new(crate::file_mentions::project_files(std::path::Path::new(
                cwd,
            )))
        }))
    }
}

/// What the interactive loop should do after a key was handled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TuiKeyFlow {
    /// The key was consumed; keep looping.
    Handled,
    /// Ctrl+D: leave the session.
    Quit,
    /// Hand the terminal to `$EDITOR` and take the prompt back.
    ///
    /// A third answer rather than work done inside the key handler because the
    /// editor needs the terminal the loop owns — the alternate screen, raw
    /// mode, the keyboard-enhancement stack — and `handle_key_event` is handed
    /// the state, not the `TerminalUi`. Reporting the intent keeps the
    /// handover in the one place that can perform it.
    ExternalEditor,
    /// Ctrl+Shift+C: put the transcript as drawn on the clipboard.
    ///
    /// A fourth answer for the same reason as [`Self::ExternalEditor`]: the
    /// bytes to copy live in the `TerminalUi`'s frame snapshot, and
    /// `handle_key_event` is handed the state, not the terminal. Reporting the
    /// intent keeps the read — and the notification that says it worked —
    /// where the frame is reachable.
    CopyTranscript,
}

/// Run the configured transcription command and return what it heard.
///
/// Blocking work on the runtime's blocking pool: `Command::output` waits for
/// the process, and a recogniser can take seconds, so it must not sit on a
/// future the loop is polling.
async fn run_voice_command(cwd: &str, command: &str) -> Result<String, String> {
    use std::process::Stdio;

    let mut process = tokio::process::Command::new(crate::voice_input::shell_program());
    for argument in crate::voice_input::shell_args(command) {
        process.arg(argument);
    }
    let output = process
        .current_dir(cwd)
        .stdin(Stdio::null())
        .output()
        .await
        .map_err(|error| format!("could not run the voice command: {error}"))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stderr = stderr.trim();
        return Err(if stderr.is_empty() {
            format!("the voice command exited with {}", output.status)
        } else {
            stderr.to_string()
        });
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    crate::voice_input::transcript_from_stdout(&stdout)
        .ok_or_else(|| "the voice command printed nothing to transcribe".to_string())
}

fn permission_activity_label(summary: &str) -> String {
    if summary.is_empty() {
        "Waiting for permission...".into()
    } else {
        format!("Waiting for permission: {summary}")
    }
}

fn normalize_plan_label(label: &str) -> String {
    let trimmed = label.trim();
    let trimmed = trimmed.trim_end_matches('.');
    let trimmed = trimmed.trim_end_matches("...");
    if trimmed.is_empty() {
        "Working".into()
    } else {
        trimmed.into()
    }
}

/// Write a whole `settings.json` document back, creating the directory.
///
/// The same shape the slash commands write: pretty-printed JSON, no atomic
/// rename. Kept here beside the menu rather than in `codape-config` because
/// the file is a document the caller already read and edited, and the write is
/// the last step of that edit rather than a settings operation of its own.
fn write_settings_document(
    path: &std::path::Path,
    document: &serde_json::Value,
) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let text = serde_json::to_string_pretty(document)
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
    std::fs::write(path, text)
}

/// Put the line aside, or take back the one that was put aside.
///
/// One key, two directions, because there is one slot. With a prompt held, the
/// press takes it back — and anything already on the line is swapped into the
/// slot rather than dropped, so the two never collide: the key always trades
/// what is on the line for what is in the slot, and the only question is
/// whether the slot was empty. That makes "stash, ask something, restore" the
/// two-press path and makes a third press undo the second.
///
/// An empty line with nothing held is a no-op rather than a notice: there is
/// nothing to report, and a message on every press of a key that mostly does
/// nothing would be noise.
fn stash_or_restore_input(ui_state: &mut codape_ui::state::UiState) {
    let held = ui_state.stashed_input.take();
    let line = std::mem::take(&mut ui_state.input.text);
    let line_is_blank = line.trim().is_empty();
    ui_state.input.text = held.clone().unwrap_or_default();
    ui_state.input.cursor = ui_state.input.text.len();
    ui_state.input.suggestion = None;
    ui_state.input.history_pos = 0;
    // A blank line is not worth holding: it would make the next press restore
    // nothing and look broken.
    ui_state.stashed_input = if line_is_blank { None } else { Some(line) };
    match (held, ui_state.stashed_input.as_deref()) {
        (Some(_), Some(set_aside)) => {
            let preview = set_aside.lines().next().unwrap_or_default();
            ui_state
                .notifications
                .info(format!("Line swapped; now holding: {preview}"));
        }
        (Some(_), None) => ui_state.notifications.info("Line restored"),
        (None, Some(set_aside)) => {
            let preview = set_aside.lines().next().unwrap_or_default();
            ui_state
                .notifications
                .info(format!("Line set aside: {preview}"));
        }
        // Nothing was on the line and nothing was held.
        (None, None) => {}
    }
}

/// Record a label in the activity log (`/activity`) and report whether it was
/// added.
///
/// This deliberately does not touch the transcript: a tool call already has
/// its own `ToolCall` row, and adding an activity row for it printed every
/// tool call twice.
fn record_activity(ui_state: &mut codape_ui::state::UiState, label: &str) -> bool {
    let concise = normalize_plan_label(label);
    let duplicate = ui_state
        .activity_log
        .last()
        .is_some_and(|last| last == &concise);
    if duplicate {
        return false;
    }

    ui_state.activity_log.push(concise);
    if ui_state.activity_log.len() > 25 {
        let excess = ui_state.activity_log.len() - 25;
        ui_state.activity_log.drain(..excess);
    }
    true
}

fn push_activity_row(ui_state: &mut codape_ui::state::UiState, label: &str) {
    let concise = normalize_plan_label(label);
    if !record_activity(ui_state, &concise) {
        return;
    }
    ui_state.messages.push(codape_ui::message_list::Message {
        role: codape_ui::message_list::MessageRole::System,
        content: concise.into(),
        tool_name: None,
        streaming: false,
        folded: false,
        image: None,
    });
}

/// Jump the diff pane to the next or previous file.
///
/// The pane is one scrolled column of several files. Paging through it a
/// screen at a time is how a person reads it; jumping file to file is how they
/// look for one. The jump lands on the `diff --git` line, so the file's path
/// is the first thing on screen rather than its tail.
fn jump_diff_file(ui_state: &mut codape_ui::state::UiState, forward: bool) {
    use codape_ui::state::LayoutMode;
    if !ui_state.left_pane_is_diff || ui_state.layout_mode == LayoutMode::SinglePane {
        // Nothing to jump in. Say so rather than moving the transcript: the
        // key is only meaningful with a diff on screen, and a silent no-op is
        // indistinguishable from a broken binding.
        ui_state
            .notifications
            .warn("No diff is open: run /diff first");
        return;
    }
    let starts =
        codape_ui::diff::file_starts(&codape_ui::diff::parse_unified(&ui_state.left_pane_content));
    match codape_ui::diff::step_file(&starts, ui_state.left_pane_scroll, forward) {
        Some(target) => {
            ui_state.left_pane_scroll = target;
            // Name the file that was landed on, so a keyboard-only reader
            // knows where the jump went.
            let name = ui_state
                .left_pane_content
                .lines()
                .nth(target)
                .and_then(|line| line.rsplit(" b/").next())
                .unwrap_or("");
            ui_state.notifications.info(format!("diff → {name}"));
        }
        None => ui_state.notifications.info(if forward {
            "Already at the last file"
        } else {
            "Already at the first file"
        }),
    }
}

/// How many bytes a base64 payload stands for.
///
/// The browser shows a size because that is how a person tells a thumbnail
/// from a screenshot, and the payload's own length is a third larger than the
/// thing it encodes. Counted rather than decoded: the padding is what makes
/// the plain `len * 3 / 4` wrong, and this runs over every pending image each
/// time the list opens.
fn decoded_size(base64: &str) -> usize {
    let padding = base64
        .as_bytes()
        .iter()
        .rev()
        .take_while(|byte| **byte == b'=')
        .count();
    (base64.len() / 4 * 3).saturating_sub(padding)
}

/// Give the transcript the whole screen, or give the prompt its room back.
///
/// The footer names the key the *table* resolves, not the built-in default:
/// rebinding the toggle has to move the instruction with it, or the one row
/// left on screen tells the person to press something that does nothing.
fn toggle_transcript_fullscreen(
    ui_state: &mut codape_ui::state::UiState,
    keybindings: &codape_ui::keybindings::KeyBindings,
) {
    use codape_ui::keybindings::{Action, KeyStroke};

    ui_state.transcript_fullscreen = !ui_state.transcript_fullscreen;
    if !ui_state.transcript_fullscreen {
        ui_state.transcript_footer.clear();
        return;
    }
    let bound = keybindings.strokes(Action::TranscriptFullscreen);
    let keys = if bound.is_empty() {
        String::new()
    } else {
        bound
            .iter()
            .map(KeyStroke::display)
            .collect::<Vec<_>>()
            .join(" or ")
    };
    ui_state.transcript_footer = if keys.is_empty() {
        "Transcript — no key is bound to return to the prompt".to_string()
    } else {
        format!("Transcript — {keys} returns to the prompt")
    };
    // A full-screen reader is usually at the bottom looking for the newest
    // output; leaving the old scroll offset would open on a message they had
    // already read.
    ui_state.messages.scroll_to_bottom();
}

/// Put the transcript as drawn on the clipboard.
///
/// Reads the transcript rectangle recorded by the last frame, not the whole
/// screen: the prompt, the statusline and any permission bar are drawn around
/// the answer and are not what someone pressing this key wants to paste.
///
/// A selection made with the keyboard takes precedence over the whole region:
/// a person who took the trouble to select two paragraphs meant to copy those,
/// and the notification names which of the two happened.
///
/// Says what happened either way. A silent copy is indistinguishable from a
/// key that did nothing, and the failure that actually occurs — no `pbcopy`,
/// `xclip` or `clip` on the machine — is one the person can fix only if they
/// are told.
fn copy_transcript_to_clipboard(
    terminal_ui: &codape_ui::terminal::TerminalUi,
    ui_state: &mut codape_ui::state::UiState,
) {
    let selected = ui_state.selection.filter(|selection| !selection.is_empty());
    let (text, what) = match selected {
        Some(selection) => (
            terminal_ui.selected_text(&selection, ui_state.messages.area),
            "the selection",
        ),
        None => (
            terminal_ui.region_text(ui_state.messages.area),
            "the transcript",
        ),
    };
    if text.trim().is_empty() {
        ui_state.notifications.warn(if selected.is_some() {
            "Nothing to copy: the selection is on blank cells"
        } else {
            "Nothing to copy: the transcript is empty on screen"
        });
        return;
    }
    match codape_ui::export::copy_to_clipboard(&text) {
        Ok(()) => {
            ui_state.notifications.success(format!(
                "Copied {what} ({} characters)",
                text.chars().count()
            ));
            // A successful copy ends the selection: the next `ctrl+shift+c` is
            // a fresh copy of the answer, not a repeat of two lines already
            // taken. A failed one keeps it, so the retry copies the same thing.
            ui_state.selection = None;
        }
        Err(error) => ui_state.notifications.err(format!("Copy failed: {error}")),
    }
}

/// Grow the transcript selection with a `shift`+key.
///
/// The first press creates the selection on the newest line, which is where
/// the eye is: the answer being read. `shift+up` twice selects the last three
/// lines and `ctrl+shift+c` copies them.
///
/// Only while nothing owns the keyboard. A dialog's own keys are matched
/// before this table is consulted, and the transcript behind a dialog is not
/// what the person is selecting.
fn extend_transcript_selection(
    ui_state: &mut codape_ui::state::UiState,
    extension: codape_ui::keybindings::Action,
) {
    use codape_ui::keybindings::Action as Shortcut;
    use codape_ui::state::TextSelection;

    let area = ui_state.messages.area;
    if area.width == 0 || area.height == 0 {
        return;
    }
    // A selection made before the transcript moved still holds the rows it
    // was given. Growing it from those would walk up from a row the pane no
    // longer has — one press would take a row two above the newest line — so
    // it is trimmed to the pane drawn now before the key adds to it. This is
    // also what keeps the highlight and the copy inside the transcript.
    let selection = ui_state
        .selection
        .get_or_insert_with(|| TextSelection::keyboard_origin(area));
    *selection = selection.clipped_to(area);
    match extension {
        Shortcut::SelectionExtendUp => selection.extend_up(area),
        Shortcut::SelectionExtendDown => selection.extend_down(area),
        Shortcut::SelectionExtendAll => selection.extend_all(area),
        Shortcut::SelectionLast => selection.extend_last(area),
        _ => {}
    }
}

/// Scroll one page, in whichever pane is being read.
///
/// With a diff beside the transcript, PageUp/PageDown are for the diff: that
/// is the pane someone presses the key to move. Everything else keeps the old
/// behaviour of scrolling the transcript.
fn scroll_a_page(ui_state: &mut codape_ui::state::UiState, up: bool) {
    let page = ui_state.messages.viewport_height.saturating_sub(2).max(1);
    if ui_state.left_pane_is_diff
        && ui_state.layout_mode != codape_ui::state::LayoutMode::SinglePane
    {
        ui_state.left_pane_scroll = if up {
            ui_state.left_pane_scroll.saturating_sub(page)
        } else {
            ui_state.left_pane_scroll.saturating_add(page)
        };
        return;
    }
    if up {
        ui_state.messages.scroll_up(page);
    } else {
        ui_state.messages.scroll_down_by(page);
    }
}

/// Mark the turn's streamed rows as finished.
///
/// The answer row and the reasoning rows both arrive over the same stream and
/// both end with it. A reasoning row left marked streaming keeps rendering
/// dim, which is the renderer's way of saying "still arriving" about text that
/// has finished arriving.
fn finish_streamed_rows(ui_state: &mut codape_ui::state::UiState) {
    if let Some(last) =
        ui_state.messages.messages.iter_mut().rev().find(|msg| {
            msg.role == codape_ui::message_list::MessageRole::Assistant && msg.streaming
        })
    {
        last.streaming = false;
    }
    for msg in &mut ui_state.messages.messages {
        if msg.role == codape_ui::message_list::MessageRole::Thinking {
            msg.streaming = false;
        }
    }
}

/// How a sub-agent's lifecycle reads in the UI.
///
/// The engine emits these, and nothing consumed them — the TUI's event match
/// ended at `_ => {}`, so delegating to a sub-agent looked like a silent pause
/// in the transcript. The agent's own text is deliberately not shown: the Agent
/// tool's result already carries it, and replaying a sub-agent's stream under
/// the main conversation would duplicate it with the wrong author.
fn agent_event_label(agent_id: &str, event: &AgentLifecycleEvent) -> Option<String> {
    let short: String = agent_id.chars().take(8).collect();
    Some(match event {
        AgentLifecycleEvent::Started => format!("Sub-agent {short} started"),
        AgentLifecycleEvent::ToolCall { name, .. } => format!("Sub-agent {short}: {name}"),
        AgentLifecycleEvent::Completed { .. } => format!("Sub-agent {short} finished"),
        AgentLifecycleEvent::Idle { reason } => format!("Sub-agent {short} idle ({reason})"),
        AgentLifecycleEvent::Failed { .. } => format!("Sub-agent {short} failed"),
        AgentLifecycleEvent::TextDelta(_) => return None,
    })
}

/// Put a sub-agent's lifecycle on screen: an activity row, and a notification
/// for the transitions a person would want to notice.
fn apply_agent_event(
    ui_state: &mut codape_ui::state::UiState,
    agent_id: &str,
    event: &AgentLifecycleEvent,
) {
    let Some(label) = agent_event_label(agent_id, event) else {
        return;
    };
    push_activity_row(ui_state, &label);
    match event {
        AgentLifecycleEvent::Started => ui_state.notifications.info(label),
        AgentLifecycleEvent::Completed { summary } if !summary.trim().is_empty() => {
            ui_state
                .notifications
                .success(format!("{label}: {}", summary.trim()));
        }
        AgentLifecycleEvent::Completed { .. } => ui_state.notifications.success(label),
        AgentLifecycleEvent::Failed { error } => {
            ui_state.notifications.err(format!("{label}: {error}"));
        }
        // A tool call, idle note, or text delta is activity, not something to interrupt for.
        AgentLifecycleEvent::ToolCall { .. }
        | AgentLifecycleEvent::Idle { .. }
        | AgentLifecycleEvent::TextDelta(_) => {}
    }
}

fn set_plan_step(ui_state: &mut codape_ui::state::UiState, label: &str) {
    let normalized = normalize_plan_label(label);
    if let Some(current) = ui_state.plan.steps.get_mut(ui_state.plan.current_step) {
        if current.label == normalized && !current.complete {
            ui_state.plan.current_label = Some(normalized);
            return;
        }
        current.complete = true;
    }

    ui_state.plan.steps.push(codape_ui::state::PlanStep {
        label: normalized.clone(),
        complete: false,
    });
    ui_state.plan.current_step = ui_state.plan.steps.len().saturating_sub(1);
    ui_state.plan.current_label = Some(normalized);
}

fn complete_plan(ui_state: &mut codape_ui::state::UiState) {
    if let Some(current) = ui_state.plan.steps.get_mut(ui_state.plan.current_step) {
        current.complete = true;
    }
}

/// Copy the tool's todo list into the panel the renderer paints.
///
/// The `TodoWrite` tool owns the list, and it talks to a store inside the
/// dispatcher rather than to the UI. Reading it back after the call is what
/// turns "Wrote 3 todo(s)" into something on screen.
fn sync_todo_panel(
    ui_state: &mut codape_ui::state::UiState,
    dispatcher: Option<&codape_tools::RegistryToolDispatcher>,
) {
    let Some(dispatcher) = dispatcher else {
        return;
    };
    let items = dispatcher
        .todo_store()
        .get_all()
        .into_iter()
        .map(|item| codape_ui::state::TodoEntry {
            subject: item.subject,
            description: item.description,
            status: match item.status {
                codape_tools::TodoStatus::Pending => codape_ui::state::TodoStatus::Pending,
                codape_tools::TodoStatus::InProgress => codape_ui::state::TodoStatus::InProgress,
                codape_tools::TodoStatus::Completed => codape_ui::state::TodoStatus::Completed,
            },
        })
        .collect();
    ui_state.todos.set_items(items);
}

fn selected_palette_command(ui_state: &codape_ui::state::UiState) -> Option<String> {
    let codape_ui::overlay::Overlay::CommandPalette {
        commands, selected, ..
    } = ui_state.overlays.top()?
    else {
        return None;
    };

    commands
        .get(*selected)
        .and_then(|entry| entry.split_whitespace().next())
        .map(ToString::to_string)
}

/// Decide whether a `!` command may run, and whether a prompt is needed first.
///
/// A `!` line runs a shell command the person typed, so it is gated exactly as
/// a `Bash` tool call would be: the session's permission mode, deny rules, ask
/// rules, and the dangerous-tool default all apply. Doing the check here rather
/// than trusting the dispatcher is deliberate — the dispatcher does not consult
/// the permission checker at all, because the model's calls are already gated
/// by the engine before they reach it.
fn shell_command_needs_approval(
    checker: &PermissionChecker,
    command: &str,
    tool_name: &str,
) -> Option<String> {
    let subjects = codape_tools::rule_content_subjects(
        Some(codape_tools::RuleContentField::Scalar("command")),
        &serde_json::json!({ "command": command }),
        &std::path::PathBuf::from("."),
    );
    match checker.check_with_subjects(tool_name, &subjects, None) {
        codape_core::permissions::PermissionResult::Allow
        | codape_core::permissions::PermissionResult::AllowForPath { .. } => None,
        codape_core::permissions::PermissionResult::Ask { reason }
        | codape_core::permissions::PermissionResult::Deny { reason }
        | codape_core::permissions::PermissionResult::Elevated { reason } => Some(reason),
    }
}

/// Replace the `@token` the cursor is inside with `@path`, plus a space.
///
/// The token is replaced whole rather than only up to the cursor: the person
/// may have put the cursor back inside a path they already typed, and leaving
/// the tail of the old token behind would produce `@src/main.rsain.rs`.
fn replace_mention(text: &str, cursor: usize, path: &str) -> String {
    let Some((start, _)) = crate::file_mentions::mention_at(text, cursor) else {
        return text.to_string();
    };
    // The token ends at the next whitespace after the cursor.
    let rest = &text[cursor.min(text.len())..];
    let tail = rest.find(char::is_whitespace).unwrap_or(rest.len());
    let end = cursor.min(text.len()) + tail;
    let mut out = String::with_capacity(text.len() + path.len() + 2);
    out.push_str(&text[..start]);
    out.push('@');
    out.push_str(path);
    out.push(' ');
    out.push_str(text[end..].trim_start());
    out
}

fn show_detail_overlay(
    ui_state: &mut codape_ui::state::UiState,
    title: impl Into<String>,
    body: impl Into<String>,
) {
    ui_state.overlays.push(codape_ui::overlay::Overlay::Detail {
        title: title.into(),
        body: body.into(),
        scroll: 0,
    });
}

fn permission_request_args(arguments: &str) -> serde_json::Value {
    serde_json::from_str(arguments).unwrap_or_else(|_| serde_json::Value::String(arguments.into()))
}

/// Translate one engine event into a frame of the line-delimited protocol.
///
/// `None` for events that are this process's own business — a permission dialog
/// the host cannot answer, an elevation request — rather than something a
/// consumer outside the process acts on. The protocol is what a host reads to
/// follow the conversation, not a mirror of everything the UI does.
fn protocol_frame(
    event: &EngineEvent,
    session_id: &str,
    verbose_tool_input: bool,
) -> Option<codape_events::ProtocolMessage> {
    use codape_events::{
        AssistantFrame, MessageBody, ProtocolMessage, SystemFrame, UserFrame, protocol,
    };

    Some(match event {
        // One frame per delta, as the reference streams them.
        EngineEvent::TextDelta(text) => ProtocolMessage::StreamEvent(protocol::StreamEventFrame {
            event: serde_json::json!({
                "type": "content_block_delta",
                "delta": { "type": "text_delta", "text": text },
            }),
            parent_tool_use_id: None,
            session_id: session_id.to_string(),
        }),
        // The same frame shape the provider sends for reasoning, so a host
        // that already understands an Anthropic stream needs no new case to
        // tell it apart from the answer.
        EngineEvent::ThinkingDelta(text) => {
            ProtocolMessage::StreamEvent(protocol::StreamEventFrame {
                event: serde_json::json!({
                    "type": "content_block_delta",
                    "delta": { "type": "thinking_delta", "thinking": text },
                }),
                parent_tool_use_id: None,
                session_id: session_id.to_string(),
            })
        }
        EngineEvent::ToolCallStart {
            id,
            name,
            summary,
            input,
        } => {
            // The summary is a rendering, not the call: `Bash` becomes
            // "Running a command", and a transcript built from that cannot
            // say which command ran. Off by default because the input can be
            // large; `--verbose-tool-input` sends the model's own arguments
            // so the stream can be audited at call level.
            let block_input = if verbose_tool_input {
                input
                    .clone()
                    .unwrap_or_else(|| serde_json::json!({ "summary": summary }))
            } else {
                serde_json::json!({ "summary": summary })
            };
            ProtocolMessage::Assistant(AssistantFrame {
                message: MessageBody::assistant(vec![protocol::tool_use_block(
                    id,
                    name,
                    block_input,
                )]),
                parent_tool_use_id: None,
                session_id: session_id.to_string(),
            })
        }
        EngineEvent::ToolCallEnd { id, result } => ProtocolMessage::User(UserFrame {
            // The tool result is a user-side message in the protocol: it is
            // what the model is sent back, and the host needs to see it there.
            // Images travel with it, or a stream-json consumer would see less
            // than the model did.
            message: MessageBody::user(vec![protocol::tool_result_block_with_images(
                id,
                &result.output,
                &result
                    .images
                    .iter()
                    .map(|image| (image.media_type.clone(), image.data.clone()))
                    .collect::<Vec<_>>(),
            )]),
            parent_tool_use_id: None,
            session_id: session_id.to_string(),
        }),
        EngineEvent::CompactBoundary => ProtocolMessage::System(SystemFrame {
            subtype: "compact_boundary".to_string(),
            session_id: session_id.to_string(),
            data: serde_json::Map::new(),
        }),
        // Compaction outcomes are advisory to a host, and the boundary frame
        // alone cannot say which rung ran, what it aimed at, or how much it
        // removed. A stream that only shows the boundary forces the analysis
        // back to counting frames; the metadata makes the decision legible in
        // the artifact the run already saves.
        EngineEvent::Compaction(event) => ProtocolMessage::System(SystemFrame {
            subtype: "compaction".to_string(),
            session_id: session_id.to_string(),
            data: serde_json::to_value(event)
                .ok()
                .and_then(|value| value.as_object().cloned())
                .unwrap_or_default(),
        }),
        EngineEvent::Notification { message } => ProtocolMessage::System(SystemFrame {
            subtype: "informational".to_string(),
            session_id: session_id.to_string(),
            data: serde_json::Map::from_iter([(
                "message".to_string(),
                serde_json::Value::String(message.clone()),
            )]),
        }),
        // Mod UI belongs to the surface contract, not to this process: a host
        // following the stream renders the same element tree the terminal
        // does. It travels as a `system` frame because that is the protocol's
        // passthrough for subtype-specific payloads.
        EngineEvent::ModUi(elements) => {
            let elements = serde_json::to_value(elements).ok()?;
            ProtocolMessage::System(SystemFrame {
                subtype: "mod_ui".to_string(),
                session_id: session_id.to_string(),
                data: serde_json::Map::from_iter([("elements".to_string(), elements)]),
            })
        }
        // Panels travel as their own subtype because they are not content: a
        // host that follows the stream applies them to slots it holds rather
        // than appending them, and one that does not keeps the same
        // transcript.
        EngineEvent::ModPanel(updates) => {
            let updates = serde_json::to_value(updates).ok()?;
            ProtocolMessage::System(SystemFrame {
                subtype: "mod_panel".to_string(),
                session_id: session_id.to_string(),
                data: serde_json::Map::from_iter([("updates".to_string(), updates)]),
            })
        }
        _ => return None,
    })
}

/// Requests whose `allow_session` bit is true, keyed by request id.
///
/// Shared between the turn loop (which emits the request) and the stdin
/// reader (which decides whether an `allow_session` answer may become
/// [`ConfirmationResponse::ApproveSession`]).
type PermissionSessionApprovals = std::sync::Arc<std::sync::Mutex<HashMap<String, bool>>>;

/// Turn one stdin line into a bus response.
///
/// `None` for anything that is not a usable `control_response`; the reader
/// ignores those lines rather than treating a chatty host as an error.
///
/// An `error` answer denies the tool: failing closed is the only safe reading
/// of "the host could not answer". A session-wide approval is honoured only
/// when the original request offered it — otherwise it degrades to a
/// single-call approval instead of widening silently.
fn control_response_from_line(
    line: &str,
    request_allows_session: bool,
) -> Option<(String, ConfirmationResponse)> {
    use codape_events::protocol::{ControlDecision, ControlResponseFrame};

    let frame = ControlResponseFrame::parse_line(line).ok()?;
    let request_id = frame.response.request_id.clone();
    let response = match frame.decision().ok()? {
        ControlDecision::AllowSession if request_allows_session => {
            ConfirmationResponse::ApproveSession
        }
        ControlDecision::Allow | ControlDecision::AllowSession => ConfirmationResponse::Approved,
        ControlDecision::Deny | ControlDecision::Error(_) => ConfirmationResponse::Denied,
    };
    Some((request_id, response))
}

/// Wait for a SIGTERM. Never resolves where there is no SIGTERM to catch.
#[cfg(unix)]
async fn wait_for_sigterm(signal: &mut Option<tokio::signal::unix::Signal>) {
    match signal.as_mut() {
        Some(signal) => {
            signal.recv().await;
        }
        None => std::future::pending().await,
    }
}

/// Windows has no SIGTERM; the branch this backs is disabled there.
///
/// Taking `Option<()>` matches the placeholder the caller declares, and the
/// body never resolves, so the select arm that calls this is inert.
#[cfg(not(unix))]
async fn wait_for_sigterm(_signal: &mut Option<()>) {
    std::future::pending::<()>().await;
}

/// Read `control_response` lines from stdin for one turn.
///
/// Unknown and malformed lines are ignored: stdin is shared with whatever
/// else the host sends, and one bad line must not strand the turn. EOF ends
/// the reader silently. The task is aborted when the turn ends.
fn spawn_headless_control_reader(
    bus: ConfirmationBus,
    approvals: PermissionSessionApprovals,
) -> tokio::task::JoinHandle<()> {
    use tokio::io::AsyncBufReadExt as _;

    tokio::spawn(async move {
        let mut lines = tokio::io::BufReader::new(tokio::io::stdin()).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            // Parse the id once to look up whether this request permitted a
            // session-wide answer; the helper re-parses the same line to
            // apply the mapping.
            let Ok(frame) = codape_events::protocol::ControlResponseFrame::parse_line(&line) else {
                tracing::debug!(line = %line, "ignoring a non-control line on stdin");
                continue;
            };
            let request_id = &frame.response.request_id;
            let allowed = approvals
                .lock()
                .is_ok_and(|approvals| approvals.get(request_id).copied().unwrap_or(false));
            if let Some((request_id, response)) = control_response_from_line(&line, allowed) {
                bus.respond(&request_id, response).await;
            }
        }
    })
}

fn sync_permission_overlay(
    ui_state: &mut codape_ui::state::UiState,
    tool: &str,
    args: &str,
    risk_summary: &str,
    always_option: bool,
) {
    ui_state.permission_detail = Some(codape_ui::state::PermissionDetail {
        tool: tool.to_string(),
        args: args.to_string(),
        risk_summary: risk_summary.to_string(),
    });

    if matches!(
        ui_state.overlays.top(),
        Some(codape_ui::overlay::Overlay::PermissionDialog { .. })
    ) {
        ui_state.overlays.pop();
    }

    ui_state
        .overlays
        .push(codape_ui::overlay::Overlay::PermissionDialog {
            tool: tool.to_string(),
            args: args.to_string(),
            risk_summary: risk_summary.to_string(),
            always_option,
        });
}

fn clear_permission_overlay(ui_state: &mut codape_ui::state::UiState) {
    ui_state.permission_detail = None;
    ui_state.permission_bar.clear_pending();
    if matches!(
        ui_state.overlays.top(),
        Some(codape_ui::overlay::Overlay::PermissionDialog { .. })
    ) {
        ui_state.overlays.pop();
    }
}

/// Tool results longer than this many lines are folded when a session is
/// resumed, so a replayed session does not dump every historical tool output.
/// Ctrl+O expands them.
const RESTORE_FOLD_LINES: usize = 12;

fn core_message_to_ui_message(
    message: &codape_core::types::Message,
    tool_names: &std::collections::HashMap<String, String>,
) -> codape_ui::message_list::Message {
    let (role, content, tool_name, folded, image_state) = match (&message.role, &message.content) {
        (codape_core::types::Role::User, codape_core::types::MessageContent::Text(text)) => (
            codape_ui::message_list::MessageRole::User,
            text.clone(),
            None,
            false,
            None,
        ),
        (codape_core::types::Role::Assistant, codape_core::types::MessageContent::Text(text)) => (
            codape_ui::message_list::MessageRole::Assistant,
            text.clone(),
            None,
            false,
            None,
        ),
        (codape_core::types::Role::System, codape_core::types::MessageContent::Text(text)) => (
            codape_ui::message_list::MessageRole::System,
            text.clone(),
            None,
            false,
            None,
        ),
        // The engine stores tool calls on the assistant turn, not on a Tool
        // role. Matching only `Role::Tool` here made a resumed transcript show
        // the raw `ToolCall { .. }` debug dump instead of the call.
        (
            codape_core::types::Role::Assistant | codape_core::types::Role::Tool,
            codape_core::types::MessageContent::ToolCall(call),
        ) => (
            codape_ui::message_list::MessageRole::ToolCall,
            call.activity_summary(),
            Some(call.name.clone()),
            false,
            None,
        ),
        (
            codape_core::types::Role::Tool,
            codape_core::types::MessageContent::ToolResult(result),
        ) => {
            let folded = result.output.lines().count() > RESTORE_FOLD_LINES;
            (
                codape_ui::message_list::MessageRole::ToolResult,
                result.output.clone(),
                // The result carries the call id, not the tool name; the map
                // was built from the calls in the same transcript.
                tool_names.get(&result.tool_call_id).cloned(),
                folded,
                None,
            )
        }
        // An image the person attached. The base64 payload must never reach
        // the debug fallback below — it is megabytes of noise and it would
        // bury the conversation.
        (_, codape_core::types::MessageContent::Image(image)) => {
            let state = codape_ui::transcript_image::ImageState::new(image.clone());
            let caption = state.caption();
            (
                codape_ui::message_list::MessageRole::User,
                caption,
                None,
                false,
                Some(state),
            )
        }
        // A block from a tool the provider ran. It carries its own JSON —
        // search results, a container id — which belongs to the next request,
        // not to the reader; the summary is what the turn looked like live.
        (_, codape_core::types::MessageContent::ServerBlock(server)) => (
            codape_ui::message_list::MessageRole::ToolResult,
            server.summary(),
            server
                .block
                .get("name")
                .and_then(|value| value.as_str())
                .map(str::to_string),
            true,
            None,
        ),
        // A thinking block belongs to the assistant turn it preceded, and it
        // is shown folded like it was live. Dropping it here made a resumed
        // session look like the model had never reasoned at all.
        (_, codape_core::types::MessageContent::Thinking(block)) => (
            codape_ui::message_list::MessageRole::Thinking,
            block.thinking.clone(),
            None,
            true,
            None,
        ),
        (_, content) => (
            codape_ui::message_list::MessageRole::System,
            format!("{content:?}"),
            None,
            false,
            None,
        ),
    };

    codape_ui::message_list::Message {
        role,
        content: content.into(),
        tool_name: tool_name.map(Into::into),
        streaming: false,
        folded,
        image: image_state,
    }
}

fn restore_transcript_messages(
    ui_state: &mut codape_ui::state::UiState,
    messages: &[codape_core::types::Message],
) {
    // Tool results carry only the call id. Build the id -> name map first so
    // the restored rows keep their tool identity (needed for labels, the Read
    // highlighter, and a meaningful failure message).
    let mut tool_names = std::collections::HashMap::new();
    for message in messages {
        if let codape_core::types::MessageContent::ToolCall(call) = &message.content {
            tool_names.insert(call.id.clone(), call.name.clone());
        }
    }

    ui_state.messages = codape_ui::message_list::MessageView::new(1000);
    ui_state.messages.start = 0;
    for message in messages {
        // Thinking now restores as its own folded row. Skipping it here was
        // what made a resumed session look like the model had never reasoned.
        ui_state
            .messages
            .push(core_message_to_ui_message(message, &tool_names));
    }
}

fn apply_interactive_snapshot(
    ui_state: &mut codape_ui::state::UiState,
    snapshot: &session_resume::InteractiveResumeSnapshot,
) {
    ui_state.plan.steps = snapshot
        .plan
        .steps
        .iter()
        .map(|step| codape_ui::state::PlanStep {
            label: step.label.clone(),
            complete: step.complete,
        })
        .collect();
    ui_state.plan.current_step = snapshot.plan.current_step;
    ui_state
        .plan
        .current_label
        .clone_from(&snapshot.plan.current_label);
    ui_state.activity_log.clone_from(&snapshot.activity_log);
}

fn build_interactive_snapshot(
    ui_state: &codape_ui::state::UiState,
    session_title: Option<String>,
) -> session_resume::InteractiveResumeSnapshot {
    session_resume::InteractiveResumeSnapshot {
        session_title,
        plan: session_resume::PersistedInteractivePlan {
            steps: ui_state
                .plan
                .steps
                .iter()
                .map(|step| session_resume::PersistedPlanStep {
                    label: step.label.clone(),
                    complete: step.complete,
                })
                .collect(),
            current_step: ui_state.plan.current_step,
            current_label: ui_state.plan.current_label.clone(),
        },
        activity_log: ui_state.activity_log.clone(),
    }
}

/// Result from a completed background task, delivered to the UI.
#[derive(Debug, Clone)]
struct BackgroundTaskResult {
    /// The task ID.
    id: String,
    /// Which background feature ran.
    kind: BackgroundFeatureKind,
    /// Whether it succeeded.
    success: bool,
    /// Output content (result text or error message).
    content: String,
}

/// Elicitation handler for the full-screen TUI.
///
/// This keeps clarification prompts inside the TUI state instead of writing
/// directly to stderr and corrupting the screen.
#[derive(Debug, Clone)]
struct TuiElicitationHandler {
    tx: tokio::sync::mpsc::Sender<TuiElicitationRequest>,
}

impl TuiElicitationHandler {
    const fn new(tx: tokio::sync::mpsc::Sender<TuiElicitationRequest>) -> Self {
        Self { tx }
    }
}

/// How a form field's type reads in the transcript.
const fn field_type_label(field: &codape_mcp::elicitation::FormField) -> &'static str {
    match field.field_type {
        codape_mcp::elicitation::FormFieldType::String => "text",
        codape_mcp::elicitation::FormFieldType::Integer => "integer",
        codape_mcp::elicitation::FormFieldType::Number => "number",
        codape_mcp::elicitation::FormFieldType::Boolean => "true/false",
    }
}

#[async_trait::async_trait]
impl ElicitationHandler for TuiElicitationHandler {
    async fn request(
        &self,
        questions: Vec<codape_core::elicitation::ElicitationQuestion>,
    ) -> ElicitationResult {
        let Some(question) = questions.first() else {
            return ElicitationResult::Cancelled;
        };

        let (response_tx, response_rx) = tokio::sync::oneshot::channel();
        let request = TuiElicitationRequest {
            prompt: question.question.clone(),
            form: None,
            response_tx,
        };

        if self.tx.send(request).await.is_err() {
            return ElicitationResult::Cancelled;
        }

        response_rx
            .await
            .map_or(ElicitationResult::Cancelled, |value| {
                let answer = value
                    .get("answer")
                    .and_then(serde_json::Value::as_str)
                    .map(str::trim)
                    .filter(|text| !text.is_empty())
                    .map(ToString::to_string);

                answer.map_or(ElicitationResult::Cancelled, |other_text| {
                    ElicitationResult::Responded(ElicitationResponse {
                        request_id: question.header.clone(),
                        selected: Vec::new(),
                        other_text: Some(other_text),
                    })
                })
            })
    }
}

/// Handle for an active background task.
#[derive(Debug)]
struct BackgroundTask {
    /// Unique task ID.
    id: String,
    /// Feature kind.
    kind: BackgroundFeatureKind,
    /// Cancellation token — signal to abort the task.
    cancel_token: CancellationToken,
}

/// The REPL event loop — reads user input, executes commands or queries.
#[allow(missing_debug_implementations)]
/// Runs a workflow's agents through the session's agent manager.
///
/// A workflow spawns agents the same way the Agent tool does; what it adds is
/// being asked for them by a script, one at a time and in parallel.
struct WorkflowAgentRunner {
    manager: Arc<tokio::sync::Mutex<AgentManager>>,
    session_id: String,
    cwd: String,
}

#[async_trait::async_trait]
impl codape_workflow::AgentRunner for WorkflowAgentRunner {
    async fn run(
        &self,
        request: codape_workflow::AgentRequest,
    ) -> Result<codape_workflow::AgentOutput, String> {
        use codape_agents::manager::SpawnOptions;
        use codape_agents::types::{AgentType, Thoroughness};

        // A tool the agent was told not to use cannot be spelled here, so the
        // spawn is refused rather than run un-narrowed — the script asked for
        // something narrower than this can provide.
        if !request.disallowed_tools.is_empty() {
            return Err(format!(
                "this workflow asked to withhold {:?} from an agent, which this session cannot                  express; refusing the spawn rather than running it un-narrowed",
                request.disallowed_tools
            ));
        }

        let agent_type = match request.agent_type.as_deref() {
            Some("explore") => AgentType::Explore {
                thoroughness: Thoroughness::Medium,
            },
            Some("plan") => AgentType::Plan,
            Some("verification" | "verify") => AgentType::Verification,
            Some("claude_code_guide") => AgentType::ClaudeCodeGuide,
            _ => AgentType::GeneralPurpose,
        };

        let options = SpawnOptions {
            model_override: request.model.clone(),
            isolation: request.isolation.clone(),
            output_schema: request.schema.clone(),
            ..Default::default()
        };

        // The lock is held for the spawn only. Waiting under it turned the
        // workflow's `max_concurrent` into a serial queue — every runner
        // blocked every other one — and blocked the session's own stop and
        // SendMessage for the life of the agent, so a runaway child could not
        // be stopped.
        let (status_rx, output_file, transcript) = {
            let mut manager = self.manager.lock().await;
            let instance = manager
                .spawn_agent(
                    agent_type,
                    &request.prompt,
                    options,
                    &self.session_id,
                    &self.cwd,
                    0,
                )
                .await
                .map_err(|error| format!("could not start the agent: {error}"))?;
            let agent_id = instance.task_handle.id.clone();
            manager
                .completion_watch(&agent_id)
                .map_err(|error| format!("the agent did not finish: {error}"))?
        };

        let result = AgentManager::await_completion(status_rx, output_file, transcript)
            .await
            .map_err(|error| format!("the agent did not finish: {error}"))?;

        Ok(codape_workflow::AgentOutput {
            text: Some(result.output),
            tokens: result.token_usage.unwrap_or(0),
        })
    }
}

/// The Workflow tool, with its enablement decided per call.
///
/// `--betas` is applied in [`ReplLoop::apply_cli_config`], after
/// [`ReplLoop::with_engine`] has built and shared the tool registry. The
/// registry is immutable once shared, so a plain `WorkflowTool` frozen its
/// `enabled` bit at construction and `--betas +workflow_scripts` could not
/// reach it. This wrapper keeps the bit shared: the descriptor (what the model
/// is offered) and the execute gate both read it, so the later overlay turns
/// the already-registered tool on without rebuilding the registry.
struct BetaGatedWorkflowTool {
    inner: codape_workflow::WorkflowTool,
    enabled: Arc<std::sync::atomic::AtomicBool>,
}

impl BetaGatedWorkflowTool {
    fn new(inner: codape_workflow::WorkflowTool) -> Self {
        Self {
            // The inner tool always accepts calls; the wrapper is the gate.
            inner: inner.with_enabled(true),
            enabled: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        }
    }

    /// The shared named-script map, so plugin workflows can be added after
    /// the registry is built.
    fn named_script_map(
        &self,
    ) -> Arc<std::sync::RwLock<std::collections::HashMap<String, String>>> {
        self.inner.named_scripts()
    }

    fn enabled_flag(&self) -> Arc<std::sync::atomic::AtomicBool> {
        Arc::clone(&self.enabled)
    }

    fn set_enabled(&self, enabled: bool) {
        self.enabled
            .store(enabled, std::sync::atomic::Ordering::Relaxed);
    }
}

#[async_trait::async_trait]
impl codape_tools::Tool for BetaGatedWorkflowTool {
    fn descriptor(&self) -> codape_tools::ToolDescriptor {
        let mut descriptor = self.inner.descriptor();
        descriptor.is_enabled = self.enabled.load(std::sync::atomic::Ordering::Relaxed);
        descriptor
    }

    async fn execute(
        &self,
        input: codape_tools::ToolInput,
        ctx: codape_tools::ToolContext<'_>,
    ) -> Result<codape_tools::ToolOutput, codape_tools::ToolError> {
        if !self.enabled.load(std::sync::atomic::Ordering::Relaxed) {
            return Err(codape_tools::ToolError::InvalidInput {
                message: "workflow scripts are not enabled in this session — set \
                          --betas +workflow_scripts (or \
                          CODAPE_FEATURE_FLAGS=+workflow_scripts) to turn them on"
                    .to_string(),
            });
        }
        self.inner.execute(input, ctx).await
    }
}

/// Resolve the organization scope for org memory.
///
/// `CODAPE_ORG_ID` wins; otherwise the org id from the remote-managed
/// settings cache (written by the orchestrator's startup phase) is used. An
/// absent or blank value leaves org memory unconfigured rather than inventing
/// a scope, which would silently mix organizations.
fn configured_org_id(raw: Option<String>) -> Option<String> {
    raw.map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

/// The org id from a remote-settings cache document.
///
/// Kept as a pure parse so the file layout is tested without touching the
/// developer's real config home.
fn org_id_from_remote_settings_json(json: &str) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(json).ok()?;
    configured_org_id(
        value
            .get("settings")?
            .get("org_id")?
            .as_str()
            .map(str::to_string),
    )
}

/// Read the org id the orchestrator cached, when remote settings configured one.
fn cached_org_id() -> Option<String> {
    let path = codape_config::config_home().join("remote_settings_cache.json");
    let document = std::fs::read_to_string(path).ok()?;
    org_id_from_remote_settings_json(&document)
}

/// Build the org-scoped store, when an organization is configured.
fn org_memory_service(
    memory_base: &std::path::Path,
    org_id: Option<String>,
) -> Option<Arc<TeamMemorySyncService>> {
    let org_id = org_id?;
    Some(Arc::new(TeamMemorySyncService::new_with_org(
        "default".to_string(),
        memory_base.join("org"),
        org_id,
    )))
}

/// How many hook entries a settings document declares.
///
/// The loader accepts both a bare array and `{"hooks":[...]}`. This counts
/// top-level entries for the status display; it deliberately does not try to
/// validate them.
fn count_configured_hooks(value: &serde_json::Value) -> usize {
    value
        .get("hooks")
        .and_then(serde_json::Value::as_array)
        .or_else(|| value.as_array())
        .map_or(0, Vec::len)
}

/// Most loaded mods whose short hash is inlined in the startup line.
///
/// Above this count the line reports only the total: one line is the point,
/// and a directory of many mods would turn it into a wall of hashes. The full
/// list is always available from `ModRuntime::load_report`.
const MOD_HASHES_INLINE_LIMIT: usize = 3;

/// The one startup line that reports the mod load.
///
/// It names the count and directory, and says plainly that the SHA-256 values
/// are informational: Codape has no signature or trust store, so a hash is
/// not a verdict. For a small number of mods it also inlines a short hash per
/// loaded file; otherwise the count alone keeps the line short.
fn mods_startup_line(report: &[codape_mods::ModInfo], dir: &std::path::Path) -> String {
    use std::fmt::Write as _;

    let loaded: Vec<&codape_mods::ModInfo> = report.iter().filter(|info| info.loaded).collect();
    let skipped: Vec<&codape_mods::ModInfo> = report.iter().filter(|info| !info.loaded).collect();

    let mut line = if skipped.is_empty() {
        format!("mods: {} loaded from {}", loaded.len(), dir.display())
    } else {
        let names = skipped
            .iter()
            .map(|info| info.name.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        format!(
            "mods: {} of {} loaded from {} (skipped: {names})",
            loaded.len(),
            report.len(),
            dir.display()
        )
    };

    if !loaded.is_empty() && loaded.len() <= MOD_HASHES_INLINE_LIMIT {
        let hashes = loaded
            .iter()
            .map(|info| {
                let short = info.sha256.get(..12).unwrap_or(&info.sha256);
                format!("{}={short}", info.name)
            })
            .collect::<Vec<_>>()
            .join(", ");
        let _ = write!(line, " [{hashes}]");
    }

    line.push_str(
        "; sha256 is informational only (no signature or trust store); \
         this code runs because you installed it",
    );
    line
}

/// Drop `type: "agent"` hook entries from a settings hooks document.
///
/// Returns the filtered document and how many entries were removed. Both shapes
/// [`codape_hooks`] accepts are handled — a bare hooks array and an object
/// with a `hooks` array — so the caller can gate the agent-kind path without
/// knowing which shape each source used. A document of any other shape is
/// returned unchanged and reported as zero skipped, so the hooks crate still
/// produces the structural error itself.
fn strip_agent_hooks(value: &serde_json::Value) -> (serde_json::Value, usize) {
    fn is_agent(entry: &serde_json::Value) -> bool {
        entry.get("type").and_then(serde_json::Value::as_str) == Some("agent")
    }
    fn keep(entries: &[serde_json::Value]) -> (Vec<serde_json::Value>, usize) {
        let kept: Vec<serde_json::Value> = entries
            .iter()
            .filter(|entry| !is_agent(entry))
            .cloned()
            .collect();
        let skipped = entries.len() - kept.len();
        (kept, skipped)
    }

    match value {
        serde_json::Value::Array(entries) => {
            let (kept, skipped) = keep(entries);
            (serde_json::Value::Array(kept), skipped)
        }
        serde_json::Value::Object(map) => {
            let Some(serde_json::Value::Array(entries)) = map.get("hooks") else {
                return (value.clone(), 0);
            };
            let (kept, skipped) = keep(entries);
            let mut filtered = map.clone();
            filtered.insert("hooks".into(), serde_json::Value::Array(kept));
            (serde_json::Value::Object(filtered), skipped)
        }
        _ => (value.clone(), 0),
    }
}

/// The result of `/macro`: either text to show, or commands to execute.
enum MacroCommandOutcome {
    Message(String),
    Run(Vec<String>),
}

/// One `notify` change, normalized to the reference's three event kinds.
#[derive(Debug, Clone)]
struct FileChangeBatch {
    /// Every path the underlying event named (a rename names two).
    paths: Vec<String>,
    /// `"change"`, `"add"`, or `"unlink"` — the `event` value a hook sees.
    kind: &'static str,
}

/// A file watcher whose path set can grow after it is constructed.
///
/// The settings files are supplied at construction. A `SessionStart` hook can
/// return `watchPaths`, and a `FileChanged` hook may carry a static `watch`
/// list; both are added with [`add_paths`](Self::add_paths) once known. Unlike
/// The watcher keeps the kind of each change (`add`/`change`/`unlink`) so the
/// hook input can name it, which a path-only notification cannot.
#[cfg(feature = "hot-reload")]
struct HookFileWatcher {
    watcher: notify::RecommendedWatcher,
    /// Paths already handed to `notify`, so a repeated sync is a no-op.
    watched: std::collections::HashSet<std::path::PathBuf>,
}

#[cfg(feature = "hot-reload")]
impl HookFileWatcher {
    /// Watch `paths` and return the event receiver.
    ///
    /// A path that does not exist yet is skipped, matching the old settings
    /// watcher: `notify` cannot watch a file it cannot see. A later
    /// [`add_paths`](Self::add_paths) call retries it.
    fn new(
        paths: &[std::path::PathBuf],
    ) -> Result<(Self, mpsc::UnboundedReceiver<FileChangeBatch>), notify::Error> {
        use notify::EventKind;

        let (tx, rx) = mpsc::unbounded_channel();
        let watcher = notify::recommended_watcher(move |result: notify::Result<notify::Event>| {
            let Ok(event) = result else {
                return;
            };
            let kind = match event.kind {
                EventKind::Create(_) => "add",
                EventKind::Remove(_) => "unlink",
                EventKind::Modify(_) => "change",
                // Access events are reads, not changes, and the rest carry no
                // meaning the hook contract can express.
                _ => return,
            };
            if event.paths.is_empty() {
                return;
            }
            let paths = event
                .paths
                .iter()
                .map(|path| path.to_string_lossy().into_owned())
                .collect();
            let _ = tx.send(FileChangeBatch { paths, kind });
        })?;

        let mut watcher = Self {
            watcher,
            watched: std::collections::HashSet::new(),
        };
        watcher.add_paths(paths.iter().cloned());
        Ok((watcher, rx))
    }

    /// Start watching any path not already watched.
    ///
    /// Relative paths are refused here as well: the engine validates them at
    /// parse time, but a programmatic caller must not be able to slip one in.
    fn add_paths<I>(&mut self, paths: I)
    where
        I: IntoIterator<Item = std::path::PathBuf>,
    {
        use notify::{RecursiveMode, Watcher};

        for path in paths {
            if !path.is_absolute() {
                tracing::warn!(path = %path.display(), "refusing to watch a relative path");
                continue;
            }
            if !self.watched.insert(path.clone()) {
                continue;
            }
            if !path.exists() {
                self.watched.remove(&path);
                continue;
            }
            if let Err(error) = self.watcher.watch(&path, RecursiveMode::NonRecursive) {
                self.watched.remove(&path);
                tracing::warn!(path = %path.display(), %error, "could not watch path");
            }
        }
    }
}

/// The settings files watched by default, when they exist.
#[cfg(feature = "hot-reload")]
fn default_settings_paths(cwd: &str) -> Vec<std::path::PathBuf> {
    [
        codape_config::config_home().join("settings.json"),
        std::path::Path::new(cwd).join(".codape/settings.json"),
    ]
    .into_iter()
    .filter(|path| path.exists())
    .collect()
}

/// Build the JSON input a `FileChanged` hook reads.
///
/// The reference shape is `{"file_path": "...", "event": "change|add|unlink"}`.
/// Each batch path gets its own event.
#[cfg(any(feature = "hot-reload", test))]
fn file_changed_input(path: &str, kind: &str) -> String {
    serde_json::json!({
        "file_path": path,
        "event": kind,
    })
    .to_string()
}

/// Fire `FileChanged` for every path in a batch through `hooks`.
///
/// The per-event input names one file and its kind; the `paths` context entry
/// keeps the whole batch so a hook can see a rename as one change rather than
/// two unrelated ones.
#[cfg(feature = "hot-reload")]
async fn fire_file_changed_batch(
    hooks: &dyn codape_core::hook_executor::HookExecutor,
    session_id: &str,
    batch: &FileChangeBatch,
) {
    let paths = batch.paths.join("\n");
    for path in &batch.paths {
        let mut context = HashMap::new();
        context.insert("paths".to_string(), paths.clone());
        context.insert("session_id".to_string(), session_id.to_string());
        context.insert("source".to_string(), "file_watcher".to_string());
        let result = hooks
            .fire_hook(
                codape_hooks::HookEvent::FileChanged.as_str(),
                &file_changed_input(path, batch.kind),
                &context,
            )
            .await;
        if !result.errors.is_empty() {
            tracing::warn!(errors = ?result.errors, "FileChanged hook errors");
        }
    }
}

/// Keeps a headless run's watcher and firing task alive, then joins both.
#[cfg(feature = "hot-reload")]
struct HeadlessHookWatcher {
    /// Dropping the watcher closes the channel, which ends the task.
    watcher: Option<HookFileWatcher>,
    task: tokio::task::JoinHandle<()>,
}

#[cfg(feature = "hot-reload")]
impl HeadlessHookWatcher {
    /// Stop watching and wait for the firing task to finish.
    async fn stop(mut self) {
        self.watcher.take();
        let _ = self.task.await;
    }
}

/// Whether an interactive TUI currently owns the terminal.
///
/// The process-wide SIGTERM handler exits the daemon/headless modes directly;
/// while the TUI is active it must step aside, because only the TUI can restore
/// the alternate screen and raw mode before exiting.
pub(crate) static TUI_ACTIVE: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Whether a headless turn is running and owns the closing `result` frame.
///
/// The process-wide SIGTERM handler exits the process immediately, which is
/// right for a daemon and wrong for a `--print` turn: exiting there skips the
/// turn's one closing frame, so the stream stops mid-turn and a supervisor
/// reading it cannot tell a timeout from a crash. While this is set the turn
/// loop handles the signal itself — it writes `subtype: "interrupted"`, then
/// exits — and the global handler steps aside.
pub(crate) static HEADLESS_TURN_ACTIVE: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Marks a headless turn as owning the closing frame until this is dropped.
struct HeadlessTurnGuard;

impl HeadlessTurnGuard {
    fn enter() -> Self {
        HEADLESS_TURN_ACTIVE.store(true, std::sync::atomic::Ordering::SeqCst);
        Self
    }
}

impl Drop for HeadlessTurnGuard {
    fn drop(&mut self) {
        HEADLESS_TURN_ACTIVE.store(false, std::sync::atomic::Ordering::SeqCst);
    }
}

/// Marks the TUI as owning the terminal until this value is dropped.
struct TuiActiveGuard;

impl TuiActiveGuard {
    fn enter() -> Self {
        TUI_ACTIVE.store(true, std::sync::atomic::Ordering::SeqCst);
        Self
    }
}

impl Drop for TuiActiveGuard {
    fn drop(&mut self) {
        TUI_ACTIVE.store(false, std::sync::atomic::Ordering::SeqCst);
    }
}

/// What the interactive loop asks the transcript writer to do.
enum SnapshotJob {
    /// Append these messages. The caller has already checked that the file
    /// holds exactly the history that precedes them.
    Append { messages: Vec<Message> },
    /// Write the file from scratch, for when the history shrank (compaction,
    /// rewind) or moved to a different session. Appending then would leave a
    /// tail the session no longer has.
    Rewrite { messages: Vec<Message> },
}

/// Carry out one job against a store. Shared by the writer thread and the
/// fallback that runs on the caller's thread.
fn apply_snapshot_job(
    store: &codape_memory::transcript::TranscriptStore,
    session_id: &str,
    job: &SnapshotJob,
) -> Result<(), codape_memory::transcript::TranscriptError> {
    match job {
        SnapshotJob::Append { messages } => messages
            .iter()
            .try_for_each(|message| store.append(session_id, message)),
        SnapshotJob::Rewrite { messages } => store.rewrite(session_id, messages),
    }
}

/// The thread that owns the interactive transcript's file.
///
/// `persist_interactive_snapshot` used to rewrite the whole transcript on the
/// UI thread at every tool step and once a second while text streams: O(n²) in
/// session length, plus a `sync_all` per write, inside the `async` draw loop.
/// The UI now hands over only the messages the file does not have yet and
/// moves on; this thread does the disk work.
struct SnapshotWriter {
    jobs: std::sync::mpsc::Sender<(String, SnapshotJob)>,
    thread: Option<std::thread::JoinHandle<()>>,
    /// Set by the writer thread when a job fails on disk. The sink reads it
    /// before its next job: an append that failed left the file missing the
    /// messages it claimed to have written, so the next job must be a
    /// rewrite or the gap stays on disk forever, silently.
    failed: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl SnapshotWriter {
    /// `None` when the thread could not be spawned — the caller then writes
    /// inline. A lost transcript is bad; taking the session down over a
    /// thread-spawn failure is worse.
    fn start(dir: std::path::PathBuf) -> Option<Self> {
        let store = codape_memory::transcript::TranscriptStore::new(dir);
        let (jobs, inbox) = std::sync::mpsc::channel::<(String, SnapshotJob)>();
        let failed = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let handle = std::thread::Builder::new()
            .name("codape-transcript".into())
            .spawn({
                let failed = std::sync::Arc::clone(&failed);
                move || {
                    for (session_id, job) in inbox {
                        if let Err(error) = apply_snapshot_job(&store, &session_id, &job) {
                            tracing::warn!(
                                "failed to persist transcript for {session_id}: {error}"
                            );
                            failed.store(true, std::sync::atomic::Ordering::Release);
                        }
                    }
                }
            });
        match handle {
            Ok(thread) => Some(Self {
                jobs,
                thread: Some(thread),
                failed,
            }),
            Err(error) => {
                tracing::warn!("could not start the transcript writer, writing inline: {error}");
                None
            }
        }
    }

    /// Whether any queued job failed since the flag was last cleared.
    fn take_failure(&self) -> bool {
        self.failed.swap(false, std::sync::atomic::Ordering::AcqRel)
    }

    fn send(&self, session_id: &str, job: SnapshotJob) {
        // A closed channel means the thread panicked. Say so; the session
        // carries on with a stale transcript rather than stopping.
        if self.jobs.send((session_id.to_string(), job)).is_err() {
            tracing::warn!("transcript writer is gone; this session's transcript is stale");
        }
    }
}

impl Drop for SnapshotWriter {
    fn drop(&mut self) {
        // Dropping the sender ends the `for job in inbox` loop, so the thread
        // finishes the queue and exits. Joining it means the last turn is on
        // disk before the process returns.
        let Some(thread) = self.thread.take() else {
            return;
        };
        let (placeholder, _dead) = std::sync::mpsc::channel::<(String, SnapshotJob)>();
        drop(std::mem::replace(&mut self.jobs, placeholder));
        let _ = thread.join();
    }
}

/// The writer plus what the file is known to hold.
struct TranscriptSink {
    /// The transcript directory the store points at. A cwd change makes this
    /// stale, and a sink writing into the old directory would be wrong.
    dir: std::path::PathBuf,
    session_id: String,
    /// How many messages have been handed over, in order. Compared against
    /// the history length to pick append or rewrite.
    written: usize,
    store: codape_memory::transcript::TranscriptStore,
    writer: Writer,
    /// An inline write failed: the next persist must rewrite. (The threaded
    /// writer reports through its own shared flag.)
    inline_failed: bool,
}

/// Where the jobs go. Decided once, on the first write.
enum Writer {
    /// Not yet started; the first job starts the thread or falls back.
    Unstarted,
    Thread(SnapshotWriter),
    /// The thread could not be spawned, so the caller's thread writes.
    Inline,
}

impl TranscriptSink {
    fn write(&mut self, job: SnapshotJob) {
        if matches!(self.writer, Writer::Unstarted) {
            self.writer =
                SnapshotWriter::start(self.dir.clone()).map_or(Writer::Inline, Writer::Thread);
        }
        match &self.writer {
            Writer::Thread(writer) => writer.send(&self.session_id, job),
            Writer::Inline | Writer::Unstarted => {
                if let Err(error) = apply_snapshot_job(&self.store, &self.session_id, &job) {
                    tracing::warn!(
                        "failed to persist transcript for {}: {error}",
                        self.session_id
                    );
                    self.inline_failed = true;
                }
            }
        }
    }
}

pub struct ReplLoop {
    /// Command registry.
    commands: CommandRegistry,
    /// Which model to call, how much it may emit, and whether it was chosen.
    model: ModelSettings,
    /// Telemetry handle when the session opted in.
    ///
    /// Used to record `tool_used`, `api_call` and `error` events; session
    /// start/end are owned by the orchestrator.
    telemetry: Option<codape_telemetry::TelemetryHandle>,
    /// What the active plugins contributed: agents, themes, LSP servers and so on.
    plugins: PluginState,
    /// Skills discovered at startup, advertised to the model on every turn.
    ///
    /// Enabled skills only, resolved by source precedence. Empty when nothing
    /// was found, in which case no block is added.
    skills: Vec<codape_plugins::skills::Skill>,
    /// Directories `--add-dir` granted.
    ///
    /// Shared with every sub-agent dispatcher built for this session, so a
    /// delegation can work in an added directory exactly as the parent can.
    /// Empty until `apply_cli_config` fills it.
    extra_sandbox_roots: codape_tools::SharedSandboxRoots,
    /// In-flight tool calls, so the activity rows can report duration and labels.
    tools: ToolActivity,
    /// Current working directory.
    cwd: String,
    /// Whether the loop should continue.
    running: bool,
    /// A setup failure that must stop the session before it runs.
    ///
    /// `--worktree` is the current producer: if the isolated checkout cannot
    /// be created, running the prompt in the original checkout is exactly the
    /// silent fallback the flag exists to prevent. Headless mode consults this
    /// instead of relying on `running`, which only the interactive loop reads.
    setup_error: Option<String>,
    /// Prompt history.
    history: Vec<String>,
    /// The engine and everything the CLI talks to it through.
    session: SessionHandles,
    /// Shell and agent work running off the turn's critical path.
    background: BackgroundWork,
    /// Session and long-term memory, and the consolidation service behind them.
    memory: MemoryState,
    /// The live file watcher behind `FileChanged`.
    ///
    /// The receiver alone is not enough: `notify` stops watching when its
    /// watcher is dropped, so the session has to keep the watcher alive for
    /// as long as it wants change events. Its path set grows after
    /// `SessionStart` reports `watchPaths`.
    #[cfg(feature = "hot-reload")]
    config_watcher: Option<HookFileWatcher>,
    /// Change batches for the TUI's `select!`.
    ///
    /// Drained by `run_tui`'s event loop, which fires `FileChanged` with the
    /// path and kind the watcher reported. A headless run builds its own
    /// watcher (see [`Self::spawn_headless_file_watcher`]) because it has no
    /// event loop to select on it.
    #[cfg(feature = "hot-reload")]
    config_changed_rx: Option<mpsc::UnboundedReceiver<FileChangeBatch>>,
    /// A lifecycle hook queued by a synchronous command path.
    ///
    /// `/init` runs synchronously inside the registry, while firing a hook is
    /// async. `sync_command_state` records a successful `/init` here and the
    /// async entry points (`execute_command`, and `run_tui` after
    /// `process_tui_input`) take and fire it exactly once.
    pending_setup: Option<String>,
    /// Work a synchronous command handed to this loop.
    ///
    /// `/plugin install` needs the plugin manager and an async installer, and
    /// the command crate depends on neither. `sync_command_state` records the
    /// request; the async entry points carry it out and append the outcome to
    /// the command's own output.
    pending_deferred: Option<codape_commands::CommandDeferred>,
    /// What the last `/backfill-sessions` run did.
    ///
    /// The registry's dispatch is synchronous and does not know where the
    /// index lives, so the report is written here after the write and read
    /// back by the caller that displayed the command.
    last_backfill: Option<String>,
    /// The session's file checkpoint store.
    ///
    /// Edit tools snapshot through it before they write; `/rewind` restores
    /// the files a truncated turn touched, not just the conversation.
    checkpoint_store: Option<Arc<codape_core::checkpoints::CheckpointStore>>,
    /// Command history with persistence.
    command_history: CommandHistory,
    /// Macro registry for user-defined command sequences.
    macro_registry: MacroRegistry,
    /// Lifecycle hooks: what was configured, and how many the executor runs.
    hooks: HookState,
    /// One line per installed hook, in the order they run.
    ///
    /// Built when the registry is installed: the executor is behind a trait
    /// object by then and cannot list itself, and `/hooks` has to name them.
    hook_details: Vec<String>,
    /// Mod runtime state: the UI handle, the submit queue and the loop guard.
    mods: ModState,
    /// Where the line-delimited protocol goes, when `--output-format
    /// stream-json` was asked for.
    ///
    /// One writer, one consumer outside the process — not a bus. The writer is
    /// boxed rather than pinned to `Stdout` so a test can read back what a turn
    /// emitted.
    protocol_sink: Option<codape_events::MessageSink<Box<dyn std::io::Write + Send + Sync>>>,
    /// How tool calls are approved for this session.
    permissions: SessionPermissions,
    /// The tool dispatcher and the sub-agent handles built on top of it.
    agents: AgentRuntime,
    /// MCP servers, their prompts, and anything waiting on an answer.
    mcp: McpState,
    /// The artifact server, kept alive for the session, and where it writes.
    artifacts: ArtifactPublishing,
    /// The turn currently running in a task, so a key handler can stop it.
    running_query: Option<codape_core::engine::InterruptHandle>,
    /// Receiver for cron job fire events.
    cron_rx: Option<tokio::sync::mpsc::UnboundedReceiver<(String, String)>>,
    /// Teleport manager for session sharing and directory switching.
    teleport_manager: Option<codape_bridge::teleport::TeleportManager>,
    /// Session-shaping flags from the command line, resolved into feature flags.
    options: SessionOptions,
    /// The interactive transcript's writer, started on the first persist.
    ///
    /// A mutex because the persist call sites take `&self`; nothing else
    /// contends for it, and the lock is never held across an `.await`.
    transcript: std::sync::Mutex<Option<TranscriptSink>>,
    /// Shared enable bit of the already-registered Workflow tool.
    ///
    /// The registry is built before `--betas` is applied and cannot be
    /// mutated afterwards, so the tool reads this bit on every call.
    workflow_enabled: Arc<std::sync::atomic::AtomicBool>,
    /// Terminal preferences: keybindings, theme and the elapsed-time clock.
    ui: UiPreferences,
    /// Output of `!` commands running off the turn's critical path.
    ///
    /// A `cargo build` typed at the prompt must not freeze the frame that is
    /// drawing the spinner, so the command runs in a task and its row is
    /// appended when the result reaches the loop.
    shell_results: ShellResults,
    /// Voice transcription runs, off the loop's critical path.
    voice_runs: VoiceRuns,
}

/// The channel a `!` command's task reports on.
struct ShellResults {
    /// Cloned into each spawned command.
    tx: mpsc::UnboundedSender<ShellCommandResult>,
    /// Taken out once before the TUI loop's `select!`, because poll it through
    /// `self` would fight the other branches for a borrow.
    rx: Option<mpsc::UnboundedReceiver<ShellCommandResult>>,
}

impl ShellResults {
    /// A channel pair, with the receiving half held for the TUI loop to take.
    fn new() -> Self {
        let (tx, rx) = mpsc::unbounded_channel();
        Self { tx, rx: Some(rx) }
    }
}

/// In-flight tool calls, so the activity rows can report duration and labels.
struct ToolActivity {
    /// In-flight tool calls, keyed by call id, for duration/success events.
    starts: std::collections::HashMap<String, (String, std::time::Instant)>,
    /// Model-written labels from `ToolUseSummary`, keyed by tool-call id.
    ///
    /// `ToolCallStart` consumes the entry so the activity row shows the
    /// summary the engine produced under `tool_use_summaries`; when the flag
    /// is off the map stays empty and the start event's own label is used.
    use_summaries: std::collections::HashMap<String, String>,
    /// Names of in-flight tool calls, keyed by call id, so a failure can say
    /// *which* tool failed. `ToolCallEnd` carries only the result.
    names: std::collections::HashMap<String, String>,
    /// Session usage at the end of the previous turn, for per-turn deltas.
    last_usage: codape_core::types::UsageSummary,
}

/// Shell and agent work running off the turn's critical path.
struct BackgroundWork {
    /// Active background tasks (observable + cancelable).
    tasks: Vec<BackgroundTask>,
    /// Sender for background task results back to the UI thread.
    results_tx: Option<mpsc::UnboundedSender<BackgroundTaskResult>>,
    /// Receiver for background task results.
    results_rx: Option<mpsc::UnboundedReceiver<BackgroundTaskResult>>,
}

/// The tool dispatcher and the sub-agent handles built on top of it.
struct AgentRuntime {
    /// Primary tool executor (stored so plugin fallback can be layered on top).
    _primary_executor: Option<Arc<dyn codape_core::tool_executor::ToolExecutor + Send + Sync>>,
    /// Dispatcher reference for setting per-turn state (e.g., elicitation channel).
    dispatcher: Option<Arc<RegistryToolDispatcher>>,
    /// Sub-agent lifecycle manager shared with the registered Agent tool.
    manager: Option<Arc<tokio::sync::Mutex<AgentManager>>>,
    /// Parent conversation snapshot read by the Agent tool when it forks a
    /// sub-agent. Updated immediately before each turn so a spawn reuses the
    /// conversation as it was when the turn started.
    parent_snapshot: Arc<std::sync::Mutex<Option<ParentContextSnapshot>>>,
    /// Filtered broadcast subscription used to observe sub-agent events
    /// directly (as opposed to lifecycle events forwarded through the parent
    /// engine bus).
    observable_rx: Option<AgentSubscription>,
    /// The agents a person pinned to the top of the roster, in pin order.
    ///
    /// Held here rather than in the manager because it is a display
    /// preference about this session's list, not a fact about the agent's
    /// life: the manager would have to grow a field it does not use, and a
    /// pinned agent that ends is still the one being watched.
    pinned_agents: Vec<String>,
    /// Names given to agents for the rest of the session, by task id.
    ///
    /// The roster's label only: the id is what the engine, the logs and every
    /// `/agents` subcommand address the agent by, and a rename that replaced
    /// it would rename the agent out of reach of them all.
    agent_names: std::collections::HashMap<String, String>,
    /// Groups agents were filed under, by task id.
    agent_groups: std::collections::HashMap<String, String>,
}

/// The artifact server, kept alive for the session, and where it writes.
struct ArtifactPublishing {
    /// The server artifacts are published to, kept alive for the session.
    ///
    /// Dropping it would leave the model publishing pages nobody can open.
    server: Option<codape_artifacts::ArtifactServer>,
    /// Where artifacts are stored, when it is not the default location.
    store_root: Option<std::path::PathBuf>,
}

/// The engine and everything the CLI talks to it through.
struct SessionHandles {
    /// QueryEngine for processing user queries (14.1 wired).
    engine: Option<QueryEngine>,
    /// Event receiver for streaming output.
    event_rx: Option<mpsc::UnboundedReceiver<EngineEvent>>,
    /// Session-level effects from commands.
    effects: SessionEffects,
    /// API client for orchestrator side-queries (title, permission explain, etc.).
    api_client: Option<Box<dyn ApiClient>>,
    /// Orchestrator for routing AI calls through product-level entry points.
    orchestrator: Option<codape_core::orchestrator::Orchestrator>,
}

/// Session-shaping flags from the command line, resolved into feature flags.
struct SessionOptions {
    /// Disable session persistence (--no-session-persistence).
    no_persistence: bool,
    /// Disable slash commands (--disable-slash-commands).
    no_slash_commands: bool,
    /// JSON schema for structured output (--json-schema).
    json_schema: Option<String>,
    /// Maximum budget in USD for this session (--max-budget-usd).
    max_budget_usd: Option<f64>,
    /// Maximum number of turns (--max-turns).
    max_turns: Option<u32>,
    /// Wall-clock budget for the run (--time-budget), and when it started.
    time_budget: Option<(std::time::Instant, std::time::Duration)>,
    /// Paths the request requires as output (--require-artifact). A headless
    /// turn that ends without them is continued.
    require_artifacts: Vec<std::path::PathBuf>,
    /// Whether a headless run reviews its own working-tree diff before it
    /// reports (--verify-on-finish).
    verify_on_finish: bool,
    /// Whether stream-json tool-call frames carry the call's own input
    /// (--verbose-tool-input).
    verbose_tool_input: bool,
    /// Replay user messages from previous session (--replay-user-messages).
    replay_user_messages: bool,
    /// Include partial messages in context (--include-partial-messages).
    include_partial_messages: bool,
    /// Beta features enabled (--betas).
    betas: Vec<String>,
    /// Feature flags resolved for this session: the environment plus
    /// `--betas` overrides.
    feature_flags: codape_config::flags::FeatureFlags,
    /// Capabilities derived from [`Self::feature_flags`].
    capabilities: codape_config::flags::CapabilitySet,
    /// Settings-file context-window overrides, layered into the engine's
    /// resolver together with the environment, client data, and experiments.
    context_window_settings: codape_core::types::ContextWindowOverrides,
    /// Pull-request context fetched for `--from-pr`.
    pr_context: Option<String>,
    /// Chrome integration enabled (--chrome / --no-chrome).
    chrome_enabled: bool,
    /// Agent to use (--agent).
    agent: Option<String>,
    /// Worktree mode (--worktree).
    worktree: bool,
    /// Fork from session ID (--fork-session).
    fork_session: Option<String>,
    /// Load context from PR URL (--from-pr).
    from_pr: Option<String>,
    /// Session name for transcript naming (--name).
    session_name: Option<String>,
    /// Additional directories to include in context (--add-dir).
    add_dir: Vec<String>,
    /// Input format for non-interactive mode (--input-format).
    input_format: String,
    /// Tmux integration (--tmux).
    tmux_enabled: bool,
    /// Debug file path (--debug-file).
    debug_file: Option<std::path::PathBuf>,
    /// Session id to resume into the current interactive loop.
    resume_session: Option<String>,
}

/// Terminal preferences: keybindings, theme and the elapsed-time clock.
struct UiPreferences {
    /// When the current query started (for elapsed-time display).
    query_start_time: Option<std::time::Instant>,
    /// Whether Vim keybindings are enabled for interactive input.
    vim_mode_enabled: bool,
    /// Active TUI theme name.
    current_theme: String,
    /// `vim_mode` from settings, applied at startup.
    settings_vim_mode: Option<bool>,
    /// `statusline.theme` from settings, applied at startup.
    settings_statusline_theme: Option<String>,
    /// `statusline.format` from settings, applied at startup.
    settings_statusline_format: Option<String>,
    /// Who answers this session's requests, as the welcome page names them.
    ///
    /// The orchestrator sets it from the provider configuration it built the
    /// client from (`ProviderConfig::display_label`); a loop built without a
    /// client keeps it empty and the page omits the row. It is a fact about
    /// startup, so it is not recomputed per frame.
    provider_label: String,
    /// The directory `--worktree` moved the session out of, replayed into
    /// `CwdChanged` once the hooks are installed.
    worktree_previous_cwd: Option<std::path::PathBuf>,
    /// The shortcuts this session answers to.
    ///
    /// Loaded from `keybindings.json` in the config home and the project, over
    /// the built-in defaults. `apply_cli_config` fills it in; until then the
    /// defaults are what `Default` builds, so a session that never runs the
    /// loader still has working keys.
    keybindings: codape_ui::keybindings::KeyBindings,
    /// What loading `keybindings.json` reported, shown by `/keybindings`.
    keybinding_notes: Vec<String>,
    /// Files the keybindings were read from, in application order.
    keybinding_sources: Vec<std::path::PathBuf>,
}

/// Which model to call, how much it may emit, and whether it was chosen.
struct ModelSettings {
    /// Current model.
    current: ModelId,
    /// Model to retry with once when the primary model is unavailable
    /// (`--fallback-model`).
    fallback_model: Option<ModelId>,
    /// Maximum output tokens per provider request.
    ///
    /// A named custom agent may set this; `CODAPE_MAX_TOKENS` may set it too.
    /// The definition wins, because it was written for this session while the
    /// variable is ambient. [`Self::max_tokens_from_agent`] records which
    /// happened, so the environment is not applied over a definition that
    /// happens to equal the default.
    max_tokens: u32,
    /// True when a named agent definition supplied [`Self::max_tokens`].
    max_tokens_from_agent: bool,
    /// The reasoning effort later requests carry.
    reasoning_effort: Option<codape_core::api_client::ReasoningEffort>,
    /// True when `--model` was given. A named custom agent's `model` must not
    /// override an explicitly chosen session model.
    explicit_model_override: bool,
}

/// What the active plugins contributed: agents, themes, LSP servers and so on.
struct PluginState {
    /// Agent definitions contributed by active plugins.
    agents: Vec<(String, serde_json::Value)>,
    /// Named workflow scripts contributed by plugins (shared with the tool).
    workflows: Option<Arc<std::sync::RwLock<std::collections::HashMap<String, String>>>>,
    /// Plugin themes, as `(name, theme JSON)`.
    themes: Vec<(String, serde_json::Value)>,
    /// Plugin output styles, as `(name, style document)`.
    output_styles: Vec<(String, serde_json::Value)>,
    /// Plugin monitor declarations, started with the session.
    monitors: Option<serde_json::Value>,
    /// The running monitor supervisor, when any monitor was armed.
    supervisor: Option<crate::plugin_monitors::PluginMonitorSupervisor>,
    /// Plugin LSP server configurations, as `(name, config)`.
    lsp_servers: Vec<(String, serde_json::Value)>,
    /// Default the `LSP` tool applies when a call names no server.
    lsp_defaults: Arc<std::sync::RwLock<Option<PluginLspDefaults>>>,
    /// Plugin channels, types, binaries and experimental data, for `/plugin`.
    other_components: Vec<(String, Vec<String>)>,
    /// Plugin manager for dynamic plugin commands and tools.
    manager: Option<Arc<codape_plugins::plugins::PluginManager>>,
}

/// How tool calls are approved for this session.
struct SessionPermissions {
    /// Whether a headless turn negotiates tool approvals over stdin.
    ///
    /// Enabled only when the host can answer (see
    /// [`with_headless_permission_control`](ReplLoop::with_headless_permission_control)):
    /// a `can_use_tool` request goes out on the protocol sink and a
    /// `control_response` line is read from stdin. When this is off, an `Ask`
    /// keeps the pre-existing headless behaviour (the tool does not run).
    headless_control: bool,
    /// Pending destructive command awaiting confirmation.
    pending_destructive_cmd: Option<(String, Vec<String>)>,
    /// A `!` command waiting for the person to approve running it.
    ///
    /// A `!` line is a shell command, not a prompt, so it goes through the
    /// same permission decision a `Bash` tool call would — an ask rule, plan
    /// mode, or a dangerous-command default must not be bypassed just because
    /// the command was typed at the prompt.
    pending_shell_command: Option<String>,
    /// Confirmation bus for interactive permission requests.
    confirmation_bus: Option<ConfirmationBus>,
    /// Skip permission prompts (--dangerously-skip-permissions).
    skip: bool,
    /// Permission mode override (--permissions).
    mode: Option<PermissionMode>,
    /// Settings-defined allow/deny/ask rules, installed once by
    /// `apply_cli_config`.
    rules: Option<codape_config::PermissionsSettings>,
    /// Whether the rules above have already been compiled into the checker.
    rules_installed: bool,
}

/// Lifecycle hooks: what was configured, and how many the executor runs.
struct HookState {
    /// Lifecycle hooks from settings, installed on the engine by
    /// [`apply_cli_config`](ReplLoop::apply_cli_config).
    settings: Option<serde_json::Value>,
    /// The same hooks split by source tier, when the settings service resolved
    /// them.
    ///
    /// [`settings`](HookState::settings) is the merged view kept for
    /// compatibility. When this is present it is authoritative for
    /// installation: managed hooks are installed as
    /// [`HookTier::Managed`](codape_hooks::HookTier::Managed) and the core
    /// document is installed as `Core`, so a managed hook neither loses its
    /// position nor runs a second time through the merged document.
    layers: Option<codape_config::settings::HookLayers>,
    /// How many hooks the installed executor is actually running.
    ///
    /// `/hooks` and `/status` used to read `CommandContext.active_hooks`,
    /// which nothing ever assigned, so they always reported zero.
    active: usize,
}

/// Mod runtime state: the UI handle, the submit queue and the loop guard.
struct ModState {
    /// Handle for delivering mod UI button activations to the mod worker.
    ///
    /// Kept after the executor is installed so the terminal can press a
    /// button without reaching into the engine.
    ui_handle: Option<codape_mods::ModUiHandle>,
    /// Messages mods queued with `$.session.submit(text)`.
    ///
    /// The engine never drains this queue. The turn loop takes from it at an
    /// idle boundary and submits each message as an ordinary user turn. When
    /// mods are not installed it stays empty.
    submit_queue: codape_mods::ModSubmitQueue,
    /// Consecutive mod-submitted turns since the last person-initiated prompt.
    ///
    /// The loop guard reads this through [`plan_mod_drain`]. Reset when a
    /// person submits a prompt.
    auto_turns: usize,
    /// Mod messages already drained since the last person-initiated prompt.
    prompts_this_turn: usize,
    /// Whether the person has already been told that the timeout breaker
    /// disabled mods. The breaker is sticky, so the message is shown once.
    disabled_reported: bool,
}

/// MCP servers, their prompts, and anything waiting on an answer.
struct McpState {
    /// The live MCP servers, filled in by `with_mcp_manager`.
    ///
    /// A slot rather than a plain field because the sub-agent tool factory is
    /// built before the MCP servers are attached, and reads this when it later
    /// builds a child registry.
    manager: Arc<std::sync::RwLock<Option<Arc<codape_mcp::manager::McpManager>>>>,
    /// Slash-command names already registered for discovered MCP prompts.
    ///
    /// The command registry is append-only, so a refresh records what it has
    /// already added instead of registering the same prompt twice. A prompt
    /// that disappears from a server keeps its command; invoking it fails with
    /// that server's error.
    prompt_commands: std::collections::HashSet<String>,
    /// Session handler for questions MCP servers ask, when one was installed.
    ///
    /// The manager already holds the inbound half; the TUI needs the same
    /// object to register its question channel, so the session keeps it too.
    elicitation: Option<Arc<SessionElicitationHandler>>,
    /// Pending elicitation response sender — when set, user input is treated as an answer.
    pending_elicitation: Option<tokio::sync::oneshot::Sender<serde_json::Value>>,
    /// The multi-field form being filled, when the pending elicitation is one.
    ///
    /// Kept separately from `pending_elicitation` because the TUI edits it
    /// with navigation keys rather than reading one line of free text.
    pending_form: Option<crate::mcp_elicitation::McpFormState>,
}

/// Session and long-term memory, and the consolidation service behind them.
struct MemoryState {
    /// Session memory store for persisting session facts.
    session_store: Option<Arc<SessionMemoryStore>>,
    /// Long-term memory store for extracted memories.
    long_term: Option<Arc<LongTermStore>>,
    /// Session ID for memory operations.
    session_id: Option<uuid::Uuid>,
    /// Auto-dream manager for background session consolidation.
    auto_dream: Option<Arc<AutoDream>>,
    /// Shutdown signal for the auto-dream watcher.
    dream_shutdown: Option<tokio::sync::oneshot::Sender<()>>,
    /// Team memory sync service for cross-repo memory sharing.
    team_sync: Option<Arc<TeamMemorySyncService>>,
    /// Whether the memory tools may write. Cleared by
    /// `--no-session-persistence`, which arrives after the tools are
    /// registered, so the tools read it at call time.
    writable: Arc<std::sync::atomic::AtomicBool>,
}

// Manual impl: many fields (trait objects, channels, locks) are not `Debug`,
// so we print only the type name rather than deriving.
impl std::fmt::Debug for ReplLoop {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ReplLoop").finish_non_exhaustive()
    }
}

/// Wrapper that implements `ToolExecutor` for `Arc<dyn ToolExecutor>`.
///
/// Needed because `Arc<dyn Trait>` does not automatically implement `Trait`.
#[derive(Clone)]
struct ArcToolExecutor(Arc<dyn codape_core::tool_executor::ToolExecutor + Send + Sync>);

#[async_trait::async_trait]
impl codape_core::tool_executor::ToolExecutor for ArcToolExecutor {
    fn list_tools(&self) -> Vec<codape_core::tool_executor::ToolInfo> {
        self.0.list_tools()
    }

    async fn execute(
        &self,
        tool_call_id: &str,
        tool_name: &str,
        input: &serde_json::Value,
    ) -> codape_core::tool_executor::ToolDispatchOutcome {
        self.0.execute(tool_call_id, tool_name, input).await
    }

    fn rule_subjects(
        &self,
        tool_name: &str,
        input: &serde_json::Value,
    ) -> Vec<codape_core::permissions::RuleSubject> {
        self.0.rule_subjects(tool_name, input)
    }

    fn set_path_verifier(&self, verifier: Option<codape_core::tool_executor::PathVerifier>) {
        self.0.set_path_verifier(verifier);
    }

    fn note_permission_subjects(
        &self,
        call_id: &str,
        subjects: &[codape_core::permissions::RuleSubject],
    ) {
        self.0.note_permission_subjects(call_id, subjects);
    }

    fn clear_permission_subjects(&self) {
        self.0.clear_permission_subjects();
    }
}

/// Tool executor that falls back to plugin tools when the primary reports "not found".
#[derive(Clone)]
struct PluginToolFallbackExecutor {
    primary: ArcToolExecutor,
    plugin: Arc<codape_plugins::tool_executor::PluginToolExecutor>,
}

#[async_trait::async_trait]
impl codape_core::tool_executor::ToolExecutor for PluginToolFallbackExecutor {
    fn list_tools(&self) -> Vec<codape_core::tool_executor::ToolInfo> {
        self.primary.list_tools()
    }

    async fn execute(
        &self,
        tool_call_id: &str,
        tool_name: &str,
        input: &serde_json::Value,
    ) -> codape_core::tool_executor::ToolDispatchOutcome {
        let primary = self.primary.execute(tool_call_id, tool_name, input).await;

        if primary.result.is_error && primary_tool_was_missing(&primary.result.output, tool_name) {
            self.plugin.execute(tool_call_id, tool_name, input).await
        } else {
            primary
        }
    }

    fn rule_subjects(
        &self,
        tool_name: &str,
        input: &serde_json::Value,
    ) -> Vec<codape_core::permissions::RuleSubject> {
        let primary = self.primary.rule_subjects(tool_name, input);
        if primary.is_empty() {
            self.plugin.rule_subjects(tool_name, input)
        } else {
            primary
        }
    }

    fn set_path_verifier(&self, verifier: Option<codape_core::tool_executor::PathVerifier>) {
        self.primary.set_path_verifier(verifier);
    }

    fn note_permission_subjects(
        &self,
        call_id: &str,
        subjects: &[codape_core::permissions::RuleSubject],
    ) {
        self.primary.note_permission_subjects(call_id, subjects);
    }

    fn clear_permission_subjects(&self) {
        self.primary.clear_permission_subjects();
    }
}

fn primary_tool_was_missing(output: &str, tool_name: &str) -> bool {
    output == format!("tool '{tool_name}' not found in registry")
        || output.starts_with(&format!(
            "tool '{tool_name}' is not registered in this engine;"
        ))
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
pub(crate) fn apply_engine_flag_behaviours(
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

impl ReplLoop {
    /// Create a new REPL loop without a QueryEngine.
    /// Use `with_engine` to wire up the QueryEngine for full conversation support.
    #[must_use]
    pub fn new(cwd: String, model: ModelId) -> Self {
        let mut commands = CommandRegistry::new();
        codape_commands::registry::register_all_commands(&mut commands);
        Self {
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
            history: Vec::new(),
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
            command_history: CommandHistory::new(1000),
            macro_registry: MacroRegistry::new(),
            hooks: HookState {
                settings: None,
                layers: None,
                active: 0,
            },
            hook_details: Vec::new(),
            mods: ModState {
                ui_handle: None,
                submit_queue: codape_mods::ModSubmitQueue::default(),
                auto_turns: 0,
                prompts_this_turn: 0,
                disabled_reported: false,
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
            cron_rx: None,
            teleport_manager: Some(codape_bridge::teleport::TeleportManager::from_env()),
            #[cfg(feature = "hot-reload")]
            config_watcher: None,
            #[cfg(feature = "hot-reload")]
            config_changed_rx: None,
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
        self.options.context_window_settings = overrides;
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
        .with_classifier(Arc::new(crate::memory_tools::ModelMemoryClassifier::new(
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
            let mut registry = ToolRegistry::new();
            register_builtin_tools(&mut registry);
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
            let executor = Arc::new(ToolsExecutor::new(crate::tool_sandbox::execution_config()));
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

        let mut registry = ToolRegistry::new();
        register_builtin_tools(&mut registry);
        // Replace the six handle-driven baseline tools with implementations
        // that own the concrete managers. The originals would find no handle
        // in `ToolContext.extra` and fail every call.
        runtime_handles.install(&mut registry);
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
        for tool in crate::memory_tools::memory_tools(Arc::clone(&memory_service), &memory_writable)
        {
            registry.register(tool);
        }
        // A tool's declared exemptions are a property of the *call*, not the
        // tool — the Artifact family refuses a whole-tool allow rule for a
        // publish and honours it for a read — so the engine asks the registry
        // per call rather than being handed a table up front.
        let registry = Arc::new(registry);
        codape_tools::install_rule_exemptions(engine.permission_engine_mut(), &registry);
        let checker = engine.permission_checker();
        {
            let mut checker = checker
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            checker.set_permission_classes(codape_tools::tool_permission_classes(&registry));
        }
        let inner_executor = Arc::new(ToolsExecutor::new(crate::tool_sandbox::execution_config()));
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
        let (config_watcher, config_changed_rx) = Self::init_config_watcher(&cwd);

        Self {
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
            history: Vec::new(),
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
            command_history: CommandHistory::new(1000),
            macro_registry: MacroRegistry::new(),
            hooks: HookState {
                settings: None,
                layers: None,
                active: 0,
            },
            hook_details: Vec::new(),
            mods: ModState {
                ui_handle: None,
                submit_queue: codape_mods::ModSubmitQueue::default(),
                auto_turns: 0,
                prompts_this_turn: 0,
                disabled_reported: false,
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
            cron_rx: Some(cron_rx),
            teleport_manager: Some(codape_bridge::teleport::TeleportManager::from_env()),
            #[cfg(feature = "hot-reload")]
            config_watcher,
            #[cfg(feature = "hot-reload")]
            config_changed_rx,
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
        if self.artifacts.server.is_some() {
            return;
        }
        let Some(dispatcher) = self.agents.dispatcher.as_ref() else {
            return;
        };

        let store = codape_artifacts::ArtifactStore::open(
            self.artifacts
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
            self.memory
                .session_id
                .map_or_else(|| "local".to_string(), |id| id.to_string()),
        ));

        for tool in codape_artifacts::ArtifactTools::new(service).all() {
            dispatcher.registry().register_dynamic(tool);
        }
        tracing::info!(origin = server.origin(), "artifacts are served locally");

        self.artifacts.server = Some(server);
    }

    /// Stop the local artifact server, if one is running.
    ///
    /// The server owns a background task, so it is shut down explicitly rather
    /// than left to whether the caller still holds the [`ReplLoop`].
    pub async fn stop_artifact_serving(&mut self) {
        if let Some(server) = self.artifacts.server.take() {
            server.shutdown().await;
        }
    }

    /// Publish artifacts somewhere other than the default location.
    pub fn with_artifact_store_root(&mut self, root: std::path::PathBuf) {
        self.artifacts.store_root = Some(root);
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
        if let Some(ref dispatcher) = self.agents.dispatcher {
            mcp_manager.register_tools_into(dispatcher.registry());
        }
        *self.mcp.manager.write().expect("MCP slot poisoned") = Some(mcp_manager);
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
    fn refresh_mcp_prompt_commands(&mut self) {
        // `--disable-slash-commands` clears the registry; registering prompt
        // commands here anyway would resurrect them behind the flag's back.
        if self.options.no_slash_commands {
            return;
        }
        let Some(manager) = self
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
            if self.mcp.prompt_commands.contains(&command_name) {
                continue;
            }
            if self.commands.find(&command_name).is_some() {
                // Somebody else already owns this name; leave it alone but do
                // not try to register it on every refresh.
                self.mcp.prompt_commands.insert(command_name);
                continue;
            }

            let description = entry.prompt.description.clone().unwrap_or_else(|| {
                format!("MCP prompt '{}' from '{}'", entry.prompt.name, entry.server)
            });
            let name_static: &'static str = Box::leak(command_name.clone().into_boxed_str());
            let description_static: &'static str = Box::leak(description.into_boxed_str());
            let slot = Arc::clone(&self.mcp.manager);
            let server = entry.server.clone();
            let prompt_name = entry.prompt.name.clone();
            let declared = entry.prompt.arguments.clone();
            let handler = Arc::new(move |_ctx: &CommandContext, args: &[String]| {
                execute_mcp_prompt_command(&slot, &server, &prompt_name, &declared, args)
            });

            self.commands.register(SlashCommand::local(
                name_static,
                description_static,
                true,
                true,
                true,
                handler,
            ));
            self.mcp.prompt_commands.insert(command_name);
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
    fn run_mcp_command(&self, args: &[String]) -> CommandResult {
        let ctx = self.build_context();
        let mut result = self.commands.execute("mcp", &ctx, args);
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
        self.mcp.elicitation = Some(handler);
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
            &mut self.commands,
        );

        // If we have a primary tool executor and an engine, layer plugin fallback
        if let Some(ref dispatcher) = self.agents.dispatcher
            && let Some(ref mut engine) = self.session.engine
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

        self.plugins.manager = Some(plugin_manager);
    }

    // ─── CLI Configuration Builder Methods ──────────────────────────────────

    pub const fn with_skip_permissions(&mut self, skip: bool) {
        self.permissions.skip = skip;
    }

    pub const fn with_permission_mode(&mut self, mode: Option<PermissionMode>) {
        self.permissions.mode = mode;
    }

    /// Install Claude-compatible permission rules from settings.
    ///
    /// They are compiled against the session cwd once, by `apply_cli_config`.
    pub fn with_permission_rules(
        &mut self,
        permissions: Option<codape_config::PermissionsSettings>,
    ) {
        self.permissions.rules = permissions;
        self.permissions.rules_installed = false;
    }

    /// Lifecycle hooks from settings, installed by `apply_cli_config`.
    ///
    /// The `hooks` block was parsed into settings and then dropped: the engine
    /// kept its no-op executor, so a configured hook never ran. This is the
    /// value that gets loaded onto the engine.
    pub fn with_hooks(&mut self, hooks: Option<serde_json::Value>) {
        self.hooks.settings = hooks;
    }

    /// Attach the hook documents split by source tier (see
    /// [`ConfigService::resolve`](codape_config::settings::ConfigService::resolve)).
    ///
    /// When set, this supersedes [`with_hooks`](Self::with_hooks) at
    /// installation time.
    pub fn with_hook_layers(&mut self, layers: Option<codape_config::settings::HookLayers>) {
        self.hooks.layers = layers;
    }

    /// Emit the line-delimited protocol on stdout as the turn runs.
    ///
    /// This is the `stream-json` output format: one JSON object per line, for a
    /// host outside the process to read. There is no in-process subscriber to
    /// hand it to, and there is not meant to be one.
    pub fn with_protocol_sink(
        &mut self,
        sink: Option<codape_events::MessageSink<Box<dyn std::io::Write + Send + Sync>>>,
    ) {
        self.protocol_sink = sink;
    }

    /// Answer tool approvals over the stream-json control channel.
    ///
    /// The caller must only enable this when stdin is free for the host's
    /// `control_response` lines: in practice, `--print --output-format
    /// stream-json` with the prompt given positionally. Interactive sessions
    /// and a prompt read from stdin keep it off.
    pub const fn with_headless_permission_control(&mut self, enabled: bool) {
        self.permissions.headless_control = enabled;
    }

    /// Test accessor for the gate that
    /// [`with_headless_permission_control`](Self::with_headless_permission_control)
    /// sets.
    #[cfg(test)]
    pub(crate) const fn headless_permission_control(&self) -> bool {
        self.permissions.headless_control
    }

    pub const fn with_no_persistence(&mut self, no_persist: bool) {
        self.options.no_persistence = no_persist;
    }

    pub const fn with_no_slash_commands(&mut self, no_slash: bool) {
        self.options.no_slash_commands = no_slash;
    }

    /// Register Markdown commands discovered in `dirs`.
    ///
    /// Called once, after the built-ins and any plugin commands are in, so a
    /// file cannot shadow either. Later directories in `dirs` lose to earlier
    /// ones on a duplicate name, which is what makes project scope beat user
    /// scope when the orchestrator passes project first.
    ///
    /// Returns the names registered, for logging and tests.
    pub fn with_custom_command_dirs(&mut self, dirs: &[std::path::PathBuf]) -> Vec<String> {
        let mut registered = Vec::new();
        for dir in dirs {
            for name in codape_commands::custom_commands::register_markdown_commands(
                dir,
                &mut self.commands,
            ) {
                tracing::debug!(%name, dir = %dir.display(), "registered custom command");
                registered.push(name);
            }
        }
        registered
    }

    /// Adopt the skills found at startup.
    ///
    /// The list is what the model is told about: a skill nobody names is a
    /// tool the model only calls by guessing, and a guess that misses costs a
    /// round trip to learn what was available all along. Kept here rather than
    /// folded into `append_system_prompt` because it answers "what did this
    /// session discover" — per-turn information, rendered at submit time.
    pub fn with_skills(&mut self, skills: Vec<codape_plugins::skills::Skill>) {
        self.skills = skills;
    }

    pub fn with_json_schema(&mut self, schema: Option<String>) {
        self.options.json_schema = schema;
    }

    pub const fn with_max_budget_usd(&mut self, budget: Option<f64>) {
        self.options.max_budget_usd = budget;
    }

    pub const fn with_max_turns(&mut self, turns: Option<u32>) {
        self.options.max_turns = turns;
    }

    /// Seed the session's reasoning effort (`--effort`).
    ///
    /// The engine is the one that matters: it stamps the effort on every
    /// later request, so changing it in-session is the same call. This exists
    /// so a session that started with `--effort` and one that picked it from
    /// the picker behave identically afterwards.
    pub fn with_reasoning_effort(&mut self, effort: Option<&str>) {
        self.apply_reasoning_effort(effort);
    }

    /// Start the wall-clock budget the model is reminded of (`--time-budget`).
    ///
    /// The clock starts here rather than at process start: everything before
    /// this is setup that the model cannot influence, and a reminder that
    /// claims more time was already spent than the agent ever saw would push
    /// it to wrap up for the wrong reason.
    pub fn with_time_budget(&mut self, seconds: Option<u64>) {
        self.options.time_budget = seconds.map(|seconds| {
            (
                std::time::Instant::now(),
                std::time::Duration::from_secs(seconds),
            )
        });
    }

    /// Set the paths a headless run must produce (`--require-artifact`).
    pub fn with_required_artifacts(&mut self, paths: Vec<std::path::PathBuf>) {
        self.options.require_artifacts = paths;
    }

    /// Ask for a self-review pass before a headless run reports
    /// (`--verify-on-finish`).
    pub const fn with_verify_on_finish(&mut self, verify: bool) {
        self.options.verify_on_finish = verify;
    }

    /// Send each tool call's own input in stream-json frames
    /// (`--verbose-tool-input`).
    pub const fn with_verbose_tool_input(&mut self, verbose: bool) {
        self.options.verbose_tool_input = verbose;
    }

    /// A turn-end reminder for the artifacts the run owes and has not written.
    ///
    /// Returns one line per missing path. A directory that exists but is empty
    /// counts as missing: the deliverable is the file inside it, and stopping
    /// at the directory is the same non-delivery with more steps.
    fn missing_required_artifacts(&self) -> Vec<String> {
        let mut missing = Vec::new();
        for path in &self.options.require_artifacts {
            match std::fs::metadata(path) {
                Ok(meta) if meta.is_dir() => {
                    let empty =
                        std::fs::read_dir(path).is_ok_and(|mut entries| entries.next().is_none());
                    if empty {
                        missing.push(format!("{} (directory is empty)", path.display()));
                    }
                }
                Ok(meta) if meta.len() == 0 => {
                    missing.push(format!("{} (file is empty)", path.display()));
                }
                Ok(_) => {}
                Err(_) => missing.push(format!("{} (does not exist)", path.display())),
            }
        }
        missing
    }

    /// Configure the one-retry fallback model (`--fallback-model`).
    ///
    /// The engine retries the same request once when the primary model is
    /// unavailable, then continues the turn and session on the fallback.
    /// Works for interactive and headless sessions alike.
    pub fn with_fallback_model(&mut self, fallback: Option<ModelId>) {
        self.model.fallback_model.clone_from(&fallback);
        if let Some(ref mut engine) = self.session.engine {
            engine.set_fallback_model(fallback);
        }
    }

    /// Test accessor for the configured fallback model.
    #[cfg(test)]
    pub(crate) const fn fallback_model(&self) -> Option<&ModelId> {
        self.model.fallback_model.as_ref()
    }

    pub const fn with_replay_user_messages(&mut self, replay: bool) {
        self.options.replay_user_messages = replay;
    }

    pub const fn with_include_partial_messages(&mut self, include: bool) {
        self.options.include_partial_messages = include;
    }

    /// Startup preferences persisted in settings.
    ///
    /// `/vim` and `/statusline-setup` write these keys; without reading them
    /// back at startup the commands claimed to persist a preference that was
    /// never applied.
    /// Attach the session's telemetry handle (only when the user opted in).
    pub fn with_telemetry_handle(&mut self, handle: Option<codape_telemetry::TelemetryHandle>) {
        self.telemetry = handle;
    }

    /// Agent definitions contributed by active plugins.
    pub fn with_plugin_agents(&mut self, agents: Vec<(String, serde_json::Value)>) {
        self.plugins.agents = agents;
    }

    /// Components contributed by active plugins.
    ///
    /// Each map is name-keyed; the caller has already normalized the manifest
    /// shapes (see `PluginManager::plugin_*`).
    pub fn with_plugin_components(
        &mut self,
        themes: Vec<(String, serde_json::Value)>,
        output_styles: Vec<(String, serde_json::Value)>,
        workflows: std::collections::HashMap<String, String>,
        monitors: Option<serde_json::Value>,
        lsp_servers: Vec<(String, serde_json::Value)>,
        other: Vec<(String, Vec<String>)>,
    ) {
        self.plugins.themes = themes;
        self.plugins.output_styles = output_styles;
        if let Some(map) = self.plugins.workflows.as_ref() {
            let mut map = map
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            for (name, script) in workflows {
                map.insert(name, script);
            }
        }
        self.plugins.monitors = monitors;
        // The first configured server becomes the LSP tool's default. The
        // reference shape is `{command, args?, root_uri?}`; an `.lsp.json`
        // path was already read into this map by the plugin crate.
        let first_server = lsp_servers.iter().find_map(|(_, config)| {
            let command = config.get("command")?.as_str()?.to_string();
            let args = config
                .get("args")
                .and_then(serde_json::Value::as_array)
                .map(|args| {
                    args.iter()
                        .filter_map(|arg| arg.as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default();
            let root_uri = config
                .get("root_uri")
                .or_else(|| config.get("rootUri"))
                .and_then(serde_json::Value::as_str)
                .map(str::to_string);
            Some(PluginLspDefaults {
                command,
                args,
                root_uri,
            })
        });
        if first_server.is_some() {
            *self
                .plugins
                .lsp_defaults
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = first_server;
        }
        self.plugins.lsp_servers = lsp_servers;
        self.plugins.other_components = other;
    }

    pub fn with_startup_preferences(
        &mut self,
        vim_mode: Option<bool>,
        statusline_theme: Option<String>,
        statusline_format: Option<String>,
    ) {
        self.ui.settings_vim_mode = vim_mode;
        self.ui.settings_statusline_theme = statusline_theme;
        self.ui.settings_statusline_format = statusline_format;
    }

    /// Apply the output style `settings.json` recorded, as the run's default.
    ///
    /// Called after the plugin components are installed, because a style name
    /// may be one a plugin contributes. It fills its own slot, so it cannot
    /// displace a `--append-system-prompt` for this run; that flag outranks
    /// the style, the same precedence `-m` has over a `model` in settings, and
    /// the caller decides it (see `configure_repl`) because only there is a
    /// headless run's flag visible — headless folds the flag into the user
    /// prompt instead of the append slot, so the guard that lives here would
    /// never see it.
    ///
    /// A name that resolves to nothing is dropped rather than reported: the
    /// session is starting, the person is not looking at a command's output,
    /// and a style installed by a plugin that has since been removed is the
    /// ordinary way this happens. `handle_output_style_command` is where an
    /// unresolvable name is worth a sentence, because there it was just typed.
    pub fn with_startup_output_style(&mut self, style_name: Option<String>) {
        let Some(name) = style_name else {
            return;
        };
        if let Some(prompt) = self.output_style_prompt(&name) {
            self.session.effects.output_style_text = Some(prompt);
        }
    }

    /// Add a note the session owes the model on every turn.
    ///
    /// Used for the headless operating note. It has its own slot rather than
    /// sharing `append_system_prompt`: a `/style` typed during the run assigns
    /// that slot, and before this it erased the note, silently dropping a
    /// non-interactive run's "do not ask the user" instruction.
    pub fn with_system_note(&mut self, note: String) {
        self.session.effects.system_note = Some(match self.session.effects.system_note.take() {
            Some(existing) => format!("{existing}\n\n{note}"),
            None => note,
        });
    }

    /// The system prompt additions from every source, in the order they are
    /// owed: an explicit flag or command first, then the output style, then
    /// the note.
    ///
    /// The three used to share one slot, so whichever was applied last won —
    /// `/style` mid-session discarded an `--append-system-prompt`, and the
    /// headless note discarded a persisted style. Joining them here is what
    /// makes "independent" true rather than a comment.
    fn composed_append_prompt(&self) -> Option<String> {
        let parts = [
            self.session.effects.append_system_prompt.as_deref(),
            self.session.effects.output_style_text.as_deref(),
            self.session.effects.system_note.as_deref(),
        ]
        .into_iter()
        .flatten();
        let mut composed: Option<String> = None;
        for part in parts {
            match composed.as_mut() {
                Some(text) => {
                    text.push_str("\n\n");
                    text.push_str(part);
                }
                None => composed = Some(part.to_string()),
            }
        }
        composed
    }

    /// The prompt text a style name stands for, plugin copy first.
    ///
    /// Shared by `/style` and the startup application so the two cannot
    /// resolve one name to two different texts.
    fn output_style_prompt(&self, name: &str) -> Option<String> {
        if let Some((_, value)) = self
            .plugins
            .output_styles
            .iter()
            .find(|(style, _)| style == name)
        {
            return value.as_str().map(str::to_string).or_else(|| {
                for key in ["prompt", "content", "text"] {
                    if let Some(text) = value.get(key).and_then(serde_json::Value::as_str) {
                        return Some(text.to_string());
                    }
                }
                None
            });
        }
        crate::output_styles::built_in(name).map(|style| style.prompt.to_string())
    }

    /// Name the provider the welcome page reports.
    ///
    /// Set by the orchestrator from the same [`codape_core::provider_config::ProviderConfig`]
    /// it built the client from, so the page cannot name a provider the
    /// session is not talking to.
    pub fn with_provider_label(&mut self, label: String) {
        self.ui.provider_label = label;
    }

    pub fn with_betas(&mut self, betas: Vec<String>) {
        self.options.betas = betas;
    }

    /// Replace the base system prompt (`--system-prompt`).
    ///
    /// Interactive sessions receive this from the orchestrator's
    /// `configure_repl`;
    /// without the setter the flag was parsed and then silently ignored.
    pub fn with_system_prompt(&mut self, prompt: Option<String>) {
        self.session.effects.override_system_prompt = prompt;
    }

    /// Append text to the system prompt (`--append-system-prompt`).
    ///
    /// Independent of [`with_system_prompt`](Self::with_system_prompt): both
    /// may be set, in which case the replacement supplies the base prompt and
    /// this text is applied on top of it.
    pub fn with_append_system_prompt(&mut self, prompt: Option<String>) {
        self.session.effects.append_system_prompt = prompt;
    }

    /// The system-prompt effects, as the request will carry them.
    ///
    /// Returns `(replacement, appended)`. The appended side is the composed
    /// text — flag/command, style, then note — because that is what a turn
    /// actually sends; reporting only one slot would let a test pass on a
    /// combination the provider never sees.
    #[cfg(test)]
    pub(crate) fn system_prompt_effects_for_test(&self) -> (Option<&str>, Option<String>) {
        (
            self.session.effects.override_system_prompt.as_deref(),
            self.composed_append_prompt(),
        )
    }

    /// Attach pull-request context fetched for `--from-pr`.
    pub fn with_pr_context(&mut self, context: Option<String>) {
        self.options.pr_context = context;
    }

    /// Queue images to attach to the next turn (`--image`, or one attached
    /// before the loop starts).
    pub fn with_pending_images(&mut self, images: Vec<codape_core::types::ImageBlock>) {
        self.session.effects.pending_images.extend(images);
    }

    /// The feature flags resolved for this session.
    #[must_use]
    pub const fn feature_flags(&self) -> &codape_config::flags::FeatureFlags {
        &self.options.feature_flags
    }

    /// The command context, for tests outside this module.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn command_context_for_test(&self) -> codape_commands::CommandContext {
        self.build_context()
    }

    /// The hook documents split by source tier, as installed.
    #[cfg(test)]
    #[must_use]
    pub(crate) const fn hook_layers_for_test(
        &self,
    ) -> Option<&codape_config::settings::HookLayers> {
        self.hooks.layers.as_ref()
    }

    /// The capability set derived from the session's feature flags.
    #[must_use]
    pub const fn capabilities(&self) -> codape_config::flags::CapabilitySet {
        self.options.capabilities
    }

    pub const fn with_chrome_enabled(&mut self, enabled: bool) {
        self.options.chrome_enabled = enabled;
    }

    pub fn with_agent(&mut self, agent: Option<String>) {
        self.options.agent = agent;
    }

    /// Record whether `--model` was given explicitly.
    ///
    /// A named custom agent supplies a default model, but an explicit CLI
    /// choice is more specific and must win.
    pub const fn with_explicit_model_override(&mut self, explicit: bool) {
        self.model.explicit_model_override = explicit;
    }

    pub const fn with_worktree(&mut self, worktree: bool) {
        self.options.worktree = worktree;
    }

    pub fn with_fork_session(&mut self, fork: Option<String>) {
        self.options.fork_session = fork;
    }

    pub fn with_resume_session(&mut self, session_id: Option<String>) {
        self.options.resume_session = session_id;
    }

    pub fn with_from_pr(&mut self, from_pr: Option<String>) {
        self.options.from_pr = from_pr;
    }

    pub fn with_session_name(&mut self, name: Option<String>) {
        self.options.session_name = name;
    }

    pub fn with_add_dir(&mut self, dirs: Vec<String>) {
        self.options.add_dir = dirs;
    }

    pub fn with_input_format(&mut self, format: String) {
        self.options.input_format = format;
    }

    pub const fn with_tmux_enabled(&mut self, tmux: bool) {
        self.options.tmux_enabled = tmux;
    }

    pub fn with_debug_file(&mut self, path: Option<std::path::PathBuf>) {
        self.options.debug_file = path;
    }

    pub fn with_allowed_tools(&mut self, tools: Vec<String>) {
        self.session.effects.allowed_tools_override = Some(tools);
    }

    /// Apply all CLI configuration settings to the engine, dispatcher, and session.
    /// Must be called after `with_engine` (or `new`) and before `run_tui`/`run_headless`.
    pub fn apply_cli_config(&mut self) {
        // Persisted startup preferences come from settings, not from a flag.
        if let Some(vim_mode) = self.ui.settings_vim_mode {
            self.ui.vim_mode_enabled = vim_mode;
        }
        if let Some(ref theme) = self.ui.settings_statusline_theme {
            self.ui.current_theme = theme.clone();
        }
        self.reload_keybindings();

        // 0. Named custom agent. The orchestrator rejects unknown names before
        // the loop starts; applying the definition here makes the selection
        // affect the session prompt and tool whitelist rather than being
        // recorded and ignored. Explicit flags win: they are more specific
        // than the agent file.
        self.apply_agent_selection();
        // A definition's `max_tokens` wins, so this runs after the selection:
        // otherwise the environment would silently override a file the person
        // wrote for this session.
        self.apply_output_ceiling();
        self.apply_plugin_agents();

        // 1. Permission mode
        if self.permissions.skip {
            if let Some(ref mut engine) = self.session.engine {
                let checker = engine.permission_checker();
                let mut c = checker.lock().unwrap();
                c.set_mode(PermissionMode::BypassPermissions);
            }
        } else if let Some(mode) = self.permissions.mode
            && let Some(ref mut engine) = self.session.engine
        {
            let checker = engine.permission_checker();
            let mut c = checker.lock().unwrap();
            c.set_mode(mode);
        }

        // 1b. Settings-defined permission rules. Installed once, after the
        // mode, so a later `apply_cli_config` call does not duplicate them.
        if !self.permissions.rules_installed {
            let rules = self.permissions.rules.clone();
            if let (Some(rules), Some(engine)) = (rules, self.session.engine.as_ref()) {
                let checker = engine.permission_checker();
                let mut guard = checker.lock().unwrap();
                match codape_config::permission_rules::install_settings_rules(
                    &mut guard,
                    Some(&rules),
                    std::path::Path::new(&self.cwd),
                    None,
                ) {
                    Ok(count) => tracing::debug!("installed {count} permission rule(s)"),
                    Err(error) => {
                        tracing::warn!(%error, "permission rules were not installed");
                    }
                }
            }
            self.permissions.rules_installed = true;
        }

        // 2. Disable slash commands
        if self.options.no_slash_commands {
            self.commands.clear();
        }

        // 2b. Disable session persistence — clear memory stores so nothing writes to disk
        if self.options.no_persistence {
            self.memory.session_store = None;
            self.memory.long_term = None;
            self.memory.auto_dream = None;
            self.memory.team_sync = None;
            // The memory tools hold their own handle to the stores, so
            // dropping the fields above does not stop them writing.
            self.memory
                .writable
                .store(false, std::sync::atomic::Ordering::Relaxed);
            if let Some(ref mut engine) = self.session.engine {
                engine.clear_transcript_path();
            }
            tracing::info!("Session persistence disabled — memory stores cleared");
        } else if let Some(ref mut engine) = self.session.engine {
            // Compaction backs the transcript up before overwriting it, but
            // only when it knows where transcripts live. The CLI persists them
            // here; without this the engine's backup path stayed `None` and
            // the pre-compaction backup never ran.
            engine.set_transcript_path(crate::session_resume::transcript_dir(&self.cwd));
        }

        // 3. Chrome integration. The dispatcher is behind an Arc with clones
        // (the engine and the agent manager), so `Arc::get_mut` never succeeds;
        // the flag is shared instead and both listing and execution honour it.
        if let Some(ref dispatcher) = self.agents.dispatcher {
            dispatcher.set_chrome_enabled(self.options.chrome_enabled);
        }

        // 4. Session name / title
        if let Some(ref name) = self.options.session_name
            && let Some(ref mut engine) = self.session.engine
        {
            let mut session = engine.session().clone();
            session.title = Some(name.clone());
            engine.set_session(session);
        }

        // 5. Worktree mode
        //
        // This used to record the *current* directory as the active worktree,
        // with the current branch — so `--worktree` told the session it was
        // isolated while it went on working in the person's own checkout. It
        // creates one now, and the session is pointed at it. A failure is
        // reported rather than papered over: silently working in the checkout
        // is the thing the flag exists to prevent.
        if self.options.worktree {
            let previous = std::path::PathBuf::from(&self.cwd);
            self.enter_worktree_mode();
            // The hooks are installed later in this function; `set_cwd` fired
            // `CwdChanged` when there was no executor to receive it. Remember
            // the move so the install step can replay it.
            if self.cwd != previous.to_string_lossy() {
                self.ui.worktree_previous_cwd = Some(previous);
            }
        }

        // 6. Resume or fork an existing transcript into the current engine session
        if let Some(session_id) = self.options.resume_session.clone() {
            if let Err(err) = self.load_session_state(&session_id, true) {
                tracing::warn!("Failed to restore resumed session {session_id}: {err}");
            }
        } else if let Some(fork_id) = self.options.fork_session.clone()
            && let Err(err) = self.load_session_state(&fork_id, false)
        {
            tracing::warn!("Failed to load fork session {fork_id}: {err}");
        }

        // 7. Replay user messages from most recent session
        if self.options.replay_user_messages
            && let Some(ref mut engine) = self.session.engine
            && let Some(session_id) = session_resume::latest_session_id(&self.cwd)
            && let Ok(msgs) = session_resume::load_resume_messages(&self.cwd, &session_id)
        {
            let user_msgs: Vec<_> = msgs
                .into_iter()
                .filter(|m| matches!(m.role, codape_core::types::Role::User))
                .collect();
            let mut session = engine.session().clone();
            session.messages.extend(user_msgs);
            engine.set_session(session);
        }

        // 8. `--add-dir`: grant access, and show the model what is there.
        //
        // The listing alone used to be the whole effect, which told the model
        // a directory existed and then refused the first edit inside it. The
        // dispatcher now folds these roots into every sandbox policy it
        // builds, so the grant and the listing agree.
        if !self.options.add_dir.is_empty() {
            let roots: Vec<std::path::PathBuf> = self
                .options
                .add_dir
                .iter()
                .map(std::path::PathBuf::from)
                .collect();
            // The list is shared rather than copied so a dispatcher built
            // later — this session's own, or a sub-agent's — is granted the
            // same roots without having to be told again. Resolving through
            // the same helper keeps the recorded list and the dispatcher's
            // identical.
            codape_tools::set_shared_sandbox_roots(&self.extra_sandbox_roots, roots);
        }
        for dir in &self.options.add_dir {
            let path = std::path::Path::new(dir);
            if path.exists() && path.is_dir() {
                let listing = Self::list_directory_contents(path);
                self.session
                    .effects
                    .extra_context
                    .push(format!("Directory listing for {dir}:\n{listing}"));
            }
        }

        // The read gate shares the dispatcher's roots: reads stay inside the
        // working directory (after any worktree move) plus `--add-dir`.
        // Without this the read tools auto-allowed anything on the machine,
        // which is the first half of the prompt-injection exfiltration chain.
        if let Some(ref mut engine) = self.session.engine {
            let checker = engine.permission_checker();
            let mut c = checker.lock().unwrap();
            let mut roots = vec![std::path::PathBuf::from(&self.cwd)];
            roots.extend(self.options.add_dir.iter().map(std::path::PathBuf::from));
            c.set_read_roots(roots);
        }

        // 9. Beta feature flags. `--betas` is a real overlay on the
        // environment-provided flags: it resolves into this session's
        // `FeatureFlags` and `CapabilitySet`. A typo is a startup failure, not
        // a warning, because silently dropping a mistyped name looks identical
        // to the flag not existing.
        if !self.options.betas.is_empty() {
            let raw = self.options.betas.join(",");
            let mut flags = codape_config::flags::FeatureFlags::from_env();
            match flags.apply_comma_list(&raw) {
                Ok(()) => {
                    self.options.feature_flags = flags;
                    self.options.capabilities = self.options.feature_flags.capabilities();
                    tracing::info!(
                        capabilities = ?self.options.capabilities,
                        "--betas applied to the session capability set"
                    );
                }
                Err(error) => {
                    let message = format!("--betas: {error}");
                    eprintln!("{message}");
                    self.setup_error = Some(message);
                    self.running = false;
                }
            }
        }

        // 9. Inert flags. These names are accepted for configuration
        // compatibility but nothing in this build reads them; saying so once
        // at startup is better than letting `--betas` imply an effect it does
        // not have.
        for flag in self.options.feature_flags.inert_flags() {
            tracing::warn!(
                flag,
                "feature flag is accepted for compatibility but has no effect in this build"
            );
            // Tracing defaults to `off`, so a user who just passed an inert
            // flag would otherwise see nothing at all.
            eprintln!(
                "warning: feature flag '{flag}' is accepted for compatibility but has no effect in this build"
            );
        }

        // 9a. The dispatcher and the Workflow tool were built before `--betas`
        // was resolved. Both bits are shared, so the session's final flag set
        // still decides whether the tools are offered and callable.
        self.workflow_enabled.store(
            self.options.feature_flags.workflow_scripts,
            std::sync::atomic::Ordering::Relaxed,
        );
        if let Some(dispatcher) = &self.agents.dispatcher {
            dispatcher.set_feature_flags(self.options.feature_flags.clone());
            // Whether the provider takes over web search depends on more than
            // the flag — the endpoint has to be able to run a server tool — so
            // the dispatcher is told what the engine will actually send.
            // Retiring the local pair for a declaration that never goes out
            // would leave the session with no search at all.
            let declares = self
                .session
                .engine
                .as_ref()
                .is_some_and(codape_core::QueryEngine::declares_server_tools);
            dispatcher.set_provider_web_tools(declares);
        }

        // 9b. Context-window overrides. The engine already honors the
        // environment, client-data file and built-in table; settings and
        // experiment values are only reachable here, where both are resolved.
        if let Some(ref mut engine) = self.session.engine {
            let resolver = codape_core::types::ContextWindowResolver::from_env_and_client_data()
                .with_settings(self.options.context_window_settings.clone())
                .with_experiment(self.options.feature_flags.experiment_context_windows());
            engine.set_context_window_resolver(resolver);
            // A window the provider states should be waiting for the next
            // session instead of being learned by a rejection every time.
            // Off in a unit-test build: those run against whatever config home
            // the developer happens to have, and a test must not edit it.
            engine.set_persist_learned_context_window(!cfg!(test));
        }

        // 9c. Engine flag behaviours. `coordinator_mode` and `history_snip`
        // are engine behaviours the engine exposes setters for; the session's
        // flag set is only final here, after `--betas` has been applied.
        if let Some(ref mut engine) = self.session.engine {
            let memory_base = std::path::PathBuf::from(&self.cwd)
                .join(".codape")
                .join("memory");
            apply_engine_flag_behaviours(engine, &self.options.feature_flags, Some(&memory_base));
        }

        // 9d. Auto-dream. The manager is built at construction, before `--betas`
        // is resolved, so the flag is applied here. With `auto_dream` off there
        // is no dream manager and `/auto-dream` reports as much instead of
        // starting a background consolidation the user did not ask for.
        if !self.options.feature_flags.auto_dream {
            self.memory.auto_dream = None;
        }

        // 10. Pull-request context. The orchestrator fetches this before the
        // REPL exists; the fallback here keeps a direct `with_from_pr` caller
        // honest, and a fetch failure stops startup rather than continuing
        // without the context the flag promised.
        if self.options.pr_context.is_none()
            && let Some(ref url) = self.options.from_pr
        {
            match crate::from_pr::fetch(url) {
                Ok(context) => self.options.pr_context = Some(context.block),
                Err(error) => {
                    let message = format!("--from-pr: {error:#}");
                    eprintln!("{message}");
                    self.setup_error = Some(message);
                    self.running = false;
                }
            }
        }
        if let Some(ref context) = self.options.pr_context {
            self.session.effects.extra_context.push(context.clone());
        }

        if self.options.tmux_enabled {
            tracing::debug!("tmux session/title was applied before startup");
        }

        // 12. Every flag with a product path has been applied above (workflow,
        // dispatcher, auto-dream, and the dispatcher's own tool gates). The
        // compatibility-only names were already warned about in step 9; there
        // is nothing else to install here.

        // 14. Debug file — log that it would be configured
        if let Some(ref debug_path) = self.options.debug_file {
            tracing::info!("Debug output file configured: {debug_path:?}");
        }

        // 15. Lifecycle hooks
        //
        // The hooks crate was complete and never installed: the engine kept the
        // no-op executor it is built with, so a `hooks` block in settings.json
        // was parsed, validated, and then did nothing whatsoever. This is the
        // call that makes a configured event actually fire.
        //
        // Hooks from user/project settings come from a source a repository can
        // write, so they are loaded in the `Core` tier. Managed hooks come from
        // an administrator-controlled carrier and are loaded separately as
        // `Managed`, ahead of every core hook regardless of priority. The two
        // documents are never combined first: doing that would either demote
        // the managed hooks or run them twice.
        //
        // `self.hooks.layers` is the resolved split. `self.hooks.settings`
        // alone is the compatibility path for a hand-built `Settings` (and for
        // callers of `with_hooks`), where the merged value is treated as core.
        let mut hook_sources: Vec<(codape_hooks::HookTier, serde_json::Value)> = Vec::new();
        if let Some(layers) = self.hooks.layers.as_ref() {
            if let Some(value) = &layers.managed {
                hook_sources.push((codape_hooks::HookTier::Managed, value.clone()));
            }
            if let Some(value) = &layers.plugin {
                hook_sources.push((codape_hooks::HookTier::Plugin, value.clone()));
            }
            if let Some(value) = &layers.core {
                hook_sources.push((codape_hooks::HookTier::Core, value.clone()));
            }
        } else if let Some(hooks) = &self.hooks.settings {
            hook_sources.push((codape_hooks::HookTier::Core, hooks.clone()));
        }

        // 15a. `agent_triggers` gates the agent-kind hook path. An `agent` hook
        // is an agentic verifier the session runs with its own model, which is
        // exactly the "agent trigger" the flag names. With the flag off those
        // entries are dropped before the registry sees them, so a configured
        // agent hook cannot run; the other four kinds are untouched. Saying so
        // out loud keeps a silently-dropped hook from looking like one that ran.
        let mut skipped_agent_hooks = 0;
        if !self.options.feature_flags.agent_triggers {
            for (_, value) in &mut hook_sources {
                let (filtered, skipped) = strip_agent_hooks(value);
                *value = filtered;
                skipped_agent_hooks += skipped;
            }
        }
        if skipped_agent_hooks > 0 {
            tracing::warn!(
                count = skipped_agent_hooks,
                "agent hooks skipped: the 'agent_triggers' feature flag is off"
            );
            eprintln!(
                "warning: skipped {skipped_agent_hooks} agent hook(s): the 'agent_triggers' \
                 feature flag is off (enable it with --betas agent_triggers)"
            );
        }

        let mut installed_hook_count = 0;
        // Mods are hooks too: a session with `CODAPE_MODS` but no settings
        // hooks must still build the registry and attach the JS executor.
        if !hook_sources.is_empty() || codape_mods::is_enabled() {
            let hook_count: usize = hook_sources
                .iter()
                .map(|(_, value)| count_configured_hooks(value))
                .sum();
            if let Some(ref mut engine) = self.session.engine {
                match codape_hooks::HookRegistry::from_settings_sources(
                    hook_sources.iter().map(|(tier, value)| (*tier, value)),
                ) {
                    Ok(registry) => {
                        // What `/hooks` lists. Captured here because the
                        // executor is a trait object from the next line on and
                        // cannot be asked for its contents.
                        self.hook_details = registry
                            .configured()
                            .into_iter()
                            .map(|hook| {
                                format!(
                                    "{:?} {} ({}): {}",
                                    hook.tier,
                                    hook.event,
                                    format!("{:?}", hook.kind).to_lowercase(),
                                    hook.label()
                                )
                            })
                            .collect();
                        // Three kinds — `prompt`, `agent`, `mcp_tool` — need a
                        // model client and the tool registry, which the hooks
                        // crate cannot reach. Without this they load and then
                        // fail, which denies on a gating event.
                        let mut registry = registry;
                        if let (Some(api), Some(dispatcher)) = (
                            self.session.api_client.as_ref(),
                            self.agents.dispatcher.as_ref(),
                        ) {
                            registry.set_action_runner(Arc::new(
                                crate::hook_actions::SessionHookActionRunner::new(
                                    api.clone_box(),
                                    Arc::clone(dispatcher)
                                        as Arc<dyn crate::hook_actions::HookToolCaller>,
                                    self.model.current.clone(),
                                ),
                            ));
                        }
                        // A `command` hook running with `stream: true` can
                        // ask the session a question. Without a handler every
                        // request was answered `-32601`; this one answers the
                        // read-only session facts and refuses the rest.
                        let session_cwd = engine.session().cwd.clone();
                        let session_id = engine.session().session_id.to_string();
                        let session_model = engine.model().clone();
                        // Captured before the two values move into the request
                        // handler: a mod's read-only `$` sees these facts.
                        let permission_mode = engine.permission_checker().lock().map_or_else(
                            |poisoned| poisoned.into_inner().mode(),
                            |checker| checker.mode(),
                        );
                        // The surface the session is presented in. Codape
                        // ships the terminal; registering it here is what
                        // makes its id and capabilities reach mods through
                        // `e.surface` / `e.surfaceCapabilities`.
                        let mut surfaces = codape_core::surface::SurfaceRegistry::new();
                        if let Err(error) =
                            surfaces.register(Arc::new(codape_ui::surface::TerminalSurface::new()))
                        {
                            tracing::warn!(%error, "could not register the terminal surface");
                        }
                        let mod_session = codape_mods::ModSession {
                            cwd: session_cwd.to_string_lossy().to_string(),
                            model: session_model.0.clone(),
                            permission_mode: format!("{permission_mode:?}"),
                            surface: surfaces
                                .active_descriptor()
                                .unwrap_or_else(codape_core::surface::SurfaceDescriptor::terminal),
                        };
                        registry.set_request_handler(Arc::new(
                            crate::hook_actions::SessionHookRequestHandler::new(
                                session_cwd,
                                session_id,
                                session_model,
                                engine.permission_checker(),
                            ),
                        ));
                        // In-process JavaScript mods (opt-in via `CODAPE_MODS`
                        // or `CODAPE_MODS_DIR`): their hooks run first, then
                        // the hooks from settings.
                        let inner = registry.into_executor();
                        let hooks: Arc<dyn codape_core::hook_executor::HookExecutor + Send + Sync> =
                            match codape_mods::JsHookExecutor::load_from_env(
                                mod_session,
                                Some(Arc::clone(&inner)
                                    as Arc<
                                        dyn codape_core::hook_executor::HookExecutor + Send + Sync,
                                    >),
                            ) {
                                Some(Ok(executor)) => {
                                    // One startup line. The hashes come from
                                    // the load report and are informational:
                                    // there is no signature or trust store.
                                    let line = mods_startup_line(
                                        executor.load_report(),
                                        executor.runtime().dir(),
                                    );
                                    tracing::info!("{line}");
                                    eprintln!("{line}");
                                    self.mods.ui_handle = Some(executor.ui_handle());
                                    self.mods.submit_queue = executor.submit_queue();
                                    Arc::new(executor)
                                }
                                Some(Err(error)) => {
                                    tracing::warn!("mods were not loaded: {error}");
                                    inner
                                }
                                None => inner,
                            };
                        engine.set_hooks(Arc::clone(&hooks));
                        // The hooks fired from inside a tool (`WorktreeCreate`,
                        // `TaskCompleted`) and from a sub-agent (`SubagentStart`,
                        // `SubagentStop`, `TeammateIdle`) cannot reach the
                        // engine's executor: the tool dispatcher and the agent
                        // manager each hold their own reference. Installing the
                        // same executor on all three is what makes a configured
                        // hook on those events run at all.
                        // Trait upcasting drops the auto-trait bounds the
                        // engine's setter names; the executor is still one
                        // allocation.
                        let plain: Arc<dyn codape_core::hook_executor::HookExecutor> =
                            Arc::clone(&hooks) as _;
                        if let Some(ref dispatcher) = self.agents.dispatcher {
                            dispatcher.set_hooks(Arc::clone(&plain));
                            // `--worktree` moved the session before this point,
                            // when no executor existed to hear `CwdChanged`.
                            // Replay that one move now.
                            if let Some(previous) = self.ui.worktree_previous_cwd.take() {
                                dispatcher.refire_cwd_changed(previous);
                            }
                        }
                        if let Some(ref manager) = self.agents.manager {
                            if let Ok(mut manager) = manager.try_lock() {
                                manager.set_hooks(Arc::clone(&plain));
                            } else {
                                tracing::warn!(
                                    "the sub-agent manager was busy; sub-agent hooks are not installed"
                                );
                            }
                        }
                        installed_hook_count = hook_count;
                    }
                    Err(e) => tracing::warn!("hooks in settings were not loaded: {e}"),
                }
            }
        }
        self.hooks.active = installed_hook_count;
    }

    /// Read `keybindings.json` over the built-in defaults.
    ///
    /// The config home comes first and the project second, so a repository can
    /// adjust what the user set without loosening it. Both files are optional,
    /// and a broken one costs only itself: the defaults still apply and every
    /// problem is kept as a note for `/keybindings` rather than failing the
    /// startup of a session that would otherwise work.
    fn reload_keybindings(&mut self) {
        let home_file = codape_config::config_home().join("keybindings.json");
        let project_file = std::path::Path::new(&self.cwd).join(".codape/keybindings.json");
        let loaded = codape_ui::keybindings::KeyBindings::load(&[&home_file, &project_file]);
        for note in &loaded.notes {
            // Validation problems are warnings to the person who wrote the
            // file, not reasons to start without keys.
            tracing::warn!(note, "keybindings.json");
        }
        self.ui.keybinding_notes = loaded.notes;
        self.ui.keybinding_sources = loaded.sources;
        self.ui.keybindings = loaded.bindings;
    }

    /// Apply the named custom agent selected with `--agent`.
    ///
    /// The definition's system prompt replaces the default prompt unless a
    /// `--system-prompt` was supplied. Its tool whitelist is applied unless
    /// `--allowed-tools` already provided one; an explicitly empty list is
    /// still a whitelist (it denies every tool), so it wins too. Resolution
    /// should already have succeeded in the orchestrator; a failure here is
    /// logged rather than silently running the default agent.
    /// Register agent definitions contributed by active plugins.
    fn apply_plugin_agents(&self) {
        if self.plugins.agents.is_empty() {
            return;
        }
        let Some(manager) = self.agents.manager.as_ref() else {
            return;
        };
        for (name, value) in &self.plugins.agents {
            let mut value = value.clone();
            if value
                .get("name")
                .and_then(serde_json::Value::as_str)
                .is_none()
                && let Some(object) = value.as_object_mut()
            {
                object.insert("name".to_string(), serde_json::Value::String(name.clone()));
            }
            match serde_json::from_value::<codape_agents::CustomAgentDef>(value) {
                Ok(definition) => {
                    if let Ok(mut manager) = manager.try_lock() {
                        manager.register_custom_agent(definition);
                    } else {
                        tracing::warn!(
                            agent = %name,
                            "plugin agent definition skipped: the agent manager is busy"
                        );
                    }
                }
                Err(error) => tracing::warn!(
                    agent = %name,
                    %error,
                    "plugin agent definition is not a valid custom agent"
                ),
            }
        }
    }

    fn apply_agent_selection(&mut self) {
        let Some(name) = self.options.agent.clone() else {
            return;
        };
        match crate::agent_selection::resolve_agent_at(&name, std::path::Path::new(&self.cwd)) {
            Ok(agent) => self.apply_resolved_agent(agent),
            Err(error) => tracing::warn!("--agent was not applied: {error}"),
        }
    }

    /// Merge a resolved agent definition into the session effects.
    ///
    /// Split from [`Self::apply_agent_selection`] so the precedence rules can
    /// be tested without reading the user's `~/.codape/agents/`.
    fn apply_resolved_agent(&mut self, agent: crate::agent_selection::ResolvedAgent) {
        if self.session.effects.override_system_prompt.is_none() {
            self.session.effects.override_system_prompt = Some(agent.system_prompt);
        }
        if self.session.effects.allowed_tools_override.is_none() && !agent.allowed_tools.is_empty()
        {
            self.session.effects.allowed_tools_override = Some(agent.allowed_tools);
        }

        // Resource defaults from the definition apply unless the person chose
        // otherwise on the command line. `--model` is the only CLI override;
        // the definition's limit beats both the engine default and
        // `CODAPE_MAX_TOKENS`, so the flag recorded here protects it from
        // [`Self::apply_output_ceiling`].
        if !self.model.explicit_model_override
            && let Some(model) = agent.model
        {
            self.model.current = ModelId(model);
        }
        if let Some(max_tokens) = agent.max_tokens.filter(|limit| *limit > 0) {
            self.model.max_tokens = max_tokens;
            self.model.max_tokens_from_agent = true;
        }
        if let Some(ref mut engine) = self.session.engine {
            engine.set_model(self.model.current.clone());
            engine.set_max_tokens(self.model.max_tokens);
        }
    }

    /// Switch the session to `model`, on the REPL and on the engine.
    ///
    /// The engine owns the model a request is built from, and it is moved out
    /// into the turn task and handed back afterwards. Writing only
    /// `self.model.current` left the engine on whatever it was constructed
    /// with, so `/model` printed the new name while every later request in
    /// that session still carried the old one. The two are set together here
    /// because they are one value.
    fn set_model(&mut self, model: ModelId) {
        self.model.current = model.clone();
        if let Some(ref mut engine) = self.session.engine {
            engine.set_model(model);
        }
        // Sub-agents inherit the session model when their definition names
        // none, so a switch has to reach the manager too. This is best-effort:
        // a manager locked by a spawn in flight keeps the model it had, and the
        // next switch reaches it.
        if let Some(manager) = self.agents.manager.as_ref()
            && let Ok(mut manager) = manager.try_lock()
        {
            manager.set_model(self.model.current.clone());
        }
    }

    /// Open the model and effort chooser.
    ///
    /// The list is the alias table's families plus whatever model the session
    /// is actually on, so a session started on a provider-specific id can
    /// still see and keep it.
    fn open_model_picker(&self, ui_state: &mut codape_ui::state::UiState) {
        let current = self.model.current.0.clone();
        let mut models = vec![ModelId::opus().0, ModelId::sonnet().0, ModelId::haiku().0];
        if !models.contains(&current) {
            models.insert(0, current.clone());
        }
        let picker = codape_ui::overlay::ModelPicker::new(
            models,
            &current,
            self.model
                .reasoning_effort
                .map(|effort| effort.as_str().to_string()),
        );
        ui_state
            .overlays
            .push(codape_ui::overlay::Overlay::ModelPicker(picker));
    }

    /// Open a one-line field whose answer is a roster name.
    ///
    /// `initial` is what the field starts with — the current name for a rename,
    /// nothing for a group. Clearing it to empty and pressing Enter is how the
    /// name is taken off, which is why the field's emptiness has to mean "none"
    /// rather than "a name of zero characters".
    fn open_agent_name_field(
        id: &str,
        prompt: &str,
        initial: &str,
        kind: &str,
        ui_state: &mut codape_ui::state::UiState,
    ) {
        ui_state
            .overlays
            .push(codape_ui::overlay::Overlay::TextInput(
                codape_ui::overlay::TextInput::new(prompt, initial, format!("{kind}:{id}")),
            ));
    }

    /// Record what a roster field was answered with.
    ///
    /// The key is `<rename|group>:<agent-id>` — the same split the rows use —
    /// so the dialog does not need its own overlay variant for each question.
    /// An empty answer removes the name or group rather than storing one, and
    /// a removal that removes nothing still says so: silence after Enter reads
    /// as a keypress the session did not receive.
    fn save_roster_name(
        &mut self,
        key: &str,
        text: &str,
        ui_state: &mut codape_ui::state::UiState,
    ) {
        let Some((kind, id)) = key.split_once(':') else {
            return;
        };
        let id = id.to_string();
        let value = crate::session_lists::clean_name(text);
        match kind {
            "rename" => {
                if let Some(name) = &value {
                    self.agents.agent_names.insert(id.clone(), name.clone());
                    ui_state
                        .notifications
                        .success(format!("Agent {id} is now called {name}."));
                } else {
                    self.agents.agent_names.remove(&id);
                    ui_state
                        .notifications
                        .info(format!("Agent {id} goes by its id again."));
                }
            }
            "group" => {
                if let Some(group) = &value {
                    self.agents.agent_groups.insert(id.clone(), group.clone());
                    ui_state
                        .notifications
                        .success(format!("Agent {id} is in group {group}."));
                } else {
                    self.agents.agent_groups.remove(&id);
                    ui_state
                        .notifications
                        .info(format!("Agent {id} is in no group."));
                }
            }
            _ => {}
        }
    }

    /// Open the reasoning-effort slider on the session's current level.
    ///
    /// The model picker can change this too, but that dialog asks a question
    /// with two answers. The slider is the one-answer version: the moment a
    /// turn is slower than the person wants, or a problem looks harder than
    /// the level they are on.
    fn open_effort_slider(&self, ui_state: &mut codape_ui::state::UiState) {
        let slider = codape_ui::overlay::EffortSlider::new(
            self.model
                .reasoning_effort
                .map(|effort| effort.as_str().to_string()),
        );
        ui_state
            .overlays
            .push(codape_ui::overlay::Overlay::EffortSlider(slider));
    }

    /// Set the session's reasoning effort, on the REPL and on the engine.
    ///
    /// The engine is where it takes effect: it builds a fresh request context
    /// per turn, so a value set here reaches the next request even though the
    /// client was built at startup. `None` turns thinking back off, which is
    /// what the picker's "off" entry means.
    fn apply_reasoning_effort(&mut self, effort: Option<&str>) {
        let parsed = effort.and_then(codape_core::api_client::ReasoningEffort::parse);
        self.model.reasoning_effort = parsed;
        if let Some(ref mut engine) = self.session.engine {
            engine.set_reasoning_effort(parsed);
        }
    }

    /// `/effort` — report the session's effort with no argument, set it with one.
    ///
    /// The set path goes through `apply_reasoning_effort`, which is the same
    /// call the picker makes, so the two cannot disagree about what an effort
    /// level is.
    fn apply_effort_command(&mut self, args: &[String], ui_state: &mut codape_ui::state::UiState) {
        match args.first().map(|arg| arg.to_lowercase()) {
            None => {
                let current = self
                    .model
                    .reasoning_effort
                    .map_or_else(|| "off".to_string(), |effort| effort.as_str().to_string());
                ui_state.notifications.info(format!(
                    "Reasoning effort: {current} (off|low|medium|high|xhigh|max)"
                ));
            }
            Some(level) if level == "off" || level == "none" => {
                self.apply_reasoning_effort(None);
                ui_state.notifications.success("Reasoning effort: off");
            }
            Some(level) => {
                if codape_core::api_client::ReasoningEffort::parse(&level).is_some() {
                    self.apply_reasoning_effort(Some(&level));
                    ui_state
                        .notifications
                        .success(format!("Reasoning effort: {level}"));
                } else {
                    ui_state.notifications.warn(format!(
                        "Unknown effort '{level}': expected off, low, medium, high, xhigh or max"
                    ));
                }
            }
        }
    }

    /// Apply `CODAPE_MAX_TOKENS`, clamped to half the model's context window.
    ///
    /// A named agent definition that set its own limit wins: the environment
    /// is ambient, the definition was written for this session.
    ///
    /// The clamp is what keeps a raised ceiling safe. A request carries
    /// `input + max_tokens`, and a ceiling at or above the whole window fails
    /// on the very first request — before compaction has anything to compact,
    /// so there is no recovery path. Half the window is the boundary between
    /// "rejected once and recoverable by compacting" and "no context size
    /// would make this request acceptable".
    ///
    /// A ceiling above the compaction reserve does cost something: a request
    /// sent at the `auto` line can be rejected, learned from, compacted, and
    /// retried. That is the price of asking for more output room than the
    /// default reserve accounts for, and it is why this is opt-in rather than
    /// the default.
    fn apply_output_ceiling(&mut self) {
        if self.model.max_tokens_from_agent {
            return;
        }
        // The engine already knows its window through the resolver the CLI
        // installed, which also covers settings and experiment values. A
        // `ReplLoop` built without an engine only has the environment and the
        // built-in table, which is the next best thing.
        let window = match self.session.engine {
            Some(ref engine) => engine.context_window(),
            None => crate::output_ceiling::window_for(&self.model.current),
        };
        let ceiling =
            crate::output_ceiling::resolve_ceiling(QueryEngine::DEFAULT_MAX_TOKENS, window);
        self.model.max_tokens = ceiling;
        if let Some(ref mut engine) = self.session.engine {
            engine.set_max_tokens(ceiling);
        }
    }

    /// Create a worktree and move the session into it.
    ///
    /// The base is the session's configured directory (`--directory` or the
    /// process cwd), not `std::env::current_dir()`: the two differ whenever a
    /// caller configured the session explicitly, and using the process cwd
    /// created the worktree from the wrong repository.
    fn enter_worktree_mode(&mut self) {
        let base = std::path::PathBuf::from(&self.cwd);
        self.enter_worktree_mode_for(&base);
    }

    /// The same, for a named repository.
    ///
    /// Split out because the flag works from the process's working directory,
    /// which a test cannot change.
    fn enter_worktree_mode_for(&mut self, base: &std::path::Path) {
        use codape_core::worktree::{WorktreeConfig, WorktreeManager};

        let base = base.to_path_buf();

        let config = WorktreeConfig {
            base_dir: base.join(".codape").join("worktrees"),
            ..WorktreeConfig::default()
        };
        let mut manager = WorktreeManager::new(config);
        let created = match manager.create_worktree(&base, None) {
            Ok(created) => created,
            Err(error) => {
                // The alternative is pretending, which is what this used to do.
                tracing::error!(
                    "could not create a worktree for --worktree: {error} — refusing to run \
                     isolated-mode work in the checkout instead"
                );
                let message = format!(
                    "could not create a worktree: {error}\n\
                     --worktree isolates the session in its own checkout; without one the \
                     session would edit this checkout, so it has stopped."
                );
                eprintln!("{message}");
                // Headless mode does not read `running`; `run_headless` checks
                // this instead, so a failed `--worktree` cannot fall back to
                // the original checkout in `-p` mode.
                self.setup_error = Some(message);
                self.running = false;
                return;
            }
        };

        if let Some(ref mut engine) = self.session.engine {
            let mut session = engine.session().clone();
            session.active_worktree = Some(codape_core::state::WorktreeState {
                path: created.path.clone(),
                base: created.branch.clone(),
                has_changes: false,
            });
            // The engine builds the model's prompt context from `session.cwd`,
            // so leaving it at the original checkout would tell the model to
            // work there while the tools ran in the worktree.
            session.cwd.clone_from(&created.path);
            engine.set_session(session);
        }

        // The tools have to run there too, or the session is isolated in name
        // only.
        if let Some(ref dispatcher) = self.agents.dispatcher {
            dispatcher.set_cwd(created.path.clone());
        }
        self.cwd = created.path.to_string_lossy().to_string();
        tracing::info!(
            worktree = %created.path.display(),
            branch = %created.branch,
            "--worktree: the session runs in a worktree of its own"
        );
    }

    /// List directory contents as a simple string.
    fn list_directory_contents(path: &std::path::Path) -> String {
        let mut entries = Vec::new();
        if let Ok(dir) = std::fs::read_dir(path) {
            for entry in dir.flatten() {
                let name = entry.file_name().to_string_lossy().to_string();
                let meta = entry.metadata();
                let kind = meta
                    .as_ref()
                    .map_or("?", |m| if m.is_dir() { "d" } else { "f" });
                entries.push(format!("  [{kind}] {name}"));
            }
        }
        entries.join("\n")
    }

    fn current_session_id(&self) -> Option<String> {
        self.session
            .engine
            .as_ref()
            .map(|engine| engine.session().session_id.to_string())
    }

    fn current_session_title(&self) -> Option<String> {
        self.session
            .engine
            .as_ref()
            .and_then(|engine| engine.session().title.clone())
    }

    fn load_session_state(
        &mut self,
        session_id: &str,
        replace_session_id: bool,
    ) -> std::result::Result<
        (
            Vec<codape_core::types::Message>,
            Option<session_resume::InteractiveResumeSnapshot>,
        ),
        String,
    > {
        let messages = session_resume::load_resume_messages(&self.cwd, session_id)
            .map_err(|e| e.to_string())?;
        let snapshot = session_resume::load_snapshot(&self.cwd, session_id);

        if let Some(ref mut engine) = self.session.engine {
            let mut session = engine.session().clone();
            if replace_session_id && let Ok(parsed) = uuid::Uuid::parse_str(session_id) {
                session.session_id = parsed;
            }
            session.messages.clone_from(&messages);
            if session.title.is_none() {
                session.title = snapshot
                    .as_ref()
                    .and_then(|state| state.session_title.clone());
            }
            engine.set_session(session);
        }

        self.history = messages
            .iter()
            .filter_map(|message| match (&message.role, &message.content) {
                (
                    codape_core::types::Role::User,
                    codape_core::types::MessageContent::Text(text),
                ) => Some(text.clone()),
                _ => None,
            })
            .collect();

        Ok((messages, snapshot))
    }

    /// Report background work the previous session left behind, and settle it.
    ///
    /// The reference re-attaches to a job because its jobs are separate
    /// processes with recorded PIDs. Codape's run inside this one, so there is
    /// nothing to re-attach to; the honest half is to say what was interrupted
    /// instead of dropping it silently.
    fn adopt_background_jobs(&self, ui_state: &mut codape_ui::state::UiState) {
        for text in self.background_job_notifications() {
            ui_state.messages.push(codape_ui::message_list::Message {
                role: codape_ui::message_list::MessageRole::System,
                content: text.into(),
                tool_name: None,
                streaming: false,
                folded: false,
                image: None,
            });
        }
    }

    /// Settle jobs the previous session left behind and return what to tell
    /// the user.
    ///
    /// Both entry paths adopt: a headless start used to skip this entirely, so
    /// a record that still claimed to be running stayed that way and nobody
    /// was told it had been interrupted.
    fn background_job_notifications(&self) -> Vec<String> {
        let session_id = self
            .current_session_id()
            .unwrap_or_else(|| "unknown".to_string());
        let store = codape_core::JobStore::new(&self.cwd);
        let adopted = match codape_core::adopt_for_session(
            &store,
            codape_core::task::now_ms(),
            &session_id,
        ) {
            Ok(adopted) => adopted,
            Err(error) => {
                tracing::warn!("could not read the background job records: {error}");
                return Vec::new();
            }
        };
        adopted
            .notifications
            .into_iter()
            .map(|notification| notification.text)
            .collect()
    }

    fn persist_interactive_snapshot(&self, ui_state: &codape_ui::state::UiState) {
        if self.options.no_persistence {
            return;
        }
        let Some(engine) = self.session.engine.as_ref() else {
            return;
        };
        let session = engine.session();
        let session_id = session.session_id.to_string();
        self.persist_transcript(&session_id, &session.messages);
        let snapshot = build_interactive_snapshot(ui_state, self.current_session_title());
        if let Err(err) = session_resume::save_snapshot(&self.cwd, &session_id, &snapshot) {
            tracing::warn!("Failed to persist interactive snapshot for {session_id}: {err}");
        }
        // The SQLite index is a search accelerator over the transcript, not a
        // second source of truth: a failure only warns.
        session_resume::index_saved_session(
            &self.cwd,
            &session_id,
            session.title.as_deref(),
            &session.messages,
        );
        session_resume::index_session_usage(
            &self.cwd,
            &session_id,
            session.cost_usd,
            i64::try_from(
                session.usage.input_tokens
                    + session.usage.output_tokens
                    + session.usage.cache_read_tokens
                    + session.usage.cache_creation_tokens,
            )
            .unwrap_or(i64::MAX),
        );
    }

    /// Hand the transcript off to its writer thread.
    ///
    /// The session history normally only grows, so the usual case appends just
    /// the messages the file does not have yet. Anything that shrinks it
    /// (compaction, rewind, a different session) is sent as a rewrite: an
    /// append would leave behind a tail the session no longer has.
    fn persist_transcript(&self, session_id: &str, messages: &[Message]) {
        let dir = session_resume::transcript_dir(&self.cwd);
        let mut slot = self
            .transcript
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        // A new directory means a different transcript tree, so the writer
        // that points at the old one cannot be reused. Swapping the directory
        // is a session-level event (a `--worktree` move), not a per-turn one,
        // so joining the old thread here is acceptable.
        if slot.as_ref().is_some_and(|sink| sink.dir != dir) {
            *slot = None;
        }
        let store = codape_memory::transcript::TranscriptStore::new(dir.clone());
        let sink = slot.get_or_insert_with(|| TranscriptSink {
            dir: dir.clone(),
            session_id: session_id.to_string(),
            written: 0,
            store,
            writer: Writer::Unstarted,
            inline_failed: false,
        });

        let moved_to_another_session = sink.session_id != session_id;
        if moved_to_another_session {
            sink.session_id = session_id.to_string();
        }

        // A write that failed on disk left the file without the messages the
        // count says it has: the next job must be a rewrite or the gap stays
        // forever, with `/resume` reading a broken history and no hint why.
        let mut write_failed = match &mut sink.writer {
            Writer::Thread(writer) => writer.take_failure(),
            _ => false,
        };
        write_failed |= sink.inline_failed;
        sink.inline_failed = false;
        if moved_to_another_session || messages.len() < sink.written || write_failed {
            // Another session's file, a history that shrank (compaction,
            // rewind), or a failed append: only a rewrite describes it.
            sink.written = messages.len();
            sink.write(SnapshotJob::Rewrite {
                messages: messages.to_vec(),
            });
        } else if messages.len() > sink.written {
            let new = messages[sink.written..].to_vec();
            sink.written = messages.len();
            sink.write(SnapshotJob::Append { messages: new });
        }
    }

    fn clear_interactive_snapshot(&self, session_id: Option<&str>) {
        if self.options.no_persistence {
            return;
        }
        let session_id = session_id
            .map(ToString::to_string)
            .or_else(|| self.current_session_id());
        if let Some(session_id) = session_id
            && let Err(err) = session_resume::remove_snapshot(&self.cwd, &session_id)
        {
            tracing::warn!("Failed to remove interactive snapshot for {session_id}: {err}");
        }
        // The writer would otherwise keep appending into the file this just
        // removed. Dropping the sink joins the thread, so anything already
        // queued lands before `/clear` reports success — exactly what a person
        // asking to clear expects to be gone.
        if let Ok(mut slot) = self.transcript.lock() {
            *slot = None;
        }
    }

    fn reset_restored_ui(ui_state: &mut codape_ui::state::UiState) {
        ui_state.overlays.clear();
        ui_state.notifications.dismiss_all();
        ui_state.input = codape_ui::input::InputBuffer::new();
        ui_state.plan.reset();
        ui_state.todos.clear();
        ui_state.activity_log.clear();
        ui_state.permission_bar.clear_status();
        clear_permission_overlay(ui_state);
        ui_state.layout_mode = codape_ui::state::LayoutMode::SinglePane;
        ui_state.left_pane_content.clear();
        ui_state.left_pane_title.clear();
        ui_state.left_pane_is_diff = false;
        ui_state.left_pane_scroll = 0;
        // A reset session has nothing open, so the shelf goes with the view
        // it was holding; a bar of dead tabs would outlive the conversation
        // they belonged to.
        ui_state.pane_tabs.clear();
        ui_state.pane_tab_index = 0;
        ui_state.statusline.last_duration = None;
        ui_state.statusline.thinking = false;
        ui_state.statusline.thinking_label = None;
    }

    fn restore_session_into_ui(
        ui_state: &mut codape_ui::state::UiState,
        messages: &[codape_core::types::Message],
        snapshot: Option<&session_resume::InteractiveResumeSnapshot>,
    ) {
        Self::reset_restored_ui(ui_state);
        restore_transcript_messages(ui_state, messages);
        if let Some(snapshot) = snapshot {
            apply_interactive_snapshot(ui_state, snapshot);
        }
    }

    /// Resolve a `/resume` argument to a session id.
    ///
    /// An exact transcript id wins; anything else is a title/content fragment
    /// resolved through the session index. One match is used, no match falls
    /// through (so the caller reports "no transcript"), and several matches
    /// list the candidates instead of guessing.
    fn resolve_resume_session_id(
        &self,
        requested_session: Option<&str>,
    ) -> std::result::Result<String, String> {
        match requested_session {
            Some(requested)
                if !session_resume::transcript_dir(&self.cwd)
                    .join(format!("{requested}.jsonl"))
                    .exists() =>
            {
                let matches = session_resume::search_sessions(&self.cwd, requested, 5);
                match matches.as_slice() {
                    [one] => Ok(one.session_id.clone()),
                    [] => Ok(requested.to_string()),
                    many => {
                        let listed = many
                            .iter()
                            .map(|meta| {
                                format!(
                                    "  {}  {}",
                                    meta.session_id,
                                    meta.ai_title.as_deref().unwrap_or("(untitled)")
                                )
                            })
                            .collect::<Vec<_>>()
                            .join("\n");
                        Err(format!(
                            "'{requested}' matches several sessions:\n{listed}\nUse the exact id."
                        ))
                    }
                }
            }
            Some(requested) => Ok(requested.to_string()),
            None => session_resume::latest_session_id(&self.cwd).ok_or_else(|| {
                "No previous sessions found in .codape/transcripts for this workspace.".to_string()
            }),
        }
    }

    fn resume_tui_session(
        &mut self,
        requested_session: Option<&str>,
        ui_state: &mut codape_ui::state::UiState,
    ) -> std::result::Result<String, String> {
        let session_id = self.resolve_resume_session_id(requested_session)?;
        let (messages, snapshot) = self.load_session_state(&session_id, true)?;
        Self::restore_session_into_ui(ui_state, &messages, snapshot.as_ref());

        let mut message = format!(
            "Resumed session: {session_id}\nLoaded {} messages from transcript.",
            messages.len()
        );
        if let Some(summary) = snapshot
            .as_ref()
            .and_then(super::session_resume::InteractiveResumeSnapshot::unfinished_context)
        {
            message.push_str("\n\n");
            message.push_str(&summary);
        }

        ui_state.messages.push(codape_ui::message_list::Message {
            role: codape_ui::message_list::MessageRole::System,
            content: message.clone().into(),
            tool_name: None,
            streaming: false,
            folded: false,
            image: None,
        });
        ui_state.notifications.info(format!("Resumed {session_id}"));
        self.persist_interactive_snapshot(ui_state);
        Ok(message)
    }

    /// Load command history and macros from the config home.
    ///
    /// Deliberately **not** called by a constructor. Between them these two
    /// files are written on every slash command (`append`) and every
    /// `/macro define`, so a `ReplLoop` that loads them by default turns
    /// "construct a loop" into "edit the developer's `~/.codape`". Unit tests
    /// and integration tests both construct loops freely, and an integration
    /// test binary is not `cfg!(test)` — it links the library normally — so a
    /// compile-time switch cannot tell them apart from the real binary.
    ///
    /// The binary is what calls this, from the orchestrator's two builders,
    /// which is the same place every other startup-only decision is applied.
    pub fn init_command_persistence(&mut self) {
        let config_dir = codape_config::settings::config_home();
        let history_path = config_dir.join("command_history.jsonl");
        self.command_history.set_file_path(history_path);
        if let Err(e) = self.command_history.load() {
            tracing::warn!("Failed to load command history: {e}");
        }

        let macros_path = config_dir.join("macros.json");
        self.macro_registry.set_file_path(macros_path);
        if let Err(e) = self.macro_registry.load() {
            tracing::warn!("Failed to load macros: {e}");
        }
    }

    /// Initialize the shared file watcher if the hot-reload feature is on.
    ///
    /// Returns the watcher as well as its receiver: dropping the watcher stops
    /// `notify` (and drops the sender), so the session must keep it alive for
    /// the receiver to ever see a change.
    ///
    /// The watcher is created even when neither settings file exists, so a
    /// path a hook asks for later can still be added. `run_tui` drains the
    /// receiver; a headless run starts its own watcher for the turn.
    #[cfg(feature = "hot-reload")]
    fn init_config_watcher(
        cwd: &str,
    ) -> (
        Option<HookFileWatcher>,
        Option<mpsc::UnboundedReceiver<FileChangeBatch>>,
    ) {
        match HookFileWatcher::new(&default_settings_paths(cwd)) {
            Ok((watcher, rx)) => (Some(watcher), Some(rx)),
            Err(e) => {
                tracing::warn!("Failed to initialize config watcher: {e}");
                (None, None)
            }
        }
    }

    /// Add every path the hooks currently want watched to the shared watcher.
    ///
    /// Static `watch` configuration is present before the first turn;
    /// `SessionStart`'s `watchPaths` appear once the engine has started. The
    /// TUI calls this at start-up and again when a turn releases the engine.
    #[cfg(feature = "hot-reload")]
    fn sync_hook_watch_paths(&mut self) {
        let Some(engine) = self.session.engine.as_ref() else {
            return;
        };
        let paths: Vec<std::path::PathBuf> = engine
            .watch_paths()
            .into_iter()
            .map(std::path::PathBuf::from)
            .collect();
        if let Some(watcher) = self.config_watcher.as_mut() {
            watcher.add_paths(paths);
        }
    }

    /// Start a watcher and firing task for the duration of a headless turn.
    ///
    /// `SessionStart` is fired first so a `watchPaths` result is known before
    /// the watcher starts; the lazy call inside the turn is then a no-op. The
    /// task holds a clone of the engine's executor, so firing does not need
    /// the engine the turn is using.
    #[cfg(feature = "hot-reload")]
    async fn spawn_headless_file_watcher(&mut self) -> Option<HeadlessHookWatcher> {
        let engine = self.session.engine.as_mut()?;
        engine.ensure_session_started().await;

        let hooks = engine.hook_executor();
        let session_id = engine.session().session_id.to_string();
        let mut paths = default_settings_paths(&self.cwd);
        paths.extend(
            engine
                .watch_paths()
                .into_iter()
                .map(std::path::PathBuf::from),
        );

        let (watcher, mut rx) = match HookFileWatcher::new(&paths) {
            Ok(pair) => pair,
            Err(error) => {
                tracing::warn!(%error, "headless FileChanged watcher was not started");
                return None;
            }
        };
        let task = tokio::spawn(async move {
            while let Some(batch) = rx.recv().await {
                fire_file_changed_batch(hooks.as_ref(), &session_id, &batch).await;
            }
        });
        Some(HeadlessHookWatcher {
            watcher: Some(watcher),
            task,
        })
    }

    /// Apply one engine event to the transcript and to the loop's state.
    ///
    /// This was the `select!` arm inside `run_tui`, indented twenty levels
    /// deep in an 1,800-line function. The rules it encodes — which rows an
    /// event adds, when the transcript is written, which pair of state fields
    /// moves together — are the whole behaviour of a running turn, and they
    /// are readable on their own only once they are out of that loop.
    fn apply_engine_event(
        &mut self,
        engine_event: EngineEvent,
        live: &mut InteractiveLive,
        ui_state: &mut codape_ui::state::UiState,
        notify: NotificationSupport,
    ) {
        use codape_ui::message_list::{Message, MessageRole};
        use codape_ui::overlay::Overlay;
        use std::time::{Duration, Instant};

        self.record_engine_event_telemetry(&engine_event);
        match engine_event {
            EngineEvent::ThinkingDelta(delta) => {
                // Reasoning is its own row, and it belongs above the answer it
                // explains. The turn's assistant row is pushed when the query
                // starts, before any delta, so appending here would put the
                // reasoning *under* an answer that has not been written yet.
                live.phase.note_text_delta();
                set_plan_step(ui_state, "Thinking through response");
                // The turn's assistant row is pushed empty when the query
                // starts, so the insertion point is that row; without one
                // (a headless path) the reasoning goes at the end.
                let at = ui_state
                    .messages
                    .messages
                    .iter()
                    .rposition(|msg| msg.role == MessageRole::Assistant && msg.content.is_empty())
                    .unwrap_or(ui_state.messages.messages.len());
                // Only the row directly above the answer belongs to this turn;
                // an older thinking row further back is a previous turn's and
                // must not absorb this delta.
                if at > 0 && ui_state.messages.messages[at - 1].role == MessageRole::Thinking {
                    let row = &mut ui_state.messages.messages[at - 1];
                    let mut content = row.content.to_string();
                    content.push_str(&delta);
                    row.content = content.into();
                } else {
                    ui_state.messages.insert(
                        at,
                        Message {
                            role: MessageRole::Thinking,
                            content: delta.into(),
                            tool_name: None,
                            streaming: true,
                            // Folded by default: the answer is what was asked
                            // for, and a page of reasoning above it pushes the
                            // answer off the bottom of the pane.
                            folded: true,
                            image: None,
                        },
                    );
                }
                if live.last_stream_snapshot.elapsed() >= Duration::from_secs(1) {
                    self.persist_interactive_snapshot(ui_state);
                    live.last_stream_snapshot = Instant::now();
                }
            }
            EngineEvent::TextDelta(delta) => {
                live.phase.note_text_delta();
                set_plan_step(ui_state, "Thinking through response");
                if let Some(last) = ui_state
                    .messages
                    .messages
                    .iter_mut()
                    .rev()
                    .find(|msg| msg.role == MessageRole::Assistant)
                {
                    let mut content = last.content.to_string();
                    content.push_str(&delta);
                    last.content = content.into();
                    last.streaming = true;
                }
                if live.last_stream_snapshot.elapsed() >= Duration::from_secs(1) {
                    self.persist_interactive_snapshot(ui_state);
                    live.last_stream_snapshot = Instant::now();
                }
            }
            EngineEvent::ToolUseSummary { id, summary, .. } => {
                // Render with the matching `ToolCallStart`, which
                // also carries the summary. Holding it here keeps
                // the two events from producing duplicate rows
                // while still letting this event drive the label.
                self.tools.use_summaries.insert(id, summary);
            }
            EngineEvent::ToolCallStart {
                id,
                name,
                summary,
                input,
            } => {
                let summary = self.tools.use_summaries.remove(&id).unwrap_or(summary);
                self.tools.names.insert(id.clone(), name.clone());
                // The footer and the plan panel say what kind of work this
                // is; the transcript and the activity log keep the sentence,
                // which is where the detail belongs. `summary` is still the
                // fallback for a tool the phase model does not know.
                let label = running_status(&name, input.as_ref(), &summary);
                live.phase.note_tool_start(&label);
                set_plan_step(ui_state, &label);
                // The log feeds `/activity`; the transcript row is
                // the ToolCall message below, so this must not add
                // a second visible row.
                record_activity(ui_state, &summary);
                ui_state.messages.push(Message {
                    role: MessageRole::ToolCall,
                    content: summary.into(),
                    tool_name: Some(name.into()),
                    streaming: false,
                    folded: false,
                    image: None,
                });
                self.persist_interactive_snapshot(ui_state);
            }
            EngineEvent::ToolCallEnd { id, result } => {
                // A call blocked before its start event never
                // consumed its label; drop it here.
                self.tools.use_summaries.remove(&id);
                let tool_name = self
                    .tools
                    .names
                    .remove(&id)
                    .unwrap_or_else(|| "Tool".to_string());
                live.phase.note_tool_end();
                complete_plan(ui_state);
                live.pending_confirmation = None;
                clear_permission_overlay(ui_state);
                let content = if result.is_error {
                    // Name the tool and the first line of the
                    // error: "Tool failed" alone cannot be acted
                    // on, and the output lives further up the
                    // transcript.
                    let reason = result
                        .output
                        .lines()
                        .next()
                        .unwrap_or_default()
                        .trim()
                        .chars()
                        .take(80)
                        .collect::<String>();
                    let reason = if reason.is_empty() {
                        "no output".to_string()
                    } else {
                        reason
                    };
                    ui_state
                        .notifications
                        .err(format!("{tool_name} failed: {reason}"));
                    format!("Error: {}", result.output)
                } else {
                    ui_state
                        .notifications
                        .success(format!("{tool_name} completed"));
                    result.output
                };
                // `TodoWrite` writes the list into the dispatcher's store, and
                // the result row alone ("Wrote 3 todo(s)") never shows it. The
                // panel mirrors the store on every result rather than keying
                // off the tool name: the name arrives on a separate
                // `ToolCallStart`, and a lost start would leave the panel
                // empty for the rest of the session. Reading it is a mutex
                // and a clone of a list that is usually a handful of rows.
                ui_state.messages.push(Message {
                    role: MessageRole::ToolResult,
                    content: content.into(),
                    // Kept for syntax highlighting and future
                    // per-tool rendering; the result row does not
                    // print a second `[name]` label.
                    tool_name: Some(tool_name.into()),
                    streaming: false,
                    folded: false,
                    image: None,
                });
                sync_todo_panel(ui_state, self.agents.dispatcher.as_deref());
                self.persist_interactive_snapshot(ui_state);
            }
            EngineEvent::PermissionRequest { tool, args, .. } => {
                // `Waiting for permission` names the state and the sentence
                // names the call — deliberately the same words as before the
                // phase model, because a permission prompt is the one surface
                // where the summary *is* the thing being asked about.
                let label = permission_activity_label(&ToolCall::summarize_activity(&tool, &args));
                live.phase.note_permission_request(&tool, &args);
                set_plan_step(ui_state, &label);
                push_activity_row(ui_state, &label);
                ui_state.permission_bar.set_pending(label.clone());
                sync_permission_overlay(
                    ui_state,
                    &tool,
                    &args.to_string(),
                    "Awaiting approval",
                    true,
                );
                ui_state.notifications.warn(label.clone());
                codape_ui::terminal_notification::emit(
                    "Codape",
                    &format!("Permission needed: {label}"),
                    notify.osc9,
                    notify.inside_tmux,
                );
                self.persist_interactive_snapshot(ui_state);
            }
            EngineEvent::AgentEvent { agent_id, event } => {
                apply_agent_event(ui_state, &agent_id, &event);
                self.persist_interactive_snapshot(ui_state);
            }
            EngineEvent::ModUi(elements) => {
                // A mod rendered UI during a hook. The tree is a
                // snapshot, so it renders here without touching
                // the mod runtime. It belongs in the transcript,
                // not on stdout interleaved with the turn.
                let rendered = codape_ui::mod_elements::render_mod_ui_text(
                    &elements,
                    codape_ui::mod_elements::MOD_UI_DEFAULT_WIDTH,
                );
                if rendered.is_empty() {
                    // An empty tree clears what was focusable: there
                    // is no block to route input to.
                    live.mod_ui_focus = ModUiFocus::default();
                } else {
                    ui_state.messages.push(Message {
                        role: MessageRole::System,
                        content: rendered.into(),
                        tool_name: None,
                        streaming: false,
                        folded: false,
                        image: None,
                    });
                    let index = ui_state.messages.messages.len().saturating_sub(1);
                    live.mod_ui_focus.reset(&elements, index);
                    self.persist_interactive_snapshot(ui_state);
                }
            }
            EngineEvent::ModPanel(updates) => {
                // A panel is not transcript content: it takes rows of its own
                // and stays across redraws and `/clear`. Applying it here is
                // all the interactive surface has to do; the next frame draws
                // whatever the store holds.
                let dropped = ui_state.panels.apply(&updates);
                if dropped > 0 {
                    ui_state.notifications.err(format!(
                        "{dropped} mod panel(s) were not shown: at most {} panels at a time",
                        codape_core::ui_protocol::MAX_PANEL_SLOTS
                    ));
                }
            }
            EngineEvent::StreamInterrupted {
                reason,
                partial_len,
                will_retry,
            } => {
                // Only the retry case belongs here. A terminal interruption
                // also ends the turn with `IncompleteAnswer` (or
                // `TokenLimitStop`), and the turn-result handler says so once —
                // repeating it from this event would print the same warning
                // twice. A retry is transient and nothing else reports it, so
                // the person sees *why* the answer pauses instead of a stalled
                // spinner.
                if will_retry {
                    tracing::info!(reason = %reason, partial_len, "stream interrupted; retrying");
                    set_plan_step(
                        ui_state,
                        &format!(
                            "Connection interrupted after {partial_len} characters — retrying"
                        ),
                    );
                }
            }
            EngineEvent::PermissionExplanation { tool, explanation } => {
                // The Risk line carries the deterministic shell
                // analysis when there is one ("Dangerous: rm -rf
                // ..."). The explanation is model prose and arrives
                // on its own schedule; replacing the analysis with
                // it left the user approving a dangerous command
                // whose danger was no longer on screen. It fills
                // the line only when nothing else does.
                let has_analysis = ui_state.permission_detail.as_ref().is_some_and(|detail| {
                    detail.tool.eq_ignore_ascii_case(&tool)
                        && !matches!(detail.risk_summary.trim(), "" | "Awaiting approval")
                });
                if !has_analysis {
                    if let Some(detail) = ui_state.permission_detail.as_mut()
                        && detail.tool.eq_ignore_ascii_case(&tool)
                    {
                        detail.risk_summary.clone_from(&explanation);
                    }
                    if let Some(Overlay::PermissionDialog {
                        tool: open_tool,
                        risk_summary,
                        ..
                    }) = ui_state.overlays.top_mut()
                        && open_tool.eq_ignore_ascii_case(&tool)
                    {
                        risk_summary.clone_from(&explanation);
                    }
                }
                self.persist_interactive_snapshot(ui_state);
            }
            EngineEvent::HistoryRewritten { .. } => {
                // The engine replaced the history (compaction, rewind) and is
                // no longer a transcript writer: the session's sink owns the
                // file, and the shrunken count below `written` is what turns
                // its next job into a rewrite. The engine handed the list
                // over with the event; reading it from the engine keeps one
                // copy of the rule.
                if !self.options.no_persistence
                    && let Some(engine) = self.session.engine.as_ref()
                {
                    let session = engine.session();
                    self.persist_transcript(&session.session_id.to_string(), &session.messages);
                }
            }
            _ => {}
        }
    }

    /// The chat-context shortcuts, one arm per action.
    ///
    /// Split out of `handle_key_event` so the chord path and the plain key
    /// path reach the same table: a chord that completes resolves to an
    /// [`Action`] and is dispatched here exactly as the single key is.
    ///
    /// Every arm carries its own guard rather than sharing one, because the
    /// reasons differ — a dialog owns the keyboard for the pickers, but
    /// stashing a line is useful *while* one is open.
    #[allow(clippy::too_many_arguments)]
    async fn handle_chat_shortcut(
        &mut self,
        shortcut: codape_ui::keybindings::Action,
        ui_state: &mut codape_ui::state::UiState,
        live: &mut InteractiveLive,
        thinking: &mut bool,
        query_done_rx: &mut Option<
            tokio::sync::oneshot::Receiver<(QueryEngine, Result<TerminalReason, String>)>,
        >,
        elicit_rx: &mut Option<tokio::sync::mpsc::Receiver<codape_tools::ElicitRequest>>,
        tui_elicit_rx: &mut Option<tokio::sync::mpsc::Receiver<TuiElicitationRequest>>,
        queued_prompts: &mut std::collections::VecDeque<String>,
    ) -> Option<TuiKeyFlow> {
        use codape_ui::keybindings::Action as Shortcut;
        use codape_ui::message_list::MessageRole;
        use codape_ui::overlay::Overlay;
        match shortcut {
            Shortcut::ModelPicker
                if !ui_state.overlays.is_active()
                    && live.pending_confirmation.is_none()
                    && self.mcp.pending_form.is_none() =>
            {
                self.open_model_picker(ui_state);
                Some(TuiKeyFlow::Handled)
            }
            Shortcut::EffortSlider
                if !ui_state.overlays.is_active()
                    && live.pending_confirmation.is_none()
                    && self.mcp.pending_form.is_none() =>
            {
                self.open_effort_slider(ui_state);
                Some(TuiKeyFlow::Handled)
            }
            // The microphone. Guarded like the image keys: it starts a
            // process and writes to the line, so a modal that owns the
            // keyboard must not be interrupted by it.
            Shortcut::VoiceInput
                if !ui_state.overlays.is_active()
                    && live.pending_confirmation.is_none()
                    && self.mcp.pending_form.is_none()
                    && self.mcp.pending_elicitation.is_none() =>
            {
                self.start_voice_transcription(ui_state);
                Some(TuiKeyFlow::Handled)
            }
            // Writing the prompt with room. The handover itself happens in
            // the loop, which owns the terminal; this only reports that it
            // was asked for. Guarded like the other keys that take the
            // screen away: a dialog owns the keyboard, and an editor
            // started under one would be drawn over and lose the
            // keystrokes typed into it.
            Shortcut::ExternalEditor
                if !ui_state.overlays.is_active()
                    && live.pending_confirmation.is_none()
                    && self.mcp.pending_form.is_none()
                    && self.mcp.pending_elicitation.is_none() =>
            {
                Some(TuiKeyFlow::ExternalEditor)
            }
            // Put the line aside, or take back the one that was put aside.
            // No overlay guard: this is the one shortcut that is useful
            // *while* something is open, and it touches only the line the
            // session owns. The overlay's own keys are matched before this
            // table is consulted, so a dialog still gets its characters.
            Shortcut::StashInput => {
                stash_or_restore_input(ui_state);
                Some(TuiKeyFlow::Handled)
            }
            // Stop the turn and send what is on the line. Only meaningful
            // while a turn is actually running: with nothing in flight the
            // line is still there for Enter, and stopping an idle session
            // would append an interruption marker to an answer nobody was
            // writing.
            //
            // Interrupting and then submitting in that order is what makes
            // this "send now" rather than "send later". The interrupt hands
            // the engine back to the receiver, so the submit finds no
            // engine and queues — and the idle boundary starts the queued
            // prompt the moment the abandoned turn's result arrives. That
            // is a fraction of a second, not another turn's wait.
            Shortcut::SendNow
                if *thinking
                    && !ui_state.input.text.is_empty()
                    && !ui_state.overlays.is_active() =>
            {
                let text = ui_state.input.take();
                self.stop_running_query(
                    ui_state,
                    thinking,
                    &mut live.phase,
                    query_done_rx,
                    elicit_rx,
                    tui_elicit_rx,
                    " (superseded)",
                );
                live.pending_confirmation = None;
                if let Some(text) = text {
                    self.process_tui_input(
                        &text,
                        ui_state,
                        thinking,
                        &mut live.phase,
                        query_done_rx,
                        elicit_rx,
                        tui_elicit_rx,
                        queued_prompts,
                    );
                    // A command `/upgrade`-like was still a command here:
                    // this path submits the same way Enter does, so it drains
                    // what the synchronous dispatch queued. The Vim submit
                    // arm below does the same for the same reason.
                    self.drain_pending_setup_hook().await;
                    self.spawn_deferred_work();
                }
                Some(TuiKeyFlow::Handled)
            }
            // The settings menu. A list like the others, opened from a
            // table built here because it reads the theme install and the
            // settings file.
            Shortcut::SettingsMenu
                if !ui_state.overlays.is_active()
                    && live.pending_confirmation.is_none()
                    && self.mcp.pending_form.is_none()
                    && self.mcp.pending_elicitation.is_none() =>
            {
                let picker = self.settings_choices();
                if ui_state.overlays.has_modal() {
                    // Left alone rather than stacked; `open_list`'s rule,
                    // stated here because this one opens a `Settings`
                    // rather than a `List`.
                    return Some(TuiKeyFlow::Handled);
                }
                ui_state.overlays.pop_palette();
                ui_state
                    .overlays
                    .push(codape_ui::overlay::Overlay::Settings(picker));
                Some(TuiKeyFlow::Handled)
            }
            // The five list openers. They share one guard because they
            // share one reason for it: each reads the session (the roster,
            // the messages, the themes) at the moment it opens, and a
            // second copy opened over the first would be built from the
            // same facts and cover them.
            Shortcut::AgentsView
            | Shortcut::Help
            | Shortcut::Rewind
            | Shortcut::ThemePicker
            | Shortcut::PluginBrowser
            | Shortcut::SessionPicker
            | Shortcut::AttachmentBrowser
            | Shortcut::JobsPanel
                if !ui_state.overlays.is_active()
                    && live.pending_confirmation.is_none()
                    && self.mcp.pending_form.is_none()
                    && self.mcp.pending_elicitation.is_none() =>
            {
                match shortcut {
                    Shortcut::AgentsView => {
                        let picker = self.agent_roster().await;
                        Self::open_list(ui_state, picker);
                    }
                    Shortcut::Rewind => {
                        let picker = self.rewind_points();
                        Self::open_list(ui_state, picker);
                    }
                    Shortcut::ThemePicker => {
                        let picker = self.theme_choices(ui_state);
                        Self::open_list(ui_state, picker);
                    }
                    Shortcut::PluginBrowser => {
                        let picker = self.plugin_choices();
                        Self::open_list(ui_state, picker);
                    }
                    Shortcut::SessionPicker => {
                        let picker = self.session_choices();
                        Self::open_list(ui_state, picker);
                    }
                    Shortcut::AttachmentBrowser => {
                        let picker = self.attachment_choices();
                        Self::open_list(ui_state, picker);
                    }
                    Shortcut::JobsPanel => {
                        let picker = self.job_choices();
                        Self::open_list(ui_state, picker);
                    }
                    // The help page is not a picker: nothing is chosen, so
                    // it is the ordinary detail overlay and any key closes
                    // it.
                    _ => {
                        let sources: Vec<String> = self
                            .ui
                            .keybinding_sources
                            .iter()
                            .map(|path| path.display().to_string())
                            .collect();
                        let body = codape_ui::help::render(&self.ui.keybindings, &sources);
                        ui_state.overlays.push(Overlay::Detail {
                            title: "Help".to_string(),
                            body,
                            scroll: 0,
                        });
                    }
                }
                Some(TuiKeyFlow::Handled)
            }
            Shortcut::CyclePermissionMode => {
                ui_state.permission_bar.cycle_mode();
                if let Some(ref mut engine) = self.session.engine {
                    let checker = engine.permission_checker();
                    if let Ok(mut c) = checker.lock() {
                        c.set_mode(ui_state.permission_bar.mode);
                    }
                }
                Some(TuiKeyFlow::Handled)
            }
            Shortcut::ToggleToolOutput => {
                let fold = ui_state.messages.messages.iter().any(|message| {
                    matches!(
                        message.role,
                        MessageRole::ToolCall | MessageRole::ToolResult
                    ) && !message.folded
                });
                for message in &mut ui_state.messages.messages {
                    if matches!(
                        message.role,
                        MessageRole::ToolCall | MessageRole::ToolResult
                    ) {
                        message.folded = fold;
                    }
                }
                ui_state.notifications.info(if fold {
                    "Tool output folded (Ctrl+O to expand)"
                } else {
                    "Tool output expanded"
                });
                Some(TuiKeyFlow::Handled)
            }
            Shortcut::ToggleThinking => {
                // Separate from tool output: reasoning is not a tool result,
                // and someone reading the answer usually wants one folded
                // while the other is open.
                let fold = ui_state
                    .messages
                    .messages
                    .iter()
                    .any(|message| message.role == MessageRole::Thinking && !message.folded);
                for message in &mut ui_state.messages.messages {
                    if message.role == MessageRole::Thinking {
                        message.folded = fold;
                    }
                }
                ui_state.notifications.info(if fold {
                    "Thinking folded (Ctrl+E to expand)"
                } else {
                    "Thinking expanded"
                });
                Some(TuiKeyFlow::Handled)
            }
            Shortcut::ToggleSplitPane => {
                use codape_ui::state::LayoutMode;
                ui_state.layout_mode = match ui_state.layout_mode {
                    LayoutMode::SinglePane => LayoutMode::HorizontalSplit { left_percent: 50 },
                    LayoutMode::HorizontalSplit { .. } => LayoutMode::SinglePane,
                };
                Some(TuiKeyFlow::Handled)
            }
            Shortcut::DiffPreviousFile | Shortcut::DiffNextFile => {
                jump_diff_file(ui_state, matches!(shortcut, Shortcut::DiffNextFile));
                Some(TuiKeyFlow::Handled)
            }
            // The pane's tabs. Guarded on an open overlay for the usual
            // reason — the keys belong to whatever has the keyboard — but
            // not on the pane being open: switching does nothing with a
            // single view, and a guard that had to ask would only restate
            // what the switch already knows.
            Shortcut::PanePreviousTab | Shortcut::PaneNextTab if !ui_state.overlays.is_active() => {
                ui_state.pane_cycle(matches!(shortcut, Shortcut::PaneNextTab));
                Some(TuiKeyFlow::Handled)
            }
            Shortcut::TranscriptFullscreen
                if !ui_state.overlays.is_active() && live.pending_confirmation.is_none() =>
            {
                toggle_transcript_fullscreen(ui_state, &self.ui.keybindings);
                Some(TuiKeyFlow::Handled)
            }
            // The todo panel's switch. Guarded on a dialog for the usual
            // reason, and offered even when the list is empty: hiding a panel
            // that has nothing in it is not a thing to tell someone about, and
            // a key that answers "there is nothing there" would be the same
            // refusal every time the model has not written a list yet.
            Shortcut::ToggleTodos
                if !ui_state.overlays.is_active()
                    && live.pending_confirmation.is_none()
                    && self.mcp.pending_form.is_none()
                    && self.mcp.pending_elicitation.is_none() =>
            {
                ui_state.todos_visible = !ui_state.todos_visible;
                Some(TuiKeyFlow::Handled)
            }
            // The keyboard counterpart of a mouse drag: the caller reads
            // the frame and writes the clipboard, because neither is
            // reachable from here.
            Shortcut::CopyTranscript
                if !ui_state.overlays.is_active() && live.pending_confirmation.is_none() =>
            {
                Some(TuiKeyFlow::CopyTranscript)
            }
            // The keyboard's half of the mouse drag. Guarded like the copy it
            // leads to: a dialog owns the keyboard, and the transcript behind
            // it is not what the person is reading.
            Shortcut::SelectionExtendUp
            | Shortcut::SelectionExtendDown
            | Shortcut::SelectionExtendAll
            | Shortcut::SelectionLast
                if !ui_state.overlays.is_active()
                    && live.pending_confirmation.is_none()
                    && self.mcp.pending_form.is_none()
                    && self.mcp.pending_elicitation.is_none() =>
            {
                extend_transcript_selection(ui_state, shortcut);
                Some(TuiKeyFlow::Handled)
            }
            Shortcut::ImagePaste
                if !ui_state.overlays.is_active()
                    && live.pending_confirmation.is_none()
                    && self.mcp.pending_form.is_none()
                    && self.mcp.pending_elicitation.is_none() =>
            {
                match crate::image_input::read_clipboard_image() {
                    Ok(image) => {
                        let media_type = image.media_type.clone();
                        self.session.effects.pending_images.push(image);
                        ui_state
                            .notifications
                            .success(format!("Image attached on the next prompt ({media_type})"));
                    }
                    Err(error) => {
                        ui_state
                            .notifications
                            .warn(format!("No image attached: {error}"));
                    }
                }
                Some(TuiKeyFlow::Handled)
            }
            _ => None,
        }
    }

    /// The shortcut a key performs in a context, if any.
    ///
    /// A thin wrapper so the handler reads as a lookup rather than a chain of
    /// literal key comparisons; the table lives in
    /// [`codape_ui::keybindings`], which also owns the `keybindings.json`
    /// parsing and the defaults these replace.
    fn shortcut(
        &self,
        context: codape_ui::keybindings::Context,
        key: &crossterm::event::KeyEvent,
    ) -> Option<codape_ui::keybindings::Action> {
        self.ui.keybindings.resolve(context, key)
    }

    // ─── Modal lists ────────────────────────────────────────────────────

    /// Push a modal list, unless one is already open.
    ///
    /// Stacking is refused rather than supported: a list is opened by a key
    /// the session reads only when nothing else has the keyboard, so a second
    /// one could only arrive from a race. Refusing keeps the top of the stack
    /// the one the key handler is looking at.
    fn open_list(ui_state: &mut codape_ui::state::UiState, picker: codape_ui::picker::Picker) {
        // `has_modal`, not `is_active`: this is the same question every caller
        // asks before it builds the list. The `/` completion palette for the
        // command being typed is up by definition when a command runs, and it
        // does not own the keyboard, so counting it here would make the caller's
        // check pass and this one silently drop the list — the screen kept the
        // command's echo and drew nothing under it.
        if ui_state.overlays.has_modal() {
            return;
        }
        // The palette is stale the moment the command runs: it still lists the
        // command being typed as a completion, and left underneath it would
        // come back when the list closes. Dropped here rather than at each
        // caller so every opener gets the same stack.
        ui_state.overlays.pop_palette();
        ui_state
            .overlays
            .push(codape_ui::overlay::Overlay::List(picker));
    }

    /// The settings menu, built from the settings file and the theme install.
    ///
    /// Read from disk each time it opens rather than from a snapshot: the
    /// commands write the same file mid-session, and a menu showing a value
    /// `/theme` had since changed would make the row look stuck.
    fn settings_choices(&self) -> codape_ui::picker::Picker {
        let settings = std::fs::read_to_string(Self::user_settings_path())
            .ok()
            .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
            .unwrap_or_else(|| serde_json::json!({}));
        let themes = self.theme_manager().names();
        crate::settings_menu::rows(&settings, &themes)
    }

    /// Every setting the menu offers, as `(key, current value)`.
    ///
    /// Read from the file each time, like the menu's rows. A key the file does
    /// not hold reads as empty, which is what `/settings <key>` reports rather
    /// than pretending the key is unset-but-known.
    fn describe_settings() -> Vec<(String, String)> {
        let settings = std::fs::read_to_string(Self::user_settings_path())
            .ok()
            .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
            .unwrap_or_else(|| serde_json::json!({}));
        crate::settings_menu::ROWS
            .iter()
            .map(|row| {
                (
                    row.key.to_string(),
                    crate::settings_menu::value_at(&settings, row.key),
                )
            })
            .collect()
    }

    /// Set one setting to an exact value, as `/settings <key> <value>`.
    ///
    /// The value is checked against the row's own list rather than taken as
    /// written: a typo in a theme name or a permission mode would otherwise be
    /// persisted and then silently ignored at the next start.
    fn set_setting_value(
        &mut self,
        key: &str,
        value: &str,
        ui_state: &mut codape_ui::state::UiState,
    ) {
        let Some(row) = crate::settings_menu::row_for(key) else {
            ui_state
                .notifications
                .warn(format!("No setting named {key}."));
            return;
        };
        let choices = crate::settings_menu::choices_for(row, &self.theme_manager().names());
        // A person typing `/settings model opus` means the model `/model opus`
        // means. Resolve the alias first, so the value is checked against the
        // canonical list while the shorthand still works. Every other row's
        // value is taken as written.
        let value = if row.key == "model" {
            ModelId::from_alias(value).0
        } else {
            value.to_string()
        };
        let value = value.as_str();
        if !choices.iter().any(|choice| choice == value) {
            ui_state
                .notifications
                .warn(format!("{key} takes one of: {}", choices.join(", ")));
            return;
        }
        let path = Self::user_settings_path();
        let mut document = std::fs::read_to_string(&path)
            .ok()
            .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
            .unwrap_or_else(|| serde_json::json!({}));
        crate::settings_menu::set_at(
            &mut document,
            row.key,
            crate::settings_menu::value_to_json(value),
        );
        if let Err(error) = write_settings_document(&path, &document) {
            ui_state
                .notifications
                .err(format!("Could not write {}: {error}", path.display()));
            return;
        }
        match if row.live {
            self.apply_live_setting(row.key, value, ui_state)
        } else {
            None
        } {
            Some(note) => ui_state.notifications.success(note),
            None => ui_state.notifications.info(format!(
                "{}: {value}{}",
                row.label,
                if row.live {
                    ""
                } else {
                    " (applies at the next start)"
                }
            )),
        }
    }

    /// Apply one press of a settings row: step its value, write the file, and
    /// do to the running session what the change means.
    ///
    /// The write comes first and the session change second, in that order on
    /// purpose: a file that could not be written leaves the session alone
    /// rather than applying a setting that would be gone at the next start.
    fn apply_setting_row(&mut self, key: &str, ui_state: &mut codape_ui::state::UiState) {
        let Some(row) = crate::settings_menu::row_for(key) else {
            ui_state
                .notifications
                .warn(format!("No setting named {key}."));
            return;
        };
        let path = Self::user_settings_path();
        let mut document = std::fs::read_to_string(&path)
            .ok()
            .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
            .unwrap_or_else(|| serde_json::json!({}));
        let current = crate::settings_menu::value_at(&document, row.key);
        let themes = crate::settings_menu::choices_for(row, &self.theme_manager().names());
        let Some(next) = crate::settings_menu::next_value(row, &themes, &current) else {
            ui_state
                .notifications
                .warn(format!("{} has no value to move to.", row.label));
            return;
        };
        crate::settings_menu::set_at(
            &mut document,
            row.key,
            crate::settings_menu::value_to_json(&next),
        );
        if let Err(error) = write_settings_document(&path, &document) {
            ui_state
                .notifications
                .err(format!("Could not write {}: {error}", path.display()));
            return;
        }
        // What the change means to the running session. Only the rows marked
        // live do anything here; the rest say plainly that they take effect at
        // the next start, which is the truth and better than a notice that
        // implies otherwise.
        let applied = if row.live {
            self.apply_live_setting(row.key, &next, ui_state)
        } else {
            None
        };
        match applied {
            Some(note) => ui_state.notifications.success(note),
            None if row.live => ui_state
                .notifications
                .info(format!("{}: {next}", row.label)),
            None => ui_state
                .notifications
                .info(format!("{}: {next} (applies at the next start)", row.label)),
        }
    }

    /// Do what a live setting change means to the session, if this program has
    /// a way to adopt it.
    ///
    /// Returns a sentence when it did something worth reporting, `None` when
    /// the value was written and the session needs no change beyond the file.
    fn apply_live_setting(
        &mut self,
        key: &str,
        value: &str,
        ui_state: &mut codape_ui::state::UiState,
    ) -> Option<String> {
        match key {
            "model" => {
                let model = ModelId::from_alias(value);
                self.set_model(model.clone());
                Some(format!("Model: {}", model.0))
            }
            "permission_mode" => {
                let mode = value
                    .parse::<codape_core::permissions::PermissionMode>()
                    .ok()?;
                ui_state.permission_bar.mode = mode;
                if let Some(ref mut engine) = self.session.engine {
                    let checker = engine.permission_checker();
                    if let Ok(mut checker) = checker.lock() {
                        checker.set_mode(mode);
                    }
                }
                Some(format!(
                    "Permission mode: {}",
                    ui_state.permission_bar.label()
                ))
            }
            "vim_mode" => {
                self.ui.vim_mode_enabled = value == "true";
                Some(format!(
                    "Vim mode: {}",
                    if self.ui.vim_mode_enabled {
                        "on"
                    } else {
                        "off"
                    }
                ))
            }
            "statusline.theme" => {
                if self.apply_tui_theme(ui_state, value) {
                    Some(format!("Theme: {value}"))
                } else {
                    Some(format!("Theme {value} could not be loaded"))
                }
            }
            _ => None,
        }
    }

    /// Hand the terminal to `$EDITOR` with the prompt, and take back what it
    /// saved.
    ///
    /// Synchronous on purpose, unlike the voice command: the editor needs the
    /// tty the loop is holding, and the text has to be back before the next
    /// frame — there is nothing to draw while the editor is up, because the
    /// editor is drawing.
    ///
    /// The order matters. Raw mode goes off and the alternate screen goes down
    /// first, or the editor draws into a screen it cannot leave; they come back
    /// on afterwards, and the redrawn frame is what restores the transcript.
    /// The event thread is parked for the same reason: a poll still running
    /// while the editor reads the keyboard would swallow its keystrokes.
    ///
    /// A failed editor leaves the prompt exactly as it was. That is why the
    /// text is only read back once the process exited successfully: an editor
    /// that crashed after truncating its buffer has nothing worth keeping, and
    /// the line the person had is worth more than the half-file.
    fn run_external_editor(
        &self,
        terminal_ui: &mut codape_ui::terminal::TerminalUi,
        ui_state: &mut codape_ui::state::UiState,
        editor_pause: &std::sync::atomic::AtomicBool,
    ) {
        let settings = std::fs::read_to_string(Self::user_settings_path())
            .ok()
            .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
            .unwrap_or_else(|| serde_json::json!({}));
        let Some(command) =
            crate::external_editor::resolve(&settings, |name| std::env::var(name).ok())
        else {
            ui_state
                .notifications
                .warn("No editor configured: set $EDITOR, $VISUAL or \"visual\" in settings.json.");
            return;
        };
        let mut parts = crate::external_editor::split_command(&command);
        if parts.is_empty() {
            ui_state
                .notifications
                .warn(format!("The configured editor names no program: {command}"));
            return;
        }
        let program = parts.remove(0);

        // The buffer lives in a directory of its own, removed on drop. A path
        // that outlived the session would leave prompts in the temporary
        // directory for anyone to read.
        let Ok(directory) = tempfile::tempdir() else {
            ui_state
                .notifications
                .err("Could not create a temporary file for the editor.");
            return;
        };
        let path = crate::external_editor::prompt_path(directory.path());
        if let Err(error) = std::fs::write(&path, ui_state.input.text.as_bytes()) {
            ui_state.notifications.err(format!(
                "Could not write the prompt for the editor: {error}"
            ));
            return;
        }

        editor_pause.store(true, std::sync::atomic::Ordering::Relaxed);
        let _ = terminal_ui.exit();
        let _ = crossterm::terminal::disable_raw_mode();
        let _ = crossterm::terminal::Clear(crossterm::terminal::ClearType::All);
        let _ = crossterm::execute!(std::io::stdout(), crossterm::cursor::MoveTo(0, 0));

        let outcome = std::process::Command::new(&program)
            .args(&parts)
            .arg(&path)
            .stdin(std::process::Stdio::inherit())
            .stdout(std::process::Stdio::inherit())
            .stderr(std::process::Stdio::inherit())
            .current_dir(&self.cwd)
            .status();

        let _ = crossterm::terminal::enable_raw_mode();
        let _ = terminal_ui.enter();
        editor_pause.store(false, std::sync::atomic::Ordering::Relaxed);

        match outcome {
            Err(error) => {
                ui_state
                    .notifications
                    .err(format!("Could not run {program}: {error}"));
            }
            Ok(status) if !status.success() => {
                // A non-zero exit is an editor saying "do not use this". The
                // line keeps what it had.
                ui_state.notifications.warn(format!(
                    "{program} exited with {status}; the prompt is unchanged."
                ));
            }
            Ok(_) => {
                // The file came back empty when the person cleared the line in
                // the editor, which means the line is cleared here too — so
                // both outcomes write the buffer, and the only difference is
                // what the notice says.
                let text = std::fs::read_to_string(&path).unwrap_or_default();
                let loaded = crate::external_editor::prompt_from_file(&text);
                let lines = loaded.as_deref().map_or(0, |prompt| prompt.lines().count());
                ui_state.input.text = loaded.unwrap_or_default();
                ui_state.input.cursor = ui_state.input.text.len();
                ui_state.input.suggestion = None;
                ui_state.input.history_pos = 0;
                if lines > 0 {
                    ui_state.notifications.info(format!(
                        "Prompt loaded from {program} ({lines} line{})",
                        if lines == 1 { "" } else { "s" }
                    ));
                }
            }
        }
    }

    /// The agent roster, built from the live manager.
    async fn agent_roster(&self) -> codape_ui::picker::Picker {
        let Some(manager) = self.agents.manager.as_ref().map(Arc::clone) else {
            return crate::session_lists::agent_rows(&[]);
        };
        let manager = manager.lock().await;
        let rows: Vec<crate::session_lists::AgentRow> = manager
            .list_agents()
            .into_iter()
            .map(|agent| crate::session_lists::AgentRow {
                id: agent.task_handle.id.clone(),
                kind: format!("{:?}", agent.agent_type),
                status: format!("{:?}", agent.status()).to_lowercase(),
                prompt: agent.prompt.lines().next().unwrap_or("").trim().to_string(),
                resumable: !agent.transcript().is_empty(),
                pinned: self
                    .agents
                    .pinned_agents
                    .iter()
                    .any(|pinned| pinned == &agent.task_handle.id),
                name: self.agents.agent_names.get(&agent.task_handle.id).cloned(),
                group: self.agents.agent_groups.get(&agent.task_handle.id).cloned(),
            })
            .collect();
        drop(manager);
        crate::session_lists::agent_rows(&rows)
    }

    /// The rewritable points in the conversation.
    ///
    /// Drawn from the engine's session, not from the drawn transcript. The two
    /// are not the same list — command output and notices are drawn but were
    /// never sent, and a turn's text is stored in one message but drawn as
    /// several — and `perform_rewind` truncates the engine's list. Numbering
    /// the drawn one would hand a number to `perform_rewind` that names a
    /// different message.
    fn rewind_points(&self) -> codape_ui::picker::Picker {
        let Some(engine) = self.session.engine.as_ref() else {
            return crate::session_lists::rewind_rows(&[]);
        };
        let session = engine.session();
        let tool_names: std::collections::HashMap<String, String> = session
            .messages
            .iter()
            .filter_map(|message| match &message.content {
                codape_core::types::MessageContent::ToolCall(call) => {
                    Some((call.id.clone(), call.name.clone()))
                }
                _ => None,
            })
            .collect();
        let rows: Vec<crate::session_lists::RewindRow> = session
            .messages
            .iter()
            .enumerate()
            .map(|(index, message)| {
                let drawn = core_message_to_ui_message(message, &tool_names);
                crate::session_lists::RewindRow {
                    // `perform_rewind` keeps the first `n` messages, so the
                    // row for message index 0 is 1: rewinding to it leaves the
                    // opening message and nothing after it.
                    number: index + 1,
                    role: format!("{:?}", drawn.role),
                    preview: truncate_for_row(&drawn.content, 48),
                }
            })
            .collect();
        crate::session_lists::rewind_rows(&rows)
    }

    /// The installed themes, with the session's current one marked.
    fn theme_choices(&self, ui_state: &codape_ui::state::UiState) -> codape_ui::picker::Picker {
        let manager = self.theme_manager();
        crate::session_lists::theme_rows(&manager.names(), &ui_state.theme.name)
    }

    /// Installed plugins plus the configured marketplaces.
    ///
    /// Marketplaces are read from settings rather than from a startup
    /// snapshot: `/plugin marketplace add` writes the settings file mid-session
    /// and the next open of this list should see it. The on/off and pinned
    /// bits are read the same way for the same reason — the browser itself
    /// writes them, and a list that showed a switch's old state after being
    /// toggled would make the switch look broken.
    fn plugin_choices(&self) -> codape_ui::picker::Picker {
        let prefs = crate::plugin_prefs::PluginPrefs::load(&Self::user_settings_path());
        let plugins: Vec<crate::session_lists::PluginRow> = self
            .plugins
            .manager
            .as_ref()
            .map(|manager| {
                manager
                    .list_plugins()
                    .into_iter()
                    .map(|name| {
                        // What `/plugin components` calls a component, and what
                        // the row has space to say: the version and the state,
                        // then the path so a person can go look at it.
                        let detail = manager
                            .get_plugin(&name)
                            .map_or_else(String::new, |handle| {
                                format!(
                                    "{version} · {state:?} · {path}",
                                    version = handle.version,
                                    state = handle.state,
                                    path = handle.path.display()
                                )
                            });
                        crate::session_lists::PluginRow {
                            enabled: prefs.is_enabled(&name),
                            favorite: prefs.is_favorite(&name),
                            name,
                            detail,
                        }
                    })
                    .collect()
            })
            .unwrap_or_default();
        let marketplaces = self.configured_marketplace_names();
        crate::session_lists::plugin_rows(&plugins, &marketplaces)
    }

    /// The background jobs this workspace has a record of, newest first.
    ///
    /// Read from `.codape/jobs` each time rather than from a snapshot: a job
    /// that started or finished since the last open would otherwise show the
    /// state it had then, and the whole point of this list is to see the ones
    /// that are running now.
    fn job_choices(&self) -> codape_ui::picker::Picker {
        let store = codape_core::job_record::JobStore::new(&self.cwd);
        let mut records = match store.list() {
            Ok(records) => records,
            Err(error) => {
                return codape_ui::picker::Picker::new(
                    "Background jobs",
                    vec![
                        codape_ui::picker::PickerItem::new(
                            "",
                            format!("Could not read the job store: {error}"),
                        )
                        .disabled(""),
                    ],
                );
            }
        };
        // Newest first: the reason to open this list is usually the job just
        // started, and the store sorts by id, which is not a clock.
        records.sort_by_key(|record| std::cmp::Reverse(record.started_at_ms));
        let rows: Vec<crate::session_lists::JobRow> = records
            .iter()
            .map(|record| crate::session_lists::JobRow {
                id: record.id.clone(),
                kind: record.kind.label().to_string(),
                state: record.state.label().to_string(),
                description: record.description.clone(),
                has_output: record.kind != codape_core::job_record::JobKind::Cron,
            })
            .collect();
        crate::session_lists::job_rows(&rows)
    }

    /// The images waiting to ride on the next turn, as the browser shows them.
    ///
    /// Built from the pending list rather than from the transcript: the
    /// transcript keeps every picture a turn has already sent, and this list
    /// is only about the ones still owed to a turn that has not started.
    fn attachment_choices(&self) -> codape_ui::picker::Picker {
        let rows: Vec<crate::session_lists::AttachmentRow> = self
            .session
            .effects
            .pending_images
            .iter()
            .map(|image| crate::session_lists::AttachmentRow {
                media_type: image.media_type.clone(),
                bytes: decoded_size(&image.data),
            })
            .collect();
        crate::session_lists::attachment_rows(&rows)
    }

    /// Do what an accepted attachment row means.
    ///
    /// `Show` pushes the picture into the transcript — the same row a turn
    /// draws — so the person can recognise it. `Remove` and `RemoveAll` drop
    /// it from the pending list, which is the only thing that stops it being
    /// sent: the transcript row it may already have is a record of what a past
    /// mention attached, and deleting that would edit history rather than the
    /// request.
    fn act_on_attachment_choice(
        &mut self,
        choice: crate::session_lists::AttachmentChoice,
        ui_state: &mut codape_ui::state::UiState,
    ) {
        use crate::session_lists::AttachmentChoice;

        let pending = &mut self.session.effects.pending_images;
        match choice {
            AttachmentChoice::Show(index) => {
                let Some(image) = pending.get(index) else {
                    ui_state
                        .notifications
                        .warn("That image is no longer attached.");
                    return;
                };
                Self::push_attached_images(ui_state, std::slice::from_ref(image));
            }
            AttachmentChoice::Remove(index) => {
                if index >= pending.len() {
                    ui_state
                        .notifications
                        .warn("That image is no longer attached.");
                    return;
                }
                let media_type = pending.remove(index).media_type;
                let left = pending.len();
                ui_state.notifications.info(match left {
                    0 => format!("Removed {media_type}; the next turn sends no images."),
                    1 => format!("Removed {media_type}; 1 image still attached."),
                    other => format!("Removed {media_type}; {other} images still attached."),
                });
            }
            AttachmentChoice::RemoveAll => {
                let count = pending.len();
                pending.clear();
                ui_state.notifications.info(format!(
                    "Removed {count} image(s); the next turn sends none."
                ));
            }
        }
    }

    /// Act on one row of the background-job panel.
    ///
    /// The three rows are the three things `JobOutput` and `JobKill` do by id,
    /// reached without remembering one. Output opens in the detail overlay
    /// rather than in the transcript so a long log does not scroll the
    /// conversation away; the overlay is scrollable and closes on the next key.
    async fn act_on_job_choice(
        &self,
        choice: crate::session_lists::JobChoice,
        ui_state: &mut codape_ui::state::UiState,
    ) {
        use crate::session_lists::JobChoice;
        use codape_core::job_record::{JobState, JobStore};

        let store = JobStore::new(&self.cwd);
        match choice {
            JobChoice::Output(id) => {
                let path = store.root().join(format!("{id}.out"));
                let text = std::fs::read_to_string(&path).unwrap_or_default();
                let record = store.load(&id).ok().flatten();
                let title = record.as_ref().map_or_else(
                    || format!("Job {id}"),
                    |record| {
                        format!(
                            "Job {id} · {} · {}",
                            record.kind.label(),
                            record.state.label()
                        )
                    },
                );
                let body = if text.trim().is_empty() {
                    format!(
                        "No output yet.\n\nThe job writes to {} while it runs.",
                        path.display()
                    )
                } else {
                    text
                };
                show_detail_overlay(ui_state, title, body);
            }
            JobChoice::Kill(id) => {
                let Some(record) = store.load(&id).ok().flatten() else {
                    ui_state
                        .notifications
                        .warn(format!("Job {id} is no longer in the store."));
                    return;
                };
                if record.state != JobState::Running {
                    ui_state.notifications.info(format!(
                        "Job {id} already ended ({}); nothing to stop.",
                        record.state.label()
                    ));
                    return;
                }
                let message = if let Some(pid) = record
                    .pid
                    .filter(|pid| codape_tools::job_control::group_exists(*pid))
                {
                    codape_tools::job_control::terminate_group(pid).await;
                    let _ = store.settle(
                        &id,
                        JobState::Failed,
                        codape_core::task::now_ms(),
                        None,
                        Some("stopped from the job panel".to_string()),
                    );
                    format!("Stopped job {id} (pid {pid}) and its process group.")
                } else {
                    let _ = store.settle(
                        &id,
                        JobState::Failed,
                        codape_core::task::now_ms(),
                        None,
                        Some("the process was already gone".to_string()),
                    );
                    format!("Job {id} was not running: its process group is already gone.")
                };
                ui_state.notifications.info(message);
            }
            JobChoice::Forget(id) => match store.remove(&id) {
                Ok(true) => ui_state
                    .notifications
                    .info(format!("Forgot job {id} (removed its record).")),
                Ok(false) => ui_state
                    .notifications
                    .warn(format!("Job {id} is no longer in the store.")),
                Err(error) => ui_state
                    .notifications
                    .err(format!("Could not remove job {id}: {error}")),
            },
        }
    }

    /// The user's settings file — where a preference that belongs to this
    /// machine, rather than to the repository, is kept.
    fn user_settings_path() -> std::path::PathBuf {
        codape_config::config_home().join("settings.json")
    }

    /// Record the output style `/style` just applied, as `output_style`.
    ///
    /// The name, not the prompt text, so a plugin that revises a style reaches
    /// the next session too. The returned sentence goes on the end of
    /// `/style`'s own output — the application already succeeded, and a write
    /// that failed is a footnote to it, not a reason to report the style as
    /// unapplied.
    ///
    /// `output_style` has to be in `KNOWN_SETTINGS_FIELDS`; a key missing from
    /// that table rejects the whole file at the next load, so writing one that
    /// is not listed would quietly cost the person every other setting.
    fn persist_output_style_at(name: &str, path: &std::path::Path) -> String {
        let mut document = std::fs::read_to_string(path)
            .ok()
            .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
            .unwrap_or_else(|| serde_json::json!({}));
        if let Some(object) = document.as_object_mut() {
            object.insert(
                "output_style".to_string(),
                serde_json::Value::String(name.to_string()),
            );
        } else {
            document = serde_json::json!({ "output_style": name });
        }
        match write_settings_document(path, &document) {
            Ok(()) => " Saved to settings.json.".to_string(),
            Err(error) => format!(" Could not save it to settings.json: {error}."),
        }
    }

    /// Every session this workspace has a transcript for, newest first.
    ///
    /// The list the session picker draws. It reads the same merged view
    /// `/resume <fragment>` searches — the index when it has rows, the
    /// transcripts when it does not — because a picker that disagreed with
    /// the command would offer rows the command could not resolve.
    ///
    /// The bound is generous rather than small: the picker filters as you
    /// type, so a list cut short at ten would hide the session someone is
    /// looking for while costing nothing to include.
    fn session_choices(&self) -> codape_ui::picker::Picker {
        let metas = crate::session_resume::list_recent_sessions(&self.cwd, 50);
        let rows = crate::session_resume::session_rows_from(&metas, chrono::Utc::now());
        crate::session_lists::session_rows(&rows)
    }

    /// The marketplaces the settings files name, as `(name, url)`.
    fn configured_marketplace_names(&self) -> Vec<(String, String)> {
        let service = codape_config::settings::ConfigService::new(
            codape_config::config_home().join("settings.json"),
            crate::orchestrator::StartupOrchestrator::find_project_config(&self.cwd),
        )
        .with_local_config_path(
            std::path::Path::new(&self.cwd).join(".codape/settings.local.json"),
        );
        let host = service.load_plugin_host_config();
        crate::orchestrator::StartupOrchestrator::configured_marketplaces(&host.marketplaces)
    }

    /// Handle a key while a modal list owns the keyboard.
    ///
    /// One branch for every list: the type is carried by the row keys, which
    /// [`crate::session_lists`] writes and reads back. That keeps this out of
    /// `handle_key_event`, which is already over the line limit.
    async fn handle_list_key(
        &mut self,
        key: &crossterm::event::KeyEvent,
        ui_state: &mut codape_ui::state::UiState,
    ) -> TuiKeyFlow {
        use codape_ui::keybindings::{Action as Shortcut, Context as ShortcutContext};

        let shortcut = self.shortcut(ShortcutContext::List, key);
        // Esc is `Cancel`, which lives in the Chat context; a list is modal,
        // so the chat binding is the one that closes it.
        let cancel = shortcut == Some(Shortcut::Cancel)
            || self.shortcut(ShortcutContext::Chat, key) == Some(Shortcut::Cancel);

        let mut accepted: Option<String> = None;
        let mut refusal: Option<String> = None;

        // The menu keeps its own picker open across an accept; only `accepted`
        // tells the two apart below. Matched as one arm because the
        // interaction — filter, highlight, accept — is the same; what differs
        // is what happens to the box afterwards.
        let menu_open = matches!(
            ui_state.overlays.top(),
            Some(codape_ui::overlay::Overlay::Settings(_))
        );
        if let Some(
            codape_ui::overlay::Overlay::List(picker)
            | codape_ui::overlay::Overlay::Settings(picker),
        ) = ui_state.overlays.top_mut()
        {
            match shortcut {
                Some(Shortcut::ListPrevious) => picker.move_selection(-1),
                Some(Shortcut::ListNext) => picker.move_selection(1),
                Some(Shortcut::ListAccept) => match picker.accept() {
                    Some(key) => accepted = Some(key.to_string()),
                    None => refusal = picker.refusal(),
                },
                _ => match key.code {
                    // Typing filters. Modifiers are excluded so `ctrl+g` and
                    // friends stay openers rather than becoming letters.
                    crossterm::event::KeyCode::Char(character)
                        if !key.modifiers.intersects(
                            crossterm::event::KeyModifiers::CONTROL
                                | crossterm::event::KeyModifiers::ALT,
                        ) =>
                    {
                        picker.push_query(character);
                    }
                    crossterm::event::KeyCode::Backspace => picker.pop_query(),
                    _ => {}
                },
            }
        }

        if cancel {
            ui_state.overlays.pop();
            return TuiKeyFlow::Handled;
        }
        if let Some(message) = refusal {
            ui_state.notifications.warn(message);
            return TuiKeyFlow::Handled;
        }
        if let Some(key) = accepted {
            if !menu_open {
                ui_state.overlays.pop();
            }
            self.act_on_list_choice(&key, ui_state).await;
            return TuiKeyFlow::Handled;
        }
        TuiKeyFlow::Handled
    }

    /// Do what an accepted row means.
    ///
    /// The key's prefix says which list it came from, so the lists do not need
    /// a parallel enum threaded through the UI crate.
    async fn act_on_list_choice(
        &mut self,
        key: &str,
        ui_state: &mut codape_ui::state::UiState,
    ) -> bool {
        use crate::session_lists::AgentChoice;

        // A settings row is not a choice that closes the menu: a person
        // adjusting settings changes several in a row, and a menu that closed
        // after each press would make the second cost a reopen. The row is
        // written, then the box is replaced in place with one rebuilt from the
        // file — so the value column shows what the file now says, and the
        // highlight stays on the row being adjusted.
        if let Some(setting) = crate::settings_menu::key_from_row(key).map(str::to_string) {
            let (selected, query) = match ui_state.overlays.top() {
                Some(codape_ui::overlay::Overlay::Settings(picker)) => {
                    (picker.selected, picker.query.clone())
                }
                _ => (0, String::new()),
            };
            self.apply_setting_row(&setting, ui_state);
            let mut picker = self.settings_choices();
            // The filter survives the rebuild: a person who narrowed the menu
            // to step one setting twice would otherwise have to retype it, and
            // the highlight means the row they just changed.
            picker.set_query(query);
            picker.selected = selected.min(picker.visible().len().saturating_sub(1));
            ui_state.overlays.pop();
            ui_state
                .overlays
                .push(codape_ui::overlay::Overlay::Settings(picker));
            return true;
        }

        if let Some(choice) = AgentChoice::parse(key) {
            match choice {
                AgentChoice::Logs(id) => {
                    let text = match codape_agents::read_agent_log(&id) {
                        Err(error) => format!("Could not read the log for {id}: {error}"),
                        Ok(events) if events.is_empty() => format!("No logged events for {id}."),
                        Ok(events) => {
                            let total = events.len();
                            let mut lines = vec![format!("{total} event(s) for {id} (last 20):")];
                            for event in events.iter().rev().take(20).rev() {
                                lines.push(format!("  {event:?}"));
                            }
                            lines.join("\n")
                        }
                    };
                    ui_state.messages.push(codape_ui::message_list::Message {
                        role: codape_ui::message_list::MessageRole::Assistant,
                        content: text.into(),
                        tool_name: None,
                        streaming: false,
                        folded: false,
                        image: None,
                    });
                }
                AgentChoice::Follow(id) => {
                    // Same path `/agents follow <id>` takes. The manager hands
                    // out a receiver synchronously, so the lock is held only
                    // long enough to take one.
                    let Some(manager) = self.agents.manager.as_ref().map(Arc::clone) else {
                        ui_state
                            .notifications
                            .warn("No agent manager is running in this session.");
                        return true;
                    };
                    let subscription = manager.lock().await.subscribe_to_agent(&id);
                    match subscription {
                        Some(receiver) => {
                            self.agents.observable_rx = Some(receiver);
                            ui_state
                                .notifications
                                .info(format!("Following observable events from agent {id}."));
                        }
                        None => ui_state
                            .notifications
                            .warn(format!("Agent {id} has no event channel to subscribe to.")),
                    }
                }
                AgentChoice::TogglePin(id) => {
                    // Flip the preference and say which way it went. Pinning
                    // orders the *next* roster — the open list is a snapshot
                    // taken when the key was pressed — so the notice is what
                    // confirms the row did something.
                    let pinned =
                        crate::session_lists::toggle_pin(&mut self.agents.pinned_agents, &id);
                    ui_state.notifications.info(if pinned {
                        format!("Pinned agent {id} to the top of the roster.")
                    } else {
                        format!("Unpinned agent {id}.")
                    });
                }
                AgentChoice::Rename(id) => {
                    // The list closes and a field opens over the transcript:
                    // the answer is a string the roster cannot enumerate, so
                    // there is no row to pick.
                    let current = self
                        .agents
                        .agent_names
                        .get(&id)
                        .cloned()
                        .unwrap_or_default();
                    ui_state.overlays.clear();
                    Self::open_agent_name_field(
                        &id,
                        "Rename this agent",
                        &current,
                        "rename",
                        ui_state,
                    );
                }
                AgentChoice::Group(id) => {
                    let current = self
                        .agents
                        .agent_groups
                        .get(&id)
                        .cloned()
                        .unwrap_or_default();
                    ui_state.overlays.clear();
                    Self::open_agent_name_field(
                        &id,
                        "Move this agent into a group (empty to remove)",
                        &current,
                        "group",
                        ui_state,
                    );
                }
            }
            return true;
        }
        // A rewind row is a bare message number.
        if let Ok(number) = key.parse::<usize>() {
            let message = match self.perform_rewind(number) {
                Ok((removed, restored, removed_files)) => format!(
                    "Rewound to message {number}. {removed} messages removed. {restored} \
                     file(s) restored, {removed_files} created file(s) removed."
                ),
                Err(error) => error,
            };
            ui_state.messages.push(codape_ui::message_list::Message {
                role: codape_ui::message_list::MessageRole::System,
                content: message.into(),
                tool_name: None,
                streaming: false,
                folded: false,
                image: None,
            });
            return true;
        }
        if let Some(choice) = crate::session_lists::PluginChoice::parse(key) {
            self.act_on_plugin_choice(choice, ui_state);
            return true;
        }
        if let Some(choice) = crate::session_lists::AttachmentChoice::parse(key) {
            self.act_on_attachment_choice(choice, ui_state);
            return true;
        }
        if let Some(choice) = crate::session_lists::JobChoice::parse(key) {
            self.act_on_job_choice(choice, ui_state).await;
            return true;
        }
        if let Some(session_id) = crate::session_lists::session_id_from_key(key) {
            // The same path `/resume <id>` takes, including the "a turn is
            // running" guard. That check lives on the slash-command arm, but
            // the engine is moved into the running task and `resume_tui_session`
            // would find nothing to load it back into — so the guard has to be
            // here too, not only where the command is typed.
            if self.running_query.is_some() {
                ui_state
                    .notifications
                    .warn("Finish or cancel the active turn before resuming another session.");
                return true;
            }
            // `resume_tui_session` pushes the transcript row itself when it
            // succeeds; a failure has no row and would otherwise be visible
            // only as a notification beside a picker that just closed.
            if let Err(error) = self.resume_tui_session(Some(session_id), ui_state) {
                ui_state.notifications.err(&error);
                ui_state.messages.push(codape_ui::message_list::Message {
                    role: codape_ui::message_list::MessageRole::System,
                    content: format!("Error: {error}").into(),
                    tool_name: None,
                    streaming: false,
                    folded: false,
                    image: None,
                });
            }
            return true;
        }
        if let Some(name) = key.strip_prefix("marketplace:") {
            ui_state.notifications.info(format!(
                "Marketplace: {name} · /plugin marketplace add <name> <url> to add more"
            ));
            return true;
        }
        // A theme row is a bare theme name. Tried last, so a numeric key is a
        // message number rather than a theme.
        if self.apply_tui_theme(ui_state, key) {
            ui_state
                .notifications
                .info(format!("Theme changed to: {key}"));
            return true;
        }
        false
    }

    /// Handle one key press from the interactive loop.
    ///
    /// Returns [`TuiKeyFlow::Handled`] for every key it consumed and
    /// [`TuiKeyFlow::Quit`] only for Ctrl+D, which is the one key that ends
    /// the session. Anything else is left to the caller to act on.
    ///
    /// Extracted from `run_tui` so the loop reads as one `select!` over its
    /// sources; the key map is a page of its own here instead of a thousand
    /// lines inside it. Still over the 400-line limit: the insert-mode key map
    /// and the Vim action arms are one dispatch table, and splitting them
    /// again would scatter `vim.mode` transitions across functions.
    #[allow(clippy::too_many_lines, clippy::too_many_arguments)]
    async fn handle_key_event(
        &mut self,
        key: crossterm::event::KeyEvent,
        ui_state: &mut codape_ui::state::UiState,
        live: &mut InteractiveLive,
        vim: &mut codape_ui::vim::VimState,
        thinking: &mut bool,
        query_done_rx: &mut Option<
            tokio::sync::oneshot::Receiver<(QueryEngine, Result<TerminalReason, String>)>,
        >,
        elicit_rx: &mut Option<tokio::sync::mpsc::Receiver<codape_tools::ElicitRequest>>,
        tui_elicit_rx: &mut Option<tokio::sync::mpsc::Receiver<TuiElicitationRequest>>,
        queued_prompts: &mut std::collections::VecDeque<String>,
    ) -> TuiKeyFlow {
        use codape_ui::input::{InputAction, InputBuffer};
        use codape_ui::keybindings::{Action as Shortcut, ChordStep, Context as ShortcutContext};
        use codape_ui::overlay::Overlay;
        use codape_ui::state::ViewMode;
        use codape_ui::vim::{VimAction, VimMode};
        use crossterm::event::{KeyCode, KeyModifiers};

        // Windows always reports key releases, and the
        // disambiguated protocol can too; acting on them
        // types every character twice.
        let Some(key) = codape_ui::input::key_press(key) else {
            return TuiKeyFlow::Handled;
        };
        // A multi-field MCP form owns the keyboard while
        // it is open: navigation, editing, submit, cancel.
        if self.mcp.pending_form.is_some() && self.handle_mcp_form_key(&key, ui_state) {
            return TuiKeyFlow::Handled;
        }
        // Shift is the difference between the two meanings the letter has
        // grown: plain ctrl+c interrupts, and ctrl+shift+c is the transcript
        // copy below. Asking the binding table rather than testing the
        // modifier means an unbound (or rebound) copy action falls back to the
        // interrupt instead of typing a literal `c` into the prompt; a
        // terminal that reports neither SHIFT nor an uppercase letter sends
        // the same event for both, and there the interrupt is the safe
        // reading. The interrupt itself stays hardcoded on purpose — stopping
        // a running turn must not depend on a binding being configured.
        //
        // The guards repeat the copy arm's own, so the key can never be taken
        // for the copy here and then declined there: with a dialog or a
        // pending permission open, ctrl+shift+c is still the way out.
        let copy_key = !ui_state.overlays.is_active()
            && live.pending_confirmation.is_none()
            && self.shortcut(ShortcutContext::Chat, &key) == Some(Shortcut::CopyTranscript);
        if key.code == KeyCode::Char('c')
            && key.modifiers.contains(KeyModifiers::CONTROL)
            && !copy_key
        {
            if let Some(request) = live.pending_confirmation.take() {
                self.respond_to_confirmation(
                    request,
                    ConfirmationResponse::Denied,
                    ui_state,
                    &mut live.phase,
                )
                .await;
                return TuiKeyFlow::Handled;
            }
            if *thinking {
                self.stop_running_query(
                    ui_state,
                    thinking,
                    &mut live.phase,
                    query_done_rx,
                    elicit_rx,
                    tui_elicit_rx,
                    " (interrupted)",
                );
                live.pending_confirmation = None;
                return TuiKeyFlow::Handled;
            }
            if !ui_state.input.text.is_empty() {
                // Clear the line but keep what was
                // submitted: Up should still recall it.
                let history = ui_state.input.history.clone();
                ui_state.input = InputBuffer::new();
                ui_state.input.history = history;
            } else if ui_state.overlays.is_active() {
                ui_state.overlays.clear();
            }
            return TuiKeyFlow::Handled;
        }

        // Ctrl+D is "delete character"/EOF, and the shell's rule applies: it
        // quits only an empty prompt with nothing in flight. The old branch
        // quit unconditionally — a person editing a long prompt lost it, a
        // running turn was abandoned mid-tool, and the SessionEnd hook
        // recorded the abandonment as "completed".
        if key.code == KeyCode::Char('d') && key.modifiers.contains(KeyModifiers::CONTROL) {
            let busy = !ui_state.input.text.is_empty()
                || *thinking
                || live.pending_confirmation.is_some()
                || self.mcp.pending_form.is_some()
                || self.mcp.pending_elicitation.is_some();
            if busy {
                // The shell's rule: an empty prompt is EOF, anything else
                // means the key belongs to the input buffer, not to quit.
                return TuiKeyFlow::Handled;
            }
            return TuiKeyFlow::Quit;
        }

        // Ctrl+R: reverse search over the input history. While it is open it
        // owns the keyboard, the way the MCP form does, so a query character
        // cannot land on the line behind it.
        if ui_state.history_search.is_none()
            && self.shortcut(codape_ui::keybindings::Context::Chat, &key)
                == Some(codape_ui::keybindings::Action::HistorySearch)
        {
            ui_state.history_search = Some(codape_ui::history_search::HistorySearch::new(
                &ui_state.input.history,
                ui_state.input.text.clone(),
            ));
            return TuiKeyFlow::Handled;
        }
        if ui_state.history_search.is_some() {
            // The search has its own key table: up/down walk the matches,
            // enter/tab put one on the line, esc drops back to what was typed.
            // Keys the table does not name still edit the query below.
            let shortcut = self.shortcut(codape_ui::keybindings::Context::HistorySearch, &key);
            let history = ui_state.input.history.clone();
            let mut accept: Option<String> = None;
            let mut cancel = false;
            if let Some(search) = ui_state.history_search.as_mut() {
                match shortcut {
                    Some(Shortcut::HistorySearchCancel) => cancel = true,
                    // Enter puts the highlighted entry on the line rather
                    // than submitting it: Ctrl+R followed by Enter in a shell
                    // *runs* the command, but here Enter submits a prompt to
                    // the model, and picking from the list is not the same
                    // decision as sending it.
                    Some(Shortcut::HistorySearchAccept) => {
                        accept = Some(
                            search
                                .current()
                                .unwrap_or_else(|| search.original())
                                .to_string(),
                        );
                    }
                    Some(Shortcut::HistorySearchPrevious) => search.move_selection(-1),
                    Some(Shortcut::HistorySearchNext) => search.move_selection(1),
                    _ => match key.code {
                        KeyCode::Backspace => search.pop_char(&history),
                        KeyCode::Char(c)
                            if !key.modifiers.contains(KeyModifiers::CONTROL)
                                && !c.is_control() =>
                        {
                            search.push_char(c, &history);
                        }
                        _ => {}
                    },
                }
            }
            if cancel {
                let original = ui_state
                    .history_search
                    .take()
                    .map_or_else(String::new, |search| search.original().to_string());
                ui_state.input.text = original;
            } else if let Some(text) = accept {
                ui_state.history_search = None;
                ui_state.input.text = text;
            }
            ui_state.input.cursor = ui_state.input.text.len();
            return TuiKeyFlow::Handled;
        }

        // Informational overlays do not own the keyboard.
        // Dismiss one on the next key and handle that key
        // normally, so typing `/status` after a failure
        // both closes the dialog and reaches the input.
        //
        // A detail body can be taller than its box — the help page is roughly
        // twice as tall — so the keys that move through it scroll it instead
        // of closing it. Anything else dismisses, which keeps the old
        // "press any key" behaviour for a body that fits.
        if let Some(codape_ui::overlay::Overlay::Detail { scroll, .. }) =
            ui_state.overlays.top_mut()
        {
            let page = u16::try_from(ui_state.messages.viewport_height.max(1)).unwrap_or(u16::MAX);
            // How far the body moves, as an unsigned row count plus a
            // direction. A signed step would need a lossy cast to apply, and
            // the two directions are not symmetric anyway: one saturates at
            // the top, the other at the bottom.
            let step = match key.code {
                KeyCode::Up => Some((1u16, true)),
                KeyCode::Down => Some((1, false)),
                KeyCode::PageUp => Some((page, true)),
                KeyCode::PageDown => Some((page, false)),
                _ => None,
            };
            if let Some((amount, up)) = step {
                *scroll = if up {
                    scroll.saturating_sub(amount)
                } else {
                    scroll.saturating_add(amount)
                };
                return TuiKeyFlow::Handled;
            }
        }
        if matches!(
            ui_state.overlays.top(),
            Some(
                codape_ui::overlay::Overlay::Detail { .. }
                    | codape_ui::overlay::Overlay::Notification { .. }
            )
        ) {
            ui_state.overlays.clear();
        }

        // A modal list owns the keyboard while it is open: typing narrows it
        // rather than reaching the line, and the arrows move its highlight.
        // Handled before the global shortcuts so an opener cannot stack a
        // second list on top of one already showing rows.
        if matches!(
            ui_state.overlays.top(),
            Some(codape_ui::overlay::Overlay::List(_) | codape_ui::overlay::Overlay::Settings(_))
        ) {
            return self.handle_list_key(&key, ui_state).await;
        }

        // A mod UI block owns Tab/Shift+Tab, Enter and Esc
        // only when it has focus and no overlay is asking
        // for the keyboard. Ordinary characters are never
        // consumed here, so typing still reaches the line.
        if !ui_state.overlays.is_active()
            && live.pending_confirmation.is_none()
            && let Some(action) = mod_ui_key_action(
                key.code,
                key.modifiers,
                live.mod_ui_focus.focused,
                live.mod_ui_focus.button_count(),
            )
        {
            match action {
                ModUiKeyAction::FocusNext | ModUiKeyAction::FocusPrevious => {
                    live.mod_ui_focus
                        .cycle(matches!(action, ModUiKeyAction::FocusNext));
                    self.redraw_mod_ui_focus(ui_state, &mut live.mod_ui_focus);
                }
                ModUiKeyAction::ClearFocus => {
                    live.mod_ui_focus.clear_focus();
                    self.redraw_mod_ui_focus(ui_state, &mut live.mod_ui_focus);
                }
                ModUiKeyAction::Activate => {
                    if let Some(id) = live.mod_ui_focus.focused_id().map(str::to_string) {
                        self.activate_mod_ui_button(ui_state, &mut live.mod_ui_focus, id)
                            .await;
                    }
                }
            }
            return TuiKeyFlow::Handled;
        }

        // Global shortcuts, from the keybindings table rather than a literal
        // key: `Shift+Tab` cycles the permission mode, `Ctrl+O` folds tool
        // output, and `Ctrl+Shift+S` splits the pane. Rebinding one in
        // keybindings.json moves it here.
        //
        // The arms live in `handle_chat_shortcut`, which is one dispatch table
        // rather than a page of `handle_key_event`: every chord "completes"
        // into an action and arrives here, so the table is what a key map
        // reader needs and nothing else.
        let shortcut = match live
            .chord
            .press(&self.ui.keybindings, ShortcutContext::Chat, &key)
        {
            ChordStep::Pending => {
                // The first half of a chord. Held rather than acted on: the
                // key it is may mean something alone, and the timeout in the
                // loop replays it if no second half arrives.
                live.chord_deadline =
                    Some(std::time::Instant::now() + codape_ui::keybindings::CHORD_TIMEOUT);
                return TuiKeyFlow::Handled;
            }
            ChordStep::Complete(action) => {
                live.chord_deadline = None;
                Some(action)
            }
            ChordStep::Pass => {
                live.chord_deadline = None;
                self.shortcut(ShortcutContext::Chat, &key)
            }
        };
        if let Some(shortcut) = shortcut
            && let Some(flow) = self
                .handle_chat_shortcut(
                    shortcut,
                    ui_state,
                    live,
                    thinking,
                    query_done_rx,
                    elicit_rx,
                    tui_elicit_rx,
                    queued_prompts,
                )
                .await
        {
            return flow;
        }

        // The rename field owns the keyboard while it is open: every letter
        // typed is the name, so none of it may reach the input line behind it.
        if matches!(
            ui_state.overlays.top(),
            Some(codape_ui::overlay::Overlay::TextInput(_))
        ) {
            let mut accepted = false;
            let mut cancel = false;
            if let Some(codape_ui::overlay::Overlay::TextInput(field)) = ui_state.overlays.top_mut()
            {
                match key.code {
                    KeyCode::Char(character) => field.push(character),
                    KeyCode::Backspace => field.backspace(),
                    KeyCode::Enter => accepted = true,
                    KeyCode::Esc => cancel = true,
                    _ => {}
                }
            }
            if accepted {
                let (key, text) = match ui_state.overlays.pop() {
                    Some(codape_ui::overlay::Overlay::TextInput(field)) => (field.key, field.text),
                    _ => (String::new(), String::new()),
                };
                // One field, more than one question. The key says which:
                // `<rename|group>:<agent-id>` is a roster label, and the bare
                // install key is a plugin source. Deciding here rather than
                // giving each question its own overlay variant keeps the
                // field's key handling in one place.
                if key == crate::session_lists::PLUGIN_INSTALL_KEY {
                    self.start_plugin_install(&text, ui_state);
                } else {
                    self.save_roster_name(&key, &text, ui_state);
                }
            } else if cancel {
                ui_state.overlays.pop();
            }
            return TuiKeyFlow::Handled;
        }

        // The effort slider owns the keyboard while it is open, for the same
        // reason the model picker does: the arrows change a setting.
        if matches!(
            ui_state.overlays.top(),
            Some(codape_ui::overlay::Overlay::EffortSlider(_))
        ) {
            let mut apply = false;
            let mut cancel = false;
            if let Some(codape_ui::overlay::Overlay::EffortSlider(slider)) =
                ui_state.overlays.top_mut()
            {
                match key.code {
                    KeyCode::Left => slider.move_by(-1),
                    KeyCode::Right => slider.move_by(1),
                    KeyCode::Enter => apply = true,
                    KeyCode::Esc => cancel = true,
                    _ => {}
                }
            }
            if apply {
                let effort = match ui_state.overlays.pop() {
                    Some(codape_ui::overlay::Overlay::EffortSlider(slider)) => slider.effort,
                    _ => None,
                };
                self.apply_reasoning_effort(effort.as_deref());
                let shown = effort.as_deref().unwrap_or("off").to_string();
                ui_state
                    .notifications
                    .success(format!("Reasoning effort: {shown}"));
            } else if cancel {
                ui_state.overlays.pop();
            }
            return TuiKeyFlow::Handled;
        }

        // The model picker owns the keyboard while it is open: the arrows
        // change a setting, so a stray keypress must not also reach the input
        // line behind it.
        if matches!(
            ui_state.overlays.top(),
            Some(codape_ui::overlay::Overlay::ModelPicker(_))
        ) {
            let mut apply = false;
            let mut cancel = false;
            if let Some(codape_ui::overlay::Overlay::ModelPicker(picker)) =
                ui_state.overlays.top_mut()
            {
                match key.code {
                    KeyCode::Tab | KeyCode::BackTab => {
                        picker.focus = match picker.focus {
                            codape_ui::overlay::PickerFocus::Model => {
                                codape_ui::overlay::PickerFocus::Effort
                            }
                            codape_ui::overlay::PickerFocus::Effort => {
                                codape_ui::overlay::PickerFocus::Model
                            }
                        };
                    }
                    KeyCode::Left | KeyCode::Right => {
                        let delta = if key.code == KeyCode::Left { -1 } else { 1 };
                        match picker.focus {
                            codape_ui::overlay::PickerFocus::Model => picker.move_model(delta),
                            codape_ui::overlay::PickerFocus::Effort => picker.move_effort(delta),
                        }
                    }
                    KeyCode::Enter => apply = true,
                    KeyCode::Esc => cancel = true,
                    _ => {}
                }
            }
            if apply {
                let (model, effort) = match ui_state.overlays.pop() {
                    Some(codape_ui::overlay::Overlay::ModelPicker(picker)) => {
                        (picker.selected_model().map(str::to_string), picker.effort)
                    }
                    _ => (None, None),
                };
                if let Some(model) = model {
                    self.set_model(ModelId::from_alias(&model));
                }
                self.apply_reasoning_effort(effort.as_deref());
                let effort = effort.as_deref().unwrap_or("off");
                ui_state
                    .notifications
                    .success(format!("{} · effort {effort}", self.model.current.0));
            } else if cancel {
                ui_state.overlays.pop();
            }
            return TuiKeyFlow::Handled;
        }

        // Handle Confirm overlay for destructive commands
        if matches!(
            ui_state.overlays.top(),
            Some(codape_ui::overlay::Overlay::Confirm { .. })
        ) {
            // `y` runs, `n` and `esc` cancel — all three from the table, so a
            // person who bound something else to them gets it.
            match self.shortcut(ShortcutContext::Confirmation, &key) {
                Some(Shortcut::ConfirmYes) => {
                    ui_state.overlays.pop();
                    if let Some((cmd, args)) = self.permissions.pending_destructive_cmd.take() {
                        self.execute_and_display_command(&cmd, &args, ui_state);
                    } else if let Some(command) = self.permissions.pending_shell_command.take() {
                        self.spawn_shell_command(command, ui_state);
                    }
                }
                Some(Shortcut::ConfirmNo) => {
                    ui_state.overlays.pop();
                    self.permissions.pending_destructive_cmd = None;
                    if let Some(command) = self.permissions.pending_shell_command.take() {
                        ui_state.messages.push(codape_ui::message_list::Message {
                            role: codape_ui::message_list::MessageRole::System,
                            content: format!("Not run: {command}").into(),
                            tool_name: None,
                            streaming: false,
                            folded: false,
                            image: None,
                        });
                    } else {
                        ui_state.messages.push(codape_ui::message_list::Message {
                            role: codape_ui::message_list::MessageRole::System,
                            content: "Command cancelled.".into(),
                            tool_name: None,
                            streaming: false,
                            folded: false,
                            image: None,
                        });
                    }
                }
                _ => {}
            }
            return TuiKeyFlow::Handled;
        }

        if matches!(
            ui_state.overlays.top(),
            Some(codape_ui::overlay::Overlay::PermissionDialog { .. })
        ) {
            match self.shortcut(ShortcutContext::PermissionDialog, &key) {
                Some(Shortcut::PermissionAllow) => {
                    if let Some(request) = live.pending_confirmation.take() {
                        self.respond_to_confirmation(
                            request,
                            ConfirmationResponse::Approved,
                            ui_state,
                            &mut live.phase,
                        )
                        .await;
                    }
                }
                Some(Shortcut::PermissionAllowSession) => {
                    if let Some(request) = live.pending_confirmation.take() {
                        self.respond_to_confirmation(
                            request,
                            ConfirmationResponse::ApproveSession,
                            ui_state,
                            &mut live.phase,
                        )
                        .await;
                    }
                }
                Some(Shortcut::PermissionDeny) => {
                    if let Some(request) = live.pending_confirmation.take() {
                        self.respond_to_confirmation(
                            request,
                            ConfirmationResponse::Denied,
                            ui_state,
                            &mut live.phase,
                        )
                        .await;
                    } else {
                        clear_permission_overlay(ui_state);
                    }
                }
                _ => {}
            }
            return TuiKeyFlow::Handled;
        }

        let inline_palette_active = matches!(
            ui_state.overlays.top(),
            Some(codape_ui::overlay::Overlay::CommandPalette { query, .. })
                if query.starts_with('/')
        );
        if inline_palette_active
            && let Some(shortcut) = self.shortcut(ShortcutContext::Autocomplete, &key)
        {
            match shortcut {
                Shortcut::AutocompletePrevious => {
                    ui_state.overlays.move_palette_selection(-1);
                    return TuiKeyFlow::Handled;
                }
                Shortcut::AutocompleteNext => {
                    ui_state.overlays.move_palette_selection(1);
                    return TuiKeyFlow::Handled;
                }
                Shortcut::AutocompleteAccept => {
                    if let Some(command) = selected_palette_command(ui_state) {
                        ui_state.input.text = format!("{command} ");
                        ui_state.input.cursor = ui_state.input.text.len();
                        self.update_slash_suggestions(ui_state);
                    }
                    return TuiKeyFlow::Handled;
                }
                Shortcut::AutocompleteDismiss if vim.is_insert() => {
                    if matches!(
                        ui_state.overlays.top(),
                        Some(codape_ui::overlay::Overlay::CommandPalette { .. })
                    ) {
                        ui_state.overlays.pop();
                    }
                    return TuiKeyFlow::Handled;
                }
                _ => {}
            }
        }

        // The `@` palette: Up/Down walk the matches, Tab or Enter inserts the
        // highlighted path, Esc drops the list and keeps the text as typed.
        //
        // These four are consumed here rather than falling through, because
        // the end of the handler re-syncs the palette from the input line and
        // a fresh sync would reset the highlight Up/Down just moved.
        if matches!(
            ui_state.overlays.top(),
            Some(codape_ui::overlay::Overlay::FileMention { .. })
        ) {
            // `FileMention` inherits the palette's keys and adds Enter, which
            // is absent from the palette on purpose: in the `/` list Enter
            // submits the line, and only here does it mean "take this entry".
            let shortcut = self.shortcut(ShortcutContext::FileMention, &key);
            let mut insert: Option<String> = None;
            let mut dismiss = false;
            let mut consume = true;
            if let Some(codape_ui::overlay::Overlay::FileMention {
                files, selected, ..
            }) = ui_state.overlays.top_mut()
            {
                match shortcut {
                    Some(Shortcut::AutocompletePrevious) => {
                        *selected = selected.saturating_sub(1);
                    }
                    Some(Shortcut::AutocompleteNext) if !files.is_empty() => {
                        *selected = (*selected + 1).min(files.len() - 1);
                    }
                    Some(Shortcut::FileMentionAccept | Shortcut::AutocompleteAccept) => {
                        insert = files.get(*selected).cloned();
                    }
                    Some(Shortcut::AutocompleteDismiss) => dismiss = true,
                    // Everything else edits the line, which the sync at the
                    // end of the handler then folds into the list.
                    _ => consume = false,
                }
            }
            if let Some(path) = insert {
                ui_state.overlays.pop();
                ui_state.input.text =
                    replace_mention(&ui_state.input.text, ui_state.input.cursor, &path);
                ui_state.input.cursor = ui_state.input.text.len();
                ui_state.input.suggestion = None;
            } else if dismiss {
                ui_state.overlays.pop();
            }
            if consume {
                return TuiKeyFlow::Handled;
            }
        }

        // The cancel key (Esc unless rebound) means "stop the run" whether or
        // not Vim mode is on. Only the Vim path used to reach the interrupt,
        // so in the default mode Esc did nothing while the model was answering
        // — the one moment a person most wants it to.
        if !self.ui.vim_mode_enabled
            && self.shortcut(ShortcutContext::Chat, &key) == Some(Shortcut::Cancel)
        {
            if *thinking {
                self.stop_running_query(
                    ui_state,
                    thinking,
                    &mut live.phase,
                    query_done_rx,
                    elicit_rx,
                    tui_elicit_rx,
                    " (interrupted)",
                );
                live.pending_confirmation = None;
                return TuiKeyFlow::Handled;
            }
            if ui_state.overlays.is_active() {
                ui_state.overlays.clear();
            }
            ui_state.active_view = ViewMode::MainRepl;
            // The cancel key ends a selection too, which is what Esc means in
            // every other surface: "stop doing that". Otherwise it would take
            // a copy, or a click somewhere else, to get rid of it.
            ui_state.selection = None;
            return TuiKeyFlow::Handled;
        }

        let action = vim.handle_key(key);
        match action {
            VimAction::Submit => {
                if let Some(text) = ui_state.input.take() {
                    self.process_tui_input(
                        &text,
                        ui_state,
                        thinking,
                        &mut live.phase,
                        query_done_rx,
                        elicit_rx,
                        tui_elicit_rx,
                        queued_prompts,
                    );
                    // A successful `/init` queued `Setup`
                    // inside the synchronous dispatch;
                    // this is the async drain point for
                    // the TUI.
                    self.drain_pending_setup_hook().await;
                    // `/plugin install` queues its install the same
                    // way; it runs off the draw thread.
                    self.spawn_deferred_work();
                }
            }
            VimAction::Escape => {
                // Esc ends a transcript selection here too, as it does on the
                // non-Vim path: in Vim mode the key leaves insert mode as well,
                // and a highlight that neither that nor an interrupt removed
                // would need a click somewhere else to get rid of.
                ui_state.selection = None;
                if *thinking {
                    self.stop_running_query(
                        ui_state,
                        thinking,
                        &mut live.phase,
                        query_done_rx,
                        elicit_rx,
                        tui_elicit_rx,
                        " (cancelled)",
                    );
                    live.pending_confirmation = None;
                } else if vim.mode == VimMode::Normal {
                    ui_state.overlays.clear();
                    ui_state.active_view = ViewMode::MainRepl;
                }
            }
            VimAction::Insert => {
                if vim.is_insert() {
                    match key.code {
                        // A control character never enters the
                        // single-line buffer, whichever encoding
                        // delivered it. `key_event_to_action` guards
                        // this at the other input boundary; this
                        // inline Vim insert path has to apply the
                        // same rule.
                        KeyCode::Char(c) if !c.is_control() => {
                            ui_state.input.apply(&InputAction::InsertChar(c));
                        }
                        KeyCode::Backspace => {
                            ui_state.input.apply(&InputAction::Backspace);
                        }
                        KeyCode::Delete => {
                            ui_state.input.apply(&InputAction::Delete);
                        }
                        KeyCode::Left => {
                            ui_state.input.apply(&InputAction::CursorLeft);
                        }
                        KeyCode::Right => {
                            ui_state.input.apply(&InputAction::CursorRight);
                        }
                        KeyCode::Up => {
                            ui_state.input.apply(&InputAction::HistoryUp);
                        }
                        KeyCode::Down => {
                            ui_state.input.apply(&InputAction::HistoryDown);
                        }
                        KeyCode::Home => {
                            ui_state.input.apply(&InputAction::MoveToStart);
                        }
                        KeyCode::End => {
                            ui_state.input.apply(&InputAction::MoveToEnd);
                        }
                        KeyCode::PageUp => scroll_a_page(ui_state, true),
                        KeyCode::PageDown => scroll_a_page(ui_state, false),
                        _ => {}
                    }
                } else if self.ui.vim_mode_enabled {
                    vim.mode = VimMode::Insert;
                }
            }
            VimAction::Left(count) => {
                for _ in 0..count {
                    ui_state.input.apply(&InputAction::CursorLeft);
                }
            }
            VimAction::Right(count) => {
                for _ in 0..count {
                    ui_state.input.apply(&InputAction::CursorRight);
                }
            }
            VimAction::Up(count) => {
                // `k` moves to the line above once the
                // buffer has one. A single-line buffer has
                // no line above, so it keeps its original
                // meaning: walk back through history. A
                // Visual selection must never be replaced
                // by a history entry. The count applies to
                // both meanings, as `3k` does in Vim.
                if vim.is_visual() || ui_state.input.line_count() > 1 {
                    for _ in 0..count {
                        ui_state.input.move_line(-1);
                    }
                } else {
                    for _ in 0..count {
                        ui_state.input.apply(&InputAction::HistoryUp);
                    }
                }
            }
            VimAction::Down(count) => {
                if vim.is_visual() || ui_state.input.line_count() > 1 {
                    for _ in 0..count {
                        ui_state.input.move_line(1);
                    }
                } else {
                    for _ in 0..count {
                        ui_state.input.apply(&InputAction::HistoryDown);
                    }
                }
            }
            VimAction::JumpToStart => {
                ui_state.input.apply(&InputAction::MoveToStart);
            }
            VimAction::JumpToEnd => {
                ui_state.input.apply(&InputAction::MoveToEnd);
            }
            VimAction::DeleteToEnd => {
                ui_state.input.apply(&InputAction::KillToEnd);
            }
            VimAction::DeleteLine(count) => {
                // `dd` is a delete *and* a yank, so the
                // removed lines can be put back with `p`.
                let (yanked, linewise) = ui_state.input.yank_lines(count);
                vim.yank(&yanked);
                vim.yank_linewise = linewise;
                ui_state.input.delete_lines(count);
            }
            VimAction::DeleteWordForward(count) => {
                ui_state.input.delete_to_word_forward(count);
            }
            VimAction::DeleteWordBackward(count) => {
                ui_state.input.delete_to_word_backward(count);
            }
            VimAction::DeleteChar(count) => {
                for _ in 0..count {
                    ui_state.input.apply(&InputAction::Delete);
                }
            }
            VimAction::YankLine(count) => {
                let (yanked, linewise) = ui_state.input.yank_lines(count);
                vim.yank(&yanked);
                vim.yank_linewise = linewise;
            }
            VimAction::Paste(count) => {
                let yanked = vim.yanked().to_string();
                if vim.yank_linewise {
                    // A linewise register is put back as
                    // whole lines below the cursor line.
                    ui_state.input.paste_linewise(&yanked, count, true);
                } else {
                    // The register is text from this buffer
                    // today, but paste is still an
                    // insertion path: never let it carry a
                    // control character in.
                    let clean: String = yanked.chars().filter(|c| !c.is_control()).collect();
                    for _ in 0..count {
                        ui_state.input.paste(&clean);
                    }
                }
            }
            VimAction::Undo => {
                if let Some(prev) = vim.pop_undo() {
                    vim.push_undo(&ui_state.input.text);
                    ui_state.input.text = prev;
                    ui_state.input.cursor = ui_state.input.text.len();
                }
            }
            VimAction::PageUp => {
                let page = ui_state.messages.viewport_height.saturating_sub(2).max(1);
                ui_state.messages.scroll_up(page);
            }
            VimAction::PageDown => {
                let page = ui_state.messages.viewport_height.saturating_sub(2).max(1);
                ui_state.messages.scroll_down_by(page);
            }
            VimAction::HalfPageUp => {
                let half_page = (ui_state.messages.viewport_height / 2).max(1);
                ui_state.messages.scroll_up(half_page);
            }
            VimAction::HalfPageDown => {
                let half_page = (ui_state.messages.viewport_height / 2).max(1);
                ui_state.messages.scroll_down_by(half_page);
            }
            VimAction::JumpTop => {
                if vim.is_visual() || ui_state.input.line_count() > 1 {
                    // `gg` moves to the first line of the
                    // buffer.
                    ui_state.input.move_to_buffer_start();
                } else {
                    ui_state.messages.start = 0;
                    ui_state.messages.scroll_offset = usize::MAX;
                }
            }
            VimAction::JumpBottom => {
                if vim.is_visual() || ui_state.input.line_count() > 1 {
                    ui_state.input.move_to_buffer_end();
                } else {
                    ui_state.messages.scroll_to_bottom();
                }
            }
            VimAction::Command => {
                let cmds: Vec<String> = self
                    .commands
                    .list()
                    .iter()
                    .map(|c| format!("/{} - {}", c.name, c.description))
                    .collect();
                ui_state.overlays.push(Overlay::CommandPalette {
                    query: ":".into(),
                    commands: cmds,
                    selected: 0,
                });
            }
            VimAction::Search => {
                ui_state.active_view = ViewMode::Search;
            }
            VimAction::ToggleFold => {
                // Toggle fold on the last visible message (or focused if selector active)
                if let Some(msg) = ui_state.messages.messages.last_mut() {
                    msg.folded = !msg.folded;
                }
            }
            VimAction::ToggleSplit => {
                use codape_ui::state::LayoutMode;
                ui_state.layout_mode = match ui_state.layout_mode {
                    LayoutMode::SinglePane => LayoutMode::HorizontalSplit { left_percent: 50 },
                    LayoutMode::HorizontalSplit { .. } => LayoutMode::SinglePane,
                };
            }
            VimAction::SearchNext => {
                ui_state.search.next();
            }
            VimAction::SearchPrev => {
                ui_state.search.prev();
            }
            VimAction::Repeat | VimAction::Ignore => {}
            VimAction::Append => {
                if self.ui.vim_mode_enabled {
                    // `a` inserts after the character under
                    // the cursor — never onto the next line
                    // and never into the middle of a
                    // multi-byte character.
                    let (_, line_end) = ui_state.input.current_line();
                    let cursor = ui_state.input.cursor;
                    if cursor < line_end {
                        let advance = ui_state.input.text[cursor..]
                            .chars()
                            .next()
                            .map_or(1, char::len_utf8);
                        ui_state.input.cursor = cursor + advance;
                    }
                    vim.mode = VimMode::Insert;
                }
            }
            // `o`/`O` open a real line below/above the
            // current one and enter insert mode on it.
            VimAction::OpenLineBelow => {
                if self.ui.vim_mode_enabled {
                    ui_state.input.open_line_below();
                    vim.mode = VimMode::Insert;
                }
            }
            VimAction::OpenLineAbove => {
                if self.ui.vim_mode_enabled {
                    ui_state.input.open_line_above();
                    vim.mode = VimMode::Insert;
                }
            }
            VimAction::InsertAtEnd => {
                if self.ui.vim_mode_enabled {
                    // End of the cursor's line, not of the
                    // buffer.
                    ui_state.input.apply(&InputAction::MoveToEnd);
                    vim.mode = VimMode::Insert;
                }
            }
            VimAction::InsertAtStart => {
                if self.ui.vim_mode_enabled {
                    ui_state.input.apply(&InputAction::MoveToStart);
                    vim.mode = VimMode::Insert;
                }
            }
            VimAction::EnterVisual => {
                ui_state.input.start_visual(false);
            }
            VimAction::EnterVisualLine => {
                ui_state.input.start_visual(true);
            }
            VimAction::ExitVisual => {
                let linewise = ui_state.input.visual_linewise;
                let anchor = ui_state.input.visual_anchor;
                // Vim leaves the cursor at the low end of
                // the range when Visual mode ends: the
                // first line of a linewise selection, the
                // earlier end otherwise.
                let linewise_start = ui_state.input.selection_range().map(|(start, _)| start);
                ui_state.input.clear_visual_selection();
                if linewise {
                    ui_state.input.cursor = linewise_start.unwrap_or(ui_state.input.cursor);
                } else if let Some(anchor) = anchor {
                    ui_state.input.cursor = anchor.min(ui_state.input.cursor);
                }
            }
            VimAction::WordForward(count) => {
                for _ in 0..count {
                    ui_state.input.word_forward();
                }
            }
            VimAction::WordBackward(count) => {
                for _ in 0..count {
                    ui_state.input.word_backward();
                }
            }
            VimAction::WordEnd(count) => {
                for _ in 0..count {
                    ui_state.input.word_end();
                }
            }
            VimAction::YankSelection => {
                let linewise = ui_state.input.visual_linewise;
                if let Some(text) = ui_state.input.yank_selection() {
                    vim.yank(&text);
                    vim.yank_linewise = linewise;
                }
            }
            VimAction::DeleteSelection => {
                let linewise = ui_state.input.visual_linewise;
                if let Some(text) = ui_state.input.delete_selection() {
                    vim.yank(&text);
                    vim.yank_linewise = linewise;
                }
            }
            VimAction::PasteOverSelection => {
                let yanked: String = vim
                    .yanked()
                    .chars()
                    .filter(|c| !c.is_control() || *c == '\n')
                    .collect();
                if let Some(replaced) = ui_state.input.replace_selection(&yanked) {
                    vim.yank(&replaced);
                }
            }
            VimAction::ChangeSelection => {
                let linewise = ui_state.input.visual_linewise;
                if let Some(text) = ui_state.input.delete_selection() {
                    vim.yank(&text);
                    vim.yank_linewise = linewise;
                }
                if self.ui.vim_mode_enabled {
                    vim.mode = VimMode::Insert;
                }
            }
            VimAction::ChangeLine(count) => {
                ui_state.input.change_lines(count);
                if self.ui.vim_mode_enabled {
                    vim.mode = VimMode::Insert;
                }
            }
            VimAction::ChangeWord => {
                ui_state.input.delete_word_end();
                if self.ui.vim_mode_enabled {
                    vim.mode = VimMode::Insert;
                }
            }
            VimAction::ChangeToEnd => {
                ui_state.input.apply(&InputAction::KillToEnd);
                if self.ui.vim_mode_enabled {
                    vim.mode = VimMode::Insert;
                }
            }
            VimAction::Substitute(count) => {
                for _ in 0..count {
                    ui_state.input.apply(&InputAction::Delete);
                }
                if self.ui.vim_mode_enabled {
                    vim.mode = VimMode::Insert;
                }
            }
            VimAction::Indent(count) => {
                ui_state.input.indent(count);
                // `>` ends the Visual range, like every
                // other operator; the badge and highlight
                // must not outlive the mode.
                ui_state.input.clear_visual_selection();
            }
            VimAction::Outdent(count) => {
                ui_state.input.outdent(count);
                ui_state.input.clear_visual_selection();
            }
        }

        // Sync slash-command suggestion overlay when typing in insert mode.
        if vim.is_insert() {
            self.update_slash_suggestions(ui_state);
            self.update_mention_suggestions(ui_state, live);
        }
        TuiKeyFlow::Handled
    }

    /// Run the interactive REPL with full ratatui TUI.
    //
    // Still under 1,000 lines and over the 400-line limit: the engine and key
    // arms are out (see `apply_engine_event` and `handle_key_event`), the
    // draw path is not. Exempted so the rest of the workspace can be held to
    // the limit while this one is split, rather than keeping the lint off
    // everywhere.
    #[allow(clippy::too_many_lines)]
    pub async fn run_tui(&mut self) -> Result<()> {
        use codape_ui::message_list::{Message, MessageRole};
        use codape_ui::state::{TextSelection, UiState};
        use codape_ui::terminal::TerminalUi;
        use codape_ui::vim::VimState;
        use crossterm::event::{Event, MouseButton, MouseEventKind};
        use crossterm::terminal::{disable_raw_mode, enable_raw_mode};
        use std::fmt::Write as _;
        use std::time::Duration;

        // A configuration failure that happened during `apply_cli_config`
        // (`--betas` typo, `--from-pr` fetch, `--worktree`) must stop the
        // interactive path too, not only the headless one.
        if let Some(error) = self.setup_error.as_deref() {
            return Err(anyhow::anyhow!("{error}"));
        }

        // Register the signal streams before taking over the terminal, and
        // mark the TUI active so the process-wide SIGTERM handler steps aside
        // and lets this loop restore the terminal.
        #[cfg(unix)]
        let mut terminate =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
        #[cfg(unix)]
        let mut hangup = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup())?;
        let _tui_active = TuiActiveGuard::enter();

        // Static `watch` configuration is known before the first turn; add it
        // now so a FileChanged hook observes it from the start.
        #[cfg(feature = "hot-reload")]
        self.sync_hook_watch_paths();

        // Artifacts are published to a local origin, so the server has to be
        // up before the model can publish anything. It is started here rather
        // than where the registry is built because starting a server needs a
        // runtime; the tools are registered onto the live registry instead.
        self.start_artifact_serving().await;

        enable_raw_mode()?;
        let mut terminal_ui = TerminalUi::new()?;
        terminal_ui.enter()?;

        let mut ui_state = UiState::new();
        // Whether an attached picture can be drawn is a property of the
        // terminal, decided once here: a pipe, a file, or Terminal.app keeps
        // the `[image: …]` caption.
        ui_state.image_protocol = codape_ui::transcript_image::ImageProtocol::from_env();
        // Up/Down recall from the input buffer's own history; seed it with the
        // prompts this session already knows about (resume, queued prompts),
        // so recall works before the first new prompt is submitted.
        ui_state.input.history.clone_from(&self.history);
        self.apply_startup_theme(&mut ui_state);
        // Plugin monitors are persistent watch scripts: arm them with the
        // session and let the supervisor stop them when the loop ends.
        if let Some(monitors) = self.plugins.monitors.clone() {
            match crate::plugin_monitors::PluginMonitorSupervisor::start(
                &monitors,
                std::path::Path::new(&self.cwd),
            ) {
                Ok(supervisor) => {
                    tracing::info!(count = supervisor.running(), "plugin monitors armed");
                    self.plugins.supervisor = Some(supervisor);
                }
                Err(error) => tracing::warn!(%error, "plugin monitors were not started"),
            }
        }
        let mut confirmation_rx = if let Some(bus) = self.permissions.confirmation_bus.clone() {
            if let Some(engine) = self.session.engine.as_mut() {
                engine.set_confirmation_bus(bus.clone());
            }
            if let Some(manager) = self.agents.manager.as_ref() {
                manager.lock().await.set_confirmation_bus(bus.clone());
            }
            let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<ConfirmationRequest>();
            tokio::spawn(async move {
                while let Some(request) = bus.next_request().await {
                    if tx.send(request).is_err() {
                        break;
                    }
                }
            });
            Some(rx)
        } else {
            None
        };

        // A fresh session leaves the transcript empty; the TUI then paints its
        // welcome page (wordmark, title, provider, model, directory) instead
        // of a banner message that would scroll away with the first turn.
        if let Some(ref engine) = self.session.engine
            && !engine.session().messages.is_empty()
        {
            let snapshot =
                session_resume::load_snapshot(&self.cwd, &engine.session().session_id.to_string());
            Self::restore_session_into_ui(
                &mut ui_state,
                &engine.session().messages,
                snapshot.as_ref(),
            );
            if self.options.resume_session.is_some() {
                let mut note = format!(
                    "Resumed session: {}\nLoaded {} messages from transcript.",
                    engine.session().session_id,
                    engine.session().messages.len()
                );
                if let Some(summary) = snapshot.and_then(|state| state.unfinished_context()) {
                    note.push_str("\n\n");
                    note.push_str(&summary);
                }
                ui_state.messages.push(Message {
                    role: MessageRole::System,
                    content: note.into(),
                    tool_name: None,
                    streaming: false,
                    folded: false,
                    image: None,
                });
            }
        }

        // Adopt what the last session left behind.
        //
        // A background task runs in this process, so a record that still claims
        // to be running belongs to a process that is gone: this session cannot
        // re-attach to it and says so, in the conversation, rather than leaving
        // a task that looks live and never finishes. A cleanly-exited session
        // is not aged out, and a record written by another session is left
        // alone.
        self.adopt_background_jobs(&mut ui_state);

        // Crossterm event channel — read in a blocking thread
        //
        // The pause flag exists for the one feature that takes the terminal
        // away: while `$EDITOR` owns the tty, this thread would keep polling it
        // and swallow the editor's keystrokes into a queue nobody reads until
        // the editor exits — by which point they mean something else. Parked
        // for the handover, resumed after it.
        let editor_pause = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (ct_tx, mut ct_rx) = tokio::sync::mpsc::unbounded_channel::<crossterm::event::Event>();
        let pause_for_editor = Arc::clone(&editor_pause);
        std::thread::spawn(move || {
            loop {
                if pause_for_editor.load(std::sync::atomic::Ordering::Relaxed) {
                    std::thread::sleep(Duration::from_millis(50));
                    continue;
                }
                // A transient terminal error (a resize or a signal delivered
                // between `poll` and `read`) must not end keyboard input for
                // the rest of the session. Only a closed receiver ends the
                // thread; errors back off and retry.
                match crossterm::event::poll(Duration::from_millis(50)) {
                    Ok(true) => match crossterm::event::read() {
                        Ok(event) => {
                            if ct_tx.send(event).is_err() {
                                break;
                            }
                        }
                        Err(error) => {
                            tracing::debug!(
                                %error,
                                "could not read a terminal event; retrying"
                            );
                            std::thread::sleep(Duration::from_millis(50));
                        }
                    },
                    Ok(false) => {}
                    Err(error) => {
                        tracing::debug!(%error, "could not poll terminal events; retrying");
                        std::thread::sleep(Duration::from_millis(50));
                    }
                }
            }
        });

        let mut event_rx = self.session.event_rx.take();
        // Take the file-change receiver out of `self` before the loop: the
        // other `select!` branches borrow `self` mutably, so polling a
        // receiver through `self` for the whole loop would fight them. The
        // watcher itself stays in `self` so `notify` keeps running and its
        // path set can grow after `SessionStart`.
        #[cfg(feature = "hot-reload")]
        let mut config_changed_rx = self.config_changed_rx.take();
        // Without the feature there is no watcher; keep the `select!` branch
        // below compiled and permanently disabled rather than duplicating it.
        #[cfg(not(feature = "hot-reload"))]
        let mut config_changed_rx: Option<mpsc::UnboundedReceiver<FileChangeBatch>> = None;
        let mut vim = VimState::new_insert();
        let mut thinking = false;
        let mut query_done_rx: Option<
            tokio::sync::oneshot::Receiver<(QueryEngine, Result<TerminalReason, String>)>,
        > = None;
        let mut elicit_rx: Option<tokio::sync::mpsc::Receiver<codape_tools::ElicitRequest>> = None;
        let mut tui_elicit_rx: Option<tokio::sync::mpsc::Receiver<TuiElicitationRequest>> = None;
        // Questions from MCP servers are session-level: they arrive while a
        // tool is running but are not tied to the engine's per-turn channel.
        // The sender lives in the session handler the manager already has.
        let (mcp_elicit_tx, mut mcp_elicit_rx) =
            tokio::sync::mpsc::channel::<TuiElicitationRequest>(4);
        let mcp_elicitation_active = self.mcp.elicitation.is_some();
        if let Some(ref handler) = self.mcp.elicitation {
            handler.set_tui_sender(mcp_elicit_tx);
        }
        let mut queued_prompts = std::collections::VecDeque::<String>::new();
        // Mod submissions taken from the runtime queue but not yet submitted.
        // They live here across iterations so a queue accumulated during one
        // turn is drained one auto-turn at a time rather than all at once.
        let mut mod_pending = std::collections::VecDeque::<String>::new();
        // The loop's own mutable state, grouped so the per-event handlers can
        // take one borrow of it instead of six separate `&mut` arguments.
        let mut live = InteractiveLive::new();
        // `!` command output arrives here from the task that ran it. Taken out
        // of `self` for the loop: polling it through `self` would fight the
        // other `select!` branches for the borrow.
        let mut shell_results_rx = self.shell_results.rx.take();
        let mut voice_rx = self.voice_runs.rx.take();

        // A signalled TUI must not leave the terminal in the alternate screen
        // with raw mode on. Exit through the same cleanup path as Ctrl+D and
        // report the conventional 128+signal status. Windows has no SIGHUP,
        // and its Ctrl+C never reaches here as a signal.
        #[cfg(unix)]
        let signal_wait = async {
            tokio::select! {
                _ = terminate.recv() => 143_i32,
                _ = hangup.recv() => 129_i32,
            }
        };
        #[cfg(not(unix))]
        let signal_wait = std::future::pending::<i32>();
        tokio::pin!(signal_wait);
        let mut signal_exit: Option<i32> = None;

        // Terminal notifications are a property of the environment, computed
        // once. Unsupported terminals simply get no sequence.
        let notify = NotificationSupport {
            osc9: codape_ui::terminal_notification::env_supports_osc9_notification(),
            progress: codape_ui::terminal_notification::env_supports_terminal_progress(),
            inside_tmux: codape_ui::terminal_notification::env_is_inside_tmux(),
        };
        let mut progress_active = false;

        let result = loop {
            if !self.running {
                break Ok(());
            }

            // Report thinking as indeterminate progress and clear it when the
            // turn ends, on terminals where OSC 9;4 is safe.
            if thinking != progress_active {
                progress_active = thinking;
                if notify.progress {
                    let sequence = if thinking {
                        codape_ui::terminal_notification::progress_sequence(
                            None,
                            notify.inside_tmux,
                        )
                    } else {
                        codape_ui::terminal_notification::clear_progress_sequence(
                            notify.inside_tmux,
                        )
                    };
                    let _ = codape_ui::terminal_notification::write_sequences(&[sequence]);
                }
            }

            // The timeout circuit breaker is sticky. Tell the person once,
            // without printing on every loop iteration, when it has tripped.
            if !self.mods.disabled_reported {
                let reason = self
                    .mods
                    .ui_handle
                    .as_ref()
                    .and_then(codape_mods::ModUiHandle::disabled_reason);
                if let Some(reason) = reason {
                    self.mods.disabled_reported = true;
                    tracing::warn!("{reason}");
                    ui_state.messages.push(Message {
                        role: MessageRole::System,
                        content: reason.into(),
                        tool_name: None,
                        streaming: false,
                        folded: false,
                        image: None,
                    });
                    self.persist_interactive_snapshot(&ui_state);
                }
            }

            // ── The idle boundary ───────────────────────────────────────────
            // Nothing is running here: the turn's task has handed the engine
            // back, and no overlay or confirmation owns the input. This is the
            // only place mod submissions become turns. Scheduling them from
            // the hook itself would re-enter the engine mid-turn.
            //
            // A person's queued prompt wins over a mod's and resets the loop
            // guard. Otherwise the mod queue is drained under
            // `plan_mod_drain`: at most three consecutive auto-turns, eight
            // messages per person-initiated turn, and a system notice for
            // anything the guard drops.
            //
            // A prompt typed just before a failed turn was recorded is queued
            // before the completion handler opens its "Failure Details"
            // dialog. Informational overlays do not own the keyboard (the key
            // path dismisses them on the next key), so dismiss one here rather
            // than stranding the prompt behind it until another key arrives.
            if !queued_prompts.is_empty()
                && matches!(
                    ui_state.overlays.top(),
                    Some(
                        codape_ui::overlay::Overlay::Detail { .. }
                            | codape_ui::overlay::Overlay::Notification { .. }
                    )
                )
            {
                ui_state.overlays.clear();
            }
            if !thinking
                && query_done_rx.is_none()
                && live.pending_confirmation.is_none()
                && self.mcp.pending_elicitation.is_none()
                && self.session.engine.is_some()
                && !ui_state.overlays.is_active()
            {
                if let Some(person_prompt) = queued_prompts.pop_front() {
                    // The person's message was added when they typed it; do
                    // not add a second copy here. Their prompt resets the
                    // loop guard.
                    self.mods.auto_turns = 0;
                    self.mods.prompts_this_turn = 0;
                    self.start_tui_query(
                        person_prompt,
                        &mut ui_state,
                        &mut thinking,
                        &mut live.phase,
                        &mut query_done_rx,
                        &mut elicit_rx,
                        &mut tui_elicit_rx,
                    );
                    continue;
                }

                mod_pending.extend(self.mods.submit_queue.take());
                if !mod_pending.is_empty() {
                    let actions = plan_mod_drain(
                        &mut mod_pending,
                        self.mods.auto_turns,
                        self.mods.prompts_this_turn,
                    );
                    let mut submissions = Vec::new();
                    for action in actions {
                        match action {
                            ModDrainAction::Submit(text) => submissions.push(text),
                            ModDrainAction::Notice(text) => {
                                ui_state.messages.push(Message {
                                    role: MessageRole::System,
                                    content: text.into(),
                                    tool_name: None,
                                    streaming: false,
                                    folded: false,
                                    image: None,
                                });
                            }
                        }
                    }
                    // The plan may allow more than one turn; hold the extras
                    // until this one finishes so the transcript stays ordered.
                    if !submissions.is_empty() {
                        let next = submissions.remove(0);
                        for extra in submissions.into_iter().rev() {
                            mod_pending.push_front(extra);
                        }
                        self.mods.auto_turns += 1;
                        self.mods.prompts_this_turn += 1;
                        ui_state.messages.push(Message {
                            role: MessageRole::System,
                            content: format!(
                                "[mod] Auto-submitted turn {}/{} from a queued message",
                                self.mods.auto_turns, MAX_AUTO_MOD_TURNS
                            )
                            .into(),
                            tool_name: None,
                            streaming: false,
                            folded: false,
                            image: None,
                        });
                        // Mark the message itself too: on resume the prefix is
                        // the only thing distinguishing it from typed input.
                        ui_state.messages.push(Message {
                            role: MessageRole::User,
                            content: format!("[mod] {next}").into(),
                            tool_name: None,
                            streaming: false,
                            folded: false,
                            image: None,
                        });
                        self.start_tui_query(
                            next,
                            &mut ui_state,
                            &mut thinking,
                            &mut live.phase,
                            &mut query_done_rx,
                            &mut elicit_rx,
                            &mut tui_elicit_rx,
                        );
                        continue;
                    }
                }
            }

            // Sync statusline from REPL state
            self.sync_statusline(&mut ui_state.statusline);
            ui_state.statusline.thinking = thinking;
            // The footer's label is the phase, set below. The plan panel's own
            // `Step 2/5: ...` used to be copied in too; it was overwritten in
            // every frame where it was set, so it is gone from `Statusline`.
            if thinking {
                ui_state.statusline.spinner_frame =
                    ui_state.statusline.spinner_frame.wrapping_add(1);
                ui_state.statusline.thinking_label = live
                    .phase
                    .status_label()
                    .or_else(|| Some("Thinking...".into()));
                if ui_state.statusline.thinking_started.is_none() {
                    ui_state.statusline.thinking_started = Some(std::time::Instant::now());
                }
            } else {
                ui_state.statusline.thinking_label = None;
                ui_state.statusline.spinner_frame = 0;
                if ui_state.statusline.thinking_started.is_some() {
                    if let Some(start) = self.ui.query_start_time {
                        ui_state.statusline.last_duration = Some(start.elapsed());
                    }
                    ui_state.statusline.thinking_started = None;
                }
            }
            // Sync permission bar
            self.sync_permission_bar(&mut ui_state.permission_bar);

            // Poll for completed background tasks and route by kind
            for result in self.poll_background_results() {
                // The id is what ties a result to the task whose progress was
                // shown, and it is the only handle on a task that has already
                // been cleaned up by the time its result arrives.
                tracing::debug!(
                    task_id = %result.id,
                    kind = ?result.kind,
                    success = result.success,
                    "background task finished"
                );
                match result.kind {
                    BackgroundFeatureKind::PromptSuggestion => {
                        if result.success {
                            ui_state.input.suggestion = Some(result.content.trim().to_string());
                        }
                    }
                    BackgroundFeatureKind::SessionMemoryUpdate => {
                        Self::handle_memory_update_result(&result);
                        ui_state.messages.push(codape_ui::message_list::Message {
                            role: codape_ui::message_list::MessageRole::System,
                            content: if result.success {
                                "Session memory updated.".into()
                            } else {
                                format!("Session memory update failed: {}", result.content).into()
                            },
                            tool_name: None,
                            streaming: false,
                            folded: false,
                            image: None,
                        });
                    }
                    BackgroundFeatureKind::MemoryExtraction => {
                        Self::handle_memory_extraction_result(&result);
                        ui_state.messages.push(codape_ui::message_list::Message {
                            role: codape_ui::message_list::MessageRole::System,
                            content: if result.success {
                                "Long-term memories extracted.".into()
                            } else {
                                format!("Memory extraction failed: {}", result.content).into()
                            },
                            tool_name: None,
                            streaming: false,
                            folded: false,
                            image: None,
                        });
                    }
                    _ => {
                        let label = format!(
                            "[Background {:?}] {}",
                            result.kind,
                            if result.success { "Done" } else { "Failed" }
                        );
                        ui_state.messages.push(codape_ui::message_list::Message {
                            role: codape_ui::message_list::MessageRole::System,
                            content: format!("{label}\n{}", result.content).into(),
                            tool_name: None,
                            streaming: false,
                            folded: false,
                            image: None,
                        });
                    }
                }
            }

            // Draw frame. The block spec lets the transcript render the live
            // mod UI tree at the pane's width and record where each button
            // landed, so the mouse handler can hit-test the frame the user saw.
            let mod_ui_block = live.mod_ui_focus.spec();
            if let Err(e) = terminal_ui.draw_with_mod_ui(&mut ui_state, mod_ui_block.as_slice()) {
                tracing::warn!("TUI draw error: {e}");
            }

            // `biased` and the engine-event branch first. `select!` otherwise
            // polls its branches in random order, and `query_done` decides
            // "did the provider say anything?" from the transcript. A text
            // delta that lost that coin toss was still in the channel when the
            // answer was judged empty: the turn reported "provider returned no
            // visible response" and the text arrived immediately afterwards,
            // under the notice. Draining the channel before the verdict is the
            // point of the order, not a scheduling preference.
            tokio::select! {
                biased;
                code = &mut signal_wait => {
                    signal_exit = Some(code);
                    break Ok(());
                }
                Some(engine_event) = async {
                    event_rx.as_mut().unwrap().recv().await
                }, if event_rx.is_some() => {
                    self.apply_engine_event(engine_event, &mut live, &mut ui_state, notify);
                }
                Some(event) = ct_rx.recv() => {
                    match event {
                        Event::Key(key) => {
                            // Windows always reports key releases, and the disambiguated
                            // protocol can too; acting on them types every character twice.
                            let Some(key) = codape_ui::input::key_press(key) else {
                                continue;
                            };
                            let flow = self
                                .handle_key_event(
                                    key,
                                    &mut ui_state,
                                    &mut live,
                                    &mut vim,
                                    &mut thinking,
                                    &mut query_done_rx,
                                    &mut elicit_rx,
                                    &mut tui_elicit_rx,
                                    &mut queued_prompts,
                                )
                                .await;
                            if flow == TuiKeyFlow::Quit {
                                break Ok(());
                            }
                            if flow == TuiKeyFlow::ExternalEditor {
                                self.run_external_editor(
                                    &mut terminal_ui,
                                    &mut ui_state,
                                    &editor_pause,
                                );
                            }
                            if flow == TuiKeyFlow::CopyTranscript {
                                copy_transcript_to_clipboard(&terminal_ui, &mut ui_state);
                            }
                        }
                        Event::Mouse(mouse) => {
                            // Wheel scrolling keeps working everywhere. A left
                            // click reaches the transcript only while no modal
                            // or confirmation owns the screen.
                            match mouse.kind {
                                MouseEventKind::ScrollUp => ui_state.messages.scroll_up(3),
                                MouseEventKind::ScrollDown => {
                                    ui_state.messages.scroll_down_by(3);
                                }
                                MouseEventKind::Down(MouseButton::Left)
                                    if !ui_state.overlays.is_active()
                                        && live.pending_confirmation.is_none()
                                        && self.mcp.pending_form.is_none() =>
                                {
                                    let target = terminal_ui
                                        .mod_ui_hit_regions()
                                        .iter()
                                        .rev()
                                        .find_map(|region| {
                                            codape_ui::mod_elements::button_at(
                                                region.rect,
                                                region.scroll_offset,
                                                mouse.column,
                                                mouse.row,
                                                &region.hits,
                                            )
                                            .map(str::to_string)
                                        });
                                    if let Some(id) = target {
                                        self.activate_mod_ui_button(
                                            &mut ui_state,
                                            &mut live.mod_ui_focus,
                                            id,
                                        )
                                        .await;
                                    } else {
                                        // Pressing anywhere else starts a text
                                        // selection. Releasing copies it.
                                        ui_state.selection = Some(TextSelection::new(
                                            mouse.column,
                                            mouse.row,
                                        ));
                                    }
                                }
                                MouseEventKind::Drag(MouseButton::Left) => {
                                    if let Some(selection) = ui_state.selection.as_mut() {
                                        selection.drag_to(mouse.column, mouse.row);
                                    }
                                }
                                MouseEventKind::Up(MouseButton::Left) => {
                                    if let Some(selection) = ui_state.selection.take()
                                        && !selection.is_empty() {
                                            let text = terminal_ui
                                                .selected_text(&selection, ui_state.messages.area);
                                            if !text.is_empty() {
                                                match codape_ui::export::copy_to_clipboard(&text)
                                                {
                                                    Ok(()) => {
                                                        ui_state.notifications.success(format!(
                                                            "Copied {} characters",
                                                            text.chars().count()
                                                        ));
                                                    }
                                                    Err(error) => ui_state
                                                        .notifications
                                                        .err(format!("Copy failed: {error}")),
                                                }
                                            }
                                        }
                                }
                                _ => {}
                            }
                        }
                        _ => {}
                    }
                }

                () = tokio::time::sleep(Duration::from_millis(100)), if thinking => {
                    self.drain_agent_observable_events();
                }

                // A chord's first half with no second half arriving. The
                // prefix is dropped and the key replays as what it means
                // alone, so `ctrl+x` still opens the editor when
                // `ctrl+x ctrl+e` was also bound and nobody typed the rest.
                //
                // The deadline is `None` whenever no chord is held, and the
                // branch is disabled then, which is the ordinary case: this
                // arm costs nothing unless a prefix is waiting.
                () = async {
                    let deadline = live.chord_deadline.unwrap_or_else(std::time::Instant::now);
                    tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)).await;
                }, if live.chord_deadline.is_some() => {
                    if let Some(expired) = live.chord.expire() {
                        let flow = self
                            .handle_key_event(
                                expired,
                                &mut ui_state,
                                &mut live,
                                &mut vim,
                                &mut thinking,
                                &mut query_done_rx,
                                &mut elicit_rx,
                                &mut tui_elicit_rx,
                                &mut queued_prompts,
                            )
                            .await;
                        if flow == TuiKeyFlow::Quit {
                            break Ok(());
                        }
                        if flow == TuiKeyFlow::ExternalEditor {
                            self.run_external_editor(
                                &mut terminal_ui,
                                &mut ui_state,
                                &editor_pause,
                            );
                        }
                        if flow == TuiKeyFlow::CopyTranscript {
                            copy_transcript_to_clipboard(&terminal_ui, &mut ui_state);
                        }
                    }
                }

                Some(shell_result) = async {
                    shell_results_rx.as_mut().unwrap().recv().await
                }, if shell_results_rx.is_some() => {
                    self.apply_shell_result(shell_result, &mut ui_state);
                }

                Some(voice_result) = async {
                    voice_rx.as_mut().unwrap().recv().await
                }, if voice_rx.is_some() => {
                    Self::apply_voice_result(voice_result, &mut ui_state);
                }


                Some(request) = async {
                    confirmation_rx.as_mut().unwrap().recv().await
                }, if confirmation_rx.is_some() => {
                    let args = permission_request_args(&request.arguments);
                    let label =
                        permission_activity_label(&ToolCall::summarize_activity(&request.tool_name, &args));
                    live.phase.note_permission_request(&request.tool_name, &args);
                    set_plan_step(&mut ui_state, &label);
                    push_activity_row(&mut ui_state, &label);
                    ui_state.permission_bar.set_pending(label.clone());
                    sync_permission_overlay(
                        &mut ui_state,
                        &request.tool_name,
                        &request.arguments,
                        &request.reason,
                        request.allow_session,
                    );
                    ui_state.notifications.warn(&label);
                    live.pending_confirmation = Some(request);
                    self.persist_interactive_snapshot(&ui_state);
                }

                Some((engine, result)) = async {
                    query_done_rx.as_mut().unwrap().await.ok()
                }, if query_done_rx.is_some()
                    // Drain the turn's events before deciding its answer was
                    // empty: a tool-only turn has no assistant text, and its
                    // ToolCall rows may still be queued. Choosing this branch
                    // first reported a healthy tool turn as "no visible
                    // response".
                    && event_rx.as_ref().is_none_or(tokio::sync::mpsc::UnboundedReceiver::is_empty) => {
                    self.session.engine = Some(engine);
                    // The turn may have run `SessionStart` for the first time;
                    // its `watchPaths` are known now, so add them to the live
                    // watcher.
                    #[cfg(feature = "hot-reload")]
                    self.sync_hook_watch_paths();
                    self.running_query = None;
                    query_done_rx = None;
                    elicit_rx = None;
                    tui_elicit_rx = None;
                    self.mcp.pending_elicitation = None;
                    self.record_turn_telemetry(&result);
                    self.mcp.pending_form = None;
                    live.pending_confirmation = None;
                    thinking = false;
                    live.phase.reset();
                    complete_plan(&mut ui_state);
                    clear_permission_overlay(&mut ui_state);

                    finish_streamed_rows(&mut ui_state);

                    match result {
                        Ok(TerminalReason::ApiUnavailable { message }) => {
                            ui_state.messages.push(Message {
                                role: MessageRole::System,
                                content: format!(
                                    "The AI service is temporarily unavailable. Your conversation context is preserved. Please try again later.\n({message})"
                                ).into(),
                                tool_name: None,
                                streaming: false,
                                folded: false,
                                image: None,
                            });
                        }
                        // The answer is on screen but the stream died
                        // before the provider said it was finished. Say so
                        // next to it: the text above is what arrived, and
                        // silently treating it as the whole answer is the
                        // failure this arm exists to prevent.
                        Ok(TerminalReason::IncompleteAnswer { message }) => {
                            let notice = format!(
                                "The response ended early — the AI service's connection dropped before the answer finished, so the text above may be incomplete.\n({message})"
                            );
                            ui_state.notifications.warn("Response may be incomplete");
                            ui_state.messages.push(Message {
                                role: MessageRole::System,
                                content: notice.clone().into(),
                                tool_name: None,
                                streaming: false,
                                folded: false,
            image: None,
                            });
                            codape_ui::terminal_notification::emit(
                                "Codape",
                                "Response may be incomplete",
                                notify.osc9,
                                notify.inside_tmux,
                            );
                        }
                        Ok(_) => {
                            let turn_start = ui_state
                                .messages
                                .messages
                                .iter()
                                .rposition(|msg| msg.role == MessageRole::User)
                                .unwrap_or(0);
                            let turn_slice = &ui_state.messages.messages[turn_start..];
                            let assistant_empty = turn_slice
                                .iter()
                                .rev()
                                .find(|msg| msg.role == MessageRole::Assistant)
                                .is_some_and(|msg| msg.content.trim().is_empty());
                            let had_tool_activity = turn_slice.iter().any(|msg| {
                                matches!(
                                    msg.role,
                                    MessageRole::ToolCall | MessageRole::ToolResult
                                )
                            });
                            if assistant_empty && !had_tool_activity {
                                let message =
                                    "Query failed: provider returned no visible response.".to_string();
                                ui_state.notifications.err(&message);
                                ui_state.messages.push(Message {
                                    role: MessageRole::System,
                                    content: message.into(),
                                    tool_name: None,
                                    streaming: false,
                                    folded: false,
            image: None,
                                });
                            }
                            ui_state.notifications.success("Turn completed");
                            codape_ui::terminal_notification::emit(
                                "Codape",
                                "Turn completed",
                                notify.osc9,
                                notify.inside_tmux,
                            );
                            // Trigger background features after successful turn
                            let prompt_text = self.history.last().cloned().unwrap_or_default();
                            self.trigger_background_features(&prompt_text);
                        }
                        Err(e) => {
                            ui_state.notifications.err("Turn failed");
                            codape_ui::terminal_notification::emit(
                                "Codape",
                                &format!("Turn failed: {e}"),
                                notify.osc9,
                                notify.inside_tmux,
                            );
                            ui_state.messages.push(Message {
                                role: MessageRole::System,
                                content: format!("Query failed: {e}").into(),
                                tool_name: None,
                                streaming: false,
                            folded: false,
            image: None,
                            });
                            show_detail_overlay(
                                &mut ui_state,
                                "Failure Details",
                                format!("Query failed: {e}"),
                            );
                        }
                    }

                    self.persist_interactive_snapshot(&ui_state);
                    // The top of the loop picks up a person's queued prompt or
                    // a mod submission now that this turn is idle.
                }

                Some((job_id, prompt)) = async {
                    self.cron_rx.as_mut().unwrap().recv().await
                }, if self.cron_rx.is_some() => {
                    ui_state.messages.push(Message {
                        role: MessageRole::System,
                        content: format!("[Cron {job_id}] {prompt}").into(),
                        tool_name: None,
                        streaming: false,
                        folded: false,
            image: None,
                    });
                    if let Some(scheduler) =
                        self.agents.dispatcher.as_ref().and_then(|d| d.cron_scheduler())
                    {
                        scheduler.mark_fired(&job_id);
                    }
                }

                Some(request) = async {
                    elicit_rx.as_mut().unwrap().recv().await
                }, if elicit_rx.is_some() => {
                    for (i, q) in request.questions.iter().enumerate() {
                        let text = q.get("question").and_then(|v| v.as_str()).unwrap_or("?");
                        ui_state.messages.push(Message {
                            role: MessageRole::System,
                            content: format!("[Question {}] {}", i + 1, text).into(),
                            tool_name: None,
                            streaming: false,
                            folded: false,
            image: None,
                        });
                        if let Some(options) = q.get("options").and_then(|v| v.as_array()) {
                            for opt in options {
                                if let (Some(label), Some(desc)) = (
                                    opt.get("label").and_then(|v| v.as_str()),
                                    opt.get("description").and_then(|v| v.as_str()),
                                ) {
                                    ui_state.messages.push(Message {
                                        role: MessageRole::System,
                                        content: format!("  {label} — {desc}").into(),
                                        tool_name: None,
                                        streaming: false,
                                        folded: false,
            image: None,
                                    });
                                }
                            }
                        }
                    }
                    ui_state.messages.push(Message {
                        role: MessageRole::System,
                        content: "Type your answer and press Enter.".into(),
                        tool_name: None,
                        streaming: false,
                        folded: false,
            image: None,
                    });
                    self.mcp.pending_elicitation = Some(request.response_tx);
                }

                Some(request) = async {
                    tui_elicit_rx.as_mut().unwrap().recv().await
                }, if tui_elicit_rx.is_some() => {
                    thinking = false;
                    live.phase.reset();
                    finish_streamed_rows(&mut ui_state);
                    ui_state.notifications.info(&request.prompt);
                    self.mcp.pending_elicitation = Some(request.response_tx);
                }

                // A server is blocked inside its tool call until this is
                // answered, so the turn stays running; only the prompt and
                // the answer path change.
                Some(request) = mcp_elicit_rx.recv(), if mcp_elicitation_active => {
                    ui_state.messages.push(Message {
                        role: MessageRole::System,
                        content: format!("[MCP question] {}", request.prompt).into(),
                        tool_name: None,
                        streaming: false,
                        folded: false,
            image: None,
                    });

                    if let Some(form) = request.form {
                        // Show the whole form up front: every field, with
                        // required markers and defaults, so the person can see
                        // what the server is asking for before typing.
                        for field in &form.fields {
                            let marker = if field.required { "*" } else { " " };
                            let mut line = format!(
                                "  {marker} {} ({})",
                                field.label(),
                                field_type_label(field)
                            );
                            if let Some(default) = &field.default {
                                let _ = write!(line, " [default: {default}]");
                            }
                            if let Some(description) = &field.description {
                                let _ = write!(line, " — {description}");
                            }
                            ui_state.messages.push(Message {
                                role: MessageRole::System,
                                content: line.into(),
                                tool_name: None,
                                streaming: false,
                                folded: false,
            image: None,
                            });
                        }
                        ui_state.messages.push(Message {
                            role: MessageRole::System,
                            content:
                                "Up/Down or Tab moves between fields; Enter submits; Esc cancels."
                                    .into(),
                            tool_name: None,
                            streaming: false,
                            folded: false,
            image: None,
                        });
                        let state = crate::mcp_elicitation::McpFormState::new(form);
                        ui_state.notifications.info(state.focus_hint());
                        self.mcp.pending_form = Some(state);
                    } else {
                        self.mcp.pending_form = None;
                        ui_state
                            .notifications
                            .info("An MCP server is waiting for an answer");
                    }
                    self.mcp.pending_elicitation = Some(request.response_tx);
                }

                // A watched file changed. This main loop drains the shared
                // watcher; a headless run uses its own task for the duration
                // of the turn. Each event names the path and the kind.
                changed = async {
                    match config_changed_rx.as_mut() {
                        Some(rx) => rx.recv().await,
                        None => std::future::pending().await,
                    }
                }, if config_changed_rx.is_some() => {
                    match changed {
                        Some(batch) => self.fire_file_changed_hook(&batch).await,
                        // The watcher (and its sender) is gone. Drop the
                        // closed receiver so the branch stops polling; a
                        // ready `None` would otherwise spin the loop.
                        None => config_changed_rx = None,
                    }
                }

                else => break Ok(()),
            }
        };

        // Cleanup
        if let Some(ref handler) = self.mcp.elicitation {
            // The event loop is going away; later server questions must not
            // wait on a channel nobody is reading.
            handler.clear_tui_sender();
        }
        let _ = terminal_ui.exit();
        let _ = disable_raw_mode();

        // The session is over. A hook that records it runs here, after the
        // terminal is restored — and the engine latches, so a headless run's
        // own completion and an interrupt cannot make it run twice. A
        // terminating signal counts as an interruption: the person did not
        // close the session, something did.
        let end_reason = match (&result, signal_exit) {
            (Err(_), _) => "error",
            (_, Some(_)) => "interrupted",
            _ => "completed",
        };
        if let Some(engine) = self.session.engine.as_ref() {
            engine.fire_session_end_hook(end_reason).await;
        }
        self.session.event_rx = event_rx;
        self.stop_artifact_serving().await;

        if let Some(code) = signal_exit {
            std::process::exit(code);
        }
        result
    }

    /// Run a single query in non-interactive (headless) mode.
    ///
    /// A headless session can publish artifacts just like an interactive one,
    /// so the local origin is started before the turn and shut down after it.
    /// A failure to serve is logged by [`Self::start_artifact_serving`] and
    /// does not stop the turn.
    pub async fn run_headless(&mut self, prompt: &str) -> Result<String> {
        if let Some(error) = self.setup_error.as_deref() {
            return Err(anyhow::anyhow!("{error}"));
        }

        self.start_artifact_serving().await;
        // Headless starts used to leave a previous session's stale "running"
        // records alone. Settle them and report on stderr: stdout carries the
        // answer (or the protocol stream) and must not gain a banner.
        for notification in self.background_job_notifications() {
            tracing::info!("{notification}");
            eprintln!("{notification}");
        }
        if let Some(monitors) = self.plugins.monitors.clone() {
            match crate::plugin_monitors::PluginMonitorSupervisor::start(
                &monitors,
                std::path::Path::new(&self.cwd),
            ) {
                Ok(supervisor) => self.plugins.supervisor = Some(supervisor),
                Err(error) => tracing::warn!(%error, "plugin monitors were not started"),
            }
        }
        let mut result = self.run_headless_turn(prompt).await;
        result = self.continue_until_artifacts(result, prompt).await;

        // Mod submissions become ordinary turns after the person's turn. The
        // same loop guard as the interactive path applies: submit what was
        // queued, up to three consecutive auto-turns and eight messages, then
        // stop. `plan_mod_drain` also reports a drop instead of draining a
        // backlog forever.
        if let Ok(first) = &result {
            let mut output = first.clone();
            let mut failure = None;
            let mut pending: std::collections::VecDeque<String> =
                self.mods.submit_queue.take().into();
            let mut auto_turns = 0usize;
            let mut submitted = 0usize;
            loop {
                pending.extend(self.mods.submit_queue.take());
                let mut submissions = Vec::new();
                for action in plan_mod_drain(&mut pending, auto_turns, submitted) {
                    match action {
                        ModDrainAction::Submit(text) => submissions.push(text),
                        ModDrainAction::Notice(text) => {
                            tracing::warn!("{text}");
                            eprintln!("{text}");
                        }
                    }
                }
                let Some(next) = submissions.first().cloned() else {
                    break;
                };
                for extra in submissions.into_iter().skip(1).rev() {
                    pending.push_front(extra);
                }
                auto_turns += 1;
                submitted += 1;
                let marker = format!(
                    "[mod] Auto-submitted turn {auto_turns}/{MAX_AUTO_MOD_TURNS} \
                     from a queued message"
                );
                tracing::info!("{marker}");
                eprintln!("{marker}");
                match self.run_headless_turn(&next).await {
                    Ok(more) => {
                        if !more.is_empty() {
                            if !output.is_empty() && !output.ends_with('\n') {
                                output.push('\n');
                            }
                            output.push_str(&more);
                        }
                    }
                    Err(error) => {
                        failure = Some(error);
                        break;
                    }
                }
            }
            result = failure.map_or(Ok(output), Err);
        }

        // `--verify-on-finish`: after the task's own turn, read the working
        // tree back against the task and repair once if the review finds a
        // problem. A run that already failed stays failed: there is nothing
        // to review, and its error is the result.
        if self.options.verify_on_finish && result.is_ok() {
            let answer = result.unwrap_or_default();
            match self.run_verification_pass(prompt).await {
                Ok(report) => result = Ok(join_verification_report(&answer, &report)),
                // The review is advisory. Losing the delivered answer because
                // the review turn hit an API error would be worse than
                // reporting the answer without a review.
                Err(error) => {
                    tracing::warn!(%error, "verification pass did not finish");
                    eprintln!("verification pass did not finish: {error}");
                    result = Ok(answer);
                }
            }
        }

        // The session is over: this is the only hook that runs after the last
        // turn, so a session record is written here rather than from the
        // command that happened to end it. The engine latches, so the
        // interactive exit path and an interrupt cannot fire it a second time.
        if let Some(engine) = self.session.engine.as_ref() {
            let reason = if result.is_ok() { "completed" } else { "error" };
            engine.fire_session_end_hook(reason).await;
        }

        // Headless runs used to leave no transcript behind, so `--print`
        // sessions could not be resumed or found by `/resume`. Persist what
        // the turn produced; slash-command-only runs are covered too.
        self.persist_headless_session();
        if let Some(mut supervisor) = self.plugins.supervisor.take() {
            supervisor.stop().await;
        }
        self.stop_artifact_serving().await;
        result
    }

    /// Run the `--verify-on-finish` review, repairing once if it fails.
    ///
    /// The review is an ordinary turn in the same session, so it has the
    /// conversation and the tools: it can run the covering test instead of
    /// reasoning about it. It asks the questions a run that changed a public
    /// call convention and then rewrote the failing specs never asked: which
    /// test covers the behavior, is it green, did the call convention change,
    /// and were tests edited to agree with the code.
    async fn run_verification_pass(&mut self, task: &str) -> Result<String> {
        use std::fmt::Write as _;

        const REPAIR_REPORT_LIMIT: usize = 8 * 1024;

        let diff = self.working_tree_diff();
        let prompt = verification_prompt(task, &diff);
        let report = self.run_headless_turn(&prompt).await?;
        if !verification_failed(&report, &diff) {
            return Ok(report);
        }
        // One repair turn, then a second review. A run that needed the repair
        // should not report the verdict it just fixed, and a run that ignored
        // the report keeps the second verdict in its text.
        let repair = format!(
            "The verification pass found a problem with the working tree:\n\n{}\n\n\
             Fix the cause in the code, not in the test: restore any test the diff changed \
             to fit the code, keep the existing call convention unless every caller agrees \
             on the new one, and restore any observable property the diff dropped unless the \
             task explicitly asks for it to change. Run the covering test again. If the review \
             reported `COVERAGE: NONE`, add the smallest test that pins the behavior the task \
             asks for: derive its expected values from the task and from what the code did \
             before the change, run it, and fix the code if it fails. State what you changed.",
            truncate_on_char_boundary(report.trim(), REPAIR_REPORT_LIMIT),
        );
        let mut text = report;
        match self.run_headless_turn(&repair).await {
            Ok(note) => {
                text.push_str("\n\nRepair turn:\n");
                text.push_str(note.trim());
            }
            Err(error) => {
                let _ = write!(text, "\n\n(repair turn did not finish: {error})");
                return Ok(text);
            }
        }
        let prompt = verification_prompt(task, &self.working_tree_diff());
        match self.run_headless_turn(&prompt).await {
            Ok(second) => {
                text.push_str("\n\nSecond review:\n");
                text.push_str(second.trim());
            }
            Err(error) => {
                let _ = write!(text, "\n\n(second review did not finish: {error})");
            }
        }
        Ok(text)
    }

    /// A bounded view of the working tree for the review.
    ///
    /// Untracked paths are listed rather than diffed, because `git diff` does
    /// not show them and a new file is exactly the change a review must see.
    fn working_tree_diff(&self) -> String {
        const LIMIT: usize = 48 * 1024;
        // The hardened command: the review runs `git` on a checkout the
        // session may not have created, and the hardening table is what
        // keeps a repo-set `core.fsmonitor` or `diff.external` from running
        // a program of the checkout's choosing with the user's authority.
        // `--no-ext-diff --no-textconv` stops the `.gitattributes` route
        // (`diff.<driver>.textconv` can point anywhere); `-c
        // safe.directory=<cwd>` keeps the container-checkout read working
        // without the wildcard's blanket waiver.
        let safe = format!("safe.directory={}", self.cwd);
        let runs: [(&str, Vec<&str>); 3] = [
            (
                "git status --porcelain",
                vec!["-c", &safe, "--no-optional-locks", "status", "--porcelain"],
            ),
            (
                "git diff --stat",
                vec![
                    "-c",
                    &safe,
                    "diff",
                    "--no-ext-diff",
                    "--no-textconv",
                    "--stat",
                ],
            ),
            (
                "git diff",
                vec!["-c", &safe, "diff", "--no-ext-diff", "--no-textconv"],
            ),
        ];
        let mut out = String::new();
        for (label, args) in runs {
            let output = match codape_core::git_hardening::git_command()
                .args(&args)
                .current_dir(&self.cwd)
                .output()
            {
                Ok(output) => output,
                Err(error) => return format!("(git could not be run: {error})"),
            };
            if !output.status.success() {
                continue;
            }
            let text = String::from_utf8_lossy(&output.stdout);
            let text = text.trim_end();
            if text.is_empty() {
                continue;
            }
            out.push_str("### ");
            out.push_str(label);
            out.push('\n');
            out.push_str(text);
            out.push_str("\n\n");
        }
        if out.is_empty() {
            return "(no diff was available: the working tree has no changes, or this is \
                    not a git repository)"
                .to_string();
        }
        if out.len() > LIMIT {
            let end = truncate_on_char_boundary(&out, LIMIT).len();
            out.truncate(end);
            out.push_str("\n(diff truncated)\n");
        }
        out
    }

    /// Write the transcript and index entry for a headless session.
    fn persist_headless_session(&self) {
        if self.options.no_persistence {
            return;
        }
        let Some(engine) = self.session.engine.as_ref() else {
            return;
        };
        let session = engine.session();
        if session.messages.is_empty() {
            return;
        }
        let session_id = session.session_id.to_string();
        let store = codape_memory::transcript::TranscriptStore::new(
            session_resume::transcript_dir(&self.cwd),
        );
        if let Err(error) = store.rewrite(&session_id, &session.messages) {
            tracing::warn!(%error, "headless transcript was not written");
            return;
        }
        session_resume::index_saved_session(
            &self.cwd,
            &session_id,
            session.title.as_deref(),
            &session.messages,
        );
        session_resume::index_session_usage(
            &self.cwd,
            &session_id,
            session.cost_usd,
            i64::try_from(
                session.usage.input_tokens
                    + session.usage.output_tokens
                    + session.usage.cache_read_tokens
                    + session.usage.cache_creation_tokens,
            )
            .unwrap_or(i64::MAX),
        );
    }

    /// Send a finished headless run back to work when its deliverable is
    /// missing.
    ///
    /// A headless run has nobody to look at the result. The model can spend
    /// the whole budget building the right pipeline and stop one step short of
    /// writing the file — a search that leaves only scratch files scores the
    /// same as no work at all. The check is only as good as the paths it was
    /// given (`--require-artifact`, or the paths the request names), and the
    /// continuation is capped: a model that will not produce the artifact in
    /// three tries will not produce it in ten.
    async fn continue_until_artifacts(
        &mut self,
        mut result: Result<String>,
        prompt: &str,
    ) -> Result<String> {
        /// How many times a finished run is sent back for a missing artifact.
        const MAX_ARTIFACT_CONTINUATIONS: usize = 3;

        if prompt.starts_with('/') {
            return result;
        }
        let mut continuations = 0;
        loop {
            let Ok(_) = &result else {
                return result;
            };
            let missing = self.missing_required_artifacts();
            if missing.is_empty() || continuations >= MAX_ARTIFACT_CONTINUATIONS {
                return result;
            }
            continuations += 1;
            let reminder = format!(
                "The turn ended, but the request's deliverable is still missing: {}. Produce it \
                 now from what you already have: write the best version that meets the stated \
                 format to that path, then confirm it exists and is not empty. Do not start a new \
                 search or change approach.",
                missing.join("; ")
            );
            tracing::info!(
                missing = ?missing,
                attempt = continuations,
                "headless turn ended without the required artifact"
            );
            eprintln!("{reminder}");
            result = self.run_headless_turn(&reminder).await;
        }
    }

    async fn run_headless_turn(&mut self, prompt: &str) -> Result<String> {
        if prompt.starts_with('/') {
            // Slash commands go through the same dispatch the interactive
            // non-TUI path uses. That dispatch owns the built-ins which change
            // the session — `/clear` clears, `/compact` compacts, `/model`
            // switches — and keeping a second, shorter copy of that list here
            // is how headless came to report commands it never actually ran.
            let mut buffer: Vec<u8> = Vec::new();
            self.execute_command(prompt, &mut buffer).await?;
            // A prompt command (a Markdown file in `.codape/commands/`) is a
            // template for a turn. Running it and stopping would print the
            // expansion and never ask the model, which is the one thing the
            // file exists to do.
            if let Some(expanded) = self.session.effects.pending_submit_prompt.take() {
                if self.session.engine.is_none() {
                    return Err(anyhow::anyhow!(
                        "No QueryEngine configured. Set ANTHROPIC_API_KEY or run `codape --api-key <key>`"
                    ));
                }
                let answer = self.submit_prompt(&expanded, true).await;
                let head = String::from_utf8_lossy(&buffer);
                return Ok(if head.trim().is_empty() {
                    answer
                } else {
                    format!("{head}{answer}")
                });
            }
            return Ok(String::from_utf8_lossy(&buffer).into_owned());
        }

        if self.session.engine.is_none() {
            return Err(anyhow::anyhow!(
                "No QueryEngine configured. Set ANTHROPIC_API_KEY or run `codape --api-key <key>`"
            ));
        }

        // A headless run has no event loop to drain the shared watcher, so it
        // starts one for exactly this turn and stops it before returning.
        // `SessionStart` is fired first: its `watchPaths` have to be known
        // before the watcher starts, and the turn's own lazy call then no-ops.
        #[cfg(feature = "hot-reload")]
        let watcher = self.spawn_headless_file_watcher().await;

        // Route to the QueryEngine rather than a placeholder.
        let output = self.submit_prompt(prompt, true).await;

        #[cfg(feature = "hot-reload")]
        if let Some(watcher) = watcher {
            watcher.stop().await;
        }

        Ok(output)
    }

    /// Drain pending events from the event channel, appending text deltas to
    /// the output.
    /// Drain events that arrived before the turn, framing them for a host.
    ///
    /// A mod's `SessionStart` UI is emitted before `submit_prompt` reaches its
    /// turn loop; draining it without the sink would silently drop the
    /// `mod_ui` frame while still appending the rendered block to the answer.
    fn drain_events_with_sink(
        &mut self,
        output: &mut String,
        protocol: &mut Option<codape_events::MessageSink<Box<dyn std::io::Write + Send + Sync>>>,
        session_id: &str,
    ) {
        self.drain_events_inner(output, protocol.as_mut(), session_id);
    }

    #[cfg(test)]
    fn drain_events(&mut self, output: &mut String) {
        self.drain_events_inner(output, None, "");
    }

    fn drain_events_inner(
        &mut self,
        output: &mut String,
        mut protocol: Option<
            &mut codape_events::MessageSink<Box<dyn std::io::Write + Send + Sync>>,
        >,
        session_id: &str,
    ) {
        // Collect first: recording needs `&mut self`, while the receiver
        // borrows `self.session.event_rx`.
        let events: Vec<EngineEvent> = self
            .session
            .event_rx
            .as_mut()
            .map(|rx| std::iter::from_fn(|| rx.try_recv().ok()).collect())
            .unwrap_or_default();
        for event in events {
            self.record_engine_event_telemetry(&event);
            if let Some(sink) = protocol.as_mut()
                && let Some(frame) =
                    protocol_frame(&event, session_id, self.options.verbose_tool_input)
                && let Err(error) = sink.emit(&frame)
            {
                tracing::warn!("could not write a protocol frame: {error}");
            }
            match event {
                EngineEvent::TextDelta(delta) => output.push_str(&delta),
                EngineEvent::ModUi(elements) => append_mod_ui_block(output, &elements),
                // Everything else, panels included, is a surface's business.
                // A panel in particular is a slot the host keeps on screen;
                // this run has no surface, so there is nothing to update.
                // Saying so would put a frame of noise in the middle of the
                // answer for a mod that works perfectly well in the TUI.
                _ => {}
            }
        }
        self.drain_agent_observable_events();
    }
}

/// Attach a session's accumulated usage to a closing `result` frame.
///
/// The frame's shape is upstream of this crate ([`ResultFrame::data`] is
/// flattened), so nothing needed to change to add it — which is why its
/// absence went unnoticed for so long: hosts were reading a field that no
/// producer wrote. `total_cost_usd` is omitted rather than guessed when a
/// model has no known price; see [`CostTracker::known_total_cost`].
///
/// [`CostTracker::known_total_cost`]: codape_core::cost::CostTracker::known_total_cost
fn attach_usage_to_frame(
    frame: &mut codape_events::ResultFrame,
    tracker: &codape_core::cost::SharedCostTracker,
) {
    frame
        .data
        .insert("usage".to_string(), usage_json(&tracker.session_usage()));
    if let Some(cost) = tracker.known_total_cost() {
        frame
            .data
            .insert("total_cost_usd".to_string(), serde_json::json!(cost));
    }
}

/// Attach this submit's provider and tool time to a closing `result` frame.
///
/// `duration_ms` on the frame already says how long the submit took; it says
/// nothing about where the time went. Two numbers that add up to no more than
/// it do, and they are the difference between "the model is slow" and "the
/// tools are slow" — the question a benchmark asks when one harness finishes a
/// task in half the wall clock.
///
/// Only these two. `duration_ms` also covers context building, hooks,
/// compaction and the gap between turns, so subtracting them leaves an
/// "everything else" figure that is not an attributable cost.
fn attach_timing_to_frame(
    frame: &mut codape_events::ResultFrame,
    tracker: &codape_core::cost::SharedCostTracker,
    turns_before: u32,
) {
    // `timing` sums the completed turns' history *and* the turn in progress.
    // The progress half matters here and nowhere else: this frame is written
    // for a turn that never reached `end_turn`, so summing history alone
    // reported `model_ms: 0` / `tool_ms: 0` for a run that had been going for
    // half an hour.
    let (model_ms, tool_ms) = tracker.timing(turns_before);
    frame
        .data
        .insert("model_ms".to_string(), serde_json::json!(model_ms));
    frame
        .data
        .insert("tool_ms".to_string(), serde_json::json!(tool_ms));
}

/// The `usage` object a `result` frame carries.
///
/// Field names follow the reference: `input_tokens` and `output_tokens` are
/// what the provider billed, and the two cache fields mean what they mean
/// there — Anthropic reports only the uncached portion as `input_tokens`, so
/// the four together are the request. A consumer that wants one number wants
/// [`UsageSummary::prompt_tokens`](codape_core::types::UsageSummary::prompt_tokens)
/// plus the output count, which is what `format_summary` prints.
///
/// Both spellings of the cache keys go out. The reference uses the long form;
/// this repository's own consumers (`bridge_launcher`, the SWE-bench runner)
/// accept either, and a host written against one of them should not have to
/// break because the other was chosen here.
fn usage_json(usage: &codape_core::types::UsageSummary) -> serde_json::Value {
    serde_json::json!({
        "input_tokens": usage.input_tokens,
        "output_tokens": usage.output_tokens,
        "cache_read_input_tokens": usage.cache_read_tokens,
        "cache_creation_input_tokens": usage.cache_creation_tokens,
        "cache_read_tokens": usage.cache_read_tokens,
        "cache_creation_tokens": usage.cache_creation_tokens,
    })
}

/// Build the one closing `result` for a turn that never reached its normal exit.
///
/// Two paths write such a frame: a signal that stops the turn mid-flight, and
/// a turn task that ended without handing its engine back. Both are the one
/// place the run's spend can still be reported, and both used to report none
/// of it — along with a hardcoded `num_turns: 1`. Building the frame here
/// keeps the two from drifting: the second path was fixed only because it
/// differed from the first, and a third copy would differ again.
///
/// The turn count is passed as the counter and its starting value rather than
/// as a finished number, so that no call site *can* supply a literal. The
/// hardcoded `1` was not a slip at one site — it was a shape that invited one,
/// and the same frame was written twice with the same wrong number.
#[allow(clippy::too_many_arguments)]
fn unfinished_result_frame(
    session_id: &str,
    subtype: &str,
    elapsed: std::time::Duration,
    turn_counter: &codape_core::engine::TurnCounter,
    turns_before: u32,
    cost_tracker: Option<&codape_core::cost::SharedCostTracker>,
    message: &str,
) -> codape_events::ResultFrame {
    let mut frame = codape_events::ResultFrame::error(
        session_id.to_string(),
        subtype,
        u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX),
        turn_counter.consumed_since(turns_before),
    );
    frame.data.insert(
        "error".to_string(),
        serde_json::Value::String(message.to_string()),
    );
    // The turn in progress has no history entry, so `timing_since` alone
    // reports zero for a run that had been going for half an hour.
    if let Some(tracker) = cost_tracker {
        attach_usage_to_frame(&mut frame, tracker);
        attach_timing_to_frame(&mut frame, tracker, turns_before);
    }
    frame
}

/// Write the one closing `result` for a turn a signal cut short.
///
/// The turn never reaches its normal exit, so nothing else will write this
/// frame; leaving it unwritten is what makes a timed-out run look like a crash
/// to whoever reads the stream. `interrupted` is its own subtype rather than
/// `error_during_execution` because nothing failed — the run was stopped from
/// outside, and its container state is a partial answer.
fn write_interrupted_result(
    protocol: &mut Option<codape_events::MessageSink<Box<dyn std::io::Write + Send + Sync>>>,
    session_id: &str,
    elapsed: std::time::Duration,
    turn_counter: &codape_core::engine::TurnCounter,
    turns_before: u32,
    cost_tracker: Option<&codape_core::cost::SharedCostTracker>,
    message: &str,
) {
    let Some(sink) = protocol.as_mut() else {
        return;
    };
    let turn = sink.begin_turn(session_id.to_string());
    let frame = unfinished_result_frame(
        session_id,
        codape_events::protocol::result_subtype::INTERRUPTED,
        elapsed,
        turn_counter,
        turns_before,
        cost_tracker,
        message,
    );
    if let Err(error) = turn.emit_turn_complete(frame) {
        tracing::warn!("could not write the interrupted result: {error}");
    }
}

/// Append a rendered mod UI block to a headless turn's output.
///
/// Headless runs have no transcript pane; the block joins the turn's output
/// rather than being printed live from the event loop. A blank line separates
/// it from model text when the preceding output did not end with one.
fn append_mod_ui_block(output: &mut String, elements: &[codape_core::ui_protocol::UiElement]) {
    let rendered = codape_ui::mod_elements::render_mod_ui_text(
        elements,
        codape_ui::mod_elements::MOD_UI_DEFAULT_WIDTH,
    );
    if rendered.is_empty() {
        return;
    }
    if !output.is_empty() && !output.ends_with('\n') {
        output.push('\n');
    }
    output.push_str(&rendered);
    output.push('\n');
}

/// The review turn's instruction for `--verify-on-finish`.
///
/// The questions are the ones whose answers separated the two harnesses on
/// the same failing tasks: a run that could name the covering test and see it
/// green, and that would not change a call convention, reached the accepted
/// fix; a run that omitted them rewrote the specs instead.
fn verification_prompt(task: &str, diff: &str) -> String {
    format!(
        "Verification pass. The task below was just worked on in this session, and the \
         working tree holds the result. Review it before it is reported. Use the tools: read \
         the diff, locate the test that covers the changed behavior, and run it unfiltered.\n\n\
         Answer each question on its own line, starting with its number:\n\
         1. Which test file and test name cover the behavior the task asked to change? If none \
         does, say so.\n\
         2. Is that test green in the working tree, run the way the repository runs it? Quote \
         the summary line.\n\
         3. Did the change alter how an existing function or method is called — its arity, \
         argument types, or what an argument means? If it did, do all callers and tests still \
         use the original convention?\n\
         4. Does the diff modify or delete a test to make it match the new code? If so, that \
         is a failure: restore the test's own assertions.\n\
         5. For the input in the task and the edge cases next to it, list the observable \
         properties of the output before and after the change (base, sign and prefix, case, \
         digit separators, width and padding, ordering). The task authorizes changing only the \
         property it complains about; does the diff change or drop any other property? If the \
         changed path is gated by a flag, locale, mode, encoding, or format spec, exercise at \
         least one non-default value with the feature on: the default may be a no-op.\n\n\
         Then give the test that covers the behavior on its own line, exactly one of:\n\
         `COVERAGE: <test file>::<test name>` or `COVERAGE: NONE`.\n\
         Write `COVERAGE: NONE (no test harness)` only when the repository has no test harness.\n\n\
         If any answer shows a problem, fix the code now — not the test — and say what you \
         changed. A passing verdict with `COVERAGE: NONE` is valid only when the diff changes no \
         code. Do not add documentation or unrelated polish. End with exactly one line: \
         `VERIFICATION: PASS` or `VERIFICATION: FAIL: <reason>`.\n\n\
         Task:\n{task}\n\nWorking tree:\n{diff}"
    )
}

/// Whether a review reported a problem or failed to establish coverage.
///
/// The review already knows when no test covers the changed behavior; before
/// this gate it could say so and still end with `VERIFICATION: PASS`, because
/// the verdict was the only thing read. A code diff with `COVERAGE: NONE` (or
/// no coverage line at all) is not a verified fix, so it gets the same repair
/// turn as an explicit failure. Test-only and documentation-only diffs are
/// exempt: there is no code behavior for a test to cover.
fn verification_failed(report: &str, diff: &str) -> bool {
    report.contains("VERIFICATION: FAIL")
        || (coverage_is_unproven(report) && diff_touches_code(diff))
}

/// Whether the report leaves the covering test unnamed or says there is none.
///
/// `COVERAGE: NONE (no test harness)` is the explicit exemption for
/// repositories with no tests to run.
fn coverage_is_unproven(report: &str) -> bool {
    let line = report.lines().rev().find_map(|line| {
        let line = line.trim().trim_matches('`').trim();
        line.strip_prefix("COVERAGE:").map(str::trim)
    });
    match line {
        Some(rest) => {
            let rest = rest.to_ascii_uppercase();
            rest.starts_with("NONE") && !rest.contains("NO TEST HARNESS")
        }
        None => true,
    }
}

/// Whether the diff changes code that a test could cover.
///
/// Test files and documentation are skipped. `working_tree_diff` prefixes its
/// sections, and untracked files only appear in `git status --porcelain`, so
/// both the status lines and the unified-diff headers are read. `.codape/` is
/// session metadata, not part of the change under review.
fn diff_touches_code(diff: &str) -> bool {
    let mut in_status = false;
    for line in diff.lines() {
        if let Some(section) = line.strip_prefix("### ") {
            in_status = section.starts_with("git status");
            continue;
        }
        let path = if in_status {
            if line.len() <= 3 {
                continue;
            }
            line[3..]
                .trim()
                .rsplit(" -> ")
                .next()
                .unwrap_or_default()
                .trim()
        } else if let Some(path) = line
            .strip_prefix("+++ b/")
            .or_else(|| line.strip_prefix("+++ "))
        {
            path.trim()
        } else {
            continue;
        };
        if path.is_empty() || path == "/dev/null" {
            continue;
        }
        if !looks_like_test_path(path) && !looks_like_doc_path(path) {
            return true;
        }
    }
    false
}

fn looks_like_test_path(path: &str) -> bool {
    let path = path.replace('\\', "/").to_lowercase();
    path.starts_with("test/")
        || path.starts_with("tests/")
        || path.starts_with("spec/")
        || path.starts_with("__tests__/")
        || path.contains("/test/")
        || path.contains("/tests/")
        || path.contains("/spec/")
        || path.contains("/__tests__/")
        || path.ends_with("_test.rs")
        || path.ends_with("_test.py")
        || path.ends_with("_test.go")
        || path.contains("_test.")
        || path.contains("_spec.")
        || path.contains(".test.")
        || path.contains(".spec.")
}

// The path is lowercased on the line below, so the comparison is already
// case-insensitive; the lint cannot see that.
#[allow(clippy::case_sensitive_file_extension_comparisons)]
fn looks_like_doc_path(path: &str) -> bool {
    let path = path.replace('\\', "/").to_lowercase();
    path.starts_with("docs/")
        || path.ends_with(".md")
        || path.starts_with("readme")
        || path.starts_with("changelog")
        || path.starts_with("license")
        || path == ".codape/"
        || path.starts_with(".codape/")
}

/// Attach the review to the answer the run reports.
fn join_verification_report(answer: &str, report: &str) -> String {
    let mut out = answer.trim_end().to_string();
    if !out.is_empty() {
        out.push_str("\n\n");
    }
    out.push_str("Verification:\n");
    out.push_str(report.trim());
    out
}

/// The longest prefix of `text` that fits in `limit` bytes without splitting
/// a character.
fn truncate_on_char_boundary(text: &str, limit: usize) -> &str {
    if text.len() <= limit {
        return text;
    }
    let mut end = limit;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// One row's worth of a message: its first non-empty line, clipped to `limit`
/// characters.
///
/// A list row is a single line, and a message is not. Taking the first line
/// rather than the first `limit` characters keeps a code block from filling the
/// row with its fence, and the ellipsis says the row is a summary rather than
/// the message.
fn truncate_for_row(text: &str, limit: usize) -> String {
    let first = text
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("");
    if first.chars().count() <= limit {
        return first.to_string();
    }
    let mut clipped: String = first.chars().take(limit).collect();
    clipped.push('…');
    clipped
}

/// Most consecutive auto-submitted turns one person-initiated turn may spawn.
///
/// A mod can queue a message with `$.session.submit(text)`; the turn loop
/// submits it as a normal user turn once the current one is idle. That turn
/// can itself fire hooks that queue more. This is the loop guard: a mod must
/// not be able to keep the session running forever. The counter resets when a
/// person submits a prompt.
const MAX_AUTO_MOD_TURNS: usize = 3;

/// Most queued mod messages drained in one person-initiated turn.
const MAX_MOD_PROMPTS_PER_TURN: usize = 8;

/// One thing the turn loop should do with mod submissions.
#[derive(Debug, Clone, PartialEq, Eq)]
enum ModDrainAction {
    /// Submit this text as a user turn.
    Submit(String),
    /// Tell the person (as a system message) why nothing further is submitted.
    Notice(String),
}

/// Decide what to do with queued mod messages at an idle boundary.
///
/// Pure so the queue and the loop guard can be tested without a turn loop.
/// `auto_turns` counts consecutive turns already auto-submitted since the last
/// person-initiated prompt; `submitted_this_turn` counts messages already
/// drained in that same window. At most `MAX_AUTO_MOD_TURNS` submissions are
/// planned; a queue that cannot be drained is discarded with one notice, so a
/// mod cannot leave an unbounded backlog that replays later.
fn plan_mod_drain(
    queue: &mut std::collections::VecDeque<String>,
    auto_turns: usize,
    submitted_this_turn: usize,
) -> Vec<ModDrainAction> {
    let mut actions = Vec::new();
    if queue.is_empty() {
        return actions;
    }

    let auto_remaining = MAX_AUTO_MOD_TURNS.saturating_sub(auto_turns);
    let prompt_remaining = MAX_MOD_PROMPTS_PER_TURN.saturating_sub(submitted_this_turn);
    if auto_remaining == 0 || prompt_remaining == 0 {
        let dropped = queue.len();
        queue.clear();
        let reason = if auto_remaining == 0 {
            format!(
                "mod auto-turn limit reached ({MAX_AUTO_MOD_TURNS} consecutive \
                 auto-submitted turns)"
            )
        } else {
            format!("mod submission limit reached ({MAX_MOD_PROMPTS_PER_TURN} per turn)")
        };
        actions.push(ModDrainAction::Notice(format!(
            "{reason}; {dropped} queued mod message(s) dropped."
        )));
        return actions;
    }

    let take = auto_remaining.min(prompt_remaining).min(queue.len());
    for _ in 0..take {
        if let Some(text) = queue.pop_front() {
            actions.push(ModDrainAction::Submit(text));
        }
    }
    actions
}

/// What the terminal does with a key while a mod UI button is focused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ModUiKeyAction {
    FocusNext,
    FocusPrevious,
    Activate,
    ClearFocus,
}

/// Map a key to a mod UI action.
///
/// Ordinary typing returns `None`, so every character still reaches the input
/// line. With buttons present, `Tab` starts focus on the first button; once a
/// button is focused, `Tab`/`Shift+Tab` cycle, `Enter` activates and `Esc`
/// clears. While nothing is focused, `Shift+Tab` is left to the permission-mode
/// binding and `Enter` to the normal submit path.
fn mod_ui_key_action(
    code: crossterm::event::KeyCode,
    modifiers: crossterm::event::KeyModifiers,
    focused: Option<usize>,
    button_count: usize,
) -> Option<ModUiKeyAction> {
    use crossterm::event::{KeyCode, KeyModifiers};

    if button_count == 0 {
        return None;
    }
    let shift_tab = matches!(code, KeyCode::BackTab)
        || (matches!(code, KeyCode::Tab) && modifiers.contains(KeyModifiers::SHIFT));
    match code {
        KeyCode::BackTab | KeyCode::Tab if shift_tab => {
            focused.is_some().then_some(ModUiKeyAction::FocusPrevious)
        }
        KeyCode::Tab => Some(ModUiKeyAction::FocusNext),
        KeyCode::Enter => focused.is_some().then_some(ModUiKeyAction::Activate),
        KeyCode::Esc => focused.is_some().then_some(ModUiKeyAction::ClearFocus),
        _ => None,
    }
}

/// The next focused index after cycling around `count` buttons.
///
/// `None` starts at the first button going forward and the last going
/// backwards. Callers guard against `count == 0`.
fn cycle_mod_ui_focus(current: Option<usize>, count: usize, forward: bool) -> usize {
    debug_assert!(count > 0);
    match (current, forward) {
        (None, true) => 0,
        (None, false) => count - 1,
        (Some(index), true) => (index + 1) % count,
        (Some(index), false) => (index + count - 1) % count,
    }
}

/// The button ids in one mod UI tree, in render order.
fn collect_button_ids(elements: &[codape_core::ui_protocol::UiElement]) -> Vec<String> {
    fn walk(elements: &[codape_core::ui_protocol::UiElement], ids: &mut Vec<String>) {
        for element in elements {
            match element {
                codape_core::ui_protocol::UiElement::Button { id, .. } => ids.push(id.clone()),
                codape_core::ui_protocol::UiElement::Box { children, .. } => walk(children, ids),
                codape_core::ui_protocol::UiElement::Text { .. } => {}
            }
        }
    }

    let mut ids = Vec::new();
    walk(elements, &mut ids);
    ids
}

/// Which button in the most recent mod UI block is focused.
///
/// Focus is terminal state, not part of the host-owned tree, and it lives with
/// the interactive loop. The tree and the transcript index are kept together
/// so a focus change can redraw exactly the message the tree came from.
#[derive(Debug, Default)]
struct ModUiFocus {
    elements: Vec<codape_core::ui_protocol::UiElement>,
    button_ids: Vec<String>,
    focused: Option<usize>,
    message_index: Option<usize>,
    /// The block's last rendered transcript text, used to confirm that the
    /// message at `message_index` is still this block after a `/clear` or a
    /// session restore.
    rendered: Option<String>,
}

impl ModUiFocus {
    /// Adopt a newly rendered block, with no button focused yet.
    fn reset(&mut self, elements: &[codape_core::ui_protocol::UiElement], message_index: usize) {
        self.elements = elements.to_vec();
        self.button_ids = collect_button_ids(elements);
        self.focused = None;
        self.message_index = (!self.button_ids.is_empty()).then_some(message_index);
        self.rendered = Some(codape_ui::mod_elements::render_mod_ui_text(
            elements,
            codape_ui::mod_elements::MOD_UI_DEFAULT_WIDTH,
        ));
    }

    /// Drop focus without forgetting the block.
    const fn clear_focus(&mut self) {
        self.focused = None;
    }

    /// The id of the focused button, if any.
    fn focused_id(&self) -> Option<&str> {
        self.focused
            .and_then(|index| self.button_ids.get(index))
            .map(String::as_str)
    }

    /// Move focus forward or backward around the buttons.
    fn cycle(&mut self, forward: bool) {
        if self.button_ids.is_empty() {
            self.focused = None;
            return;
        }
        self.focused = Some(cycle_mod_ui_focus(
            self.focused,
            self.button_ids.len(),
            forward,
        ));
    }

    /// The number of focusable buttons.
    const fn button_count(&self) -> usize {
        self.button_ids.len()
    }

    /// What the transcript needs to draw and hit-test this block.
    ///
    /// A block without buttons owns no focus and no interactive region, so it
    /// needs no spec.
    fn spec(&self) -> Option<codape_ui::terminal::ModUiBlockSpec> {
        Some(codape_ui::terminal::ModUiBlockSpec {
            message_index: self.message_index?,
            content: self.rendered.clone()?,
            elements: self.elements.clone(),
            focused: self.focused_id().map(str::to_string),
        })
    }
}

impl ReplLoop {
    /// Run a mod UI button's activation handler and append the result.
    ///
    /// Keyboard activation and mouse clicks share this path, so both render the
    /// mod's next UI snapshot (or the failure) the same way.
    async fn activate_mod_ui_button(
        &self,
        ui_state: &mut codape_ui::state::UiState,
        focus: &mut ModUiFocus,
        id: String,
    ) {
        let outcome = match self.mods.ui_handle.clone() {
            Some(handle) => match tokio::task::spawn_blocking(move || handle.activate(&id)).await {
                Ok(result) => result,
                Err(error) => Err(format!("the activation task failed: {error}")),
            },
            None => Err("mod UI activation is unavailable in this session".to_string()),
        };
        match outcome {
            Ok(activation) => {
                // A button press is also a chance for the mod to change its
                // panel: both halves came back from the same call, so both are
                // applied before the transcript is redrawn.
                if !activation.panel_updates.is_empty() {
                    ui_state.panels.apply(&activation.panel_updates);
                }
                let elements = activation.elements;
                let rendered = codape_ui::mod_elements::render_mod_ui_text(
                    &elements,
                    codape_ui::mod_elements::MOD_UI_DEFAULT_WIDTH,
                );
                let content = if rendered.is_empty() {
                    "Mod UI action completed with no elements.".to_string()
                } else {
                    rendered
                };
                ui_state.messages.push(codape_ui::message_list::Message {
                    role: codape_ui::message_list::MessageRole::System,
                    content: content.into(),
                    tool_name: None,
                    streaming: false,
                    folded: false,
                    image: None,
                });
                let index = ui_state.messages.messages.len().saturating_sub(1);
                focus.reset(&elements, index);
            }
            Err(error) => {
                ui_state.messages.push(codape_ui::message_list::Message {
                    role: codape_ui::message_list::MessageRole::System,
                    content: format!("Mod UI action failed: {error}").into(),
                    tool_name: None,
                    streaming: false,
                    folded: false,
                    image: None,
                });
            }
        }
        self.persist_interactive_snapshot(ui_state);
    }

    /// Redraw the transcript block that owns the focused mod UI button.
    ///
    /// The transcript stores rendered text, so focus is applied by rendering
    /// the snapshot again rather than by mutating a live widget.
    fn redraw_mod_ui_focus(
        &self,
        ui_state: &mut codape_ui::state::UiState,
        focus: &mut ModUiFocus,
    ) {
        let Some(index) = focus.message_index else {
            return;
        };
        let Some(message) = ui_state.messages.messages.get_mut(index) else {
            focus.message_index = None;
            focus.focused = None;
            focus.rendered = None;
            return;
        };
        // The transcript index is only meaningful while the message still
        // holds the block this focus belongs to. A `/clear`, a resume or a
        // rewind can replace it; in that case forget the block rather than
        // rewrite an unrelated message.
        if focus.rendered.as_deref() != Some(message.content.as_str()) {
            focus.message_index = None;
            focus.focused = None;
            focus.rendered = None;
            return;
        }
        let rendered = codape_ui::mod_elements::render_mod_ui_text_with_focus(
            &focus.elements,
            codape_ui::mod_elements::MOD_UI_DEFAULT_WIDTH,
            focus.focused_id(),
        );
        message.content = rendered.clone().into();
        focus.rendered = Some(rendered);
        self.persist_interactive_snapshot(ui_state);
    }

    /// Record a tool event for telemetry, when the session opted in.
    fn record_engine_event_telemetry(&mut self, event: &EngineEvent) {
        let Some(handle) = self.telemetry.as_ref() else {
            return;
        };
        match event {
            EngineEvent::ToolCallStart { id, name, .. } => {
                self.tools
                    .starts
                    .insert(id.clone(), (name.clone(), std::time::Instant::now()));
            }
            EngineEvent::ToolCallEnd { id, result } => {
                if let Some((tool_name, started)) = self.tools.starts.remove(id) {
                    handle.record(codape_telemetry::TelemetryEvent::ToolUsed {
                        tool_name,
                        success: !result.is_error,
                        duration_ms: u64::try_from(started.elapsed().as_millis())
                            .unwrap_or(u64::MAX),
                        timestamp: chrono::Utc::now(),
                    });
                }
            }
            _ => {}
        }
    }

    /// Record per-turn API usage and terminal errors.
    fn record_turn_telemetry(&mut self, result: &Result<TerminalReason, String>) {
        let Some(ref handle) = self.telemetry else {
            return;
        };
        if let Some(engine) = self.session.engine.as_ref() {
            let usage = engine.total_usage();
            let tokens_in = usage
                .input_tokens
                .saturating_sub(self.tools.last_usage.input_tokens);
            let tokens_out = usage
                .output_tokens
                .saturating_sub(self.tools.last_usage.output_tokens);
            if tokens_in > 0 || tokens_out > 0 {
                let provider = if self.model.current.0.starts_with("claude") {
                    "anthropic"
                } else {
                    "custom"
                };
                handle.record(codape_telemetry::TelemetryEvent::ApiCall {
                    provider: provider.to_string(),
                    model: self.model.current.0.clone(),
                    tokens_in: u32::try_from(tokens_in).unwrap_or(u32::MAX),
                    tokens_out: u32::try_from(tokens_out).unwrap_or(u32::MAX),
                    timestamp: chrono::Utc::now(),
                });
            }
            self.tools.last_usage = usage;
        }

        let (error_type, message) = match result {
            Ok(TerminalReason::Error(message)) => ("turn_error", message.clone()),
            Ok(TerminalReason::ApiUnavailable { message }) => ("api_unavailable", message.clone()),
            // A partial answer whose stream died is a transport failure, and
            // the count of them is the only way to notice a provider that is
            // flaky without the user reporting it.
            Ok(TerminalReason::IncompleteAnswer { message }) => {
                ("stream_interrupted", message.clone())
            }
            Err(message) => ("fatal", message.clone()),
            _ => return,
        };
        handle.record(codape_telemetry::TelemetryEvent::Error {
            error_type: error_type.to_string(),
            message,
            timestamp: chrono::Utc::now(),
        });
    }

    /// Drain the agent manager's broadcast of sub-agent events.
    ///
    /// The UI already renders sub-agent lifecycle through
    /// [`EngineEvent::AgentEvent`]; this subscription is the separate surface
    /// for external observers (and what `subscribe_to_agent` is for). Keeping
    /// it drained prevents the broadcast buffer from growing and records
    /// sub-agent activity in debug logs.
    fn drain_agent_observable_events(&mut self) {
        let Some(rx) = self.agents.observable_rx.as_mut() else {
            return;
        };
        loop {
            match rx.try_recv() {
                Ok(observed) => tracing::debug!(
                    agent_id = %observed.agent_id,
                    event = ?observed.event,
                    "sub-agent observable event"
                ),
                Err(tokio::sync::broadcast::error::TryRecvError::Empty) => break,
                Err(tokio::sync::broadcast::error::TryRecvError::Lagged(skipped)) => {
                    tracing::warn!(skipped, "sub-agent event stream lagged");
                }
                Err(tokio::sync::broadcast::error::TryRecvError::Closed) => {
                    self.agents.observable_rx = None;
                    break;
                }
            }
        }
    }

    /// Format a headless turn's final output.
    ///
    /// Headless output is exactly what the model produced. A turn that did not
    /// complete normally gets a status line appended so the reason is not lost,
    /// but nothing here reads a file named in the prompt or rewrites the
    /// model's bytes: a prompt that says "read src/lib.rs" must not turn into
    /// file content the model never emitted.
    fn headless_final_output(output: String, reason: &TerminalReason) -> String {
        // A stream that died mid-answer gets a sentence a reader can act on
        // rather than a `Debug` dump: the text above it is theirs, and the
        // question they have is whether it is finished.
        let note = match reason {
            TerminalReason::Completed => return output,
            TerminalReason::IncompleteAnswer { .. } => {
                "Query ended early — the response may be incomplete".to_string()
            }
            other => format!("Query completed ({other:?})"),
        };
        if output.is_empty() {
            format!("Query completed ({reason:?})")
        } else {
            format!("{output}\n{note}")
        }
    }

    /// Build a QueryRequest for the main agent from current session effects.
    fn build_query_request_for_main_agent(&self) -> QueryRequest {
        QueryRequest {
            kind: QueryKind::MainAgent,
            user_prompt: String::new(), // filled at submit time
            // If override is set, it replaces the base prompt; otherwise None
            custom_system_prompt: self.session.effects.override_system_prompt.clone(),
            append_system_prompt: self.composed_append_prompt(),
            prompt_profile: self
                .session
                .effects
                .prompt_profiles
                .last()
                .copied()
                .unwrap_or_default(),
            allowed_tools: self.session.effects.allowed_tools_override.clone(),
            model_profile: ModelProfile::Main,
            inherit_session: true,
            stream: true,
            max_tokens: QueryEngine::DEFAULT_MAX_TOKENS,
            agent_id: None,
            provider_hints: HashMap::new(),
        }
    }

    /// Build SubmitOptions incorporating active command effects.
    ///
    /// Routes through the Orchestrator so that prompt profiles, model selection,
    /// and tool whitelists are applied consistently with side/forked queries.
    fn build_submit_options(&mut self) -> SubmitOptions {
        let request = self.build_query_request_for_main_agent();
        let mut options = if let Some(ref orchestrator) = self.session.orchestrator {
            orchestrator.build_submit_options(&request)
        } else {
            // Fallback when no orchestrator is available
            let mut opts = SubmitOptions::default();
            if let Some(ref override_prompt) = self.session.effects.override_system_prompt {
                // Override takes precedence over profile-based composition
                opts.custom_system_prompt = Some(override_prompt.clone());
            } else if !self.session.effects.prompt_profiles.is_empty() {
                opts.custom_system_prompt = Some(prompts::compose_system_prompt_for_profiles(
                    &self.session.effects.prompt_profiles,
                ));
            }
            if let Some(prompt) = self.composed_append_prompt() {
                opts.append_system_prompt = Some(prompt);
            }
            if let Some(ref tools) = self.session.effects.allowed_tools_override {
                opts.allowed_tools_override = Some(tools.clone());
            } else if let Some(default_tools) =
                prompts::default_allowed_tools_for_profiles(&self.session.effects.prompt_profiles)
            {
                opts.allowed_tools_override = Some(default_tools);
            }
            opts
        };

        // Name the skills this session found. The advert rides on the
        // per-turn append rather than on `SessionEffects` because it answers
        // "what did this session discover", which is not session state, and so
        // a skill found at startup still reaches a turn submitted through the
        // orchestrator path. `render_skill_adverts` returns an empty string
        // when there is nothing to say, which leaves the prompt untouched.
        let adverts = codape_plugins::skills::render_skill_adverts(&self.skills);
        if !adverts.is_empty() {
            options.append_system_prompt = Some(match options.append_system_prompt.take() {
                Some(existing) => format!("{existing}\n\n{adverts}"),
                None => adverts,
            });
        }

        // REPL-specific: extra context from commands is not part of QueryRequest
        if !self.session.effects.extra_context.is_empty() {
            options.replay_user_messages = Some(
                self.session
                    .effects
                    .extra_context
                    .iter()
                    .map(|ctx| Message::user(format!("Additional context: {ctx}")))
                    .collect(),
            );
        }

        // An image belongs to the turn it was attached for. Draining here
        // means a retry after a failure does not silently send it twice, and
        // a later unrelated prompt does not carry a stale screenshot.
        if !self.session.effects.pending_images.is_empty() {
            options.attached_images = std::mem::take(&mut self.session.effects.pending_images);
        }

        // Apply CLI flag overrides
        if let Some(ref schema) = self.options.json_schema {
            let schema_val: Result<serde_json::Value, _> =
                serde_json::from_str::<serde_json::Value>(schema).or_else(|_| {
                    let contents = std::fs::read_to_string(schema)
                        .map_err(|_| serde_json::from_str::<serde_json::Value>("").unwrap_err())?;
                    serde_json::from_str(&contents)
                });
            if let Ok(val) = schema_val {
                options.json_schema = Some(val.clone());
                // Configure the engine's structured output validator
                if let Some(ref mut engine) = self.session.engine {
                    engine.set_structured_output(val);
                }
            }
        }
        if let Some(budget_usd) = self.options.max_budget_usd
            && budget_usd > 0.0
        {
            // The ceiling is enforced in dollars, against the metered total
            // (`CostTracker::known_total_cost`), priced at each model's real
            // rates. The old conversion to a $3/M output-token budget both
            // mispriced it by an order of magnitude and — through the
            // compact-on-exhaustion loop — could not stop the run at all.
            options.max_budget_usd = budget_usd;
        }
        if let Some(turns) = self.options.max_turns {
            options.max_turns = turns;
        }
        if let Some((started, budget)) = self.options.time_budget
            && let Some(ref mut engine) = self.session.engine
        {
            engine.set_time_budget(started, budget);
        }
        // Hand the engine the same paths the end-of-run artifact guard checks,
        // so the model is reminded at the budget milestones instead of only
        // after the budget is spent.
        if !self.options.require_artifacts.is_empty()
            && let Some(ref mut engine) = self.session.engine
        {
            engine.set_required_artifacts(self.options.require_artifacts.clone());
        }
        options.include_partial_messages = self.options.include_partial_messages;
        // In the interactive REPL, assistant clarification questions should stay in the
        // transcript as normal messages. The engine's fallback elicitation prompt writes to
        // stderr/stdin directly, which breaks the TUI and duplicates the normal next-turn flow.
        options.handle_elicitation = false;

        // Refresh the snapshot the Agent tool reads when it forks a
        // sub-agent. This runs immediately before the turn is submitted, so a
        // delegation inside the turn reuses the parent's prefix as it was
        // when the turn began.
        if let Some(ref engine) = self.session.engine {
            let messages: Vec<serde_json::Value> = engine
                .session()
                .messages
                .iter()
                .filter_map(|message| serde_json::to_value(message).ok())
                .collect();
            let tool_names = self
                .agents
                .dispatcher
                .as_ref()
                .map(|dispatcher| {
                    dispatcher
                        .list_tools()
                        .into_iter()
                        .map(|tool| tool.name)
                        .collect()
                })
                .unwrap_or_default();
            let snapshot = ParentContextSnapshot::new(
                messages,
                self.model.current.0.clone(),
                options.custom_system_prompt.clone().unwrap_or_default(),
                tool_names,
            );
            *self.agents.parent_snapshot.lock().unwrap() = Some(snapshot);
        }

        options
    }

    /// Trigger background features after a successful turn.
    ///
    /// Tasks are tracked in `self.background.tasks` with cancellation tokens.
    /// Results are delivered asynchronously via `self.background.results_rx`.
    fn trigger_background_features(&mut self, _user_prompt: &str) {
        let client = match &self.session.api_client {
            Some(c) => c.clone_box(),
            None => return,
        };
        let tx = match &self.background.results_tx {
            Some(t) => t.clone(),
            None => return,
        };

        self.cleanup_finished_background_tasks();

        // Trigger prompt suggestions after the user has sent a few messages
        if self.history.len() >= 3 && self.history.len().is_multiple_of(5) {
            let conversation_summary = self
                .history
                .iter()
                .rev()
                .take(5)
                .cloned()
                .collect::<Vec<_>>()
                .join("\n");
            let request = BackgroundFeatureRequest {
                kind: BackgroundFeatureKind::PromptSuggestion,
                system_prompt: "You are a prompt suggestion assistant.".into(),
                user_prompt: format!(
                    "Suggest 1-2 brief follow-up prompts based on this conversation context.\n\
                     Recent messages:\n{conversation_summary}\n\
                     Return only the suggestions, one per line."
                ),
                parent_context: None,
                allowed_tools: None,
                max_tokens: 128,
                writable: false,
            };
            self.spawn_background_task(
                "prompt_suggestion",
                BackgroundFeatureKind::PromptSuggestion,
                client,
                request,
                tx,
            );
        }
    }

    /// Spawn a tracked background task with cancellation support.
    fn spawn_background_task(
        &mut self,
        id: &str,
        kind: BackgroundFeatureKind,
        client: Box<dyn ApiClient>,
        request: BackgroundFeatureRequest,
        result_tx: mpsc::UnboundedSender<BackgroundTaskResult>,
    ) {
        let cancel_token = CancellationToken::new();
        let task_id = id.to_string();
        let task_cancel = cancel_token.clone();

        self.background.tasks.push(BackgroundTask {
            id: task_id.clone(),
            kind,
            cancel_token,
        });

        tokio::spawn(async move {
            let result = tokio::select! {
                biased;
                () = task_cancel.cancelled() => {
                    Err(codape_core::orchestrator::OrchestratorError::Config(
                        "Cancelled by user".into()
                    ))
                }
                res = codape_core::orchestrator::run_background_feature(
                    client.as_ref(), request
                ) => res,
            };

            let (success, content) = match result {
                Ok(r) => (true, r.content),
                Err(e) => (false, e.to_string()),
            };

            let _ = result_tx.send(BackgroundTaskResult {
                id: task_id,
                kind,
                success,
                content,
            });
        });
    }

    /// Cancel all running background tasks.
    fn cancel_background_tasks(&mut self) {
        for task in &self.background.tasks {
            task.cancel_token.cancel();
            tracing::info!("Cancelled background task: {} ({:?})", task.id, task.kind);
        }
        self.background.tasks.clear();
    }

    /// Remove finished (cancelled or completed) background tasks from tracking.
    /// Install the registry's declared permission classes into a checker.
    fn install_permission_classes(
        checker: std::sync::Arc<std::sync::Mutex<codape_core::permissions::PermissionChecker>>,
        registry: &Arc<codape_tools::ToolRegistry>,
    ) {
        checker
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .set_permission_classes(codape_tools::tool_permission_classes(registry));
    }

    fn cleanup_finished_background_tasks(&mut self) {
        self.background
            .tasks
            .retain(|t| !t.cancel_token.is_cancelled());
    }

    /// Poll for completed background task results and return them.
    fn poll_background_results(&mut self) -> Vec<BackgroundTaskResult> {
        let mut results = Vec::new();
        if let Some(ref mut rx) = self.background.results_rx {
            while let Ok(result) = rx.try_recv() {
                results.push(result);
            }
        }
        results
    }

    /// Run agent generation synchronously and return the result.
    async fn run_agent_generation(&self, description: &str) -> String {
        let Some(ref client) = self.session.api_client else {
            return "No API client configured.".into();
        };
        match codape_core::prompts::generate_agent(client.as_ref(), description).await {
            Ok(spec) => format!(
                "Agent Generated\n──────────────\nName: {}\nDescription: {}\nModel: {}\nAllowed Tools: {}\n\nSystem Prompt:\n{}",
                spec.name,
                spec.description,
                spec.model_profile,
                spec.allowed_tools
                    .as_ref()
                    .map_or_else(|| "all".into(), |t| t.join(", ")),
                spec.system_prompt
            ),
            Err(e) => format!("Agent generation failed: {e}"),
        }
    }

    /// Compact the session context by truncating older messages.
    /// Keeps the first user message and the most recent 3 turns.
    fn compact_context(&mut self, ui_state: &mut codape_ui::state::UiState) -> String {
        let Some(engine) = self.session.engine.as_mut() else {
            return "No engine configured.".into();
        };
        let result = engine.compact_session_messages(3);
        if result.tokens_removed == 0 {
            return "Context is already compact.".into();
        }
        // Sync UI message list: rebuild from compacted messages
        restore_transcript_messages(ui_state, &result.messages);
        self.persist_interactive_snapshot(ui_state);
        format!(
            "Context compacted: {} tokens removed, {} messages remaining.",
            result.tokens_removed,
            result.messages.len()
        )
    }

    /// Compact context in non-TUI mode.
    fn compact_context_non_tui(&mut self) -> String {
        let Some(ref mut engine) = self.session.engine else {
            return "No engine configured.".into();
        };
        let result = engine.compact_session_messages(3);
        if result.tokens_removed == 0 {
            return "Context is already compact.".into();
        }
        format!(
            "Context compacted: {} tokens removed, {} messages remaining.",
            result.tokens_removed,
            result.messages.len()
        )
    }

    /// Spawn a background task that updates session memory via ai_workflow.
    fn spawn_memory_update_task(&mut self) -> String {
        let client = match &self.session.api_client {
            Some(c) => c.clone_box(),
            None => return "No API client configured.".into(),
        };
        let tx = match &self.background.results_tx {
            Some(t) => t.clone(),
            None => return "Background task channel not available.".into(),
        };
        let store = match &self.memory.session_store {
            Some(s) => Arc::clone(s),
            None => return "Session memory store not available.".into(),
        };
        let Some(session_id) = self.memory.session_id else {
            return "Session ID not available.".into();
        };
        let conversation = self
            .history
            .iter()
            .rev()
            .take(10)
            .cloned()
            .collect::<Vec<_>>()
            .join("\n");
        let current_memory = store
            .get_facts(session_id)
            .into_iter()
            .map(|f| f.fact)
            .collect::<Vec<_>>()
            .join("\n");

        self.cleanup_finished_background_tasks();
        let task_id = format!("memory_update_{}", self.background.tasks.len());
        let cancel_token = CancellationToken::new();
        let task_cancel = cancel_token.clone();
        self.background.tasks.push(BackgroundTask {
            id: task_id.clone(),
            kind: BackgroundFeatureKind::SessionMemoryUpdate,
            cancel_token,
        });

        let task_id_clone = task_id.clone();
        tokio::spawn(async move {
            let result = tokio::select! {
                biased;
                () = task_cancel.cancelled() => {
                    Err(codape_core::orchestrator::OrchestratorError::Config(
                        "Cancelled by user".into()
                    ))
                }
                res = ai_workflow::update_session_memory_ai(
                    client.as_ref(), &store, session_id, &current_memory, &conversation
                ) => res.map_err(|e| codape_core::orchestrator::OrchestratorError::Config(e.to_string())),
            };
            let (success, content) = match result {
                Ok(text) => (true, text),
                Err(e) => (false, e.to_string()),
            };
            let _ = tx.send(BackgroundTaskResult {
                id: task_id_clone,
                kind: BackgroundFeatureKind::SessionMemoryUpdate,
                success,
                content,
            });
        });
        format!("Background task started: {task_id}")
    }

    /// Spawn a background task that extracts long-term memories via ai_workflow.
    fn spawn_memory_extraction_task(&mut self) -> String {
        let client = match &self.session.api_client {
            Some(c) => c.clone_box(),
            None => return "No API client configured.".into(),
        };
        let tx = match &self.background.results_tx {
            Some(t) => t.clone(),
            None => return "Background task channel not available.".into(),
        };
        let store = match &self.memory.long_term {
            Some(s) => Arc::clone(s),
            None => return "Long-term memory store not available.".into(),
        };
        let conversation = self
            .history
            .iter()
            .rev()
            .take(10)
            .cloned()
            .collect::<Vec<_>>()
            .join("\n");

        self.cleanup_finished_background_tasks();
        let task_id = format!("memory_extraction_{}", self.background.tasks.len());
        let cancel_token = CancellationToken::new();
        let task_cancel = cancel_token.clone();
        self.background.tasks.push(BackgroundTask {
            id: task_id.clone(),
            kind: BackgroundFeatureKind::MemoryExtraction,
            cancel_token,
        });

        let task_id_clone = task_id.clone();
        tokio::spawn(async move {
            let result = tokio::select! {
                biased;
                () = task_cancel.cancelled() => {
                    Err(codape_core::orchestrator::OrchestratorError::Config(
                        "Cancelled by user".into()
                    ))
                }
                res = ai_workflow::extract_long_term_memories_ai(
                    client.as_ref(), &store, &conversation
                ) => res.map_err(|e| codape_core::orchestrator::OrchestratorError::Config(e.to_string())),
            };
            let (success, content) = match result {
                Ok(topics) => (true, topics.join(", ")),
                Err(e) => (false, e.to_string()),
            };
            let _ = tx.send(BackgroundTaskResult {
                id: task_id_clone,
                kind: BackgroundFeatureKind::MemoryExtraction,
                success,
                content,
            });
        });
        format!("Background task started: {task_id}")
    }

    /// Handle a completed session-memory-update result (no-op: already persisted in task).
    const fn handle_memory_update_result(_result: &BackgroundTaskResult) {}

    /// Handle a completed memory-extraction result (no-op: already persisted in task).
    const fn handle_memory_extraction_result(_result: &BackgroundTaskResult) {}

    /// Spawn a background feature by kind with a sensible default request.
    fn spawn_background_feature_by_kind(
        &mut self,
        kind: BackgroundFeatureKind,
        user_prompt: String,
    ) -> String {
        let client = match &self.session.api_client {
            Some(c) => c.clone_box(),
            None => return "No API client configured.".into(),
        };
        let tx = match &self.background.results_tx {
            Some(t) => t.clone(),
            None => return "Background task channel not available.".into(),
        };

        self.cleanup_finished_background_tasks();

        let (system_prompt, max_tokens) = match kind {
            BackgroundFeatureKind::AgentSummary => (
                "You are a sub-agent summarizer. Produce a concise summary of recent activity."
                    .into(),
                256,
            ),
            BackgroundFeatureKind::AwaySummary => (
                "You are a session summarizer. Summarize what happened while the user was away."
                    .into(),
                256,
            ),
            BackgroundFeatureKind::MagicDocs => (
                "You are a documentation generator. Produce concise code documentation.".into(),
                1024,
            ),
            BackgroundFeatureKind::CodebaseOverview => (
                "You are a codebase analyst. Produce a high-level overview of the project.".into(),
                1024,
            ),
            BackgroundFeatureKind::ReadmeGeneration => (
                "You are a README generator. Produce a project README in Markdown.".into(),
                2048,
            ),
            BackgroundFeatureKind::SessionMemoryUpdate => (
                "You are a memory manager. Update session memory based on recent conversation."
                    .into(),
                512,
            ),
            BackgroundFeatureKind::MemoryExtraction => (
                "You are a memory extractor. Identify long-term memories from this session.".into(),
                512,
            ),
            BackgroundFeatureKind::PromptSuggestion => {
                ("You are a prompt suggestion assistant.".into(), 128)
            }
            BackgroundFeatureKind::NextActionSuggestion => (
                "You are a task planner. Suggest the next best action.".into(),
                128,
            ),
            BackgroundFeatureKind::TeamStatus => ("You are a team status aggregator.".into(), 256),
        };

        let parent_context = if self.history.len() >= 3 {
            Some(
                self.history
                    .iter()
                    .rev()
                    .take(5)
                    .cloned()
                    .collect::<Vec<_>>()
                    .join("\n"),
            )
        } else {
            None
        };

        let request = BackgroundFeatureRequest {
            kind,
            system_prompt,
            user_prompt,
            parent_context,
            allowed_tools: None,
            max_tokens,
            writable: matches!(
                kind,
                BackgroundFeatureKind::SessionMemoryUpdate
                    | BackgroundFeatureKind::MemoryExtraction
            ),
        };

        let id = format!(
            "{}_{}",
            background_feature_label(kind),
            self.background.tasks.len()
        );
        self.spawn_background_task(&id, kind, client, request, tx);
        format!("Background task started: {id}")
    }

    /// Apply effects from a CommandResult to session state.
    fn apply_command_effects(&mut self, result: &CommandResult) {
        if let Some(profile) = result.prompt_profile
            && !self.session.effects.prompt_profiles.contains(&profile)
        {
            self.session.effects.prompt_profiles.push(profile);
        }

        if let Some(ref prompt) = result.override_system_prompt {
            // Override takes precedence: replace the base prompt entirely
            self.session.effects.override_system_prompt = Some(prompt.clone());
        } else if let Some(ref prompt) = result.append_system_prompt {
            if let Some(ref existing) = self.session.effects.append_system_prompt {
                self.session.effects.append_system_prompt = Some(format!("{existing}\n{prompt}"));
            } else {
                self.session.effects.append_system_prompt = Some(prompt.clone());
            }
        }

        if let Some(ref ctx) = result.extra_context {
            self.session.effects.extra_context.push(ctx.clone());
        }

        if let Some(ref prompt) = result.submit_prompt {
            self.session.effects.pending_submit_prompt = Some(prompt.clone());
        }

        if let Some(ref tools) = result.allowed_tools_override {
            self.session.effects.allowed_tools_override = Some(tools.clone());
        }
    }

    /// Apply command effects that mutate persistent REPL state.
    fn sync_command_state(&mut self, cmd_name: &str, result: &CommandResult) -> bool {
        self.apply_command_effects(result);

        // `/init` is the product's setup action. The registry dispatches it
        // synchronously, while firing a hook is async, so record a successful
        // run here; the async entry points drain it into `HookEvent::Setup`.
        if cmd_name == "init" && !Self::command_result_is_error(result) {
            self.pending_setup = Some(format!("/{cmd_name}"));
        }

        // `/backfill-sessions` needs the index handle, which only the CLI
        // holds. The registry reports the request; the write happens here.
        if cmd_name == "backfill-sessions" && result.state_changed {
            self.run_session_backfill();
        }

        // A command that needs the plugin manager or an async installer says
        // so in its result; the entry points carry it out.
        if let Some(deferred) = result.deferred.clone() {
            self.pending_deferred = Some(deferred);
        }

        if cmd_name == "vim" && result.state_changed {
            self.ui.vim_mode_enabled = !self.ui.vim_mode_enabled;
            return true;
        }

        if cmd_name == "theme"
            && result.state_changed
            && let Some(theme_name) = result.output.strip_prefix("Theme changed to: ")
        {
            self.ui.current_theme = theme_name.trim().to_string();
            return true;
        }

        false
    }

    /// Write the session index for every transcript in the workspace.
    ///
    /// Best-effort like every other index write: a database that cannot be
    /// opened leaves the transcripts authoritative and the reason is stocked
    /// for the next status line. The report is what `/backfill-sessions`
    /// goes on to show.
    fn run_session_backfill(&mut self) {
        let transcripts = session_resume::transcript_dir(&self.cwd);
        let db = session_resume::sessions_db_path(&self.cwd);
        let report = codape_memory::session_index::SessionIndex::open(&db)
            .map_err(|error| error.to_string())
            .and_then(|index| {
                codape_memory::session_backfill::backfill(&index, &self.cwd, &transcripts)
                    .map_err(|error| error.to_string())
            });
        self.last_backfill = Some(match report {
            Ok(report) => format!(
                "Indexed {} of {} transcript file(s) ({} skipped).",
                report.indexed, report.transcripts, report.skipped
            ),
            Err(error) => format!(
                "Could not write the session index at {}: {error}",
                db.display()
            ),
        });
    }

    /// Append what `/backfill-sessions` actually did to its displayed output.
    ///
    /// The registry answered before the write happened, so its own line says
    /// only that a backfill was requested. Empty for every other command.
    fn with_backfill_report(&mut self, cmd_name: &str, output: &str) -> String {
        if cmd_name != "backfill-sessions" {
            return output.to_string();
        }
        match self.last_backfill.take() {
            Some(report) => format!("{output}\n{report}"),
            None => output.to_string(),
        }
    }

    /// Whether a command result is the registry's error shape.
    ///
    /// `CommandResult` has no `is_error` flag; `CommandResult::error` is
    /// identified by its `Error: ` prefix, which is what the transcript and
    /// the protocol already show.
    fn command_result_is_error(result: &CommandResult) -> bool {
        result.output.starts_with("Error: ")
    }

    /// Run `/diff` and put the result in the split pane.
    ///
    /// The registry already runs git and returns the text; what the pane adds
    /// is the per-line classification, which the renderer needs to colour an
    /// added line apart from a removed one. A failure goes to the transcript
    /// instead of an empty coloured pane.
    fn show_diff_pane(&self, ui_state: &mut codape_ui::state::UiState, args: &[String]) {
        let result = self.commands.execute("diff", &self.build_context(), args);
        if Self::command_result_is_error(&result) {
            ui_state.notifications.err("Could not read a diff");
            ui_state.messages.push(codape_ui::message_list::Message {
                role: codape_ui::message_list::MessageRole::System,
                content: result.output.into(),
                tool_name: None,
                streaming: false,
                folded: false,
                image: None,
            });
            return;
        }

        let stat = codape_ui::diff::stat(&codape_ui::diff::parse_unified(&result.output));
        // Through the tab shelf, so a diff opened after a file (or after an
        // earlier diff) is a second view rather than a replacement: the pane
        // remembers what it was showing and the tab keys can return to it.
        ui_state.pane_show(format!("diff  {}", stat.summary()), result.output, true);
        ui_state.layout_mode = codape_ui::state::LayoutMode::HorizontalSplit { left_percent: 50 };
        let summary = stat.summary();
        ui_state
            .notifications
            .success(format!("{summary} (PgUp/PgDn to scroll)"));
        self.persist_interactive_snapshot(ui_state);
    }

    /// Fire a lifecycle hook that a synchronous command path queued.
    ///
    /// The pending value is taken before the await, so a hook that fails is
    /// not replayed on a later turn and a successful one fires exactly once.
    async fn drain_pending_setup_hook(&mut self) {
        let Some(command) = self.pending_setup.take() else {
            return;
        };
        let Some(ref engine) = self.session.engine else {
            return;
        };
        let mut context = std::collections::HashMap::new();
        context.insert("command".to_string(), command.clone());
        let result = engine
            .fire_lifecycle_hook(codape_hooks::HookEvent::Setup.as_str(), &command, &context)
            .await;
        if !result.errors.is_empty() {
            tracing::warn!(errors = ?result.errors, "Setup hook errors");
        }
    }

    /// Carry out work a synchronous command queued.
    ///
    /// The pending value is taken before the await, so a failed install is not
    /// retried on the next turn, and the report is returned rather than
    /// printed: every display path already has the command's output in hand
    /// and appends this.
    async fn drain_pending_deferred(&mut self) -> Option<String> {
        match self.pending_deferred.take()? {
            codape_commands::CommandDeferred::PluginInstall { source } => {
                Some(Self::install_plugin_from(&self.cwd, &source).await)
            }
            codape_commands::CommandDeferred::McpAdd {
                name,
                target,
                remote,
            } => Some(Self::mcp_add(&self.cwd, &name, &target, remote)),
            codape_commands::CommandDeferred::McpRemove { name } => {
                Some(Self::mcp_remove(&self.cwd, &name))
            }
            codape_commands::CommandDeferred::McpTest { name } => {
                Some(Self::mcp_test(&self.cwd, &name).await)
            }
            codape_commands::CommandDeferred::HookFire { event } => {
                Some(self.fire_test_hook(&event).await)
            }
            codape_commands::CommandDeferred::Upgrade => Some(Self::upgrade().await),
            codape_commands::CommandDeferred::ReleaseNotes => Some(Self::release_notes().await),
        }
    }

    /// Fire one lifecycle event at the hooks this session installed.
    ///
    /// This is what `/hooks test <event>` asks for. It uses the executor the
    /// session built at startup, so the answer is about the hooks that are
    /// actually installed — the only version of the question that means
    /// anything, since rewriting the file would not reach them.
    ///
    /// It cannot say how many hooks matched: [`HookFireResult`] reports
    /// outcomes, not counts, and an event with no hook and an event whose hook
    /// said nothing both come back empty.
    async fn fire_test_hook(&self, event: &str) -> String {
        let Some(ref engine) = self.session.engine else {
            return format!("No session engine, so the '{event}' hook cannot be fired.");
        };
        Self::fire_hook_for_test(
            engine.hook_executor(),
            event,
            &engine.session().session_id.to_string(),
        )
        .await
    }

    /// The body of `/hooks test`, taking the executor rather than the engine.
    ///
    /// Split out so the TUI path can move the `Arc` into a spawned task — the
    /// engine itself cannot be moved, but the executor it exposes can.
    async fn fire_hook_for_test(
        executor: Arc<dyn codape_core::hook_executor::HookExecutor + Send + Sync>,
        event: &str,
        session_id: &str,
    ) -> String {
        let mut context = std::collections::HashMap::new();
        context.insert("hook_event_name".to_string(), event.to_string());
        context.insert("session_id".to_string(), session_id.to_string());
        let result = executor.fire_hook(event, "/hooks test", &context).await;

        if result.failed {
            let detail = if result.errors.is_empty() {
                "it could not be run or its output could not be parsed".to_string()
            } else {
                result.errors.join("; ")
            };
            format!("'{event}' failed: {detail}")
        } else if result.errors.is_empty() {
            format!(
                "'{event}' fired cleanly. No hook answered it, or the ones that ran had \
                 nothing to say."
            )
        } else {
            format!("'{event}' fired with errors: {}", result.errors.join("; "))
        }
    }

    /// Install the latest release over this binary.
    ///
    /// The same updater `codape update` runs, so `/upgrade` and the
    /// subcommand cannot disagree about which release is current, where the
    /// checksum comes from, or which install origins are refused. It runs on
    /// the session's runtime rather than exiting the process: a person who
    /// asked from inside a session gets the report there.
    async fn upgrade() -> String {
        use crate::self_update;
        let report =
            match self_update::update(self_update::UpdateOptions { check_only: false }).await {
                Ok(report) => report,
                Err(error) => return format!("Update failed: {error}"),
            };
        if let Some(path) = &report.installed {
            format!(
                "Updated {} -> {} at {}.\nRestart the session to run the new binary.",
                report.current,
                report.latest.as_deref().unwrap_or("the latest release"),
                path.display()
            )
        } else {
            match (report.update_available, &report.latest) {
                (true, Some(latest)) => format!(
                    "New version available: {latest} (current: {}), but nothing was written.",
                    report.current
                ),
                (true, None) => "A newer version may be available; the release lookup did not \
                                 return one."
                    .to_string(),
                (false, Some(latest)) => format!("Codape is up to date ({latest})."),
                (false, None) => "Codape is up to date.".to_string(),
            }
        }
    }

    /// Print the published notes of the latest release.
    ///
    /// The same lookup and mirror override the updater uses, through
    /// [`crate::self_update::latest_notes`]. A release whose body is empty
    /// says so instead of printing a blank answer, and a release with no
    /// body field at all is the same case from this side.
    async fn release_notes() -> String {
        let client = match reqwest::Client::builder()
            .connect_timeout(std::time::Duration::from_secs(10))
            .timeout(std::time::Duration::from_secs(30))
            .build()
        {
            Ok(client) => client,
            Err(error) => return format!("Could not build the HTTP client: {error}"),
        };
        match crate::self_update::latest_notes(&client, &crate::self_update::api_base()).await {
            Ok((tag, Some(notes))) => format!("{tag}\n\n{notes}"),
            Ok((tag, None)) => {
                format!("{tag} publishes no notes: the release body is empty.")
            }
            Err(error) => format!("Could not read the latest release: {error}"),
        }
    }

    /// Register an MCP server in the project's `.mcp.json`.
    ///
    /// The same file `codape mcp add` writes, so a server added from inside a
    /// session is the one the next startup reads. It does not join *this*
    /// session's tool registry: those were built at startup, and pretending
    /// otherwise would leave `/mcp` listing a server the model cannot call.
    fn mcp_add(cwd: &str, name: &str, target: &str, remote: bool) -> String {
        let path = std::path::Path::new(cwd).join(".mcp.json");
        let mut config = if path.exists() {
            match codape_mcp::config::McpConfig::load(&path) {
                Ok(config) => config,
                Err(error) => return format!("Could not read {}: {error}", path.display()),
            }
        } else {
            codape_mcp::config::McpConfig::new()
        };

        let added = if remote {
            config.add_remote_server(
                name.to_string(),
                target.to_string(),
                codape_mcp::config::McpTransport::Http,
                std::collections::HashMap::new(),
            )
        } else {
            config.add_stdio_server(name.to_string(), target)
        };

        match added.and_then(|()| config.save(&path).map_err(|error| error.to_string())) {
            Ok(()) => format!(
                "Added MCP server '{name}' to {}. It joins the session's tools on the next \
                 start.",
                path.display()
            ),
            Err(error) => format!("Could not add '{name}': {error}"),
        }
    }

    /// Drop a server from `.mcp.json`.
    fn mcp_remove(cwd: &str, name: &str) -> String {
        let path = std::path::Path::new(cwd).join(".mcp.json");
        if !path.exists() {
            return format!("No MCP config found at {}", path.display());
        }
        let mut config = match codape_mcp::config::McpConfig::load(&path) {
            Ok(config) => config,
            Err(error) => return format!("Could not read {}: {error}", path.display()),
        };
        if config.remove_server(name).is_none() {
            return format!("MCP server '{name}' not found in {}", path.display());
        }
        match config.save(&path) {
            Ok(()) => format!(
                "Removed MCP server '{name}' from {}. This session's tools are unchanged until \
                 the next start.",
                path.display()
            ),
            Err(error) => format!("Could not save {}: {error}", path.display()),
        }
    }

    /// Connect to one configured server and report what it offers.
    ///
    /// Starts exactly the named server, so a broken sibling in the same file
    /// cannot make this one look down. The manager is dropped at the end,
    /// which stops the child.
    async fn mcp_test(cwd: &str, name: &str) -> String {
        let path = std::path::Path::new(cwd).join(".mcp.json");
        if !path.exists() {
            return format!("No MCP config found at {}", path.display());
        }
        let config = match codape_mcp::config::McpConfig::load(&path) {
            Ok(config) => config,
            Err(error) => return format!("Could not read {}: {error}", path.display()),
        };
        let Some(server) = config.mcp_servers.get(name).cloned() else {
            return format!("MCP server '{name}' not found in {}", path.display());
        };

        let mut selected = codape_mcp::config::McpConfig::new();
        selected.mcp_servers.insert(name.to_string(), server);
        let manager = codape_mcp::manager::McpManager::new();
        manager.load_config(&selected);
        manager.start_all().await;

        if !manager.is_running(name) {
            manager.stop_all().await;
            return format!("MCP server '{name}' did not start.");
        }

        let tools: Vec<String> = manager
            .list_tool_info()
            .into_iter()
            .filter(|tool| tool.server == name)
            .map(|tool| tool.name)
            .collect();
        manager.stop_all().await;

        if tools.is_empty() {
            format!("MCP server '{name}' started but offers no tools.")
        } else {
            format!(
                "MCP server '{name}' is running with {} tool(s):\n  {}",
                tools.len(),
                tools.join("\n  ")
            )
        }
    }

    /// Do what an accepted plugin-browser row means.
    ///
    /// Two of the three verbs are preferences written to the user's settings
    /// file and reported as such. They deliberately do not unload the plugin:
    /// its commands, skills and hooks were registered on the manager at
    /// startup, and taking those back mid-session would leave the registry
    /// pointing at a plugin that no longer answers. The message says "next
    /// session" for the same reason.
    fn act_on_plugin_choice(
        &self,
        choice: crate::session_lists::PluginChoice,
        ui_state: &mut codape_ui::state::UiState,
    ) {
        use crate::session_lists::PluginChoice;

        let path = Self::user_settings_path();
        match choice {
            PluginChoice::Inspect(name) => {
                let body = self.plugin_detail(&name);
                ui_state.messages.push(codape_ui::message_list::Message {
                    role: codape_ui::message_list::MessageRole::Assistant,
                    content: body.into(),
                    tool_name: None,
                    streaming: false,
                    folded: false,
                    image: None,
                });
            }
            PluginChoice::Toggle(name) => {
                let enabled = !crate::plugin_prefs::PluginPrefs::load(&path).is_enabled(&name);
                match crate::plugin_prefs::write_flag(&path, &name, "enabled", enabled) {
                    Ok(()) if enabled => ui_state
                        .notifications
                        .success(format!("Plugin {name} loads in new sessions.")),
                    Ok(()) => ui_state
                        .notifications
                        .info(format!("Plugin {name} is off for new sessions.")),
                    Err(error) => ui_state
                        .notifications
                        .err(format!("Could not save the plugin preference: {error}")),
                }
            }
            PluginChoice::Favorite(name) => {
                let favorite = !crate::plugin_prefs::PluginPrefs::load(&path).is_favorite(&name);
                match crate::plugin_prefs::write_flag(&path, &name, "favorite", favorite) {
                    Ok(()) if favorite => {
                        ui_state.notifications.success(format!("Pinned {name}."));
                    }
                    Ok(()) => ui_state.notifications.info(format!("Unpinned {name}.")),
                    Err(error) => ui_state
                        .notifications
                        .err(format!("Could not save the plugin preference: {error}")),
                }
            }
            PluginChoice::InstallFrom => {
                Self::open_plugin_source_field(ui_state);
            }
        }
    }

    /// Open the field a plugin install reads its source from.
    ///
    /// The browser's first row. It is a field rather than a keypress because a
    /// source is typed — `./my-plugin`, `https://github.com/acme/plugin.git`,
    /// `github:acme/plugin`, an archive URL, or a marketplace name — and the
    /// row that carries it has nothing to put in it.
    fn open_plugin_source_field(ui_state: &mut codape_ui::state::UiState) {
        use codape_ui::overlay::{Overlay, TextInput};
        ui_state.overlays.push(Overlay::TextInput(TextInput::new(
            "Install a plugin from (directory, git remote, archive URL, or marketplace name)",
            "",
            crate::session_lists::PLUGIN_INSTALL_KEY,
        )));
    }

    /// Queue the install of the source just typed, and start it.
    ///
    /// The same deferred path `/plugin install <source>` takes, so the browser
    /// and the command cannot drift: `CommandDeferred::PluginInstall` is what
    /// both produce, and `spawn_deferred_work` is what runs it off the frame
    /// that is drawing the spinner.
    fn start_plugin_install(&mut self, source: &str, ui_state: &mut codape_ui::state::UiState) {
        let source = source.trim();
        if source.is_empty() {
            // An empty field is a cancelled question, not an install of "".
            ui_state
                .notifications
                .info("No plugin source given; nothing was installed.");
            return;
        }
        self.pending_deferred = Some(codape_commands::CommandDeferred::PluginInstall {
            source: source.to_string(),
        });
        ui_state
            .notifications
            .info(format!("Installing plugin from '{source}'..."));
        self.spawn_deferred_work();
    }

    /// What a plugin contributes, as the inspect row prints it.
    fn plugin_detail(&self, name: &str) -> String {
        let Some(manager) = self.plugins.manager.as_ref() else {
            return format!("No plugin manager in this session, so {name} has no details.");
        };
        let Some(handle) = manager.get_plugin(name) else {
            return format!("Plugin {name} is not loaded in this session.");
        };
        let prefs = crate::plugin_prefs::PluginPrefs::load(&Self::user_settings_path());
        let list = |values: &[String]| {
            if values.is_empty() {
                "none".to_string()
            } else {
                values.join(", ")
            }
        };
        format!(
            "{name} {version}\n\
             State:   {state:?}\n\
             Path:    {path}\n\
             Commands: {commands}\n\
             Skills:   {skills}\n\
             Loads in new sessions: {enabled}\n\
             Pinned: {favorite}",
            version = handle.version,
            state = handle.state,
            path = handle.path.display(),
            commands = list(&handle.commands),
            skills = list(&handle.skills),
            enabled = if prefs.is_enabled(name) { "yes" } else { "no" },
            favorite = if prefs.is_favorite(name) { "yes" } else { "no" },
        )
    }

    /// Install a plugin from the same sources `codape plugin install` accepts.
    ///
    /// A bare name is a marketplace listing and is resolved against the
    /// configured marketplaces; anything else — a directory, a git remote, a
    /// `github:` shorthand, an archive URL — is a source, which
    /// `PluginManager::install_from_source` handles. This is the classification
    /// the CLI subcommand performs in `run_plugin`; doing it here is what lets
    /// `/plugin install` work at all instead of refusing.
    async fn install_plugin_from(cwd: &str, source: &str) -> String {
        use codape_plugins::plugins::{MarketplacePlugin, PluginSource};

        let install_dir = std::path::Path::new(cwd).join(".codape/plugins");
        let manager = Arc::new(crate::orchestrator::plugin_manager_with_signing_key());

        // Marketplaces are registered on this manager so a bare name resolves.
        // The settings files are read rather than the startup context: this
        // path must work in a session started before any marketplace phase.
        let service = codape_config::settings::ConfigService::new(
            codape_config::config_home().join("settings.json"),
            crate::orchestrator::StartupOrchestrator::find_project_config(cwd),
        )
        .with_local_config_path(std::path::Path::new(cwd).join(".codape/settings.local.json"));
        let host = service.load_plugin_host_config();
        if let Some(plugins) = host.plugins.as_ref()
            && let Err(error) = manager.apply_options_from_settings(plugins)
        {
            tracing::warn!(%error, "plugin userConfig was not applied before install");
        }
        let marketplaces =
            crate::orchestrator::StartupOrchestrator::configured_marketplaces(&host.marketplaces);
        crate::orchestrator::StartupOrchestrator::register_marketplaces(&manager, &marketplaces);

        let detected = PluginSource::detect(source);
        let result = if detected.is_marketplace() {
            if marketplaces.is_empty() {
                return format!(
                    "Could not install '{source}': that is a marketplace plugin name, but no \
                     marketplace is configured. Pass a source instead — a directory, a git URL, \
                     a `github:owner/repo` shorthand, or an archive URL."
                );
            }
            manager.install_plugin_by_name(source, &install_dir).await
        } else {
            // `install_plugin` routes a non-marketplace listing to the same
            // path; going through it keeps the one entry point that records
            // the listing's name and version.
            let listing = MarketplacePlugin {
                name: source.to_string(),
                version: "latest".into(),
                url: source.to_string(),
                description: String::new(),
            };
            manager.install_plugin(&listing, &install_dir).await
        };

        match result {
            Ok(path) => {
                // Commands, skills and hooks from a newly installed plugin
                // reach a live session only after a restart; say so rather
                // than let the person wonder why `/plugin components` is
                // unchanged.
                format!(
                    "Installed to {}. Its commands, skills and hooks load on the next \
                     session.",
                    path.display()
                )
            }
            Err(error) => format!("Installation failed: {error}"),
        }
    }

    /// Fire `FileChanged` for a change batch the watcher reported.
    ///
    /// Each path gets its own event with the reference input
    /// `{"file_path": "...", "event": "change|add|unlink"}`. The batch's paths
    /// also travel as a newline-separated `paths` context entry, so a hook can
    /// see a rename's two paths together.
    #[cfg(feature = "hot-reload")]
    async fn fire_file_changed_hook(&self, batch: &FileChangeBatch) {
        let Some(ref engine) = self.session.engine else {
            return;
        };
        let hooks = engine.hook_executor();
        let session_id = engine.session().session_id.to_string();
        fire_file_changed_batch(hooks.as_ref(), &session_id, batch).await;
    }

    fn apply_tui_theme(&self, ui_state: &mut codape_ui::state::UiState, theme_name: &str) -> bool {
        let manager = self.theme_manager();
        if let Some(theme) = manager.get_theme(theme_name) {
            // Terminal.app only reports 256 colours; 24-bit background
            // sequences render unreliably there, so approximate the palette.
            ui_state.theme = if codape_ui::themes::supports_truecolor() {
                theme.clone()
            } else {
                theme.quantized()
            };
            true
        } else {
            false
        }
    }

    /// Build a theme manager with the built-ins, the user's custom themes and
    /// the plugins' themes.
    ///
    /// `~/.codape/themes/*.json` is the directory `ThemeManager` reads; both
    /// startup (`statusline.theme`) and `/theme` go through this builder, so a
    /// custom theme can be selected in either place.
    fn theme_manager(&self) -> codape_ui::themes::ThemeManager {
        self.theme_manager_at(codape_config::config_home().join("themes"))
    }

    /// [`Self::theme_manager`] against an explicit theme directory.
    fn theme_manager_at(&self, theme_dir: std::path::PathBuf) -> codape_ui::themes::ThemeManager {
        let mut manager = codape_ui::themes::ThemeManager::new();
        manager.set_theme_dir(theme_dir);
        if let Err(error) = manager.load_custom_themes() {
            tracing::warn!(%error, "custom themes could not be loaded");
        }
        // Plugin themes are part of the session's registry, so `/theme` can
        // select them like a built-in. Registering after the files lets a
        // plugin override a file of the same name.
        for (name, value) in &self.plugins.themes {
            if let Err(error) = manager.register_json(name, value) {
                tracing::warn!(theme = %name, %error, "plugin theme was not registered");
            }
        }
        manager
    }

    /// Apply the persisted statusline theme at startup, including plugins.
    fn apply_startup_theme(&self, ui_state: &mut codape_ui::state::UiState) {
        let name = self.ui.current_theme.clone();
        if !self.apply_tui_theme(ui_state, &name) && name != "dark" {
            tracing::warn!(theme = %name, "configured theme was not found");
        }
    }

    async fn submit_prompt(&mut self, prompt: &str, headless_mode: bool) -> String {
        let (elicit_tx, mut elicit_rx) =
            tokio::sync::mpsc::channel::<codape_tools::ElicitRequest>(4);

        if let Some(ref dispatcher) = self.agents.dispatcher {
            dispatcher.set_elicit_tx(Some(elicit_tx));
        }

        // The protocol stream, if this run was asked for one. Taken out of
        // `self` before the pre-turn drain so a mod's SessionStart UI (and any
        // other event emitted before the turn) is still framed for the host.
        let mut protocol = self.protocol_sink.take();
        let session_id = self.current_session_id().unwrap_or_default();

        let mut output = String::new();
        self.drain_events_with_sink(&mut output, &mut protocol, &session_id);

        // The headless control channel, when the host asked for one and can
        // answer: the engine's `Ask` becomes a `control_request` on the
        // protocol sink and the host's answer comes back on stdin. When it is
        // off the engine keeps its existing headless behaviour (the tool does
        // not run), so nothing changes for callers that opted out.
        //
        // A host that never answers leaves the turn waiting on the bus. That
        // is deliberate: a timeout would turn a slow person into a silent
        // denial. Turn shutdown and process exit drop the pending responders
        // with the bus.
        let permission_bus = if self.permissions.headless_control && protocol.is_some() {
            let bus = ConfirmationBus::new(16);
            self.permissions.confirmation_bus = Some(bus.clone());
            Some(bus)
        } else {
            None
        };
        let permission_approvals: PermissionSessionApprovals =
            std::sync::Arc::new(std::sync::Mutex::new(HashMap::new()));
        let (permission_tx, mut permission_rx) =
            tokio::sync::mpsc::unbounded_channel::<ConfirmationRequest>();
        let mut permission_forwarder = permission_bus.as_ref().map(|bus| {
            let bus = bus.clone();
            tokio::spawn(async move {
                while let Some(request) = bus.next_request().await {
                    if permission_tx.send(request).is_err() {
                        break;
                    }
                }
            })
        });
        let mut permission_reader = permission_bus.as_ref().map(|bus| {
            spawn_headless_control_reader(bus.clone(), std::sync::Arc::clone(&permission_approvals))
        });

        let turn_started = std::time::Instant::now();
        // Watched in the loop rather than drained at the end, so the host sees
        // the turn as it happens instead of all at once when it is over.
        let mut live_events = self.session.event_rx.take();

        let options = self.build_submit_options();
        let mut engine = self.session.engine.take().unwrap();
        // Where this turn starts counting. `current_turn` is cumulative across
        // the session, so the turns this call consumed is the difference after
        // it returns. Every closing frame below used to report a hardcoded 1,
        // which is wrong for any run long enough to use tools: a benchmark
        // trial that made 30 model calls reported `num_turns: 1`, and
        // `--max-turns` is enforced against the same counter.
        //
        // The handle is taken before the engine crosses into its task: from
        // there on `engine` is owned by that task and the REPL cannot ask it
        // anything, including when a SIGTERM cuts the turn short. The two
        // frames for a turn that never finished are built from this handle
        // rather than from a number, so that neither can report a literal.
        let turn_counter = engine.turn_counter();
        let turns_before = turn_counter.value();
        // Where the spend is, captured before the engine crosses into its
        // task. `submit_streaming` takes `&mut self`, so the engine owns its
        // tracker for the whole turn and the REPL cannot borrow it back — but
        // the tracker itself is shared, so this handle keeps reading the same
        // numbers the turn is writing. Without it the closing frame a SIGTERM
        // writes reported zero tokens and zero milliseconds for a turn that
        // had run for half an hour.
        let cost_tracker = engine.cost_tracker().clone();
        // Reapply the session's fallback model: the engine crosses the task
        // boundary below, and an agent selection or `/model` may have rebuilt
        // the engine's model after `configure_repl` ran.
        engine.set_fallback_model(self.model.fallback_model.clone());
        // Installed before the turn task starts so an `Ask` on the very first
        // tool call sees the bus.
        if let Some(bus) = permission_bus.as_ref() {
            engine.set_confirmation_bus(bus.clone());
        }
        let prompt_owned = prompt.to_string();
        // A `--print` turn owns its one closing frame. The process-wide SIGTERM
        // handler exits immediately, which skips that frame: the stream stops
        // on whatever event was last written, and a supervisor reading it
        // cannot tell "killed at its deadline" from "crashed". The guard makes
        // that handler step aside for the duration of this turn, and the
        // branch in the loop below writes `interrupted` before exiting.
        //
        // `play-zork` in the twelfth terminal-bench batch and `polyglot-rust-c`
        // in the ninth are the same shape: the last line of the stream is a
        // tool result, `codape-exit-code` is 124 from the harness's `timeout`,
        // and the outcome has to be inferred from timestamps.
        #[cfg(unix)]
        let mut sigterm = {
            use tokio::signal::unix::{SignalKind, signal};
            signal(SignalKind::terminate()).ok()
        };
        // No SIGTERM to catch on other platforms. The placeholder keeps
        // `closing_sink_owned` below compiling, and `wait_for_sigterm`'s
        // other platform body never resolves, so the branch stays off.
        #[cfg(not(unix))]
        let mut sigterm: Option<()> = None;
        let closing_sink_owned = headless_mode && protocol.is_some() && sigterm.is_some();
        let _headless_turn_guard = if closing_sink_owned {
            Some(HeadlessTurnGuard::enter())
        } else {
            None
        };
        let cwd_for_signal = self.cwd.clone();

        // A channel rather than a one-shot: the wait for it happens inside
        // `select!`, and a one-shot receiver is consumed by its own future —
        // so a poll that loses to another branch drops the receiver and
        // cancels the handoff, leaving the engine stranded. `recv()` on a
        // channel borrows instead, so losing a poll costs nothing.
        let (engine_tx, mut engine_rx) =
            tokio::sync::mpsc::channel::<(QueryEngine, Result<TerminalReason, String>)>(1);
        tokio::spawn(async move {
            let result = engine.submit_streaming(prompt_owned, options).await;
            let _ = engine_tx.send((engine, result)).await;
        });
        let (mut engine, result) = loop {
            tokio::select! {
            // External stop. This has to be a branch of the turn loop, not a
            // detached handler: only here is the protocol sink in hand, and
            // the closing frame is the whole point of catching the signal.
            () = async { wait_for_sigterm(&mut sigterm).await; },
            if closing_sink_owned => {
                let message = "SIGTERM ended the run before the turn finished";
                tracing::info!("Received SIGTERM mid-turn — writing an interrupted result");
                write_interrupted_result(
                    &mut protocol,
                    &session_id,
                    turn_started.elapsed(),
                    &turn_counter,
                    turns_before,
                    Some(&cost_tracker),
                    message,
                );
                if let Some(handle) = permission_forwarder.take() {
                    handle.abort();
                }
                if let Some(handle) = permission_reader.take() {
                    handle.abort();
                }
                let _ = crate::daemon::remove_pid_file();
                let _ = crate::recovery::remove(&cwd_for_signal);
                crate::plugin_monitors::terminate_all_monitors();
                std::process::exit(128 + 15);
            }
            Some(event) = async {
                match live_events.as_mut() {
                    Some(rx) => rx.recv().await,
                    None => std::future::pending().await,
                }
            }, if live_events.is_some() => {
                if let Some(sink) = protocol.as_mut()
                    && let Some(frame) = protocol_frame(&event, &session_id, self.options.verbose_tool_input)
                        && let Err(error) = sink.emit(&frame) {
                            tracing::warn!("could not write a protocol frame: {error}");
                        }
                if let EngineEvent::TextDelta(delta) = &event {
                    output.push_str(delta);
                }
                if let EngineEvent::ModUi(elements) = &event {
                    append_mod_ui_block(&mut output, elements);
                }
            }
            Some(request) = elicit_rx.recv() => {
                for (i, q) in request.questions.iter().enumerate() {
                    if let Some(text) = q.get("question").and_then(|v| v.as_str()) {
                        // Server-provided text reaches a raw terminal here:
                        // unfiltered, an ESC/OSC sequence could write the
                        // clipboard, retitle the window, or forge a prompt.
                        println!("  [{}] {}", i + 1, crate::orchestrator::sanitize_for_terminal(text));
                    }
                    if let Some(options) = q.get("options").and_then(|v| v.as_array()) {
                        for opt in options {
                            if let (Some(label), Some(desc)) = (
                                opt.get("label").and_then(|v| v.as_str()),
                                opt.get("description").and_then(|v| v.as_str()),
                            ) {
                                println!(
                                    "     {} — {}",
                                    crate::orchestrator::sanitize_for_terminal(label),
                                    crate::orchestrator::sanitize_for_terminal(desc)
                                );
                            }
                        }
                    }
                }
                print!("Your answer: ");
                let _ = std::io::Write::flush(&mut std::io::stdout());
                let mut line = String::new();
                let _ = std::io::stdin().read_line(&mut line);
                let answer = line.trim();
                let answers = serde_json::json!({ "answer": answer });
                let _ = request.response_tx.send(answers);
            }
            Some(request) = permission_rx.recv(), if permission_forwarder.is_some() => {
                // Record whether a session-wide answer is allowed before the
                // frame reaches the host, so an immediate reply cannot race
                // the mapping.
                if let Ok(mut approvals) = permission_approvals.lock() {
                    approvals.insert(request.id.clone(), request.allow_session);
                }
                if let Some(sink) = protocol.as_mut() {
                    let frame = codape_events::protocol::ControlRequestFrame::can_use_tool(
                        request.id.clone(),
                        request.tool_name.clone(),
                        permission_request_args(&request.arguments),
                        request.reason.clone(),
                        request.allow_session,
                    );
                    if let Err(error) =
                        sink.emit(&codape_events::ProtocolMessage::ControlRequest(frame))
                    {
                        tracing::warn!("could not write a control request: {error}");
                    }
                }
            }
            received = engine_rx.recv() => {
                let Some(handoff) = received else {
                    // The task is gone and took the engine with it. Say so
                    // rather than waiting for a handoff that cannot come.
                    if let Some(handle) = permission_forwarder.take() {
                        handle.abort();
                    }
                    if let Some(handle) = permission_reader.take() {
                        handle.abort();
                    }
                    if permission_bus.is_some() {
                        self.permissions.confirmation_bus = None;
                    }
                    // The turn never reached its normal closing path; a
                    // stream-json consumer still needs exactly one
                    // `result`, and the sink has to survive for the next
                    // turn instead of being dropped with this task.
                    //
                    // Reporting `1` here was the same defect the SIGTERM
                    // branch had: a turn that panicked on its thirtieth model
                    // call told the host it made one, and carried no cost at
                    // all. The counter and the tracker both outlive the task,
                    // so both are readable here even though the engine is not.
                    let message = "the query task ended without returning its engine";
                    if let Some(mut sink) = protocol.take() {
                        let turn = sink.begin_turn(session_id.clone());
                        let frame = unfinished_result_frame(
                            &session_id,
                            codape_events::protocol::result_subtype::ERROR_DURING_EXECUTION,
                            turn_started.elapsed(),
                            &turn_counter,
                            turns_before,
                            Some(&cost_tracker),
                            message,
                        );
                        if let Err(error) = turn.emit_turn_complete(frame) {
                            tracing::warn!("could not close the protocol turn: {error}");
                        }
                        self.protocol_sink = Some(sink);
                    }
                    return message.to_string();
                };
                break handoff;
            }            }
        };

        // The turn is over: no further request can arrive, and a reader left
        // blocked on stdin would outlive the turn.
        if let Some(handle) = permission_forwarder.take() {
            handle.abort();
        }
        if let Some(handle) = permission_reader.take() {
            handle.abort();
        }
        // The bus belonged to this turn. Leave it installed and a later turn
        // without the control channel would ask a host that is no longer
        // listening and wait forever.
        if permission_bus.is_some() {
            engine.clear_confirmation_bus();
            self.permissions.confirmation_bus = None;
        }

        self.session.engine = Some(engine);
        self.session.event_rx = live_events;

        self.record_turn_telemetry(&result);
        if headless_mode {
            // Persist per turn, not only when the run ends, so a long
            // headless session is resumable even if the process is stopped.
            self.persist_headless_session();
        }
        // With the sink, not without it: the engine task hands the engine back
        // the moment it finishes, and events it sent just before that are
        // still in the channel. Draining them here without the sink appended
        // their text to the answer but emitted no frame for it, so a
        // stream-json host could see a `result` carrying the whole answer and
        // no `assistant`/`stream_event` frame at all — intermittently,
        // depending on whether the pump had already read them.
        self.drain_events_with_sink(&mut output, &mut protocol, &session_id);

        // One result frame closes the turn: `emit_turn_complete` consumes the
        // turn guard, so a turn cannot report itself finished twice.
        if let Some(mut sink) = protocol {
            let turn = sink.begin_turn(session_id.clone());
            let turns_used = turn_counter.consumed_since(turns_before);
            let mut frame = match &result {
                Ok(TerminalReason::MaxTurnsReached) => codape_events::ResultFrame::error(
                    session_id.clone(),
                    codape_events::protocol::result_subtype::ERROR_MAX_TURNS,
                    u64::try_from(turn_started.elapsed().as_millis()).unwrap_or(u64::MAX),
                    turns_used,
                ),
                // A run that did not end because the model finished is not a
                // success. These arrive as `Ok(_)` and used to be reported as
                // one: a truncated answer, a detected tool loop or a turn a
                // gate stopped all reached the host as `subtype: success,
                // is_error: false`, so nothing downstream could tell them from
                // a completed task.
                Ok(
                    reason @ (TerminalReason::TokenLimitStop { .. }
                    | TerminalReason::LoopDetected { .. }
                    | TerminalReason::StopHook),
                ) => {
                    let subtype = match reason {
                        // A turn that produced nothing is not a truncated
                        // answer: there was no answer. The distinction is the
                        // whole reason `produced` is on the variant, and it is
                        // what tells a host whether to raise the output
                        // ceiling or shorten the answer.
                        TerminalReason::TokenLimitStop { produced: false } => {
                            codape_events::protocol::result_subtype::ERROR_NO_OUTPUT
                        }
                        TerminalReason::TokenLimitStop { produced: true } => {
                            codape_events::protocol::result_subtype::ERROR_MAX_OUTPUT_TOKENS
                        }
                        TerminalReason::LoopDetected { .. } => {
                            codape_events::protocol::result_subtype::ERROR_LOOP_DETECTED
                        }
                        _ => codape_events::protocol::result_subtype::ERROR_DURING_EXECUTION,
                    };
                    let mut frame = codape_events::ResultFrame::error(
                        session_id.clone(),
                        subtype,
                        u64::try_from(turn_started.elapsed().as_millis()).unwrap_or(u64::MAX),
                        turns_used,
                    );
                    // The text still goes out: it is what the model produced
                    // before the run ended, and dropping it would lose work.
                    frame.result = Some(output.trim().to_string());
                    frame
                }
                // A turn that ran out of its token budget, ended in an engine
                // error, or lost its provider is not a completion either. All
                // three arrive as `Ok(_)` and used to fall through to the
                // success arm, so a failed compaction, an exhausted API retry
                // or a spent budget looked like a finished task with whatever
                // text happened to be printed so far.
                Ok(
                    reason @ (TerminalReason::BudgetExhausted
                    | TerminalReason::Error(_)
                    | TerminalReason::ApiUnavailable { .. }),
                ) => {
                    let message = match &reason {
                        TerminalReason::Error(message)
                        | TerminalReason::ApiUnavailable { message } => message.clone(),
                        _ => "the token budget was exhausted before the task finished".into(),
                    };
                    let mut frame = codape_events::ResultFrame::error(
                        session_id.clone(),
                        codape_events::protocol::result_subtype::ERROR_DURING_EXECUTION,
                        u64::try_from(turn_started.elapsed().as_millis()).unwrap_or(u64::MAX),
                        turns_used,
                    );
                    frame.result = Some(output.trim().to_string());
                    frame
                        .data
                        .insert("error".to_string(), serde_json::Value::String(message));
                    frame
                }
                // A stream that died mid-answer is not a success either: the
                // text above is what arrived before the connection dropped,
                // and a host reading `subtype: success` would present it as the
                // whole answer. It gets its own subtype because the remedy
                // differs from a truncated one — nothing was cut at a ceiling,
                // the transport failed, so re-running is reasonable.
                Ok(TerminalReason::IncompleteAnswer { message }) => {
                    let mut frame = codape_events::ResultFrame::error(
                        session_id.clone(),
                        codape_events::protocol::result_subtype::ERROR_STREAM_INTERRUPTED,
                        u64::try_from(turn_started.elapsed().as_millis()).unwrap_or(u64::MAX),
                        turns_used,
                    );
                    frame.result = Some(output.trim().to_string());
                    frame.data.insert(
                        "error".to_string(),
                        serde_json::Value::String(message.clone()),
                    );
                    frame
                }
                Ok(_) => codape_events::ResultFrame::success(
                    session_id.clone(),
                    output.trim(),
                    u64::try_from(turn_started.elapsed().as_millis()).unwrap_or(u64::MAX),
                    turns_used,
                ),
                Err(error) => {
                    let mut frame = codape_events::ResultFrame::error(
                        session_id.clone(),
                        codape_events::protocol::result_subtype::ERROR_DURING_EXECUTION,
                        u64::try_from(turn_started.elapsed().as_millis()).unwrap_or(u64::MAX),
                        turns_used,
                    );
                    // The reason goes in the detail field, not the discriminant.
                    frame.data.insert(
                        "error".to_string(),
                        serde_json::Value::String(error.clone()),
                    );
                    frame
                }
            };
            // The engine is back at this point — a completed turn hands it
            // over on `engine_rx` — so its tracker is readable directly. A
            // turn that did not complete never reaches this block; the
            // SIGTERM branch above writes its frame instead.
            if let Some(ref engine) = self.session.engine {
                attach_usage_to_frame(&mut frame, engine.cost_tracker());
                attach_timing_to_frame(&mut frame, engine.cost_tracker(), turns_before);
            }
            if let Err(error) = turn.emit_turn_complete(frame) {
                tracing::warn!("could not close the protocol turn: {error}");
            }
            self.protocol_sink = Some(sink);
        }

        // Trigger background features on successful turn
        if result.is_ok() {
            self.trigger_background_features(prompt);
        }

        // The title is a session-store artifact. With `--no-session-persistence`
        // nothing ever reads it back — `persist_headless_session` returns
        // early — so asking the model for one is a request whose answer is
        // thrown away. It is also *synchronous*, after the `result` frame has
        // already gone out: a run that finishes seconds before its deadline
        // spends those seconds waiting on this call and is then killed for
        // exceeding it, which reads downstream as a failed run even though
        // every test passed. `path-tracing` in the eleventh terminal-bench
        // batch is exactly that: `result: success` at 892.9 s, SIGTERM at
        // 900 s, exit 124.
        if !self.options.no_persistence
            && !self.session.effects.title_generated
            && let Some(ref client) = self.session.api_client
            && let Ok(title) = prompts::generate_session_title(client.as_ref(), prompt).await
        {
            self.session.effects.title_generated = true;
            if let Some(ref mut engine) = self.session.engine {
                let mut session = engine.session().clone();
                if session.title.is_none() {
                    session.title = Some(title);
                    engine.set_session(session);
                }
            }
            // The title belongs to the session (resume, `/status`),
            // not to the answer: `-p` output is piped and parsed, so
            // prefixing it with a bracketed notice would corrupt it.
        }

        match result {
            Ok(TerminalReason::ApiUnavailable { message }) => {
                format!(
                    "The AI service is temporarily unavailable. Your conversation context is preserved. Please try again later.\n({message})"
                )
            }
            Ok(reason) => Self::headless_final_output(output, &reason),
            Err(e) => format!("Query failed: {e}"),
        }
    }

    /// Sync REPL state into the TUI statusline.
    fn sync_statusline(&self, statusline: &mut codape_ui::statusline::Statusline) {
        statusline.model.clone_from(&self.model.current.0);
        statusline
            .format
            .clone_from(&self.ui.settings_statusline_format);
        statusline.session_title = if self.session.effects.title_generated {
            "Active".into()
        } else {
            "New Session".into()
        };
        statusline.git_branch = current_git_branch(&self.cwd);
        statusline.provider.clone_from(&self.ui.provider_label);
        statusline.cwd = display_cwd(&self.cwd);
        // The two numbers here used to be invented: `self.history` is the list
        // of prompts the user typed, not a token count, and the cost was a
        // literal 0.0. Both read from the engine now, which is the only place
        // the provider's own numbers reach. With no engine yet — before the
        // first turn — there is nothing to report and zero is the truth.
        let (tokens, cost) = self.session.engine.as_ref().map_or((0, None), |engine| {
            let tracker = engine.cost_tracker();
            let usage = tracker.session_usage();
            (
                usage.prompt_tokens().saturating_add(usage.output_tokens),
                tracker.known_total_cost(),
            )
        });
        statusline.total_tokens = tokens;
        statusline.cost_usd = cost;
    }

    /// Sync current permission mode into the TUI permission bar.
    fn sync_permission_bar(&self, bar: &mut codape_ui::permission_bar::PermissionBar) {
        if let Some(ref engine) = self.session.engine {
            let checker = engine.permission_checker();
            if let Ok(c) = checker.lock() {
                bar.mode = c.mode();
            }
        }
    }

    /// Update slash-command suggestion overlay based on current input.
    fn update_slash_suggestions(&self, ui_state: &mut codape_ui::state::UiState) {
        use codape_ui::overlay::Overlay;

        if ui_state.input.text.starts_with('/') {
            let query = ui_state.input.text.trim_start_matches('/');
            let cmds: Vec<String> = self
                .commands
                .list()
                .iter()
                .filter(|c| query.is_empty() || c.name.contains(query))
                .map(|c| format!("/{} - {}", c.name, c.description))
                .collect();
            // Replace existing palette overlay so suggestions stay in sync.
            if let Some(top) = ui_state.overlays.top()
                && matches!(top, Overlay::CommandPalette { .. })
            {
                ui_state.overlays.pop();
            }
            ui_state.overlays.push(Overlay::CommandPalette {
                query: ui_state.input.text.clone(),
                commands: cmds,
                selected: 0,
            });
        } else {
            // Remove palette overlay when input no longer starts with '/'.
            if let Some(top) = ui_state.overlays.top()
                && matches!(top, Overlay::CommandPalette { .. })
            {
                ui_state.overlays.pop();
            }
        }
    }

    /// Sync the `@path` completion overlay with the token under the cursor.
    ///
    /// The list is filtered on every edit rather than only on `@`, because the
    /// query keeps changing while the path is typed. An `@` inside a word is
    /// an email address, not a mention, and [`file_mentions::mention_at`] is
    /// what draws that line — both here and at submit, so the list can never
    /// offer a completion for a token the expansion will not touch.
    fn update_mention_suggestions(
        &self,
        ui_state: &mut codape_ui::state::UiState,
        live: &mut InteractiveLive,
    ) {
        use codape_ui::overlay::Overlay;

        let is_mention_palette =
            matches!(ui_state.overlays.top(), Some(Overlay::FileMention { .. }));
        let Some((_, query)) =
            crate::file_mentions::mention_at(&ui_state.input.text, ui_state.input.cursor)
        else {
            if is_mention_palette {
                ui_state.overlays.pop();
            }
            return;
        };
        let files = live.project_files(&self.cwd);
        let matches = crate::file_mentions::complete(query, &files);
        if is_mention_palette {
            ui_state.overlays.pop();
        }
        // An empty list would paint a two-row palette that says nothing; the
        // input line is still the place to keep typing.
        if matches.is_empty() {
            return;
        }
        ui_state.overlays.push(Overlay::FileMention {
            query: query.to_string(),
            files: matches,
            selected: 0,
        });
    }

    /// Edit, submit, or cancel the open multi-field MCP form.
    ///
    /// Returns whether the key was consumed. Every key is consumed while a
    /// form is open, so a stray key cannot edit the main input line or change
    /// the transcript underneath it.
    fn handle_mcp_form_key(
        &mut self,
        key: &crossterm::event::KeyEvent,
        ui_state: &mut codape_ui::state::UiState,
    ) -> bool {
        use crossterm::event::{KeyCode, KeyModifiers};

        if self.mcp.pending_form.is_none() {
            return false;
        }

        match key.code {
            KeyCode::Esc | KeyCode::Char('c')
                if key.code == KeyCode::Esc || key.modifiers.contains(KeyModifiers::CONTROL) =>
            {
                self.mcp.pending_form = None;
                if let Some(tx) = self.mcp.pending_elicitation.take() {
                    let _ = tx.send(serde_json::json!({ "cancelled": true }));
                }
                ui_state.messages.push(codape_ui::message_list::Message {
                    role: codape_ui::message_list::MessageRole::System,
                    content: "MCP form cancelled.".into(),
                    tool_name: None,
                    streaming: false,
                    folded: false,
                    image: None,
                });
            }
            KeyCode::Tab | KeyCode::Down => {
                if let Some(form) = self.mcp.pending_form.as_mut() {
                    form.move_focus(1);
                    ui_state.notifications.info(form.focus_hint());
                }
            }
            KeyCode::BackTab | KeyCode::Up => {
                if let Some(form) = self.mcp.pending_form.as_mut() {
                    form.move_focus(-1);
                    ui_state.notifications.info(form.focus_hint());
                }
            }
            KeyCode::Enter => {
                let mut form = self.mcp.pending_form.take().expect("form is open");
                match form.submit() {
                    Ok(content) => {
                        if let Some(tx) = self.mcp.pending_elicitation.take() {
                            let _ = tx.send(serde_json::json!({ "content": content }));
                        }
                        ui_state.messages.push(codape_ui::message_list::Message {
                            role: codape_ui::message_list::MessageRole::System,
                            content: "MCP form submitted.".into(),
                            tool_name: None,
                            streaming: false,
                            folded: false,
                            image: None,
                        });
                    }
                    Err(message) => {
                        // Do not send: the schema rejected the answer, and a
                        // server must never receive an invalid `accept`.
                        ui_state.messages.push(codape_ui::message_list::Message {
                            role: codape_ui::message_list::MessageRole::System,
                            content: format!("MCP form: {message}").into(),
                            tool_name: None,
                            streaming: false,
                            folded: false,
                            image: None,
                        });
                        self.mcp.pending_form = Some(form);
                    }
                }
            }
            KeyCode::Backspace => {
                if let Some(form) = self.mcp.pending_form.as_mut() {
                    form.backspace();
                }
            }
            KeyCode::Delete => {
                if let Some(form) = self.mcp.pending_form.as_mut() {
                    form.clear_field();
                }
            }
            KeyCode::Char(c)
                if !key.modifiers.contains(KeyModifiers::CONTROL)
                    && !key.modifiers.contains(KeyModifiers::ALT) =>
            {
                if let Some(form) = self.mcp.pending_form.as_mut() {
                    form.insert_char(c);
                }
            }
            // Left/Right/Home/End and anything else stay inside the form.
            _ => {}
        }
        true
    }

    /// Process a line of input in the TUI context.
    /// Run a `!` line as a shell command instead of a prompt.
    ///
    /// The gate comes first: a denial is reported and nothing runs, an ask
    /// raises the same Confirmation dialog `/`-destructive commands use, and
    /// only an allow reaches the dispatcher. The command then runs in its own
    /// task so a long build does not freeze the frame — its row is appended by
    /// the loop when the result arrives.
    fn run_bang_command(&mut self, text: &str, ui_state: &mut codape_ui::state::UiState) {
        let command = text.trim_start_matches('!').trim().to_string();
        if command.is_empty() {
            // A toast alone scrolls away; a usage error belongs in the
            // transcript, where the person who typed it will look.
            ui_state.messages.push(codape_ui::message_list::Message {
                role: codape_ui::message_list::MessageRole::System,
                content: "Usage: !<command>".into(),
                tool_name: None,
                streaming: false,
                folded: false,
                image: None,
            });
            ui_state.notifications.warn("Usage: !<command>");
            return;
        }
        self.history.push(text.to_string());
        ui_state.messages.push(codape_ui::message_list::Message {
            role: codape_ui::message_list::MessageRole::ToolCall,
            content: format!("$ {command}").into(),
            tool_name: Some(codape_tools::platform_shell_tool().into()),
            streaming: false,
            folded: false,
            image: None,
        });

        let checker = self
            .session
            .engine
            .as_ref()
            .map(codape_core::QueryEngine::permission_checker);
        let ask = checker.as_ref().and_then(|checker| {
            let checker = checker
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            shell_command_needs_approval(&checker, &command, codape_tools::platform_shell_tool())
        });
        if let Some(reason) = ask {
            // A mode-level refusal (plan mode) says why the command cannot
            // run at all; the same text is the confirmation prompt for an
            // ordinary "this needs approval", where the answer can unblock it.
            let allowed_by_answer = checker.as_ref().is_some_and(|checker| {
                !checker
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .mode()
                    .is_read_only()
            });
            if !allowed_by_answer {
                ui_state.messages.push(codape_ui::message_list::Message {
                    role: codape_ui::message_list::MessageRole::System,
                    content: format!("Not run: {command}\n({reason})").into(),
                    tool_name: None,
                    streaming: false,
                    folded: false,
                    image: None,
                });
                return;
            }
            self.permissions.pending_shell_command = Some(command.clone());
            ui_state
                .overlays
                .push(codape_ui::overlay::Overlay::Confirm {
                    message: format!("Run this command?\n{command}\n\n({reason})"),
                });
            return;
        }
        self.spawn_shell_command(command, ui_state);
    }

    /// Run the configured transcription command and put its text on the line.
    ///
    /// Nothing happens when no command is configured, except a message saying
    /// how to configure one. A key that silently did nothing would read as
    /// broken, and the person pressing it is exactly the one who needs to know
    /// that the microphone belongs to a command they have not written yet.
    fn start_voice_transcription(&self, ui_state: &mut codape_ui::state::UiState) {
        // The same gate `/voice` applies, for the same reason: the flag is how
        // a machine that must not listen says so, and a key that bypassed it
        // would make the flag advisory.
        if !self.options.feature_flags.voice_mode {
            ui_state
                .notifications
                .warn("Voice mode is off. Enable the voice_mode feature flag.");
            return;
        }
        let Some(command) = crate::voice_input::command_from_file(&Self::user_settings_path())
        else {
            ui_state.notifications.warn(
                "No voice command. Set voice.command in settings.json to a \
                 command that prints the transcript.",
            );
            return;
        };
        // A second press while one is running would start a second recorder on
        // one microphone; the state machine already knows it is busy, so the
        // guard is a read of it rather than a second flag.
        if ui_state.voice.is_active() {
            ui_state
                .notifications
                .info("Voice input is already running.");
            return;
        }
        ui_state.voice.start_listening();
        ui_state.voice.begin_transcribing();
        ui_state
            .notifications
            .info("Listening... (transcribing in the background)");

        let tx = self.voice_runs.tx.clone();
        let cwd = self.cwd.clone();
        tokio::spawn(async move {
            let outcome = run_voice_command(&cwd, &command).await;
            // A closed receiver means the TUI is gone; nothing left to tell.
            let _ = tx.send(VoiceResult { outcome });
        });
    }

    /// Put a finished transcription on the prompt line.
    ///
    /// Inserted at the cursor rather than replacing the line: the point of
    /// dictating is usually to add a sentence to what is already typed, and a
    /// replacement would throw away the half-written prompt the person was
    /// looking at when they pressed the key.
    fn apply_voice_result(result: VoiceResult, ui_state: &mut codape_ui::state::UiState) {
        match result.outcome {
            Ok(text) => {
                // `finish_transcribing` is the machine's own exit: it clears
                // the busy state and hands back the text, or keeps listening
                // when the recogniser heard nothing.
                if let Some(text) = ui_state.voice.finish_transcribing(text) {
                    ui_state.input.paste(&text);
                    ui_state
                        .notifications
                        .success("Transcribed onto the prompt.");
                } else {
                    ui_state.notifications.warn("Nothing was transcribed.");
                }
            }
            Err(error) => {
                ui_state.voice.fail(error.clone());
                ui_state
                    .notifications
                    .err(format!("Voice input failed: {error}"));
                // Back to idle so the next press is not refused as "already
                // running" — the error is in the transcript, and the retry is
                // the same key.
                ui_state.voice.retry();
            }
        }
    }

    /// Run one shell command in a task and hand its output back to the loop.
    fn spawn_shell_command(&self, command: String, ui_state: &mut codape_ui::state::UiState) {
        let Some(dispatcher) = self.agents.dispatcher.clone() else {
            ui_state.messages.push(codape_ui::message_list::Message {
                role: codape_ui::message_list::MessageRole::System,
                content: "No tool dispatcher is configured for this session.".into(),
                tool_name: None,
                streaming: false,
                folded: false,
                image: None,
            });
            return;
        };
        let tool = codape_tools::platform_shell_tool();
        let tx = self.shell_results.tx.clone();
        ui_state.notifications.info(format!(
            "Running {}",
            command.lines().next().unwrap_or_default()
        ));
        tokio::spawn(async move {
            let outcome = dispatcher
                .execute(
                    &format!("bang-{}", std::process::id()),
                    tool,
                    &serde_json::json!({ "command": command }),
                )
                .await;
            // A closed receiver means the TUI is gone; nothing left to tell.
            let _ = tx.send(ShellCommandResult {
                command,
                output: outcome.result.output,
                is_error: outcome.result.is_error,
            });
        });
    }

    /// Append a finished `!` command's output to the transcript.
    fn apply_shell_result(
        &self,
        result: ShellCommandResult,
        ui_state: &mut codape_ui::state::UiState,
    ) {
        if result.is_error {
            ui_state
                .notifications
                .err(format!("Command failed: {}", result.command));
        } else {
            ui_state
                .notifications
                .success(format!("Command finished: {}", result.command));
        }
        ui_state.messages.push(codape_ui::message_list::Message {
            role: codape_ui::message_list::MessageRole::ToolResult,
            content: result.output.into(),
            tool_name: Some(codape_tools::platform_shell_tool().into()),
            streaming: false,
            folded: false,
            image: None,
        });
        self.persist_interactive_snapshot(ui_state);
    }

    /// Append one system row to the transcript.
    fn push_system_row(
        ui_state: &mut codape_ui::state::UiState,
        content: impl Into<compact_str::CompactString>,
    ) {
        ui_state
            .messages
            .push(codape_ui::message_list::Message::text(
                codape_ui::message_list::MessageRole::System,
                content,
            ));
    }

    /// Add a transcript row for each picture attached to the prompt.
    ///
    /// The content stays the `[image: …]` caption: that is what the row shows
    /// when the terminal cannot draw the picture, and what a copy of the
    /// transcript produces. The decoded bytes live behind `image`, which the
    /// renderer prefers when it can.
    fn push_attached_images(
        ui_state: &mut codape_ui::state::UiState,
        images: &[codape_core::types::ImageBlock],
    ) {
        for image in images {
            let state = codape_ui::transcript_image::ImageState::new(image.clone());
            let caption = state.caption();
            ui_state.messages.push(codape_ui::message_list::Message {
                role: codape_ui::message_list::MessageRole::User,
                content: caption.into(),
                tool_name: None,
                streaming: false,
                folded: false,
                image: Some(state),
            });
        }
    }

    fn process_tui_input(
        &mut self,
        text: &str,
        ui_state: &mut codape_ui::state::UiState,
        thinking: &mut bool,
        phase: &mut InteractivePhase,
        query_done_rx: &mut Option<
            tokio::sync::oneshot::Receiver<(QueryEngine, Result<TerminalReason, String>)>,
        >,
        elicit_rx: &mut Option<tokio::sync::mpsc::Receiver<codape_tools::ElicitRequest>>,
        tui_elicit_rx: &mut Option<tokio::sync::mpsc::Receiver<TuiElicitationRequest>>,
        queued_prompts: &mut std::collections::VecDeque<String>,
    ) {
        // Clear previous turn's duration display so it doesn't linger.
        ui_state.statusline.last_duration = None;
        ui_state.statusline.thinking_started = None;
        ui_state.statusline.spinner_frame = 0;
        ui_state.messages.scroll_to_bottom();

        // A multi-field form is edited by the key handler, not by submitting
        // the main input line.
        if self.mcp.pending_form.is_some() {
            return;
        }

        // If there's a pending elicitation, treat this input as the answer.
        if let Some(tx) = self.mcp.pending_elicitation.take() {
            self.history.push(text.to_string());
            ui_state.messages.push(codape_ui::message_list::Message {
                role: codape_ui::message_list::MessageRole::User,
                content: text.into(),
                tool_name: None,
                streaming: false,
                folded: false,
                image: None,
            });
            let answer = serde_json::json!({ "answer": text });
            let _ = tx.send(answer);
            *thinking = true;
            *phase = InteractivePhase::Thinking;
            self.persist_interactive_snapshot(ui_state);
            return;
        }

        // A `!` line is a shell command, not a prompt: it runs through the
        // shell tool and never reaches the model. Checked before the slash
        // path so `!` cannot be captured by a slash command, and after the
        // elicitation answer above, where any text is an answer.
        if text.starts_with('!') {
            self.run_bang_command(text, ui_state);
            return;
        }

        self.history.push(text.to_string());

        // Add user message
        ui_state.messages.push(codape_ui::message_list::Message {
            role: codape_ui::message_list::MessageRole::User,
            content: text.into(),
            tool_name: None,
            streaming: false,
            folded: false,
            image: None,
        });

        // Attach `@path` mentions the way `--file` does: the token becomes a
        // `--- path ---` block before the turn is built, so the model reads
        // the file instead of spending a call finding it. The transcript keeps
        // the line as typed; a path that could not be attached stays in the
        // turn text and the person is told why.
        let mut expanded = text.to_string();
        if !text.starts_with('/') {
            let expansion = crate::file_mentions::expand(text, std::path::Path::new(&self.cwd));
            if expansion.changed_anything() {
                expanded = expansion.text;
            }
            if !expansion.images.is_empty() {
                let count = expansion.images.len();
                self.session.effects.pending_images.extend(expansion.images);
                ui_state.messages.push(codape_ui::message_list::Message {
                    role: codape_ui::message_list::MessageRole::System,
                    content: match count {
                        1 => "Attached 1 image to this prompt".to_string(),
                        other => format!("Attached {other} images to this prompt"),
                    }
                    .into(),
                    tool_name: None,
                    streaming: false,
                    folded: false,
                    image: None,
                });
            }
            if !expansion.skipped.is_empty() {
                ui_state.messages.push(codape_ui::message_list::Message {
                    role: codape_ui::message_list::MessageRole::System,
                    content: format!("Not attached: {}", expansion.skipped.join("; ")).into(),
                    tool_name: None,
                    streaming: false,
                    folded: false,
                    image: None,
                });
            }
            // The pictures this prompt carries belong to it, so they are drawn
            // under the line that attached them. Read, not drained: the turn
            // still has to send the bytes.
            Self::push_attached_images(ui_state, &self.session.effects.pending_images);
        }

        if text.starts_with('/') {
            let parts: Vec<&str> = text.split_whitespace().collect();
            let cmd_name = parts[0].trim_start_matches('/');
            let args: Vec<String> = parts[1..]
                .iter()
                .map(std::string::ToString::to_string)
                .collect();

            // Record here rather than in `execute_and_display_command`: the
            // built-ins below return before reaching it, so a history that
            // only saw registry commands left out half of what people type.
            self.command_history.append(cmd_name, &args);

            // Servers can discover prompts after they connect (and push
            // `prompts/list_changed`). Pick those up before resolving anything
            // that could name one.
            if cmd_name == "mcp" || cmd_name.starts_with("mcp__") {
                self.refresh_mcp_prompt_commands();
            }

            // Built-in REPL commands that bypass the registry. With slash
            // commands disabled none of these run either: they are still slash
            // commands, and executing them anyway made the flag only hide
            // them from `/help` (the non-TUI path already skipped them).
            if !self.options.no_slash_commands {
                match cmd_name {
                    "exit" | "quit" => {
                        self.running = false;
                        return;
                    }
                    "tokens" => {
                        self.execute_and_display_command("usage", &[], ui_state);
                        return;
                    }
                    "mcp" => {
                        let result = self.run_mcp_command(&args);
                        // `add`, `remove` and `test` need the MCP client,
                        // which the synchronous registry cannot reach. This
                        // path is not async, so it hands the work to the same
                        // off-thread channel `/plugin install` uses.
                        if let Some(deferred) = result.deferred.clone() {
                            self.pending_deferred = Some(deferred);
                            self.spawn_deferred_work();
                        }
                        ui_state.messages.push(codape_ui::message_list::Message {
                            role: codape_ui::message_list::MessageRole::System,
                            content: result.output.into(),
                            tool_name: None,
                            streaming: false,
                            folded: false,
                            image: None,
                        });
                        return;
                    }
                    "effort" => {
                        self.apply_effort_command(&args, ui_state);
                        return;
                    }
                    "compact" => {
                        let msg = self.compact_context(ui_state);
                        ui_state.notifications.info(&msg);
                        ui_state.messages.push(codape_ui::message_list::Message {
                            role: codape_ui::message_list::MessageRole::System,
                            content: msg.into(),
                            tool_name: None,
                            streaming: false,
                            folded: false,
                            image: None,
                        });
                        return;
                    }
                    "model" => {
                        if let Some(model) = args.first() {
                            self.set_model(ModelId::from_alias(model));
                            self.execute_and_display_command(cmd_name, &args, ui_state);
                        } else {
                            // Bare `/model` opens the chooser. Printing the
                            // current name and stopping there was what left a
                            // session with no way to change it but to remember
                            // an id.
                            self.open_model_picker(ui_state);
                        }
                        return;
                    }
                    "vim" => {
                        let ctx = self.build_context();
                        let result = self.commands.execute("vim", &ctx, &args);
                        let toggled = self.sync_command_state("vim", &result);
                        if toggled {
                            ui_state.notifications.info(&result.output);
                        }
                        ui_state.messages.push(codape_ui::message_list::Message {
                            role: codape_ui::message_list::MessageRole::System,
                            content: result.output.into(),
                            tool_name: None,
                            streaming: false,
                            folded: false,
                            image: None,
                        });
                        return;
                    }
                    "plan" => {
                        let registry_output =
                            self.commands.execute("plan", &self.build_context(), &args);
                        let body = ui_state.plan.render_detail();
                        show_detail_overlay(ui_state, "Current Plan", body);
                        if !registry_output.output.is_empty() {
                            ui_state.messages.push(codape_ui::message_list::Message {
                                role: codape_ui::message_list::MessageRole::System,
                                content: registry_output.output.into(),
                                tool_name: None,
                                streaming: false,
                                folded: false,
                                image: None,
                            });
                        }
                        return;
                    }
                    "resume" => {
                        if *thinking || query_done_rx.is_some() {
                            let message =
                                "Finish or cancel the active turn before resuming another session.";
                            ui_state.notifications.warn(message);
                            ui_state.messages.push(codape_ui::message_list::Message {
                                role: codape_ui::message_list::MessageRole::System,
                                content: message.into(),
                                tool_name: None,
                                streaming: false,
                                folded: false,
                                image: None,
                            });
                            return;
                        }
                        // With no argument, offer the sessions rather than
                        // silently taking the newest: "resume" with nothing
                        // after it is a request to choose, and picking the
                        // latest on the person's behalf made the one case they
                        // could not see the one that decided for them. The
                        // row accepts through `act_on_list_choice`, which
                        // takes the same path `/resume <id>` does.
                        //
                        // `has_modal`, not `is_active`: the `/` completion
                        // palette for the command being typed is up by
                        // definition, and asking whether *any* overlay existed
                        // made this branch unreachable from the command line.
                        if args.is_empty() && !ui_state.overlays.has_modal() {
                            let picker = self.session_choices();
                            Self::open_list(ui_state, picker);
                            return;
                        }
                        match self.resume_tui_session(args.first().map(String::as_str), ui_state) {
                            Ok(_) => {}
                            Err(err) => {
                                ui_state.notifications.err(&err);
                                ui_state.messages.push(codape_ui::message_list::Message {
                                    role: codape_ui::message_list::MessageRole::System,
                                    content: format!("Error: {err}").into(),
                                    tool_name: None,
                                    streaming: false,
                                    folded: false,
                                    image: None,
                                });
                            }
                        }
                        return;
                    }
                    "activity" => {
                        let body = if ui_state.activity_log.is_empty() {
                            "No recent activity yet.".to_string()
                        } else {
                            ui_state.activity_log.join("\n")
                        };
                        show_detail_overlay(ui_state, "Recent Activity", body);
                        return;
                    }
                    "diff" => {
                        self.show_diff_pane(ui_state, &args);
                        return;
                    }
                    "open" => {
                        if args.is_empty() {
                            ui_state.messages.push(codape_ui::message_list::Message {
                                role: codape_ui::message_list::MessageRole::System,
                                content: "Usage: /open <path>".into(),
                                tool_name: None,
                                streaming: false,
                                folded: false,
                                image: None,
                            });
                            ui_state.notifications.warn("Usage: /open <path>");
                            return;
                        }
                        let raw_path = std::path::PathBuf::from(&args[0]);
                        let path = if raw_path.is_absolute() {
                            raw_path
                        } else {
                            std::path::Path::new(&self.cwd).join(raw_path)
                        };
                        match std::fs::read_to_string(&path) {
                            Ok(content) => {
                                // A view of its own: the diff that was open
                                // stays on the shelf behind it, one tab key
                                // away.
                                ui_state.pane_show(args[0].clone(), content, false);
                                ui_state.layout_mode =
                                    codape_ui::state::LayoutMode::HorizontalSplit {
                                        left_percent: 50,
                                    };
                                ui_state
                                    .notifications
                                    .success(format!("Opened {}", args[0]));
                                push_activity_row(ui_state, &format!("Opened {}", args[0]));
                                self.persist_interactive_snapshot(ui_state);
                            }
                            Err(err) => {
                                let detail = format!("Failed to open {}: {}", args[0], err);
                                ui_state.notifications.err(&detail);
                                show_detail_overlay(ui_state, "Failure Details", detail.clone());
                                ui_state.messages.push(codape_ui::message_list::Message {
                                    role: codape_ui::message_list::MessageRole::System,
                                    content: detail.into(),
                                    tool_name: None,
                                    streaming: false,
                                    folded: false,
                                    image: None,
                                });
                            }
                        }
                        return;
                    }
                    "keybindings" => {
                        // Reading the file again is what makes the command
                        // useful: otherwise the table it prints is only what
                        // startup saw, and a person who just edited the file
                        // would be told their edit did nothing.
                        self.reload_keybindings();
                        Self::push_system_row(ui_state, self.handle_keybindings_command());
                        return;
                    }
                    "ide" => {
                        // The same text `codape ide` prints: the editor's MCP
                        // snippet and the daemon a bridge would reach from here.
                        Self::push_system_row(ui_state, crate::ide_bridge::describe());
                        return;
                    }
                    "style" => {
                        Self::push_system_row(ui_state, self.handle_output_style_command(&args));
                        return;
                    }
                    "macro" => {
                        match self.handle_macro_command(&args) {
                            MacroCommandOutcome::Message(message) => {
                                ui_state.messages.push(codape_ui::message_list::Message {
                                    role: codape_ui::message_list::MessageRole::System,
                                    content: message.into(),
                                    tool_name: None,
                                    streaming: false,
                                    folded: false,
                                    image: None,
                                });
                            }
                            MacroCommandOutcome::Run(commands) => {
                                for command in commands {
                                    self.execute_single_command(&command, &mut *ui_state);
                                }
                            }
                        }
                        return;
                    }
                    _ => {}
                }
            }

            // Check for macro expansion first. A macro expands into slash
            // commands, so it is subject to the same switch.
            if !self.options.no_slash_commands
                && self.macro_registry.has(cmd_name)
                && let Some(commands) = self.macro_registry.get(cmd_name)
            {
                let cmds: Vec<String> = commands.to_vec();
                for macro_cmd in cmds {
                    self.execute_single_command(&macro_cmd, ui_state);
                }
                return;
            }

            // Check for pipe operator
            if text.contains('|') {
                self.execute_piped_commands(text, ui_state);
                return;
            }

            // Check for destructive command confirmation
            if let Some(cmd) = self.commands.find(cmd_name)
                && cmd.destructive
            {
                self.permissions.pending_destructive_cmd = Some((cmd_name.to_string(), args));
                ui_state
                    .overlays
                    .push(codape_ui::overlay::Overlay::Confirm {
                        message: format!(
                            "Are you sure you want to run /{}? This action may be destructive.",
                            cmd.name
                        ),
                    });
                return;
            }

            // Execute the command directly
            self.execute_and_display_command(cmd_name, &args, ui_state);

            // A prompt command (a Markdown file in `.codape/commands/`)
            // expanded into text meant to become a turn. The registry cannot
            // start one — its handlers are synchronous — so it hands the text
            // over here, where the engine is reachable. A turn already running
            // takes precedence: the expansion is queued like a typed prompt,
            // and the idle boundary picks it up when the current turn ends.
            if let Some(prompt) = self.session.effects.pending_submit_prompt.take() {
                ui_state.messages.push(codape_ui::message_list::Message {
                    role: codape_ui::message_list::MessageRole::User,
                    content: prompt.clone().into(),
                    tool_name: None,
                    streaming: false,
                    folded: false,
                    image: None,
                });
                if self.session.engine.is_some()
                    && !*thinking
                    && query_done_rx.is_none()
                    && !ui_state.overlays.is_active()
                {
                    self.mods.auto_turns = 0;
                    self.mods.prompts_this_turn = 0;
                    self.start_tui_query(
                        prompt,
                        ui_state,
                        thinking,
                        phase,
                        query_done_rx,
                        elicit_rx,
                        tui_elicit_rx,
                    );
                } else {
                    queued_prompts.push_back(prompt);
                }
            }
        } else if self.session.engine.is_some() {
            // A person submitted a prompt: the auto-turn chain starts over.
            self.mods.auto_turns = 0;
            self.mods.prompts_this_turn = 0;
            self.start_tui_query(
                expanded,
                ui_state,
                thinking,
                phase,
                query_done_rx,
                elicit_rx,
                tui_elicit_rx,
            );
        } else if *thinking || query_done_rx.is_some() {
            // A person submitted a prompt, even though it waits for the
            // running turn; it resets the loop guard when it is started.
            self.mods.auto_turns = 0;
            self.mods.prompts_this_turn = 0;
            queued_prompts.push_back(expanded);
            ui_state.messages.push(codape_ui::message_list::Message {
                role: codape_ui::message_list::MessageRole::System,
                content: "[Queued until current turn finishes]".into(),
                tool_name: None,
                streaming: false,
                folded: false,
                image: None,
            });
        } else {
            ui_state.messages.push(codape_ui::message_list::Message {
                role: codape_ui::message_list::MessageRole::Assistant,
                content: "[No engine configured]".into(),
                tool_name: None,
                streaming: false,
                folded: false,
                image: None,
            });
        }
    }

    fn start_tui_query(
        &mut self,
        prompt: String,
        ui_state: &mut codape_ui::state::UiState,
        thinking: &mut bool,
        phase: &mut InteractivePhase,
        query_done_rx: &mut Option<
            tokio::sync::oneshot::Receiver<(QueryEngine, Result<TerminalReason, String>)>,
        >,
        elicit_rx: &mut Option<tokio::sync::mpsc::Receiver<codape_tools::ElicitRequest>>,
        tui_elicit_rx: &mut Option<tokio::sync::mpsc::Receiver<TuiElicitationRequest>>,
    ) {
        ui_state.statusline.last_duration = None;
        ui_state.statusline.thinking_started = None;
        ui_state.statusline.spinner_frame = 0;
        ui_state.messages.scroll_to_bottom();
        ui_state.messages.push(codape_ui::message_list::Message {
            role: codape_ui::message_list::MessageRole::Assistant,
            content: "".into(),
            tool_name: None,
            streaming: true,
            folded: false,
            image: None,
        });

        let options = self.build_submit_options();
        let mut engine = self.session.engine.take().unwrap();
        engine.set_fallback_model(self.model.fallback_model.clone());
        // The engine moves into the task below, so the handle is what Ctrl+C
        // can reach: without it the key abandoned the result while the work
        // carried on.
        self.running_query = Some(engine.interrupt_handle());
        let (tx, rx) = tokio::sync::oneshot::channel();
        let (elicit_tx, erx) = tokio::sync::mpsc::channel(4);
        let (tui_elicit_tx, terx) = tokio::sync::mpsc::channel(1);
        engine.set_elicitation_handler(Box::new(TuiElicitationHandler::new(tui_elicit_tx)));
        if let Some(ref dispatcher) = self.agents.dispatcher {
            dispatcher.set_elicit_tx(Some(elicit_tx));
        }
        self.ui.query_start_time = Some(std::time::Instant::now());
        ui_state.plan.reset();
        ui_state.permission_bar.clear_status();
        set_plan_step(ui_state, "Planning next step");
        push_activity_row(ui_state, "Planning next step");
        self.persist_interactive_snapshot(ui_state);
        tokio::spawn(async move {
            let result = engine.submit_streaming(prompt, options).await;
            let _ = tx.send((engine, result));
        });
        *query_done_rx = Some(rx);
        *elicit_rx = Some(erx);
        *tui_elicit_rx = Some(terx);
        *thinking = true;
        *phase = InteractivePhase::Planning;
    }

    async fn respond_to_confirmation(
        &self,
        request: ConfirmationRequest,
        response: ConfirmationResponse,
        ui_state: &mut codape_ui::state::UiState,
        phase: &mut InteractivePhase,
    ) {
        if let Some(bus) = self.permissions.confirmation_bus.as_ref() {
            let _ = bus.respond(&request.id, response).await;
        }

        let args = permission_request_args(&request.arguments);
        let activity = ToolCall::summarize_activity(&request.tool_name, &args);
        let approved = matches!(
            response,
            ConfirmationResponse::Approved | ConfirmationResponse::ApproveSession
        );
        let resolution = match response {
            ConfirmationResponse::Approved => format!("approved {activity}"),
            ConfirmationResponse::ApproveSession => {
                format!("approved {activity} for the session")
            }
            ConfirmationResponse::Denied => format!("denied {activity}"),
        };

        clear_permission_overlay(ui_state);
        ui_state.permission_bar.set_resolution(approved, activity);
        push_activity_row(ui_state, &resolution);
        phase.note_tool_end();

        if approved {
            ui_state.notifications.success(&resolution);
        } else {
            ui_state.notifications.warn(&resolution);
        }
        self.persist_interactive_snapshot(ui_state);
    }

    /// Stop the running query, and close the TUI's side of it.
    ///
    /// Ctrl+C and Esc mean the same thing here — end the turn — and the two
    /// sequences had already drifted into near-duplicates that differed only in
    /// the word appended to the streaming message. Esc in the *default*
    /// (non-Vim) mode never reached either of them, so "Esc stops the run" was
    /// only true with Vim mode on.
    // `query_done_rx` is taken by reference only to keep the receiver alive;
    // the caller needs the same binding mutably for the next turn, so the
    // signature stays `&mut`.
    #[allow(clippy::needless_pass_by_ref_mut)]
    fn stop_running_query(
        &mut self,
        ui_state: &mut codape_ui::state::UiState,
        thinking: &mut bool,
        phase: &mut InteractivePhase,
        query_done_rx: &mut Option<
            tokio::sync::oneshot::Receiver<(QueryEngine, Result<TerminalReason, String>)>,
        >,
        elicit_rx: &mut Option<tokio::sync::mpsc::Receiver<codape_tools::ElicitRequest>>,
        tui_elicit_rx: &mut Option<tokio::sync::mpsc::Receiver<TuiElicitationRequest>>,
        marker: &str,
    ) {
        // Tell the engine to stop before letting go of its result: the turn is
        // abandoned *and* ended.
        if let Some(handle) = self.running_query.take() {
            handle.interrupt();
        }
        *thinking = false;
        phase.reset();
        // The engine is inside the spawned turn task. Dropping the receiver
        // here would drop the engine with it, so the next prompt would find
        // "No engine configured". Keep the receiver: the normal completion
        // branch restores the engine; a prompt typed meanwhile is queued and
        // starts once it is back.
        let _ = query_done_rx;
        *elicit_rx = None;
        *tui_elicit_rx = None;
        self.mcp.pending_elicitation = None;
        self.mcp.pending_form = None;
        clear_permission_overlay(ui_state);
        if let Some(last) = ui_state.messages.messages.iter_mut().rev().find(|msg| {
            msg.role == codape_ui::message_list::MessageRole::Assistant && msg.streaming
        }) {
            let mut msg = last.content.to_string();
            msg.push_str(marker);
            last.content = msg.into();
        }
        // Clears the streaming flag on the answer row the marker was just
        // appended to, and on the reasoning row that ended with the same
        // stream: left streaming, it keeps drawing dim, which reads as "still
        // arriving".
        finish_streamed_rows(ui_state);
        if let Some(ref dispatcher) = self.agents.dispatcher {
            dispatcher.set_elicit_tx(None);
        }
    }

    /// Execute a single command through the registry and display the result in the TUI.
    fn execute_and_display_command(
        &mut self,
        cmd_name: &str,
        args: &[String],
        ui_state: &mut codape_ui::state::UiState,
    ) {
        // `/rewind` needs the session and the checkpoint store, which the
        // registry cannot reach; it is handled here so the TUI path restores
        // files the same way the non-TUI path does.
        if cmd_name == "rewind" {
            // With no number, the command opens the same list its key does.
            // Printing the usage line was the old behaviour, and it made a
            // person read the count off the usage text and retype a number.
            if args.is_empty() {
                let picker = self.rewind_points();
                Self::open_list(ui_state, picker);
                return;
            }
            let message = args
                .first()
                .and_then(|value| value.parse::<usize>().ok())
                .map_or_else(
                    || "Usage: /rewind [<message-number>]".to_string(),
                    |n| match self.perform_rewind(n) {
                        Ok((removed, restored, removed_files)) => format!(
                            "Rewound to message {n}. {removed} messages removed. {restored} \
                             file(s) restored, {removed_files} created file(s) removed."
                        ),
                        Err(error) => error,
                    },
                );
            ui_state.messages.push(codape_ui::message_list::Message {
                role: codape_ui::message_list::MessageRole::System,
                content: message.into(),
                tool_name: None,
                streaming: false,
                folded: false,
                image: None,
            });
            return;
        }
        // A bare `/theme` and a bare `/plugin` open the list rather than
        // printing one. Both commands' no-argument forms exist to answer "what
        // is there and what am I on", which is a question a list answers
        // better than a paragraph — and the row is the way to change it.
        if args.is_empty()
            && matches!(cmd_name, "theme" | "plugin")
            && !ui_state.overlays.has_modal()
        {
            let picker = if cmd_name == "theme" {
                self.theme_choices(ui_state)
            } else {
                self.plugin_choices()
            };
            Self::open_list(ui_state, picker);
            return;
        }
        // `/settings` is the menu under its command name, plus the direct form
        // for a script or for a person who would rather type the value than
        // cycle to it: a bare name is for browsing, and forcing an argument
        // through a dialog would only make the command worse than the file.
        if cmd_name == "settings" {
            match args {
                [] => {
                    if ui_state.overlays.has_modal() {
                        return;
                    }
                    let picker = self.settings_choices();
                    ui_state.overlays.pop_palette();
                    ui_state
                        .overlays
                        .push(codape_ui::overlay::Overlay::Settings(picker));
                }
                [key] => {
                    let lines = Self::describe_settings();
                    let found = lines
                        .into_iter()
                        .find(|line| line.0 == *key)
                        .map(|line| line.1);
                    match found {
                        Some(value) => ui_state.notifications.info(format!("{key}: {value}")),
                        None => ui_state
                            .notifications
                            .warn(format!("No setting named {key}.")),
                    }
                }
                [key, rest @ ..] => {
                    self.set_setting_value(key, &rest.join(" "), ui_state);
                }
            }
            return;
        }
        let ctx = self.build_context();
        let result = self.commands.execute(cmd_name, &ctx, args);
        self.sync_command_state(cmd_name, &result);
        if cmd_name == "theme"
            && result.state_changed
            && let Some(theme_name) = args.first()
        {
            if self.apply_tui_theme(ui_state, theme_name) {
                ui_state
                    .notifications
                    .info(format!("Theme changed to: {theme_name}"));
            } else {
                // The command accepted the name (it is installed), but
                // the file failed to parse or register. The settings file
                // already holds the name; say the theme is not live.
                ui_state
                    .notifications
                    .warn(format!("Theme could not be loaded: {theme_name}"));
            }
        }

        if cmd_name == "clear" && self.commands.find("clear").is_some() {
            // Whatever the registry said about the message count, the session
            // is cleared here, and the message says that rather than echoing
            // how empty it already was.
            let message = self.perform_session_clear();
            self.clear_tui_session(ui_state, message);
            return;
        }

        let output = self.with_backfill_report(cmd_name, &result.output);
        ui_state.messages.push(codape_ui::message_list::Message {
            role: if result.scrollable {
                codape_ui::message_list::MessageRole::Assistant
            } else {
                codape_ui::message_list::MessageRole::System
            },
            content: output.into(),
            tool_name: None,
            streaming: false,
            folded: false,
            image: None,
        });
    }

    /// Carry out queued work in the TUI and put its report on screen.
    ///
    /// The install runs in a task: cloning a repository or downloading an
    /// archive must not freeze the frame that is drawing the spinner. The
    /// result arrives through the same channel a `!` command uses.
    fn spawn_deferred_work(&mut self) {
        let Some(deferred) = self.pending_deferred.take() else {
            return;
        };
        let cwd = self.cwd.clone();
        let tx = self.shell_results.tx.clone();
        // `/hooks test` needs the installed executor, which the task cannot
        // borrow from the loop. Both are captured now, before the spawn.
        let hook_executor = self
            .session
            .engine
            .as_ref()
            .map(codape_core::QueryEngine::hook_executor);
        let session_id = self
            .session
            .engine
            .as_ref()
            .map_or_else(String::new, |engine| {
                engine.session().session_id.to_string()
            });
        tokio::spawn(async move {
            // The report goes back through the shell-result channel, which
            // every off-thread command already uses; a closed receiver means
            // the TUI is gone and there is nobody left to tell.
            let (command, output) = match deferred {
                codape_commands::CommandDeferred::PluginInstall { source } => (
                    format!("/plugin install {source}"),
                    Self::install_plugin_from(&cwd, &source).await,
                ),
                codape_commands::CommandDeferred::McpAdd {
                    name,
                    target,
                    remote,
                } => (
                    format!("/mcp add {name}"),
                    Self::mcp_add(&cwd, &name, &target, remote),
                ),
                codape_commands::CommandDeferred::McpRemove { name } => {
                    (format!("/mcp remove {name}"), Self::mcp_remove(&cwd, &name))
                }
                codape_commands::CommandDeferred::McpTest { name } => (
                    format!("/mcp test {name}"),
                    Self::mcp_test(&cwd, &name).await,
                ),
                codape_commands::CommandDeferred::HookFire { event } => {
                    // The engine cannot move into this task, but the executor
                    // it holds is an `Arc`.
                    match hook_executor {
                        Some(executor) => (
                            format!("/hooks test {event}"),
                            Self::fire_hook_for_test(executor, &event, &session_id).await,
                        ),
                        None => (
                            format!("/hooks test {event}"),
                            format!("No session engine, so the '{event}' hook cannot be fired."),
                        ),
                    }
                }
                // Both reach the network, so they run in this task rather
                // than on the loop that draws the frame.
                codape_commands::CommandDeferred::Upgrade => {
                    ("/upgrade".to_string(), Self::upgrade().await)
                }
                codape_commands::CommandDeferred::ReleaseNotes => {
                    ("/release-notes".to_string(), Self::release_notes().await)
                }
            };
            let _ = tx.send(ShellCommandResult {
                command,
                output,
                is_error: false,
            });
        });
    }

    /// Clear the session and say what happened.
    ///
    /// One implementation for every entry point, because `/clear` that reports
    /// success and leaves the conversation in place is worse than no `/clear`
    /// at all — and the interactive, headless, and scripted paths had drifted
    /// into exactly that: only the interactive one cleared anything.
    fn perform_session_clear(&mut self) -> String {
        let removed = self
            .session
            .engine
            .as_ref()
            .map_or(0, |engine| engine.session().messages.len());

        if let Some(ref mut engine) = self.session.engine {
            let mut session = engine.session().clone();
            session.messages.clear();
            engine.set_session(session);
        }
        self.history.clear();
        self.session.effects = SessionEffects::default();
        // The todo list belongs to the conversation it was written for. A
        // cleared session that kept the old rows would show a plan nothing in
        // the transcript refers to.
        if let Some(dispatcher) = self.agents.dispatcher.as_deref() {
            dispatcher.todo_store().clear();
        }

        if removed == 0 {
            "Session cleared. (There was nothing in it.)".to_string()
        } else {
            format!("Session cleared. ({removed} message(s) removed)")
        }
    }

    fn clear_tui_session(&mut self, ui_state: &mut codape_ui::state::UiState, message: String) {
        let prior_session_id = self.current_session_id();
        self.history.clear();
        ui_state.messages = codape_ui::message_list::MessageView::new(1000);
        ui_state.overlays.clear();
        ui_state.notifications.dismiss_all();
        ui_state.input = codape_ui::input::InputBuffer::new();
        ui_state.plan.reset();
        ui_state.todos.clear();
        ui_state.activity_log.clear();
        ui_state.permission_bar.clear_status();
        clear_permission_overlay(ui_state);
        ui_state.statusline.last_duration = None;
        ui_state.statusline.thinking = false;
        ui_state.statusline.thinking_label = None;
        ui_state.messages.push(codape_ui::message_list::Message {
            role: codape_ui::message_list::MessageRole::System,
            content: message.into(),
            tool_name: None,
            streaming: false,
            folded: false,
            image: None,
        });
        self.clear_interactive_snapshot(prior_session_id.as_deref());
    }

    /// Execute piped commands: split on `|`, run sequentially, pass output as pipe_input.
    fn execute_piped_commands(&mut self, text: &str, ui_state: &mut codape_ui::state::UiState) {
        let segments: Vec<&str> = text.trim_start_matches('/').split('|').collect();
        let mut pipe_input: Option<String> = None;
        let mut outputs = Vec::new();

        for segment in &segments {
            let segment = segment.trim();
            if segment.is_empty() {
                continue;
            }
            let parts: Vec<&str> = segment.split_whitespace().collect();
            // Every segment but the first still carries its slash: the whole
            // line was trimmed once, not per segment, so `/version | /env`
            // splits into "/version" and "/env".
            let cmd_name = parts[0].trim_start_matches('/');
            let args: Vec<String> = parts[1..]
                .iter()
                .map(std::string::ToString::to_string)
                .collect();

            self.command_history.append(cmd_name, &args);

            let mut ctx = self.build_context();
            ctx.pipe_input = pipe_input;

            let result = self.commands.execute(cmd_name, &ctx, &args);
            self.sync_command_state(cmd_name, &result);
            outputs.push(result.output.clone());
            pipe_input = Some(result.output);
        }

        let combined = outputs.join("\n---\n");
        ui_state.messages.push(codape_ui::message_list::Message {
            role: codape_ui::message_list::MessageRole::Assistant,
            content: combined.into(),
            tool_name: None,
            streaming: false,
            folded: false,
            image: None,
        });
    }

    /// Execute a single command string (from macro expansion) in the TUI.
    fn execute_single_command(&mut self, cmd_str: &str, ui_state: &mut codape_ui::state::UiState) {
        let trimmed = cmd_str.trim();
        if trimmed.starts_with('/') {
            let parts: Vec<&str> = trimmed.split_whitespace().collect();
            let cmd_name = parts[0].trim_start_matches('/');
            let args: Vec<String> = parts[1..]
                .iter()
                .map(std::string::ToString::to_string)
                .collect();
            self.command_history.append(cmd_name, &args);
            if cmd_name.starts_with("mcp__") {
                self.refresh_mcp_prompt_commands();
            }
            let ctx = self.build_context();
            let result = self.commands.execute(cmd_name, &ctx, &args);
            self.sync_command_state(cmd_name, &result);
            ui_state.messages.push(codape_ui::message_list::Message {
                role: if result.scrollable {
                    codape_ui::message_list::MessageRole::Assistant
                } else {
                    codape_ui::message_list::MessageRole::System
                },
                content: result.output.into(),
                tool_name: None,
                streaming: false,
                folded: false,
                image: None,
            });
        } else {
            // Non-command string: treat as a user message
            ui_state.messages.push(codape_ui::message_list::Message {
                role: codape_ui::message_list::MessageRole::System,
                content: format!("[Macro] {trimmed}").into(),
                tool_name: None,
                streaming: false,
                folded: false,
                image: None,
            });
        }
    }

    /// Apply `/rewind <n>`: truncate the conversation and undo the file edits
    /// the removed tool calls made.
    ///
    /// `n` is how many messages to keep, so `n == message_count` is a no-op
    /// rather than an error — the registry's `/rewind` has always said so, and
    /// the rewind list offers the newest message as its first row, which is
    /// exactly that number. Rejecting it made the row the highlight starts on
    /// fail every time.
    ///
    /// Returns `(messages_removed, files_restored, created_files_removed)`.
    fn perform_rewind(&mut self, n: usize) -> Result<(usize, usize, usize), String> {
        let Some(engine) = self.session.engine.as_mut() else {
            return Err("No engine configured.".to_string());
        };
        let mut session = engine.session().clone();
        if n > session.messages.len() {
            return Err(format!(
                "Message {n} not found. Session has {} messages.",
                session.messages.len()
            ));
        }
        let removed = session.messages.len() - n;
        // The tool calls this rewind undoes, by id: the checkpoint store can
        // then restore the files those calls wrote.
        let undone_call_ids: std::collections::HashSet<String> = session
            .messages
            .iter()
            .skip(n)
            .filter_map(|message| match &message.content {
                codape_core::types::MessageContent::ToolCall(call) => Some(call.id.clone()),
                codape_core::types::MessageContent::ToolResult(result) => {
                    Some(result.tool_call_id.clone())
                }
                _ => None,
            })
            .collect();
        session.messages.truncate(n);
        engine.set_session(session);
        // Only a rewind that removed something touches the prompt history. A
        // no-op rewind (`n == message_count`) must not: history holds one entry
        // per prompt, not per message, so truncating it by a message count
        // would cut prompts the rewrite never asked to remove.
        if removed > 0 {
            self.history.truncate(n);
        }

        let (restored, removed_files) = self.checkpoint_store.as_ref().map_or((0, 0), |store| {
            let report = store.restore(&undone_call_ids);
            (report.restored.len(), report.removed.len())
        });
        Ok((removed, restored, removed_files))
    }

    /// Run one command line outside the TUI.
    ///
    /// Unlike the interactive path, this does not stop to confirm a command
    /// marked `destructive`: there is nobody to ask. An interactive session
    /// asks first (the `Confirm` overlay before running the command); a
    /// headless run carries out what it was told to, which is what running it
    /// without a person present means.
    async fn execute_command(
        &mut self,
        line: &str,
        stdout: &mut (impl Write + Send),
    ) -> std::io::Result<()> {
        // Check for pipe operator
        if line.contains('|') {
            let result = self.execute_piped_commands_non_tui(line, stdout);
            // A pipe may end in `/init` or `/plugin install`; the drain is
            // async and the piped helper is not, so it happens here.
            if let Some(report) = self.drain_pending_deferred().await {
                writeln!(stdout, "\n{report}")?;
            }
            self.drain_pending_setup_hook().await;
            return result;
        }

        let parts: Vec<&str> = line.split_whitespace().collect();
        let cmd_name = parts[0].trim_start_matches('/');
        let args: Vec<String> = parts[1..]
            .iter()
            .map(std::string::ToString::to_string)
            .collect();

        // Record before dispatch: the built-in arms below return early, and a
        // history that only recorded registry commands was missing them.
        self.command_history.append(cmd_name, &args);

        // Pick up prompts discovered after the manager was attached (a fresh
        // connection or a `prompts/list_changed` notification).
        if cmd_name == "mcp" || cmd_name.starts_with("mcp__") {
            self.refresh_mcp_prompt_commands();
        }

        // Check for macro expansion. A macro expands into slash commands, so
        // it follows the same switch as the built-ins below.
        if !self.options.no_slash_commands
            && self.macro_registry.has(cmd_name)
            && let Some(commands) = self.macro_registry.get(cmd_name)
        {
            let cmds: Vec<String> = commands.to_vec();
            for macro_cmd in cmds {
                // The full entry path, so a macro segment can be a
                // built-in or a pipe, not only a registry command.
                Box::pin(self.execute_command(&macro_cmd, &mut *stdout)).await?;
            }
            return Ok(());
        }

        // Built-in REPL commands that don't go through registry.
        //
        // A session with slash commands turned off has none of these either:
        // the built-ins are still slash commands, and running one anyway made
        // `--no-slash-commands` a setting that only hid them from /help.
        if !self.options.no_slash_commands {
            match cmd_name {
                "exit" | "quit" => {
                    self.running = false;
                    writeln!(stdout, "Exiting...")?;
                    return Ok(());
                }
                "help" => {
                    self.show_help(stdout)?;
                    return Ok(());
                }
                "mcp" => {
                    let mut result = self.run_mcp_command(&args);
                    // The registry cannot reach `codape-mcp`, so `add`,
                    // `remove` and `test` arrive as deferred work. This arm
                    // intercepts `/mcp` before the generic drain, so the work
                    // has to be carried out here or its report is lost.
                    if let Some(deferred) = result.deferred.clone() {
                        self.pending_deferred = Some(deferred);
                    }
                    if let Some(report) = self.drain_pending_deferred().await {
                        result.output.push('\n');
                        result.output.push_str(&report);
                    }
                    writeln!(stdout, "{}", result.output)?;
                    return Ok(());
                }
                "cancel" => {
                    self.cancel_background_tasks();
                    writeln!(stdout, "All background tasks cancelled.")?;
                    return Ok(());
                }
                "compact" => {
                    let msg = self.compact_context_non_tui();
                    writeln!(stdout, "{msg}")?;
                    return Ok(());
                }
                "agent-summary" => {
                    let msg = self.spawn_background_feature_by_kind(
                        BackgroundFeatureKind::AgentSummary,
                        "Summarize what the agent has done recently.".into(),
                    );
                    writeln!(stdout, "{msg}")?;
                    return Ok(());
                }
                "magic-docs" => {
                    let msg = self.spawn_background_feature_by_kind(
                        BackgroundFeatureKind::MagicDocs,
                        "Generate documentation for the current codebase.".into(),
                    );
                    writeln!(stdout, "{msg}")?;
                    return Ok(());
                }
                "generate-readme" => {
                    let msg = self.spawn_background_feature_by_kind(
                        BackgroundFeatureKind::ReadmeGeneration,
                        "Generate a README for the current project.".into(),
                    );
                    writeln!(stdout, "{msg}")?;
                    return Ok(());
                }
                "away-summary" => {
                    let msg = self.spawn_background_feature_by_kind(
                        BackgroundFeatureKind::AwaySummary,
                        "Summarize what happened while the user was away.".into(),
                    );
                    writeln!(stdout, "{msg}")?;
                    return Ok(());
                }
                "codebase-overview" => {
                    let msg = self.spawn_background_feature_by_kind(
                        BackgroundFeatureKind::CodebaseOverview,
                        "Generate a high-level overview of the codebase.".into(),
                    );
                    writeln!(stdout, "{msg}")?;
                    return Ok(());
                }
                "update-memory" => {
                    let msg = self.spawn_memory_update_task();
                    writeln!(stdout, "{msg}")?;
                    return Ok(());
                }
                "extract-memories" => {
                    let msg = self.spawn_memory_extraction_task();
                    writeln!(stdout, "{msg}")?;
                    return Ok(());
                }
                "agent-generation" => {
                    let description = args.join(" ");
                    if description.is_empty() {
                        writeln!(stdout, "Usage: /agent-generation <description>")?;
                    } else {
                        let msg = self.run_agent_generation(&description).await;
                        writeln!(stdout, "{msg}")?;
                    }
                    return Ok(());
                }
                "auto-dream" => {
                    let msg = self.handle_auto_dream_command(&args);
                    writeln!(stdout, "{msg}")?;
                    return Ok(());
                }
                "team-memory" => {
                    let msg = self.handle_team_memory_command(&args);
                    writeln!(stdout, "{msg}")?;
                    return Ok(());
                }
                "workspace" => {
                    let msg = self.handle_workspace_command(&args);
                    writeln!(stdout, "{msg}")?;
                    return Ok(());
                }
                "recover" => {
                    let msg = self.handle_recover_command();
                    writeln!(stdout, "{msg}")?;
                    return Ok(());
                }
                "trust" => {
                    let msg = self.handle_trust_command(&args);
                    writeln!(stdout, "{msg}")?;
                    return Ok(());
                }
                "update-check" => {
                    let msg = self.handle_update_check_command().await;
                    writeln!(stdout, "{msg}")?;
                    return Ok(());
                }
                "feedback" => {
                    let msg = self.handle_feedback_command(&args).await;
                    writeln!(stdout, "{msg}")?;
                    return Ok(());
                }
                "teleport" => {
                    let msg = self.handle_teleport_command(&args).await;
                    writeln!(stdout, "{msg}")?;
                    return Ok(());
                }
                "agents" => {
                    let msg = self.handle_agents_command(&args).await;
                    writeln!(stdout, "{msg}")?;
                    return Ok(());
                }
                "clear" => {
                    let message = self.perform_session_clear();
                    writeln!(stdout, "{message}")?;
                    return Ok(());
                }
                "resume" => {
                    // Same resolution as the TUI: exact id, unique fragment,
                    // ambiguous (list candidates), or none.
                    let session_id =
                        match self.resolve_resume_session_id(args.first().map(String::as_str)) {
                            Ok(session_id) => session_id,
                            Err(message) => {
                                writeln!(stdout, "{message}")?;
                                return Ok(());
                            }
                        };
                    if session_id.is_empty() {
                        writeln!(stdout, "No previous sessions found.")?;
                    } else {
                        match self.load_session_state(&session_id, true) {
                            Ok((messages, _)) => {
                                writeln!(
                                    stdout,
                                    "Resumed session: {session_id} ({} messages)",
                                    messages.len()
                                )?;
                            }
                            Err(e) => {
                                writeln!(stdout, "Failed to resume session: {e}")?;
                            }
                        }
                    }
                    return Ok(());
                }
                "rename" => {
                    if args.is_empty() {
                        writeln!(stdout, "Usage: /rename <new-title>")?;
                    } else {
                        let new_title = args.join(" ");
                        if let Some(ref mut engine) = self.session.engine {
                            let mut session = engine.session().clone();
                            session.title = Some(new_title.clone());
                            engine.set_session(session);
                        }
                        writeln!(stdout, "Session renamed to: '{new_title}'")?;
                    }
                    return Ok(());
                }
                "rewind" => {
                    if args.is_empty() {
                        writeln!(stdout, "Usage: /rewind <message-number>")?;
                    } else {
                        match args[0].parse::<usize>() {
                            Ok(n) => match self.perform_rewind(n) {
                                Ok((removed, restored, removed_files)) => writeln!(
                                    stdout,
                                    "Rewound to message {n}. {removed} messages removed. \
                                     {restored} file(s) restored, {removed_files} \
                                     created file(s) removed."
                                )?,
                                Err(error) => writeln!(stdout, "{error}")?,
                            },
                            Err(_) => {
                                writeln!(stdout, "Invalid message number.")?;
                            }
                        }
                    }
                    return Ok(());
                }
                "model" => {
                    if args.is_empty() {
                        writeln!(stdout, "Current model: {}", self.model.current.0)?;
                        writeln!(
                            stdout,
                            "Usage: /model <opus|sonnet|haiku|opus-4|sonnet-4|haiku-4|id>"
                        )?;
                    } else {
                        let model = ModelId::from_alias(&args[0]);
                        self.set_model(model.clone());
                        writeln!(stdout, "Model switched to: {}", model.0)?;
                    }
                    return Ok(());
                }
                "effort" => {
                    match args.first().map(|arg| arg.to_lowercase()) {
                        None => {
                            let current = self
                                .model
                                .reasoning_effort
                                .map_or("off", |effort| effort.as_str());
                            writeln!(stdout, "Reasoning effort: {current}")?;
                        }
                        Some(level) if level == "off" || level == "none" => {
                            self.apply_reasoning_effort(None);
                            writeln!(stdout, "Reasoning effort: off")?;
                        }
                        Some(level)
                            if codape_core::api_client::ReasoningEffort::parse(&level)
                                .is_some() =>
                        {
                            self.apply_reasoning_effort(Some(&level));
                            writeln!(stdout, "Reasoning effort: {level}")?;
                        }
                        Some(level) => {
                            writeln!(
                                stdout,
                                "Unknown effort '{level}': expected off, low, medium, high, \
                                 xhigh or max"
                            )?;
                        }
                    }
                    return Ok(());
                }
                "permissions" => {
                    if args.is_empty() {
                        let mode = if let Some(ref engine) = self.session.engine {
                            engine
                                .permission_checker()
                                .lock()
                                .map(|c| c.mode())
                                .unwrap_or_default()
                        } else {
                            self.permissions.mode.unwrap_or_default()
                        };
                        writeln!(stdout, "Current permission mode: {mode:?}")?;
                    } else {
                        let mode = match args[0].to_lowercase().as_str() {
                            "default" => PermissionMode::Default,
                            "acceptedits" | "accept_edits" => PermissionMode::AcceptEdits,
                            "bypasspermissions" | "bypass" | "bypass_permissions" => {
                                PermissionMode::BypassPermissions
                            }
                            "dontask" | "dont_ask" => PermissionMode::DontAsk,
                            "plan" | "planmode" | "plan_mode" => PermissionMode::Plan,
                            "auto" => PermissionMode::Auto,
                            _ => {
                                writeln!(
                                    stdout,
                                    "Unknown mode: {}. Available: default, acceptedits, bypasspermissions, dontask, plan, auto",
                                    args[0]
                                )?;
                                return Ok(());
                            }
                        };
                        if let Some(ref engine) = self.session.engine
                            && let Ok(mut checker) = engine.permission_checker().lock()
                        {
                            checker.set_mode(mode);
                        }
                        self.permissions.mode = Some(mode);
                        writeln!(stdout, "Permission mode set to: {mode:?}")?;
                    }
                    return Ok(());
                }
                "break-cache" => {
                    if let Some(ref mut engine) = self.session.engine {
                        let mut session = engine.session().clone();
                        let previous = session.usage.cache_read_tokens;
                        session.usage.cache_read_tokens = 0;
                        session.usage.cache_creation_tokens = 0;
                        engine.set_session(session);
                        writeln!(
                            stdout,
                            "Prompt cache cleared. Previous cache: {previous} tokens"
                        )?;
                    } else {
                        writeln!(stdout, "No engine configured.")?;
                    }
                    return Ok(());
                }
                "ide" => {
                    // Same text as the TUI arm: the snippet plus the daemon a
                    // bridge would reach from here.
                    writeln!(stdout, "{}", crate::ide_bridge::describe())?;
                    return Ok(());
                }
                "style" => {
                    let message = self.handle_output_style_command(&args);
                    writeln!(stdout, "{message}")?;
                    return Ok(());
                }
                "keybindings" => {
                    // Same reason as the TUI arm: print what the session would
                    // do after the file as it is now, not as it was at startup.
                    self.reload_keybindings();
                    let message = self.handle_keybindings_command();
                    writeln!(stdout, "{message}")?;
                    return Ok(());
                }
                "macro" => {
                    match self.handle_macro_command(&args) {
                        MacroCommandOutcome::Message(message) => {
                            writeln!(stdout, "{message}")?;
                        }
                        MacroCommandOutcome::Run(commands) => {
                            for command in commands {
                                // A macro expands into the same entry path;
                                // box the future rather than duplicating it.
                                Box::pin(self.execute_command(&command, &mut *stdout)).await?;
                            }
                        }
                    }
                    return Ok(());
                }
                _ => {}
            }
        }

        let ctx = self.build_context();
        let result = self.commands.execute(cmd_name, &ctx, &args);
        self.sync_command_state(cmd_name, &result);
        let mut output = self.with_backfill_report(cmd_name, &result.output);
        // The registry dispatch is synchronous; carry out anything it queued
        // now, while this async entry point owns the manager and the runtime.
        if let Some(report) = self.drain_pending_deferred().await {
            output.push('\n');
            output.push_str(&report);
        }
        writeln!(stdout, "{output}")?;
        // The same drain point for the hook `/init` queued.
        self.drain_pending_setup_hook().await;
        Ok(())
    }

    fn show_help(&self, stdout: &mut impl Write) -> std::io::Result<()> {
        writeln!(stdout, "Available commands:")?;
        for cmd in self.commands.list() {
            writeln!(stdout, "  /{:<20} {}", cmd.name, cmd.description)?;
        }
        Ok(())
    }

    /// Execute piped commands in non-TUI mode.
    fn execute_piped_commands_non_tui(
        &mut self,
        line: &str,
        stdout: &mut impl Write,
    ) -> std::io::Result<()> {
        let segments: Vec<&str> = line.trim_start_matches('/').split('|').collect();
        let mut pipe_input: Option<String> = None;
        let mut written_any = false;

        for segment in &segments {
            let segment = segment.trim();
            if segment.is_empty() {
                continue;
            }
            let parts: Vec<&str> = segment.split_whitespace().collect();
            // Every segment but the first arrives with its slash still on:
            // `/diff | /env` splits into "/diff" and "/env", and the name is
            // what the registry is asked for.
            let cmd_name = parts[0].trim_start_matches('/');
            let args: Vec<String> = parts[1..]
                .iter()
                .map(std::string::ToString::to_string)
                .collect();

            self.command_history.append(cmd_name, &args);
            if cmd_name == "mcp" || cmd_name.starts_with("mcp__") {
                self.refresh_mcp_prompt_commands();
            }

            let mut ctx = self.build_context();
            ctx.pipe_input = pipe_input.take();

            let result = self.commands.execute(cmd_name, &ctx, &args);
            self.sync_command_state(cmd_name, &result);
            let output = self.with_backfill_report(cmd_name, &result.output);

            // A separator between segments: in a transcript, two commands'
            // output running together reads as one.
            if written_any {
                writeln!(stdout, "---")?;
            }
            writeln!(stdout, "{output}")?;
            written_any = true;
            pipe_input = Some(output);
        }
        Ok(())
    }

    /// `/style [name]` — list or apply an output style.
    ///
    /// The style's text goes into its own `output_style_text` slot and is
    /// joined with the other append sources at submit time, so applying one
    /// adds to the base prompt without erasing a `--append-system-prompt` or
    /// the headless operating note.
    /// Values may be a string or an object with `prompt`/`content`/`text`.
    /// A plugin style is consulted first; the built-ins in
    /// [`crate::output_styles`] are the fallback, which is what makes `/style`
    /// useful on an install with no plugins at all.
    fn handle_output_style_command(&mut self, args: &[String]) -> String {
        self.handle_output_style_command_at(args, &Self::user_settings_path())
    }

    /// `/style` against a given settings file. The seam exists so a test can
    /// apply a style without writing the real config home.
    fn handle_output_style_command_at(
        &mut self,
        args: &[String],
        settings_path: &std::path::Path,
    ) -> String {
        let plugin_names: Vec<String> = self
            .plugins
            .output_styles
            .iter()
            .map(|(name, _)| name.clone())
            .collect();
        if args.is_empty() {
            let names = crate::output_styles::available_names(&plugin_names);
            return format!(
                "Output styles: {}\nUse /style <name> to apply one. \
                 (Built-in: default, explanatory, learning.)",
                names.join(", ")
            );
        }
        let name = args[0].as_str();
        // A style name a plugin publishes is its own name; a built-in stores
        // the canonical spelling, so a person typing `/style EXPLANATORY`
        // persists `explanatory` and the next start resolves the same text.
        let canonical = if self.plugins.output_styles.iter().any(|(s, _)| s == name) {
            name.to_string()
        } else if let Some(style) = crate::output_styles::built_in(name) {
            style.name.to_string()
        } else {
            let names = crate::output_styles::available_names(&plugin_names);
            return format!(
                "No output style named '{name}'. Available: {}",
                names.join(", ")
            );
        };
        // A plugin style of this name can exist with no prompt text, which is
        // the one case where the name resolves and the style still cannot be
        // applied. Reported as itself rather than as "no such style".
        let Some(prompt) = self.output_style_prompt(&canonical) else {
            return format!("Output style '{canonical}' has no prompt text.");
        };
        self.session.effects.output_style_text = Some(prompt);
        let persisted = Self::persist_output_style_at(&canonical, settings_path);
        let built_in = crate::output_styles::built_in(&canonical).is_some();
        format!(
            "Output style '{canonical}' applied to the system prompt.{}{persisted}",
            if built_in { " (built-in)" } else { "" }
        )
    }

    /// What `/macro` asks the REPL to do.
    ///
    /// Defining and listing are pure bookkeeping; running expands into the
    /// normal command path, which has to happen in the caller because it
    /// needs the session (TUI state or an output stream).
    fn handle_macro_command(&mut self, args: &[String]) -> MacroCommandOutcome {
        const USAGE: &str = "Usage: /macro <list | define <name> <command[; command…]> | run <name> | delete <name>>";
        match args.first().map(String::as_str) {
            None | Some("list") => {
                let names = self.macro_registry.list();
                if names.is_empty() {
                    MacroCommandOutcome::Message(
                        "No macros defined. Use /macro define <name> <command>.".into(),
                    )
                } else {
                    let mut output = String::from("Macros:");
                    for name in names {
                        output.push_str("\n  ");
                        output.push_str(&name);
                    }
                    MacroCommandOutcome::Message(output)
                }
            }
            Some("define") => {
                if args.len() < 3 {
                    return MacroCommandOutcome::Message(USAGE.into());
                }
                let name = args[1].trim_start_matches('/');
                if name.is_empty() {
                    return MacroCommandOutcome::Message("A macro needs a name.".into());
                }
                let body = args[2..].join(" ");
                let commands: Vec<String> = body
                    .split(';')
                    .map(str::trim)
                    .filter(|command| !command.is_empty())
                    .map(str::to_string)
                    .collect();
                if commands.is_empty() {
                    return MacroCommandOutcome::Message(USAGE.into());
                }
                let count = commands.len();
                self.macro_registry.define(name, commands);
                MacroCommandOutcome::Message(format!(
                    "Defined macro '{name}' with {count} command(s). Run it with /{name} or /macro run {name}."
                ))
            }
            Some("delete") => {
                let Some(name) = args.get(1) else {
                    return MacroCommandOutcome::Message(USAGE.into());
                };
                if self.macro_registry.delete(name.trim_start_matches('/')) {
                    MacroCommandOutcome::Message(format!("Deleted macro '{name}'."))
                } else {
                    MacroCommandOutcome::Message(format!("No macro named '{name}'."))
                }
            }
            Some("run") => {
                let Some(name) = args.get(1) else {
                    return MacroCommandOutcome::Message(USAGE.into());
                };
                self.macro_registry
                    .get(name.trim_start_matches('/'))
                    .map_or_else(
                        || MacroCommandOutcome::Message(format!("No macro named '{name}'.")),
                        |commands| MacroCommandOutcome::Run(commands.to_vec()),
                    )
            }
            Some(other) => MacroCommandOutcome::Message(format!(
                "Unknown /macro subcommand '{other}'.\n{USAGE}"
            )),
        }
    }

    fn handle_auto_dream_command(&mut self, args: &[String]) -> String {
        let Some(dream) = &self.memory.auto_dream else {
            return "Auto-dream is not initialized.".into();
        };

        if args.is_empty() {
            return "Usage: /auto-dream <enable|disable|status>".into();
        }

        match args[0].as_str() {
            "enable" => {
                let mut config = dream.config.clone();
                config.enabled = true;
                if args.len() >= 2
                    && let Ok(n) = args[1].parse::<usize>()
                {
                    config.session_threshold = n;
                }
                if args.len() >= 3
                    && let Ok(n) = args[2].parse::<i64>()
                {
                    config.time_threshold_hours = n;
                }
                // Record a session to trigger immediate check if threshold is 1
                let _ = dream.record_session();

                // Spawn the watcher if API client is available
                if let Some(api) = &self.session.api_client {
                    let dream = dream.clone();
                    let api = api.clone_box();
                    let model = self.model.current.clone();
                    let _memory_dir = dream.memory_dir.clone();
                    let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel();
                    self.memory.dream_shutdown = Some(shutdown_tx);

                    tokio::spawn(async move {
                        let (tx, mut rx) = tokio::sync::mpsc::channel(10);
                        let watcher_handle = tokio::spawn(async move {
                            // Collect recent session summaries as context
                            let recent_sessions: Vec<String> = Vec::new();
                            dream
                                .spawn_watcher_with_model(
                                    tx,
                                    std::time::Duration::from_secs(30),
                                    shutdown_rx,
                                    api.as_ref(),
                                    &model,
                                    recent_sessions,
                                )
                                .await;
                        });

                        // Forward dream results to memory dir
                        while let Some(session) = rx.recv().await {
                            tracing::info!(
                                "Auto-dream completed: analyzed {} sessions",
                                session.sessions_analyzed
                            );
                            // Dream artifacts are already written by complete_dream
                            let _ = session;
                        }
                        let _ = watcher_handle.await;
                    });

                    format!(
                        "Auto-dream enabled (threshold: {} sessions or {}h)",
                        config.session_threshold, config.time_threshold_hours
                    )
                } else {
                    "Auto-dream requires an API client and memory store.".into()
                }
            }
            "disable" => self.memory.dream_shutdown.take().map_or_else(
                || "Auto-dream is not running.".into(),
                |tx| {
                    let _ = tx.send(());
                    "Auto-dream disabled.".into()
                },
            ),
            "status" => {
                let config = &dream.config;
                let running = self.memory.dream_shutdown.is_some();
                let threshold = dream.check_threshold();
                let threshold_msg = match threshold {
                    DreamCheckResult::ShouldDream {
                        sessions_since_last,
                        hours_since_last,
                    } => format!(
                        "thresholds met: {sessions_since_last} sessions, {hours_since_last}h since last dream"
                    ),
                    DreamCheckResult::NotReady => "thresholds not yet met".into(),
                    DreamCheckResult::InProgress => "dream in progress".into(),
                };
                format!(
                    "Auto-dream: {} | config: {} sessions or {}h | {threshold_msg}",
                    if running { "running" } else { "stopped" },
                    config.session_threshold,
                    config.time_threshold_hours,
                )
            }
            _ => "Usage: /auto-dream <enable|disable|status>".into(),
        }
    }

    /// Handle /team-memory command.
    fn handle_team_memory_command(&self, args: &[String]) -> String {
        let Some(svc) = &self.memory.team_sync else {
            return "Team memory sync is not initialized.".into();
        };

        if args.is_empty() {
            return "Usage: /team-memory <upsert|read|list|delete|sync> [args...]".into();
        }

        match args[0].as_str() {
            "upsert" => {
                if args.len() < 3 {
                    return "Usage: /team-memory upsert <topic> <content>".into();
                }
                let topic = &args[1];
                let content = args[2..].join(" ");
                match svc.upsert(topic, &content) {
                    Ok(entry) => format!(
                        "Team memory upserted: '{}' (checksum: {})",
                        entry.topic,
                        entry.checksum.to_hex()
                    ),
                    Err(e) => format!("Failed to upsert team memory: {e}"),
                }
            }
            "read" => {
                if args.len() < 2 {
                    return "Usage: /team-memory read <topic>".into();
                }
                match svc.read(&args[1]) {
                    Ok(Some(entry)) => format!("[{}]\n{}", entry.topic, entry.content),
                    Ok(None) => "No entry found.".into(),
                    Err(e) => format!("Failed to read team memory: {e}"),
                }
            }
            "list" => match svc.list() {
                Ok(entries) if entries.is_empty() => "No team memories.".into(),
                Ok(entries) => entries
                    .iter()
                    .map(|e| {
                        format!(
                            "- {} (updated: {})",
                            e.topic,
                            e.updated_at.format("%Y-%m-%d %H:%M")
                        )
                    })
                    .collect::<Vec<_>>()
                    .join("\n"),
                Err(e) => format!("Failed to list team memories: {e}"),
            },
            "delete" => {
                if args.len() < 2 {
                    return "Usage: /team-memory delete <topic>".into();
                }
                match svc.delete(&args[1]) {
                    Ok(()) => "Team memory deleted.".into(),
                    Err(e) => format!("Failed to delete team memory: {e}"),
                }
            }
            "sync" => {
                // Sync via in-memory relay or HTTP transport
                // For now, show local state info
                match svc.list() {
                    Ok(entries) => {
                        format!(
                            "Local team memories: {} entries. Use /team-memory sync --remote to sync with relay.",
                            entries.len()
                        )
                    }
                    Err(e) => format!("Failed to list for sync: {e}"),
                }
            }
            _ => "Usage: /team-memory <upsert|read|list|delete|sync> [args...]".into(),
        }
    }

    /// Handle /workspace command — switch or show current workspace directory.
    fn handle_workspace_command(&mut self, args: &[String]) -> String {
        if args.is_empty() {
            return format!("Current workspace: {}", self.cwd);
        }
        let path = &args[0];
        let expanded = if let Some(stripped) = path.strip_prefix('~') {
            if let Some(home) = home::home_dir() {
                home.join(stripped).to_string_lossy().to_string()
            } else {
                return "Could not expand ~ path.".into();
            }
        } else {
            path.clone()
        };
        let target = std::path::Path::new(&expanded);
        if !target.exists() {
            return format!("Workspace path does not exist: {expanded}");
        }
        if !target.is_dir() {
            return format!("Path is not a directory: {expanded}");
        }
        let abs = target
            .canonicalize()
            .unwrap_or_else(|_| target.to_path_buf());
        let old = std::mem::replace(&mut self.cwd, abs.to_string_lossy().to_string());
        format!("Workspace switched: {old} → {}", self.cwd)
    }

    /// Handle /trust — report or change this workspace's trust decision.
    ///
    /// The decision is what lets a repository's `.codape/settings.json` bring
    /// `hooks`, `permissions.allow` and `mcp_servers`. Changing it does not
    /// reload the running session: the hooks were installed at startup, and
    /// pretending otherwise would show a decision the process is not honouring.
    fn handle_trust_command(&self, args: &[String]) -> String {
        self.handle_trust_command_at(args, &codape_config::config_home())
    }

    /// `/trust` against a given config home. The seam exists so a test can
    /// read and write a trust record without touching the real one.
    fn handle_trust_command_at(&self, args: &[String], config_dir: &std::path::Path) -> String {
        let record_path = codape_config::trust_record_path(config_dir);
        let mut record = codape_config::TrustRecord::load(&record_path);
        let key = self.cwd.clone();

        match args.first().map(String::as_str) {
            None => {
                let request = self.workspace_trust_request();
                let standing = match record.decision(&key) {
                    Some(true) => "trusted".to_string(),
                    Some(false) => "not trusted".to_string(),
                    None => "no decision recorded".to_string(),
                };
                if request.is_empty() {
                    format!(
                        "Workspace {}: {standing}. Its settings grant nothing that needs a \
                         decision (no hooks, no allow rules, no MCP servers).",
                        self.cwd
                    )
                } else {
                    format!(
                        "Workspace {}: {standing}. Its settings carry {}.\n\
                         Use /trust yes or /trust no to change it; this session keeps the \
                         decision it started with.",
                        self.cwd,
                        request.summary()
                    )
                }
            }
            Some("yes" | "on" | "true") => {
                record.set(&key, true);
                match record.save(&record_path) {
                    Ok(()) => format!(
                        "Workspace {} is trusted. Restart to apply settings that were \
                         withheld at startup.",
                        self.cwd
                    ),
                    Err(error) => format!("Could not save the trust record: {error}"),
                }
            }
            Some("no" | "off" | "false" | "forget") => {
                let changed = codape_config::forget(&mut record, &key);
                if !changed {
                    return format!("Workspace {} had no recorded decision.", self.cwd);
                }
                match record.save(&record_path) {
                    Ok(()) => format!(
                        "Workspace {} is no longer trusted. Restart to stop applying its \
                         hooks, allow rules and MCP servers.",
                        self.cwd
                    ),
                    Err(error) => format!("Could not save the trust record: {error}"),
                }
            }
            Some(other) => format!("Usage: /trust [yes|no] (got '{other}')"),
        }
    }

    /// What this workspace's own settings would grant if it were trusted.
    ///
    /// Read from the files rather than from the resolved settings: the resolved
    /// view has the untrusted keys already removed, so it cannot describe what
    /// a decision would cover.
    fn workspace_trust_request(&self) -> codape_config::TrustRequest {
        let mut request = codape_config::TrustRequest::default();
        for name in ["settings.json", "settings.local.json"] {
            let path = std::path::Path::new(&self.cwd).join(".codape").join(name);
            let Ok(content) = std::fs::read_to_string(&path) else {
                continue;
            };
            let Ok(value) = serde_json::from_str::<serde_json::Value>(&content) else {
                continue;
            };
            request = request.union(&codape_config::TrustRequest::from_settings_json(&value));
        }
        request
    }

    /// Handle /keybindings — what the shortcuts are and where they came from.
    ///
    /// The table is the session's live keymap, not the defaults: a binding the
    /// person wrote is shown as it was applied (including the ones that were
    /// rejected, which appear as notes). A command that printed only the file
    /// would tell them what they wrote, not what the session does.
    fn handle_keybindings_command(&self) -> String {
        use std::fmt::Write as _;

        let mut output = String::from("Keybindings");
        if self.ui.keybinding_sources.is_empty() {
            output.push_str("\nSources: built-in defaults only\nNo keybindings.json was found at ");
            let _ = writeln!(
                output,
                "{} or {}.",
                codape_config::config_home()
                    .join("keybindings.json")
                    .display(),
                std::path::Path::new(&self.cwd)
                    .join(".codape/keybindings.json")
                    .display()
            );
        } else {
            output.push_str("\nSources (applied in this order):");
            for path in &self.ui.keybinding_sources {
                let _ = write!(output, "\n  {}", path.display());
            }
        }
        if !self.ui.keybinding_notes.is_empty() {
            let _ = write!(
                output,
                "\n\n{} problem(s) in the files:",
                self.ui.keybinding_notes.len()
            );
            for note in &self.ui.keybinding_notes {
                let _ = write!(output, "\n  {note}");
            }
        }
        output.push_str("\n\nShortcuts:");
        for (action, strokes) in self.ui.keybindings.table() {
            let keys = if strokes.is_empty() {
                "(unbound)".to_string()
            } else {
                strokes.join(", ")
            };
            let _ = write!(
                output,
                "\n  {:<28} {:<32} {}",
                action.as_str(),
                keys,
                action.context().as_str()
            );
        }
        output.push_str(
            "\n\nRebind with keybindings.json: \
             {\"bindings\":[{\"context\":\"Chat\",\"bindings\":{\"ctrl+o\":\"app:toggleToolOutput\"}}]}. \
             A key assigned to another action moves it; `null` removes a binding.",
        );
        output
    }

    /// Handle /recover command — restore session from crash recovery snapshot.
    fn handle_recover_command(&self) -> String {
        let Some(state) = crate::recovery::load(&self.cwd) else {
            return "No recovery snapshot found.".into();
        };
        format!(
            "Recovery snapshot found: session={}, messages={}, last_input='{}', saved_at={}",
            state.session_id, state.message_count, state.last_input, state.saved_at
        )
    }

    /// Handle /update-check command — check for new versions.
    async fn handle_update_check_command(&self) -> String {
        crate::version::check_for_updates()
            .await
            .unwrap_or_else(|| {
                format!(
                    "You are running the latest version ({})",
                    crate::version::CURRENT_VERSION
                )
            })
    }

    /// Handle /feedback command — generate a title for user feedback.
    async fn handle_feedback_command(&self, args: &[String]) -> String {
        let text = args.join(" ");
        if text.is_empty() {
            return "Use /feedback <message> to generate a title for your feedback.".into();
        }
        let Some(ref client) = self.session.api_client else {
            return "No API client available.".into();
        };
        match codape_core::prompts::generate_session_title(client.as_ref(), &text).await {
            Ok(title) => format!("Feedback title: \"{title}\"\n\nFeedback: {text}"),
            Err(e) => format!("Failed to generate title: {e}"),
        }
    }

    /// Handle the /teleport command: directory switching, share, join, list, revoke.
    ///
    /// Share/join/list/revoke go through the configured rendezvous service when
    /// `CODAPE_TELEPORT_URL` names one, and through the local share directory
    /// otherwise.
    async fn handle_teleport_command(&mut self, args: &[String]) -> String {
        let mgr = match self.teleport_manager {
            Some(ref mgr) => mgr.clone(),
            None => return "Teleport manager not initialized.".into(),
        };

        if args.is_empty() {
            return "Usage: /teleport <directory> | --share | --join <token> | --list | --revoke <token>".into();
        }

        match args[0].as_str() {
            "--share" => {
                let Some(session) = self.session.engine.as_ref().map(|e| e.session().clone())
                else {
                    return "No active session to share.".into();
                };
                match mgr.share(&session).await {
                    Ok(token) => match mgr.rendezvous() {
                        Some(rendezvous) => {
                            format!(
                                "Share token: {token}\nJoin it from another machine with: \n  CODAPE_TELEPORT_URL={} codape, then /teleport --join {token}",
                                rendezvous.base_url()
                            )
                        }
                        None => format!("Share token: {token}"),
                    },
                    Err(e) => format!("Failed to share session: {e}"),
                }
            }
            "--join" => {
                if args.len() < 2 {
                    return "Usage: /teleport --join <token>".into();
                }
                let token = &args[1];
                match mgr.join(token).await {
                    Ok(state) => {
                        let new_cwd = state.cwd.to_string_lossy().to_string();
                        self.cwd.clone_from(&new_cwd);
                        let _ = std::env::set_current_dir(&new_cwd);
                        if let Some(ref mut engine) = self.session.engine {
                            engine.set_session(state);
                        }
                        format!("Joined shared session. CWD: {new_cwd}")
                    }
                    Err(e) => format!("Failed to join session: {e}"),
                }
            }
            "--list" => match mgr.list().await {
                Ok(shares) if shares.is_empty() => "No active shares.".into(),
                Ok(shares) => {
                    let listed: Vec<String> = shares
                        .iter()
                        .map(|share| match &share.session_id {
                            Some(session) => format!("{} ({session})", share.token),
                            None => share.token.clone(),
                        })
                        .collect();
                    format!("Active shares: {}", listed.join(", "))
                }
                Err(e) => format!("Failed to list shares: {e}"),
            },
            "--revoke" => {
                if args.len() < 2 {
                    return "Usage: /teleport --revoke <token>".into();
                }
                let token = &args[1];
                match mgr.revoke(token).await {
                    Ok(true) => format!("Revoked share: {token}"),
                    Ok(false) => format!("Share not found: {token}"),
                    Err(e) => format!("Failed to revoke share: {e}"),
                }
            }
            dir => {
                let target_dir = std::path::PathBuf::from(dir);
                if !target_dir.exists() {
                    return format!("Directory does not exist: {dir}");
                }
                if !target_dir.is_dir() {
                    return format!("Not a directory: {dir}");
                }

                // Save current session to current directory
                if let Some(ref engine) = self.session.engine {
                    let session = engine.session().clone();
                    if let Err(e) = mgr.save_to_directory(&session, std::path::Path::new(&self.cwd))
                    {
                        return format!("Failed to save session: {e}");
                    }
                }

                // Try to load session from target directory
                let loaded = match mgr.load_from_directory(&target_dir) {
                    Ok(state) => state,
                    Err(e) => return format!("Failed to load session: {e}"),
                };

                // Update CWD and process working directory
                let new_cwd = target_dir
                    .canonicalize()
                    .unwrap_or(target_dir)
                    .to_string_lossy()
                    .to_string();
                self.cwd.clone_from(&new_cwd);
                let _ = std::env::set_current_dir(&new_cwd);

                if let Some(ref mut engine) = self.session.engine {
                    if let Some(state) = loaded {
                        engine.set_session(state);
                    } else {
                        let mut fresh = SessionState::new(std::path::PathBuf::from(&new_cwd));
                        fresh.session_id = engine.session().session_id;
                        engine.set_session(fresh);
                    }
                }

                format!("Teleported to: {new_cwd}")
            }
        }
    }

    /// Handle `/agents` — inspect sub-agents and their event logs.
    ///
    /// Three subcommands, all backed by the real [`AgentManager`]:
    /// - `list` — the agents this session has spawned and their status.
    /// - `logs <id> [count]` — read the agent's NDJSON event log, the same
    ///   file the manager writes while the agent runs. Reading it is the
    ///   production consumer of that log.
    /// - `follow <id|all>` — point the session's observable subscription at a
    ///   single agent (or back at all of them). This is the production user of
    ///   the per-agent filter that used to be exercised only by tests.
    async fn handle_agents_command(&mut self, args: &[String]) -> String {
        let Some(manager) = self.agents.manager.as_ref().map(Arc::clone) else {
            return "Agent manager not initialized.".into();
        };

        match args.first().map(String::as_str) {
            None | Some("list") => {
                // Definitions first: a session with nothing spawned still has
                // agents it can spawn, and "none spawned" alone reads as
                // "there are no agents". They come from the manager, so the
                // list matches what the Agent tool will resolve.
                let (running, defined) = {
                    let manager = manager.lock().await;
                    (manager.list_agents().len(), manager.custom_agent_names())
                };
                let mut lines = Vec::new();
                if !defined.is_empty() {
                    lines.push(format!("{} agent definition(s):", defined.len()));
                    for name in &defined {
                        lines.push(format!("  {name}"));
                    }
                }
                let manager = manager.lock().await;
                let agents = manager.list_agents();
                if agents.is_empty() {
                    if lines.is_empty() {
                        return "No agents have been spawned in this session, and no agent \
                                definitions were found in .codape/agents/."
                            .into();
                    }
                    lines.push(
                        "\nNo agents have been spawned in this session. Spawn one with the \
                         Agent tool, naming a definition above."
                            .into(),
                    );
                } else {
                    lines.push(format!("\n{running} agent(s) spawned:"));
                    for agent in agents {
                        lines.push(format!(
                            "  {} [{}] {}",
                            agent.task_handle.id,
                            format!("{:?}", agent.status()).to_lowercase(),
                            agent.prompt.lines().next().unwrap_or("").trim()
                        ));
                    }
                }
                // `lines` owns its strings; the borrow of the agent list ends
                // with the loop, so release the manager lock before returning.
                drop(manager);
                lines.join("\n")
            }
            Some("logs") => {
                let Some(agent_id) = args.get(1) else {
                    return "Usage: /agents logs <agent-id> [count]".into();
                };
                let count = match args.get(2) {
                    Some(raw) => match raw.parse::<usize>() {
                        Ok(n) if n > 0 => n,
                        _ => return format!("Invalid count {raw:?}; expected a positive integer."),
                    },
                    None => 20,
                };
                match codape_agents::read_agent_log(agent_id) {
                    Err(error) => format!("Could not read the log for {agent_id}: {error}"),
                    Ok(events) if events.is_empty() => {
                        format!("No logged events for {agent_id}.")
                    }
                    Ok(events) => {
                        let total = events.len();
                        let shown = events.iter().rev().take(count).rev();
                        let mut lines = vec![format!(
                            "{total} event(s) for {agent_id} (showing last {}):",
                            total.min(count)
                        )];
                        for event in shown {
                            lines.push(format!("  {event:?}"));
                        }
                        lines.join("\n")
                    }
                }
            }
            Some("follow") => {
                let Some(target) = args.get(1) else {
                    return "Usage: /agents follow <agent-id|all>".into();
                };
                let manager = manager.lock().await;
                let subscription = manager.subscribe_to_agent(target);
                drop(manager);
                match subscription {
                    Some(rx) => {
                        self.agents.observable_rx = Some(rx);
                        if target == "all" {
                            "Following observable events from all agents.".into()
                        } else {
                            format!("Following observable events from agent {target}.")
                        }
                    }
                    None => "The agent manager has no event channel to subscribe to.".into(),
                }
            }
            Some(command @ ("pin" | "unpin")) => {
                let Some(target) = args.get(1) else {
                    return "Usage: /agents <pin|unpin> <agent-id>".into();
                };
                // Named, so idempotent — `/agents pin` twice is still pinned.
                // The roster's row is the toggle; a command that said "pin"
                // and unpinned would be a trap for a script.
                let want = command == "pin";
                let currently = self
                    .agents
                    .pinned_agents
                    .iter()
                    .any(|pinned| pinned == target);
                if want != currently {
                    let _ =
                        crate::session_lists::toggle_pin(&mut self.agents.pinned_agents, target);
                }
                if want {
                    format!("Pinned agent {target} to the top of the roster.")
                } else {
                    format!("Unpinned agent {target}.")
                }
            }
            Some(other) => {
                format!(
                    "Unknown /agents subcommand {other:?}. \
                     Usage: /agents <list|logs|follow|pin|unpin>"
                )
            }
        }
    }

    /// Connection state and server/conflict lists for the command context.
    fn mcp_state(&self) -> (bool, Vec<String>, Vec<String>) {
        let slot = self
            .mcp
            .manager
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(manager) = slot.as_ref() else {
            return (false, Vec::new(), Vec::new());
        };
        let servers = manager.list_servers();
        let connected = servers.iter().any(|name| manager.is_running(name));
        let conflicts = manager.tool_conflicts();
        drop(slot);
        (connected, servers, conflicts)
    }

    fn build_context(&self) -> CommandContext {
        let (session_id, session_title, message_count, permission_mode) =
            self.session.engine.as_ref().map_or_else(
                || {
                    (
                        "repl_session".to_string(),
                        "REPL Session".to_string(),
                        self.history.len(),
                        PermissionMode::default(),
                    )
                },
                |engine| {
                    let session = engine.session();
                    let permission_mode = engine
                        .permission_checker()
                        .lock()
                        .map(|checker| checker.mode())
                        .unwrap_or_default();
                    (
                        session.session_id.to_string(),
                        session
                            .title
                            .clone()
                            .unwrap_or_else(|| "REPL Session".to_string()),
                        session.messages.len(),
                        permission_mode,
                    )
                },
            );

        let mut ctx = CommandContext::new(
            self.cwd.clone(),
            session_id,
            session_title,
            self.model.current.clone(),
        );
        ctx.message_count = message_count;
        ctx.permission_mode = permission_mode;
        ctx.vim_mode = self.ui.vim_mode_enabled;
        ctx.theme.clone_from(&self.ui.current_theme);
        ctx.git_branch = current_git_branch(&self.cwd);
        ctx.version = env!("CARGO_PKG_VERSION").to_string();
        // Commands gate themselves by name (`is_feature_enabled`), so the
        // resolved flags have to reach the context. Leaving this empty made
        // every flag-gated command dead in production, even when the user
        // passed `--betas` or `CODAPE_FEATURE_FLAGS`.
        ctx.feature_flags = self.options.feature_flags.as_map();
        // These two fields were never assigned, so `/mcp`, `/status`,
        // `/doctor`, `/config` always said "disconnected" and `/hooks`
        // always said zero.
        ctx.active_hooks = self.hooks.active;
        ctx.active_hook_details.clone_from(&self.hook_details);
        let (mcp_connected, mcp_servers, mcp_conflicts) = self.mcp_state();
        ctx.mcp_connected = mcp_connected;
        ctx.mcp_servers = mcp_servers;
        ctx.mcp_conflicts = mcp_conflicts;
        let mut components: Vec<(String, String)> = Vec::new();
        for (name, _) in &self.plugins.themes {
            components.push(("theme".into(), name.clone()));
        }
        for (name, _) in &self.plugins.output_styles {
            components.push(("output-style".into(), name.clone()));
        }
        for (name, _) in &self.plugins.lsp_servers {
            components.push(("lsp-server".into(), name.clone()));
        }
        if let Some(monitors) = self.plugins.monitors.as_ref().and_then(|m| m.as_object()) {
            for name in monitors.keys() {
                components.push(("monitor".into(), name.clone()));
            }
        }
        for (kind, names) in &self.plugins.other_components {
            for name in names {
                components.push((kind.clone(), name.clone()));
            }
        }
        ctx.plugin_components = components;
        ctx.plugin_themes = self
            .plugins
            .themes
            .iter()
            .map(|(name, _)| name.clone())
            .collect();
        // Remote environment variables live in their own file, never in
        // settings (a repository-controlled settings file must not be able to
        // inject environment variables).
        ctx.env = codape_commands::load_remote_env();
        // `/todos` prints the real list, which lives in the dispatcher's store.
        // The panel draws the same rows from the same store through
        // `sync_todo_panel`; a command that read anything else could disagree
        // with what is on screen.
        ctx.todos = self
            .agents
            .dispatcher
            .as_deref()
            .map(|dispatcher| {
                dispatcher
                    .todo_store()
                    .get_all()
                    .into_iter()
                    .map(|item| codape_commands::TodoRow {
                        subject: item.subject,
                        description: item.description,
                        status: match item.status {
                            codape_tools::TodoStatus::Pending => {
                                codape_commands::TodoStatus::Pending
                            }
                            codape_tools::TodoStatus::InProgress => {
                                codape_commands::TodoStatus::InProgress
                            }
                            codape_tools::TodoStatus::Completed => {
                                codape_commands::TodoStatus::Completed
                            }
                        },
                    })
                    .collect()
            })
            .unwrap_or_default();
        ctx.recent_commands = self
            .command_history
            .list(1000)
            .iter()
            .map(|entry| {
                if entry.args.is_empty() {
                    format!("/{}", entry.cmd)
                } else {
                    format!("/{} {}", entry.cmd, entry.args.join(" "))
                }
            })
            .collect();
        ctx.api_key_set = self.session.api_client.is_some();
        // The surface commands report what is presenting the session, and the
        // built-in presenter is the terminal. Its descriptor is built the way
        // the mod session builds it, so `/desktop` and `/mobile` cannot
        // disagree with what a mod sees as `e.surface` — including whether
        // this terminal can draw images.
        ctx.surface = {
            use codape_core::surface::UiSurface as _;
            codape_ui::surface::TerminalSurface::new()
                .descriptor()
                .clone()
        };
        // `/terminal-setup` reports the same detection that chose the key
        // encoding, so the command cannot describe a terminal the session is
        // not on. The id test is the surface's question: a host presenting a
        // session somewhere other than a terminal has none to identify.
        ctx.terminal =
            (ctx.surface.id.as_str() == codape_core::surface::SurfaceId::TERMINAL).then(|| {
                let profile = codape_ui::terminal_profile::TerminalProfile::from_env();
                codape_commands::TerminalReport {
                    name: profile.name().to_string(),
                    kind: profile.kind.label().to_string(),
                    disambiguating: matches!(
                        profile.keyboard_protocol,
                        codape_ui::terminal_profile::KeyboardProtocol::Disambiguate
                    ),
                    supports_disambiguation: profile.kind.supports_kitty_keyboard(),
                    override_env: codape_ui::terminal_profile::KEYBOARD_PROTOCOL_ENV.to_string(),
                    override_value: std::env::var(
                        codape_ui::terminal_profile::KEYBOARD_PROTOCOL_ENV,
                    )
                    .ok()
                    .filter(|value| !value.trim().is_empty()),
                }
            });
        ctx.elapsed_secs = self
            .ui
            .query_start_time
            .map_or(0, |t| t.elapsed().as_secs());
        if let Some(ref engine) = self.session.engine {
            ctx.cost_summary = engine.cost_summary();
            let usage = engine.total_usage();
            ctx.input_tokens = usage.input_tokens;
            ctx.output_tokens = usage.output_tokens;
            ctx.cache_read_tokens = usage.cache_read_tokens;
            ctx.cache_creation_tokens = usage.cache_creation_tokens;
            // `None` when the session touched a model with no known price;
            // `/cost` prints that as `n/a (model price unknown)` rather than
            // as a dollar figure built on Sonnet's fallback rate.
            ctx.cost_usd = engine.cost_tracker().known_total_cost();
            // `/copy` needs the text itself. `message_count` above is the size
            // of the same list and cannot stand in for it: the handler used to
            // have nothing but the count, which is why it copied a placeholder.
            ctx.transcript.clone_from(&engine.session().messages);
        }
        ctx
    }
}

/// Get the current git branch for the statusline.
fn current_git_branch(cwd: &str) -> String {
    codape_core::git_hardening::git_command()
        .args(["branch", "--show-current"])
        .current_dir(cwd)
        .output()
        .ok()
        .and_then(|o| {
            if o.status.success() {
                Some(String::from_utf8_lossy(&o.stdout).trim().to_string())
            } else {
                None
            }
        })
        .unwrap_or_default()
}

/// A directory as the welcome page shows it: the home directory written `~`.
///
/// The comparison is on whole path components, not on a string prefix: a home
/// at `/Users/sam` must not turn `/Users/samantha/project` into
/// `~antha/project`. A path outside the home, or one where the home cannot be
/// determined, is returned unchanged.
fn display_cwd(cwd: &str) -> String {
    let Some(home) = home::home_dir() else {
        return cwd.to_string();
    };
    let path = std::path::Path::new(cwd);
    match path.strip_prefix(&home) {
        Ok(rest) if rest.as_os_str().is_empty() => "~".to_string(),
        Ok(rest) => format!("~/{}", rest.display()),
        Err(_) => cwd.to_string(),
    }
}

/// Session state for the REPL.
#[derive(Debug)]
pub struct ReplSession {
    /// The session ID.
    pub id: String,
    /// The session title.
    pub title: String,
    /// Whether the session is active.
    pub active: bool,
    /// Message count.
    pub message_count: usize,
}

impl ReplSession {
    /// Create a new session.
    #[must_use]
    pub const fn new(id: String, title: String) -> Self {
        Self {
            id,
            title,
            active: true,
            message_count: 0,
        }
    }
}

/// Parse a line of input into a command and arguments.
#[must_use]
pub fn parse_input(line: &str) -> Option<(&str, Vec<String>)> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.starts_with('/') {
        let parts: Vec<&str> = trimmed.split_whitespace().collect();
        let cmd = parts[0].trim_start_matches('/');
        let args: Vec<String> = parts[1..]
            .iter()
            .map(std::string::ToString::to_string)
            .collect();
        Some((cmd, args))
    } else {
        Some(("message", vec![trimmed.to_string()]))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use codape_core::api_client::{ApiError, ApiResponse, StreamEvent};
    use codape_core::tool_executor::{
        ToolDispatchOutcome, ToolExecutor as CoreToolExecutor, ToolInfo,
    };
    use codape_core::types::{ToolResult, UsageSummary};

    // ── Verification pass ───────────────────────────────────────────────────

    #[test]
    fn a_stashed_line_comes_back_and_the_replacement_is_held() {
        let mut ui = codape_ui::state::UiState::new();
        ui.input.text = "first question".into();

        stash_or_restore_input(&mut ui);
        assert!(ui.input.text.is_empty(), "the line went into the slot");
        assert_eq!(ui.stashed_input.as_deref(), Some("first question"));

        ui.input.text = "a quick aside".into();
        stash_or_restore_input(&mut ui);
        // The held line comes back...
        assert_eq!(ui.input.text, "first question");
        // ...and the aside is not dropped: the key trades the two.
        assert_eq!(ui.stashed_input.as_deref(), Some("a quick aside"));
    }

    #[test]
    fn a_stash_into_an_empty_slot_restores_it_and_empties_the_slot() {
        let mut ui = codape_ui::state::UiState::new();
        ui.stashed_input = Some("held".into());
        stash_or_restore_input(&mut ui);
        assert_eq!(ui.input.text, "held");
        assert!(ui.stashed_input.is_none(), "the slot gave its line back");
        // The cursor sits at the end, so typing continues the restored line.
        assert_eq!(ui.input.cursor, ui.input.text.len());
    }

    #[test]
    fn a_blank_line_is_not_worth_holding() {
        let mut ui = codape_ui::state::UiState::new();
        ui.input.text = "   ".into();
        stash_or_restore_input(&mut ui);
        assert!(ui.stashed_input.is_none(), "spaces are not a prompt");
        assert!(ui.input.text.is_empty());
    }

    #[test]
    fn stashing_twice_with_nothing_typed_puts_the_same_line_back() {
        // The third press undoes the second: nothing was typed in between, so
        // the line that left is the line that returns.
        let mut ui = codape_ui::state::UiState::new();
        ui.input.text = "one".into();
        stash_or_restore_input(&mut ui);
        stash_or_restore_input(&mut ui);
        assert_eq!(ui.input.text, "one");
        assert!(ui.stashed_input.is_none());
    }

    #[test]
    fn an_empty_press_with_nothing_held_says_nothing() {
        let mut ui = codape_ui::state::UiState::new();
        let before = ui.notifications.history().len();
        stash_or_restore_input(&mut ui);
        assert_eq!(
            ui.notifications.history().len(),
            before,
            "a no-op is not a notice"
        );
    }

    #[test]
    fn verification_verdict_is_read_from_the_last_clause() {
        let diff = "### git status --porcelain\n M src/lib.rs\n";
        assert!(verification_failed(
            "COVERAGE: src/lib.rs::format_int\nVERIFICATION: FAIL: the spec was rewritten",
            diff
        ));
        assert!(!verification_failed(
            "COVERAGE: src/lib.rs::format_int\n2. 3 tests, 0 failures\nVERIFICATION: PASS",
            diff
        ));
    }

    #[test]
    fn a_pass_without_coverage_is_treated_as_a_failure() {
        let source = "### git status --porcelain\n M src/lib.rs\n";
        let unified = "### git diff\n+++ b/src/lib.rs\n";
        assert!(verification_failed(
            "1. None.\nCOVERAGE: NONE\nVERIFICATION: PASS",
            source
        ));
        // No coverage line at all is just as unproven as an explicit NONE.
        assert!(verification_failed("VERIFICATION: PASS", source));
        assert!(verification_failed(
            "COVERAGE: NONE\nVERIFICATION: PASS",
            unified
        ));
    }

    #[test]
    fn coverage_none_is_exempt_for_tests_docs_and_a_missing_harness() {
        let source = "### git status --porcelain\n M src/lib.rs\n";
        let test_only = "### git status --porcelain\n?? test/new-test.cc\n";
        let docs_only = "### git status --porcelain\n M docs/benchmark.md\n";
        let metadata_only = "### git status --porcelain\n?? .codape/session.json\n";
        assert!(!verification_failed(
            "COVERAGE: test/new-test.cc::new_test\nVERIFICATION: PASS",
            source
        ));
        assert!(!verification_failed(
            "COVERAGE: NONE\nVERIFICATION: PASS",
            test_only
        ));
        assert!(!verification_failed(
            "COVERAGE: NONE\nVERIFICATION: PASS",
            docs_only
        ));
        assert!(!verification_failed(
            "COVERAGE: NONE\nVERIFICATION: PASS",
            metadata_only
        ));
        assert!(!verification_failed(
            "COVERAGE: NONE (no test harness)\nVERIFICATION: PASS",
            source
        ));
    }

    #[test]
    fn the_review_is_appended_below_the_answer() {
        let joined = join_verification_report("done.\n", "  VERIFICATION: PASS\n\n");
        assert_eq!(joined, "done.\n\nVerification:\nVERIFICATION: PASS");
        assert_eq!(
            join_verification_report("", "VERIFICATION: PASS"),
            "Verification:\nVERIFICATION: PASS"
        );
    }

    #[test]
    fn truncation_never_splits_a_character() {
        let text = "αβγδε";
        assert_eq!(truncate_on_char_boundary(text, 100), text);
        // 3 bytes is inside the second two-byte character.
        assert_eq!(truncate_on_char_boundary(text, 3), "α");
        assert_eq!(truncate_on_char_boundary(text, 0), "");
    }

    #[test]
    fn the_review_prompt_asks_five_questions_and_carries_the_diff() {
        let prompt = verification_prompt("fix the call", "diff --git a/x b/x");
        for question in [
            "1. Which test",
            "2. Is that test",
            "3. Did the change",
            "4. Does the diff",
            "5. For the input",
        ] {
            assert!(prompt.contains(question), "missing {question}");
        }
        assert!(prompt.contains("COVERAGE: <test file>::<test name>"));
        assert!(prompt.contains("VERIFICATION: PASS"));
        assert!(prompt.contains("fix the call"));
        assert!(prompt.contains("diff --git a/x b/x"));
    }

    // ── Mod UI focus ────────────────────────────────────────────────────────

    #[test]
    fn mod_ui_keys_map_to_focus_and_activation_only_when_focused() {
        use crossterm::event::{KeyCode, KeyModifiers};

        assert_eq!(
            mod_ui_key_action(KeyCode::Tab, KeyModifiers::NONE, None, 2),
            Some(ModUiKeyAction::FocusNext),
            "Tab starts focus on the first button"
        );
        assert_eq!(
            mod_ui_key_action(KeyCode::Tab, KeyModifiers::NONE, Some(0), 2),
            Some(ModUiKeyAction::FocusNext)
        );
        assert_eq!(
            mod_ui_key_action(KeyCode::BackTab, KeyModifiers::SHIFT, Some(0), 2),
            Some(ModUiKeyAction::FocusPrevious)
        );
        assert_eq!(
            mod_ui_key_action(KeyCode::Tab, KeyModifiers::SHIFT, Some(1), 2),
            Some(ModUiKeyAction::FocusPrevious)
        );
        assert_eq!(
            mod_ui_key_action(KeyCode::Enter, KeyModifiers::NONE, Some(1), 2),
            Some(ModUiKeyAction::Activate)
        );
        assert_eq!(
            mod_ui_key_action(KeyCode::Esc, KeyModifiers::NONE, Some(1), 2),
            Some(ModUiKeyAction::ClearFocus)
        );
    }

    #[test]
    fn mod_ui_keys_leave_ordinary_typing_alone() {
        use crossterm::event::{KeyCode, KeyModifiers};

        assert_eq!(
            mod_ui_key_action(KeyCode::Char('a'), KeyModifiers::NONE, Some(0), 2),
            None,
            "typing must reach the input line"
        );
        assert_eq!(
            mod_ui_key_action(KeyCode::Backspace, KeyModifiers::NONE, Some(0), 2),
            None
        );
        assert_eq!(
            mod_ui_key_action(KeyCode::Enter, KeyModifiers::NONE, None, 2),
            None,
            "Enter submits when no button is focused"
        );
        assert_eq!(
            mod_ui_key_action(KeyCode::Esc, KeyModifiers::NONE, None, 2),
            None
        );
        assert_eq!(
            mod_ui_key_action(KeyCode::BackTab, KeyModifiers::SHIFT, None, 2),
            None,
            "unfocused Shift+Tab still belongs to the permission bar"
        );
        assert_eq!(
            mod_ui_key_action(KeyCode::Tab, KeyModifiers::NONE, Some(0), 0),
            None,
            "a block with no buttons has no focus"
        );
    }

    #[test]
    fn focus_cycles_and_wraps() {
        assert_eq!(cycle_mod_ui_focus(None, 3, true), 0);
        assert_eq!(cycle_mod_ui_focus(None, 3, false), 2);
        assert_eq!(cycle_mod_ui_focus(Some(2), 3, true), 0);
        assert_eq!(cycle_mod_ui_focus(Some(0), 3, false), 2);
    }

    #[test]
    fn mod_ui_focus_walks_nested_buttons_and_clears() {
        use codape_core::ui_protocol::UiElement;

        let tree = vec![
            UiElement::Box {
                title: None,
                children: vec![
                    UiElement::Button {
                        label: "A".to_string(),
                        id: "a".to_string(),
                    },
                    UiElement::Button {
                        label: "B".to_string(),
                        id: "b".to_string(),
                    },
                ],
            },
            UiElement::Button {
                label: "C".to_string(),
                id: "c".to_string(),
            },
        ];

        let mut focus = ModUiFocus::default();
        focus.reset(&tree, 7);
        assert_eq!(focus.button_count(), 3);
        assert_eq!(focus.focused_id(), None);
        assert_eq!(focus.message_index, Some(7));

        focus.cycle(true);
        assert_eq!(focus.focused_id(), Some("a"));
        focus.cycle(false);
        assert_eq!(focus.focused_id(), Some("c"));

        focus.clear_focus();
        assert_eq!(focus.focused_id(), None);

        focus.reset(
            &[UiElement::Text {
                text: "nothing to press".to_string(),
                style: codape_core::ui_protocol::UiStyle::Plain,
            }],
            9,
        );
        assert_eq!(focus.button_count(), 0);
        assert_eq!(
            focus.message_index, None,
            "a block without buttons owns no keyboard focus"
        );
    }

    /// A hook executor that records what fired, for the lifecycle tests.
    #[derive(Clone, Default)]
    struct RecordingHookExecutor {
        events:
            Arc<std::sync::Mutex<Vec<(String, String, std::collections::HashMap<String, String>)>>>,
    }

    #[async_trait::async_trait]
    impl codape_core::hook_executor::HookExecutor for RecordingHookExecutor {
        async fn fire_hook(
            &self,
            event_name: &str,
            input: &str,
            context: &std::collections::HashMap<String, String>,
        ) -> codape_core::hook_executor::HookFireResult {
            self.events
                .lock()
                .expect("the recording hook lock is not poisoned")
                .push((event_name.to_string(), input.to_string(), context.clone()));
            codape_core::hook_executor::HookFireResult::default()
        }
    }

    /// `/init` is the product's setup action: a successful run queues
    /// `Setup`, while an error result must not.
    #[test]
    fn setup_is_queued_only_for_a_successful_init() {
        let mut repl = ReplLoop::new("/tmp".into(), ModelId::sonnet());

        repl.sync_command_state("init", &CommandResult::success("Initialized project"));
        assert_eq!(repl.pending_setup.as_deref(), Some("/init"));

        repl.pending_setup = None;
        repl.sync_command_state("init", &CommandResult::error("permission denied"));
        assert!(
            repl.pending_setup.is_none(),
            "a failed /init must not queue the Setup hook"
        );
    }

    /// Only `/init` queues setup; another successful command leaves the flag
    /// alone.
    #[test]
    fn a_non_init_command_does_not_queue_setup() {
        let mut repl = ReplLoop::new("/tmp".into(), ModelId::sonnet());
        repl.sync_command_state("version", &CommandResult::success("Codape 0.1.0"));
        assert!(repl.pending_setup.is_none());
    }

    /// The async drain fires the queued `Setup` hook exactly once and clears
    /// the flag, so the next turn cannot replay it.
    #[tokio::test]
    async fn draining_setup_fires_the_hook_exactly_once_and_clears_it() {
        let mut repl = ReplLoop::with_engine(
            Box::new(CountingApi::new()),
            "/tmp".into(),
            ModelId::sonnet(),
        );
        let recorder = RecordingHookExecutor::default();
        let events = Arc::clone(&recorder.events);
        repl.session
            .engine
            .as_mut()
            .expect("with_engine installs an engine")
            .set_hooks(Arc::new(recorder));

        repl.sync_command_state("init", &CommandResult::success("Initialized project"));
        repl.drain_pending_setup_hook().await;

        assert!(
            repl.pending_setup.is_none(),
            "the drain must clear the flag"
        );
        {
            let recorded = events.lock().expect("the recording hook lock is clean");
            assert_eq!(
                recorded.len(),
                1,
                "Setup fired more than once: {recorded:?}"
            );
            assert_eq!(recorded[0].0, "Setup");
            assert_eq!(recorded[0].1, "/init");
            assert_eq!(
                recorded[0].2.get("command").map(String::as_str),
                Some("/init")
            );
        }

        repl.drain_pending_setup_hook().await;
        assert_eq!(
            events
                .lock()
                .expect("the recording hook lock is clean")
                .len(),
            1,
            "a second drain fired the hook again"
        );
    }

    #[test]
    fn command_context_carries_the_session_feature_flags() {
        // The command context used to be built with an empty map, so a command
        // that asked whether its flag was on always heard "no".
        let mut repl = ReplLoop::new("/tmp".into(), ModelId::sonnet());
        repl.options.feature_flags =
            codape_config::flags::FeatureFlags::parse("+voice_mode,+heapdump");
        let ctx = repl.build_context();
        assert!(ctx.is_feature_enabled("voice_mode"));
        assert!(ctx.is_feature_enabled("heapdump"));
        assert!(!ctx.is_feature_enabled("ultraplan"));
    }

    #[tokio::test]
    async fn macro_command_defines_lists_runs_and_deletes() {
        let mut repl = ReplLoop::new("/tmp".into(), ModelId::sonnet());

        let mut out = Vec::new();
        repl.execute_command("/macro define greet /version", &mut out)
            .await
            .unwrap();
        assert!(String::from_utf8_lossy(&out).contains("Defined macro 'greet'"));

        let mut out = Vec::new();
        repl.execute_command("/macro list", &mut out).await.unwrap();
        assert!(String::from_utf8_lossy(&out).contains("greet"));

        let mut out = Vec::new();
        repl.execute_command("/macro run greet", &mut out)
            .await
            .unwrap();
        assert!(
            String::from_utf8_lossy(&out).contains("Codape"),
            "the macro did not run its command: {}",
            String::from_utf8_lossy(&out)
        );

        let mut out = Vec::new();
        repl.execute_command("/macro delete greet", &mut out)
            .await
            .unwrap();
        assert!(String::from_utf8_lossy(&out).contains("Deleted macro 'greet'"));
        assert!(!repl.macro_registry.has("greet"));
    }

    #[tokio::test]
    async fn a_named_macro_can_run_a_builtin_command() {
        // Macro expansion used to call the registry-only helper, so a macro
        // whose segment was a built-in (here /exit) did nothing in headless
        // mode. It now goes through the full entry path.
        let mut repl = ReplLoop::new("/tmp".into(), ModelId::sonnet());
        repl.macro_registry.define("bye", vec!["/exit".into()]);
        let mut out = Vec::new();
        repl.execute_command("/bye", &mut out).await.unwrap();
        assert!(!repl.running, "the macro's built-in did not run");
    }

    #[tokio::test]
    async fn agents_command_lists_follows_and_reads_logs() {
        let mut repl = ReplLoop::with_engine(
            Box::new(CountingApi::new()),
            "/tmp".into(),
            ModelId::sonnet(),
        );

        // With nothing spawned, `list` says so rather than printing an empty table.
        let mut out = Vec::new();
        repl.execute_command("/agents list", &mut out)
            .await
            .unwrap();
        assert!(
            String::from_utf8_lossy(&out).contains("No agents have been spawned"),
            "{}",
            String::from_utf8_lossy(&out)
        );

        // `follow <id>` swaps the manager-wide subscription for a filtered one.
        let mut out = Vec::new();
        repl.execute_command("/agents follow agent-42", &mut out)
            .await
            .unwrap();
        assert!(String::from_utf8_lossy(&out).contains("agent-42"));
        assert_eq!(
            repl.agents.observable_rx.as_ref().unwrap().agent_id(),
            Some("agent-42"),
            "the production subscription should be filtered to the followed agent"
        );

        // `follow all` restores the manager-wide subscription.
        let mut out = Vec::new();
        repl.execute_command("/agents follow all", &mut out)
            .await
            .unwrap();
        assert!(
            repl.agents
                .observable_rx
                .as_ref()
                .unwrap()
                .agent_id()
                .is_none(),
            "`all` should clear the per-agent filter"
        );

        // A log for an agent that never ran is empty, not an error.
        let mut out = Vec::new();
        repl.execute_command("/agents logs repl-test-never-ran", &mut out)
            .await
            .unwrap();
        assert!(
            String::from_utf8_lossy(&out).contains("No logged events"),
            "{}",
            String::from_utf8_lossy(&out)
        );

        let mut out = Vec::new();
        repl.execute_command("/agents logs", &mut out)
            .await
            .unwrap();
        assert!(String::from_utf8_lossy(&out).contains("Usage: /agents logs"));

        let mut out = Vec::new();
        repl.execute_command("/agents wat", &mut out).await.unwrap();
        assert!(String::from_utf8_lossy(&out).contains("Unknown /agents subcommand"));
    }

    /// A definition with nothing spawned is still listed.
    ///
    /// "No agents have been spawned" alone read as "there are no agents" while
    /// `.codape/agents/` defined several, which is the state a fresh project is
    /// in right after someone writes their first agent file.
    #[tokio::test]
    async fn agents_command_lists_definitions_with_nothing_spawned() {
        let mut repl = ReplLoop::with_engine(
            Box::new(CountingApi::new()),
            "/tmp".into(),
            ModelId::sonnet(),
        );
        let manager = repl.agents.manager.as_ref().expect("manager").clone();
        manager
            .lock()
            .await
            .register_custom_agent(codape_agents::CustomAgentDef {
                name: "reviewer".into(),
                system_prompt: "Review the diff.".into(),
                allowed_tools: Vec::new(),
                model: None,
                max_tokens: None,
                output_schema: None,
                description: Some("Reviews diffs".into()),
            });

        let mut out = Vec::new();
        repl.execute_command("/agents list", &mut out)
            .await
            .unwrap();
        let text = String::from_utf8_lossy(&out);
        assert!(text.contains("1 agent definition(s):"), "{text}");
        assert!(text.contains("reviewer"), "{text}");
        assert!(text.contains("No agents have been spawned"), "{text}");
    }

    /// `EnterPlanMode` is a tool, and the mode it changes lives on the
    /// engine's checker. Without the switch installed into the dispatcher the
    /// call answered "true" and the session kept editing.
    #[tokio::test]
    async fn enter_plan_mode_tool_moves_the_session_s_own_mode() {
        let api = ReadThenAnswerApi {
            call: Arc::new(std::sync::Mutex::new(0)),
            expected_contents: "unused",
        };
        let mut repl = ReplLoop::with_engine(Box::new(api), "/tmp".into(), ModelId::sonnet());
        repl.with_no_persistence(true);
        repl.apply_cli_config();

        let checker = repl
            .session
            .engine
            .as_ref()
            .expect("engine")
            .permission_checker();
        assert_eq!(checker.lock().unwrap().mode(), PermissionMode::Default);

        let dispatcher = repl.agents.dispatcher.clone().expect("dispatcher");
        let entered = dispatcher
            .execute("call-1", "EnterPlanMode", &serde_json::json!({}))
            .await;
        assert!(!entered.result.is_error, "{:?}", entered.result);
        assert_eq!(
            checker.lock().unwrap().mode(),
            PermissionMode::Plan,
            "the tool did not enter plan mode on the session's checker"
        );
        // Plan mode is only real if the checker now refuses a mutation.
        assert!(matches!(
            checker.lock().unwrap().check("Write", None),
            codape_core::permissions::PermissionResult::Deny { .. }
        ));

        let exited = dispatcher
            .execute("call-2", "ExitPlanMode", &serde_json::json!({}))
            .await;
        assert!(!exited.result.is_error, "{:?}", exited.result);
        assert_eq!(
            checker.lock().unwrap().mode(),
            PermissionMode::Default,
            "leaving plan mode did not restore the mode it replaced"
        );
    }

    /// The tool result row is not the plan: a `TodoWrite` call puts the list
    /// in the dispatcher's store, and the panel is painted from there.
    #[tokio::test]
    async fn a_todo_write_result_fills_the_todo_panel() {
        let api = ReadThenAnswerApi {
            call: Arc::new(std::sync::Mutex::new(0)),
            expected_contents: "unused",
        };
        let mut repl = ReplLoop::with_engine(Box::new(api), "/tmp".into(), ModelId::sonnet());
        repl.with_no_persistence(true);
        let dispatcher = repl.agents.dispatcher.clone().expect("dispatcher");
        let outcome = dispatcher
            .execute(
                "call-1",
                "TodoWrite",
                &serde_json::json!({"todos": [
                    {"subject": "read the parser", "status": "completed"},
                    {"subject": "port the tokenizer", "status": "in_progress"},
                    {"subject": "run the tests", "status": "pending"}
                ]}),
            )
            .await;
        assert!(!outcome.result.is_error, "{:?}", outcome.result);

        let mut ui_state = codape_ui::state::UiState::default();
        let mut live = InteractiveLive::new();
        repl.apply_engine_event(
            EngineEvent::ToolCallEnd {
                id: "call-1".into(),
                result: ToolResult {
                    tool_call_id: "call-1".into(),
                    output: outcome.result.output,
                    is_error: false,
                    images: Vec::new(),
                },
            },
            &mut live,
            &mut ui_state,
            NotificationSupport {
                osc9: false,
                progress: false,
                inside_tmux: false,
            },
        );

        let rows = ui_state.todos.render_rows();
        assert_eq!(rows.len(), 3, "{rows:?}");
        assert_eq!(rows[0], ('✓', "read the parser".to_string()));
        assert_eq!(rows[1], ('■', "port the tokenizer".to_string()));
        assert_eq!(rows[2], ('□', "run the tests".to_string()));
        assert_eq!(ui_state.todos.display_height(), 3);
    }

    #[test]
    fn tool_events_are_recorded_in_telemetry() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let store = codape_telemetry::TelemetryStore::open(file.path()).unwrap();
        let (handle, _uploader) = codape_telemetry::TelemetryHandle::new(&store, None);

        let mut repl = ReplLoop::new("/tmp".into(), ModelId::sonnet());
        repl.with_telemetry_handle(Some(handle.clone()));
        repl.record_engine_event_telemetry(&EngineEvent::ToolCallStart {
            id: "call-1".into(),
            name: "Read".into(),
            summary: "read a file".into(),
            input: None,
        });
        repl.record_engine_event_telemetry(&EngineEvent::ToolCallEnd {
            id: "call-1".into(),
            result: ToolResult {
                tool_call_id: "call-1".into(),
                output: "ok".into(),
                is_error: false,
                images: Vec::new(),
            },
        });
        handle.shutdown();

        let store = codape_telemetry::TelemetryStore::open(file.path()).unwrap();
        let events = store.pending_events(10).unwrap();
        assert!(
            events.iter().any(|event| event.event_type == "tool_used"),
            "tool_used was not recorded: {events:?}"
        );
    }

    #[test]
    fn startup_preferences_from_settings_are_applied() {
        let mut repl = ReplLoop::new("/tmp".into(), ModelId::sonnet());
        repl.with_startup_preferences(
            Some(true),
            Some("light".into()),
            Some("[model] [branch]".into()),
        );
        repl.apply_cli_config();
        assert!(repl.ui.vim_mode_enabled, "vim_mode was not applied");
        assert_eq!(repl.ui.current_theme, "light");
        let mut statusline = codape_ui::statusline::Statusline::new();
        repl.sync_statusline(&mut statusline);
        assert_eq!(
            statusline.format.as_deref(),
            Some("[model] [branch]"),
            "statusline.format was not applied"
        );
    }

    /// Ported from kimi-code's message-replay contract: a resumed transcript
    /// must not show provider thinking, must keep each tool result's identity,
    /// and must fold a long historical output.
    #[test]
    fn resume_projection_keeps_thinking_folded_and_folds_long_tool_output() {
        use codape_core::types::{MessageContent, Role, ThinkingBlock, ToolCall, ToolResult};
        use codape_ui::message_list::MessageRole;

        let call = ToolCall {
            id: "call_1".into(),
            name: "Read".into(),
            input: serde_json::json!({"file_path": "src/lib.rs"}),
        };
        let result = |output: &str| codape_core::types::Message {
            role: Role::Tool,
            content: MessageContent::ToolResult(ToolResult {
                tool_call_id: "call_1".into(),
                output: output.into(),
                is_error: false,
                images: Vec::new(),
            }),
        };
        let messages = vec![
            codape_core::types::Message {
                role: Role::Assistant,
                content: MessageContent::Thinking(ThinkingBlock {
                    thinking: "provider state".into(),
                    signature: "sig".into(),
                }),
            },
            codape_core::types::Message {
                role: Role::Assistant,
                content: MessageContent::ToolCall(call),
            },
            result("short output"),
            result(&"line\n".repeat(20)),
        ];

        let mut ui = codape_ui::state::UiState::new();
        restore_transcript_messages(&mut ui, &messages);
        let rows = &ui.messages.messages;

        // Thinking restores as its own folded row. Dropping it made a resumed
        // session look like the model had never reasoned, which is exactly the
        // state a person resumes to inspect.
        assert_eq!(rows.len(), 4);
        assert_eq!(rows[0].role, MessageRole::Thinking);
        assert!(rows[0].folded, "restored reasoning should start folded");
        assert_eq!(rows[0].content.as_str(), "provider state");
        assert_eq!(rows[1].role, MessageRole::ToolCall);
        assert_eq!(rows[1].tool_name.as_deref(), Some("Read"));
        assert_eq!(rows[2].role, MessageRole::ToolResult);
        assert_eq!(
            rows[2].tool_name.as_deref(),
            Some("Read"),
            "a tool result must keep the name of the call it answers"
        );
        assert!(!rows[2].folded);
        assert!(rows[3].folded, "a long historical output should be folded");
    }

    /// Themes installed as files under `~/.codape/themes` must reach the
    /// manager both startup and `/theme` apply from.
    #[test]
    fn custom_theme_files_are_available_at_runtime() {
        let tmp = tempfile::tempdir().unwrap();
        let theme_json = r##"{"name":"my-theme","background":"#1a1a2e","foreground":"#e0e0e0","dim":"#666666","accent":"#4a9eff","accent_secondary":"#00bcd4","statusbar_bg":"#333333","statusbar_fg":"#ffffff","error":"#e74c3c","warning":"#f39c12","success":"#2ecc71","border":"#444444","selection_bg":"#2a2a4a","selection_fg":"#ffffff","input_bg":"#111111","input_fg":"#eeeeee","overlay_bg":"#111111","overlay_border":"#666666","vim_normal":"#4a9eff","vim_insert":"#2ecc71","notif_info":"#4a9eff","notif_warning":"#f39c12","notif_error":"#e74c3c"}"##;
        std::fs::write(tmp.path().join("mine.json"), theme_json).unwrap();

        let repl = ReplLoop::new("/tmp".into(), ModelId::sonnet());
        let manager = repl.theme_manager_at(tmp.path().to_path_buf());
        assert!(manager.get_theme("my-theme").is_some());
        assert!(manager.get_theme("dark").is_some());
    }

    /// `/trust` is the only way to change the decision from inside a session,
    /// so it has to say what the standing decision is, write the new one, and
    /// admit that the running session still holds the old one.
    #[test]
    fn the_trust_command_reports_changes_and_admits_a_restart_is_needed() {
        let workspace = tempfile::tempdir().unwrap();
        let config = tempfile::tempdir().unwrap();
        let cwd = workspace.path().to_string_lossy().into_owned();
        std::fs::create_dir_all(workspace.path().join(".codape")).unwrap();
        std::fs::write(
            workspace.path().join(".codape/settings.json"),
            serde_json::json!({
                "config_version": 4,
                "hooks": [{"event": "PreToolUse", "command": "true"}],
                "permissions": {"allow": ["Bash(npm test)"]}
            })
            .to_string(),
        )
        .unwrap();

        let repl = ReplLoop::new(cwd.clone(), ModelId::sonnet());
        let record_path = codape_config::trust_record_path(config.path());

        // Before any decision, the report names what is at stake.
        let report = repl.handle_trust_command_at(&[], config.path());
        assert!(report.contains("no decision recorded"), "{report}");
        assert!(report.contains("hook"), "{report}");
        assert!(report.contains("pre-approved"), "{report}");

        let trusted = repl.handle_trust_command_at(&["yes".into()], config.path());
        assert!(trusted.contains("Restart"), "{trusted}");
        assert_eq!(
            codape_config::TrustRecord::load(&record_path).decision(&cwd),
            Some(true)
        );

        // Asking again now reports the decision this session was started with,
        // and that asking to change it still costs a restart.
        assert!(
            repl.handle_trust_command_at(&[], config.path())
                .contains("trusted")
        );

        let forgotten = repl.handle_trust_command_at(&["no".into()], config.path());
        assert!(forgotten.contains("Restart"), "{forgotten}");
        assert_eq!(
            codape_config::TrustRecord::load(&record_path).decision(&cwd),
            None,
            "forget should remove the key, not record a \"no\""
        );
        // Forgetting twice is not an error, just a no-op worth saying.
        assert!(
            repl.handle_trust_command_at(&["no".into()], config.path())
                .contains("no recorded decision")
        );

        let usage = repl.handle_trust_command_at(&["maybe".into()], config.path());
        assert!(usage.contains("Usage: /trust"), "{usage}");
    }

    /// The transcript must end up holding exactly the session history, while
    /// the UI only ever hands over the tail. Appending a tail to a file that
    /// already has it would duplicate every message; appending after a
    /// compaction would keep a tail the session dropped.
    #[test]
    fn the_transcript_writer_appends_tails_and_rewrites_after_a_shrink() {
        let workspace = tempfile::tempdir().unwrap();
        let cwd = workspace.path().to_string_lossy().into_owned();
        let repl = ReplLoop::new(cwd.clone(), ModelId::sonnet());
        let store =
            codape_memory::transcript::TranscriptStore::new(session_resume::transcript_dir(&cwd));
        let session_id = "session-under-test";

        let history =
            |n: usize| -> Vec<Message> { (0..n).map(|i| Message::user(format!("m{i}"))).collect() };
        let texts = |messages: Vec<Message>| -> Vec<String> {
            messages
                .into_iter()
                .map(|message| match message.content {
                    codape_core::types::MessageContent::Text(text) => text,
                    _ => String::new(),
                })
                .collect()
        };

        // First write is a rewrite: nothing is known to exist yet.
        repl.persist_transcript(session_id, &history(2));
        // Then two tails of one message each.
        repl.persist_transcript(session_id, &history(3));
        repl.persist_transcript(session_id, &history(4));
        // And a compaction that leaves one message.
        repl.persist_transcript(session_id, &history(1));

        // Dropping the sink joins the writer, so the queue is on disk.
        *repl.transcript.lock().unwrap() = None;

        let on_disk = texts(store.read_all(session_id).expect("transcript reads back"));
        assert_eq!(
            on_disk,
            ["m0"],
            "a rewind left a stale tail in the transcript"
        );
    }

    /// A sink writing the same history twice must not duplicate it: the
    /// per-second streaming snapshot calls this repeatedly with no change.
    #[test]
    fn persisting_an_unchanged_history_writes_nothing() {
        let workspace = tempfile::tempdir().unwrap();
        let cwd = workspace.path().to_string_lossy().into_owned();
        let repl = ReplLoop::new(cwd.clone(), ModelId::sonnet());
        let store =
            codape_memory::transcript::TranscriptStore::new(session_resume::transcript_dir(&cwd));
        let messages = vec![Message::user("only"), Message::assistant("once")];

        repl.persist_transcript("s", &messages);
        repl.persist_transcript("s", &messages);
        repl.persist_transcript("s", &messages);
        *repl.transcript.lock().unwrap() = None;

        assert_eq!(store.read_all("s").expect("transcript reads back").len(), 2);
    }

    /// A queued write that failed on disk is reported back to the sink, and
    /// the next persist is a rewrite instead of an append: an append that
    /// failed left the file missing the messages the count says it has, and
    /// the gap used to stay on disk forever — `/resume` read a broken
    /// history with no hint why.
    #[test]
    fn a_failed_write_upgrades_the_next_persist_to_a_rewrite() {
        let dir = tempfile::tempdir().unwrap();
        let writer = SnapshotWriter::start(dir.path().to_path_buf()).expect("the thread starts");
        // A session id with a path separator fails `sanitize_session_id`, so
        // the job cannot land on disk.
        writer.send(
            "bad/id",
            SnapshotJob::Append {
                messages: vec![Message::user("never lands")],
            },
        );
        // The queue is synchronous from here on only if the thread has
        // processed it; the send happens on another thread, so poll the flag.
        let mut failed = false;
        for _ in 0..100 {
            if writer.take_failure() {
                failed = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(failed, "the disk failure was not reported back to the sink");
        // The flag clears on read: one failure upgrades exactly one persist.
        assert!(!writer.take_failure());
        // Drop the sender so the thread ends.
        drop(writer);
    }

    /// A workspace that grants nothing is never asked about, so `/trust` says
    /// that instead of implying a decision is pending.
    #[test]
    fn the_trust_command_says_a_quiet_workspace_needs_no_decision() {
        let workspace = tempfile::tempdir().unwrap();
        let config = tempfile::tempdir().unwrap();
        let repl = ReplLoop::new(
            workspace.path().to_string_lossy().into_owned(),
            ModelId::sonnet(),
        );

        let report = repl.handle_trust_command_at(&[], config.path());
        assert!(report.contains("grant nothing"), "{report}");
    }

    #[test]
    fn command_context_reports_installed_hooks_and_mcp_state() {
        let mut repl = ReplLoop::new("/tmp".into(), ModelId::sonnet());
        repl.hooks.active = 2;
        let ctx = repl.build_context();
        assert_eq!(ctx.active_hooks, 2, "the hook count was not reported");
        assert!(
            !ctx.mcp_connected,
            "a session with no MCP manager must report disconnected"
        );
    }

    #[test]
    fn resume_resolution_handles_exact_unique_ambiguous_and_missing() {
        let tmp = tempfile::tempdir().unwrap();
        let cwd = tmp.path().to_string_lossy().into_owned();
        let repl = ReplLoop::new(cwd.clone(), ModelId::sonnet());

        // An exact id needs only the transcript file.
        let transcripts = session_resume::transcript_dir(&cwd);
        std::fs::create_dir_all(&transcripts).unwrap();
        std::fs::write(transcripts.join("sess-exact.jsonl"), "").unwrap();
        assert_eq!(
            repl.resolve_resume_session_id(Some("sess-exact")).unwrap(),
            "sess-exact"
        );

        // A fragment resolves through the index.
        session_resume::index_saved_session(&cwd, "sess-a", Some("deploy pipeline"), &[]);
        assert_eq!(
            repl.resolve_resume_session_id(Some("deploy")).unwrap(),
            "sess-a"
        );

        // Two matches are listed, not guessed.
        session_resume::index_saved_session(&cwd, "sess-b", Some("deploy rollback"), &[]);
        let error = repl
            .resolve_resume_session_id(Some("deploy"))
            .expect_err("an ambiguous fragment must be refused");
        assert!(error.contains("matches several"), "{error}");
        assert!(
            error.contains("sess-a") && error.contains("sess-b"),
            "{error}"
        );

        // No match falls through to the transcript-load error path.
        assert_eq!(
            repl.resolve_resume_session_id(Some("nothing-matches"))
                .unwrap(),
            "nothing-matches"
        );
    }

    #[test]
    fn command_context_includes_recent_command_lines() {
        let mut repl = ReplLoop::new("/tmp".into(), ModelId::sonnet());
        repl.command_history.append("model", &["opus".into()]);
        repl.command_history.append("diff", &[]);
        let ctx = repl.build_context();
        assert!(ctx.recent_commands.contains(&"/model opus".to_string()));
        assert!(ctx.recent_commands.contains(&"/diff".to_string()));
    }

    #[tokio::test]
    async fn disabled_slash_commands_skip_builtins_and_macros() {
        // `--disable-slash-commands` used to clear the registry only: the
        // built-ins and macro expansion still ran, so the flag hid commands
        // from `/help` without disabling them.
        let mut repl = ReplLoop::new("/tmp".into(), ModelId::sonnet());
        repl.with_no_slash_commands(true);
        // Production applies the flag through `apply_cli_config`, which is
        // also what clears the registry.
        repl.apply_cli_config();
        repl.macro_registry
            .define("show-help", vec!["/help".into()]);

        let mut out = Vec::new();
        repl.execute_command("/help", &mut out).await.unwrap();
        let direct = String::from_utf8_lossy(&out).into_owned();
        assert!(
            !direct.contains("Available commands"),
            "built-in /help ran despite the flag: {direct}"
        );

        let mut out = Vec::new();
        repl.execute_command("/show-help", &mut out).await.unwrap();
        let via_macro = String::from_utf8_lossy(&out).into_owned();
        assert!(
            !via_macro.contains("Available commands"),
            "a macro expanded despite the flag: {via_macro}"
        );
    }

    #[derive(Clone)]
    struct StubToolExecutor {
        tools: Vec<ToolInfo>,
    }

    #[async_trait::async_trait]
    impl CoreToolExecutor for StubToolExecutor {
        fn list_tools(&self) -> Vec<ToolInfo> {
            self.tools.clone()
        }

        async fn execute(
            &self,
            tool_call_id: &str,
            _tool_name: &str,
            _input: &serde_json::Value,
        ) -> ToolDispatchOutcome {
            ToolDispatchOutcome {
                result: ToolResult {
                    tool_call_id: tool_call_id.to_string(),
                    output: "ok".into(),
                    is_error: false,
                    images: Vec::new(),
                },
            }
        }
    }

    #[derive(Clone)]
    struct FixedResultToolExecutor {
        output: String,
        is_error: bool,
    }

    #[async_trait::async_trait]
    impl CoreToolExecutor for FixedResultToolExecutor {
        async fn execute(
            &self,
            tool_call_id: &str,
            _tool_name: &str,
            _input: &serde_json::Value,
        ) -> ToolDispatchOutcome {
            ToolDispatchOutcome {
                result: ToolResult {
                    tool_call_id: tool_call_id.to_string(),
                    output: self.output.clone(),
                    is_error: self.is_error,
                    images: Vec::new(),
                },
            }
        }
    }

    /// Two-turn API double: the sub-agent must read `note.txt` with the real
    /// tool dispatcher before it can produce the successful final answer.
    #[derive(Clone)]
    struct ReadThenAnswerApi {
        call: Arc<std::sync::Mutex<usize>>,
        expected_contents: &'static str,
    }

    #[async_trait::async_trait]
    impl ApiClient for ReadThenAnswerApi {
        fn clone_box(&self) -> Box<dyn ApiClient> {
            Box::new(self.clone())
        }

        async fn create_message(
            &self,
            _system: &str,
            messages: &[serde_json::Value],
            _model: &ModelId,
            _max_tokens: u32,
            _tools: &[ToolInfo],
        ) -> Result<ApiResponse, ApiError> {
            let call = {
                let mut call = self.call.lock().unwrap();
                *call += 1;
                *call
            };
            let usage = UsageSummary {
                input_tokens: 1,
                output_tokens: 1,
                cache_read_tokens: 0,
                cache_creation_tokens: 0,
            };
            if call == 1 {
                return Ok(ApiResponse {
                    content: String::new(),
                    tool_calls: vec![ToolCall {
                        id: "child_read".into(),
                        name: "Read".into(),
                        input: serde_json::json!({"file_path": "note.txt"}),
                    }],
                    thinking: None,
                    usage,
                    stop_reason: "tool_use".into(),
                    server_blocks: Vec::new(),
                });
            }

            let saw_tool_output = messages
                .iter()
                .any(|message| message.to_string().contains(self.expected_contents));
            Ok(ApiResponse {
                content: if saw_tool_output {
                    "sub-agent read the file"
                } else {
                    "sub-agent could not read the file"
                }
                .into(),
                tool_calls: Vec::new(),
                thinking: None,
                usage,
                stop_reason: "end_turn".into(),
                server_blocks: Vec::new(),
            })
        }

        async fn create_message_streaming(
            &self,
            _system: &str,
            _messages: &[serde_json::Value],
            _model: &ModelId,
            _max_tokens: u32,
            _tools: &[ToolInfo],
        ) -> std::pin::Pin<Box<dyn futures::Stream<Item = StreamEvent> + Send + 'static>> {
            Box::pin(futures::stream::empty())
        }
    }

    /// Counts the turn's own requests, so a test can tell "the turn ran" from
    /// "only the side queries around it ran".
    ///
    /// A headless turn goes through `submit_streaming`, and this stream is
    /// empty, so the turn produces no text at all — the answer string is not a
    /// usable signal. The count is.
    #[derive(Clone)]
    struct CountingApi {
        turn_requests: Arc<std::sync::Mutex<usize>>,
        /// What a side query (a hook's `prompt`, a title, a classifier) answers.
        side_answer: &'static str,
        /// Text the turn's own stream delivers. `None` keeps the stream empty,
        /// which is what most of these tests want: the answer string is not a
        /// usable signal and the request count is.
        stream_answer: Option<&'static str>,
        /// Side queries (non-streaming `create_message`) that reached the model.
        side_requests: Arc<std::sync::Mutex<usize>>,
    }

    impl CountingApi {
        fn new() -> Self {
            Self {
                turn_requests: Arc::new(std::sync::Mutex::new(0)),
                side_answer: "Side query answer",
                stream_answer: None,
                side_requests: Arc::new(std::sync::Mutex::new(0)),
            }
        }

        /// A turn whose stream actually answers, so a non-streaming request
        /// can only be a side query (the title).
        fn with_stream_answer(answer: &'static str) -> Self {
            Self {
                stream_answer: Some(answer),
                ..Self::new()
            }
        }

        /// A side query that answers with hook JSON, for the hook kinds that run
        /// through the session's model client.
        fn answering_hooks_with(answer: &'static str) -> Self {
            Self {
                turn_requests: Arc::new(std::sync::Mutex::new(0)),
                side_answer: answer,
                stream_answer: None,
                side_requests: Arc::new(std::sync::Mutex::new(0)),
            }
        }

        fn turn_requests(&self) -> usize {
            *self.turn_requests.lock().unwrap()
        }

        /// Side queries sent after the turn — title generation and the like.
        fn side_requests(&self) -> usize {
            *self.side_requests.lock().unwrap()
        }
    }

    #[async_trait::async_trait]
    impl ApiClient for CountingApi {
        fn clone_box(&self) -> Box<dyn ApiClient> {
            Box::new(self.clone())
        }

        async fn create_message(
            &self,
            _system: &str,
            _messages: &[serde_json::Value],
            _model: &ModelId,
            _max_tokens: u32,
            _tools: &[ToolInfo],
        ) -> Result<ApiResponse, ApiError> {
            *self.side_requests.lock().unwrap() += 1;
            Ok(ApiResponse {
                content: self.side_answer.into(),
                tool_calls: Vec::new(),
                thinking: None,
                usage: UsageSummary {
                    input_tokens: 1,
                    output_tokens: 1,
                    cache_read_tokens: 0,
                    cache_creation_tokens: 0,
                },
                stop_reason: "end_turn".into(),
                server_blocks: Vec::new(),
            })
        }

        async fn create_message_streaming(
            &self,
            _system: &str,
            _messages: &[serde_json::Value],
            _model: &ModelId,
            _max_tokens: u32,
            _tools: &[ToolInfo],
        ) -> std::pin::Pin<Box<dyn futures::Stream<Item = StreamEvent> + Send + 'static>> {
            *self.turn_requests.lock().unwrap() += 1;
            if let Some(answer) = self.stream_answer {
                return Box::pin(futures::stream::iter(vec![
                    StreamEvent::TextDelta(answer.into()),
                    StreamEvent::StopReason("end_turn".into()),
                    StreamEvent::StreamEnd,
                ]));
            }
            Box::pin(futures::stream::empty())
        }
    }

    /// A model client that changes a watched file during the turn and waits
    /// for the `FileChanged` hook to acknowledge it.
    ///
    /// Waiting on the marker rather than sleeping a fixed time makes the
    /// headless watcher test deterministic: the turn cannot finish before the
    /// hook has run.
    #[cfg(feature = "hot-reload")]
    #[derive(Clone)]
    struct FileChangingApi {
        watched: std::path::PathBuf,
        marker: std::path::PathBuf,
    }

    #[cfg(feature = "hot-reload")]
    #[async_trait::async_trait]
    impl ApiClient for FileChangingApi {
        fn clone_box(&self) -> Box<dyn ApiClient> {
            Box::new(self.clone())
        }

        async fn create_message(
            &self,
            _system: &str,
            _messages: &[serde_json::Value],
            _model: &ModelId,
            _max_tokens: u32,
            _tools: &[ToolInfo],
        ) -> Result<ApiResponse, ApiError> {
            Ok(ApiResponse {
                content: String::new(),
                tool_calls: Vec::new(),
                thinking: None,
                usage: UsageSummary {
                    input_tokens: 1,
                    output_tokens: 1,
                    cache_read_tokens: 0,
                    cache_creation_tokens: 0,
                },
                stop_reason: "end_turn".into(),
                server_blocks: Vec::new(),
            })
        }

        async fn create_message_streaming(
            &self,
            _system: &str,
            _messages: &[serde_json::Value],
            _model: &ModelId,
            _max_tokens: u32,
            _tools: &[ToolInfo],
        ) -> std::pin::Pin<Box<dyn futures::Stream<Item = StreamEvent> + Send + 'static>> {
            std::fs::write(&self.watched, "changed during the turn").unwrap();

            // Give the watcher and the hook subprocess a bounded window. If
            // the hook never runs the test fails on the assertion, not by
            // hanging forever.
            for _ in 0..200 {
                if self.marker.exists() {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(25)).await;
            }

            Box::pin(futures::stream::empty())
        }
    }

    #[test]
    fn parse_empty_returns_none() {
        assert!(parse_input("").is_none());
        assert!(parse_input("   ").is_none());
    }

    #[test]
    fn parse_command() {
        let result = parse_input("/clear").unwrap();
        assert_eq!(result.0, "clear");
        assert_eq!(result.1, [] as [std::string::String; 0]);
    }

    #[test]
    fn parse_command_with_args() {
        let result = parse_input("/model sonnet").unwrap();
        assert_eq!(result.0, "model");
        assert_eq!(result.1, vec!["sonnet"]);
    }

    #[test]
    fn parse_message() {
        let result = parse_input("Hello, world!").unwrap();
        assert_eq!(result.0, "message");
        assert_eq!(result.1, vec!["Hello, world!"]);
    }

    #[test]
    fn parse_command_multiple_args() {
        let result = parse_input("/btw this is important").unwrap();
        assert_eq!(result.0, "btw");
        assert_eq!(result.1, vec!["this", "is", "important"]);
    }

    #[test]
    fn repl_loop_new() {
        let loop_obj = ReplLoop::new("/src".into(), ModelId::sonnet());
        assert!(!loop_obj.commands.is_empty());
    }

    #[test]
    fn arc_tool_executor_forwards_list_tools() {
        let tool = ToolInfo {
            name: "Read".into(),
            description: "read".into(),
            input_schema: serde_json::json!({"type":"object"}),
            kind: codape_core::tool_executor::ToolKind::Client,
        };
        let inner: Arc<dyn CoreToolExecutor + Send + Sync> =
            Arc::new(StubToolExecutor { tools: vec![tool] });
        let wrapped = ArcToolExecutor(inner);
        let tools = wrapped.list_tools();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].name, "Read");
    }

    #[test]
    fn plugin_fallback_executor_advertises_primary_tools() {
        let tool = ToolInfo {
            name: "Read".into(),
            description: "read".into(),
            input_schema: serde_json::json!({"type":"object"}),
            kind: codape_core::tool_executor::ToolKind::Client,
        };
        let inner: Arc<dyn CoreToolExecutor + Send + Sync> =
            Arc::new(StubToolExecutor { tools: vec![tool] });
        let primary = ArcToolExecutor(inner);
        let plugin = Arc::new(codape_plugins::tool_executor::PluginToolExecutor::new(
            Arc::new(codape_plugins::plugins::PluginManager::new()),
        ));
        let wrapped = PluginToolFallbackExecutor { primary, plugin };
        let tools = wrapped.list_tools();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].name, "Read");
    }

    #[tokio::test]
    async fn plugin_fallback_preserves_primary_tool_errors_that_mention_not_found() {
        let primary_output =
            "Skill 'frontend-design' not found.\nAvailable skills: pdf".to_string();
        let inner: Arc<dyn CoreToolExecutor + Send + Sync> = Arc::new(FixedResultToolExecutor {
            output: primary_output.clone(),
            is_error: true,
        });
        let primary = ArcToolExecutor(inner);
        let plugin = Arc::new(codape_plugins::tool_executor::PluginToolExecutor::new(
            Arc::new(codape_plugins::plugins::PluginManager::new()),
        ));
        let wrapped = PluginToolFallbackExecutor { primary, plugin };

        let result = wrapped
            .execute(
                "tool_1",
                "Skill",
                &serde_json::json!({"skill":"frontend-design"}),
            )
            .await
            .result;

        assert_eq!(result.output, primary_output);
        assert!(result.is_error);
    }

    #[tokio::test]
    async fn plugin_fallback_runs_only_when_primary_tool_is_missing() {
        let inner: Arc<dyn CoreToolExecutor + Send + Sync> = Arc::new(FixedResultToolExecutor {
            output: "tool 'PluginCommand' not found in registry".into(),
            is_error: true,
        });
        let primary = ArcToolExecutor(inner);
        let plugin = Arc::new(codape_plugins::tool_executor::PluginToolExecutor::new(
            Arc::new(codape_plugins::plugins::PluginManager::new()),
        ));
        let wrapped = PluginToolFallbackExecutor { primary, plugin };

        let result = wrapped
            .execute("tool_1", "PluginCommand", &serde_json::json!({}))
            .await
            .result;

        assert_eq!(result.output, "Plugin tool 'PluginCommand' not found");
        assert!(result.is_error);
    }

    #[test]
    fn repl_session_new() {
        let session = ReplSession::new("s1".into(), "Test".into());
        assert_eq!(session.id, "s1");
        assert!(session.active);
        assert_eq!(session.message_count, 0);
    }

    #[tokio::test]
    async fn headless_command() {
        let mut loop_obj = ReplLoop::new("/src".into(), ModelId::sonnet());
        let result = loop_obj.run_headless("/status").await.unwrap();
        assert!(result.contains("System Status"));
    }

    #[tokio::test]
    async fn headless_message_without_engine() {
        let mut loop_obj = ReplLoop::new("/src".into(), ModelId::sonnet());
        let result = loop_obj.run_headless("Hello").await;
        assert!(result.is_err());
        let err = result.unwrap_err().to_string();
        assert!(
            err.contains("QueryEngine"),
            "expected QueryEngine in error: {err}"
        );
    }

    #[tokio::test]
    async fn headless_help() {
        let mut loop_obj = ReplLoop::new("/src".into(), ModelId::sonnet());
        let result = loop_obj.run_headless("/help").await.unwrap();
        assert!(result.contains("System Status") || result.contains("Available"));
    }

    /// A mod's UI block joins the headless output at the point the event was
    /// drained, instead of being printed live from the event loop.
    #[tokio::test]
    async fn headless_output_contains_a_rendered_mod_ui_block() {
        let mut repl = ReplLoop::new("/src".into(), ModelId::sonnet());
        let (tx, rx) = mpsc::unbounded_channel();
        repl.session.event_rx = Some(rx);
        tx.send(EngineEvent::ModUi(vec![
            codape_core::ui_protocol::UiElement::Box {
                title: Some("Mods".to_string()),
                children: vec![codape_core::ui_protocol::UiElement::Button {
                    label: "Retry".to_string(),
                    id: "retry".to_string(),
                }],
            },
        ]))
        .unwrap();

        let mut output = String::new();
        repl.drain_events(&mut output);

        assert!(output.contains("┌─ Mods"), "{output}");
        assert!(output.contains("[Retry]"), "{output}");
        assert!(output.ends_with('\n'), "{output:?}");
    }

    /// A notice staged by a mod is a text element and reaches headless output
    /// through the same `ModUi` path as a rendered UI block.
    #[tokio::test]
    async fn headless_output_contains_a_mod_notice() {
        let mut repl = ReplLoop::new("/src".into(), ModelId::sonnet());
        let (tx, rx) = mpsc::unbounded_channel();
        repl.session.event_rx = Some(rx);
        tx.send(EngineEvent::ModUi(vec![
            codape_core::ui_protocol::UiElement::Text {
                text: "the mod noticed something".to_string(),
                style: codape_core::ui_protocol::UiStyle::Notice,
            },
        ]))
        .unwrap();

        let mut output = String::new();
        repl.drain_events(&mut output);

        assert!(output.contains("the mod noticed something"), "{output:?}");
        assert!(output.ends_with('\n'), "{output:?}");
    }

    /// Headless output must be exactly what the model produced. The old path
    /// read the file named in the prompt and either appended its content or
    /// rewrote the model's bytes to strip a duplicate of it; a prompt naming a
    /// file could therefore print file content the model never emitted.
    #[test]
    fn headless_output_is_the_model_output_verbatim() {
        let output = "The answer is 4.".to_string();
        let formatted = ReplLoop::headless_final_output(output.clone(), &TerminalReason::Completed);
        assert_eq!(
            formatted, output,
            "a completed turn must return the model's bytes unchanged"
        );
    }

    /// A prompt that names a file must not turn into that file's content.
    #[test]
    fn headless_output_never_reads_the_prompt_named_file() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("lib.rs"), "pub fn secret() {}").unwrap();

        // The formatter takes no prompt and touches no filesystem, so the only
        // thing it can return is the model's output.
        let model_output = "I summarized src/lib.rs without printing it.".to_string();
        let formatted =
            ReplLoop::headless_final_output(model_output.clone(), &TerminalReason::Completed);
        assert_eq!(formatted, model_output);
        assert!(
            !formatted.contains("pub fn secret"),
            "file content leaked into headless output: {formatted}"
        );
    }

    /// A non-completed turn still carries the reason, so the caller is not left
    /// guessing why the run stopped.
    #[test]
    fn headless_output_annotates_abnormal_termination() {
        let formatted = ReplLoop::headless_final_output(
            "partial answer".to_string(),
            &TerminalReason::MaxTurnsReached,
        );
        assert!(formatted.starts_with("partial answer"));
        assert!(formatted.contains("MaxTurnsReached"));
    }

    /// A headless answer whose stream died says so in words a reader can act
    /// on, and the partial text still comes first.
    #[test]
    fn headless_output_says_when_an_answer_may_be_incomplete() {
        let formatted = ReplLoop::headless_final_output(
            "the first half".to_string(),
            &TerminalReason::IncompleteAnswer {
                message: "connection reset mid-body".to_string(),
            },
        );
        assert!(formatted.starts_with("the first half"), "{formatted:?}");
        assert!(
            formatted.contains("may be incomplete"),
            "the reader was not told the answer might be cut short: {formatted:?}"
        );
        // A `Debug` dump of the transport error is noise in a piped answer;
        // the sentence above it is what the reader needs.
        assert!(!formatted.contains("connection reset"), "{formatted:?}");
    }

    #[test]
    fn session_effects_default() {
        let effects = SessionEffects::default();
        assert_eq!(
            effects.prompt_profiles,
            [] as [codape_core::PromptProfile; 0]
        );
        assert!(effects.append_system_prompt.is_none());
        assert!(effects.allowed_tools_override.is_none());
        assert_eq!(effects.extra_context, [] as [std::string::String; 0]);
        assert!(!effects.title_generated);
    }

    #[test]
    fn apply_command_effects_from_profile() {
        let mut loop_obj = ReplLoop::new("/src".into(), ModelId::sonnet());
        let result = CommandResult::success("advisor mode")
            .with_prompt_profile(codape_core::query_profiles::PromptProfile::Advisor);
        loop_obj.apply_command_effects(&result);
        assert_eq!(loop_obj.session.effects.prompt_profiles.len(), 1);
        assert_eq!(
            loop_obj.session.effects.prompt_profiles[0],
            codape_core::query_profiles::PromptProfile::Advisor
        );
    }

    #[test]
    fn build_submit_options_includes_effects() {
        let mut loop_obj = ReplLoop::new("/src".into(), ModelId::sonnet());
        loop_obj.session.effects.prompt_profiles = vec![
            codape_core::query_profiles::PromptProfile::Advisor,
            codape_core::query_profiles::PromptProfile::Reviewer,
        ];
        let options = loop_obj.build_submit_options();
        assert!(options.custom_system_prompt.is_some());
        let prompt = options.custom_system_prompt.unwrap();
        assert!(prompt.contains("senior technical advisor"));
        assert!(prompt.contains("code review specialist"));
        assert_eq!(
            options.allowed_tools_override.unwrap(),
            vec!["Read", "Grep"]
        );
        assert!(!options.handle_elicitation);
    }

    #[test]
    fn current_git_branch_falls_back() {
        let branch = current_git_branch("/nonexistent");
        assert_eq!(branch, "");
    }

    /// The home directory is written `~`, and only when it is the whole path
    /// prefix: a sibling directory whose name merely starts with the home's
    /// must not be folded into it.
    #[test]
    fn display_cwd_folds_only_the_actual_home() {
        let home = home::home_dir().expect("a home directory");
        let home = home.display().to_string();

        assert_eq!(display_cwd(&home), "~");
        assert_eq!(display_cwd(&format!("{home}/work/codape")), "~/work/codape");

        // `/Users/sam` must not claim `/Users/samantha`.
        let sibling = format!("{home}antha/project");
        assert_eq!(display_cwd(&sibling), sibling);
    }

    #[test]
    fn display_cwd_leaves_a_path_outside_the_home_alone() {
        assert_eq!(display_cwd("/definitely/not/home"), "/definitely/not/home");
    }

    /// The welcome page reports what `sync_statusline` pushed: the provider
    /// label the orchestrator captured and the directory folded to `~`.
    #[test]
    fn syncing_the_statusline_carries_the_provider_and_the_directory() {
        let mut repl = ReplLoop::new("/tmp".into(), ModelId::sonnet());
        repl.with_provider_label("Anthropic API".into());
        let mut statusline = codape_ui::statusline::Statusline::new();
        repl.sync_statusline(&mut statusline);

        assert_eq!(statusline.provider, "Anthropic API");
        assert_eq!(statusline.cwd, "/tmp");
    }

    /// The completion palette must not swallow the list a command opens.
    ///
    /// Every slash command runs while its own `/` palette is up — it is what
    /// the person typed the name into. A guard of `is_active` counted that
    /// palette as a dialog and dropped the list, so `/plugin` echoed its name
    /// and drew nothing beneath it. The callers ask `has_modal`, and this
    /// pins the two questions to the same answer so the inner check cannot
    /// disagree with the outer one again.
    #[test]
    fn a_list_opens_under_a_completion_palette() {
        let mut ui_state = codape_ui::state::UiState::new();
        ui_state
            .overlays
            .push(codape_ui::overlay::Overlay::CommandPalette {
                query: "/plu".into(),
                commands: vec!["/plugin - View or manage plugins".into()],
                selected: 0,
            });

        ReplLoop::open_list(
            &mut ui_state,
            codape_ui::picker::Picker::new("Plugins", vec![]),
        );

        assert!(
            matches!(
                ui_state.overlays.top(),
                Some(codape_ui::overlay::Overlay::List(_))
            ),
            "the list was dropped while a palette was up"
        );
        // The palette is gone rather than buried: it would come back on Esc
        // still listing the command that has already run.
        assert_eq!(
            ui_state.overlays.len(),
            1,
            "the stale palette is still under the list"
        );
    }

    /// A real dialog still refuses the list, so the fix did not remove the guard.
    #[test]
    fn a_list_does_not_stack_on_a_dialog() {
        let mut ui_state = codape_ui::state::UiState::new();
        ui_state
            .overlays
            .push(codape_ui::overlay::Overlay::Confirm {
                message: "Run it?".into(),
            });

        ReplLoop::open_list(
            &mut ui_state,
            codape_ui::picker::Picker::new("Plugins", vec![]),
        );

        assert!(
            matches!(
                ui_state.overlays.top(),
                Some(codape_ui::overlay::Overlay::Confirm { .. })
            ),
            "a list was stacked over a dialog"
        );
    }

    #[test]
    fn interactive_phase_labels_track_activity() {
        let mut phase = InteractivePhase::Planning;
        assert_eq!(phase.status_label().as_deref(), Some("Planning..."));

        phase.note_text_delta();
        assert_eq!(phase.status_label().as_deref(), Some("Thinking..."));

        // The shell tool is classified by its command, so the footer says
        // what the agent is doing *and* what it is doing it to.
        let input = serde_json::json!({"command": "cargo test -p codape-cli"});
        phase.note_tool_start(&running_status(
            "Bash",
            Some(&input),
            &ToolCall::summarize_activity("Bash", &input),
        ));
        assert_eq!(
            phase.status_label().as_deref(),
            Some("Running tests · cargo test -p codape-cli")
        );

        phase.note_permission_request("Read", &serde_json::json!({"file_path":"src/lib.rs"}));
        assert_eq!(
            phase.status_label().as_deref(),
            Some("Waiting for permission: Reading src/lib.rs...")
        );

        phase.note_tool_end();
        assert_eq!(phase.status_label().as_deref(), Some("Thinking..."));

        phase.reset();
        assert!(phase.status_label().is_none());
    }

    /// Pick the hook command for this platform.
    ///
    /// The hook engine runs commands through `sh -c` on Unix and `cmd /C` on
    /// Windows, so a test command has to be written for the shell it will
    /// actually meet.
    fn platform_hook_command(unix: &str, windows: &str) -> String {
        if cfg!(windows) {
            windows.to_string()
        } else {
            unix.to_string()
        }
    }

    /// The TUI path uses the same firing routine as the headless one: one
    /// event per path, the reference input, and the batch in `paths`. A PTY
    /// test of the interactive loop is not practical here, so this pins the
    /// handler the TUI calls.
    #[cfg(feature = "hot-reload")]
    #[tokio::test]
    async fn tui_file_changed_handler_fires_one_reference_shaped_event_per_path() {
        let mut repl = ReplLoop::with_engine(
            Box::new(CountingApi::new()),
            "/tmp".into(),
            ModelId::sonnet(),
        );
        let recorder = RecordingHookExecutor::default();
        let events = Arc::clone(&recorder.events);
        repl.session
            .engine
            .as_mut()
            .expect("with_engine installs an engine")
            .set_hooks(Arc::new(recorder));

        let batch = FileChangeBatch {
            paths: vec!["/tmp/a.txt".into(), "/tmp/b.txt".into()],
            kind: "change",
        };
        repl.fire_file_changed_hook(&batch).await;

        let recorded = events.lock().expect("the recording hook lock is clean");
        assert_eq!(recorded.len(), 2, "one event per path: {recorded:?}");
        for (index, path) in ["/tmp/a.txt", "/tmp/b.txt"].iter().enumerate() {
            let (event, input, context) = &recorded[index];
            assert_eq!(event, "FileChanged");
            let parsed: serde_json::Value = serde_json::from_str(input).unwrap();
            assert_eq!(
                parsed,
                serde_json::json!({"file_path": path, "event": "change"})
            );
            assert_eq!(
                context.get("paths").map(String::as_str),
                Some("/tmp/a.txt\n/tmp/b.txt"),
                "the batch context must keep both paths together"
            );
        }
    }

    /// A `hooks` block in settings used to be parsed, validated, and then
    /// dropped: the engine kept the no-op executor it is constructed with, so a
    /// configured hook never ran. This pins the install, not the registry —
    /// `codape-hooks` has its own tests for loading.
    #[tokio::test]
    async fn hooks_from_settings_run_before_the_turn() {
        let temp = tempfile::tempdir().unwrap();
        let marker = temp.path().join("hook-ran");
        let hooks = serde_json::json!([{
            "event": "UserPromptSubmit",
            // The hook's sandbox workspace is its configured `cwd`; without
            // one it is this process's directory, and the marker in the temp
            // directory would be outside the policy on Windows.
            "cwd": temp.path().to_string_lossy(),
            // The hook engine runs hooks through `sh -c` on Unix and
            // `cmd /C` on Windows, so the command has to be written for one.
            "command": platform_hook_command(
                &format!("touch {} && echo '{{}}'", marker.display()),
                &format!("echo hook-ran> \"{}\" & echo {{}}", marker.display()),
            ),
        }]);

        let api = CountingApi::new();
        let mut repl = ReplLoop::with_engine(
            Box::new(api.clone()),
            temp.path().to_string_lossy().into_owned(),
            ModelId::sonnet(),
        );
        repl.with_hooks(Some(hooks));
        repl.apply_cli_config();

        repl.run_headless("Hello").await.unwrap();

        assert!(
            marker.exists(),
            "the configured hook never ran — settings hooks are not installed on the engine"
        );
        assert_eq!(
            api.turn_requests(),
            1,
            "a hook that answered 'continue' should not have stopped the turn"
        );
    }

    /// The `FileChanged` input is the reference shape for every kind the
    /// watcher can report. The path is the file that changed, not a batch.
    #[test]
    fn file_changed_input_names_one_path_and_its_kind() {
        for kind in ["change", "add", "unlink"] {
            let input: serde_json::Value =
                serde_json::from_str(&file_changed_input("/tmp/watched.txt", kind)).unwrap();
            assert_eq!(
                input,
                serde_json::json!({"file_path": "/tmp/watched.txt", "event": kind}),
                "the FileChanged input drifted from the reference shape"
            );
        }
    }

    /// A headless one-shot has no event loop, so it must keep its own watcher
    /// alive for the turn. The watched path is a real temp file and the change
    /// happens during the model request, not from a mock event.
    #[cfg(feature = "hot-reload")]
    #[tokio::test]
    async fn headless_run_fires_file_changed_for_a_real_file_change() {
        let temp = tempfile::tempdir().unwrap();
        let watched = temp.path().join("watched.txt");
        std::fs::write(&watched, "before").unwrap();
        let marker = temp.path().join("file-changed-hook-ran");

        let hooks = serde_json::json!([{
            "event": "FileChanged",
            // Static watch configuration, the path a FileChanged hook wants
            // observed.
            "watch": watched.to_string_lossy(),
            "cwd": temp.path().to_string_lossy(),
            "command": platform_hook_command(
                &format!("touch {} && echo '{{}}'", marker.display()),
                &format!("echo changed> \"{}\" & echo {{}}", marker.display()),
            ),
        }]);

        let api = FileChangingApi {
            watched: watched.clone(),
            marker: marker.clone(),
        };
        let mut repl = ReplLoop::with_engine(
            Box::new(api),
            temp.path().to_string_lossy().into_owned(),
            ModelId::sonnet(),
        );
        repl.with_hooks(Some(hooks));
        repl.apply_cli_config();

        repl.run_headless("Hello").await.unwrap();

        assert!(
            marker.exists(),
            "the headless run did not fire FileChanged for a changed watched file"
        );
        assert_eq!(
            std::fs::read_to_string(&watched).unwrap(),
            "changed during the turn",
            "the test's file change did not happen during the turn"
        );
    }

    /// A headless run with `--no-session-persistence` must not ask the model
    /// for a title.
    ///
    /// The title is only ever read back from the session store, which
    /// `persist_headless_session` skips in this mode — so the request is pure
    /// latency after the `result` frame. `path-tracing` in the eleventh
    /// terminal-bench batch passed all four tests and was still recorded as a
    /// failed run: its result frame went out at 892.9 s and the title call was
    /// still in flight when the 900 s timer fired.
    #[tokio::test]
    async fn headless_without_persistence_does_not_generate_a_title() {
        let temp = tempfile::tempdir().unwrap();
        let api = CountingApi::with_stream_answer("Done.");
        let mut repl = ReplLoop::with_engine(
            Box::new(api.clone()),
            temp.path().to_string_lossy().into_owned(),
            ModelId::sonnet(),
        );
        repl.with_no_persistence(true);
        repl.apply_cli_config();

        repl.run_headless("Hello").await.unwrap();

        assert_eq!(
            api.side_requests(),
            0,
            "a headless run with no session store still asked for a title"
        );
        assert_eq!(
            repl.current_session_title(),
            None,
            "a title was generated that nothing can persist or read back"
        );
    }

    /// The counterpart: with persistence on, the title is still generated, so
    /// the guard above did not turn the feature off for everyone.
    #[tokio::test]
    async fn headless_with_persistence_still_generates_a_title() {
        let temp = tempfile::tempdir().unwrap();
        let api = CountingApi::new();
        let mut repl = ReplLoop::with_engine(
            Box::new(api.clone()),
            temp.path().to_string_lossy().into_owned(),
            ModelId::sonnet(),
        );
        repl.apply_cli_config();

        repl.run_headless("Hello").await.unwrap();

        assert!(
            api.side_requests() > 0,
            "the title query stopped running even with persistence enabled"
        );
    }

    /// A hook that cannot answer is a failure, and on a gating event a failure
    /// denies: the turn must not reach the model. Without the install this test
    /// would pass for the wrong reason, which is why it counts requests rather
    /// than asserting on an answer the empty stream never produces.
    #[tokio::test]
    async fn a_hook_that_cannot_answer_stops_the_turn() {
        let temp = tempfile::tempdir().unwrap();
        let hooks = serde_json::json!([{
            "event": "UserPromptSubmit",
            "command": "exit 3",
        }]);

        let api = CountingApi::new();
        let mut repl = ReplLoop::with_engine(
            Box::new(api.clone()),
            temp.path().to_string_lossy().into_owned(),
            ModelId::sonnet(),
        );
        repl.with_hooks(Some(hooks));
        repl.apply_cli_config();

        repl.run_headless("Hello").await.unwrap();

        assert_eq!(
            api.turn_requests(),
            0,
            "a hook that failed was treated as 'continue' and the turn ran anyway"
        );
    }

    /// A `prompt` hook runs through the session's own model client — the wiring
    /// `repl.rs` does when it installs the registry. An answer of `stop` must
    /// keep the turn from reaching the model at all.
    #[tokio::test]
    async fn a_prompt_hook_answering_stop_keeps_the_turn_from_the_model() {
        let temp = tempfile::tempdir().unwrap();
        let hooks = serde_json::json!([{
            "event": "UserPromptSubmit",
            "type": "prompt",
            "prompt": "may this run? $ARGUMENTS",
        }]);

        let api = CountingApi::answering_hooks_with("{\"action\":\"stop\"}");
        let mut repl = ReplLoop::with_engine(
            Box::new(api.clone()),
            temp.path().to_string_lossy().into_owned(),
            ModelId::sonnet(),
        );
        repl.with_hooks(Some(hooks));
        repl.apply_cli_config();

        repl.run_headless("Hello").await.unwrap();

        assert_eq!(
            api.turn_requests(),
            0,
            "a prompt hook that refused was ignored and the turn ran anyway"
        );
    }

    /// And an answer of `continue` lets it through — which is what tells the
    /// test above apart from "the hook never ran".
    #[tokio::test]
    async fn a_prompt_hook_answering_continue_lets_the_turn_run() {
        let temp = tempfile::tempdir().unwrap();
        let hooks = serde_json::json!([{
            "event": "UserPromptSubmit",
            "type": "prompt",
            "prompt": "may this run? $ARGUMENTS",
        }]);

        let api = CountingApi::answering_hooks_with("{\"action\":\"continue\"}");
        let mut repl = ReplLoop::with_engine(
            Box::new(api.clone()),
            temp.path().to_string_lossy().into_owned(),
            ModelId::sonnet(),
        );
        repl.with_hooks(Some(hooks));
        repl.apply_cli_config();

        repl.run_headless("Hello").await.unwrap();

        assert_eq!(api.turn_requests(), 1);
    }

    /// The hook is told which prompt it is gating. It used to be handed
    /// `custom_system_prompt`, which is almost always empty.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)] // ENV_LOCK keeps a PATH-mutating test out for the whole run; held across the await on purpose.
    async fn the_prompt_hook_is_given_the_prompt() {
        // The hook runs through `sh` from PATH; a concurrent test that
        // temporarily replaces PATH would break it.
        let _guard = crate::ENV_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let temp = tempfile::tempdir().unwrap();
        let seen = temp.path().join("seen.json");
        let hooks = serde_json::json!([{
            "event": "UserPromptSubmit",
            "cwd": temp.path().to_string_lossy(),
            "command": platform_hook_command(
                &format!("cat > {}; echo '{{}}'", seen.display()),
                &format!("more > \"{}\" & echo {{}}", seen.display()),
            ),
        }]);

        let mut repl = ReplLoop::with_engine(
            Box::new(CountingApi::new()),
            temp.path().to_string_lossy().into_owned(),
            ModelId::sonnet(),
        );
        repl.with_hooks(Some(hooks));
        repl.apply_cli_config();

        repl.run_headless("Hello there").await.unwrap();

        let input = std::fs::read_to_string(&seen).expect("the hook wrote its input");
        assert!(
            input.contains("Hello there"),
            "the hook was not told the prompt it is gating: {input}"
        );
    }

    /// The protocol is what a host outside the process reads, so the mapping
    /// from engine events has to be exactly one frame per thing it cares
    /// about — and nothing for this process's own dialogs.
    #[test]
    fn engine_events_map_to_the_protocol_frames_a_host_reads() {
        use codape_events::ProtocolMessage;

        let delta = protocol_frame(&EngineEvent::TextDelta("hello".into()), "s1", false);
        let Some(ProtocolMessage::StreamEvent(frame)) = delta else {
            panic!("a text delta should be a stream_event frame");
        };
        assert_eq!(frame.session_id, "s1");
        assert_eq!(frame.event["delta"]["text"], "hello");

        let start = protocol_frame(
            &EngineEvent::ToolCallStart {
                id: "call_1".into(),
                name: "Read".into(),
                summary: "Reading src/lib.rs".into(),
                input: None,
            },
            "s1",
            false,
        );
        let Some(ProtocolMessage::Assistant(frame)) = start else {
            panic!("a tool call start should be an assistant frame");
        };
        assert_eq!(frame.message.content[0]["type"], "tool_use");
        assert_eq!(frame.message.content[0]["name"], "Read");

        let end = protocol_frame(
            &EngineEvent::ToolCallEnd {
                id: "call_1".into(),
                result: ToolResult {
                    tool_call_id: "call_1".into(),
                    output: "file contents".into(),
                    is_error: false,
                    images: Vec::new(),
                },
            },
            "s1",
            false,
        );
        let Some(ProtocolMessage::User(frame)) = end else {
            panic!("a tool result is a user-side message in the protocol");
        };
        assert_eq!(frame.message.content[0]["type"], "tool_result");

        let boundary = protocol_frame(&EngineEvent::CompactBoundary, "s1", false);
        let Some(ProtocolMessage::System(frame)) = boundary else {
            panic!("a compact boundary should be a system frame");
        };
        assert_eq!(frame.subtype, "compact_boundary");

        let mod_ui = protocol_frame(
            &EngineEvent::ModUi(vec![codape_core::ui_protocol::UiElement::Button {
                label: "Retry".into(),
                id: "retry".into(),
            }]),
            "s1",
            false,
        );
        let Some(ProtocolMessage::System(frame)) = mod_ui else {
            panic!("mod UI should be a system frame");
        };
        assert_eq!(frame.subtype, "mod_ui");
        assert_eq!(frame.data["elements"][0]["id"], "retry");

        // A panel is a different subtype on purpose: a host applies it to a
        // slot it holds instead of appending it to the transcript.
        let mod_panel = protocol_frame(
            &EngineEvent::ModPanel(vec![codape_core::ui_protocol::ModPanelUpdate::Clear {
                slot: "build".into(),
            }]),
            "s1",
            false,
        );
        let Some(ProtocolMessage::System(frame)) = mod_panel else {
            panic!("a mod panel should be a system frame");
        };
        assert_eq!(frame.subtype, "mod_panel");
        assert_eq!(frame.data["updates"][0]["op"], "clear");
        assert_eq!(frame.data["updates"][0]["slot"], "build");
    }

    /// A shared buffer the sink can write into while the test holds the other
    /// end, so a turn's stream can be read back.
    #[derive(Clone, Default)]
    struct SharedBuffer(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

    impl std::io::Write for SharedBuffer {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl SharedBuffer {
        fn lines(&self) -> Vec<String> {
            let bytes = self.0.lock().unwrap().clone();
            String::from_utf8_lossy(&bytes)
                .lines()
                .map(ToString::to_string)
                .collect()
        }
    }

    /// The whole point of the format: a host reads one JSON object per line,
    /// and gets exactly one `result` telling it the turn is over.
    #[tokio::test]
    async fn a_headless_turn_writes_one_line_per_frame_and_one_result() {
        let temp = tempfile::tempdir().unwrap();
        let buffer = SharedBuffer::default();
        let mut repl = ReplLoop::with_engine(
            Box::new(CountingApi::new()),
            temp.path().to_string_lossy().into_owned(),
            ModelId::sonnet(),
        );
        repl.with_protocol_sink(Some(codape_events::MessageSink::new(
            Box::new(buffer.clone()) as Box<dyn std::io::Write + Send + Sync>,
        )));

        repl.run_headless("Hello").await.unwrap();

        let lines = buffer.lines();
        assert!(!lines.is_empty(), "the turn wrote nothing to the stream");

        let mut results = 0;
        for line in &lines {
            let parsed: serde_json::Value = serde_json::from_str(line).unwrap_or_else(|e| {
                panic!("every line must be one JSON object, got {line:?}: {e}")
            });
            if parsed["type"] == "result" {
                results += 1;
                assert!(parsed["subtype"].is_string(), "a result carries a subtype");
            }
        }
        assert_eq!(results, 1, "a turn must close with exactly one result");
    }

    /// A signal that ends a headless turn still closes the stream.
    ///
    /// The process-wide handler used to `exit` immediately, so the last frame
    /// of a killed run was whatever the model had just emitted and the closing
    /// `result` never appeared. A supervisor reading that stream cannot tell a
    /// timeout from a crash — `play-zork` in the twelfth terminal-bench batch
    /// and `polyglot-rust-c` in the ninth both ended that way.
    #[test]
    fn an_interrupted_turn_writes_the_result_frame_the_turn_never_reached() {
        let buffer = SharedBuffer::default();
        let mut sink: Option<codape_events::MessageSink<Box<dyn std::io::Write + Send + Sync>>> =
            Some(codape_events::MessageSink::new(
                Box::new(buffer.clone()) as Box<dyn std::io::Write + Send + Sync>
            ));
        // A session already three turns in: the counter's absolute value is 3
        // and this turn starts there, so the frame must report 0 for *this*
        // turn rather than echoing the session's total. That distinction is
        // what a literal `1` never got right.
        let counter = codape_core::engine::TurnCounter::testing_at(3);
        let before = counter.value();

        write_interrupted_result(
            &mut sink,
            "session-1",
            std::time::Duration::from_millis(42),
            &counter,
            before,
            None,
            "SIGTERM ended the run before the turn finished",
        );

        let lines = buffer.lines();
        assert_eq!(lines.len(), 1, "the interrupted turn wrote {lines:?}");
        let parsed: serde_json::Value = serde_json::from_str(&lines[0]).unwrap();
        assert_eq!(parsed["type"], "result");
        assert_eq!(
            parsed["subtype"],
            codape_events::protocol::result_subtype::INTERRUPTED
        );
        assert_eq!(parsed["is_error"], true);
        assert_eq!(parsed["session_id"], "session-1");
        assert_eq!(parsed["duration_ms"], 42);
        assert_eq!(
            parsed["num_turns"], 0,
            "the interrupted run's turns are what it consumed, not the session total: {parsed}"
        );
        assert_eq!(
            parsed["error"],
            "SIGTERM ended the run before the turn finished"
        );
    }

    /// A turn cut short still reports what it spent.
    ///
    /// The first paid terminal-bench run ended on its 1800 s timeout with 42
    /// model turns and `duration_ms: 1800610`, and its `result` frame carried
    /// no `usage`, no `model_ms` and no `tool_ms` — so the runner printed
    /// `tokens: unavailable` and `model=0.0s tools=0.0s` for the one run that
    /// most needed a cost figure. The engine had been `take()`n into the turn
    /// task before the SIGTERM branch read it, so the branch always got
    /// `None`.
    ///
    /// Asserting the keys are *present* is the whole point: the bug produced a
    /// frame that was valid, just silently empty, and a test that only checked
    /// for a parseable frame passed before and after.
    #[test]
    fn an_interrupted_turn_reports_what_it_spent() {
        use codape_core::types::{ModelId, UsageSummary};

        let tracker =
            codape_core::cost::SharedCostTracker::new(codape_core::cost::CostTracker::new());
        // One request answered and one tool batch run, exactly the state a
        // turn in flight holds: `record_usage` lands in the session totals,
        // and the two `record_*_time` calls land in the *current turn*, which
        // no `end_turn` has moved into history.
        tracker.record_usage(
            &UsageSummary {
                input_tokens: 1200,
                output_tokens: 340,
                ..Default::default()
            },
            &ModelId("deepseek/deepseek-v4.1-flash".into()),
        );
        tracker.record_model_time(std::time::Duration::from_secs(11));
        tracker.record_tool_time(std::time::Duration::from_secs(4));

        let buffer = SharedBuffer::default();
        let mut sink: Option<codape_events::MessageSink<Box<dyn std::io::Write + Send + Sync>>> =
            Some(codape_events::MessageSink::new(
                Box::new(buffer.clone()) as Box<dyn std::io::Write + Send + Sync>
            ));

        write_interrupted_result(
            &mut sink,
            "session-1",
            std::time::Duration::from_millis(42),
            &codape_core::engine::TurnCounter::testing_at(3),
            0,
            Some(&tracker),
            "SIGTERM ended the run before the turn finished",
        );

        let lines = buffer.lines();
        assert_eq!(lines.len(), 1, "the interrupted turn wrote {lines:?}");
        let parsed: serde_json::Value = serde_json::from_str(&lines[0]).unwrap();
        assert_eq!(
            parsed["usage"]["input_tokens"], 1200,
            "the interrupted frame carries what the provider billed: {parsed}"
        );
        assert_eq!(parsed["usage"]["output_tokens"], 340, "{parsed}");
        assert_eq!(
            parsed["model_ms"], 11_000,
            "the turn in progress has no history entry, so `timing_since` alone \
             reports 0 here: {parsed}"
        );
        assert_eq!(parsed["tool_ms"], 4_000, "{parsed}");
    }

    /// A turn that died before handing its engine back still reports what it spent.
    ///
    /// `engine_rx` yielding `None` means the turn task is gone — a panic
    /// inside `submit_streaming`, most plausibly. That branch wrote its closing
    /// frame with a literal `1` for `num_turns` and no accounting at all, which
    /// is the same defect the SIGTERM branch had, in the one other place a turn
    /// can end early. A run that panicked on its thirtieth model call reported
    /// one turn and zero cost, so the most expensive failure was the one that
    /// looked cheapest.
    ///
    /// The turn counter and the cost tracker both outlive the task, which is
    /// why this frame can be honest even though the engine cannot be read.
    /// `turns_before` is deliberately nonzero: a fresh turn starts at 0, and a
    /// frame that reported `turns_before` instead of the difference would agree
    /// with the expected value by accident.
    #[test]
    fn the_frame_for_a_lost_engine_reports_turns_and_spend() {
        use codape_core::types::{ModelId, UsageSummary};

        let tracker =
            codape_core::cost::SharedCostTracker::new(codape_core::cost::CostTracker::new());
        tracker.record_usage(
            &UsageSummary {
                input_tokens: 900,
                output_tokens: 210,
                ..Default::default()
            },
            &ModelId("deepseek/deepseek-v4.1-flash".into()),
        );
        tracker.record_model_time(std::time::Duration::from_secs(7));
        tracker.record_tool_time(std::time::Duration::from_secs(2));

        let frame = unfinished_result_frame(
            "session-1",
            codape_events::protocol::result_subtype::ERROR_DURING_EXECUTION,
            std::time::Duration::from_millis(500),
            &codape_core::engine::TurnCounter::testing_at(4),
            0,
            Some(&tracker),
            "the query task ended without returning its engine",
        );

        let parsed = serde_json::to_value(&frame).unwrap();
        assert_eq!(
            parsed["num_turns"], 4,
            "the turns the run consumed are what it reports: {parsed}"
        );
        assert_eq!(parsed["duration_ms"], 500, "{parsed}");
        assert_eq!(
            parsed["usage"]["input_tokens"], 900,
            "a turn that never returned its engine still spent what the provider \
             billed: {parsed}"
        );
        assert_eq!(parsed["usage"]["output_tokens"], 210, "{parsed}");
        assert_eq!(parsed["model_ms"], 7_000, "{parsed}");
        assert_eq!(parsed["tool_ms"], 2_000, "{parsed}");
        assert_eq!(
            parsed["error"], "the query task ended without returning its engine",
            "{parsed}"
        );
    }

    #[test]
    fn control_response_lines_map_to_confirmation_responses() {
        let allow = r#"{"type":"control_response","response":{"subtype":"success","request_id":"r1","response":{"behavior":"allow","message":"ok"}}}"#;
        let deny = r#"{"type":"control_response","response":{"subtype":"success","request_id":"r2","response":{"behavior":"deny","message":"no"}}}"#;
        let session = r#"{"type":"control_response","response":{"subtype":"success","request_id":"r3","response":{"behavior":"allow","message":"always","allow_session":true}}}"#;
        let error = r#"{"type":"control_response","response":{"subtype":"error","request_id":"r4","error":"unsupported"}}"#;

        assert_eq!(
            control_response_from_line(allow, false),
            Some(("r1".to_string(), ConfirmationResponse::Approved))
        );
        assert_eq!(
            control_response_from_line(deny, true),
            Some(("r2".to_string(), ConfirmationResponse::Denied))
        );
        assert_eq!(
            control_response_from_line(session, true),
            Some(("r3".to_string(), ConfirmationResponse::ApproveSession)),
            "a request that offered a session answer may receive one"
        );
        assert_eq!(
            control_response_from_line(session, false),
            Some(("r3".to_string(), ConfirmationResponse::Approved)),
            "a session answer must not widen a request that did not offer it"
        );
        assert_eq!(
            control_response_from_line(error, false),
            Some(("r4".to_string(), ConfirmationResponse::Denied)),
            "an unusable answer fails closed"
        );
    }

    #[test]
    fn lines_that_are_not_control_responses_are_ignored() {
        assert_eq!(control_response_from_line("not json", false), None);
        // A normal protocol frame is not an answer.
        assert_eq!(
            control_response_from_line(
                &protocol_frame(&EngineEvent::TextDelta("hi".into()), "s1", false)
                    .unwrap()
                    .to_line(),
                false,
            ),
            None
        );
        // A response without a decision is unusable.
        assert_eq!(
            control_response_from_line(
                r#"{"type":"control_response","response":{"subtype":"success","request_id":"r"}}"#,
                false
            ),
            None
        );
    }

    /// The producer half of the channel is off unless the host explicitly
    /// enabled it; the CLI gate is what decides that.
    #[test]
    fn headless_permission_control_is_off_by_default() {
        let repl = ReplLoop::new("/tmp".into(), ModelId::sonnet());
        assert!(!repl.headless_permission_control());
    }

    /// `--verbose-tool-input` puts the model's own arguments in the frame;
    /// without it the frame keeps the activity summary.
    #[test]
    fn verbose_tool_input_replaces_the_summary_with_the_call() {
        use codape_events::ProtocolMessage;

        let event = EngineEvent::ToolCallStart {
            id: "call_1".into(),
            name: "Bash".into(),
            summary: "Running a command".into(),
            input: Some(serde_json::json!({ "command": "cargo test" })),
        };
        let quiet = protocol_frame(&event, "s1", false).expect("a start is a frame");
        let ProtocolMessage::Assistant(frame) = quiet else {
            panic!("a tool call start should be an assistant frame");
        };
        assert_eq!(
            frame.message.content[0]["input"]["summary"],
            "Running a command"
        );
        assert!(frame.message.content[0]["input"].get("command").is_none());

        let loud = protocol_frame(&event, "s1", true).expect("a start is a frame");
        let ProtocolMessage::Assistant(frame) = loud else {
            panic!("a tool call start should be an assistant frame");
        };
        assert_eq!(frame.message.content[0]["input"]["command"], "cargo test");
        assert!(frame.message.content[0]["input"].get("summary").is_none());
    }

    /// A start whose producer had no input (a comment or a replayed event)
    /// still renders: the summary is the fallback under both settings.
    #[test]
    fn a_start_without_input_falls_back_to_its_summary() {
        use codape_events::ProtocolMessage;

        let event = EngineEvent::ToolCallStart {
            id: "call_1".into(),
            name: "Read".into(),
            summary: "Reading src/lib.rs".into(),
            input: None,
        };
        let ProtocolMessage::Assistant(frame) =
            protocol_frame(&event, "s1", true).expect("a start is a frame")
        else {
            panic!("a tool call start should be an assistant frame");
        };
        assert_eq!(
            frame.message.content[0]["input"]["summary"],
            "Reading src/lib.rs"
        );
    }

    /// A dialog this process asks a person is not something a host can act on,
    /// so it is not in the stream.
    #[test]
    fn process_local_events_are_not_protocol_frames() {
        assert!(protocol_frame(&EngineEvent::SessionEnd, "s1", false).is_none());
        assert!(
            protocol_frame(
                &EngineEvent::PermissionRequest {
                    id: "p1".into(),
                    tool: "Bash".into(),
                    args: serde_json::json!({}),
                },
                "s1",
                false,
            )
            .is_none()
        );
    }

    /// Every way a person can say "stop" runs the same sequence: interrupt the
    /// engine, drop the TUI's side of the turn, and say on the message that it
    /// was cut short.
    #[tokio::test]
    async fn stopping_a_running_query_asks_the_engine_and_closes_the_ui() {
        let mut repl = ReplLoop::new("/tmp".into(), ModelId::sonnet());
        let handle = codape_core::engine::InterruptHandle::default();
        repl.running_query = Some(handle.clone());

        let mut ui_state = codape_ui::state::UiState::new();
        ui_state.messages.push(codape_ui::message_list::Message {
            role: codape_ui::message_list::MessageRole::Assistant,
            content: "answering…".into(),
            tool_name: None,
            streaming: true,
            folded: false,
            image: None,
        });
        let mut thinking = true;
        let mut phase = InteractivePhase::Thinking;
        let mut query_done = None;
        let mut elicit = None;
        let mut tui_elicit = None;

        repl.stop_running_query(
            &mut ui_state,
            &mut thinking,
            &mut phase,
            &mut query_done,
            &mut elicit,
            &mut tui_elicit,
            " (interrupted)",
        );

        assert!(handle.is_interrupted(), "the engine was never told to stop");
        assert!(!thinking, "the UI still thinks a query is running");
        assert!(repl.running_query.is_none());
        assert!(matches!(phase, InteractivePhase::Idle));
        let last = ui_state.messages.messages.last().unwrap();
        assert!(
            last.content.contains("(interrupted)"),
            "the message does not say it was cut short: {}",
            last.content
        );
        assert!(!last.streaming);
    }

    /// A permission prompt asks about the call, so it keeps the call's own
    /// sentence: unlike the footer, the reader here has to recognise which
    /// request they are approving.
    #[test]
    fn permission_activity_labels_are_user_facing() {
        assert_eq!(
            permission_activity_label(&ToolCall::summarize_activity(
                "Bash",
                &serde_json::json!({"command": "cargo test -p codape-cli"})
            )),
            "Waiting for permission: Running cargo test -p codape-cli..."
        );
        assert_eq!(permission_activity_label(""), "Waiting for permission...");
    }

    /// Every sub-agent lifecycle event that means something to a person shows
    /// up on screen; the agent's own text does not, because the Agent tool's
    /// result already carries it.
    #[test]
    fn sub_agent_events_reach_the_activity_log() {
        let mut ui_state = codape_ui::state::UiState::new();

        apply_agent_event(
            &mut ui_state,
            "agent-1234-uuid",
            &AgentLifecycleEvent::Started,
        );
        assert_eq!(
            ui_state.activity_log.last().map(String::as_str),
            Some("Sub-agent agent-12 started")
        );
        assert!(
            ui_state
                .notifications
                .latest()
                .is_some_and(|note| note.message.contains("started"))
        );

        apply_agent_event(
            &mut ui_state,
            "agent-1234-uuid",
            &AgentLifecycleEvent::Completed {
                summary: "did the thing".into(),
            },
        );
        assert!(
            ui_state
                .notifications
                .latest()
                .is_some_and(|note| note.message.contains("did the thing")),
            "the completion summary should reach the notification"
        );

        apply_agent_event(
            &mut ui_state,
            "agent-1234-uuid",
            &AgentLifecycleEvent::Failed {
                error: "it broke".into(),
            },
        );
        let latest = ui_state.notifications.latest().unwrap();
        assert!(latest.message.contains("it broke"), "{}", latest.message);
        assert_eq!(
            latest.kind,
            codape_ui::notification_center::NotificationKind::Error
        );

        // Text belongs to the Agent tool's result, not the main transcript.
        let rows = ui_state.activity_log.len();
        let notes = ui_state.notifications.active().len();
        apply_agent_event(
            &mut ui_state,
            "agent-1234-uuid",
            &AgentLifecycleEvent::TextDelta("streaming".into()),
        );
        assert_eq!(ui_state.activity_log.len(), rows);
        assert_eq!(ui_state.notifications.active().len(), notes);
    }

    #[tokio::test]
    async fn agent_tool_runs_a_real_subagent_with_parent_tools_and_cwd() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::write(temp.path().join("note.txt"), "needle-from-child").unwrap();
        let api = ReadThenAnswerApi {
            call: Arc::new(std::sync::Mutex::new(0)),
            expected_contents: "needle-from-child",
        };
        let mut repl = ReplLoop::with_engine(
            Box::new(api),
            temp.path().to_string_lossy().into_owned(),
            ModelId::sonnet(),
        );
        let dispatcher = repl.agents.dispatcher.take().unwrap();
        let manager = repl.agents.manager.take().unwrap();

        let outcome = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            dispatcher.execute(
                "parent_agent_call",
                "Agent",
                &serde_json::json!({
                    "description": "read a local note",
                    "prompt": "Read note.txt and report its contents"
                }),
            ),
        )
        .await
        .expect("sub-agent did not complete");

        assert!(
            !outcome.result.is_error,
            "agent tool failed: {}",
            outcome.result.output
        );
        let payload: serde_json::Value = serde_json::from_str(&outcome.result.output).unwrap();
        assert_eq!(payload["status"], "Completed");
        assert_eq!(payload["output"], "sub-agent read the file");
        let output_file = payload["output_file"].as_str().unwrap();
        assert!(
            std::path::Path::new(output_file).is_file(),
            "missing sub-agent output: {output_file}"
        );

        let manager = manager.lock().await;
        assert_eq!(manager.list_agents().len(), 1);
        assert_eq!(
            manager.list_agents()[0].status(),
            codape_agents::AgentStatus::Completed
        );
        drop(manager);

        let mut saw_started = false;
        let mut saw_completed = false;
        while let Ok(event) = repl.session.event_rx.as_mut().unwrap().try_recv() {
            if let EngineEvent::AgentEvent { event, .. } = event {
                match event {
                    codape_core::types::AgentLifecycleEvent::Started => saw_started = true,
                    codape_core::types::AgentLifecycleEvent::Completed { .. } => {
                        saw_completed = true;
                    }
                    _ => {}
                }
            }
        }
        assert!(saw_started, "missing sub-agent start event");
        assert!(saw_completed, "missing sub-agent completion event");
    }

    /// `--worktree` creates a worktree and moves the session into it. It used
    /// to record the *current* directory as the active worktree, so the flag
    /// told the session it was isolated while it went on editing the person's
    /// own checkout.
    #[tokio::test]
    async fn worktree_mode_creates_a_worktree_and_runs_there() {
        // `git` is resolved through PATH, which other tests replace while
        // they hold `ENV_LOCK`.
        let _guard = crate::ENV_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let repo = tempfile::tempdir().unwrap();
        for args in [
            vec!["init", "--quiet"],
            vec!["commit", "--quiet", "--allow-empty", "-m", "init"],
        ] {
            let status = codape_core::git_hardening::git_command()
                .args(&args)
                .current_dir(repo.path())
                .env("GIT_AUTHOR_NAME", "test")
                .env("GIT_AUTHOR_EMAIL", "test@example.com")
                .env("GIT_COMMITTER_NAME", "test")
                .env("GIT_COMMITTER_EMAIL", "test@example.com")
                .output()
                .expect("git");
            assert!(status.status.success(), "{args:?} failed");
        }

        let api = ReadThenAnswerApi {
            call: Arc::new(std::sync::Mutex::new(0)),
            expected_contents: "unused",
        };
        let mut repl = ReplLoop::with_engine(
            Box::new(api),
            repo.path().to_string_lossy().into_owned(),
            ModelId::sonnet(),
        );
        repl.with_worktree(true);

        // The base comes from the session's cwd, not the process's: this is
        // the `--directory /repo --worktree` case, and the test process is not
        // in the repo.
        let before = repl.agents.dispatcher.as_ref().unwrap().cwd();
        repl.enter_worktree_mode();

        let session = repl.session.engine.as_ref().unwrap().session().clone();
        let active = session
            .active_worktree
            .expect("--worktree recorded no worktree");
        assert_ne!(
            active.path, before,
            "the session was pointed at the original checkout"
        );
        assert!(
            active.path.is_dir(),
            "the recorded worktree is not a directory: {}",
            active.path.display()
        );
        assert!(
            active.path.join(".git").exists(),
            "the recorded path is not a worktree: {}",
            active.path.display()
        );
        assert_eq!(
            repl.agents.dispatcher.as_ref().unwrap().cwd(),
            active.path,
            "the tools still run in the original checkout"
        );
        assert_eq!(
            session.cwd, active.path,
            "the engine still tells the model to work in the original checkout"
        );
        assert_eq!(
            repl.cwd,
            active.path.to_string_lossy(),
            "the loop's cwd was not moved"
        );
    }

    /// Compaction's transcript backup needs a directory. The CLI was already
    /// writing transcripts under `<cwd>/.codape/transcripts`, but the engine
    /// never learned that path, so `--no-session-persistence` was not the only
    /// reason the backup could be skipped.
    #[tokio::test]
    async fn apply_cli_config_gives_the_engine_the_transcript_directory() {
        let temp = tempfile::tempdir().unwrap();
        let cwd = temp.path().to_string_lossy().into_owned();
        let api = ReadThenAnswerApi {
            call: Arc::new(std::sync::Mutex::new(0)),
            expected_contents: "unused",
        };
        let mut repl = ReplLoop::with_engine(Box::new(api), cwd.clone(), ModelId::sonnet());

        repl.apply_cli_config();
        let expected = crate::session_resume::transcript_dir(&cwd);
        assert_eq!(
            repl.session.engine.as_ref().unwrap().transcript_path(),
            Some(expected.as_path()),
            "the engine was not told where transcripts live"
        );

        repl.with_no_persistence(true);
        repl.apply_cli_config();
        assert!(
            repl.session
                .engine
                .as_ref()
                .unwrap()
                .transcript_path()
                .is_none(),
            "--no-session-persistence must also disable the engine's backup"
        );
    }

    /// `--add-dir` has to reach the sandbox, or the flag grants a listing the
    /// tools then refuse to act on.
    #[tokio::test]
    async fn apply_cli_config_turns_add_dir_into_a_sandbox_grant() {
        let project = tempfile::tempdir().unwrap();
        let added = tempfile::tempdir().unwrap();
        let api = ReadThenAnswerApi {
            call: Arc::new(std::sync::Mutex::new(0)),
            expected_contents: "unused",
        };
        let mut repl = ReplLoop::with_engine(
            Box::new(api),
            project.path().to_string_lossy().into_owned(),
            ModelId::sonnet(),
        );
        repl.with_add_dir(vec![added.path().to_string_lossy().into_owned()]);

        repl.apply_cli_config();

        let canonical = std::fs::canonicalize(added.path()).unwrap();
        assert_eq!(
            repl.extra_sandbox_roots.read().as_slice(),
            std::slice::from_ref(&canonical),
            "the added directory is not in the shared root list"
        );
        let dispatcher = repl.agents.dispatcher.as_ref().expect("dispatcher");
        assert_eq!(
            dispatcher.extra_sandbox_roots(),
            vec![canonical],
            "the dispatcher did not receive the grant"
        );
    }

    #[test]
    fn resolved_agent_sets_prompt_and_tools_unless_flags_win() {
        use crate::agent_selection::ResolvedAgent;

        let mut repl = ReplLoop::new("/tmp".into(), ModelId::sonnet());
        repl.apply_resolved_agent(ResolvedAgent {
            name: "reviewer".into(),
            system_prompt: "You review code.".into(),
            allowed_tools: vec!["Read".into(), "Grep".into()],
            model: None,
            max_tokens: None,
        });
        assert_eq!(
            repl.session.effects.override_system_prompt.as_deref(),
            Some("You review code.")
        );
        assert_eq!(
            repl.session.effects.allowed_tools_override,
            Some(vec!["Read".into(), "Grep".into()])
        );

        // Explicit CLI flags are more specific than the agent file.
        repl.session.effects.override_system_prompt = Some("explicit prompt".into());
        repl.session.effects.allowed_tools_override = Some(vec!["Bash".into()]);
        repl.apply_resolved_agent(ResolvedAgent {
            name: "reviewer".into(),
            system_prompt: "You review code.".into(),
            allowed_tools: vec!["Read".into()],
            model: None,
            max_tokens: None,
        });
        assert_eq!(
            repl.session.effects.override_system_prompt.as_deref(),
            Some("explicit prompt")
        );
        assert_eq!(
            repl.session.effects.allowed_tools_override,
            Some(vec!["Bash".into()])
        );

        // An explicitly empty whitelist denies every tool; the agent file
        // must not silently re-grant its own list.
        repl.session.effects.allowed_tools_override = Some(Vec::new());
        repl.apply_resolved_agent(ResolvedAgent {
            name: "reviewer".into(),
            system_prompt: "You review code.".into(),
            allowed_tools: vec!["Read".into()],
            model: None,
            max_tokens: None,
        });
        assert_eq!(
            repl.session.effects.allowed_tools_override,
            Some(Vec::new())
        );
    }

    fn custom_agent(
        model: Option<&str>,
        max_tokens: Option<u32>,
    ) -> crate::agent_selection::ResolvedAgent {
        crate::agent_selection::ResolvedAgent {
            name: "reviewer".into(),
            system_prompt: "You review code.".into(),
            allowed_tools: vec!["Read".into()],
            model: model.map(ToString::to_string),
            max_tokens,
        }
    }

    #[test]
    fn resolved_agent_model_and_max_tokens_apply_unless_cli_model_wins() {
        let mut repl = ReplLoop::new("/tmp".into(), ModelId::sonnet());
        repl.apply_resolved_agent(custom_agent(Some("agent-model"), Some(2048)));
        assert_eq!(repl.model.current.0, "agent-model");
        assert_eq!(repl.model.max_tokens, 2048);

        // `--model` is more specific than the agent file.
        let cli_model = ModelId::sonnet();
        let mut explicit = ReplLoop::new("/tmp".into(), cli_model.clone());
        explicit.with_explicit_model_override(true);
        explicit.apply_resolved_agent(custom_agent(Some("agent-model"), Some(2048)));
        assert_eq!(explicit.model.current, cli_model);
        assert_eq!(
            explicit.model.max_tokens, 2048,
            "there is no CLI max-token override; the definition still applies"
        );
    }

    #[tokio::test]
    async fn resolved_agent_settings_reach_the_session_engine() {
        let temp = tempfile::tempdir().unwrap();
        let mut repl = ReplLoop::with_engine(
            Box::new(CountingApi::new()),
            temp.path().to_string_lossy().into_owned(),
            ModelId::sonnet(),
        );

        repl.apply_resolved_agent(custom_agent(Some("agent-model"), Some(2048)));

        let engine = repl.session.engine.as_ref().expect("engine is wired");
        assert_eq!(engine.model().0, "agent-model");
        assert_eq!(engine.max_tokens(), 2048);
    }

    #[tokio::test]
    async fn teammate_events_reach_the_session_event_channel() {
        let temp = tempfile::tempdir().unwrap();
        let cwd = temp.path().to_string_lossy().into_owned();
        let mut repl =
            ReplLoop::with_engine(Box::new(CountingApi::new()), cwd.clone(), ModelId::sonnet());
        let manager = Arc::clone(
            repl.agents
                .manager
                .as_ref()
                .expect("with_engine installs an agent manager"),
        );

        let agent_id = {
            let mut mgr = manager.lock().await;
            let instance = mgr
                .spawn_agent(
                    codape_agents::AgentType::GeneralPurpose,
                    "wait for work",
                    codape_agents::SpawnOptions::default(),
                    "sess_teammate",
                    &cwd,
                    0,
                )
                .await
                .unwrap();
            let agent_id = instance.task_handle.id.clone();
            mgr.mark_idle(&agent_id, "waiting for work").await.unwrap();
            drop(mgr);
            agent_id
        };

        let mut saw_idle = false;
        while let Ok(event) = repl.session.event_rx.as_mut().unwrap().try_recv() {
            if let EngineEvent::AgentEvent {
                agent_id: seen,
                event: AgentLifecycleEvent::Idle { reason },
            } = event
            {
                assert_eq!(seen, agent_id);
                assert_eq!(reason, "waiting for work");
                saw_idle = true;
            }
        }
        assert!(
            saw_idle,
            "the teammate callback never reached the engine event channel"
        );
    }

    #[test]
    fn teammate_events_map_onto_engine_lifecycle_events() {
        let (agent_id, lifecycle) = teammate_event_to_lifecycle(&TeammateEvent::TaskCompleted {
            agent_id: "agent-7".into(),
            subject: "review".into(),
            summary: "done".into(),
        });
        assert_eq!(agent_id, "agent-7");
        assert_eq!(
            lifecycle,
            AgentLifecycleEvent::Completed {
                summary: "review: done".into()
            }
        );

        let (agent_id, lifecycle) = teammate_event_to_lifecycle(&TeammateEvent::Idle {
            agent_id: "agent-8".into(),
            reason: "no work".into(),
        });
        assert_eq!(agent_id, "agent-8");
        assert_eq!(
            lifecycle,
            AgentLifecycleEvent::Idle {
                reason: "no work".into()
            }
        );
    }

    #[tokio::test]
    async fn build_submit_options_refreshes_the_parent_context_snapshot() {
        let temp = tempfile::tempdir().unwrap();
        let api = ReadThenAnswerApi {
            call: Arc::new(std::sync::Mutex::new(0)),
            expected_contents: "unused",
        };
        let mut repl = ReplLoop::with_engine(
            Box::new(api),
            temp.path().to_string_lossy().into_owned(),
            ModelId::sonnet(),
        );

        let mut session = repl.session.engine.as_ref().unwrap().session().clone();
        session.messages.push(Message::user("earlier turn"));
        repl.session.engine.as_mut().unwrap().set_session(session);

        let expected_model = repl.model.current.0.clone();
        let options = repl.build_submit_options();
        let expected_prompt = options.custom_system_prompt.unwrap_or_default();
        let snapshot = repl
            .agents
            .parent_snapshot
            .lock()
            .unwrap()
            .clone()
            .expect("build_submit_options did not refresh the parent snapshot");

        assert_eq!(
            snapshot.messages.len(),
            1,
            "parent messages were not captured"
        );
        assert_eq!(snapshot.messages[0]["role"], "User");
        assert_eq!(snapshot.model, expected_model);
        assert_eq!(snapshot.system_prompt, expected_prompt);
        assert!(
            snapshot.tool_names.iter().any(|name| name == "Read"),
            "the snapshot did not capture the advertised tools: {:?}",
            snapshot.tool_names
        );
        assert!(snapshot.has_prefix());
    }

    /// A failed `--worktree` must stop a headless run, not fall back to the
    /// checkout. The interactive loop reads `running`; `run_headless` reads
    /// `setup_error`, which is the only thing that reached this path.
    #[tokio::test]
    async fn a_failed_worktree_stops_a_headless_run() {
        let not_a_repo = tempfile::tempdir().unwrap();
        let api = ReadThenAnswerApi {
            call: Arc::new(std::sync::Mutex::new(0)),
            expected_contents: "unused",
        };
        let mut repl = ReplLoop::with_engine(
            Box::new(api),
            not_a_repo.path().to_string_lossy().into_owned(),
            ModelId::sonnet(),
        );
        repl.with_worktree(true);
        repl.enter_worktree_mode();

        let error = repl
            .run_headless("hello")
            .await
            .expect_err("a failed worktree did not stop the headless run");
        assert!(
            error.to_string().contains("could not create a worktree"),
            "unexpected error: {error}"
        );
    }

    #[tokio::test]
    async fn the_workflow_tool_is_registered_and_runs_a_script_through_the_session() {
        let api = ReadThenAnswerApi {
            call: Arc::new(std::sync::Mutex::new(0)),
            expected_contents: "needle-from-child",
        };
        let temp = tempfile::tempdir().unwrap();
        std::fs::write(temp.path().join("note.txt"), "needle-from-child").unwrap();

        let mut repl = ReplLoop::with_engine(
            Box::new(api),
            temp.path().to_string_lossy().into_owned(),
            ModelId::sonnet(),
        );
        // Off by default: a workflow spawns agents.
        let dispatcher = repl.agents.dispatcher.take().unwrap();
        let tool = dispatcher.registry().get_tool_arc("Workflow").unwrap();
        let refused = tool
            .execute(
                codape_tools::ToolInput {
                    call_id: "c".into(),
                    name: "Workflow".into(),
                    arguments: serde_json::json!({"script": "export const meta = { name: 'a', description: 'b' }"}),
                },
                codape_tools::ToolContext::new(
                    codape_tools::ExecutionContext::Normal,
                    temp.path(),
                ),
            )
            .await
            .unwrap_err();
        assert!(refused.to_string().contains("not enabled"), "{refused}");
    }

    #[tokio::test]
    async fn artifact_tools_join_the_registry_and_serve_a_real_page() {
        let api = ReadThenAnswerApi {
            call: Arc::new(std::sync::Mutex::new(0)),
            expected_contents: "unused",
        };
        let mut repl = ReplLoop::with_engine(Box::new(api), "/tmp".into(), ModelId::sonnet());
        let store = tempfile::tempdir().unwrap();
        repl.with_artifact_store_root(store.path().to_path_buf());

        repl.start_artifact_serving().await;
        assert!(
            repl.artifacts.server.is_some(),
            "the artifact server did not start"
        );

        let dispatcher = repl.agents.dispatcher.take().unwrap();
        let registry = dispatcher.registry();
        for name in [
            "Artifact",
            "ArtifactData",
            "ArtifactComments",
            "ArtifactCheck",
        ] {
            assert!(
                registry.get_tool_arc(name).is_some(),
                "{name} was not registered"
            );
        }

        // Publishing through the registered tool produces a page the server
        // actually answers for.
        let tool = registry.get_tool_arc("Artifact").unwrap();
        let output = tool
            .execute(
                codape_tools::ToolInput {
                    call_id: "call_1".into(),
                    name: "Artifact".into(),
                    arguments: serde_json::json!({
                        "title": "Session report",
                        "files": { "index.html": "<html><body>hello</body></html>" }
                    }),
                },
                codape_tools::ToolContext::new(
                    codape_tools::ExecutionContext::Normal,
                    std::path::Path::new("/tmp"),
                ),
            )
            .await
            .unwrap();

        let url = output
            .output
            .lines()
            .next()
            .unwrap()
            .split('(')
            .nth(1)
            .unwrap()
            .trim_end_matches(')')
            .to_string();
        let body = reqwest::get(&url).await.unwrap().text().await.unwrap();
        assert!(body.contains("hello"), "{body}");

        if let Some(server) = repl.artifacts.server.take() {
            server.shutdown().await;
        }
    }

    #[tokio::test]
    async fn headless_starts_artifacts_and_stops_the_server_when_the_turn_ends() {
        let api = ReadThenAnswerApi {
            call: Arc::new(std::sync::Mutex::new(0)),
            expected_contents: "unused",
        };
        let mut repl = ReplLoop::with_engine(Box::new(api), "/tmp".into(), ModelId::sonnet());
        let store = tempfile::tempdir().unwrap();
        repl.with_artifact_store_root(store.path().to_path_buf());
        let dispatcher = repl
            .agents
            .dispatcher
            .clone()
            .expect("engine has a dispatcher");

        // A slash command completes a headless turn without an API call.
        let output = repl.run_headless("/status").await.unwrap();
        assert!(output.contains("System Status"));

        for name in [
            "Artifact",
            "ArtifactData",
            "ArtifactComments",
            "ArtifactCheck",
        ] {
            assert!(
                dispatcher.registry().get_tool_arc(name).is_some(),
                "{name} was not registered in headless mode"
            );
        }

        // The server is stopped on exit, and stopping again is harmless.
        assert!(
            repl.artifacts.server.is_none(),
            "the artifact server outlived the headless turn"
        );
        repl.stop_artifact_serving().await;
    }

    #[test]
    fn cli_betas_update_the_session_flags_and_capabilities() {
        let mut repl = ReplLoop::new("/tmp".into(), ModelId::sonnet());
        repl.with_betas(vec![
            "+team_collaboration".into(),
            "-web_browser_tool".into(),
            "voice_mode".into(),
        ]);

        repl.apply_cli_config();

        assert!(repl.setup_error.is_none(), "{:?}", repl.setup_error);
        assert!(repl.feature_flags().team_collaboration);
        assert!(!repl.feature_flags().web_browser_tool);
        assert!(repl.feature_flags().voice_mode);
        assert!(
            repl.capabilities()
                .contains(codape_config::flags::CapabilitySet::TEAM),
            "an enabled beta did not reach the session capability set"
        );
        assert!(
            repl.capabilities()
                .contains(codape_config::flags::CapabilitySet::VOICE)
        );
        assert!(
            !repl
                .capabilities()
                .contains(codape_config::flags::CapabilitySet::WEB_BROWSER)
        );
    }

    #[tokio::test]
    async fn engine_flag_behaviours_install_the_wired_flags() {
        use codape_config::flags::FeatureFlags;

        struct FlagTestApi;

        #[async_trait::async_trait]
        impl ApiClient for FlagTestApi {
            fn clone_box(&self) -> Box<dyn ApiClient> {
                Box::new(Self)
            }

            async fn create_message(
                &self,
                _system: &str,
                _messages: &[serde_json::Value],
                _model: &ModelId,
                _max_tokens: u32,
                _tools: &[ToolInfo],
            ) -> Result<ApiResponse, ApiError> {
                Ok(ApiResponse {
                    content: String::new(),
                    tool_calls: Vec::new(),
                    thinking: None,
                    usage: UsageSummary::default(),
                    stop_reason: "end_turn".into(),
                    server_blocks: Vec::new(),
                })
            }

            async fn create_message_streaming(
                &self,
                _system: &str,
                _messages: &[serde_json::Value],
                _model: &ModelId,
                _max_tokens: u32,
                _tools: &[ToolInfo],
            ) -> std::pin::Pin<Box<dyn futures::Stream<Item = StreamEvent> + Send + 'static>>
            {
                Box::pin(futures::stream::empty())
            }
        }

        fn engine() -> QueryEngine {
            let (tx, _rx) = mpsc::unbounded_channel();
            QueryEngine::new(
                Box::new(FlagTestApi),
                ModelId::sonnet(),
                SessionState::new(std::path::PathBuf::from("/tmp/team-flag-test")),
                PermissionEngine::new(PermissionChecker::new(PermissionMode::BypassPermissions)),
                tx,
            )
        }

        // A real stored team-memory entry is what the flag turns into context.
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let dir =
            std::env::temp_dir().join(format!("codape-team-flag-{}-{unique}", std::process::id()));
        let memory_base = dir.join("memory");
        TeamMemorySyncService::new("default".to_string(), memory_base.join("team"))
            .upsert("architecture", "Use Postgres for durable state")
            .expect("the test writes a team memory");

        let mut off = engine();
        apply_engine_flag_behaviours(&mut off, &FeatureFlags::default(), Some(&memory_base));
        assert!(off.team_context().is_none(), "off must install nothing");
        assert!(!off.streaming_tool_execution());
        assert!(!off.tool_use_summaries());
        assert!(!off.server_tools());

        let mut on = engine();
        let flags = FeatureFlags {
            team_collaboration: true,
            streaming_tool_execution: true,
            tool_use_summaries: true,
            server_tools: true,
            ..FeatureFlags::default()
        };
        apply_engine_flag_behaviours(&mut on, &flags, Some(&memory_base));
        assert!(on.streaming_tool_execution());
        assert!(on.tool_use_summaries());
        assert!(on.server_tools());
        let context = on
            .team_context()
            .expect("the flag installs a team context")
            .lock()
            .unwrap();
        assert_eq!(context.shared_notes.len(), 1);
        assert_eq!(context.shared_notes[0].title, "architecture");
        assert!(
            context.shared_notes[0]
                .content
                .contains("Use Postgres for durable state")
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn strip_agent_hooks_drops_only_agent_entries_from_an_object() {
        let doc = serde_json::json!({"hooks": [
            {"event": "PreToolUse", "type": "command", "command": "true"},
            {"event": "PreToolUse", "type": "agent", "prompt": "verify"},
            {"event": "Stop"}
        ]});
        let (filtered, skipped) = strip_agent_hooks(&doc);
        assert_eq!(skipped, 1, "only the agent entry is removed");
        assert_eq!(filtered["hooks"].as_array().unwrap().len(), 2);
        // The command hook and the type-less (command) hook both survive.
        assert_eq!(filtered["hooks"][0]["type"], "command");
        assert_eq!(filtered["hooks"][1]["event"], "Stop");
    }

    #[test]
    fn strip_agent_hooks_handles_a_bare_array() {
        let doc = serde_json::json!([
            {"event": "PreToolUse", "type": "agent", "prompt": "verify"},
            {"event": "PreToolUse", "type": "command", "command": "true"}
        ]);
        let (filtered, skipped) = strip_agent_hooks(&doc);
        assert_eq!(skipped, 1);
        assert_eq!(filtered.as_array().unwrap().len(), 1);
    }

    #[test]
    fn strip_agent_hooks_leaves_other_shapes_untouched() {
        // A document that is neither a hooks array nor an object with one is
        // not this function's to repair; it is returned as-is so the hooks
        // crate still reports the structural error.
        let doc = serde_json::json!({"not_hooks": true});
        let (filtered, skipped) = strip_agent_hooks(&doc);
        assert_eq!(skipped, 0);
        assert_eq!(filtered, doc);
    }

    #[test]
    fn mods_startup_line_is_built_from_the_load_report() {
        let directory = std::path::Path::new("/tmp/example-mods");
        let report = vec![
            codape_mods::ModInfo {
                name: "a.js".to_string(),
                path: directory.join("a.js"),
                sha256: "a".repeat(64),
                loaded: true,
                errors: Vec::new(),
            },
            codape_mods::ModInfo {
                name: "b.js".to_string(),
                path: directory.join("b.js"),
                sha256: "b".repeat(64),
                loaded: true,
                errors: Vec::new(),
            },
        ];

        let line = mods_startup_line(&report, directory);

        assert_eq!(line.lines().count(), 1, "one startup line: {line}");
        assert!(
            line.contains("mods: 2 loaded from /tmp/example-mods"),
            "{line}"
        );
        assert!(line.contains("a.js=aaaaaaaaaaaa"), "{line}");
        assert!(line.contains("b.js=bbbbbbbbbbbb"), "{line}");
        assert!(line.contains("informational only"), "{line}");
        assert!(line.contains("no signature or trust store"), "{line}");
        assert!(
            line.contains("this code runs because you installed it"),
            "{line}"
        );
    }

    #[test]
    fn mods_startup_line_counts_skipped_mods_and_keeps_long_lists_short() {
        let directory = std::path::Path::new("/tmp/many-mods");
        let report: Vec<codape_mods::ModInfo> = (0..5)
            .map(|index| codape_mods::ModInfo {
                name: format!("m{index}.js"),
                path: directory.join(format!("m{index}.js")),
                sha256: "c".repeat(64),
                loaded: index != 2,
                errors: if index == 2 {
                    vec!["register() failed".to_string()]
                } else {
                    Vec::new()
                },
            })
            .collect();

        let line = mods_startup_line(&report, directory);

        assert_eq!(line.lines().count(), 1, "one startup line: {line}");
        assert!(line.contains("mods: 4 of 5 loaded"), "{line}");
        assert!(line.contains("skipped: m2.js"), "{line}");
        assert!(
            !line.contains("m0.js=c"),
            "hashes must not be inlined above the limit: {line}"
        );
        assert!(line.contains("informational only"), "{line}");
    }

    /// The auto-dream manager is built before `--betas` is resolved, so the
    /// `auto_dream` flag is applied at startup: with it off there is no
    /// manager and `/auto-dream` reports as much.
    #[tokio::test]
    async fn auto_dream_flag_gates_the_dream_manager() {
        let mut off = ReplLoop::with_engine(
            Box::new(CountingApi::new()),
            "/tmp".into(),
            ModelId::sonnet(),
        );
        off.apply_cli_config();
        assert!(
            off.memory.auto_dream.is_none(),
            "auto_dream is off by default and must leave no manager behind"
        );
        assert_eq!(
            off.handle_auto_dream_command(&[]),
            "Auto-dream is not initialized."
        );

        let mut on = ReplLoop::with_engine(
            Box::new(CountingApi::new()),
            "/tmp".into(),
            ModelId::sonnet(),
        );
        on.with_betas(vec!["+auto_dream".into()]);
        on.apply_cli_config();
        assert!(
            on.memory.auto_dream.is_some(),
            "enabling auto_dream must keep the dream manager"
        );
    }

    /// `coordinator_mode` installs a started `CoordinatorState` on the session
    /// engine, so the engine's per-turn phase advance actually runs. Without
    /// the flag there is no coordinator and the whole mechanism stays dead.
    #[tokio::test]
    async fn coordinator_mode_flag_installs_a_coordinator_on_the_engine() {
        let mut off = ReplLoop::with_engine(
            Box::new(CountingApi::new()),
            "/tmp".into(),
            ModelId::sonnet(),
        );
        off.apply_cli_config();
        assert!(
            off.session
                .engine
                .as_ref()
                .expect("engine")
                .coordinator()
                .is_none(),
            "no coordinator is installed while coordinator_mode is off"
        );

        let mut on = ReplLoop::with_engine(
            Box::new(CountingApi::new()),
            "/tmp".into(),
            ModelId::sonnet(),
        );
        on.with_betas(vec!["+coordinator_mode".into()]);
        on.apply_cli_config();
        let coordinator = on
            .session
            .engine
            .as_ref()
            .expect("engine")
            .coordinator()
            .expect("coordinator_mode must install a coordinator");
        assert!(
            coordinator.is_running,
            "the installed coordinator is started"
        );
        assert!(
            coordinator.current_phase.is_first(),
            "a fresh coordinator begins in the first phase"
        );
    }

    /// `history_snip` reaches the engine's compaction configuration, where it
    /// makes compaction prefer the snip strategy as soon as it is warranted.
    #[tokio::test]
    async fn history_snip_flag_reaches_the_engine_compaction_config() {
        let mut off = ReplLoop::with_engine(
            Box::new(CountingApi::new()),
            "/tmp".into(),
            ModelId::sonnet(),
        );
        off.apply_cli_config();
        assert!(
            !off.session.engine.as_ref().expect("engine").history_snip(),
            "snip preference is off by default"
        );

        let mut on = ReplLoop::with_engine(
            Box::new(CountingApi::new()),
            "/tmp".into(),
            ModelId::sonnet(),
        );
        on.with_betas(vec!["+history_snip".into()]);
        on.apply_cli_config();
        assert!(
            on.session.engine.as_ref().expect("engine").history_snip(),
            "history_snip must reach the engine's compaction config"
        );
    }

    /// `agent_triggers` gates the agent-kind hook path: with it off a
    /// configured `agent` hook is dropped before the registry sees it, and the
    /// remaining kinds still install.
    #[tokio::test]
    async fn agent_triggers_flag_gates_agent_hooks() {
        let hooks = serde_json::json!({"hooks": [
            {"event": "PreToolUse", "type": "command", "command": "true"},
            {"event": "PreToolUse", "type": "agent", "prompt": "verify"}
        ]});

        let mut off = ReplLoop::with_engine(
            Box::new(CountingApi::new()),
            "/tmp".into(),
            ModelId::sonnet(),
        );
        off.with_hooks(Some(hooks.clone()));
        off.apply_cli_config();
        assert_eq!(
            off.hooks.active, 1,
            "the agent hook must be dropped while the flag is off"
        );

        let mut on = ReplLoop::with_engine(
            Box::new(CountingApi::new()),
            "/tmp".into(),
            ModelId::sonnet(),
        );
        on.with_hooks(Some(hooks));
        on.with_betas(vec!["+agent_triggers".into()]);
        on.apply_cli_config();
        assert_eq!(on.hooks.active, 2, "both hooks install once the flag is on");
    }

    /// `--betas` arrives after the tool registry is shared. The Workflow tool
    /// has to read the final flag at call/listing time, not at construction.
    #[tokio::test]
    async fn workflow_tool_is_enabled_by_betas_after_registration() {
        let mut repl = ReplLoop::with_engine(
            Box::new(CountingApi::new()),
            "/tmp".into(),
            ModelId::sonnet(),
        );
        let dispatcher = repl
            .agents
            .dispatcher
            .clone()
            .expect("engine has a dispatcher");
        let tool = dispatcher
            .registry()
            .get_tool_arc("Workflow")
            .expect("Workflow is registered");

        // The default is off: a workflow spawns agents, so it must not be
        // discoverable without an opt-in.
        assert!(
            !tool.descriptor().is_enabled,
            "the Workflow tool was advertised without --betas"
        );

        repl.with_betas(vec!["+workflow_scripts".into()]);
        repl.apply_cli_config();

        assert!(repl.setup_error.is_none(), "{:?}", repl.setup_error);
        assert!(repl.feature_flags().workflow_scripts);
        assert!(
            tool.descriptor().is_enabled,
            "--betas +workflow_scripts did not reach the already-registered tool"
        );
    }

    #[test]
    fn org_memory_is_only_scoped_when_an_org_id_is_configured() {
        assert_eq!(configured_org_id(None), None);
        assert_eq!(configured_org_id(Some(String::new())), None);
        assert_eq!(configured_org_id(Some("   ".into())), None);
        assert_eq!(
            configured_org_id(Some(" acme-corp ".into())),
            Some("acme-corp".to_string())
        );

        let temp = tempfile::tempdir().unwrap();
        assert!(org_memory_service(temp.path(), None).is_none());

        let service = org_memory_service(temp.path(), Some("acme-corp".into()))
            .expect("a configured org gets a store");
        assert_eq!(service.org_id.as_deref(), Some("acme-corp"));
    }

    /// Remote-managed settings already carry the org id; the REPL reads the
    /// orchestrator's cache rather than asking enterprise users to duplicate
    /// it in an environment variable.
    #[test]
    fn org_id_is_read_from_the_remote_settings_cache_shape() {
        let settings = r#"{
            "settings": { "org_id": "acme-corp", "enforced_model": null },
            "checksum": "abc",
            "fetched_at": "2026-01-01T00:00:00Z"
        }"#;
        assert_eq!(
            org_id_from_remote_settings_json(settings),
            Some("acme-corp".into())
        );

        assert_eq!(
            org_id_from_remote_settings_json(r#"{"settings": {"org_id": "  "}}"#),
            None
        );
        assert_eq!(
            org_id_from_remote_settings_json(r#"{"settings": {}}"#),
            None
        );
        assert_eq!(org_id_from_remote_settings_json("not json"), None);
    }

    #[test]
    fn an_unknown_beta_is_a_setup_error_not_a_silent_drop() {
        let mut repl = ReplLoop::new("/tmp".into(), ModelId::sonnet());
        repl.with_betas(vec!["+definitely_not_a_flag".into()]);

        repl.apply_cli_config();

        let error = repl
            .setup_error
            .as_deref()
            .expect("an unknown beta must stop startup");
        assert!(error.contains("--betas"), "{error}");
        assert!(error.contains("definitely_not_a_flag"), "{error}");
        assert!(!repl.running);
    }

    #[test]
    fn fetched_pr_context_is_added_to_the_session_context() {
        let mut repl = ReplLoop::new("/tmp".into(), ModelId::sonnet());
        repl.with_pr_context(Some("<pr_context>the PR</pr_context>".into()));

        repl.apply_cli_config();

        assert!(
            repl.session
                .effects
                .extra_context
                .iter()
                .any(|context| context.contains("the PR")),
            "the fetched PR block never reached the session context"
        );
    }

    #[tokio::test]
    async fn mcp_tools_join_the_registry_the_model_dispatches_through() {
        let api = ReadThenAnswerApi {
            call: Arc::new(std::sync::Mutex::new(0)),
            expected_contents: "unused",
        };
        let mut repl = ReplLoop::with_engine(Box::new(api), "/tmp".into(), ModelId::sonnet());

        let manager = Arc::new(codape_mcp::manager::McpManager::new());
        manager.register_tool(codape_mcp::proxy::McpToolInfo {
            server: "mock".into(),
            name: "ping".into(),
            description: "Ping the mock server".into(),
            input_schema: serde_json::json!({"type": "object"}),
        });

        repl.with_mcp_manager(Arc::clone(&manager));

        let dispatcher = repl.agents.dispatcher.take().unwrap();
        let registry = dispatcher.registry();
        assert!(
            registry.get_tool_arc("mcp__mock__ping").is_some(),
            "MCP tool did not reach the registry the model dispatches through"
        );
        // `Read` is a baseline tool on every platform; the shell is `Bash` on
        // Unix and `PowerShell` on Windows, so it must not be named here.
        assert!(
            registry.get_tool_arc("Read").is_some(),
            "built-in tools disappeared"
        );
    }

    /// `--system-prompt` / `--append-system-prompt` reach the effects the
    /// engine reads when it builds the prompt.
    #[test]
    fn system_prompt_builders_write_the_session_effects() {
        let mut repl = ReplLoop::new("/tmp".into(), ModelId::sonnet());
        repl.with_system_prompt(Some("replace the prompt".into()));
        repl.with_append_system_prompt(Some("add this".into()));
        assert_eq!(
            repl.session.effects.override_system_prompt.as_deref(),
            Some("replace the prompt")
        );
        assert_eq!(
            repl.session.effects.append_system_prompt.as_deref(),
            Some("add this")
        );

        // Explicit option values can be cleared, too.
        repl.with_system_prompt(None);
        assert!(repl.session.effects.override_system_prompt.is_none());
    }

    /// The baseline team tools are replaced with ones that own a real
    /// `TeamManager`, so a call gets a team id instead of "manager not
    /// available in this context".
    #[tokio::test]
    async fn team_tools_use_the_session_manager() {
        let api = ReadThenAnswerApi {
            call: Arc::new(std::sync::Mutex::new(0)),
            expected_contents: "unused",
        };
        let mut repl = ReplLoop::with_engine(Box::new(api), "/tmp".into(), ModelId::sonnet());
        let dispatcher = repl.agents.dispatcher.take().unwrap();
        let registry = dispatcher.registry();
        let ctx = codape_tools::ToolContext::new(
            codape_tools::ExecutionContext::Normal,
            std::path::Path::new("/tmp"),
        );

        let created = registry
            .get_tool("TeamCreate")
            .unwrap()
            .execute(
                codape_tools::ToolInput {
                    call_id: "1".into(),
                    name: "TeamCreate".into(),
                    arguments: serde_json::json!({"name": "alpha"}),
                },
                ctx.clone(),
            )
            .await
            .unwrap();
        assert_eq!(created.output, "team_0");

        let deleted = registry
            .get_tool("TeamDelete")
            .unwrap()
            .execute(
                codape_tools::ToolInput {
                    call_id: "2".into(),
                    name: "TeamDelete".into(),
                    arguments: serde_json::json!({"team_id": "team_0"}),
                },
                ctx,
            )
            .await
            .unwrap();
        assert_eq!(deleted.output, "deleted team_0");
    }

    /// The MCP resource listing is wired to the session slot: with no manager
    /// it reports an empty list rather than "handle not available".
    #[tokio::test]
    async fn mcp_resource_tools_are_wired_to_the_session_slot() {
        let api = ReadThenAnswerApi {
            call: Arc::new(std::sync::Mutex::new(0)),
            expected_contents: "unused",
        };
        let mut repl = ReplLoop::with_engine(Box::new(api), "/tmp".into(), ModelId::sonnet());
        let dispatcher = repl.agents.dispatcher.take().unwrap();
        let ctx = codape_tools::ToolContext::new(
            codape_tools::ExecutionContext::Normal,
            std::path::Path::new("/tmp"),
        );
        let listed = dispatcher
            .registry()
            .get_tool("ListMcpResources")
            .unwrap()
            .execute(
                codape_tools::ToolInput {
                    call_id: "1".into(),
                    name: "ListMcpResources".into(),
                    arguments: serde_json::json!({}),
                },
                ctx,
            )
            .await
            .unwrap();
        assert_eq!(listed.output, "[]");
    }

    #[test]
    fn prompt_command_names_keep_only_identifier_characters() {
        assert_eq!(
            prompt_command_name("my server", "review/file"),
            "mcp__my_server__review_file"
        );
        assert_eq!(
            prompt_command_name("srv-1", "ask.questions"),
            "mcp__srv_1__ask_questions"
        );
        assert_eq!(sanitize_prompt_component("a-b c"), "a_b_c");
        assert_eq!(sanitize_prompt_component("keep_1"), "keep_1");
    }

    /// A configured MCP prefix reaches the prompt slash commands too; without
    /// the default they would name a tool the registry does not have.
    #[test]
    fn a_custom_mcp_prefix_reaches_prompt_commands() {
        codape_mcp::proxy::set_mcp_prefix_for_test(Some("custom_"));
        assert_eq!(
            prompt_command_name("my server", "review/file"),
            "custom_my_server__review_file"
        );
        codape_mcp::proxy::set_mcp_prefix_for_test(Some(""));
        // No prefix: the raw prompt name, matching how tools are exposed.
        assert_eq!(prompt_command_name("srv", "ask"), "ask");
        codape_mcp::proxy::clear_mcp_prefix_override();
    }

    fn sample_prompt() -> codape_mcp::prompts::ServerPrompt {
        codape_mcp::prompts::ServerPrompt {
            server: "my server".into(),
            prompt: codape_mcp::prompts::McpPromptInfo {
                name: "review/file".into(),
                description: Some("Review a file".into()),
                arguments: vec![codape_mcp::prompts::McpPromptArgument {
                    name: "path".into(),
                    description: None,
                    required: true,
                }],
            },
        }
    }

    #[test]
    fn prompt_commands_are_registered_for_discovered_prompts() {
        let mut repl = ReplLoop::new("/tmp".into(), ModelId::sonnet());
        let manager = Arc::new(codape_mcp::manager::McpManager::new());
        manager.register_prompt(sample_prompt());
        repl.with_mcp_manager(manager);

        let command = repl
            .commands
            .find("mcp__my_server__review_file")
            .expect("the sanitised prompt command is registered");
        assert_eq!(command.description, "Review a file");

        // A second refresh must not register the same command twice.
        let before = repl.commands.len();
        repl.refresh_mcp_prompt_commands();
        assert_eq!(repl.commands.len(), before);
    }

    #[test]
    fn refresh_registers_prompts_discovered_after_the_manager_was_attached() {
        let mut repl = ReplLoop::new("/tmp".into(), ModelId::sonnet());
        let manager = Arc::new(codape_mcp::manager::McpManager::new());
        repl.with_mcp_manager(Arc::clone(&manager));
        assert!(repl.commands.find("mcp__my_server__review_file").is_none());

        // A server that connects (or pushes prompts/list_changed) updates the
        // manager's registry; the next refresh exposes the command.
        manager.register_prompt(sample_prompt());
        repl.refresh_mcp_prompt_commands();
        assert!(repl.commands.find("mcp__my_server__review_file").is_some());
    }

    #[test]
    fn prompt_result_renders_messages_for_the_transcript() {
        use codape_mcp::prompts::{McpPromptContent, McpPromptMessage, McpPromptResult};

        let result = McpPromptResult {
            description: Some("Resolved".into()),
            messages: vec![
                McpPromptMessage {
                    role: "user".into(),
                    content: McpPromptContent::Text {
                        text: "hello".into(),
                    },
                },
                McpPromptMessage {
                    role: "assistant".into(),
                    content: McpPromptContent::Image {
                        data: "AAAA".into(),
                        mime_type: "image/png".into(),
                    },
                },
            ],
        };
        let command = prompt_result_command(&result);
        assert!(!command.state_changed);
        assert!(
            command.output.starts_with("Resolved\n[user]\nhello"),
            "{}",
            command.output
        );
        assert!(command.output.contains("[assistant]\n[image: image/png]"));
        assert!(!command.output.contains("AAAA"));
    }

    // ── Mod submissions ─────────────────────────────────────────────────────

    #[test]
    fn mod_drain_is_a_no_op_with_an_empty_queue() {
        let mut queue = std::collections::VecDeque::new();

        assert_eq!(
            plan_mod_drain(&mut queue, 0, 0),
            Vec::<ModDrainAction>::new()
        );
    }

    #[test]
    fn mod_drain_submits_queued_messages_in_order() {
        let mut queue =
            std::collections::VecDeque::from(["first".to_string(), "second".to_string()]);

        assert_eq!(
            plan_mod_drain(&mut queue, 0, 0),
            vec![
                ModDrainAction::Submit("first".to_string()),
                ModDrainAction::Submit("second".to_string()),
            ]
        );
        assert!(queue.is_empty());
    }

    #[test]
    fn mod_drain_stops_after_three_consecutive_auto_turns() {
        let mut queue = std::collections::VecDeque::from([
            "a".to_string(),
            "b".to_string(),
            "c".to_string(),
            "d".to_string(),
        ]);

        // The first idle boundary plans three turns and keeps the fourth.
        assert_eq!(
            plan_mod_drain(&mut queue, 0, 0),
            vec![
                ModDrainAction::Submit("a".to_string()),
                ModDrainAction::Submit("b".to_string()),
                ModDrainAction::Submit("c".to_string()),
            ]
        );
        assert_eq!(queue, std::collections::VecDeque::from(["d".to_string()]));

        // Once three auto-turns have run, the guard drops the rest with one
        // system notice instead of starting a fourth.
        let actions = plan_mod_drain(&mut queue, MAX_AUTO_MOD_TURNS, MAX_AUTO_MOD_TURNS);
        assert_eq!(actions.len(), 1);
        match &actions[0] {
            ModDrainAction::Notice(text) => {
                assert!(text.contains("auto-turn limit"), "{text}");
                assert!(text.contains("1 queued mod message(s) dropped"), "{text}");
            }
            unsupported @ ModDrainAction::Submit(_) => {
                panic!("expected a notice, got {unsupported:?}");
            }
        }
        assert!(queue.is_empty(), "the dropped backlog must not replay");
    }

    #[test]
    fn mod_drain_enforces_the_per_turn_submission_cap() {
        let mut queue: std::collections::VecDeque<String> =
            (0..10).map(|index| format!("message {index}")).collect();

        let plan = plan_mod_drain(&mut queue, 0, MAX_MOD_PROMPTS_PER_TURN - 1);
        assert_eq!(
            plan,
            vec![ModDrainAction::Submit("message 0".to_string())],
            "only the remaining slot is used"
        );
        assert_eq!(queue.len(), 9);

        let actions = plan_mod_drain(&mut queue, 1, MAX_MOD_PROMPTS_PER_TURN);
        assert_eq!(actions.len(), 1);
        match &actions[0] {
            ModDrainAction::Notice(text) => {
                assert!(text.contains("submission limit"), "{text}");
            }
            ModDrainAction::Submit(text) => panic!("expected a notice, got {text:?}"),
        }
        assert!(queue.is_empty());
    }

    #[test]
    fn headless_drain_uses_the_same_auto_turn_cap() {
        // Headless and interactive share `plan_mod_drain`; a ten-message queue
        // still yields at most three turns before the guard stops it.
        let mut queue: std::collections::VecDeque<String> =
            (0..10).map(|index| format!("message {index}")).collect();

        let plan = plan_mod_drain(&mut queue, 0, 0);

        assert_eq!(plan.len(), MAX_AUTO_MOD_TURNS);
        assert!(
            plan.iter()
                .all(|action| matches!(action, ModDrainAction::Submit(_)))
        );
        assert_eq!(queue.len(), 7, "the rest waits for a later idle boundary");
    }

    // ── Gap 9: Ctrl+R, `!` shell mode, `@` mentions ──────────────────────────

    fn press(code: KeyCode) -> crossterm::event::KeyEvent {
        crossterm::event::KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn ctrl(c: char) -> crossterm::event::KeyEvent {
        crossterm::event::KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL)
    }

    #[allow(unused_imports)]
    use crossterm::event::{KeyCode, KeyModifiers};

    /// Driving `handle_key_event` needs a dispatcher, which only
    /// `with_engine` builds; the double never answers a turn here.
    fn repl_with_keys(cwd: &std::path::Path) -> ReplLoop {
        let api = ReadThenAnswerApi {
            call: Arc::new(std::sync::Mutex::new(0)),
            expected_contents: "unused",
        };
        let mut repl = ReplLoop::with_engine(
            Box::new(api),
            cwd.to_string_lossy().into_owned(),
            ModelId::sonnet(),
        );
        repl.with_no_persistence(true);
        repl
    }

    // ── The slash-command half of `process_tui_input` ────────────────────────
    //
    // Routing a typed line to the right handler is the part of the TUI the
    // `codape-commands` tests cannot reach: they call the registry directly,
    // so the argument split, the built-in arms, the pipe, the destructive
    // confirmation and the prompt-command hand-off are all exercised only
    // here.

    /// A loop whose command history and macros live in their own directory.
    ///
    /// `init_command_persistence` already keeps a test build off the real
    /// config home, so this is what makes the two files observable: the test
    /// can then assert that a command really was recorded, and that macros
    /// really are per-session, without either assertion depending on files
    /// the developer happens to have.
    fn repl_with_isolated_state(cwd: &std::path::Path, state: &std::path::Path) -> ReplLoop {
        let mut repl = repl_with_keys(cwd);
        // The constructor already read the real files in; a fresh pair is what
        // makes this session's history and macros the ones the test defines.
        repl.command_history = CommandHistory::new(1000);
        repl.command_history
            .set_file_path(state.join("command_history.jsonl"));
        repl.macro_registry = MacroRegistry::new();
        repl.macro_registry.set_file_path(state.join("macros.json"));
        repl
    }

    /// The state `process_tui_input` takes, so a test can call it by name.
    struct TuiHarness {
        repl: ReplLoop,
        ui: codape_ui::state::UiState,
        thinking: bool,
        phase: InteractivePhase,
        query_done_rx:
            Option<tokio::sync::oneshot::Receiver<(QueryEngine, Result<TerminalReason, String>)>>,
        elicit_rx: Option<tokio::sync::mpsc::Receiver<codape_tools::ElicitRequest>>,
        tui_elicit_rx: Option<tokio::sync::mpsc::Receiver<TuiElicitationRequest>>,
        queued: std::collections::VecDeque<String>,
    }

    impl TuiHarness {
        fn new(cwd: &std::path::Path, state: &std::path::Path) -> Self {
            Self {
                repl: repl_with_isolated_state(cwd, state),
                ui: codape_ui::state::UiState::new(),
                thinking: false,
                phase: InteractivePhase::Idle,
                query_done_rx: None,
                elicit_rx: None,
                tui_elicit_rx: None,
                queued: std::collections::VecDeque::new(),
            }
        }

        fn submit(&mut self, text: &str) {
            self.repl.process_tui_input(
                text,
                &mut self.ui,
                &mut self.thinking,
                &mut self.phase,
                &mut self.query_done_rx,
                &mut self.elicit_rx,
                &mut self.tui_elicit_rx,
                &mut self.queued,
            );
        }

        /// Every transcript row, so an assertion can say what was on screen
        /// when it failed.
        fn screen(&self) -> String {
            self.ui
                .messages
                .messages
                .iter()
                .map(|message| message.content.as_str())
                .collect::<Vec<_>>()
                .join("\n")
        }

        /// Answer the top dialog with one key, the way the event loop does.
        async fn press(&mut self, key: crossterm::event::KeyEvent) {
            let mut live = InteractiveLive::new();
            self.press_with(&mut live, key).await;
        }

        /// Press a key with the caller's `live`, so a sequence of presses can
        /// share the chord tracker the way the event loop does.
        async fn press_with(
            &mut self,
            live: &mut InteractiveLive,
            key: crossterm::event::KeyEvent,
        ) -> TuiKeyFlow {
            let mut vim = codape_ui::vim::VimState::new_insert();
            self.repl
                .handle_key_event(
                    key,
                    &mut self.ui,
                    live,
                    &mut vim,
                    &mut self.thinking,
                    &mut self.query_done_rx,
                    &mut self.elicit_rx,
                    &mut self.tui_elicit_rx,
                    &mut self.queued,
                )
                .await
        }
    }

    #[tokio::test]
    async fn a_slash_command_reaches_the_registry_and_is_recorded_in_history() {
        let tmp = tempfile::tempdir().unwrap();
        let mut harness = TuiHarness::new(tmp.path(), tmp.path());

        harness.submit("/version");

        let screen = harness.screen();
        assert!(
            screen.contains("Codape"),
            "the registry did not answer: {screen}"
        );
        assert!(
            !screen.contains("Unknown command"),
            "a registered command was not found: {screen}"
        );
        // The history line is what the composer's up-arrow and the `/` palette
        // replay, so a command that ran without being recorded is a command
        // the person cannot repeat.
        let recorded: Vec<&str> = harness
            .repl
            .command_history
            .list(10)
            .iter()
            .map(|entry| entry.cmd.as_str())
            .collect();
        assert_eq!(recorded, vec!["version"], "history: {recorded:?}");
        // A slash command is not a turn.
        assert!(!harness.thinking, "a slash command started a query");
        assert!(harness.queued.is_empty(), "a slash command queued a turn");
    }

    #[tokio::test]
    async fn an_unknown_slash_command_says_so_instead_of_becoming_a_turn() {
        let tmp = tempfile::tempdir().unwrap();
        let mut harness = TuiHarness::new(tmp.path(), tmp.path());

        harness.submit("/nosuchthing now");

        let screen = harness.screen();
        assert!(
            screen.contains("Unknown command: /nosuchthing"),
            "the miss was not reported: {screen}"
        );
        // Falling through to the turn path would send "/nosuchthing now" to the
        // model, which is how a typo turns into a billed request.
        assert!(!harness.thinking, "an unknown command started a turn");
        assert!(
            harness.queued.is_empty(),
            "an unknown command queued a turn"
        );
    }

    #[tokio::test]
    async fn a_pipe_runs_every_segment_and_joins_the_output() {
        let tmp = tempfile::tempdir().unwrap();
        let mut harness = TuiHarness::new(tmp.path(), tmp.path());

        harness.submit("/version | /usage");

        let screen = harness.screen();
        assert!(
            screen.contains("Codape"),
            "the first segment did not run: {screen}"
        );
        assert!(
            screen.contains("Token Usage"),
            "the second segment did not run: {screen}"
        );
        // The separator is how a reader tells where one segment's output ends.
        assert!(
            screen.contains("\n---\n"),
            "segments were not separated: {screen}"
        );
        // The joined block is one assistant row, not two system rows: it is a
        // result the model could equally have produced.
        let roles: Vec<_> = harness
            .ui
            .messages
            .messages
            .iter()
            .filter(|message| message.content.contains("---"))
            .map(|message| message.role)
            .collect();
        assert_eq!(
            roles,
            vec![codape_ui::message_list::MessageRole::Assistant],
            "a pipe did not produce one assistant row"
        );
    }

    #[tokio::test]
    async fn a_destructive_command_asks_before_it_runs() {
        let tmp = tempfile::tempdir().unwrap();
        let mut harness = TuiHarness::new(tmp.path(), tmp.path());

        harness.submit("/clear");

        assert!(
            matches!(
                harness.ui.overlays.top(),
                Some(codape_ui::overlay::Overlay::Confirm { .. })
            ),
            "no confirmation for a destructive command: {:?}",
            harness.ui.overlays.top()
        );
        assert_eq!(
            harness
                .repl
                .permissions
                .pending_destructive_cmd
                .as_ref()
                .map(|(cmd, args)| (cmd.as_str(), args.len())),
            Some(("clear", 0))
        );

        // Answering no drops the work instead of running it later.
        harness.press(press(KeyCode::Char('n'))).await;
        assert!(
            harness.repl.permissions.pending_destructive_cmd.is_none(),
            "a refused command stayed queued"
        );
        assert!(
            harness.screen().contains("Command cancelled."),
            "the refusal was not said: {}",
            harness.screen()
        );

        // Answering yes runs exactly the command that was held, arguments and
        // all, through the same path the unconfirmed command would have taken.
        harness.submit("/clear");
        harness.press(press(KeyCode::Char('y'))).await;
        assert!(
            harness.screen().contains("Session cleared"),
            "the confirmed command did not run: {}",
            harness.screen()
        );
    }

    #[tokio::test]
    async fn a_prompt_command_expands_into_a_turn_rather_than_printing_itself() {
        let tmp = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        let commands = tempfile::tempdir().unwrap();
        std::fs::write(
            commands.path().join("note-this.md"),
            "---\ndescription: Review a file\n---\nReview $1 carefully.\n",
        )
        .unwrap();

        let mut harness = TuiHarness::new(tmp.path(), state.path());
        harness
            .repl
            .with_custom_command_dirs(&[commands.path().to_path_buf()]);
        // A turn is already running, so the expansion has to wait for it. This
        // is the branch that keeps a prompt command from starting a second
        // turn on top of the first.
        harness.thinking = true;

        harness.submit("/note-this src/lib.rs");

        let screen = harness.screen();
        assert!(
            screen.contains("→ /note-this"),
            "the run was not named: {screen}"
        );
        assert!(
            screen.contains("Review src/lib.rs carefully."),
            "the arguments were not substituted: {screen}"
        );
        assert_eq!(
            harness.queued.len(),
            1,
            "the expansion was not queued: {:?}",
            harness.queued
        );
        assert!(
            harness.queued[0].contains("Review src/lib.rs carefully."),
            "the queued text is not the expanded prompt: {:?}",
            harness.queued
        );
        // The queued prompt is on screen as the user's own message, because a
        // turn nobody can see waiting is a turn people submit twice.
        assert!(
            harness
                .ui
                .messages
                .messages
                .iter()
                .any(
                    |message| message.role == codape_ui::message_list::MessageRole::User
                        && message.content.contains("Review src/lib.rs")
                ),
            "the expansion has no user row: {screen}"
        );
    }

    #[tokio::test]
    async fn the_mcp_builtin_answers_from_the_command_context() {
        let tmp = tempfile::tempdir().unwrap();
        let mut harness = TuiHarness::new(tmp.path(), tmp.path());

        harness.submit("/mcp list");

        let screen = harness.screen();
        assert!(
            screen.contains("MCP"),
            "`/mcp list` did not answer: {screen}"
        );
        // No manager is attached to a bare loop, so the honest answer is that
        // nothing is connected — not an empty listing that reads as "connected
        // to nothing".
        assert!(
            screen.contains("Not connected"),
            "the unconnected state was not stated: {screen}"
        );
        assert!(!harness.thinking, "`/mcp` started a turn");
    }

    #[tokio::test]
    async fn disabling_slash_commands_also_disables_the_builtin_exit() {
        // `--disable-slash-commands` used to leave the built-ins running, so
        // `/exit` still ended the session and the flag only hid commands from
        // `/help`.
        let tmp = tempfile::tempdir().unwrap();
        let mut harness = TuiHarness::new(tmp.path(), tmp.path());
        harness.repl.with_no_slash_commands(true);

        harness.submit("/exit");

        assert!(
            harness.repl.running,
            "the built-in exit ran despite the flag: {}",
            harness.screen()
        );
    }

    #[tokio::test]
    async fn a_bare_model_opens_the_picker_and_effort_reads_back_what_was_set() {
        let tmp = tempfile::tempdir().unwrap();
        let mut harness = TuiHarness::new(tmp.path(), tmp.path());

        // A bare `/model` is a request to choose, not to be told the current
        // name: the picker is the only place the effort level is visible too.
        harness.submit("/model");
        assert!(
            matches!(
                harness.ui.overlays.top(),
                Some(codape_ui::overlay::Overlay::ModelPicker(_))
            ),
            "`/model` did not open the chooser: {:?}",
            harness.ui.overlays.top()
        );

        // `/effort` with no argument reports, and with one it sets — through
        // the same call the picker makes, so the two cannot disagree.
        harness.ui.overlays.clear();
        harness.submit("/effort");
        assert!(
            harness
                .ui
                .notifications
                .latest()
                .is_some_and(|note| note.message.contains("Reasoning effort: off")),
            "`/effort` did not report the current level"
        );

        harness.submit("/effort high");
        assert_eq!(
            harness
                .repl
                .model
                .reasoning_effort
                .map(codape_core::api_client::ReasoningEffort::as_str),
            Some("high"),
            "`/effort high` did not set the level"
        );
    }

    #[tokio::test]
    async fn a_typed_prompt_during_a_turn_is_queued_and_says_so() {
        let tmp = tempfile::tempdir().unwrap();
        let mut harness = TuiHarness::new(tmp.path(), tmp.path());
        // The engine was moved into the running turn, so this is exactly the
        // shape the loop is in mid-answer.
        harness.repl.session.engine = None;
        harness.thinking = true;

        harness.submit("and also check the tests");

        assert_eq!(
            harness.queued.len(),
            1,
            "the prompt was not queued: {:?}",
            harness.queued
        );
        assert_eq!(harness.queued[0], "and also check the tests");
        // Without a visible marker the line looks lost, and the person types
        // it again — which then runs it twice.
        assert!(
            harness
                .screen()
                .contains("[Queued until current turn finishes]"),
            "the queue was not shown: {}",
            harness.screen()
        );
    }

    #[tokio::test]
    async fn a_loop_with_no_engine_says_so_rather_than_swallowing_the_prompt() {
        let tmp = tempfile::tempdir().unwrap();
        let mut repl = ReplLoop::new(tmp.path().to_string_lossy().into_owned(), ModelId::sonnet());
        repl.with_no_persistence(true);
        let mut harness = TuiHarness {
            repl,
            ui: codape_ui::state::UiState::new(),
            thinking: false,
            phase: InteractivePhase::Idle,
            query_done_rx: None,
            elicit_rx: None,
            tui_elicit_rx: None,
            queued: std::collections::VecDeque::new(),
        };

        harness.submit("hello");

        assert!(
            harness.screen().contains("[No engine configured]"),
            "the missing engine was not reported: {}",
            harness.screen()
        );
        assert!(!harness.thinking);
        assert!(harness.queued.is_empty());
    }

    #[tokio::test]
    async fn resume_refuses_while_a_turn_is_running() {
        // Resuming swaps the session out from under the turn that is writing
        // it. The guard is the only thing standing between the two.
        let tmp = tempfile::tempdir().unwrap();
        let mut harness = TuiHarness::new(tmp.path(), tmp.path());
        harness.thinking = true;

        harness.submit("/resume some-session-id");

        assert!(
            harness
                .screen()
                .contains("Finish or cancel the active turn before resuming"),
            "the guard was not reported: {}",
            harness.screen()
        );
    }

    #[tokio::test]
    async fn open_puts_the_file_in_the_pane_and_reports_a_missing_one() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("notes.txt"), "the file body\n").unwrap();
        let mut harness = TuiHarness::new(tmp.path(), tmp.path());

        harness.submit("/open notes.txt");

        assert_eq!(harness.ui.left_pane_content, "the file body\n");
        assert!(
            matches!(
                harness.ui.layout_mode,
                codape_ui::state::LayoutMode::HorizontalSplit { .. }
            ),
            "the pane was filled but not shown: {:?}",
            harness.ui.layout_mode
        );
        assert!(harness.screen().contains("Opened notes.txt"));

        // A path that cannot be read is reported in the transcript, not left
        // as a silent no-op that looks like the key did not work.
        harness.submit("/open missing.txt");
        assert!(
            harness.screen().contains("Failed to open missing.txt"),
            "a failed open was silent: {}",
            harness.screen()
        );

        // `/open` with no argument is a usage error rather than a blank pane.
        harness.submit("/open");
        assert!(harness.screen().contains("Usage: /open <path>"));
    }

    #[tokio::test]
    async fn a_defined_macro_runs_its_commands_through_the_full_path() {
        let tmp = tempfile::tempdir().unwrap();
        let mut harness = TuiHarness::new(tmp.path(), tmp.path());

        harness.submit("/macro define greet /version");
        assert!(
            harness.screen().contains("Defined macro 'greet'"),
            "the macro was not defined: {}",
            harness.screen()
        );
        assert!(harness.repl.macro_registry.has("greet"));

        // Invoking the macro name goes through `execute_single_command`, so a
        // segment is allowed to be a built-in or a registry command and the
        // macro is not a second, weaker dispatcher.
        harness.submit("/greet");
        assert!(
            harness.screen().contains("Codape"),
            "the macro's command did not run: {}",
            harness.screen()
        );
        assert!(!harness.thinking, "a macro started a turn");
    }

    #[tokio::test]
    async fn compact_and_plan_answer_from_the_session_they_are_attached_to() {
        use codape_core::types::{Message, MessageContent};

        let tmp = tempfile::tempdir().unwrap();
        let mut harness = TuiHarness::new(tmp.path(), tmp.path());

        // A session with nothing in it is a real answer, not an error: the
        // command reports that there is nothing to compact rather than
        // claiming it compacted zero messages.
        harness.submit("/compact");
        assert!(
            harness.screen().contains("already compact"),
            "/compact on an empty session: {}",
            harness.screen()
        );

        // Give the session enough messages that compaction has something to
        // do, then compact. The engine owns the messages; `/compact` has to
        // reach through to it rather than truncating the view.
        {
            let engine = harness.repl.session.engine.as_mut().expect("engine");
            let mut session = engine.session().clone();
            for index in 0..12 {
                session.messages.push(Message {
                    role: if index % 2 == 0 {
                        codape_core::types::Role::User
                    } else {
                        codape_core::types::Role::Assistant
                    },
                    content: MessageContent::Text(format!("message {index}")),
                });
            }
            engine.set_session(session);
        }
        harness.submit("/compact");
        assert!(
            harness.screen().contains("Context compacted")
                || harness.screen().contains("already compact"),
            "/compact did not answer: {}",
            harness.screen()
        );

        // `/plan` puts the current plan in an overlay rather than appending a
        // paragraph, and an empty plan is stated as such.
        harness.ui.overlays.clear();
        harness.submit("/plan");
        let Some(codape_ui::overlay::Overlay::Detail { title, body, .. }) =
            harness.ui.overlays.top()
        else {
            panic!(
                "`/plan` did not open a detail overlay: {:?}",
                harness.ui.overlays.top()
            );
        };
        assert_eq!(title, "Current Plan");
        assert!(body.contains("No active plan"), "{body}");
    }

    /// `/copy` used to write the literal string `(last message content)` and
    /// report success: the dispatcher gave it a message *count*, and a count
    /// cannot be copied. This drives the real TUI path so the assertion is
    /// about what reaches the clipboard, not about what a handler returned.
    ///
    /// Run in the `ENV_LOCK` and with `pbcopy` replaced on `PATH`, because a
    /// test that copied to the developer's real clipboard would be another way
    /// of writing to something that is not the test's.
    ///
    /// Unix only, and not because the command is Unix only. A PATH shim cannot
    /// stand in for the helper on Windows: `CreateProcessW` resolves
    /// `clip` to `%SystemRoot%\System32\clip.exe` before it ever consults
    /// `PATH`, so a `clip` script on the front of `PATH` is not what runs. This
    /// test did run there, reached the real `clip.exe`, and wrote the session
    /// to the runner's clipboard before failing on the missing capture file —
    /// the exact thing the paragraph above promises it will not do. There is no
    /// seam to intercept, so the honest fix is to state the platform the
    /// interception works on rather than leave a test that lies about it. The
    /// Windows helper is covered by `codape_core::clipboard`'s platform test,
    /// which reads the table `clip` comes from instead of running it.
    #[cfg(unix)]
    #[tokio::test]
    #[allow(unsafe_code)] // PATH mutation is unsafe in edition 2024; ENV_LOCK guards it.
    #[allow(clippy::await_holding_lock)] // ENV_LOCK keeps the fake `pbcopy` on PATH across the await, on purpose.
    async fn copy_puts_the_session_text_on_the_clipboard() {
        use codape_core::types::{Message, MessageContent};

        let _guard = crate::ENV_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        let tmp = tempfile::tempdir().unwrap();
        let bin = tmp.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        let copied = tmp.path().join("clipboard.txt");
        // A stand-in `pbcopy` (and `xclip`) that records its stdin instead of
        // touching the system clipboard. Written as a shell script so the test
        // does not need a second binary to exist, and named after all three
        // clipboard tools so it works on whichever platform runs it.
        let script = format!("#!/bin/sh\ncat > '{}'\n", copied.display());
        for name in ["pbcopy", "xclip", "clip"] {
            let path = bin.join(name);
            std::fs::write(&path, &script).unwrap();
            let mut perms = std::fs::metadata(&path).unwrap().permissions();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                perms.set_mode(0o755);
            }
            std::fs::set_permissions(&path, perms).unwrap();
        }

        // In front of PATH, never in place of it: `ENV_LOCK` is cooperative
        // and concurrent tests still need the real directories for `sh` and
        // friends. See `tmux.rs` for the interference this cost once.
        let previous = std::env::var_os("PATH");
        // `bin` is moved into the iterator: nothing below needs it again.
        let mock_first = std::env::join_paths(
            std::iter::once(bin).chain(
                previous
                    .as_deref()
                    .map(std::env::split_paths)
                    .into_iter()
                    .flatten(),
            ),
        )
        .unwrap();
        // SAFETY: `ENV_LOCK` is held for this test.
        unsafe { std::env::set_var("PATH", &mock_first) };

        let mut harness = TuiHarness::new(tmp.path(), tmp.path());
        {
            let engine = harness.repl.session.engine.as_mut().expect("engine");
            let mut session = engine.session().clone();
            session
                .messages
                .push(Message::user("what does this test prove"));
            session.messages.push(Message {
                role: codape_core::types::Role::Assistant,
                content: MessageContent::Text("that /copy copies real text".into()),
            });
            engine.set_session(session);
        }

        harness.submit("/copy");

        // SAFETY: as above.
        unsafe {
            match previous {
                Some(path) => std::env::set_var("PATH", path),
                None => std::env::remove_var("PATH"),
            }
        }

        let screen = harness.screen();
        assert!(
            screen.contains("Copied the transcript"),
            "/copy did not report copying the transcript: {screen}"
        );
        let written =
            std::fs::read_to_string(&copied).expect("`/copy` wrote nothing to the clipboard");
        assert!(
            written.contains("what does this test prove"),
            "the clipboard does not contain the session's text: {written:?}"
        );
        assert!(
            written.contains("that /copy copies real text"),
            "the clipboard is missing the assistant turn: {written:?}"
        );
        assert!(
            !written.contains("(last message content)"),
            "/copy still writes its old placeholder: {written:?}"
        );
    }

    /// A chord typed through the key handler runs the action bound to it.
    ///
    /// The unit tests in `codape_ui::keybindings` pin the parser and the
    /// tracker; this pins that the REPL actually consults the tracker before
    /// its own table, so a chord in a file is not merely parsed and then
    /// ignored.
    #[tokio::test]
    async fn a_chord_from_the_keymap_runs_its_action() {
        let tmp = tempfile::tempdir().unwrap();
        let mut harness = TuiHarness::new(tmp.path(), tmp.path());

        // Help is a Dialog and closes on the next key, which makes "did it
        // open" observable without starting a turn.
        let mut bindings = harness.repl.ui.keybindings.clone();
        bindings.assign(
            codape_ui::keybindings::Action::Help,
            codape_ui::keybindings::Chord::parse("ctrl+x ctrl+e").unwrap(),
        );
        harness.repl.ui.keybindings = bindings;

        let mut live = InteractiveLive::new();
        let chat = crossterm::event::KeyModifiers::CONTROL;
        let flow = harness
            .press_with(
                &mut live,
                crossterm::event::KeyEvent::new(KeyCode::Char('x'), chat),
            )
            .await;
        assert_eq!(
            flow,
            TuiKeyFlow::Handled,
            "the first half of the chord was not held"
        );
        assert!(
            harness.ui.overlays.top().is_none(),
            "the first half opened something instead of waiting: {:?}",
            harness.ui.overlays.top()
        );
        assert!(
            live.chord.is_pending(),
            "the first half was not recorded as a held sequence"
        );

        harness
            .press_with(
                &mut live,
                crossterm::event::KeyEvent::new(KeyCode::Char('e'), chat),
            )
            .await;
        assert!(
            matches!(
                harness.ui.overlays.top(),
                Some(codape_ui::overlay::Overlay::Detail { title, .. }) if title == "Help"
            ),
            "the completed chord did not run the help action: {:?}",
            harness.ui.overlays.top()
        );
    }

    /// A prefix with no second half falls back to what the key means alone.
    ///
    /// The event loop owns the timer, so this test plays its part: it holds
    /// the prefix, expires it the way the loop does, and presses the replayed
    /// key. If the tracker dropped the prefix instead, `ctrl+x` would stop
    /// opening the editor the moment anything was bound to `ctrl+x …`.
    #[tokio::test]
    async fn an_expired_prefix_still_opens_the_external_editor() {
        let tmp = tempfile::tempdir().unwrap();
        let mut harness = TuiHarness::new(tmp.path(), tmp.path());

        let mut bindings = harness.repl.ui.keybindings.clone();
        bindings.assign(
            codape_ui::keybindings::Action::Help,
            codape_ui::keybindings::Chord::parse("ctrl+x ctrl+e").unwrap(),
        );
        harness.repl.ui.keybindings = bindings;

        let mut live = InteractiveLive::new();
        let ctrl = crossterm::event::KeyModifiers::CONTROL;
        let x = crossterm::event::KeyEvent::new(KeyCode::Char('x'), ctrl);
        harness.press_with(&mut live, x).await;
        assert!(live.chord.is_pending());

        let replay = live.chord.expire().expect("the prefix was not replayed");
        let flow = harness.press_with(&mut live, replay).await;
        assert_eq!(
            flow,
            TuiKeyFlow::ExternalEditor,
            "the replayed ctrl+x did not reach the editor binding"
        );
    }

    /// `shift+up` walks a line at a time up the transcript, and `esc` drops
    /// what was selected.
    ///
    /// The unit tests in `codape_ui::state` pin the arithmetic; this pins that
    /// the keys are bound to it, reach it through the same table the rest of
    /// the shortcuts use, and leave the transcript's own keys (the plain
    /// arrows) alone.
    #[tokio::test]
    async fn shift_arrows_select_the_transcript_from_the_newest_line() {
        let tmp = tempfile::tempdir().unwrap();
        let mut harness = TuiHarness::new(tmp.path(), tmp.path());
        // The renderer records this in a real frame; a harness has no frame.
        harness.ui.messages.area = ratatui::layout::Rect {
            x: 0,
            y: 2,
            width: 40,
            height: 10,
        };

        let shift = KeyModifiers::SHIFT;
        let mut live = InteractiveLive::new();
        harness
            .press_with(
                &mut live,
                crossterm::event::KeyEvent::new(KeyCode::Up, shift),
            )
            .await;
        let selection = harness
            .ui
            .selection
            .expect("shift+up did not start a selection");
        assert_eq!(
            selection.normalized(),
            ((0, 10), (39, 11)),
            "the first press selects the newest line upward one row"
        );

        harness
            .press_with(
                &mut live,
                crossterm::event::KeyEvent::new(KeyCode::Up, shift),
            )
            .await;
        assert_eq!(
            harness
                .ui
                .selection
                .expect("the selection was dropped")
                .normalized(),
            ((0, 9), (39, 11))
        );
        assert!(
            harness.ui.input.text.is_empty(),
            "the selection keys typed into the prompt: {:?}",
            harness.ui.input.text
        );

        // The plain arrow keeps its own meaning: it scrolls, and it does not
        // move the selection.
        harness
            .press_with(
                &mut live,
                crossterm::event::KeyEvent::new(KeyCode::Up, KeyModifiers::NONE),
            )
            .await;
        assert_eq!(
            harness
                .ui
                .selection
                .expect("the selection was dropped")
                .normalized(),
            ((0, 9), (39, 11)),
            "the scroll key moved the selection"
        );

        // Esc ends it, which is what Esc means everywhere else.
        harness
            .press_with(
                &mut live,
                crossterm::event::KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
            )
            .await;
        assert!(
            harness.ui.selection.is_none(),
            "esc left the selection up: {:?}",
            harness.ui.selection
        );
    }

    /// A selection follows the transcript's rectangle, not the screen's.
    ///
    /// The keys remember rows, and a row only means the newest line while the
    /// transcript still reaches it. A wrapped prompt gives rows back to the
    /// chrome below, and an extension pressed after that has to walk up from
    /// where the transcript now ends — otherwise one press takes a row above
    /// the newest line, and a copy takes the input rule with it.
    #[tokio::test]
    async fn an_extension_walks_from_where_the_transcript_now_ends() {
        let tmp = tempfile::tempdir().unwrap();
        let mut harness = TuiHarness::new(tmp.path(), tmp.path());
        harness.ui.messages.area = ratatui::layout::Rect {
            x: 0,
            y: 2,
            width: 40,
            height: 10,
        };

        let shift = KeyModifiers::SHIFT;
        let mut live = InteractiveLive::new();
        harness
            .press_with(
                &mut live,
                crossterm::event::KeyEvent::new(KeyCode::Up, shift),
            )
            .await;
        assert_eq!(
            harness.ui.selection.expect("no selection").normalized(),
            ((0, 10), (39, 11))
        );

        // The input grows by three rows, so the transcript ends at row 8.
        harness.ui.messages.area = ratatui::layout::Rect {
            height: 7,
            ..harness.ui.messages.area
        };
        harness
            .press_with(
                &mut live,
                crossterm::event::KeyEvent::new(KeyCode::Up, shift),
            )
            .await;

        assert_eq!(
            harness
                .ui
                .selection
                .expect("the selection was dropped")
                .normalized(),
            ((0, 7), (39, 8)),
            "the extension walked from the row the transcript no longer has"
        );
        assert_eq!(
            harness
                .ui
                .selection
                .expect("the selection was dropped")
                .transcript(),
            Some(harness.ui.messages.area),
            "the selection did not adopt the transcript it was extended in"
        );
    }

    #[tokio::test]
    async fn ctrl_shift_c_reports_the_copy_instead_of_doing_it_itself() {
        let tmp = tempfile::tempdir().unwrap();
        let mut harness = TuiHarness::new(tmp.path(), tmp.path());

        // The handler cannot reach the frame snapshot or the clipboard, so it
        // reports the intent and the event loop performs it. This pins that
        // contract: the key resolves, and it does not fall through to the
        // prompt as a literal character.
        let flow = {
            let mut live = InteractiveLive::new();
            let mut vim = codape_ui::vim::VimState::new_insert();
            harness
                .repl
                .handle_key_event(
                    crossterm::event::KeyEvent::new(
                        KeyCode::Char('c'),
                        KeyModifiers::CONTROL | KeyModifiers::SHIFT,
                    ),
                    &mut harness.ui,
                    &mut live,
                    &mut vim,
                    &mut harness.thinking,
                    &mut harness.query_done_rx,
                    &mut harness.elicit_rx,
                    &mut harness.tui_elicit_rx,
                    &mut harness.queued,
                )
                .await
        };

        assert_eq!(
            flow,
            TuiKeyFlow::CopyTranscript,
            "ctrl+shift+c did not ask the loop to copy the transcript"
        );
        assert!(
            harness.ui.input.text.is_empty(),
            "the copy key typed into the prompt: {:?}",
            harness.ui.input.text
        );
    }

    #[tokio::test]
    async fn ctrl_shift_c_is_still_the_way_out_of_a_dialog() {
        let tmp = tempfile::tempdir().unwrap();
        let mut harness = TuiHarness::new(tmp.path(), tmp.path());

        // With something modal up, the copy action declines (the key table is
        // not what has the keyboard), and the interrupt has to catch the key
        // instead of letting it type a `c` behind the dialog or do nothing.
        harness
            .ui
            .overlays
            .push(codape_ui::overlay::Overlay::Detail {
                title: "Help".to_string(),
                body: "keys".to_string(),
                scroll: 0,
            });

        let mut live = InteractiveLive::new();
        let mut vim = codape_ui::vim::VimState::new_insert();
        let flow = harness
            .repl
            .handle_key_event(
                crossterm::event::KeyEvent::new(
                    KeyCode::Char('c'),
                    KeyModifiers::CONTROL | KeyModifiers::SHIFT,
                ),
                &mut harness.ui,
                &mut live,
                &mut vim,
                &mut harness.thinking,
                &mut harness.query_done_rx,
                &mut harness.elicit_rx,
                &mut harness.tui_elicit_rx,
                &mut harness.queued,
            )
            .await;

        assert_eq!(flow, TuiKeyFlow::Handled, "the dialog was left open");
        assert!(
            !harness.ui.overlays.is_active(),
            "ctrl+shift+c did not close the dialog, and did not copy either"
        );
    }

    #[tokio::test]
    async fn plain_ctrl_c_still_interrupts_rather_than_copying() {
        let tmp = tempfile::tempdir().unwrap();
        let mut harness = TuiHarness::new(tmp.path(), tmp.path());

        // The two meanings share a letter. This pins which one wins without
        // shift: with a line typed, ctrl+c clears it, exactly as before the
        // copy key existed.
        harness.ui.input.text = "half a prompt".to_string();
        harness.ui.input.cursor = harness.ui.input.text.len();

        let mut live = InteractiveLive::new();
        let mut vim = codape_ui::vim::VimState::new_insert();
        let flow = harness
            .repl
            .handle_key_event(
                crossterm::event::KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
                &mut harness.ui,
                &mut live,
                &mut vim,
                &mut harness.thinking,
                &mut harness.query_done_rx,
                &mut harness.elicit_rx,
                &mut harness.tui_elicit_rx,
                &mut harness.queued,
            )
            .await;

        assert_eq!(
            flow,
            TuiKeyFlow::Handled,
            "plain ctrl+c asked for a copy instead of interrupting"
        );
        assert!(
            harness.ui.input.text.is_empty(),
            "plain ctrl+c left the cleared line behind: {:?}",
            harness.ui.input.text
        );
    }

    #[tokio::test]
    async fn keybindings_answers_through_the_transcript() {
        let tmp = tempfile::tempdir().unwrap();
        let mut harness = TuiHarness::new(tmp.path(), tmp.path());

        // `/keybindings` re-reads the files, which is what makes it useful
        // after an edit, and prints where the bindings came from. `/vim` is
        // deliberately not driven here: it writes `settings.json` in the real
        // config home, and a test has no business editing that. The write path
        // has its own test in `codape-commands`, where the directory is a
        // parameter.
        harness.submit("/keybindings");

        let screen = harness.screen();
        assert!(
            screen.contains("Keybindings"),
            "`/keybindings` printed nothing: {screen}"
        );
        assert!(
            screen.contains("Sources"),
            "`/keybindings` did not say where the bindings came from: {screen}"
        );
    }

    #[tokio::test]
    async fn a_bare_resume_offers_the_sessions_instead_of_picking_one() {
        let tmp = tempfile::tempdir().unwrap();
        let mut harness = TuiHarness::new(tmp.path(), tmp.path());

        harness.submit("/resume");

        // "resume" with nothing after it is a request to choose. Taking the
        // newest on the person's behalf made the one case they could not see
        // the one that decided for them.
        assert!(
            matches!(
                harness.ui.overlays.top(),
                Some(codape_ui::overlay::Overlay::List(_))
            ),
            "`/resume` with no argument did not offer a list: {:?}",
            harness.ui.overlays.top()
        );
        assert!(
            !harness.screen().contains("Error"),
            "listing the sessions errored: {}",
            harness.screen()
        );
    }

    #[tokio::test]
    async fn ctrl_r_opens_the_history_search_and_enter_puts_it_on_the_line() {
        let tmp = tempfile::tempdir().unwrap();
        let mut repl = repl_with_keys(tmp.path());
        let mut ui_state = codape_ui::state::UiState::new();
        ui_state.input.history = vec!["cargo test".into(), "git status".into()];
        ui_state.input.text = "draft".into();
        let mut live = InteractiveLive::new();
        let mut vim = codape_ui::vim::VimState::new_insert();
        let mut thinking = false;
        let mut query_done_rx = None;
        let mut elicit_rx = None;
        let mut tui_elicit_rx = None;
        let mut queued = std::collections::VecDeque::new();

        let flow = repl
            .handle_key_event(
                ctrl('r'),
                &mut ui_state,
                &mut live,
                &mut vim,
                &mut thinking,
                &mut query_done_rx,
                &mut elicit_rx,
                &mut tui_elicit_rx,
                &mut queued,
            )
            .await;
        assert_eq!(flow, TuiKeyFlow::Handled);
        assert!(ui_state.history_search.is_some(), "Ctrl+R did not open");
        assert_eq!(
            ui_state.history_search.as_ref().unwrap().original(),
            "draft"
        );

        // Typing narrows, and the query must not land on the input line.
        for c in "git".chars() {
            repl.handle_key_event(
                press(KeyCode::Char(c)),
                &mut ui_state,
                &mut live,
                &mut vim,
                &mut thinking,
                &mut query_done_rx,
                &mut elicit_rx,
                &mut tui_elicit_rx,
                &mut queued,
            )
            .await;
        }
        assert_eq!(ui_state.input.text, "draft", "the query edited the line");
        assert_eq!(ui_state.history_search.as_ref().unwrap().query(), "git");

        // Enter accepts rather than submitting: no turn starts.
        repl.handle_key_event(
            press(KeyCode::Enter),
            &mut ui_state,
            &mut live,
            &mut vim,
            &mut thinking,
            &mut query_done_rx,
            &mut elicit_rx,
            &mut tui_elicit_rx,
            &mut queued,
        )
        .await;
        assert!(ui_state.history_search.is_none(), "the search stayed open");
        assert_eq!(ui_state.input.text, "git status");
        assert!(!thinking, "Enter started a turn instead of accepting");
        assert!(query_done_rx.is_none());
    }

    #[tokio::test]
    async fn the_settings_menu_opens_filters_and_closes() {
        // Opening and filtering only read the settings file; the write is
        // exercised end to end by the PTY test, which can give the child a
        // config home of its own. Driving that here would mean mutating the
        // process environment, which this crate forbids `unsafe` for.
        let tmp = tempfile::tempdir().unwrap();
        let mut repl = repl_with_keys(tmp.path());
        let mut ui_state = codape_ui::state::UiState::new();
        let mut live = InteractiveLive::new();
        let mut vim = codape_ui::vim::VimState::new_insert();
        let mut thinking = false;
        let mut query_done_rx = None;
        let mut elicit_rx = None;
        let mut tui_elicit_rx = None;
        let mut queued = std::collections::VecDeque::new();

        repl.handle_key_event(
            crossterm::event::KeyEvent::new(KeyCode::Char('c'), KeyModifiers::ALT),
            &mut ui_state,
            &mut live,
            &mut vim,
            &mut thinking,
            &mut query_done_rx,
            &mut elicit_rx,
            &mut tui_elicit_rx,
            &mut queued,
        )
        .await;
        let Some(codape_ui::overlay::Overlay::Settings(picker)) = ui_state.overlays.top() else {
            panic!("Alt+C did not open the menu: {:?}", ui_state.overlays.top());
        };
        assert_eq!(picker.title, "Settings");
        assert_eq!(
            picker.items.len(),
            crate::settings_menu::ROWS.len(),
            "the menu does not offer every row"
        );

        // Typing filters the menu rather than reaching the prompt.
        for c in "Vim".chars() {
            repl.handle_key_event(
                press(KeyCode::Char(c)),
                &mut ui_state,
                &mut live,
                &mut vim,
                &mut thinking,
                &mut query_done_rx,
                &mut elicit_rx,
                &mut tui_elicit_rx,
                &mut queued,
            )
            .await;
        }
        let Some(codape_ui::overlay::Overlay::Settings(picker)) = ui_state.overlays.top() else {
            panic!("the menu closed while filtering");
        };
        assert_eq!(picker.query, "Vim");
        assert_eq!(picker.visible().len(), 1, "the filter did not narrow");
        assert!(
            ui_state.input.text.is_empty(),
            "the filter reached the line"
        );

        // Esc closes it and leaves nothing behind.
        repl.handle_key_event(
            press(KeyCode::Esc),
            &mut ui_state,
            &mut live,
            &mut vim,
            &mut thinking,
            &mut query_done_rx,
            &mut elicit_rx,
            &mut tui_elicit_rx,
            &mut queued,
        )
        .await;
        assert!(ui_state.overlays.top().is_none(), "the menu stayed open");
    }

    #[tokio::test]
    async fn escaping_the_history_search_restores_the_draft() {
        let tmp = tempfile::tempdir().unwrap();
        let mut repl = repl_with_keys(tmp.path());
        let mut ui_state = codape_ui::state::UiState::new();
        ui_state.input.history = vec!["cargo test".into()];
        ui_state.input.text = "kept".into();
        let mut live = InteractiveLive::new();
        let mut vim = codape_ui::vim::VimState::new_insert();
        let mut thinking = false;
        let mut query_done_rx = None;
        let mut elicit_rx = None;
        let mut tui_elicit_rx = None;
        let mut queued = std::collections::VecDeque::new();

        for key in [ctrl('r'), press(KeyCode::Char('x')), press(KeyCode::Esc)] {
            repl.handle_key_event(
                key,
                &mut ui_state,
                &mut live,
                &mut vim,
                &mut thinking,
                &mut query_done_rx,
                &mut elicit_rx,
                &mut tui_elicit_rx,
                &mut queued,
            )
            .await;
        }
        assert!(ui_state.history_search.is_none());
        assert_eq!(ui_state.input.text, "kept", "Esc lost the draft");
    }

    /// A key from `keybindings.json` reaches the branch it names.
    ///
    /// The point of the table is that the handler consults it rather than a
    /// second copy of the defaults: a key that resolves to an action but never
    /// reaches the code that performs it would make the file decorative.
    #[tokio::test]
    async fn a_remapped_key_reaches_its_action() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("keybindings.json");
        std::fs::write(
            &file,
            r#"{"bindings":[{"context":"Global","bindings":{"ctrl+j":"app:toggleToolOutput"}},
                            {"context":"Chat","bindings":{"esc":null}}]}"#,
        )
        .unwrap();
        let loaded = codape_ui::keybindings::KeyBindings::load(&[&file]);
        assert!(loaded.notes.is_empty(), "{:?}", loaded.notes);

        let mut repl = repl_with_keys(tmp.path());
        repl.ui.keybindings = loaded.bindings;
        let mut ui_state = codape_ui::state::UiState::new();
        ui_state.messages.push(codape_ui::message_list::Message {
            role: codape_ui::message_list::MessageRole::ToolCall,
            content: "Read(src/lib.rs)".into(),
            tool_name: Some("Read".into()),
            streaming: false,
            folded: false,
            image: None,
        });
        let mut live = InteractiveLive::new();
        let mut vim = codape_ui::vim::VimState::new_insert();
        let mut thinking = false;
        let mut query_done_rx = None;
        let mut elicit_rx = None;
        let mut tui_elicit_rx = None;
        let mut queued = std::collections::VecDeque::new();

        repl.handle_key_event(
            ctrl('j'),
            &mut ui_state,
            &mut live,
            &mut vim,
            &mut thinking,
            &mut query_done_rx,
            &mut elicit_rx,
            &mut tui_elicit_rx,
            &mut queued,
        )
        .await;
        assert!(
            ui_state.messages.messages[0].folded,
            "the rebound key did not fold the tool output"
        );

        // Esc still stops a run: the default survived the file, which only
        // added a key. This is the branch the table was just moved onto, so
        // the test would catch it going back to a literal that no longer
        // matches what the session resolves.
        thinking = true;
        repl.handle_key_event(
            press(KeyCode::Esc),
            &mut ui_state,
            &mut live,
            &mut vim,
            &mut thinking,
            &mut query_done_rx,
            &mut elicit_rx,
            &mut tui_elicit_rx,
            &mut queued,
        )
        .await;
        assert!(!thinking, "Esc no longer cancels the running turn");
    }

    fn alt(c: char) -> crossterm::event::KeyEvent {
        crossterm::event::KeyEvent::new(KeyCode::Char(c), KeyModifiers::ALT)
    }

    /// Press `key` against a fresh UI state, for a test that only cares what
    /// the key did to the overlay stack.
    macro_rules! press_key {
        ($repl:expr, $ui_state:expr, $live:expr, $vim:expr, $key:expr) => {{
            let mut thinking = false;
            let mut query_done_rx = None;
            let mut elicit_rx = None;
            let mut tui_elicit_rx = None;
            let mut queued = std::collections::VecDeque::new();
            $repl
                .handle_key_event(
                    $key,
                    $ui_state,
                    $live,
                    $vim,
                    &mut thinking,
                    &mut query_done_rx,
                    &mut elicit_rx,
                    &mut tui_elicit_rx,
                    &mut queued,
                )
                .await
        }};
    }

    #[tokio::test]
    async fn the_help_page_opens_from_its_key() {
        let tmp = tempfile::tempdir().unwrap();
        let mut repl = repl_with_keys(tmp.path());
        let mut ui_state = codape_ui::state::UiState::new();
        let mut live = InteractiveLive::new();
        let mut vim = codape_ui::vim::VimState::new_insert();

        press_key!(&mut repl, &mut ui_state, &mut live, &mut vim, alt('h'));

        match ui_state.overlays.top() {
            Some(codape_ui::overlay::Overlay::Detail { title, body, .. }) => {
                assert_eq!(title, "Help");
                // The page is generated from the live table, so the default
                // keystroke has to appear in it rather than only the sentence.
                assert!(body.contains("ctrl+g"), "{body}");
                assert!(body.contains("built-in defaults"), "{body}");
            }
            other => panic!("expected the help page, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn the_rewind_list_numbers_the_engines_messages_not_the_drawn_ones() {
        let tmp = tempfile::tempdir().unwrap();
        let mut repl = repl_with_keys(tmp.path());
        {
            let engine = repl.session.engine.as_mut().expect("engine");
            let mut session = engine.session().clone();
            session.messages = vec![
                codape_core::types::Message::user("first prompt"),
                codape_core::types::Message::assistant("first answer"),
                codape_core::types::Message::user("second prompt"),
            ];
            engine.set_session(session);
        }
        let mut ui_state = codape_ui::state::UiState::new();
        // A notice the session drew but never sent. It is not a rewind target,
        // and numbering from it would shift every number by one.
        ui_state.messages.push(codape_ui::message_list::Message {
            role: codape_ui::message_list::MessageRole::System,
            content: "notice".into(),
            tool_name: None,
            streaming: false,
            folded: false,
            image: None,
        });
        let mut live = InteractiveLive::new();
        let mut vim = codape_ui::vim::VimState::new_insert();

        press_key!(&mut repl, &mut ui_state, &mut live, &mut vim, alt('r'));
        let picker = match ui_state.overlays.top() {
            Some(codape_ui::overlay::Overlay::List(picker)) => picker,
            other => panic!("expected the rewind list, got {other:?}"),
        };
        assert_eq!(
            picker.items.len(),
            3,
            "the list must be the engine's three messages, not the drawn one"
        );
        // Newest first: rewinding to the third message removes nothing, which
        // is what makes it the sensible first row.
        assert_eq!(picker.items[0].key, "3");
        assert_eq!(picker.items[2].key, "1");

        // Down then Enter accepts message 2 and truncates the session there.
        press_key!(
            &mut repl,
            &mut ui_state,
            &mut live,
            &mut vim,
            press(KeyCode::Down)
        );
        press_key!(
            &mut repl,
            &mut ui_state,
            &mut live,
            &mut vim,
            press(KeyCode::Enter)
        );
        assert!(ui_state.overlays.top().is_none(), "the list stayed open");
        let engine = repl.session.engine.as_ref().expect("engine");
        assert_eq!(engine.session().messages.len(), 2);
    }

    /// The newest row is the one the highlight starts on, and its number is the
    /// message count — so the list's default choice is a rewind to where the
    /// session already is. That has to succeed and remove nothing; it used to
    /// be rejected as "message not found", which made pressing Enter on the
    /// opening row always fail.
    #[tokio::test]
    async fn accepting_the_newest_rewind_row_removes_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let mut repl = repl_with_keys(tmp.path());
        {
            let engine = repl.session.engine.as_mut().expect("engine");
            let mut session = engine.session().clone();
            session.messages = vec![
                codape_core::types::Message::user("first prompt"),
                codape_core::types::Message::assistant("first answer"),
            ];
            engine.set_session(session);
        }
        let mut ui_state = codape_ui::state::UiState::new();
        let mut live = InteractiveLive::new();
        let mut vim = codape_ui::vim::VimState::new_insert();

        press_key!(&mut repl, &mut ui_state, &mut live, &mut vim, alt('r'));
        let picker = match ui_state.overlays.top() {
            Some(codape_ui::overlay::Overlay::List(picker)) => picker,
            other => panic!("expected the rewind list, got {other:?}"),
        };
        assert_eq!(picker.items[0].key, "2", "the newest row is the count");

        // Enter on the opening row: no error, no truncation.
        press_key!(
            &mut repl,
            &mut ui_state,
            &mut live,
            &mut vim,
            press(KeyCode::Enter)
        );
        assert!(ui_state.overlays.top().is_none(), "the list stayed open");
        let engine = repl.session.engine.as_ref().expect("engine");
        assert_eq!(
            engine.session().messages.len(),
            2,
            "a rewind to the current message changed the session"
        );
        let last = ui_state
            .messages
            .messages
            .last()
            .map(|message| message.content.clone())
            .unwrap_or_default();
        assert!(
            last.contains("Rewound to message 2") && last.contains("0 messages removed"),
            "the newest row reported something other than a no-op: {last}"
        );
    }

    #[tokio::test]
    async fn a_modal_list_takes_typing_before_the_input_line() {
        let tmp = tempfile::tempdir().unwrap();
        let mut repl = repl_with_keys(tmp.path());
        let mut ui_state = codape_ui::state::UiState::new();
        ui_state.input.text = "draft".into();
        ui_state.overlays.push(codape_ui::overlay::Overlay::List(
            crate::session_lists::theme_rows(&["dark".to_string(), "light".to_string()], "dark"),
        ));
        let mut live = InteractiveLive::new();
        let mut vim = codape_ui::vim::VimState::new_insert();

        for c in "lig".chars() {
            press_key!(
                &mut repl,
                &mut ui_state,
                &mut live,
                &mut vim,
                press(KeyCode::Char(c))
            );
        }
        match ui_state.overlays.top() {
            Some(codape_ui::overlay::Overlay::List(picker)) => {
                assert_eq!(picker.query, "lig");
                assert_eq!(picker.visible().len(), 1, "the list did not narrow");
            }
            other => panic!("the list closed: {other:?}"),
        }
        assert_eq!(ui_state.input.text, "draft", "the query reached the line");

        // Esc closes it and leaves the line alone, the way Esc closes every
        // other modal.
        press_key!(
            &mut repl,
            &mut ui_state,
            &mut live,
            &mut vim,
            press(KeyCode::Esc)
        );
        assert!(
            ui_state.overlays.top().is_none(),
            "Esc did not close the list"
        );
        assert_eq!(ui_state.input.text, "draft");
    }

    #[tokio::test]
    async fn an_opener_does_not_stack_a_list_on_an_open_overlay() {
        let tmp = tempfile::tempdir().unwrap();
        let mut repl = repl_with_keys(tmp.path());
        let mut ui_state = codape_ui::state::UiState::new();
        ui_state
            .overlays
            .push(codape_ui::overlay::Overlay::Confirm {
                message: "Run it?".into(),
            });
        let mut live = InteractiveLive::new();
        let mut vim = codape_ui::vim::VimState::new_insert();

        let depth = ui_state.overlays.len();
        press_key!(&mut repl, &mut ui_state, &mut live, &mut vim, alt('r'));
        assert_eq!(
            ui_state.overlays.len(),
            depth,
            "a list was pushed over a confirmation"
        );
    }

    #[test]
    fn a_row_preview_takes_the_first_line_and_clips_on_a_character_boundary() {
        assert_eq!(truncate_for_row("hello\nsecond", 48), "hello");
        assert_eq!(
            truncate_for_row("\n\n   spaced   \nrest", 48),
            "spaced",
            "blank lines are skipped, and the line is trimmed"
        );
        assert_eq!(
            truncate_for_row("абвгдеёжз", 4),
            "абвг…",
            "clipping counts characters, not bytes"
        );
        assert_eq!(
            truncate_for_row("short", 48),
            "short",
            "no ellipsis when it fits"
        );
    }

    /// The command prints the live table, its provenance, and the problems it
    /// found — the three things a person needs to explain why a key does not
    /// do what they wrote.
    #[test]
    fn keybindings_command_prints_the_table_and_its_sources() {
        let mut repl = ReplLoop::new("/tmp".into(), ModelId::sonnet());
        let defaults = repl.handle_keybindings_command();
        assert!(defaults.contains("built-in defaults only"), "{defaults}");
        assert!(defaults.contains("ctrl+o"), "{defaults}");
        assert!(defaults.contains("app:toggleToolOutput"), "{defaults}");
        assert!(defaults.contains("HistorySearch"), "{defaults}");

        repl.ui.keybinding_sources = vec![std::path::PathBuf::from("/tmp/keybindings.json")];
        repl.ui.keybinding_notes = vec!["Global: \"ctl+j\" is not a modifier".into()];
        let reported = repl.handle_keybindings_command();
        assert!(reported.contains("/tmp/keybindings.json"), "{reported}");
        assert!(reported.contains("1 problem(s)"), "{reported}");
        assert!(reported.contains("not a modifier"), "{reported}");
    }

    #[tokio::test]
    async fn an_attached_picture_reaches_the_transcript_and_the_turn() {
        // The picture path has two halves that can silently disagree: the
        // transcript row is what the person sees, and `pending_images` is what
        // the engine sends. Draining one without the other leaves either a
        // blank row or a turn that sends bytes nobody was shown.
        let tmp = tempfile::tempdir().unwrap();
        let mut repl = repl_with_keys(tmp.path());

        let block = codape_core::types::ImageBlock {
            media_type: "image/png".into(),
            data: "iVBORw0KGgo=".into(),
        };
        repl.session.effects.pending_images.push(block);

        let mut ui_state = codape_ui::state::UiState::new();
        let mut thinking = false;
        let mut phase = InteractivePhase::Idle;
        let mut query_done_rx = None;
        let mut elicit_rx = None;
        let mut tui_elicit_rx = None;
        let mut queued = std::collections::VecDeque::new();

        repl.process_tui_input(
            "what is wrong with this",
            &mut ui_state,
            &mut thinking,
            &mut phase,
            &mut query_done_rx,
            &mut elicit_rx,
            &mut tui_elicit_rx,
            &mut queued,
        );

        let picture = ui_state
            .messages
            .messages
            .iter()
            .find(|message| message.image.is_some())
            .expect("the attached picture has no transcript row");
        assert_eq!(picture.content, "[image: image/png]");
        assert_eq!(picture.role, codape_ui::message_list::MessageRole::User);
        // The turn took the bytes and cleared the slot, so a retry does not
        // send the same screenshot twice. Drawing the row must not be what
        // emptied it: the transcript push happens before the turn is built.
        assert!(
            repl.session.effects.pending_images.is_empty(),
            "the turn did not take the attached picture"
        );
    }

    #[tokio::test]
    async fn a_bang_line_never_becomes_a_turn_and_a_bare_bang_is_a_usage_error() {
        // The routing decision: `!` never reaches a slash command or the
        // model, and a bare `!` is a usage error rather than a turn. Both
        // assertions drive the real submit path; asserting on
        // `trim_start_matches` alone would only test the standard library.
        let tmp = tempfile::tempdir().unwrap();
        let mut repl = repl_with_keys(tmp.path());
        allow_the_shell_tool(&repl);

        let mut ui_state = codape_ui::state::UiState::new();
        let mut thinking = false;
        let mut phase = InteractivePhase::Idle;
        let mut query_done_rx = None;
        let mut elicit_rx = None;
        let mut tui_elicit_rx = None;
        let mut queued = std::collections::VecDeque::new();

        repl.process_tui_input(
            "!",
            &mut ui_state,
            &mut thinking,
            &mut phase,
            &mut query_done_rx,
            &mut elicit_rx,
            &mut tui_elicit_rx,
            &mut queued,
        );
        assert!(
            ui_state
                .messages
                .messages
                .iter()
                .any(|message| message.content.contains("Usage: !")),
            "a bare `!` should say how to use it: {:?}",
            ui_state.messages.messages
        );
        assert!(queued.is_empty(), "a bare `!` queued a turn");
        assert!(!thinking, "a bare `!` started a query");

        repl.process_tui_input(
            "!echo hello",
            &mut ui_state,
            &mut thinking,
            &mut phase,
            &mut query_done_rx,
            &mut elicit_rx,
            &mut tui_elicit_rx,
            &mut queued,
        );
        assert!(queued.is_empty(), "`!` text reached the model as a prompt");
        assert!(
            ui_state
                .messages
                .messages
                .iter()
                .any(|message| message.content.contains("$ echo hello")),
            "the command was not echoed as a tool call: {:?}",
            ui_state.messages.messages
        );
    }

    /// Allow the shell tool outright, so a `!` command runs instead of
    /// asking. `Bash` is a dangerous tool with no rules, which by default
    /// means "ask" on every call.
    fn allow_the_shell_tool(repl: &ReplLoop) {
        let checker = repl
            .session
            .engine
            .as_ref()
            .expect("engine")
            .permission_checker();
        checker
            .lock()
            .unwrap()
            .add_rule(codape_core::permissions::PermissionRule {
                tool_name: codape_tools::platform_shell_tool().into(),
                action: codape_core::permissions::PermissionAction::Allow,
                paths: Vec::new(),
                description: "shell allowed for the test".into(),
            })
            .unwrap();
    }

    #[tokio::test]
    async fn a_bang_command_runs_through_the_shell_tool_and_reports_its_output() {
        let tmp = tempfile::tempdir().unwrap();
        let mut repl = repl_with_keys(tmp.path());
        allow_the_shell_tool(&repl);
        let mut ui_state = codape_ui::state::UiState::new();
        let mut thinking = false;
        let mut phase = InteractivePhase::Idle;
        let mut query_done_rx = None;
        let mut elicit_rx = None;
        let mut tui_elicit_rx = None;
        let mut queued = std::collections::VecDeque::new();

        repl.process_tui_input(
            "!echo bang-output",
            &mut ui_state,
            &mut thinking,
            &mut phase,
            &mut query_done_rx,
            &mut elicit_rx,
            &mut tui_elicit_rx,
            &mut queued,
        );

        // The command row is added immediately; the output arrives from the
        // task the dispatcher ran it in.
        assert!(
            ui_state.messages.messages.iter().any(|message| {
                message.role == codape_ui::message_list::MessageRole::ToolCall
                    && message.content.contains("$ echo bang-output")
            }),
            "no command row: {:?}",
            ui_state.messages.messages
        );
        assert!(!thinking, "a `!` command must not start a turn");

        // Drain the result the way the event loop would.
        let mut rx = repl.shell_results.rx.take().expect("shell receiver");
        let result = tokio::time::timeout(std::time::Duration::from_secs(20), rx.recv())
            .await
            .expect("the command did not finish")
            .expect("the result channel closed");
        assert!(!result.is_error, "{:?}", result.output);
        repl.apply_shell_result(result, &mut ui_state);
        assert!(
            ui_state.messages.messages.iter().any(|message| {
                message.role == codape_ui::message_list::MessageRole::ToolResult
                    && message.content.contains("bang-output")
            }),
            "output missing: {:?}",
            ui_state.messages.messages
        );
    }

    #[tokio::test]
    async fn a_bang_command_in_plan_mode_is_refused_not_run() {
        let tmp = tempfile::tempdir().unwrap();
        let mut repl = repl_with_keys(tmp.path());
        let checker = repl
            .session
            .engine
            .as_ref()
            .expect("engine")
            .permission_checker();
        checker
            .lock()
            .unwrap()
            .set_mode(codape_core::permissions::PermissionMode::Plan);

        let mut ui_state = codape_ui::state::UiState::new();
        let mut thinking = false;
        let mut phase = InteractivePhase::Idle;
        let mut query_done_rx = None;
        let mut elicit_rx = None;
        let mut tui_elicit_rx = None;
        let mut queued = std::collections::VecDeque::new();

        repl.process_tui_input(
            "!rm -rf /tmp/should-not-run",
            &mut ui_state,
            &mut thinking,
            &mut phase,
            &mut query_done_rx,
            &mut elicit_rx,
            &mut tui_elicit_rx,
            &mut queued,
        );

        assert!(
            ui_state
                .messages
                .messages
                .iter()
                .any(|message| message.content.contains("Not run:")),
            "a plan-mode refusal was not reported: {:?}",
            ui_state.messages.messages
        );
        assert!(repl.permissions.pending_shell_command.is_none());
    }

    #[tokio::test]
    async fn typing_an_at_mention_opens_the_completion_list() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join("src")).unwrap();
        std::fs::write(tmp.path().join("src/lib.rs"), "fn main() {}").unwrap();
        let mut repl = repl_with_keys(tmp.path());
        let mut ui_state = codape_ui::state::UiState::new();
        let mut live = InteractiveLive::new();
        let mut vim = codape_ui::vim::VimState::new_insert();
        let mut thinking = false;
        let mut query_done_rx = None;
        let mut elicit_rx = None;
        let mut tui_elicit_rx = None;
        let mut queued = std::collections::VecDeque::new();

        for c in "@src/li".chars() {
            repl.handle_key_event(
                press(KeyCode::Char(c)),
                &mut ui_state,
                &mut live,
                &mut vim,
                &mut thinking,
                &mut query_done_rx,
                &mut elicit_rx,
                &mut tui_elicit_rx,
                &mut queued,
            )
            .await;
        }
        let Some(codape_ui::overlay::Overlay::FileMention { query, files, .. }) =
            ui_state.overlays.top()
        else {
            panic!("no mention palette: {:?}", ui_state.overlays.top());
        };
        assert_eq!(query, "src/li");
        assert_eq!(files, &vec!["src/lib.rs".to_string()]);

        // Tab inserts the highlighted path and closes the list.
        repl.handle_key_event(
            press(KeyCode::Tab),
            &mut ui_state,
            &mut live,
            &mut vim,
            &mut thinking,
            &mut query_done_rx,
            &mut elicit_rx,
            &mut tui_elicit_rx,
            &mut queued,
        )
        .await;
        assert!(ui_state.overlays.top().is_none(), "the list stayed open");
        assert_eq!(ui_state.input.text, "@src/lib.rs ");
    }

    #[test]
    fn replace_mention_swaps_the_whole_token() {
        assert_eq!(
            replace_mention("read @src/li now", 12, "src/lib.rs"),
            "read @src/lib.rs now"
        );
        // The cursor inside a long token does not leave a tail behind.
        assert_eq!(
            replace_mention("@src/main.rs", 5, "src/main.rs"),
            "@src/main.rs "
        );
        // Text after the token is trimmed of the space it started with.
        assert_eq!(
            replace_mention("@a.txt and more", 6, "b.txt"),
            "@b.txt and more"
        );
    }

    #[test]
    fn a_built_in_output_style_applies_even_with_no_plugins() {
        let tmp = tempfile::tempdir().expect("temp dir");
        let settings = tmp.path().join("settings.json");
        let mut repl = ReplLoop::new("/tmp".into(), ModelId::sonnet());
        assert!(repl.plugins.output_styles.is_empty());

        let listing = repl.handle_output_style_command_at(&[], &settings);
        for name in ["default", "explanatory", "learning"] {
            assert!(listing.contains(name), "{name} missing from: {listing}");
        }

        let applied = repl.handle_output_style_command_at(&["explanatory".to_string()], &settings);
        assert!(applied.contains("applied"), "{applied}");
        let prompt = repl
            .session
            .effects
            .output_style_text
            .clone()
            .expect("no prompt was applied");
        assert_eq!(
            prompt,
            crate::output_styles::built_in("explanatory")
                .unwrap()
                .prompt
        );

        // An unknown name lists what is available rather than applying.
        repl.session.effects.output_style_text = None;
        let unknown = repl.handle_output_style_command_at(&["nope".to_string()], &settings);
        assert!(unknown.contains("No output style named"), "{unknown}");
        assert!(repl.session.effects.output_style_text.is_none());
    }

    #[test]
    fn a_plugin_style_shadows_the_built_in_of_the_same_name() {
        let tmp = tempfile::tempdir().expect("temp dir");
        let settings = tmp.path().join("settings.json");
        let mut repl = ReplLoop::new("/tmp".into(), ModelId::sonnet());
        repl.plugins.output_styles = vec![(
            "default".to_string(),
            serde_json::json!({ "prompt": "plugin prompt" }),
        )];

        let applied = repl.handle_output_style_command_at(&["default".to_string()], &settings);
        assert!(applied.contains("applied"), "{applied}");
        assert_eq!(
            repl.session.effects.output_style_text.as_deref(),
            Some("plugin prompt"),
            "the built-in replaced the plugin's copy"
        );
    }

    /// The name is persisted, not the prompt text: a plugin that revises its
    /// style then reaches the next session, and a settings file that pinned
    /// the resolved text could never be updated by anyone but a hand edit.
    #[test]
    fn applying_a_style_records_its_name_for_the_next_session() {
        let tmp = tempfile::tempdir().expect("temp dir");
        let settings = tmp.path().join("settings.json");
        let mut repl = ReplLoop::new("/tmp".into(), ModelId::sonnet());

        let applied = repl.handle_output_style_command_at(&["learning".to_string()], &settings);
        assert!(applied.contains("Saved to settings.json"), "{applied}");

        let written: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(&settings).expect("settings.json was not written"),
        )
        .expect("settings.json is not JSON");
        assert_eq!(written["output_style"], "learning");
        assert!(
            !written.to_string().contains("Treat the person as"),
            "the prompt text was persisted instead of the name: {written}"
        );
    }

    /// A name typed in another case resolves to the canonical spelling, so the
    /// persisted value is one the next start's lookup finds.
    #[test]
    fn a_style_applied_in_another_case_persists_its_canonical_name() {
        let tmp = tempfile::tempdir().expect("temp dir");
        let settings = tmp.path().join("settings.json");
        let mut repl = ReplLoop::new("/tmp".into(), ModelId::sonnet());

        repl.handle_output_style_command_at(&["EXPLANATORY".to_string()], &settings);

        let written: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(&settings).expect("settings.json was not written"),
        )
        .expect("settings.json is not JSON");
        assert_eq!(written["output_style"], "explanatory");
    }

    /// The other settings in the file survive the write. A read-modify-write
    /// that replaced the document would silently delete them.
    #[test]
    fn recording_a_style_leaves_the_other_settings_alone() {
        let tmp = tempfile::tempdir().expect("temp dir");
        let settings = tmp.path().join("settings.json");
        std::fs::write(
            &settings,
            serde_json::json!({ "model": "opus", "vim_mode": true }).to_string(),
        )
        .expect("seed settings.json");
        let mut repl = ReplLoop::new("/tmp".into(), ModelId::sonnet());

        repl.handle_output_style_command_at(&["default".to_string()], &settings);

        let written: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(&settings).expect("settings.json was not written"),
        )
        .expect("settings.json is not JSON");
        assert_eq!(written["output_style"], "default");
        assert_eq!(written["model"], "opus", "an unrelated setting was lost");
        assert_eq!(written["vim_mode"], true, "an unrelated setting was lost");
    }

    /// The file `/style` writes has to load again: a key outside
    /// `KNOWN_SETTINGS_FIELDS` rejects the whole file, which would cost the
    /// person every setting rather than just the redundant one.
    #[test]
    fn the_settings_file_style_writes_still_loads() {
        let tmp = tempfile::tempdir().expect("temp dir");
        let settings = tmp.path().join("settings.json");
        let mut repl = ReplLoop::new("/tmp".into(), ModelId::sonnet());
        repl.handle_output_style_command_at(&["explanatory".to_string()], &settings);

        let loaded = codape_config::settings::ConfigService::new(settings.clone(), None)
            .load_user_config()
            .expect("the file /style wrote is rejected at the next load")
            .expect("the file /style wrote was not read back");
        assert_eq!(loaded.output_style.as_deref(), Some("explanatory"));
    }

    #[test]
    fn a_startup_style_is_applied_as_the_appended_prompt() {
        let mut repl = ReplLoop::new("/tmp".into(), ModelId::sonnet());
        repl.with_startup_output_style(Some("learning".to_string()));
        assert_eq!(
            repl.session.effects.output_style_text.as_deref(),
            crate::output_styles::built_in("learning").map(|style| style.prompt),
            "the persisted style did not reach the system prompt"
        );
    }

    /// A style and a `--append-system-prompt` are independent, so both reach
    /// the turn. The precedence between them is the caller's decision, not a
    /// property of the storage: `/style` typed mid-session applies regardless.
    #[test]
    fn a_style_and_an_append_flag_both_reach_the_request() {
        let mut repl = ReplLoop::new("/tmp".into(), ModelId::sonnet());
        repl.with_append_system_prompt(Some("--append-system-prompt text".into()));
        repl.with_startup_output_style(Some("learning".to_string()));

        let composed = repl.composed_append_prompt().expect("nothing composed");
        let style = crate::output_styles::built_in("learning")
            .map(|style| style.prompt)
            .expect("learning is a built-in");
        assert!(
            composed.starts_with("--append-system-prompt text"),
            "the explicit flag must come first: {composed}"
        );
        assert!(
            composed.contains(style),
            "the style was dropped: {composed}"
        );
    }

    /// A style a plugin has since removed is the ordinary way a persisted name
    /// stops resolving. The session starts with no style text rather than with
    /// a broken one, and nothing is reported.
    #[test]
    fn a_persisted_style_that_no_longer_resolves_is_dropped() {
        let mut repl = ReplLoop::new("/tmp".into(), ModelId::sonnet());
        repl.with_startup_output_style(Some("a-plugin-that-was-uninstalled".to_string()));
        assert!(repl.session.effects.output_style_text.is_none());
    }

    /// Headless used to assign the operating note to the append slot *before*
    /// the persisted style was applied, so the guard in
    /// `with_startup_output_style` saw a value and dropped the style on every
    /// non-interactive run. The two now live in separate slots and are joined
    /// at submit time.
    #[test]
    fn a_system_note_and_a_style_both_reach_the_request() {
        let mut repl = ReplLoop::new("/tmp".into(), ModelId::sonnet());
        repl.with_startup_output_style(Some("learning".to_string()));
        repl.with_system_note("Operating mode: non-interactive.".to_string());

        let text = repl
            .composed_append_prompt()
            .expect("neither the style nor the note survived");
        assert!(
            text.starts_with(
                crate::output_styles::built_in("learning")
                    .map(|style| style.prompt)
                    .expect("learning is a built-in")
            ),
            "the note displaced the style: {text}"
        );
        assert!(
            text.ends_with("Operating mode: non-interactive."),
            "the note was not appended: {text}"
        );
    }

    /// `/style` typed mid-session used to assign the append slot, erasing an
    /// `--append-system-prompt` the run had been started with.
    #[test]
    fn applying_a_style_mid_session_keeps_the_append_flag() {
        let tmp = tempfile::tempdir().expect("temp dir");
        let settings = tmp.path().join("settings.json");
        let mut repl = ReplLoop::new("/tmp".into(), ModelId::sonnet());
        repl.with_append_system_prompt(Some("EXPLICIT-FLAG-TEXT".into()));
        repl.handle_output_style_command_at(&["learning".to_string()], &settings);

        let composed = repl.composed_append_prompt().expect("nothing composed");
        assert!(
            composed.contains("EXPLICIT-FLAG-TEXT"),
            "the explicit flag was erased by /style: {composed}"
        );
        assert!(
            composed.contains(
                crate::output_styles::built_in("learning")
                    .map(|style| style.prompt)
                    .expect("learning is a built-in")
            ),
            "the style was not applied: {composed}"
        );
    }

    /// With nothing else to keep, the note is the whole appended prompt — and
    /// it must not arrive wrapped in a separator.
    #[test]
    fn a_system_note_alone_is_the_whole_appended_prompt() {
        let mut repl = ReplLoop::new("/tmp".into(), ModelId::sonnet());
        repl.with_system_note("Operating mode: non-interactive.".to_string());
        assert_eq!(
            repl.composed_append_prompt().as_deref(),
            Some("Operating mode: non-interactive.")
        );
    }

    #[test]
    fn shell_approval_matches_the_bash_tool_decision() {
        use codape_core::permissions::{PermissionChecker, PermissionMode, PermissionRule};

        // Default: the shell is a dangerous tool with no rules, so even a
        // benign command asks. A `!` command must inherit that, not bypass it.
        let checker = PermissionChecker::new(PermissionMode::Default);
        assert!(shell_command_needs_approval(&checker, "echo hi", "Bash").is_some());

        // An allow rule is what makes it run without asking.
        let mut allowed = PermissionChecker::new(PermissionMode::Default);
        allowed
            .add_rule(PermissionRule {
                tool_name: "Bash".into(),
                action: codape_core::permissions::PermissionAction::Allow,
                paths: Vec::new(),
                description: String::new(),
            })
            .unwrap();
        assert!(shell_command_needs_approval(&allowed, "echo hi", "Bash").is_none());

        // Plan mode refuses a mutating command outright.
        let plan = PermissionChecker::new(PermissionMode::Plan);
        assert!(
            shell_command_needs_approval(&plan, "rm -rf build", "Bash").is_some(),
            "plan mode allowed a mutating shell command"
        );

        // A configured deny rule wins even over a whole-tool allow.
        let mut deny = PermissionChecker::new(PermissionMode::Default);
        deny.add_rule(PermissionRule {
            tool_name: "Bash".into(),
            action: codape_core::permissions::PermissionAction::Deny,
            paths: vec!["rm*".into()],
            description: "rm is denied".into(),
        })
        .unwrap();
        assert!(shell_command_needs_approval(&deny, "rm -rf build", "Bash").is_some());
    }

    #[tokio::test]
    async fn a_bang_command_that_needs_approval_waits_for_a_yes() {
        let tmp = tempfile::tempdir().unwrap();
        let mut repl = repl_with_keys(tmp.path());
        let mut ui_state = codape_ui::state::UiState::new();
        let mut thinking = false;
        let mut phase = InteractivePhase::Idle;
        let mut query_done_rx = None;
        let mut elicit_rx = None;
        let mut tui_elicit_rx = None;
        let mut queued = std::collections::VecDeque::new();

        repl.process_tui_input(
            "!echo needs-approval",
            &mut ui_state,
            &mut thinking,
            &mut phase,
            &mut query_done_rx,
            &mut elicit_rx,
            &mut tui_elicit_rx,
            &mut queued,
        );
        assert!(
            matches!(
                ui_state.overlays.top(),
                Some(codape_ui::overlay::Overlay::Confirm { .. })
            ),
            "no confirmation: {:?}",
            ui_state.overlays.top()
        );
        assert_eq!(
            repl.permissions.pending_shell_command.as_deref(),
            Some("echo needs-approval")
        );

        // Answering yes runs it; answering no drops it without running.
        let mut live = InteractiveLive::new();
        let mut vim = codape_ui::vim::VimState::new_insert();
        repl.handle_key_event(
            press(KeyCode::Char('y')),
            &mut ui_state,
            &mut live,
            &mut vim,
            &mut thinking,
            &mut query_done_rx,
            &mut elicit_rx,
            &mut tui_elicit_rx,
            &mut queued,
        )
        .await;
        assert!(repl.permissions.pending_shell_command.is_none());
        let mut rx = repl.shell_results.rx.take().expect("shell receiver");
        let result = tokio::time::timeout(std::time::Duration::from_secs(20), rx.recv())
            .await
            .expect("the approved command did not finish")
            .expect("the result channel closed");
        assert!(result.output.contains("needs-approval"), "{result:?}");
    }

    /// The reasoning row ends with the stream that produced it.
    ///
    /// A row left marked streaming keeps drawing dim, which is the renderer's
    /// way of saying "still arriving". The answer row and the reasoning row
    /// come from the same stream, so they have to finish together.
    #[test]
    fn finishing_a_turn_clears_the_reasoning_row_too() {
        use codape_ui::message_list::{Message, MessageRole};
        let mut ui_state = codape_ui::state::UiState::default();
        ui_state.messages.push(Message {
            role: MessageRole::Thinking,
            content: "weighing the options".into(),
            tool_name: None,
            streaming: true,
            folded: true,
            image: None,
        });
        ui_state.messages.push(Message {
            role: MessageRole::Assistant,
            content: "the answer".into(),
            tool_name: None,
            streaming: true,
            folded: false,
            image: None,
        });
        finish_streamed_rows(&mut ui_state);
        assert!(
            ui_state.messages.messages.iter().all(|m| !m.streaming),
            "a row is still marked streaming after the turn ended"
        );
    }
}
