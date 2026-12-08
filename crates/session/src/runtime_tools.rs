//! The runtime tool handles and the session-level state they share.
//!
//! Several builtins are stateful across turns — the team roster, the
//! worktree, the MCP resource and prompt listings, the LSP defaults a plugin
//! configured. The REPL owns that state and hands each tool a thin wrapper
//! that reads and writes it, so the tools stay stateless and the session
//! keeps one source of truth. This module is that state and those wrappers,
//! split out of the REPL monolith (§6.5).

use codape_agents::manager::TeammateEvent;
use codape_commands::registry::CommandResult;
use codape_core::query_profiles::PromptProfile;
use codape_core::types::AgentLifecycleEvent;
use codape_tools::ToolRegistry;
use std::sync::Arc;

/// The tool registry a session starts from: the builtins, then the wired
/// handles that replace the eight builtins which need a session's manager.
///
/// Every session path builds this sequence — the REPL's own session, the
/// sub-agent factory and a served session — and they must not drift. A served
/// session that kept its own copy once omitted the handles, so every call to a
/// handle-driven tool found nothing in `ToolContext.extra` and failed.
///
/// The handles are taken rather than built here on purpose: the REPL builds
/// one set and shares its `Arc`s with the sub-agent factory, so a session and
/// its sub-agents read the same team roster and MCP state. Rebuilding them
/// inside this function would quietly give the two different ones.
/// The built-in tools, with no session handles installed.
///
/// For a served session that has no team, worktree or MCP-resource state to
/// offer. It exists so the *sequence* of built-in registration stays in one
/// place: a host that assembles its own registry is how a served session once
/// ended up without the handles the REPL had.
pub fn baseline_registry() -> ToolRegistry {
    let mut registry = ToolRegistry::new();
    codape_tools::register_builtin_tools(&mut registry);
    registry
}

pub fn registry_with(handles: &RuntimeToolHandles) -> ToolRegistry {
    let mut registry = ToolRegistry::new();
    codape_tools::register_builtin_tools(&mut registry);
    handles.install(&mut registry);
    registry
}

/// Session-level state that persists across turns.
#[derive(Debug, Default)]
pub struct SessionEffects {
    /// Active prompt profiles from mode commands.
    pub prompt_profiles: Vec<PromptProfile>,
    /// Additional system prompt text appended by commands.
    pub append_system_prompt: Option<String>,
    /// A note the session owes the model every turn — the headless operating
    /// note is the only writer. Kept apart from `append_system_prompt` so a
    /// later `/style` cannot erase it and so the order is deterministic.
    pub system_note: Option<String>,
    /// The output style's prompt text, kept apart from the append slot.
    ///
    /// `/style` used to assign `append_system_prompt`, which meant applying a
    /// style mid-session erased whatever was there: a `--append-system-prompt`
    /// flag, or the headless operating note. They are independent requests —
    /// a style is a preference, the flag is this run's instruction, the note
    /// is how a non-interactive run must behave — so they get their own slot
    /// and are joined at submit time instead of overwriting each other.
    pub output_style_text: Option<String>,
    /// Full system prompt override (replaces base prompt).
    pub override_system_prompt: Option<String>,
    /// Allowed tools override (None = use defaults).
    pub allowed_tools_override: Option<Vec<String>>,
    /// Additional user-context fragments accumulated from commands.
    pub extra_context: Vec<String>,
    /// A prompt a command expanded into, waiting to become the next turn.
    ///
    /// A Markdown command is a prompt template: `/review src/lib.rs` should
    /// produce an answer, not print the expansion and leave the person to
    /// type it. The registry cannot start a turn (its handlers are
    /// synchronous), so it hands the text over and the entry point that runs
    /// commands starts the turn.
    pub pending_submit_prompt: Option<String>,
    /// Whether a title has been generated for this session.
    pub title_generated: bool,
    /// Images waiting to ride on the next turn.
    ///
    /// `--image` fills this at startup, `@shot.png` and a clipboard paste fill
    /// it as the person composes a prompt, and the next submission takes it.
    /// An image belongs to exactly one turn, which is why this is drained
    /// rather than copied: re-sending a screenshot with every later request
    /// would charge for it again and confuse "this one" with "that one".
    pub pending_images: Vec<codape_core::types::ImageBlock>,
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

/// The live MCP manager slot shared with the session loop that presents it.
pub type McpManagerSlot = Arc<std::sync::RwLock<Option<Arc<codape_mcp::manager::McpManager>>>>;

/// Shared team state for the `TeamCreate`/`TeamDelete` replacements.
#[derive(Debug, Default)]
pub struct TeamToolState {
    manager: std::sync::Mutex<codape_core::TeamManager>,
}

impl TeamToolState {
    pub fn create(&self, name: &str) -> Result<String, String> {
        let mut manager = self
            .manager
            .lock()
            .map_err(|_| "team manager lock poisoned".to_string())?;
        Ok(manager.create_team(name).id.clone())
    }

