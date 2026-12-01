//! Tool trait, tool registry, execution, and built-in tools.

#![warn(missing_docs)]

mod builtins;
mod context;
mod cron_scheduler;
mod dispatcher;
mod executor;
pub mod job_control;
mod rate_limiter;
mod registry;
mod sandbox_policy;
mod sandbox_shell;
mod task_store;
mod todo_store;
mod tool;
mod tool_cache;
mod verified_fs;

pub use builtins::{
    AgentTool, AskUserQuestionTool, BashTool, BriefTool, ChromeClient, ConfigTool, CronCreateTool,
    CronDeleteTool, CronListTool, CurrentDirTool, EchoTool, EditTool, EnterPlanModeTool,
    ExitPlanModeTool, GlobTool, GrepTool, JobKillTool, JobListTool, JobOutputTool,
    LSP_DEFAULT_SERVER_KEY, ListDirTool, LspServerDefault, LspTool, McpAuthTool, NoOpTool,
    NotebookEditTool, PowerShellTool, ReadTool, RemoteTriggerTool, ReplTool, SearchBackendSpec,
    SendMessageTool, SharedLspDefault, SkillTool, SleepTool, StructuredOutputTool,
    SyntheticOutputTool, TaskCreateTool, TaskGetTool, TaskListTool, TaskOutputTool, TaskStopTool,
    TaskUpdateTool, TodoWriteTool, ToolSearchTool, WebFetchTool, WebSearchTool, WriteTool,
    cache_discovery_at, default_token_path, persist_token_at, persist_token_with_endpoints_at,
    platform_shell_is_powershell, platform_shell_tool, register_builtin_tools, register_shell_tool,
};
pub use codape_core::permissions::ToolRuleExemptions;
pub use context::{ExecutionContext, ToolError, ToolOutput};
pub use cron_scheduler::{CRON_SCHEDULER_KEY, CronJob, CronScheduler};
pub use dispatcher::{
    RegistryToolDispatcher, SharedSandboxRoots, canonical_sandbox_roots, rule_content_subjects,
    set_shared_sandbox_roots,
};
pub use executor::{ExecutionConfig, ToolExecutor};
pub use rate_limiter::{RATE_LIMITER_KEY, RateLimitConfig, RateLimiter};
pub use registry::{
    ToolDenyRule, ToolNotFoundError, ToolRegistry, install_rule_exemptions, tool_permission_classes,
};
pub use sandbox_policy::{default_sandbox_config, extend_with_roots, is_path_allowed};
pub use task_store::{TASK_STORE_KEY, TaskRecord, TaskStatus, TaskStore};
pub use todo_store::{TODO_STORE_KEY, TodoItem, TodoStatus, TodoStore};
pub use tool::{
    Backgrounding, ElicitRequest, InterruptBehavior, MaxResultSizeChars, RuleContentField,
    SESSION_CWD_KEY, SharedState, Tool, ToolCapabilities, ToolContext, ToolDescriptor, ToolInput,
    ToolTier, fire_tool_hook, session_cwd_from,
};
pub use tool_cache::{ToolCache, ToolCacheConfig};

/// The feature flag a tool needs to be offered.
///
/// Feature-gated tools are hidden from the listing and refused on execution
/// while their flag is off. A gated tool that names no flag keeps the generic
/// gate ("any feature flag is on"), which is how the Chrome family behaves —
/// it is a session capability rather than a beta flag.
#[must_use]
pub fn required_feature_flag(tool_name: &str) -> Option<&'static str> {
    match tool_name {
        "WebFetch" => Some("web_browser_tool"),
        _ => None,
    }
}

/// Whether a tool is superseded when the provider runs web search and fetch.
///
/// The provider's version arrives as a block inside the assistant turn, not as
/// a tool call, so there is nothing for the dispatcher to execute. Advertising
/// the local one beside it would give the model two descriptions of one job and
/// ask it to guess which the session wants.
#[must_use]
pub fn superseded_by_provider_web_tools(tool_name: &str) -> bool {
    matches!(tool_name, "WebSearch" | "WebFetch")
}