    pub fn delete(&self, team_id: &str) -> Result<(), String> {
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

#[allow(missing_debug_implementations)] // plumbing that crosses a crate boundary, not API
/// Shared worktree state for the `EnterWorktree`/`ExitWorktree` replacements.
///
/// `base` is the checkout the session started in; worktrees are created under
/// `<base>/.codape/worktrees`, the same layout `--worktree` uses.
pub struct WorktreeToolState {
    base: std::path::PathBuf,
    manager: std::sync::Mutex<codape_core::worktree::WorktreeManager>,
    active: std::sync::Mutex<Option<std::path::PathBuf>>,
}

impl WorktreeToolState {
    pub fn new(base: &std::path::Path) -> Self {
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

    pub fn enter(&self, branch: Option<&str>) -> Result<String, String> {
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

    pub fn exit(&self) -> Result<(), String> {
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

#[allow(missing_debug_implementations)] // plumbing that crosses a crate boundary, not API
/// MCP resource access backed by the session's live manager.
///
/// Discovery fills the manager's registry and cache; a URI that is not cached
/// is read from its server with `resources/read` and cached for next time.
pub struct McpResourceToolState {
    slot: McpManagerSlot,
}

impl McpResourceToolState {
    pub fn list(&self) -> Vec<(String, String, String)> {
        let Some(manager) = self.slot.read().unwrap().as_ref().cloned() else {
            return Vec::new();
        };
        manager
            .list_resource_info()
            .into_iter()
            .map(|resource| (resource.uri, resource.name, resource.mime_type))
            .collect()
    }

    pub async fn read(&self, uri: &str) -> Result<String, String> {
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

#[allow(missing_debug_implementations)] // plumbing that crosses a crate boundary, not API
/// MCP prompt access backed by the session's live manager.
///
/// Discovery fills the manager's prompt registry; resolving a prompt issues a
/// live `prompts/get` and renders its messages as text.
pub struct McpPromptToolState {
    slot: McpManagerSlot,
}

impl McpPromptToolState {
    pub fn list(&self) -> Vec<McpPromptRow> {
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

    pub async fn get(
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

#[allow(missing_debug_implementations)] // plumbing that crosses a crate boundary, not API
/// Concrete handles for the baseline tools that need runtime state.
#[derive(Clone)]
pub struct RuntimeToolHandles {
    pub team: Arc<TeamToolState>,
    pub worktree: Arc<WorktreeToolState>,
    pub mcp: Arc<McpResourceToolState>,
    pub mcp_prompts: Arc<McpPromptToolState>,
}

impl RuntimeToolHandles {
    pub fn new(cwd: &str, mcp_slot: &McpManagerSlot) -> Self {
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
    pub fn install(&self, registry: &mut ToolRegistry) {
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

    pub fn replace(
        registry: &mut ToolRegistry,
        name: &str,
        make: impl FnOnce(Arc<dyn codape_tools::Tool>) -> Arc<dyn codape_tools::Tool>,
    ) {
        if let Some(original) = registry.get_tool_arc(name) {
            registry.register(make(original));
        }
    }
}

#[allow(missing_debug_implementations)] // plumbing that crosses a crate boundary, not API
pub struct TeamCreateWithState {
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

#[allow(missing_debug_implementations)] // plumbing that crosses a crate boundary, not API
pub struct TeamDeleteWithState {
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

#[allow(missing_debug_implementations)] // plumbing that crosses a crate boundary, not API
pub struct EnterWorktreeWithState {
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

#[allow(missing_debug_implementations)] // plumbing that crosses a crate boundary, not API
pub struct ExitWorktreeWithState {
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

#[allow(missing_debug_implementations)] // plumbing that crosses a crate boundary, not API
pub struct ListMcpResourcesWithState {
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
pub struct PluginLspDefaults {
    pub command: String,
    pub args: Vec<String>,
    pub root_uri: Option<String>,
}

#[allow(missing_debug_implementations)] // plumbing that crosses a crate boundary, not API
pub struct LspWithPluginDefaults {
    pub original: Arc<dyn codape_tools::Tool>,
    pub defaults: Arc<std::sync::RwLock<Option<PluginLspDefaults>>>,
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

#[allow(missing_debug_implementations)] // plumbing that crosses a crate boundary, not API
pub struct ReadMcpResourceWithState {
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

#[allow(missing_debug_implementations)] // plumbing that crosses a crate boundary, not API
pub struct ListMcpPromptsWithState {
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

#[allow(missing_debug_implementations)] // plumbing that crosses a crate boundary, not API
pub struct GetMcpPromptWithState {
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
pub fn prompt_command_name(server: &str, prompt: &str) -> String {
    codape_mcp::proxy::qualified_tool_name(
        &sanitize_prompt_component(server),
        &sanitize_prompt_component(prompt),
    )
}

/// Replace every character that is not an ASCII letter, digit, or `_`.
pub fn sanitize_prompt_component(value: &str) -> String {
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
pub fn execute_mcp_prompt_command(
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
pub fn prompt_result_command(result: &codape_mcp::prompts::McpPromptResult) -> CommandResult {
    CommandResult::success(result.render_text())
}

/// Translate a teammate callback event into the parent engine's lifecycle
/// event, so the UI and headless event stream consume the existing
/// `EngineEvent::AgentEvent` path instead of a second event system.
pub fn teammate_event_to_lifecycle(event: &TeammateEvent) -> (String, AgentLifecycleEvent) {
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
